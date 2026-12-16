//! Staged grid edits -> SQL (one transaction), copy as INSERT/UPDATE, and structure (DDL) changes.
use crate::conn::Pool;
use crate::driver::{Param, placeholder, qualified, quote_ident};
use crate::error::{ErrorCode, Result};
use crate::model::*;
use crate::query::{Bind, decode_value, literal, pk_where};
use crate::util::{elapsed_ms, err, invalid, not_found};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

struct Stmt {
    sql: String,
    display: String,
    params: Vec<Param>,
    /// UPDATE/DELETE by PK: must affect exactly one row.
    expect_one: bool,
}

impl Stmt {
    fn new(expect_one: bool) -> Stmt {
        Stmt { sql: String::new(), display: String::new(), params: vec![], expect_one }
    }
    fn raw(&mut self, s: &str) {
        self.sql.push_str(s);
        self.display.push_str(s);
    }
    fn val(&mut self, d: Driver, b: Bind, col: &Column) {
        self.display.push_str(&literal(d, &b, col));
        match b {
            Bind::Default => self.sql.push_str("DEFAULT"),
            Bind::Val(p) => {
                self.params.push(p);
                self.sql.push_str(&placeholder(d, self.params.len()));
            }
        }
    }
}

fn sorted_keys<'a>(m: &'a BTreeMap<String, Value>, cols: &HashMap<&str, &Column>) -> Result<Vec<&'a String>> {
    let mut keys: Vec<&String> = m.keys().collect();
    for k in &keys {
        if !cols.contains_key(k.as_str()) {
            return Err(invalid(format!("unknown column {k:?}")));
        }
    }
    keys.sort_by_key(|k| cols[k.as_str()].ordinal);
    Ok(keys)
}

/// Statements for a change set in execution order: deletes, updates, inserts.
fn build(pool: &Pool, cs: &ChangeSet, cols: &[Column]) -> Result<Vec<Stmt>> {
    if cols.is_empty() {
        return Err(not_found(format!("table {} not found", cs.table)));
    }
    let d = pool.driver;
    let by_name: HashMap<&str, &Column> = cols.iter().map(|c| (c.name.as_str(), c)).collect();
    let name = qualified(d, &pool.schema(&cs.schema), &cs.table);
    let mut out = vec![];
    for del in &cs.deletes {
        let mut s = Stmt::new(true);
        s.raw(&format!("DELETE FROM {name}"));
        pk_where(d, cols, &del.pk, &mut s.params, &mut s.display, &mut s.sql)?;
        out.push(s);
    }
    for up in &cs.updates {
        if up.set.is_empty() {
            continue;
        }
        let keys = sorted_keys(&up.set, &by_name)?;
        let mut s = Stmt::new(true);
        s.raw(&format!("UPDATE {name} SET "));
        for (i, k) in keys.iter().enumerate() {
            let c = by_name[k.as_str()];
            if c.generated {
                return Err(invalid(format!("column {k:?} is generated and cannot be set")));
            }
            let b = decode_value(&up.set[*k], c, d)?;
            if i > 0 {
                s.raw(", ");
            }
            s.raw(&format!("{} = ", quote_ident(d, k)));
            if matches!(b, Bind::Default) && d == Driver::Sqlite {
                // SQLite has no DEFAULT keyword in UPDATE: use the declared default
                s.raw(c.default.as_deref().unwrap_or("NULL"));
                continue;
            }
            s.val(d, b, c);
        }
        pk_where(d, cols, &up.pk, &mut s.params, &mut s.display, &mut s.sql)?;
        out.push(s);
    }
    for ins in &cs.inserts {
        let keys = sorted_keys(&ins.values, &by_name)?;
        let mut vals = vec![];
        for k in keys {
            let c = by_name[k.as_str()];
            if c.generated {
                return Err(invalid(format!("column {k:?} is generated and cannot be set")));
            }
            let b = decode_value(&ins.values[k], c, d)?;
            if matches!(b, Bind::Default) && d == Driver::Sqlite {
                continue; // omitted column gets its default
            }
            vals.push((c, b));
        }
        let mut s = Stmt::new(false);
        s.raw(&format!("INSERT INTO {name}"));
        if vals.is_empty() {
            s.raw(if d == Driver::Mysql { " () VALUES ()" } else { " DEFAULT VALUES" });
        } else {
            let names: Vec<String> = vals.iter().map(|(c, _)| quote_ident(d, &c.name)).collect();
            s.raw(&format!(" ({}) VALUES (", names.join(", ")));
            for (i, (c, b)) in vals.into_iter().enumerate() {
                if i > 0 {
                    s.raw(", ");
                }
                s.val(d, b, c);
            }
            s.raw(")");
        }
        out.push(s);
    }
    Ok(out)
}

pub(crate) fn preview(pool: &Pool, cs: &ChangeSet, cols: &[Column]) -> Result<Vec<String>> {
    Ok(build(pool, cs, cols)?.into_iter().map(|s| format!("{};", s.display)).collect())
}

fn begin(d: Driver) -> &'static str {
    match d {
        Driver::Mysql => "START TRANSACTION",
        _ => "BEGIN",
    }
}

/// Runs the change set in one transaction. Each UPDATE/DELETE must hit exactly one row,
/// otherwise everything is rolled back. DB failures are reported in the result.
pub(crate) fn apply(pool: &Arc<Pool>, cs: &ChangeSet, cols: &[Column]) -> Result<ApplyResult> {
    if pool.read_only {
        return Err(err(ErrorCode::ReadOnly, format!("connection {:?} is read-only", pool.cfg.name)));
    }
    let stmts = build(pool, cs, cols)?;
    let mut res = ApplyResult { statements: stmts.iter().map(|s| format!("{};", s.display)).collect(), ..Default::default() };
    if stmts.is_empty() {
        res.ok = true;
        return Ok(res);
    }
    let start = Instant::now();
    let mut c = pool.get()?;
    c.batch(begin(pool.driver))?;
    let mut total = 0i64;
    for (i, s) in stmts.iter().enumerate() {
        let r = c.exec(&s.sql, &s.params);
        let failure = match r {
            Err(e) => Some(e.message),
            Ok(out) => {
                let n = out.affected.unwrap_or(0) as i64;
                if s.expect_one && n != 1 {
                    let verb = s.display.split(' ').next().unwrap_or("");
                    Some(if n == 0 {
                        format!("{verb} matched no row (expected exactly 1): the row was changed or deleted in the meantime")
                    } else {
                        format!("{verb} matched {n} rows (expected exactly 1): the primary key is not unique")
                    })
                } else {
                    total += n;
                    None
                }
            }
        };
        if let Some(msg) = failure {
            if c.batch("ROLLBACK").is_err() {
                c.discard();
            }
            res.ok = false;
            res.failed_index = Some(i);
            res.executed = i;
            res.error = msg;
            res.duration_ms = elapsed_ms(start);
            return Ok(res);
        }
    }
    if let Err(e) = c.batch("COMMIT") {
        let _ = c.batch("ROLLBACK");
        c.discard();
        // no statement failed and nothing was kept, unless the connection dropped while the
        // COMMIT was on its way: then the server may have committed
        res.failed_index = None;
        res.executed = 0;
        res.error = commit_error(&e);
        res.duration_ms = elapsed_ms(start);
        return Ok(res);
    }
    res.ok = true;
    res.executed = stmts.len();
    res.rows_affected = total;
    res.duration_ms = elapsed_ms(start);
    Ok(res)
}

/// Renders rows as INSERT or UPDATE statements. `cols`: table metadata (empty for ad-hoc results).
pub(crate) fn rows_as_sql(pool: &Pool, req: &CopySqlRequest, cols: &[Column]) -> Result<String> {
    let d = pool.driver;
    if req.columns.is_empty() {
        return Err(invalid("columns are required"));
    }
    let by_name: HashMap<&str, &Column> = cols.iter().map(|c| (c.name.as_str(), c)).collect();
    let col_for = |name: &str, sample: &Value| -> Column {
        if let Some(c) = by_name.get(name) {
            return (*c).clone();
        }
        let kind = match sample {
            Value::Int { .. } | Value::Float { .. } => ValueKind::Float,
            Value::Bool { .. } => ValueKind::Bool,
            Value::Binary { .. } => ValueKind::Binary,
            _ => ValueKind::String,
        };
        Column { name: name.into(), kind, ..Default::default() }
    };
    let name = if !req.schema.is_empty() && req.schema != pool.default_schema {
        qualified(d, &req.schema, &req.table)
    } else {
        quote_ident(d, &req.table)
    };
    let mut b = String::new();
    match req.kind.as_str() {
        "insert" | "" => {
            let q: Vec<String> = req.columns.iter().map(|c| quote_ident(d, c)).collect();
            for row in &req.rows {
                if row.len() != req.columns.len() {
                    return Err(invalid(format!("row has {} values, expected {}", row.len(), req.columns.len())));
                }
                let mut vals = vec![];
                for (i, v) in row.iter().enumerate() {
                    let c = col_for(&req.columns[i], v);
                    vals.push(literal(d, &decode_value(v, &c, d)?, &c));
                }
                b.push_str(&format!("INSERT INTO {name} ({}) VALUES ({});\n", q.join(", "), vals.join(", ")));
            }
        }
        "update" => {
            let mut pk_cols = req.pk_cols.clone();
            if pk_cols.is_empty() {
                pk_cols = crate::query::sorted_pk(cols).iter().map(|c| c.name.clone()).collect();
            }
            if pk_cols.is_empty() {
                return Err(err(ErrorCode::NoPrimaryKey, "no primary key: cannot build UPDATE statements"));
            }
            for k in &pk_cols {
                if !req.columns.contains(k) {
                    return Err(invalid(format!("primary key column {k:?} is not among the copied columns")));
                }
            }
            for row in &req.rows {
                if row.len() != req.columns.len() {
                    return Err(invalid(format!("row has {} values, expected {}", row.len(), req.columns.len())));
                }
                let (mut sets, mut conds) = (vec![], vec![]);
                for (i, cn) in req.columns.iter().enumerate() {
                    let c = col_for(cn, &row[i]);
                    let part = format!("{} = {}", quote_ident(d, cn), literal(d, &decode_value(&row[i], &c, d)?, &c));
                    if pk_cols.contains(cn) {
                        conds.push(part);
                    } else {
                        sets.push(part);
                    }
                }
                if sets.is_empty() {
                    continue;
                }
                b.push_str(&format!("UPDATE {name} SET {} WHERE {};\n", sets.join(", "), conds.join(" AND ")));
            }
        }
        k => return Err(invalid(format!("unknown kind {k:?} (insert|update)"))),
    }
    Ok(b)
}

// ---------------------------------------------------------------------------
// Structure changes

fn valid_enum(t: &str) -> bool {
    let lower = t.to_lowercase();
    let rest = if lower.starts_with("enum(") {
        &t[5..]
    } else if lower.starts_with("set(") {
        &t[4..]
    } else {
        return false;
    };
    let Some(inner) = rest.trim_end().strip_suffix(')') else { return false };
    let b = inner.as_bytes();
    let mut i = 0;
    let mut items = 0;
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] != b'\'' {
            return false;
        }
        i += 1;
        loop {
            if i >= b.len() || b[i] == b'\\' {
                return false;
            }
            if b[i] == b'\'' {
                if i + 1 < b.len() && b[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                i += 1;
                break;
            }
            i += 1;
        }
        items += 1;
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            return items > 0;
        }
        if b[i] != b',' {
            return false;
        }
        i += 1;
    }
}

/// Conservative check of a user-typed column type (it cannot be bound as a parameter).
pub(crate) fn valid_type(t: &str) -> bool {
    let t = t.trim();
    if valid_enum(t) {
        return true;
    }
    let b = t.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return false;
    }
    let mut i = 0;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b' ') {
        i += 1;
    }
    if i < b.len() && b[i] == b'(' {
        let Some(close) = t[i..].find(')') else { return false };
        let inner = &t[i + 1..i + close];
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.is_empty() || parts.len() > 2 || parts.iter().any(|p| p.trim().is_empty() || !p.trim().chars().all(|c| c.is_ascii_digit())) {
            return false;
        }
        i += close + 1;
        let mut rest = &t[i..];
        loop {
            let mut matched = false;
            for w in [" unsigned", " zerofill", " with time zone", " without time zone", " varying"] {
                if rest.len() >= w.len() && rest[..w.len()].eq_ignore_ascii_case(w) {
                    rest = &rest[w.len()..];
                    matched = true;
                }
            }
            if !matched {
                break;
            }
        }
        return rest.is_empty() || rest == "[]";
    }
    let rest = &t[i..];
    rest.is_empty() || rest == "[]"
}

fn valid_default(e: &str) -> bool {
    !(e.contains(';') || e.contains("--") || e.contains("/*") || e.contains("*/"))
        && e.matches('\'').count() % 2 == 0
        && e.matches('"').count() % 2 == 0
}

pub(crate) fn structure_statements(pool: &Pool, ch: &StructureChange, cols: &[Column], indexes: &[Index]) -> Result<Vec<String>> {
    if cols.is_empty() {
        return Err(not_found(format!("table {} not found", ch.table)));
    }
    let d = pool.driver;
    let schema = pool.schema(&ch.schema);
    let table = qualified(d, &schema, &ch.table);
    let known = |c: &str| cols.iter().any(|x| x.name == c);
    let mut out = vec![];
    for name in &ch.drop_indexes {
        let ix = indexes.iter().find(|i| &i.name == name).ok_or_else(|| invalid(format!("unknown index {name:?}")))?;
        out.push(match d {
            Driver::Mysql if ix.primary => format!("ALTER TABLE {table} DROP PRIMARY KEY"),
            Driver::Mysql => format!("ALTER TABLE {table} DROP INDEX {}", quote_ident(d, name)),
            Driver::Postgres if ix.constraint => format!("ALTER TABLE {table} DROP CONSTRAINT {}", quote_ident(d, name)),
            Driver::Postgres => format!("DROP INDEX {}", qualified(d, &schema, name)),
            Driver::Sqlite if ix.primary => return Err(invalid("SQLite cannot drop a primary key")),
            Driver::Sqlite => format!("DROP INDEX {}", qualified(d, &schema, name)),
        });
    }
    for c in &ch.drop_columns {
        if !known(c) {
            return Err(invalid(format!("unknown column {c:?}")));
        }
        out.push(format!("ALTER TABLE {table} DROP COLUMN {}", quote_ident(d, c)));
    }
    for (o, n) in &ch.rename_columns {
        let n = n.trim();
        if !known(o) {
            return Err(invalid(format!("unknown column {o:?}")));
        }
        if n.is_empty() || n == o {
            continue;
        }
        out.push(format!("ALTER TABLE {table} RENAME COLUMN {} TO {}", quote_ident(d, o), quote_ident(d, n)));
    }
    for c in &ch.add_columns {
        let name = c.name.trim();
        if name.is_empty() {
            return Err(invalid("new column needs a name"));
        }
        if known(name) {
            return Err(invalid(format!("column {name:?} already exists")));
        }
        if !valid_type(&c.type_name) {
            return Err(invalid(format!("invalid column type {:?}", c.type_name)));
        }
        let mut s = format!("ALTER TABLE {table} ADD COLUMN {} {}", quote_ident(d, name), c.type_name.trim());
        if !c.nullable {
            s.push_str(" NOT NULL");
        }
        if let Some(def) = c.default.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
            if !valid_default(def) {
                return Err(invalid(format!("invalid default expression {def:?}")));
            }
            s.push_str(&format!(" DEFAULT {def}"));
        }
        if !c.after.is_empty() && d == Driver::Mysql {
            if !known(&c.after) {
                return Err(invalid(format!("unknown column {:?}", c.after)));
            }
            s.push_str(&format!(" AFTER {}", quote_ident(d, &c.after)));
        }
        out.push(s);
    }
    Ok(out.into_iter().map(|s| s + ";").collect())
}

fn commit_error(e: &crate::error::Error) -> String {
    if crate::conn::is_conn_lost(e) {
        format!("commit failed: {e}. The connection was lost during COMMIT, so the changes may have been saved: reload to check before applying them again.")
    } else {
        format!("commit failed: {e}")
    }
}

/// Runs DDL. Postgres / SQLite: one transaction. MySQL DDL auto-commits: statement by statement,
/// stopping at the first failure.
pub(crate) fn apply_structure(pool: &Arc<Pool>, stmts: Vec<String>) -> Result<ApplyResult> {
    if pool.read_only {
        return Err(err(ErrorCode::ReadOnly, format!("connection {:?} is read-only", pool.cfg.name)));
    }
    let start = Instant::now();
    let mut res = ApplyResult { statements: stmts.clone(), ..Default::default() };
    let mut c = pool.get()?;
    let tx = pool.driver != Driver::Mysql;
    if tx {
        c.batch("BEGIN")?;
    }
    for (i, s) in stmts.iter().enumerate() {
        if let Err(e) = c.exec(s.trim_end_matches(';'), &[]) {
            let mut msg = e.message;
            if tx {
                let _ = c.batch("ROLLBACK");
            } else if i > 0 {
                msg.push_str(&format!(" (MySQL DDL is not transactional: the {i} statement(s) before this one were applied)"));
            }
            res.failed_index = Some(i);
            res.executed = i;
            res.error = msg;
            res.duration_ms = elapsed_ms(start);
            return Ok(res);
        }
    }
    if tx {
        if let Err(e) = c.batch("COMMIT") {
            // like apply(): don't hand a connection with an open transaction back to the pool
            let _ = c.batch("ROLLBACK");
            c.discard();
            res.error = commit_error(&e);
            res.duration_ms = elapsed_ms(start);
            return Ok(res);
        }
    }
    res.ok = true;
    res.executed = stmts.len();
    res.duration_ms = elapsed_ms(start);
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types() {
        for t in ["varchar(255)", "int unsigned", "decimal(20, 4)", "timestamp(3) with time zone", "text[]", "enum('a','b''c')", "double precision"] {
            assert!(valid_type(t), "{t}");
        }
        for t in ["int; drop table x", "varchar(x)", "enum('a\\')", "(int)", ""] {
            assert!(!valid_type(t), "{t}");
        }
        assert!(valid_default("'x'"));
        assert!(!valid_default("1; drop"));
    }
}
