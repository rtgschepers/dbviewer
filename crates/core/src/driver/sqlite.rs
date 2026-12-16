//! SQLite (rusqlite, bundled).
use super::{Cell, Conn, Outcome, Param, RawCol, Sink, kind_from_type, quote_ident};
use crate::error::{Error, ErrorCode, Result};
use crate::model::*;
use crate::util::{err, expand_home, not_found};
use rusqlite::OpenFlags;
use rusqlite::types::ValueRef;
use std::collections::HashMap;

pub(crate) struct LiteConn {
    pub conn: rusqlite::Connection,
}

fn to_sql_value(p: &Param) -> rusqlite::types::Value {
    use rusqlite::types::Value as V;
    match p {
        Param::Null => V::Null,
        Param::Int(i) => V::Integer(*i),
        Param::Float(f) => V::Real(*f),
        Param::Text(s) => V::Text(s.clone()),
        Param::Bytes(b) => V::Blob(b.clone()),
    }
}

fn cell_of(v: ValueRef) -> Cell {
    match v {
        ValueRef::Null => Cell::Null,
        ValueRef::Integer(i) => Cell::Int(i),
        ValueRef::Real(f) => Cell::Float(f),
        // invalid UTF-8 in a TEXT value: keep the bytes instead of replacing them
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            Ok(s) => Cell::Text(s.to_string()),
            Err(_) => Cell::Bytes(t.to_vec()),
        },
        ValueRef::Blob(b) => Cell::Bytes(b.to_vec()),
    }
}

impl LiteConn {
    pub fn connect(cfg: &ConnectionConfig, read_only: bool) -> Result<LiteConn> {
        let path = expand_home(cfg.file_path.trim());
        if !std::path::Path::new(&path).exists() {
            return Err(err(ErrorCode::Invalid, format!("SQLite file not found: {path}")));
        }
        let flags = if read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
        };
        let conn = rusqlite::Connection::open_with_flags(&path, flags)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let _ = conn.pragma_update(None, "foreign_keys", 1);
        if read_only {
            conn.pragma_update(None, "query_only", 1)?;
        }
        for (k, v) in &cfg.params {
            // extra params are applied as PRAGMAs (e.g. {"cache_size": "-20000"})
            if k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                let _ = conn.pragma_update(None, k, v);
            }
        }
        Ok(LiteConn { conn })
    }

    pub fn query(&mut self, sql: &str, params: &[Param], sink: &mut dyn Sink) -> Result<Outcome> {
        let mut stmt = self.conn.prepare(sql)?;
        let vals: Vec<rusqlite::types::Value> = params.iter().map(to_sql_value).collect();
        let n = stmt.column_count();
        if n == 0 {
            let affected = stmt.execute(rusqlite::params_from_iter(vals.iter()))?;
            return Ok(Outcome {
                has_result_set: false,
                affected: Some(affected as u64),
                stopped: false,
            });
        }
        let mut cols: Vec<RawCol> = stmt
            .columns()
            .iter()
            .map(|c| {
                let decl = c.decl_type().unwrap_or("").to_string();
                RawCol {
                    name: c.name().to_string(),
                    kind: if decl.is_empty() { ValueKind::Other } else { kind(&decl) },
                    type_name: decl.to_lowercase(),
                    float4: false,
                    nullable: true,
                }
            })
            .collect();
        let mut rows = stmt.query(rusqlite::params_from_iter(vals.iter()))?;
        let mut first = true;
        let mut stopped = false;
        loop {
            let row = match rows.next() {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(e) => return Err(e.into()),
            };
            let cells: Vec<Cell> = (0..n).map(|i| row.get_ref(i).map(cell_of).unwrap_or(Cell::Null)).collect();
            if first {
                // columns without a declared type (expressions): take the kind of the first value
                for (c, v) in cols.iter_mut().zip(&cells) {
                    if c.type_name.is_empty() {
                        c.kind = match v {
                            Cell::Int(_) => ValueKind::Int,
                            Cell::Float(_) => ValueKind::Float,
                            Cell::Text(_) => ValueKind::String,
                            Cell::Bytes(_) => ValueKind::Binary,
                            _ => ValueKind::Other,
                        };
                    }
                }
                sink.columns(&cols);
                first = false;
            }
            if !sink.row(cells)? {
                stopped = true;
                break;
            }
        }
        if first {
            sink.columns(&cols);
        }
        Ok(Outcome { has_result_set: true, affected: None, stopped })
    }

    pub fn batch(&mut self, sql: &str) -> Result<()> {
        self.conn.execute_batch(sql)?;
        Ok(())
    }

    pub fn interrupt_handle(&self) -> rusqlite::InterruptHandle {
        self.conn.get_interrupt_handle()
    }
}

/// SQLite type affinity rules, common declared names first.
pub(crate) fn kind(t: &str) -> ValueKind {
    let k = kind_from_type(t);
    if k != ValueKind::Other {
        return k;
    }
    let u = t.to_uppercase();
    if u.contains("INT") {
        ValueKind::Int
    } else if u.contains("CHAR") || u.contains("CLOB") || u.contains("TEXT") {
        ValueKind::Text
    } else if u.contains("BLOB") || u.is_empty() {
        ValueKind::Other
    } else if u.contains("REAL") || u.contains("FLOA") || u.contains("DOUB") {
        ValueKind::Float
    } else {
        ValueKind::Other
    }
}

// ---------------------------------------------------------------------------
// Metadata

fn schema_or_main(s: &str) -> String {
    if s.is_empty() { "main".into() } else { s.to_string() }
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub(crate) fn server_version(c: &mut Conn) -> Result<String> {
    let v = c.first("SELECT sqlite_version()", &[])?.map(|r| r[0].s()).unwrap_or_default();
    Ok(format!("SQLite {v}"))
}

pub(crate) fn schemas(c: &mut Conn) -> Result<Vec<SchemaInfo>> {
    let rows = c.rows("SELECT name FROM pragma_database_list ORDER BY seq", &[])?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let n = r[0].s();
            SchemaInfo { is_default: n == "main", is_system: n == "temp", name: n }
        })
        .collect())
}

pub(crate) fn tables(c: &mut Conn, schema: &str) -> Result<Vec<Table>> {
    let schema = schema_or_main(schema);
    let qs = quote_ident(Driver::Sqlite, &schema);
    let rows = c.rows(
        &format!(
            "SELECT name, type FROM {qs}.sqlite_master WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name"
        ),
        &[],
    )?;
    let mut out: Vec<Table> = rows
        .into_iter()
        .map(|r| Table {
            schema: schema.clone(),
            name: r[0].s(),
            kind: if r[1].s() == "view" { TableKind::View } else { TableKind::Table },
            est_rows: -1,
            size_bytes: -1,
            comment: String::new(),
        })
        .collect();
    if let Ok(st) = c.rows(&format!("SELECT tbl, MAX(CAST(stat AS INTEGER)) FROM {qs}.sqlite_stat1 GROUP BY tbl"), &[]) {
        let est: HashMap<String, i64> = st.into_iter().map(|r| (r[0].s(), r[1].i())).collect();
        for t in &mut out {
            if let Some(n) = est.get(&t.name) {
                t.est_rows = *n;
            }
        }
    }
    Ok(out)
}

fn base_type(t: &str) -> &str {
    match t.find(['(', ' ']) {
        Some(i) if i > 0 => &t[..i],
        _ => t,
    }
}

fn scan_columns(rows: Vec<Vec<Cell>>, out: &mut HashMap<String, Vec<Column>>) {
    for r in rows {
        let table = r[0].s();
        let name = r[2].s();
        let typ = r[3].s();
        let notnull = r[4].i();
        let pk = r[6].i();
        let hidden = r[7].i();
        let list = out.entry(table).or_default();
        let mut col = Column {
            name,
            ordinal: list.len() as i32 + 1,
            data_type: base_type(&typ).to_lowercase(),
            kind: kind(&typ),
            type_name: typ.clone(),
            nullable: notnull == 0 && pk == 0,
            default: r[5].opt_s(),
            pk: pk > 0,
            pk_ordinal: pk as i32,
            generated: hidden == 2 || hidden == 3,
            ..Default::default()
        };
        if col.type_name.is_empty() {
            col.type_name = "ANY".into();
            col.kind = ValueKind::Other;
        }
        list.push(col);
    }
}

pub(crate) fn columns(c: &mut Conn, schema: &str) -> Result<HashMap<String, Vec<Column>>> {
    let schema = schema_or_main(schema);
    let qs = quote_ident(Driver::Sqlite, &schema);
    let sl = lit(&schema);
    let mut out: HashMap<String, Vec<Column>> = HashMap::new();
    let bulk = c.rows(
        &format!(
            r#"SELECT m.name, p.cid, p.name, p.type, p."notnull", p.dflt_value, p.pk, p.hidden
FROM {qs}.sqlite_master m JOIN pragma_table_xinfo(m.name, {sl}) p
WHERE m.type IN ('table', 'view') AND m.name NOT LIKE 'sqlite\_%' ESCAPE '\'
ORDER BY m.name, p.cid"#
        ),
        &[],
    );
    match bulk {
        Ok(rows) => scan_columns(rows, &mut out),
        Err(_) => {
            // a broken view fails the bulk join: one pragma per table
            let names = c.rows(
                &format!(
                    "SELECT name FROM {qs}.sqlite_master WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name"
                ),
                &[],
            )?;
            for n in names {
                let t = n[0].s();
                match c.rows(
                    r#"SELECT ?, p.cid, p.name, p.type, p."notnull", p.dflt_value, p.pk, p.hidden FROM pragma_table_xinfo(?, ?) p ORDER BY p.cid"#,
                    &[t.clone().into(), t.clone().into(), schema.clone().into()],
                ) {
                    Ok(rows) => scan_columns(rows, &mut out),
                    Err(_) => {}
                }
                out.entry(t).or_default();
            }
        }
    }
    for cols in out.values_mut() {
        let pk_count = cols.iter().filter(|c| c.pk).count();
        if pk_count == 1 {
            for col in cols.iter_mut() {
                if col.pk && col.type_name.eq_ignore_ascii_case("INTEGER") {
                    col.auto_increment = true;
                }
            }
        }
    }
    let to = fk_to(&sl);
    if let Ok(fks) = c.rows(
        &format!(
            r#"SELECT m.name, f."from", f."table", {to} FROM {qs}.sqlite_master m
JOIN pragma_foreign_key_list(m.name, {sl}) f
WHERE m.type = 'table' AND (SELECT COUNT(*) FROM pragma_foreign_key_list(m.name, {sl}) f2 WHERE f2.id = f.id) = 1"#
        ),
        &[],
    ) {
        for r in fks {
            let (t, from, rt, to) = (r[0].s(), r[1].s(), r[2].s(), r[3].s());
            if let Some(cols) = out.get_mut(&t) {
                if let Some(col) = cols.iter_mut().find(|c| c.name == from && c.fk.is_none()) {
                    col.fk = Some(FkRef { schema: schema.clone(), table: rt, column: to });
                }
            }
        }
    }
    Ok(out)
}

pub(crate) fn indexes(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<Index>> {
    let schema = schema_or_main(schema);
    let list = c.rows(
        r#"SELECT name, "unique", origin, partial FROM pragma_index_list(?, ?) ORDER BY seq"#,
        &[table.into(), schema.clone().into()],
    )?;
    let mut out = vec![];
    let mut has_pk = false;
    for r in list {
        let name = r[0].s();
        let cols: Vec<String> = c
            .rows("SELECT name FROM pragma_index_info(?, ?) ORDER BY seqno", &[name.clone().into(), schema.clone().into()])?
            .into_iter()
            .map(|r| r[0].opt_s().unwrap_or_else(|| "<expression>".into()))
            .collect();
        let mut idx = Index {
            name: name.clone(),
            columns: cols,
            unique: r[1].i() == 1,
            primary: r[2].s() == "pk",
            method: "btree".into(),
            ..Default::default()
        };
        if r[3].i() == 1 {
            if let Some(row) = c.first(
                &format!("SELECT sql FROM {}.sqlite_master WHERE type = 'index' AND name = ?", quote_ident(Driver::Sqlite, &schema)),
                &[name.into()],
            )? {
                idx.where_clause = partial_where(&row[0].s());
            }
        }
        has_pk |= idx.primary;
        out.push(idx);
    }
    if !has_pk {
        if let Ok(cols) = columns(c, &schema) {
            let mut pk: Vec<&Column> = cols.get(table).map(|v| v.iter().filter(|c| c.pk).collect()).unwrap_or_default();
            pk.sort_by_key(|c| c.pk_ordinal);
            if !pk.is_empty() {
                out.insert(
                    0,
                    Index {
                        name: "PRIMARY".into(),
                        columns: pk.iter().map(|c| c.name.clone()).collect(),
                        unique: true,
                        primary: true,
                        method: "rowid".into(),
                        ..Default::default()
                    },
                );
            }
        }
    }
    Ok(out)
}

fn fk_action(s: String) -> String {
    if s.is_empty() { "NO ACTION".into() } else { s }
}

/// The referenced column of `pragma_foreign_key_list` row `f`: `to` is NULL for
/// `REFERENCES parent` without a column list, which means the parent's primary key (column
/// `seq` of a multi-column key). `schema_sql`: the schema as SQL (a literal or parameter).
fn fk_to(schema_sql: &str) -> String {
    format!(r#"COALESCE(f."to", (SELECT p.name FROM pragma_table_info(f."table", {schema_sql}) p WHERE p.pk = f.seq + 1))"#)
}

fn scan_fks(rows: Vec<Vec<Cell>>, schema: &str, owner_col: bool, table: &str) -> Vec<ForeignKey> {
    let mut out: Vec<ForeignKey> = vec![];
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for r in rows {
        let (owner, r) = if owner_col { (r[0].s(), &r[1..]) } else { (table.to_string(), &r[..]) };
        let id = r[0].i();
        let key = format!("{owner}\x00{id}");
        let i = *by_id.entry(key).or_insert_with(|| {
            out.push(ForeignKey {
                name: format!("{owner}_fk_{id}"),
                schema: schema.into(),
                table: owner.clone(),
                ref_schema: schema.into(),
                ref_table: r[1].s(),
                on_update: fk_action(r[4].s()),
                on_delete: fk_action(r[5].s()),
                ..Default::default()
            });
            out.len() - 1
        });
        out[i].columns.push(r[2].s());
        out[i].ref_columns.push(r[3].s());
    }
    out
}

pub(crate) fn foreign_keys(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<ForeignKey>> {
    let schema = schema_or_main(schema);
    let rows = c.rows(
        &format!(r#"SELECT id, "table", "from", {}, on_update, on_delete FROM pragma_foreign_key_list(?1, ?2) f ORDER BY id, seq"#, fk_to("?2")),
        &[table.into(), schema.clone().into()],
    )?;
    Ok(scan_fks(rows, &schema, false, table))
}

pub(crate) fn referenced_by(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<ForeignKey>> {
    let schema = schema_or_main(schema);
    let rows = c.rows(
        &format!(
            r#"SELECT m.name, f.id, f."table", f."from", {}, f.on_update, f.on_delete
FROM {}.sqlite_master m JOIN pragma_foreign_key_list(m.name, {}) f
WHERE m.type = 'table' AND f."table" = ? COLLATE NOCASE ORDER BY m.name, f.id, f.seq"#,
            fk_to(&lit(&schema)),
            quote_ident(Driver::Sqlite, &schema),
            lit(&schema)
        ),
        &[table.into()],
    )?;
    Ok(scan_fks(rows, &schema, true, table))
}

pub(crate) fn triggers(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<Trigger>> {
    let schema = schema_or_main(schema);
    let rows = c.rows(
        &format!(
            "SELECT name, sql FROM {}.sqlite_master WHERE type = 'trigger' AND tbl_name = ? ORDER BY name",
            quote_ident(Driver::Sqlite, &schema)
        ),
        &[table.into()],
    )?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let def = r[1].s();
            let (timing, event) = parse_trigger(&def);
            Trigger { name: r[0].s(), timing, event, definition: def }
        })
        .collect())
}

/// CREATE [TEMP] TRIGGER [IF NOT EXISTS] name [BEFORE|AFTER|INSTEAD OF] INSERT|DELETE|UPDATE
/// The predicate of a partial index (`CREATE INDEX … WHERE <pred>`): from the first
/// top-level WHERE keyword, found by the tokenizer (not inside a literal or parentheses).
fn partial_where(def: &str) -> String {
    let toks = crate::sqltok::tokenize(Driver::Sqlite, def).tokens;
    let mut depth = 0i32;
    for t in &toks {
        match t.text.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ if depth == 0 && t.is("where") => return def[t.end..].trim().to_string(),
            _ => {}
        }
    }
    String::new()
}

fn parse_trigger(def: &str) -> (String, String) {
    let toks = crate::sqltok::tokenize(Driver::Sqlite, def).tokens;
    let words: Vec<String> = toks.iter().map(|t| t.lower.clone()).collect();
    let Some(ti) = words.iter().position(|w| w == "trigger") else {
        return ("BEFORE".into(), String::new());
    };
    let mut i = ti + 1;
    if words.get(i).map(String::as_str) == Some("if") {
        i += 3;
    }
    i += 1; // name
    if words.get(i + 1).map(String::as_str) == Some(".") {
        i += 2;
    }
    let mut timing = "BEFORE".to_string();
    match words.get(i).map(String::as_str) {
        Some("before") => {
            i += 1;
        }
        Some("after") => {
            timing = "AFTER".into();
            i += 1;
        }
        Some("instead") => {
            timing = "INSTEAD OF".into();
            i += 2;
        }
        _ => {}
    }
    let event = match words.get(i).map(String::as_str) {
        Some(e @ ("insert" | "delete" | "update")) => e.to_uppercase(),
        _ => String::new(),
    };
    (timing, event)
}

pub(crate) fn ddl(c: &mut Conn, schema: &str, table: &str) -> Result<String> {
    let schema = schema_or_main(schema);
    let rows = c.rows(
        &format!(
            "SELECT type, sql FROM {}.sqlite_master WHERE tbl_name = ? AND sql IS NOT NULL
ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'view' THEN 0 WHEN 'index' THEN 1 ELSE 2 END, name",
            quote_ident(Driver::Sqlite, &schema)
        ),
        &[table.into()],
    )?;
    if rows.is_empty() {
        return Err(not_found(format!("table {table} not found")));
    }
    let parts: Vec<String> = rows.into_iter().map(|r| format!("{};", r[1].s().trim())).collect();
    Ok(parts.join("\n\n") + "\n")
}

impl From<rusqlite::types::FromSqlError> for Error {
    fn from(e: rusqlite::types::FromSqlError) -> Self {
        Error::db(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_index_predicates() {
        assert_eq!(partial_where("CREATE INDEX i ON t(a) WHERE a > 0"), "a > 0");
        assert_eq!(partial_where("CREATE INDEX i ON t(a) WHERE b = ' WHERE '"), "b = ' WHERE '");
        assert_eq!(partial_where("CREATE INDEX \"ŉx\" ON t(a)\nwhere a > 0"), "a > 0");
        assert_eq!(partial_where("CREATE INDEX i ON t(a)"), "");
    }

    #[test]
    fn fk_without_column_list_points_at_the_parent_key() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE parent (id INTEGER PRIMARY KEY, x TEXT);
             CREATE TABLE child (pid INTEGER REFERENCES parent, other INTEGER REFERENCES parent(id));",
        )
        .unwrap();
        let mut c = Conn::Lite(LiteConn { conn });
        let fks = foreign_keys(&mut c, "main", "child").unwrap();
        assert_eq!(fks.len(), 2);
        assert!(fks.iter().all(|f| f.ref_columns == vec!["id".to_string()]), "{fks:?}");
        let refs = referenced_by(&mut c, "main", "parent").unwrap();
        assert!(refs.iter().all(|f| f.ref_columns == vec!["id".to_string()]), "{refs:?}");
        let cols = columns(&mut c, "main").unwrap();
        let pid = cols["child"].iter().find(|c| c.name == "pid").unwrap();
        assert_eq!(pid.fk.as_ref().map(|f| f.column.as_str()), Some("id"));
    }
}
