//! MySQL / MariaDB (sync `mysql` crate). Queries without parameters use the text protocol (any
//! statement works); parameterized ones use prepared statements.
use super::{Cell, Conn, Outcome, Param, RawCol, Sink, kind_from_type, qualified, quote_ident};
use crate::error::{Error, ErrorCode, Result};
use crate::model::*;
use crate::util::err;
use ::mysql::consts::{CapabilityFlags, ColumnFlags, ColumnType};
use ::mysql::prelude::Queryable;
use std::collections::HashMap;
use std::time::Duration;

pub(crate) struct MyConn {
    conn: ::mysql::Conn,
    opts: std::sync::Arc<::mysql::Opts>,
    broken: bool,
    /// Transaction state from the server's session tracker; None while the tracker is off.
    tx: Option<bool>,
}

impl From<::mysql::Error> for Error {
    fn from(e: ::mysql::Error) -> Self {
        Error::new(ErrorCode::Db, mysql_message(&e))
    }
}

/// Human readable message (the crate's Display wraps every variant as `XxxError { … }`).
pub(crate) fn mysql_message(e: &::mysql::Error) -> String {
    use ::mysql::Error as E;
    let s = match e {
        E::DriverError(d) => d.to_string(),
        E::IoError(io) => io.to_string(),
        E::MySqlError(m) if m.code == 2006 => "MySQL server has gone away".to_string(),
        E::MySqlError(m) => format!("{} (MySQL error {})", m.message, m.code),
        E::CodecError(c) => format!("protocol error: {c}"),
        E::UrlError(u) => u.to_string(),
        E::TlsError(t) => crate::error::tls_message(&t.to_string()),
        E::FromRowError(_) | E::FromValueError(_) => "value conversion error".to_string(),
    };
    crate::error::clean_message(&s)
}

fn param_value(p: &Param) -> ::mysql::Value {
    use ::mysql::Value as V;
    match p {
        Param::Null => V::NULL,
        Param::Int(i) => V::Int(*i),
        Param::Float(f) => V::Double(*f),
        Param::Text(s) => V::Bytes(s.as_bytes().to_vec()),
        Param::Bytes(b) => V::Bytes(b.clone()),
    }
}

fn ident_safe(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl MyConn {
    pub fn connect(cfg: &ConnectionConfig, password: &str, read_only: bool, tunnel_port: Option<u16>) -> Result<MyConn> {
        let mut init: Vec<String> = vec![];
        for (k, v) in &cfg.params {
            if k == "charset" || !ident_safe(k) {
                continue;
            }
            let val = if v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-') && !v.is_empty() {
                v.clone()
            } else {
                format!("'{}'", v.replace('\\', "\\\\").replace('\'', "''"))
            };
            init.push(format!("SET SESSION {k} = {val}"));
        }
        if read_only {
            // after the params, so they cannot override it
            init.push("SET SESSION TRANSACTION READ ONLY".into());
        }
        let local = tunnel_port.is_some() || !cfg.socket.is_empty();
        let mut b = ::mysql::OptsBuilder::new()
            .user(Some(cfg.user.clone()))
            .pass(if password.is_empty() { None } else { Some(password.to_string()) })
            .db_name(if cfg.database.is_empty() { None } else { Some(cfg.database.clone()) })
            .tcp_connect_timeout(Some(Duration::from_secs(10)))
            // dead peers (sleep, network change) surface as errors instead of hanging reads
            .tcp_keepalive_time_ms(Some(30_000))
            .tcp_keepalive_probe_interval_secs(Some(10))
            .tcp_keepalive_probe_count(Some(3))
            .prefer_socket(false)
            .stmt_cache_size(Some(64))
            // session tracking: the crate keeps the status flags private, so tx state comes from OK packets
            .additional_capabilities(CapabilityFlags::CLIENT_FOUND_ROWS | CapabilityFlags::CLIENT_SESSION_TRACK)
            .init(init);
        if let Some(p) = tunnel_port {
            b = b.ip_or_hostname(Some("127.0.0.1")).tcp_port(p);
        } else if !cfg.socket.is_empty() {
            b = b.socket(Some(cfg.socket.clone()));
        } else {
            let host = if cfg.host.is_empty() { "127.0.0.1".to_string() } else { cfg.host.trim_matches(['[', ']']).to_string() };
            b = b.ip_or_hostname(Some(host)).tcp_port(if cfg.port == 0 { 3306 } else { cfg.port });
        }
        let tls = |skip_verify: bool, skip_domain: bool| {
            ::mysql::SslOpts::default()
                .with_danger_accept_invalid_certs(skip_verify)
                .with_danger_skip_domain_validation(skip_domain)
        };
        let mode = cfg.ssl_mode.as_str();
        let (ssl, fallback) = match mode {
            "disable" => (None, false),
            "" | "prefer" => {
                if local {
                    (None, false)
                } else {
                    (Some(tls(true, true)), true)
                }
            }
            "require" => (Some(tls(true, true)), false),
            "verify-ca" => (Some(tls(false, true)), false),
            _ => (Some(tls(false, false)), false),
        };
        let cleartext = matches!(mode, "require" | "verify-ca" | "verify-full");
        let b = b.enable_cleartext_plugin(cleartext);
        let opts: ::mysql::Opts = b.clone().ssl_opts(ssl.clone()).into();
        let conn = match ::mysql::Conn::new(opts.clone()) {
            Ok(c) => (c, opts),
            Err(e) if fallback && is_tls_error(&e) => {
                let opts: ::mysql::Opts = b.ssl_opts(None::<::mysql::SslOpts>).into();
                (::mysql::Conn::new(opts.clone())?, opts)
            }
            Err(e) => return Err(e.into()),
        };
        Ok(MyConn { conn: conn.0, opts: std::sync::Arc::new(conn.1), broken: false, tx: None })
    }

    pub fn thread_id(&self) -> u32 {
        self.conn.connection_id()
    }

    pub fn is_broken(&self) -> bool {
        self.broken
    }

    pub fn ping(&mut self) -> bool {
        self.conn.ping().is_ok()
    }

    fn mark(&mut self, e: ::mysql::Error) -> Error {
        if matches!(e, ::mysql::Error::IoError(_) | ::mysql::Error::DriverError(_)) {
            self.broken = true;
        }
        e.into()
    }

    pub fn batch(&mut self, sql: &str) -> Result<()> {
        self.conn.query_drop(sql).map_err(|e| self.mark(e))?;
        self.note_tx();
        Ok(())
    }

    /// Asks the server to report transaction state changes; servers without the tracker always report none.
    pub fn track_transactions(&mut self) {
        if self.conn.query_drop("SET SESSION session_track_transaction_info = 'STATE'").is_ok() {
            self.tx = Some(false);
        }
    }

    /// Reads the tracker's state from the last OK packet; it is only sent when it changes.
    fn note_tx(&mut self) {
        if self.tx.is_none() {
            return;
        }
        let Ok(changes) = self.conn.session_state_changes() else { return };
        for c in changes {
            if let Ok(::mysql::session_state_change::SessionStateChange::TransactionState(s)) = c.decode() {
                // first char: T = explicit, I = implicit (autocommit off), _ = none
                self.tx = Some(matches!(s.as_bytes().first(), Some(b'T' | b'I')));
            }
        }
    }

    /// Whether the session is in a transaction; an error means the conn should go. `refresh` runs a no-op first:
    /// an error or a result cut off with KILL QUERY ends without an OK packet, and the crate drops COM_PING's.
    pub fn in_transaction(&mut self, refresh: bool) -> Result<bool> {
        if self.tx.is_none() {
            return Ok(false);
        }
        // a cancel's KILL QUERY that arrives late can interrupt the first try; only a dead conn should go
        if refresh && self.batch("DO 0").is_err() && !self.broken {
            self.batch("DO 0")?;
        }
        if self.broken {
            return Err(crate::util::internal("connection lost"));
        }
        Ok(self.tx == Some(true))
    }

    pub fn query(&mut self, sql: &str, params: &[Param], sink: &mut dyn Sink) -> Result<Outcome> {
        let id = self.thread_id();
        let opts = self.opts.clone();
        // stops the statement running on this connection (from a fresh connection), before
        // the driver drains the remaining rows
        let kill = move || {
            if let Ok(mut c) = ::mysql::Conn::new((*opts).clone()) {
                let _ = c.query_drop(format!("KILL QUERY {id}"));
            }
        };
        let res = if params.is_empty() {
            match self.conn.query_iter(sql) {
                Ok(mut r) => run_result(&mut r, sink, &kill),
                Err(e) => Err(RunErr::My(e)),
            }
        } else {
            let vals: Vec<::mysql::Value> = params.iter().map(param_value).collect();
            match self.conn.exec_iter(sql, ::mysql::Params::Positional(vals)) {
                Ok(mut r) => run_result(&mut r, sink, &kill),
                Err(e) => Err(RunErr::My(e)),
            }
        };
        match res {
            Ok(out) => {
                self.note_tx();
                Ok(out)
            }
            Err(RunErr::My(e)) => Err(self.mark(e)),
            Err(RunErr::Sink(e)) => Err(e),
        }
    }
}

fn is_tls_error(e: &::mysql::Error) -> bool {
    let s = e.to_string().to_lowercase();
    s.contains("tls") || s.contains("ssl")
}

enum RunErr {
    My(::mysql::Error),
    Sink(Error),
}

fn run_result<T: ::mysql::prelude::Protocol>(
    r: &mut ::mysql::QueryResult<'_, '_, '_, T>,
    sink: &mut dyn Sink,
    kill: &dyn Fn(),
) -> std::result::Result<Outcome, RunErr> {
    let cols_meta = r.columns();
    let cols_ref: &[::mysql::Column] = cols_meta.as_ref();
    if cols_ref.is_empty() {
        return Ok(Outcome {
            has_result_set: false,
            affected: Some(r.affected_rows()),
            stopped: false,
        });
    }
    let metas: Vec<ColMeta> = cols_ref.iter().map(ColMeta::of).collect();
    let raw: Vec<RawCol> = metas.iter().map(|m| m.raw.clone()).collect();
    sink.columns(&raw);
    let mut stopped = false;
    if let Some(mut set) = r.iter() {
        loop {
            let Some(row) = set.next() else { break };
            let vals = row.map_err(RunErr::My)?.unwrap();
            let cells: Vec<Cell> = vals.into_iter().zip(&metas).map(|(v, m)| m.cell(v)).collect();
            if !sink.row(cells).map_err(RunErr::Sink)? {
                stopped = true;
                kill();
                break;
            }
        }
    }
    Ok(Outcome { has_result_set: true, affected: None, stopped })
}

struct ColMeta {
    raw: RawCol,
    binary: bool,
    ctype: ColumnType,
    decimals: u8,
}

impl ColMeta {
    fn of(c: &::mysql::Column) -> ColMeta {
        use ColumnType::*;
        let ct = c.column_type();
        let flags = c.flags();
        let binary = c.character_set() == 63;
        let unsigned = flags.contains(ColumnFlags::UNSIGNED_FLAG);
        let base = match ct {
            MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => "decimal",
            MYSQL_TYPE_TINY => "tinyint",
            MYSQL_TYPE_SHORT => "smallint",
            MYSQL_TYPE_LONG => "int",
            MYSQL_TYPE_FLOAT => "float",
            MYSQL_TYPE_DOUBLE => "double",
            MYSQL_TYPE_NULL => "null",
            MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => "timestamp",
            MYSQL_TYPE_LONGLONG => "bigint",
            MYSQL_TYPE_INT24 => "mediumint",
            MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => "date",
            MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => "time",
            MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => "datetime",
            MYSQL_TYPE_YEAR => "year",
            MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING => {
                if binary {
                    "varbinary"
                } else {
                    "varchar"
                }
            }
            MYSQL_TYPE_BIT if c.column_length() == 1 => "bit(1)",
            MYSQL_TYPE_BIT => "bit",
            MYSQL_TYPE_JSON => "json",
            MYSQL_TYPE_ENUM => "enum",
            MYSQL_TYPE_SET => "set",
            MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB => {
                if binary {
                    "blob"
                } else {
                    "text"
                }
            }
            MYSQL_TYPE_STRING => {
                if flags.contains(ColumnFlags::ENUM_FLAG) {
                    "enum"
                } else if flags.contains(ColumnFlags::SET_FLAG) {
                    "set"
                } else if binary {
                    "binary"
                } else {
                    "char"
                }
            }
            MYSQL_TYPE_GEOMETRY => "geometry",
            MYSQL_TYPE_VECTOR => "vector",
            _ => "other",
        };
        let is_int = matches!(ct, MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_LONG | MYSQL_TYPE_LONGLONG | MYSQL_TYPE_INT24);
        let type_name = if unsigned && is_int { format!("{base} unsigned") } else { base.to_string() };
        let binary_type = binary
            && matches!(
                ct,
                MYSQL_TYPE_VARCHAR
                    | MYSQL_TYPE_VAR_STRING
                    | MYSQL_TYPE_STRING
                    | MYSQL_TYPE_TINY_BLOB
                    | MYSQL_TYPE_MEDIUM_BLOB
                    | MYSQL_TYPE_LONG_BLOB
                    | MYSQL_TYPE_BLOB
                    | MYSQL_TYPE_GEOMETRY
                    | MYSQL_TYPE_BIT
            );
        let kind = if ct == MYSQL_TYPE_GEOMETRY { ValueKind::Binary } else { kind(&type_name) };
        ColMeta {
            raw: RawCol {
                name: c.name_str().into_owned(),
                kind,
                float4: ct == MYSQL_TYPE_FLOAT,
                nullable: !flags.contains(ColumnFlags::NOT_NULL_FLAG),
                type_name,
            },
            binary: binary_type,
            ctype: ct,
            decimals: c.decimals(),
        }
    }

    fn frac(&self, us: u32) -> String {
        let d = self.decimals as usize;
        if d == 0 || d > 6 {
            return if us > 0 && d > 6 { format!(".{us:06}") } else { String::new() };
        }
        format!(".{}", &format!("{us:06}")[..d])
    }

    fn cell(&self, v: ::mysql::Value) -> Cell {
        use ::mysql::Value as V;
        match v {
            V::NULL => Cell::Null,
            V::Bytes(b) => {
                if self.binary {
                    Cell::Bytes(b)
                } else {
                    match String::from_utf8(b) {
                        Ok(s) => Cell::Text(s),
                        Err(e) => Cell::Bytes(e.into_bytes()),
                    }
                }
            }
            V::Int(i) => Cell::Int(i),
            V::UInt(u) => Cell::UInt(u),
            V::Float(f) => Cell::F32(f),
            V::Double(d) => Cell::Float(d),
            V::Date(y, mo, d, h, mi, s, us) => {
                if matches!(self.ctype, ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE) {
                    Cell::Text(format!("{y:04}-{mo:02}-{d:02}"))
                } else {
                    Cell::Text(format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}{}", self.frac(us)))
                }
            }
            V::Time(neg, days, h, mi, s, us) => {
                let hours = days * 24 + h as u32;
                Cell::Text(format!("{}{hours:02}:{mi:02}:{s:02}{}", if neg { "-" } else { "" }, self.frac(us)))
            }
        }
    }
}

/// Maps a MySQL column type to a value kind.
pub(crate) fn kind(t: &str) -> ValueKind {
    let lt = t.trim().to_lowercase();
    // tinyint(1) / bit(1) are Bool in kind_from_type (checked first there)
    if lt == "bit" || (lt.starts_with("bit(") && lt != "bit(1)") {
        return ValueKind::Binary;
    }
    if lt.starts_with("enum") || lt.starts_with("set(") {
        return ValueKind::String;
    }
    if lt == "year" || lt.starts_with("year(") {
        return ValueKind::Int;
    }
    kind_from_type(&lt)
}

// ---------------------------------------------------------------------------
// Metadata

pub(crate) fn server_version(c: &mut Conn) -> Result<String> {
    let v = c.first("SELECT VERSION()", &[])?.map(|r| r[0].s()).unwrap_or_default();
    if v.to_lowercase().contains("mariadb") {
        return Ok(format!("MariaDB {}", v.split('-').next().unwrap_or("")));
    }
    Ok(format!("MySQL {v}"))
}

pub(crate) fn current_database(c: &mut Conn) -> Result<String> {
    Ok(c.first("SELECT DATABASE()", &[])?.and_then(|r| r[0].opt_s()).unwrap_or_default())
}

pub(crate) fn databases(c: &mut Conn) -> Result<Vec<String>> {
    Ok(c.rows("SHOW DATABASES", &[])?.into_iter().map(|r| r[0].s()).collect())
}

pub(crate) fn schemas(c: &mut Conn) -> Result<Vec<SchemaInfo>> {
    let names = databases(c)?;
    let cur = current_database(c).unwrap_or_default();
    Ok(names
        .into_iter()
        .map(|n| SchemaInfo {
            is_default: n == cur,
            is_system: matches!(n.as_str(), "information_schema" | "mysql" | "performance_schema" | "sys"),
            name: n,
        })
        .collect())
}

fn schema_expr(schema: &str) -> (&'static str, Vec<Param>) {
    if schema.is_empty() { ("DATABASE()", vec![]) } else { ("?", vec![schema.into()]) }
}

pub(crate) fn tables(c: &mut Conn, schema: &str) -> Result<Vec<Table>> {
    let (expr, args) = schema_expr(schema);
    let rows = c.rows(
        &format!(
            "SELECT table_schema, table_name, table_type, COALESCE(table_rows, -1),
       COALESCE(data_length + index_length, -1), COALESCE(table_comment, '')
FROM information_schema.tables WHERE table_schema = {expr} ORDER BY table_name"
        ),
        &args,
    )?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let typ = r[2].s();
            let view = typ.contains("VIEW");
            let mut comment = r[5].s();
            if view && comment == "VIEW" {
                comment.clear();
            }
            Table {
                schema: r[0].s(),
                name: r[1].s(),
                kind: if view { TableKind::View } else { TableKind::Table },
                est_rows: if view { -1 } else { r[3].i() },
                size_bytes: if view { -1 } else { r[4].i() },
                comment,
            }
        })
        .collect())
}

pub(crate) fn columns(c: &mut Conn, schema: &str) -> Result<HashMap<String, Vec<Column>>> {
    let (expr, args) = schema_expr(schema);
    // no join with key_column_usage here: on big schemas (and MySQL 5.7 / MariaDB, which
    // materialize information_schema views) that join costs more than both queries together
    let cols_sql = |generated: &str| {
        format!(
            "SELECT c.table_name, c.column_name, c.ordinal_position, c.column_type, c.data_type, c.is_nullable,
       c.column_default, c.column_key, c.extra, COALESCE(c.column_comment, ''), {generated}
FROM information_schema.columns c
WHERE c.table_schema = {expr}
ORDER BY c.table_name, c.ordinal_position"
        )
    };
    let rows = match c.rows(&cols_sql("COALESCE(c.generation_expression, '')"), &args) {
        Ok(r) => r,
        // old servers (MySQL 5.6, MariaDB < 10.2) have no generation_expression column
        Err(e) if e.message.contains("1054") || e.message.to_lowercase().contains("unknown column") => c.rows(&cols_sql("''"), &args)?,
        Err(e) => return Err(e),
    };
    // primary key positions and single-column FKs in one round trip
    let keys = c
        .rows(
            &format!(
                "SELECT k.table_name, k.constraint_name, k.column_name, COALESCE(k.referenced_table_schema, ''), COALESCE(k.referenced_table_name, ''),
       COALESCE(k.referenced_column_name, ''), k.ordinal_position
FROM information_schema.key_column_usage k
WHERE k.table_schema = {expr} AND (k.constraint_name = 'PRIMARY' OR k.referenced_table_name IS NOT NULL)"
            ),
            &args,
        )
        .unwrap_or_default();
    let mut pk_pos: HashMap<(String, String), i32> = HashMap::new();
    let mut per_fk: HashMap<(String, String), Vec<&Vec<Cell>>> = HashMap::new();
    for r in &keys {
        if r[1].s() == "PRIMARY" {
            pk_pos.insert((r[0].s(), r[2].s()), r[6].i() as i32);
        } else if !r[4].s().is_empty() {
            per_fk.entry((r[0].s(), r[1].s())).or_default().push(r);
        }
    }
    let mut out: HashMap<String, Vec<Column>> = HashMap::new();
    for r in rows {
        let ctype = r[3].s();
        let extra = r[8].s();
        let table = r[0].s();
        let name = r[1].s();
        let mut pk = pk_pos.get(&(table.clone(), name.clone())).copied().unwrap_or(0);
        if pk == 0 && keys.is_empty() && r[7].s() == "PRI" {
            pk = 1; // key_column_usage failed: column_key still marks the primary key
        }
        out.entry(table).or_default().push(Column {
            name,
            ordinal: r[2].i() as i32,
            kind: kind(&ctype),
            type_name: ctype,
            data_type: r[4].s().to_lowercase(),
            nullable: r[5].s() == "YES",
            default: r[6].opt_s(),
            pk: pk > 0,
            pk_ordinal: pk,
            auto_increment: extra.contains("auto_increment"),
            generated: !r[10].s().is_empty() || extra.contains("GENERATED"),
            comment: r[9].s(),
            fk: None,
        });
    }
    for ((t, _), rows) in per_fk {
        if rows.len() != 1 {
            continue;
        }
        let r = rows[0];
        let col = r[2].s();
        if let Some(cols) = out.get_mut(&t) {
            if let Some(cc) = cols.iter_mut().find(|c| c.name == col && c.fk.is_none()) {
                cc.fk = Some(FkRef { schema: r[3].s(), table: r[4].s(), column: r[5].s() });
            }
        }
    }
    Ok(out)
}

pub(crate) fn indexes(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<Index>> {
    let (expr, mut args) = schema_expr(schema);
    args.push(table.into());
    let q = |with_expr: bool| {
        format!(
            "SELECT index_name, non_unique, column_name, {}, index_type, sub_part
FROM information_schema.statistics
WHERE table_schema = {expr} AND table_name = ?
ORDER BY index_name = 'PRIMARY' DESC, index_name, seq_in_index",
            if with_expr { "expression" } else { "NULL" }
        )
    };
    let rows = match c.rows(&q(true), &args) {
        Ok(r) => r,
        Err(_) => c.rows(&q(false), &args)?,
    };
    let mut out: Vec<Index> = vec![];
    let mut pos: HashMap<String, usize> = HashMap::new();
    for r in rows {
        let name = r[0].s();
        let i = *pos.entry(name.clone()).or_insert_with(|| {
            out.push(Index {
                primary: name == "PRIMARY",
                name: name.clone(),
                unique: r[1].i() == 0,
                method: r[4].s().to_lowercase(),
                ..Default::default()
            });
            out.len() - 1
        });
        let mut col = match r[2].opt_s() {
            Some(c) => c,
            None => format!("({})", r[3].s()),
        };
        if let Some(sub) = r[5].opt_i() {
            col.push_str(&format!("({sub})"));
        }
        out[i].columns.push(col);
    }
    Ok(out)
}

const FK_SELECT: &str = "SELECT k.constraint_name, k.table_schema, k.table_name, k.column_name,
       k.referenced_table_schema, k.referenced_table_name, k.referenced_column_name,
       r.update_rule, r.delete_rule
FROM information_schema.key_column_usage k
JOIN information_schema.referential_constraints r
  ON r.constraint_schema = k.constraint_schema AND r.constraint_name = k.constraint_name AND r.table_name = k.table_name
";

fn scan_fks(rows: Vec<Vec<Cell>>) -> Vec<ForeignKey> {
    let mut out: Vec<ForeignKey> = vec![];
    let mut pos: HashMap<String, usize> = HashMap::new();
    for r in rows {
        let key = format!("{}.{}.{}", r[1].s(), r[2].s(), r[0].s());
        let i = *pos.entry(key).or_insert_with(|| {
            out.push(ForeignKey {
                name: r[0].s(),
                schema: r[1].s(),
                table: r[2].s(),
                ref_schema: r[4].s(),
                ref_table: r[5].s(),
                on_update: r[7].s(),
                on_delete: r[8].s(),
                ..Default::default()
            });
            out.len() - 1
        });
        out[i].columns.push(r[3].s());
        out[i].ref_columns.push(r[6].s());
    }
    out
}

pub(crate) fn foreign_keys(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<ForeignKey>> {
    let (expr, mut args) = schema_expr(schema);
    args.push(table.into());
    let rows = c.rows(
        &format!(
            "{FK_SELECT}WHERE k.table_schema = {expr} AND k.table_name = ? AND k.referenced_table_name IS NOT NULL
ORDER BY k.constraint_name, k.ordinal_position"
        ),
        &args,
    )?;
    Ok(scan_fks(rows))
}

pub(crate) fn referenced_by(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<ForeignKey>> {
    let (expr, mut args) = schema_expr(schema);
    args.push(table.into());
    let rows = c.rows(
        &format!(
            "{FK_SELECT}WHERE k.referenced_table_schema = {expr} AND k.referenced_table_name = ?
ORDER BY k.table_schema, k.table_name, k.constraint_name, k.ordinal_position"
        ),
        &args,
    )?;
    Ok(scan_fks(rows))
}

pub(crate) fn triggers(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<Trigger>> {
    let (expr, mut args) = schema_expr(schema);
    args.push(table.into());
    let rows = c.rows(
        &format!(
            "SELECT trigger_name, action_timing, event_manipulation, action_statement
FROM information_schema.triggers WHERE event_object_schema = {expr} AND event_object_table = ?
ORDER BY action_timing, event_manipulation, action_order"
        ),
        &args,
    )?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let (name, timing, event) = (r[0].s(), r[1].s(), r[2].s());
            let definition = format!(
                "CREATE TRIGGER {} {timing} {event} ON {} FOR EACH ROW {}",
                quote_ident(Driver::Mysql, &name),
                quote_ident(Driver::Mysql, table),
                r[3].s()
            );
            Trigger { name, timing, event, definition }
        })
        .collect())
}

pub(crate) fn ddl(c: &mut Conn, schema: &str, table: &str) -> Result<String> {
    let name = qualified(Driver::Mysql, schema, table);
    match c.first(&format!("SHOW CREATE TABLE {name}"), &[]) {
        Ok(Some(r)) => Ok(format!("{};", r[1].s())),
        Ok(None) => Err(err(ErrorCode::NotFound, format!("table {table} not found"))),
        Err(e) => match c.first(&format!("SHOW CREATE VIEW {name}"), &[]) {
            Ok(Some(r)) => Ok(format!("{};", r[1].s())),
            _ => Err(e),
        },
    }
}
