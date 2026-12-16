//! Database connections for the three engines behind one small API: streaming queries,
//! statements, metadata. Values come back as `Cell`s and are encoded into `model::Value` by
//! `encode` using the column's value kind.
use crate::error::Result;
use crate::model::*;

pub(crate) mod mysql;
pub(crate) mod postgres;
pub(crate) mod sqlite;

/// A bound parameter.
#[derive(Clone, Debug)]
pub(crate) enum Param {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl From<&str> for Param {
    fn from(s: &str) -> Self {
        Param::Text(s.to_string())
    }
}
impl From<String> for Param {
    fn from(s: String) -> Self {
        Param::Text(s)
    }
}

/// A raw value as read from the database.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Cell {
    Null,
    Int(i64),
    UInt(u64),
    Float(f64),
    F32(f32),
    Bool(bool),
    Text(String),
    Bytes(Vec<u8>),
}

impl Cell {
    pub fn s(&self) -> String {
        match self {
            Cell::Null => String::new(),
            Cell::Int(i) => i.to_string(),
            Cell::UInt(u) => u.to_string(),
            Cell::Float(f) => f.to_string(),
            Cell::F32(f) => f.to_string(),
            Cell::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Cell::Text(t) => t.clone(),
            Cell::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
        }
    }
    pub fn opt_s(&self) -> Option<String> {
        if matches!(self, Cell::Null) { None } else { Some(self.s()) }
    }
    pub fn i(&self) -> i64 {
        match self {
            Cell::Int(i) => *i,
            Cell::UInt(u) => *u as i64,
            Cell::Float(f) => *f as i64,
            Cell::F32(f) => *f as i64,
            Cell::Bool(b) => *b as i64,
            Cell::Text(_) | Cell::Bytes(_) => {
                let s = self.s();
                s.trim().parse::<i64>().or_else(|_| s.trim().parse::<f64>().map(|f| f as i64)).unwrap_or(0)
            }
            Cell::Null => 0,
        }
    }
    pub fn opt_i(&self) -> Option<i64> {
        if matches!(self, Cell::Null) { None } else { Some(self.i()) }
    }
    pub fn b(&self) -> bool {
        match self {
            Cell::Bool(b) => *b,
            Cell::Null => false,
            Cell::Text(t) => matches!(t.as_str(), "t" | "true" | "1" | "YES" | "yes"),
            other => other.i() != 0,
        }
    }
}

/// Result column as reported by the driver.
#[derive(Clone, Debug, Default)]
pub(crate) struct RawCol {
    pub name: String,
    /// Display type, lowercase.
    pub type_name: String,
    pub kind: ValueKind,
    /// Single precision float (print the shortest f32 form).
    pub float4: bool,
    /// From the result metadata where the protocol has it (MySQL); PostgreSQL and SQLite result
    /// sets don't say, so it is `true` (= may be NULL) there.
    pub nullable: bool,
}

/// What a statement did.
#[derive(Clone, Debug, Default)]
pub(crate) struct Outcome {
    pub has_result_set: bool,
    pub affected: Option<u64>,
    /// The row callback asked to stop before the end of the result (drivers use it while
    /// reading; no caller needs it yet).
    #[allow(dead_code)]
    pub stopped: bool,
}

/// Receives a streamed result. `row` returns false to stop reading.
pub(crate) trait Sink {
    fn columns(&mut self, cols: &[RawCol]);
    fn row(&mut self, cells: Vec<Cell>) -> Result<bool>;
}

/// Collects up to `max` rows (0 = all), then asks to stop (one extra row tells "has more").
pub(crate) struct Collect {
    pub cols: Vec<RawCol>,
    pub rows: Vec<Vec<Cell>>,
    pub max: usize,
    pub has_more: bool,
}

impl Collect {
    pub fn new(max: usize) -> Self {
        Collect { cols: vec![], rows: vec![], max, has_more: false }
    }
}

impl Sink for Collect {
    fn columns(&mut self, cols: &[RawCol]) {
        self.cols = cols.to_vec();
    }
    fn row(&mut self, cells: Vec<Cell>) -> Result<bool> {
        if self.max > 0 && self.rows.len() >= self.max {
            self.has_more = true;
            return Ok(false);
        }
        self.rows.push(cells);
        Ok(true)
    }
}

/// Something that can interrupt a running statement from another thread.
pub(crate) enum CancelHandle {
    Pg(::postgres::CancelToken, postgres::Tls),
    /// MySQL: KILL QUERY <thread id> from another connection of the pool.
    My(u32),
    Lite(rusqlite::InterruptHandle),
}

/// One open database connection.
pub(crate) enum Conn {
    Pg(postgres::PgConn),
    My(mysql::MyConn),
    Lite(sqlite::LiteConn),
}

impl Conn {
    pub fn driver(&self) -> Driver {
        match self {
            Conn::Pg(_) => Driver::Postgres,
            Conn::My(_) => Driver::Mysql,
            Conn::Lite(_) => Driver::Sqlite,
        }
    }

    /// Runs one statement, streaming any result set into `sink`.
    pub fn query(&mut self, sql: &str, params: &[Param], sink: &mut dyn Sink) -> Result<Outcome> {
        match self {
            Conn::Pg(c) => c.query(sql, params, sink),
            Conn::My(c) => c.query(sql, params, sink),
            Conn::Lite(c) => c.query(sql, params, sink),
        }
    }

    /// Runs a statement, returning all rows (metadata queries).
    pub fn rows(&mut self, sql: &str, params: &[Param]) -> Result<Vec<Vec<Cell>>> {
        let mut c = Collect::new(0);
        self.query(sql, params, &mut c)?;
        Ok(c.rows)
    }

    pub fn first(&mut self, sql: &str, params: &[Param]) -> Result<Option<Vec<Cell>>> {
        Ok(self.rows(sql, params)?.into_iter().next())
    }

    /// Runs a statement without a result set (or ignores it).
    pub fn exec(&mut self, sql: &str, params: &[Param]) -> Result<Outcome> {
        let mut c = Collect::new(1);
        self.query(sql, params, &mut c)
    }

    /// Runs a simple statement (SET, BEGIN, ROLLBACK, …).
    pub fn batch(&mut self, sql: &str) -> Result<()> {
        match self {
            Conn::Pg(c) => c.batch(sql),
            Conn::My(c) => c.batch(sql),
            Conn::Lite(c) => c.batch(sql),
        }
    }

    pub fn cancel_handle(&self) -> Option<CancelHandle> {
        match self {
            Conn::Pg(c) => Some(c.cancel_handle()),
            Conn::My(c) => Some(CancelHandle::My(c.thread_id())),
            Conn::Lite(c) => Some(CancelHandle::Lite(c.interrupt_handle())),
        }
    }

    /// The connection is dead (network error, server closed it).
    pub fn is_broken(&self) -> bool {
        match self {
            Conn::Pg(c) => c.is_broken(),
            Conn::My(c) => c.is_broken(),
            Conn::Lite(_) => false,
        }
    }

    pub fn ping(&mut self) -> bool {
        match self {
            Conn::Pg(c) => c.ping(),
            Conn::My(c) => c.ping(),
            Conn::Lite(_) => true,
        }
    }

    /// Turns on what `in_transaction` needs; for console session connections.
    pub fn track_transactions(&mut self) {
        if let Conn::My(c) = self {
            c.track_transactions();
        }
    }

    /// Whether a console session is inside a transaction; an error means the conn should be dropped.
    pub fn in_transaction(&mut self, refresh: bool) -> Result<bool> {
        match self {
            Conn::Pg(c) => Ok(c.tx),
            Conn::My(c) => c.in_transaction(refresh),
            Conn::Lite(c) => Ok(!c.conn.is_autocommit()),
        }
    }

}

pub(crate) fn placeholder(d: Driver, n: usize) -> String {
    match d {
        Driver::Postgres => format!("${n}"),
        _ => "?".into(),
    }
}

pub(crate) fn quote_ident(d: Driver, name: &str) -> String {
    crate::sqltext::quote_ident(d, name)
}

/// schema.table quoted ("" schema = unqualified; sqlite "main" = unqualified).
pub(crate) fn qualified(d: Driver, schema: &str, table: &str) -> String {
    if schema.is_empty() || (d == Driver::Sqlite && schema == "main") {
        quote_ident(d, table)
    } else {
        format!("{}.{}", quote_ident(d, schema), quote_ident(d, table))
    }
}

/// The statement that makes `schema` the session default ("" = none).
pub(crate) fn use_schema(d: Driver, schema: &str) -> String {
    match d {
        Driver::Postgres => format!("SET search_path TO {}", quote_ident(d, schema)),
        Driver::Mysql => format!("USE {}", quote_ident(d, schema)),
        Driver::Sqlite => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Value kinds

/// Shared heuristic mapping of SQL type names to value kinds.
pub(crate) fn kind_from_type(t: &str) -> ValueKind {
    let lt = t.trim().to_lowercase();
    if lt == "tinyint(1)" || lt == "bit(1)" {
        return ValueKind::Bool;
    }
    let mut t = lt.as_str();
    if let Some(i) = t.find(['(', ' ']) {
        if i > 0 {
            let base = &t[..i];
            if !matches!(base, "double" | "character" | "timestamp" | "time" | "bit") {
                t = base;
            }
        }
    }
    if t == "bool" || t == "boolean" {
        return ValueKind::Bool;
    }
    // not interval / point, nor int4range / int8multirange (their values are text like "[1,5)")
    if t.contains("int") && !t.contains("interval") && !t.contains("point") && !t.contains("range") {
        return ValueKind::Int;
    }
    if matches!(t, "serial" | "bigserial" | "smallserial" | "year") {
        return ValueKind::Int;
    }
    if matches!(t, "decimal" | "numeric" | "money") || t.starts_with("decimal") || t.starts_with("numeric") {
        return ValueKind::Decimal;
    }
    if matches!(t, "real" | "float" | "float4" | "float8") || t.starts_with("double") {
        return ValueKind::Float;
    }
    if t == "json" || t == "jsonb" {
        return ValueKind::Json;
    }
    if t == "uuid" {
        return ValueKind::Uuid;
    }
    if t == "date" {
        return ValueKind::Date;
    }
    if t.starts_with("timestamp") || t.starts_with("datetime") || t == "smalldatetime" {
        return ValueKind::DateTime;
    }
    if t.starts_with("time") {
        return ValueKind::Time;
    }
    if t.contains("blob") || t == "bytea" || t.contains("binary") || t == "bit" {
        return ValueKind::Binary;
    }
    if t.contains("text") || t == "clob" {
        return ValueKind::Text;
    }
    if t.contains("char") || matches!(t, "enum" | "set" | "citext" | "name" | "string") {
        return ValueKind::String;
    }
    ValueKind::Other
}

// ---------------------------------------------------------------------------
// Encoding

/// Converts a raw cell into the wire value. `full` disables truncation (cell_value, export).
pub(crate) fn encode(c: Cell, kind: ValueKind, float4: bool, full: bool) -> Value {
    match c {
        Cell::Null => Value::Null,
        Cell::Bytes(b) => {
            if kind == ValueKind::Binary || (kind == ValueKind::Other && std::str::from_utf8(&b).is_err()) {
                encode_binary(b, full)
            } else {
                match String::from_utf8(b) {
                    Ok(s) => encode_string(s, kind, full),
                    Err(e) => encode_binary(e.into_bytes(), full),
                }
            }
        }
        Cell::Text(s) => encode_string(s, kind, full),
        Cell::Int(i) => {
            if kind == ValueKind::Bool && (i == 0 || i == 1) {
                Value::Bool { v: i == 1 }
            } else {
                Value::Int { v: i }
            }
        }
        Cell::UInt(u) => {
            if kind == ValueKind::Bool && (u == 0 || u == 1) {
                Value::Bool { v: u == 1 }
            } else if u <= i64::MAX as u64 {
                Value::Int { v: u as i64 }
            } else {
                Value::Text { v: u.to_string() }
            }
        }
        Cell::Float(f) => {
            if float4 {
                return encode_float(shortest_f32(f as f32));
            }
            if kind == ValueKind::Decimal {
                return Value::Text { v: f.to_string() };
            }
            encode_float(f)
        }
        Cell::F32(f) => encode_float(shortest_f32(f)),
        Cell::Bool(b) => Value::Bool { v: b },
    }
}

fn shortest_f32(f: f32) -> f64 {
    format!("{f}").parse::<f64>().unwrap_or(f as f64)
}

fn encode_float(f: f64) -> Value {
    if f.is_nan() || f.is_infinite() { Value::Text { v: f.to_string() } } else { Value::Float { v: f } }
}

fn encode_binary(b: Vec<u8>, full: bool) -> Value {
    let size = b.len() as u64;
    if !full && b.len() > MAX_CELL_BYTES {
        let mut b = b;
        b.truncate(MAX_CELL_BYTES);
        return Value::Binary { bytes: b, size, truncated: true };
    }
    Value::Binary { bytes: b, size, truncated: false }
}

fn encode_string(s: String, kind: ValueKind, full: bool) -> Value {
    // a value that doesn't parse as its kind (SQLite stores anything anywhere) falls through
    // to the text path below, including its MAX_CELL_BYTES cut
    match kind {
        ValueKind::Int => {
            if let Ok(n) = s.parse::<i64>() {
                return Value::Int { v: n };
            }
        }
        ValueKind::Float => {
            if let Ok(f) = s.parse::<f64>() {
                if f.is_finite() {
                    return Value::Float { v: f };
                }
            }
        }
        ValueKind::Bool if s.len() <= 20 => {
            match s.to_lowercase().as_str() {
                "1" | "t" | "true" | "y" | "yes" | "on" | "\u{1}" => return Value::Bool { v: true },
                "0" | "f" | "false" | "n" | "no" | "off" | "\u{0}" => return Value::Bool { v: false },
                _ => {}
            }
            if let Ok(n) = s.parse::<i64>() {
                return Value::Int { v: n };
            }
        }
        _ => {}
    }
    if !full && s.len() > MAX_CELL_BYTES {
        let size = s.len() as u64;
        let mut cut = MAX_CELL_BYTES;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        let mut s = s;
        s.truncate(cut);
        return Value::LongText { text: s, size };
    }
    Value::Text { v: s }
}

/// Opens one connection. `port_override`: local port of an SSH tunnel.
pub(crate) fn connect(cfg: &ConnectionConfig, password: &str, read_only: bool, tunnel_port: Option<u16>) -> Result<Conn> {
    match cfg.driver {
        Driver::Postgres => Ok(Conn::Pg(postgres::PgConn::connect(cfg, password, read_only, tunnel_port)?)),
        Driver::Mysql => Ok(Conn::My(mysql::MyConn::connect(cfg, password, read_only, tunnel_port)?)),
        Driver::Sqlite => Ok(Conn::Lite(sqlite::LiteConn::connect(cfg, read_only)?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_types_are_not_ints() {
        assert_eq!(kind_from_type("int4range"), ValueKind::Other);
        assert_eq!(kind_from_type("int8multirange"), ValueKind::Other);
        assert_eq!(kind_from_type("integer"), ValueKind::Int);
        assert_eq!(kind_from_type("tinyint(1)"), ValueKind::Bool);
    }

    #[test]
    fn non_numeric_text_in_numeric_columns_is_still_cut() {
        let big = "x".repeat(MAX_CELL_BYTES + 10);
        for k in [ValueKind::Int, ValueKind::Float, ValueKind::Bool] {
            assert!(matches!(encode_string(big.clone(), k, false), Value::LongText { .. }), "{k:?}");
            assert!(matches!(encode_string(big.clone(), k, true), Value::Text { .. }), "{k:?}");
        }
        assert_eq!(encode_string("12".into(), ValueKind::Int, false), Value::Int { v: 12 });
        assert_eq!(encode_string("abc".into(), ValueKind::Int, false), Value::Text { v: "abc".into() });
        assert_eq!(encode_string("yes".into(), ValueKind::Bool, false), Value::Bool { v: true });
    }

    #[test]
    fn kinds_and_encoding() {
        assert_eq!(kind_from_type("varchar(255)"), ValueKind::String);
        assert_eq!(kind_from_type("int unsigned"), ValueKind::Int);
        assert_eq!(kind_from_type("decimal(20,4)"), ValueKind::Decimal);
        assert_eq!(kind_from_type("timestamp with time zone"), ValueKind::DateTime);
        assert_eq!(kind_from_type("double precision"), ValueKind::Float);
        assert_eq!(encode(Cell::Int(1), ValueKind::Bool, false, false), Value::Bool { v: true });
        assert_eq!(encode(Cell::Text("12".into()), ValueKind::Int, false, false), Value::Int { v: 12 });
        assert_eq!(encode(Cell::F32(0.1), ValueKind::Float, false, false), Value::Float { v: 0.1 });
        assert_eq!(kind_from_type("tinyint(1)"), ValueKind::Bool);
        assert_eq!(kind_from_type("TINYINT(4)"), ValueKind::Int);
        assert_eq!(encode(Cell::Text("Y".into()), ValueKind::Bool, false, false), Value::Bool { v: true });
        assert_eq!(encode(Cell::Text("off".into()), ValueKind::Bool, false, false), Value::Bool { v: false });
        assert_eq!(encode(Cell::UInt(u64::MAX), ValueKind::Int, false, false), Value::Text { v: u64::MAX.to_string() });
        assert_eq!(encode(Cell::Text("NaN".into()), ValueKind::Float, false, false), Value::Text { v: "NaN".into() });
        assert!(matches!(encode(Cell::Bytes(vec![0xff, 0xfe]), ValueKind::String, false, false), Value::Binary { .. }));
        assert_eq!(super::mysql::kind("bit(8)"), ValueKind::Binary);
        assert_eq!(super::mysql::kind("bit(1)"), ValueKind::Bool);
        let long = "x".repeat(MAX_CELL_BYTES + 5);
        match encode(Cell::Text(long), ValueKind::Text, false, false) {
            Value::LongText { text, size } => {
                assert_eq!(text.len(), MAX_CELL_BYTES);
                assert_eq!(size as usize, MAX_CELL_BYTES + 5);
            }
            v => panic!("{v:?}"),
        }
    }
}
