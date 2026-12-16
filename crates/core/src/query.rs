//! Paged table selects, console queries (sessions, cancellation, history), EXPLAIN, cell
//! values and find-in-database.
use crate::conn::{Pool, PooledConn, with_read};
use crate::driver::{self, CancelHandle, Cell, Collect, Conn, Param, RawCol, encode, placeholder, qualified, quote_ident};
use crate::error::{Error, ErrorCode, Result};
use crate::model::*;
use crate::sqltok;
use crate::util::{elapsed_ms, err, invalid};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const DEFAULT_PAGE_SIZE: u32 = 500;
pub(crate) const MAX_PAGE_SIZE: u32 = 10_000;
pub(crate) const DEFAULT_MAX_ROWS: u32 = 1000;
pub(crate) const MAX_CONSOLE_ROWS: u32 = 50_000;
const SESSION_IDLE: Duration = Duration::from_secs(30 * 60);

// ---------------------------------------------------------------------------
// Running queries and console sessions

pub(crate) struct Running {
    conn_id: String,
    pub requested: AtomicBool,
    /// KILL QUERY reached the server, so the MySQL session (and its transaction) can stay.
    killed: AtomicBool,
    handle: Mutex<Option<(CancelHandle, Arc<Pool>)>>,
}

impl Running {
    pub fn canceled(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }
    pub fn killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }
    pub fn set_handle(&self, c: &PooledConn) {
        if let Some(h) = c.cancel_handle() {
            *self.handle.lock().unwrap() = Some((h, c.pool.clone()));
        }
    }
    pub fn clear_handle(&self) {
        *self.handle.lock().unwrap() = None;
    }
    pub fn fire(&self) {
        self.requested.store(true, Ordering::SeqCst);
        let h = self.handle.lock().unwrap().take();
        if let Some((h, pool)) = h {
            match h {
                CancelHandle::Pg(token, tls) => {
                    let _ = driver::postgres::cancel_with(&token, &tls);
                }
                CancelHandle::My(id) => {
                    if let Ok(mut c) = pool.side_conn()
                        && c.batch(&format!("KILL QUERY {id}")).is_ok()
                    {
                        self.killed.store(true, Ordering::SeqCst);
                    }
                }
                CancelHandle::Lite(i) => i.interrupt(),
            }
        }
    }
}

/// Unregisters a tracked id on drop.
pub(crate) struct Track<'a> {
    runner: &'a Runner,
    id: String,
    pub run: Arc<Running>,
}

impl Drop for Track<'_> {
    fn drop(&mut self) {
        let mut m = self.runner.running.lock().unwrap();
        if m.get(&self.id).is_some_and(|r| Arc::ptr_eq(r, &self.run)) {
            m.remove(&self.id);
        }
    }
}

struct Session {
    conn_id: String,
    conn: Option<PooledConn>,
    schema: String,
    last_used: Instant,
}

#[derive(Default)]
pub(crate) struct Runner {
    running: Mutex<HashMap<String, Arc<Running>>>,
    sessions: Mutex<HashMap<String, Arc<Mutex<Session>>>>,
}

impl Runner {
    pub fn track(&self, id: &str, conn_id: &str) -> Track<'_> {
        let id = if id.is_empty() { format!("anon-{}", crate::util::new_id()) } else { id.to_string() };
        let run = Arc::new(Running {
            conn_id: conn_id.into(),
            requested: AtomicBool::new(false),
            killed: AtomicBool::new(false),
            handle: Mutex::new(None),
        });
        self.running.lock().unwrap().insert(id.clone(), run.clone());
        Track { runner: self, id, run }
    }

    pub fn cancel(&self, id: &str) -> bool {
        let r = self.running.lock().unwrap().get(id).cloned();
        match r {
            Some(r) => {
                r.fire();
                true
            }
            None => false,
        }
    }

    pub fn close_session(&self, id: &str) {
        let s = self.sessions.lock().unwrap().remove(id);
        if let Some(s) = s {
            // waits for a running statement of the session to finish
            let mut s = s.lock().unwrap();
            if let Some(mut c) = s.conn.take() {
                c.discard();
            }
        }
    }

    /// A session's transaction state as of its last statement, without a round trip.
    pub fn in_transaction(&self, id: &str) -> bool {
        let s = self.sessions.lock().unwrap().get(id).cloned();
        let Some(s) = s else { return false };
        let mut g = s.lock().unwrap();
        // past SESSION_IDLE the next sweep drops it, which rolls the transaction back
        g.last_used.elapsed() <= SESSION_IDLE && g.conn.as_mut().is_some_and(|c| c.in_transaction(false).unwrap_or(false))
    }

    /// Cancels running queries of a connection and drops its sessions (disconnect, reconfigure).
    pub fn close_connection(&self, conn_id: &str) {
        let runs: Vec<Arc<Running>> =
            self.running.lock().unwrap().values().filter(|r| r.conn_id == conn_id).cloned().collect();
        for r in runs {
            r.fire();
        }
        let ids: Vec<String> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, s)| s.try_lock().map(|s| s.conn_id == conn_id).unwrap_or(true))
            .map(|(k, _)| k.clone())
            .collect();
        for id in ids {
            let s = self.sessions.lock().unwrap().get(&id).cloned();
            if let Some(s) = s {
                let same = s.try_lock().map(|g| g.conn_id == conn_id).unwrap_or(false);
                if same {
                    self.close_session(&id);
                } else {
                    // busy: detach it; the running statement was cancelled above
                    let s2 = s.clone();
                    let conn_id = conn_id.to_string();
                    std::thread::spawn(move || {
                        let mut g = s2.lock().unwrap();
                        if g.conn_id == conn_id {
                            if let Some(mut c) = g.conn.take() {
                                c.discard();
                            }
                        }
                    });
                }
            }
        }
    }

    /// Drops sessions idle for longer than SESSION_IDLE.
    fn sweep(&self) {
        let mut m = self.sessions.lock().unwrap();
        m.retain(|_, s| match s.try_lock() {
            Ok(mut g) => {
                if g.last_used.elapsed() > SESSION_IDLE {
                    if let Some(mut c) = g.conn.take() {
                        c.discard();
                    }
                    false
                } else {
                    true
                }
            }
            Err(_) => true,
        });
    }
}

/// A connection for a console run: the session's (kept) or a throw-away one.
pub(crate) struct Lease {
    session: Option<Arc<Mutex<Session>>>,
    temp: Option<PooledConn>,
}

impl Lease {
    pub fn with<T>(&mut self, f: impl FnOnce(&mut Option<PooledConn>) -> T) -> T {
        match &self.session {
            Some(s) => {
                let mut g = s.lock().unwrap();
                g.last_used = Instant::now();
                f(&mut g.conn)
            }
            None => f(&mut self.temp),
        }
    }
}

impl Runner {
    /// Returns a lease whose connection belongs to `pool` and has `schema` applied.
    pub fn acquire(&self, pool: &Arc<Pool>, session_id: &str, schema: &str) -> Result<Lease> {
        self.sweep();
        if session_id.is_empty() {
            let mut c = pool.get()?;
            if !schema.is_empty() {
                let use_sql = driver::use_schema(pool.driver, schema);
                if !use_sql.is_empty() {
                    c.discard(); // session state changed: never back to the pool
                    c.batch(&use_sql)?;
                }
            }
            return Ok(Lease { session: None, temp: Some(c) });
        }
        let s = {
            let mut m = self.sessions.lock().unwrap();
            let s = m
                .entry(session_id.to_string())
                .or_insert_with(|| {
                    Arc::new(Mutex::new(Session {
                        conn_id: pool.cfg.id.clone(),
                        conn: None,
                        schema: String::new(),
                        last_used: Instant::now(),
                    }))
                })
                .clone();
            s
        };
        {
            let mut g = s.lock().unwrap();
            if g.conn_id != pool.cfg.id || g.conn.as_ref().is_some_and(|c| c.pool.id != pool.id) {
                if let Some(mut c) = g.conn.take() {
                    c.discard();
                }
                g.conn_id = pool.cfg.id.clone();
                g.schema.clear();
            }
            if g.conn.is_none() {
                let mut c = pool.get()?;
                c.discard(); // a session connection never goes back to the pool
                if !pool.read_only {
                    c.track_transactions();
                }
                g.conn = Some(c);
                g.schema.clear();
            }
            if !schema.is_empty() && g.schema != schema {
                let use_sql = driver::use_schema(pool.driver, schema);
                if !use_sql.is_empty() {
                    g.conn.as_mut().unwrap().batch(&use_sql)?;
                }
                g.schema = schema.to_string();
            }
            g.last_used = Instant::now();
        }
        Ok(Lease { session: Some(s), temp: None })
    }
}

// ---------------------------------------------------------------------------
// Value helpers

/// A wire value decoded for binding.
#[derive(Clone, Debug)]
pub(crate) enum Bind {
    Default,
    Val(Param),
}

/// Converts a wire value for column `col` into a bindable value.
pub(crate) fn decode_value(v: &Value, col: &Column, d: Driver) -> Result<Bind> {
    Ok(Bind::Val(match v {
        Value::Null => Param::Null,
        Value::Default => return Ok(Bind::Default),
        Value::Bool { v } => {
            if d == Driver::Postgres {
                Param::Text(if *v { "true" } else { "false" }.into())
            } else {
                Param::Int(*v as i64)
            }
        }
        Value::Int { v } => Param::Int(*v),
        Value::Float { v } => {
            if v.fract() == 0.0 && v.abs() < 9.0e15 && col.kind != ValueKind::Float {
                Param::Int(*v as i64)
            } else {
                Param::Float(*v)
            }
        }
        Value::Text { v } => {
            if col.kind == ValueKind::Bool && d != Driver::Postgres {
                match v.trim().to_lowercase().as_str() {
                    "true" | "t" | "yes" | "y" | "on" => return Ok(Bind::Val(Param::Int(1))),
                    "false" | "f" | "no" | "n" | "off" => return Ok(Bind::Val(Param::Int(0))),
                    _ => {}
                }
            }
            if col.kind == ValueKind::Binary {
                let h = v.trim();
                if let Some(hx) = h.strip_prefix("0x").or_else(|| h.strip_prefix("\\x")) {
                    if let Ok(b) = hex::decode(hx) {
                        return Ok(Bind::Val(Param::Bytes(b)));
                    }
                }
            }
            Param::Text(v.clone())
        }
        Value::LongText { .. } => {
            return Err(invalid(format!(
                "column {}: cannot write a truncated text value (load the full value first)",
                col.name
            )));
        }
        Value::Binary { bytes, truncated, .. } => {
            if *truncated {
                return Err(invalid(format!("column {}: cannot write a truncated binary value", col.name)));
            }
            Param::Bytes(bytes.clone())
        }
    }))
}

fn numeric_literal(s: &str) -> bool {
    let s = s.strip_prefix('-').unwrap_or(s);
    let (mant, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let mant_ok = {
        let mut parts = mant.splitn(2, '.');
        let a = parts.next().unwrap_or("");
        let b = parts.next();
        let digits = |x: &str| x.chars().all(|c| c.is_ascii_digit());
        match b {
            None => !a.is_empty() && digits(a),
            Some(b) => digits(a) && digits(b) && !(a.is_empty() && b.is_empty()),
        }
    };
    let exp_ok = exp.is_none_or(|e| {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        !e.is_empty() && e.chars().all(|c| c.is_ascii_digit())
    });
    mant_ok && exp_ok
}

pub(crate) fn quote_string(d: Driver, s: &str) -> String {
    let mut s = s.replace('\'', "''");
    if d == Driver::Mysql {
        s = s.replace('\\', "\\\\");
    }
    format!("'{s}'")
}

/// Renders a bind value as an SQL literal (previews, copy as SQL, export).
pub(crate) fn literal(d: Driver, b: &Bind, col: &Column) -> String {
    let p = match b {
        Bind::Default => return "DEFAULT".into(),
        Bind::Val(p) => p,
    };
    match p {
        Param::Null => "NULL".into(),
        Param::Int(i) => {
            if col.kind == ValueKind::Bool && d == Driver::Postgres {
                if *i != 0 { "TRUE".into() } else { "FALSE".into() }
            } else {
                i.to_string()
            }
        }
        Param::Float(f) => {
            if f.is_finite() {
                f.to_string()
            } else {
                quote_string(d, &f.to_string())
            }
        }
        Param::Bytes(b) => {
            if d == Driver::Postgres {
                format!("'\\x{}'::bytea", hex::encode(b))
            } else {
                format!("X'{}'", hex::encode(b))
            }
        }
        Param::Text(s) => {
            if d == Driver::Postgres && col.kind == ValueKind::Bool && (s == "true" || s == "false") {
                return s.to_uppercase();
            }
            if col.kind.is_numeric() && numeric_literal(s) {
                s.clone()
            } else {
                quote_string(d, s)
            }
        }
    }
}

pub(crate) fn result_columns(cols: &[Column]) -> Vec<ResultColumn> {
    cols.iter()
        .map(|c| ResultColumn {
            name: c.name.clone(),
            type_name: c.type_name.clone(),
            kind: c.kind,
            nullable: c.nullable,
            pk: c.pk,
            fk: c.fk.clone(),
        })
        .collect()
}

fn encode_row(cells: Vec<Cell>, kinds: &[(ValueKind, bool)], full: bool) -> Vec<Value> {
    cells
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let (k, f4) = kinds.get(i).copied().unwrap_or((ValueKind::Other, false));
            encode(c, k, f4, full)
        })
        .collect()
}

fn col_kinds(cols: &[Column]) -> Vec<(ValueKind, bool)> {
    cols.iter().map(|c| (c.kind, c.data_type == "float4")).collect()
}

fn raw_kinds(cols: &[RawCol]) -> Vec<(ValueKind, bool)> {
    cols.iter().map(|c| (c.kind, c.float4)).collect()
}

pub(crate) fn empty_result(stmt: &str) -> QueryResult {
    QueryResult { statement: stmt.into(), rows_affected: -1, total: -1, estimated_total: -1, ..Default::default() }
}

pub(crate) fn sorted_pk(cols: &[Column]) -> Vec<&Column> {
    let mut pk: Vec<&Column> = cols.iter().filter(|c| c.pk).collect();
    pk.sort_by_key(|c| c.pk_ordinal);
    pk
}

// ---------------------------------------------------------------------------
// Table pages

struct Builder {
    d: Driver,
    params: Vec<Param>,
}

impl Builder {
    fn arg(&mut self, v: impl Into<Param>) -> String {
        self.params.push(v.into());
        placeholder(self.d, self.params.len())
    }
}

pub(crate) fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

pub(crate) fn esc_clause(d: Driver) -> &'static str {
    if d == Driver::Mysql { " ESCAPE '\\\\'" } else { " ESCAPE '\\'" }
}

/// WHERE clause (without keyword) from the raw where + column filters.
fn build_where(b: &mut Builder, req: &PageRequest, cols: &[Column]) -> Result<String> {
    let d = b.d;
    let mut parts = vec![];
    let w = req.where_clause.trim();
    if !w.is_empty() {
        parts.push(format!("({w}\n)"));
    }
    let known: HashMap<&str, &Column> = cols.iter().map(|c| (c.name.as_str(), c)).collect();
    for f in &req.column_filters {
        let col = known.get(f.column.as_str()).ok_or_else(|| invalid(format!("unknown column {:?}", f.column)))?;
        let q = quote_ident(d, &f.column);
        let text = if d == Driver::Postgres && !matches!(col.kind, ValueKind::String | ValueKind::Text) {
            format!("CAST({q} AS TEXT)")
        } else {
            q.clone()
        };
        let like = if d == Driver::Postgres { "ILIKE" } else { "LIKE" };
        let esc = esc_clause(d);
        let v = f.value.clone();
        let part = match f.op {
            FilterOp::Eq => format!("{q} = {}", b.arg(v)),
            FilterOp::Ne => {
                let p = b.arg(v);
                format!("({q} <> {p} OR {q} IS NULL)")
            }
            FilterOp::Gt => format!("{q} > {}", b.arg(v)),
            FilterOp::Gte => format!("{q} >= {}", b.arg(v)),
            FilterOp::Lt => format!("{q} < {}", b.arg(v)),
            FilterOp::Lte => format!("{q} <= {}", b.arg(v)),
            FilterOp::Contains => format!("{text} {like} {}{esc}", b.arg(format!("%{}%", like_escape(&v)))),
            FilterOp::NotContains => {
                let p = b.arg(format!("%{}%", like_escape(&v)));
                format!("({text} NOT {like} {p}{esc} OR {q} IS NULL)")
            }
            FilterOp::StartsWith => format!("{text} {like} {}{esc}", b.arg(format!("{}%", like_escape(&v)))),
            FilterOp::EndsWith => format!("{text} {like} {}{esc}", b.arg(format!("%{}", like_escape(&v)))),
            FilterOp::Like => format!("{text} {like} {}", b.arg(v)),
            FilterOp::NotLike => format!("{text} NOT {like} {}", b.arg(v)),
            FilterOp::IsNull => format!("{q} IS NULL"),
            FilterOp::NotNull => format!("{q} IS NOT NULL"),
            FilterOp::In | FilterOp::NotIn => {
                if f.values.is_empty() {
                    return Err(invalid(format!("filter on {} needs values", f.column)));
                }
                let ph: Vec<String> = f.values.iter().map(|x| b.arg(x.clone())).collect();
                let op = if f.op == FilterOp::NotIn { "NOT IN" } else { "IN" };
                format!("{q} {op} ({})", ph.join(", "))
            }
            FilterOp::Between => {
                if f.values.len() != 2 {
                    return Err(invalid(format!("between on {} needs 2 values", f.column)));
                }
                let a = b.arg(f.values[0].clone());
                let c = b.arg(f.values[1].clone());
                format!("{q} BETWEEN {a} AND {c}")
            }
        };
        parts.push(part);
    }
    Ok(parts.join(" AND "))
}

/// Unique sort key for stable LIMIT/OFFSET paging.
fn tie_breaker(d: Driver, cols: &[Column], kind: Option<TableKind>) -> String {
    let pk: Vec<String> = sorted_pk(cols).iter().map(|c| quote_ident(d, &c.name)).collect();
    if !pk.is_empty() {
        return pk.join(", ");
    }
    match d {
        Driver::Postgres if kind == Some(TableKind::Table) => "ctid".into(),
        Driver::Sqlite if kind == Some(TableKind::Table) => "rowid".into(),
        // no key: sort on the (positions of the) cheap columns; long text / blobs / JSON make
        // the sort slow on wide tables and add little uniqueness
        Driver::Mysql => cols
            .iter()
            .enumerate()
            .filter(|(_, c)| !matches!(c.kind, ValueKind::Text | ValueKind::Binary | ValueKind::Json))
            .take(16)
            .map(|(i, _)| (i + 1).to_string())
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
}

/// SELECT for a table request. `limit` 0 = no LIMIT (export).
pub(crate) fn build_select(
    pool: &Pool,
    req: &PageRequest,
    cols: &[Column],
    limit: u32,
    offset: i64,
    kind: Option<TableKind>,
) -> Result<(String, Vec<Param>, String)> {
    let d = pool.driver;
    let mut b = Builder { d, params: vec![] };
    let wh = build_where(&mut b, req, cols)?;
    let sel: Vec<String> = cols.iter().map(|c| quote_ident(d, &c.name)).collect();
    let mut q = format!("SELECT {} FROM {}", sel.join(", "), qualified(d, &pool.schema(&req.schema), &req.table));
    if !wh.is_empty() {
        q.push_str(&format!(" WHERE {wh}"));
    }
    let mut order = req.order_by.trim().to_string();
    let tie = tie_breaker(d, cols, kind);
    if order.is_empty() {
        order = tie;
    } else if !tie.is_empty() {
        order = format!("{order}\n, {tie}");
    }
    if !order.is_empty() {
        q.push_str(&format!(" ORDER BY {order}"));
    }
    if limit > 0 {
        q.push_str(&format!(" LIMIT {limit} OFFSET {offset}"));
    } else if offset > 0 {
        return Err(invalid("offset without limit"));
    }
    Ok((q, b.params, wh))
}

/// WHERE / ORDER BY fragments of a table page: on every connection they must not be able to
/// write (pages reload by themselves); read-only connections also allow only plain reads.
pub(crate) fn check_fragments(pool: &Pool, parts: &[&str]) -> Result<()> {
    if pool.read_only {
        for p in parts {
            let why = sqltok::check_fragment(pool.driver, p);
            if !why.is_empty() {
                return Err(err(ErrorCode::ReadOnly, format!("not allowed on a read-only connection: {why}")));
            }
        }
    }
    for p in parts {
        let why = sqltok::check_fragment_safe(pool.driver, p);
        if !why.is_empty() {
            return Err(invalid(format!("not allowed in a table filter: {why}")));
        }
    }
    Ok(())
}

fn count_where(c: &mut Conn, pool: &Pool, schema: &str, table: &str, wh: &str, params: &[Param]) -> Result<i64> {
    let mut q = format!("SELECT COUNT(*) FROM {}", qualified(pool.driver, schema, table));
    if !wh.is_empty() {
        q.push_str(&format!(" WHERE {wh}"));
    }
    Ok(c.first(&q, params)?.map(|r| r[0].i()).unwrap_or(0))
}

pub(crate) fn fetch_page(pool: &Arc<Pool>, req: &PageRequest, cols: &[Column], table: Option<&Table>) -> Result<QueryResult> {
    let start = Instant::now();
    check_fragments(pool, &[&req.where_clause, &req.order_by])?;
    let schema = pool.schema(&req.schema);
    let limit = if req.limit == 0 { DEFAULT_PAGE_SIZE } else { req.limit.min(MAX_PAGE_SIZE) };
    let offset = req.offset.max(0);
    let (q, params, wh) = build_select(pool, req, cols, limit + 1, offset, table.map(|t| t.kind))?;
    let has_pk = cols.iter().any(|c| c.pk);
    let mut res = QueryResult {
        statement: q.clone(),
        columns: result_columns(cols),
        has_result_set: true,
        rows_affected: -1,
        total: -1,
        estimated_total: -1,
        offset,
        source: if has_pk { Some(TableRef { conn_id: pool.cfg.id.clone(), schema: schema.clone(), table: req.table.clone() }) } else { None },
        ..Default::default()
    };
    let kinds = col_kinds(cols);
    let mut c = pool.get()?;
    let (rows, total) = with_read(&mut c, false, |c| {
        let mut sink = Collect::new(0);
        c.query(&q, &params, &mut sink)?;
        let total = if req.count_total { count_where(c, pool, &schema, &req.table, &wh, &params).ok() } else { None };
        Ok((sink.rows, total))
    })?;
    let mut rows = rows;
    if rows.len() > limit as usize {
        rows.truncate(limit as usize);
        res.has_more = true;
    }
    res.rows = rows.into_iter().map(|r| encode_row(r, &kinds, false)).collect();
    res.truncated = res.rows.iter().flatten().any(|v| matches!(v, Value::LongText { .. } | Value::Binary { truncated: true, .. }));
    if let Some(t) = total {
        res.total = t;
    } else if !res.has_more {
        res.total = offset + res.rows.len() as i64;
    }
    if req.where_clause.trim().is_empty() && req.column_filters.is_empty() {
        res.estimated_total = if res.total >= 0 { res.total } else { table.map(|t| t.est_rows).unwrap_or(-1) };
    }
    res.duration_ms = elapsed_ms(start);
    Ok(res)
}

pub(crate) fn count_rows(pool: &Arc<Pool>, req: &PageRequest, cols: &[Column]) -> Result<i64> {
    check_fragments(pool, &[&req.where_clause])?;
    let mut b = Builder { d: pool.driver, params: vec![] };
    let wh = build_where(&mut b, req, cols)?;
    let schema = pool.schema(&req.schema);
    let mut c = pool.get()?;
    with_read(&mut c, false, |c| count_where(c, pool, &schema, &req.table, &wh, &b.params))
}

/// WHERE pk = … for a row identified by its primary key values.
pub(crate) fn pk_where(d: Driver, cols: &[Column], pk: &std::collections::BTreeMap<String, Value>, params: &mut Vec<Param>, display: &mut String, sql: &mut String) -> Result<()> {
    let pkc = sorted_pk(cols);
    if pkc.is_empty() {
        return Err(err(ErrorCode::NoPrimaryKey, "table has no primary key; rows cannot be updated or deleted"));
    }
    if pk.len() != pkc.len() {
        return Err(invalid("pk must contain exactly the primary key columns"));
    }
    sql.push_str(" WHERE ");
    display.push_str(" WHERE ");
    for (i, c) in pkc.iter().enumerate() {
        let v = pk.get(&c.name).ok_or_else(|| invalid(format!("pk is missing column {:?}", c.name)))?;
        let b = decode_value(v, c, d)?;
        if matches!(b, Bind::Default | Bind::Val(Param::Null)) {
            return Err(invalid(format!("pk column {:?} cannot be NULL/DEFAULT", c.name)));
        }
        if i > 0 {
            sql.push_str(" AND ");
            display.push_str(" AND ");
        }
        let q = quote_ident(d, &c.name);
        display.push_str(&format!("{q} = {}", literal(d, &b, c)));
        if let Bind::Val(p) = b {
            params.push(p);
        }
        sql.push_str(&format!("{q} = {}", placeholder(d, params.len())));
    }
    Ok(())
}

pub(crate) fn cell_value(pool: &Arc<Pool>, req: &CellRequest, cols: &[Column]) -> Result<Value> {
    let d = pool.driver;
    let col = cols.iter().find(|c| c.name == req.column).ok_or_else(|| invalid(format!("unknown column {:?}", req.column)))?;
    let mut sql = format!("SELECT {} FROM {}", quote_ident(d, &col.name), qualified(d, &pool.schema(&req.schema), &req.table));
    let mut display = String::new();
    let mut params = vec![];
    pk_where(d, cols, &req.pk, &mut params, &mut display, &mut sql)?;
    let mut c = pool.get()?;
    let row = with_read(&mut c, false, |c| c.first(&sql, &params))?;
    let row = row.ok_or_else(|| err(ErrorCode::NotFound, "row not found"))?;
    let cell = row.into_iter().next().unwrap_or(Cell::Null);
    Ok(encode(cell, col.kind, col.data_type == "float4", true))
}

// ---------------------------------------------------------------------------
// Console

/// Runs one statement on `c`, collecting at most `max_rows` rows.
fn run_one(c: &mut Conn, sql: &str, max_rows: usize) -> QueryResult {
    let start = Instant::now();
    let mut res = empty_result(sql);
    let mut sink = Collect::new(max_rows);
    match c.query(sql, &[], &mut sink) {
        Ok(out) => {
            if out.has_result_set {
                res.has_result_set = true;
                let kinds = raw_kinds(&sink.cols);
                res.columns = sink
                    .cols
                    .iter()
                    .map(|rc| ResultColumn {
                        name: rc.name.clone(),
                        type_name: rc.type_name.clone(),
                        kind: rc.kind,
                        nullable: rc.nullable,
                        ..Default::default()
                    })
                    .collect();
                res.rows = sink.rows.into_iter().map(|r| encode_row(r, &kinds, false)).collect();
                res.has_more = sink.has_more;
                res.truncated = sink.has_more
                    || res.rows.iter().flatten().any(|v| matches!(v, Value::LongText { .. } | Value::Binary { truncated: true, .. }));
                if !sink.has_more {
                    res.total = res.rows.len() as i64;
                }
            } else {
                res.rows_affected = out.affected.map(|n| n as i64).unwrap_or(-1);
            }
        }
        Err(e) => res.error = e.message,
    }
    res.duration_ms = elapsed_ms(start);
    res
}

pub(crate) struct ConsoleCtx<'a> {
    pub runner: &'a Runner,
    pub history: &'a dyn Fn(QueryHistory),
}

/// Runs every statement of `req.sql` on the request's session, stopping at the first error.
pub(crate) fn run(ctx: &ConsoleCtx, pool: &Arc<Pool>, req: &QueryRequest) -> Result<Vec<QueryResult>> {
    let d = pool.driver;
    let ranges = sqltok::split(d, &req.sql);
    if ranges.is_empty() {
        return Err(invalid("no SQL to run"));
    }
    let stmts: Vec<(String, sqltok::Class, &[sqltok::Token])> =
        ranges.iter().map(|r| (req.sql[r.start..r.end].to_string(), sqltok::classify(d, &r.tokens), r.tokens.as_slice())).collect();
    let unterminated = sqltok::tokenize(d, &req.sql).unterminated;
    if pool.read_only {
        for (i, (_, cl, _)) in stmts.iter().enumerate() {
            let mut why = cl.read_only.clone();
            if why.is_empty() && unterminated && i == stmts.len() - 1 {
                why = "unterminated string, identifier or comment".into();
            }
            if !why.is_empty() {
                return Err(err(ErrorCode::ReadOnly, format!("connection is read-only: {why}")));
            }
        }
        // MySQL text read without backslash escapes (a server in NO_BACKSLASH_ESCAPES /
        // ANSI_QUOTES mode) must not hide another statement either
        if !sqltok::script_reads_only(d, &req.sql) {
            return Err(err(ErrorCode::ReadOnly, "connection is read-only: the statement may hide another statement in a quoted string"));
        }
    }
    let max_rows = if req.max_rows == 0 { DEFAULT_MAX_ROWS } else { req.max_rows.min(MAX_CONSOLE_ROWS) } as usize;
    let track = ctx.runner.track(&req.query_id, &pool.cfg.id);
    let mut lease = ctx.runner.acquire(pool, &req.session_id, &req.schema)?;
    let mut out = vec![];
    for (i, (sql, class, toks)) in stmts.iter().enumerate() {
        if track.run.canceled() {
            break;
        }
        let mut res = lease.with(|slot| {
            let Some(c) = slot.as_mut() else {
                let mut r = empty_result(sql);
                r.error = "connection lost".into();
                return r;
            };
            track.run.set_handle(c);
            let mut res = if pool.read_only {
                match c.batch(crate::conn::begin_read_only(d)) {
                    Ok(()) => {
                        let r = run_one(c, sql, max_rows);
                        if c.batch("ROLLBACK").is_err() {
                            *slot = None;
                        }
                        r
                    }
                    Err(e) => {
                        let mut r = empty_result(sql);
                        r.error = e.message;
                        r
                    }
                }
            } else {
                run_one(c, sql, max_rows)
            };
            track.run.clear_handle();
            if let Some(c) = slot.as_ref() {
                // a cancel whose KILL QUERY failed may leave the statement running on this conn
                let broken = c.is_broken() || (!res.error.is_empty() && track.run.canceled() && !track.run.killed() && d == Driver::Mysql);
                let stale = res.error.is_empty() && d == Driver::Postgres && matches!(class.first.as_str(), "discard" | "deallocate");
                if broken || stale {
                    *slot = None; // the session starts fresh next time
                }
            }
            // a throw-away conn (no session id) is dropped after the run, so it never holds a transaction
            if !pool.read_only && !req.session_id.is_empty()
                && let Some(c) = slot.as_mut()
            {
                if let Conn::Pg(pg) = &mut **c {
                    pg.tx = pg_tx_after(pg.tx, toks);
                }
                // has_more: the rest of the rows were cut off with KILL QUERY
                match c.in_transaction(!res.error.is_empty() || res.has_more) {
                    Ok(open) => res.in_transaction = open,
                    Err(_) => *slot = None,
                }
            }
            res
        });
        if track.run.canceled() && (!res.error.is_empty() || class.returns_rows) {
            res.error = "canceled: query canceled".into();
            res.rows.clear();
            res.has_result_set = false;
        }
        res.query_id = req.query_id.clone();
        res.index = i;
        let n = if res.has_result_set { res.rows.len() as i64 } else { res.rows_affected };
        (ctx.history)(QueryHistory {
            conn_id: pool.cfg.id.clone(),
            sql: sql.clone(),
            duration_ms: res.duration_ms,
            row_count: n,
            error: res.error.clone(),
            ..Default::default()
        });
        let stop = !res.error.is_empty();
        out.push(res);
        if stop {
            break;
        }
    }
    Ok(out)
}

/// Postgres transaction state after a console statement, from the statements that open and end a
/// block. COMMIT and ROLLBACK end it even when they fail; any other failure leaves it open (aborted).
fn pg_tx_after(open: bool, toks: &[sqltok::Token]) -> bool {
    let word = |i: usize| toks.get(i).map(|t| t.lower.as_str()).unwrap_or("");
    let chain = toks.windows(2).any(|w| w[0].is("and") && w[1].is("chain"));
    let next = if matches!(word(1), "work" | "transaction") { word(2) } else { word(1) };
    match word(0) {
        "begin" => true,
        "start" => word(1) == "transaction" || open,
        // COMMIT/ROLLBACK PREPARED run outside a block; ROLLBACK TO keeps it; AND CHAIN starts the next one
        "commit" | "rollback" if word(1) == "prepared" || next == "to" || chain => open,
        "commit" | "rollback" | "end" | "abort" => false,
        "prepare" if word(1) == "transaction" => false,
        _ => open,
    }
}

/// Whether an `EXPLAIN …` runs the statement: `EXPLAIN ANALYZE`, also inside a Postgres
/// option list (`EXPLAIN (VERBOSE, ANALYZE) …`, unless `ANALYZE false|off|0`).
fn explain_analyzes(toks: &[sqltok::Token]) -> bool {
    if toks.get(1).is_some_and(|t| t.text == "(") {
        let opts: Vec<&sqltok::Token> = toks[2..].iter().take_while(|t| t.text != ")").collect();
        return opts.iter().enumerate().any(|(i, t)| {
            (t.is("analyze") || t.is("analyse")) && !opts.get(i + 1).is_some_and(|n| matches!(n.lower.as_str(), "false" | "off") || n.text == "0")
        });
    }
    toks.iter().take(4).any(|t| t.is("analyze") || t.is("analyse"))
}

/// EXPLAIN of the first statement as a result set.
pub(crate) fn explain(runner: &Runner, pool: &Arc<Pool>, req: &QueryRequest) -> Result<QueryResult> {
    let d = pool.driver;
    let ranges = sqltok::split(d, &req.sql);
    let r = ranges.first().ok_or_else(|| invalid("no SQL to explain"))?;
    let toks = &r.tokens;
    let body = &req.sql[r.start..r.end];
    let has_explain = toks.first().is_some_and(|t| t.is("explain"));
    if explain_analyzes(toks) {
        return Err(invalid("EXPLAIN ANALYZE executes the statement; run it in the console instead"));
    }
    if sqltok::hides_statements(d, body) {
        return Err(invalid("the statement holds a backslash before a quote that the server may read as the end of a string; run it in the console instead"));
    }
    let candidates: Vec<String> = if has_explain {
        vec![body.to_string()]
    } else {
        match d {
            Driver::Postgres => vec![format!("EXPLAIN (FORMAT TEXT) {body}")],
            Driver::Mysql => vec![format!("EXPLAIN FORMAT=TREE {body}"), format!("EXPLAIN {body}")],
            Driver::Sqlite => vec![format!("EXPLAIN QUERY PLAN {body}")],
        }
    };
    let track = runner.track(&req.query_id, &pool.cfg.id);
    // never on the console's session: its read-only transaction would end a transaction the user
    // opened there (MySQL commits it implicitly, the ROLLBACK after it discards it on Postgres)
    let mut lease = runner.acquire(pool, "", &req.schema)?;
    lease.with(|slot| {
        let c = slot.as_mut().ok_or_else(|| err(ErrorCode::NotConnected, "connection lost"))?;
        track.run.set_handle(c);
        let mut last = None;
        for q in &candidates {
            let ro = d != Driver::Sqlite || pool.read_only;
            let res = if ro {
                c.batch(crate::conn::begin_read_only(d))?;
                let r = run_one(c, q, 10_000);
                if c.batch("ROLLBACK").is_err() {
                    c.discard(); // never back to the pool inside a transaction
                }
                r
            } else {
                run_one(c, q, 10_000)
            };
            if res.error.is_empty() {
                let mut res = res;
                res.query_id = req.query_id.clone();
                return Ok(res);
            }
            last = Some(res.error);
        }
        Err(Error::db(last.unwrap_or_default()))
    })
}

// ---------------------------------------------------------------------------
// Find in database

fn searchable(k: ValueKind) -> bool {
    matches!(k, ValueKind::String | ValueKind::Text | ValueKind::Json | ValueKind::Uuid | ValueKind::Other)
}

/// The WHERE condition `find_in_database` used for one column, with the term inlined as a
/// literal (opening a hit as a filtered table shows the same rows the search matched).
pub(crate) fn find_filter(d: Driver, column: &str, mode: &str, term: &str, cs: bool) -> String {
    let col = quote_ident(d, column);
    let (_, value) = find_cond(d, &col, "", mode, term, cs);
    find_cond(d, &col, &quote_string(d, &value), mode, term, cs).0
}

fn find_cond(d: Driver, col: &str, ph: &str, mode: &str, term: &str, cs: bool) -> (String, String) {
    let text = if d == Driver::Postgres { format!("CAST({col} AS TEXT)") } else { col.to_string() };
    let esc = esc_clause(d);
    if mode == "exact" {
        return match (d, cs) {
            (Driver::Mysql, true) => (format!("BINARY {text} = {ph}"), term.into()),
            (_, true) => (format!("{text} = {ph}"), term.into()),
            _ => (format!("LOWER({text}) = LOWER({ph})"), term.into()),
        };
    }
    let mut pat = like_escape(term);
    if mode == "starts_with" {
        pat.push('%');
    } else {
        pat = format!("%{pat}%");
    }
    match d {
        Driver::Postgres => (format!("{text} {} {ph}{esc}", if cs { "LIKE" } else { "ILIKE" }), pat),
        Driver::Mysql => (format!("{text} LIKE {}{ph}{esc}", if cs { "BINARY " } else { "" }), pat),
        Driver::Sqlite => {
            if cs {
                let op = if mode == "starts_with" { "= 1" } else { "> 0" };
                (format!("instr({text}, {ph}) {op}"), term.into())
            } else {
                (format!("{text} LIKE {ph}{esc}"), pat)
            }
        }
    }
}

fn matched_columns(rows: &[Vec<Value>], cols: &[Column], term: &str, mode: &str, cs: bool) -> Vec<String> {
    let needle = if cs { term.to_string() } else { term.to_lowercase() };
    let mut hit = vec![false; cols.len()];
    for r in rows {
        for (i, v) in r.iter().enumerate() {
            let s = match v {
                Value::Text { v } => v.as_str(),
                Value::LongText { text, .. } => text.as_str(),
                _ => continue,
            };
            let s = if cs { s.to_string() } else { s.to_lowercase() };
            let ok = match mode {
                "exact" => s == needle,
                "starts_with" => s.starts_with(&needle),
                _ => s.contains(&needle),
            };
            if ok && i < hit.len() {
                hit[i] = true;
            }
        }
    }
    cols.iter().zip(hit).filter(|(_, h)| *h).map(|(c, _)| c.name.clone()).collect()
}

pub(crate) fn find(
    runner: &Runner,
    pool: &Arc<Pool>,
    req: &FindRequest,
    tables: &[Table],
    cols: &HashMap<String, Vec<Column>>,
    progress: &mut dyn FnMut(FindProgress),
) -> Result<Vec<FindResult>> {
    let term = &req.term;
    if term.trim().is_empty() {
        return Err(invalid("search term is empty"));
    }
    let limit = if req.limit_per_table == 0 { 50 } else { req.limit_per_table.min(1000) } as usize;
    let mode = if req.mode.is_empty() { "contains" } else { req.mode.as_str() };
    let d = pool.driver;
    let schema = pool.schema(&req.schema);
    let list: Vec<&Table> = tables.iter().filter(|t| req.tables.is_empty() || req.tables.contains(&t.name)).collect();
    let track = runner.track(&req.search_id, &pool.cfg.id);
    let mut out = vec![];
    let mut c = pool.get()?;
    for (i, t) in list.iter().enumerate() {
        if track.run.canceled() {
            return Err(err(ErrorCode::Canceled, "search canceled"));
        }
        let empty = vec![];
        let tcols = cols.get(&t.name).unwrap_or(&empty);
        let mut conds = vec![];
        let mut params = vec![];
        for col in tcols.iter().filter(|c| searchable(c.kind)) {
            let (cond, arg) = find_cond(d, &quote_ident(d, &col.name), &placeholder(d, params.len() + 1), mode, term, req.case_sensitive);
            conds.push(cond);
            params.push(Param::Text(arg));
        }
        if !conds.is_empty() {
            let sel: Vec<String> = tcols.iter().map(|c| quote_ident(d, &c.name)).collect();
            let q = format!(
                "SELECT {} FROM {} WHERE {} LIMIT {}",
                sel.join(", "),
                qualified(d, &schema, &t.name),
                conds.join(" OR "),
                limit + 1
            );
            let start = Instant::now();
            track.run.set_handle(&c);
            let r = with_read(&mut c, false, |c| {
                let mut sink = Collect::new(0);
                c.query(&q, &params, &mut sink)?;
                Ok(sink.rows)
            });
            track.run.clear_handle();
            if track.run.canceled() {
                return Err(err(ErrorCode::Canceled, "search canceled"));
            }
            if c.is_broken() {
                c = pool.get()?;
            }
            if let Err(e) = &r {
                // reported (error set, no rows) so a failing table isn't taken for "no matches"
                let res = QueryResult { statement: q.clone(), error: e.message.clone(), rows_affected: -1, estimated_total: -1, ..Default::default() };
                out.push(FindResult { schema: schema.clone(), table: t.name.clone(), matched_columns: Vec::new(), result: res });
            }
            if let Ok(mut rows) = r {
                if !rows.is_empty() {
                    let more = rows.len() > limit;
                    rows.truncate(limit);
                    let kinds = col_kinds(tcols);
                    let data: Vec<Vec<Value>> = rows.into_iter().map(|r| encode_row(r, &kinds, false)).collect();
                    let has_pk = tcols.iter().any(|c| c.pk);
                    let res = QueryResult {
                        statement: q,
                        columns: result_columns(tcols),
                        total: if more { -1 } else { data.len() as i64 },
                        has_result_set: true,
                        rows_affected: -1,
                        estimated_total: -1,
                        has_more: more,
                        duration_ms: elapsed_ms(start),
                        source: if has_pk {
                            Some(TableRef { conn_id: pool.cfg.id.clone(), schema: schema.clone(), table: t.name.clone() })
                        } else {
                            None
                        },
                        rows: data,
                        ..Default::default()
                    };
                    let matched = matched_columns(&res.rows, tcols, term, mode, req.case_sensitive);
                    out.push(FindResult { schema: schema.clone(), table: t.name.clone(), matched_columns: matched, result: res });
                }
            }
        }
        let hits = out.iter().filter(|r| r.result.error.is_empty()).count();
        progress(FindProgress { search_id: req.search_id.clone(), table: t.name.clone(), done: i + 1, total: list.len(), hits });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pg_transaction_rules() {
        let after = |open: bool, sql: &str| pg_tx_after(open, &sqltok::split(Driver::Postgres, sql)[0].tokens);
        for sql in ["BEGIN", "begin isolation level serializable", "START TRANSACTION", "BEGIN WORK"] {
            assert!(after(false, sql), "{sql}");
        }
        for sql in ["COMMIT", "END", "ROLLBACK", "abort", "COMMIT WORK", "PREPARE TRANSACTION 'x'", "COMMIT AND NO CHAIN"] {
            assert!(!after(true, sql), "{sql}");
        }
        // statements that keep the current state either way
        for sql in ["SELECT 1", "INSERT INTO t VALUES (1)", "ROLLBACK TO SAVEPOINT a", "ROLLBACK WORK TO a", "COMMIT AND CHAIN", "ROLLBACK AND CHAIN", "COMMIT PREPARED 'x'", "ROLLBACK PREPARED 'x'", "SAVEPOINT a", "START"] {
            assert!(after(true, sql), "{sql} closed it");
            assert!(!after(false, sql), "{sql} opened it");
        }
    }

    /// Transaction state reported by run_query on a SQLite session (the Go build's txstate test).
    #[test]
    fn sqlite_transaction_state() {
        let dir = std::env::temp_dir().join(format!("dbv-tx-{}", crate::util::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tx.sqlite");
        rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE tx_t (id INTEGER PRIMARY KEY, s TEXT)").unwrap();
        let core = crate::Core::open_in(dir.join("state")).unwrap();
        let pid = core.projects().unwrap()[0].id.clone();
        let file_path = path.to_string_lossy().into_owned();
        let save = |read_only: bool| {
            core.save_connection(ConnectionConfig { project_id: pid.clone(), driver: Driver::Sqlite, file_path: file_path.clone(), read_only, ..Default::default() })
                .unwrap()
                .id
        };
        let id = save(false);
        let run = |id: &str, sql: &str, session: &str| {
            core.run_query(&QueryRequest { conn_id: id.into(), sql: sql.into(), session_id: session.into(), ..Default::default() }).unwrap()
        };
        let open = |sql: &str, want: bool| {
            let r = run(&id, sql, "tx-tab");
            let last = r.last().unwrap();
            assert_eq!(last.in_transaction, want, "{sql} (error {:?})", last.error);
        };
        let insert = "INSERT INTO tx_t (s) VALUES ('x')";
        open("SELECT 1", false);
        open("BEGIN", true);
        open(insert, true);
        open("COMMIT", false);
        open("BEGIN", true);
        open("ROLLBACK", false);
        let flags: Vec<bool> = run(&id, &format!("BEGIN; {insert}; ROLLBACK"), "tx-tab").iter().map(|r| r.in_transaction).collect();
        assert_eq!(flags, [true, true, false]);
        // a failed statement keeps the transaction open
        open("BEGIN", true);
        let r = run(&id, "SELECT * FROM dbviewer_no_such_table", "tx-tab");
        assert!(!r[0].error.is_empty() && r[0].in_transaction, "{:?}", r[0]);
        open("ROLLBACK", false);
        // closing the session rolls back
        open("BEGIN", true);
        assert!(core.session_in_transaction("tx-tab"));
        core.close_session("tx-tab");
        assert!(!core.session_in_transaction("tx-tab"));
        open("SELECT 1", false);
        assert!(!core.session_in_transaction("tx-tab"));
        assert!(!core.session_in_transaction("no-such-session"));
        // disconnecting closes the console sessions of the connection
        open("BEGIN", true);
        core.disconnect(&id).unwrap();
        core.connect(&id, None).unwrap();
        open("SELECT 1", false);
        // without a session id the conn is thrown away after the run
        assert!(!run(&id, "BEGIN", "")[0].in_transaction);
        open("BEGIN IMMEDIATE", true);
        open("SAVEPOINT a", true);
        open("ROLLBACK TO a", true);
        open("RELEASE a", true);
        open("END", false);
        // a savepoint outside BEGIN starts a transaction
        open("SAVEPOINT b", true);
        open("RELEASE b", false);
        core.close_session("tx-tab");
        // a read-only connection never reports an open transaction
        let ro = save(true);
        for sql in ["SELECT 1", "SELECT COUNT(*) FROM tx_t"] {
            let r = run(&ro, sql, "ro");
            assert!(!r[0].in_transaction, "{sql} on ro: {:?}", r[0]);
        }
    }

    #[test]
    fn explain_analyze_guard() {
        let a = |sql: &str| explain_analyzes(&sqltok::split(Driver::Postgres, sql)[0].tokens);
        assert!(a("EXPLAIN ANALYZE SELECT 1"));
        assert!(a("EXPLAIN (VERBOSE, ANALYZE) SELECT 1"));
        assert!(a("explain (format text, buffers, analyze true) select 1"));
        assert!(!a("EXPLAIN (ANALYZE false, VERBOSE) SELECT 1"));
        assert!(!a("EXPLAIN (VERBOSE, COSTS) SELECT * FROM analyze_log"));
        assert!(!a("EXPLAIN SELECT 1"));
        // Postgres also accepts the British spelling
        assert!(a("EXPLAIN ANALYSE DELETE FROM t"));
        assert!(a("EXPLAIN (ANALYSE) DELETE FROM t"));
    }

    #[test]
    fn literals() {
        assert!(numeric_literal("12.5"));
        assert!(numeric_literal("-1e5"));
        assert!(!numeric_literal("1.2.3"));
        assert!(!numeric_literal("abc"));
        let c = Column { kind: ValueKind::Int, ..Default::default() };
        assert_eq!(literal(Driver::Mysql, &Bind::Val(Param::Text("12".into())), &c), "12");
        let c = Column { kind: ValueKind::String, ..Default::default() };
        assert_eq!(literal(Driver::Mysql, &Bind::Val(Param::Text("a'b\\".into())), &c), "'a''b\\\\'");
        assert_eq!(literal(Driver::Postgres, &Bind::Val(Param::Bytes(vec![1, 2])), &c), "'\\x0102'::bytea");
    }
}
