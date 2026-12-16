//! PostgreSQL (sync `postgres` crate). Parameters are sent in text format (the server parses
//! them with the column type's input function, like pgx did); results come in binary format and
//! are decoded by `PgCell` for every common type (arrays, ranges, enums, domains, composites
//! included), so values look like the server's text output.
use super::{CancelHandle, Cell, Conn, Outcome, Param, RawCol, Sink, kind_from_type, qualified, quote_ident};
use crate::error::{Error, ErrorCode, Result};
use crate::model::*;
use crate::util::{err, not_found};
use ::postgres::types::{FromSql, IsNull, Kind, ToSql, Type};
use bytes::BytesMut;
use chrono::{Duration, NaiveDate, NaiveDateTime, TimeZone};
use std::collections::HashMap;

#[derive(Clone)]
pub(crate) enum Tls {
    None,
    Native(postgres_native_tls::MakeTlsConnector),
}

pub(crate) struct PgConn {
    pub client: ::postgres::Client,
    tls: Tls,
    /// Console session in a transaction block, kept by query::pg_tx_after (the driver has no tx status).
    pub tx: bool,
}

impl From<::postgres::Error> for Error {
    fn from(e: ::postgres::Error) -> Self {
        Error::new(ErrorCode::Db, pg_error_text(&e))
    }
}

/// "ERROR: relation \"x\" does not exist (SQLSTATE 42P01)" style text with detail/hint.
pub(crate) fn pg_error_text(e: &::postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        let mut s = format!("{}: {} (SQLSTATE {})", db.severity(), db.message(), db.code().code());
        if let Some(d) = db.detail() {
            s.push_str(&format!("\nDETAIL: {d}"));
        }
        if let Some(h) = db.hint() {
            s.push_str(&format!("\nHINT: {h}"));
        }
        if let Some(::postgres::error::ErrorPosition::Original(p)) = db.position() {
            s.push_str(&format!(" at position {p}"));
        }
        return s;
    }
    let mut s = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(x) = src {
        let t = x.to_string();
        if !s.contains(&t) {
            s.push_str(": ");
            s.push_str(&t);
        }
        src = x.source();
    }
    crate::error::clean_message(&s)
}

fn escape_option(v: &str) -> String {
    v.replace('\\', "\\\\").replace(' ', "\\ ")
}

fn tls_for(mode: &str) -> Result<(Tls, ::postgres::config::SslMode)> {
    use ::postgres::config::SslMode;
    let build = |invalid_certs: bool, invalid_hosts: bool| -> Result<Tls> {
        let c = native_tls::TlsConnector::builder()
            .danger_accept_invalid_certs(invalid_certs)
            .danger_accept_invalid_hostnames(invalid_hosts)
            .build()
            .map_err(|e| err(ErrorCode::Db, format!("TLS: {e}")))?;
        Ok(Tls::Native(postgres_native_tls::MakeTlsConnector::new(c)))
    };
    Ok(match mode {
        "disable" => (Tls::None, SslMode::Disable),
        "" | "prefer" => (build(true, true)?, SslMode::Prefer),
        "require" => (build(true, true)?, SslMode::Require),
        "verify-ca" => (build(false, true)?, SslMode::Require),
        _ => (build(false, false)?, SslMode::Require),
    })
}

impl PgConn {
    pub fn connect(cfg: &ConnectionConfig, password: &str, read_only: bool, tunnel_port: Option<u16>) -> Result<PgConn> {
        let mut c = ::postgres::Config::new();
        let mut ssl = cfg.ssl_mode.as_str();
        let port = if cfg.port == 0 { 5432 } else { cfg.port };
        if let Some(p) = tunnel_port {
            c.host("127.0.0.1").port(p);
            if !cfg.socket.is_empty() {
                ssl = "disable";
            }
        } else if !cfg.socket.is_empty() {
            c.host_path(&cfg.socket).port(port);
            ssl = "disable";
        } else {
            let host = if cfg.host.is_empty() { "127.0.0.1" } else { cfg.host.trim_matches(['[', ']']) };
            c.host(host).port(port);
        }
        if !cfg.user.is_empty() {
            c.user(&cfg.user);
        }
        if !password.is_empty() {
            c.password(password);
        }
        c.dbname(if cfg.database.is_empty() { "postgres" } else { &cfg.database });
        c.application_name("dbviewer");
        c.connect_timeout(std::time::Duration::from_secs(10));
        c.keepalives(true).keepalives_idle(std::time::Duration::from_secs(30));
        let mut opts = vec![];
        if !cfg.default_schema.is_empty() {
            opts.push(format!("-c search_path={}", escape_option(&cfg.default_schema)));
        }
        for (k, v) in &cfg.params {
            match k.as_str() {
                "application_name" => {
                    c.application_name(v);
                }
                "options" => opts.push(v.clone()),
                _ if k.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '.') => {
                    opts.push(format!("-c {k}={}", escape_option(v)))
                }
                _ => {}
            }
        }
        if read_only {
            // last: options are applied left to right, so a param cannot turn it off again
            opts.push("-c default_transaction_read_only=on".to_string());
        }
        if !opts.is_empty() {
            c.options(&opts.join(" "));
        }
        let (tls, mode) = tls_for(ssl)?;
        c.ssl_mode(mode);
        let res = match &tls {
            Tls::None => c.connect(::postgres::NoTls),
            Tls::Native(t) => c.connect(t.clone()),
        };
        let client = res.map_err(|e| {
            if e.as_db_error().is_some() {
                return Error::from(e);
            }
            let text = pg_error_text(&e);
            let target = match tunnel_port {
                Some(_) => "the SSH tunnel".to_string(),
                None if !cfg.socket.is_empty() => cfg.socket.clone(),
                None => format!("{}:{port}", if cfg.host.is_empty() { "127.0.0.1" } else { cfg.host.as_str() }),
            };
            let msg = if let Some(r) = text.strip_prefix("error performing TLS handshake: ") {
                crate::error::tls_message(r)
            } else if let Some(r) = text.strip_prefix("error connecting to server: ") {
                format!("Cannot connect to {target}: {}", crate::error::connect_reason(r))
            } else if text.starts_with("timeout") || text.contains("timed out") {
                format!("Cannot connect to {target}: {}", crate::error::connect_reason("timed out"))
            } else if text.contains("unexpected EOF") || text.contains("closed the connection") || text.contains("connection closed") {
                format!("Cannot connect to {target}: the server closed the connection. Is this a PostgreSQL server?")
            } else {
                text
            };
            err(ErrorCode::Db, msg)
        })?;
        Ok(PgConn { client, tls, tx: false })
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::Pg(self.client.cancel_token(), self.tls.clone())
    }

    pub fn cancel(&self) {
        let _ = cancel_with(&self.client.cancel_token(), &self.tls);
    }

    pub fn is_broken(&self) -> bool {
        self.client.is_closed()
    }

    pub fn ping(&mut self) -> bool {
        self.client.is_valid(std::time::Duration::from_secs(5)).is_ok()
    }

    pub fn batch(&mut self, sql: &str) -> Result<()> {
        self.client.batch_execute(sql)?;
        Ok(())
    }

    pub fn query(&mut self, sql: &str, params: &[Param], sink: &mut dyn Sink) -> Result<Outcome> {
        let stmt = self.client.prepare(sql)?;
        let pp: Vec<PgParam> = params.iter().map(PgParam).collect();
        if stmt.columns().is_empty() {
            let refs: Vec<&(dyn ToSql + Sync)> = pp.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
            let n = self.client.execute(&stmt, &refs)?;
            return Ok(Outcome { has_result_set: false, affected: Some(n), stopped: false });
        }
        let cols: Vec<RawCol> = stmt
            .columns()
            .iter()
            .map(|c| RawCol {
                name: c.name().to_string(),
                type_name: c.type_().name().to_string(),
                kind: kind(c.type_().name()),
                float4: *c.type_() == Type::FLOAT4,
                nullable: true,
            })
            .collect();
        sink.columns(&cols);
        if params.is_empty() && stmt.columns().iter().any(|c| no_binary_type(c.type_())) {
            return self.query_text(sql, &stmt, sink);
        }
        let n = cols.len();
        let mut stopped = false;
        let mut affected = None;
        let mut sent = 0usize;
        let run: std::result::Result<(), RunErr> = (|| {
            use ::postgres::fallible_iterator::FallibleIterator;
            let mut it = self.client.query_raw(&stmt, pp.iter()).map_err(RunErr::Pg)?;
            loop {
                let Some(row) = it.next().map_err(RunErr::Pg)? else { break };
                let mut cells = Vec::with_capacity(n);
                for i in 0..n {
                    let v: PgCell = row.try_get(i).map_err(RunErr::Pg)?;
                    cells.push(v.0);
                }
                sent += 1;
                if !sink.row(cells).map_err(RunErr::Sink)? {
                    stopped = true;
                    break;
                }
            }
            affected = it.rows_affected();
            Ok(())
        })();
        match run {
            Ok(()) => {}
            // a type without a binary output function (aclitem, some extension types): the simple
            // query protocol returns text for every type
            Err(RunErr::Pg(e)) if sent == 0 && params.is_empty() && no_binary_output(&e) => return self.query_text(sql, &stmt, sink),
            Err(RunErr::Pg(e)) => return Err(e.into()),
            Err(RunErr::Sink(e)) => return Err(e),
        }
        if stopped {
            // stop the server from sending the rest of a possibly huge result
            self.cancel();
        }
        Ok(Outcome { has_result_set: true, affected, stopped })
    }
}

enum RunErr {
    Pg(::postgres::Error),
    Sink(Error),
}

/// Built-in types without a binary output function (aclitem, gtsvector) and arrays of them:
/// asking for them in binary fails and aborts the transaction, so they go the text way.
fn no_binary_type(ty: &Type) -> bool {
    match ty.kind() {
        Kind::Array(e) | Kind::Domain(e) => no_binary_type(e),
        _ => matches!(ty.oid(), 1033 | 3642),
    }
}

fn no_binary_output(e: &::postgres::Error) -> bool {
    e.as_db_error().is_some_and(|d| d.message().contains("no binary output function"))
}

impl PgConn {
    /// Runs `sql` over the simple query protocol (text values), for result types that cannot be
    /// sent in binary. Rows are buffered by the driver, so this is only a fallback.
    fn query_text(&mut self, sql: &str, stmt: &::postgres::Statement, sink: &mut dyn Sink) -> Result<Outcome> {
        use ::postgres::SimpleQueryMessage as M;
        let types: Vec<Type> = stmt.columns().iter().map(|c| c.type_().clone()).collect();
        let mut stopped = false;
        let mut affected = None;
        for m in self.client.simple_query(sql)? {
            match m {
                M::Row(r) if !stopped => {
                    let cells = (0..r.len())
                        .map(|i| match r.get(i) {
                            None => Cell::Null,
                            Some(v) => match types.get(i) {
                                Some(&Type::BOOL) => Cell::Bool(v == "t"),
                                Some(&Type::BYTEA) => v.strip_prefix("\\x").and_then(|h| hex::decode(h).ok()).map(Cell::Bytes).unwrap_or_else(|| Cell::Text(v.to_string())),
                                _ => Cell::Text(v.to_string()),
                            },
                        })
                        .collect();
                    if !sink.row(cells)? {
                        stopped = true;
                    }
                }
                M::CommandComplete(n) => affected = Some(n),
                _ => {}
            }
        }
        Ok(Outcome { has_result_set: true, affected, stopped })
    }
}

pub(crate) fn cancel_with(token: &::postgres::CancelToken, tls: &Tls) -> Result<()> {
    match tls {
        Tls::None => token.cancel_query(::postgres::NoTls)?,
        Tls::Native(t) => token.cancel_query(t.clone())?,
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Parameters: text format for everything but bytea

#[derive(Debug)]
struct PgParam<'a>(&'a Param);

type BoxErr = Box<dyn std::error::Error + Sync + Send>;

impl ToSql for PgParam<'_> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxErr> {
        match self.0 {
            Param::Null => return Ok(IsNull::Yes),
            Param::Bytes(b) if *ty == Type::BYTEA => out.extend_from_slice(b),
            Param::Bytes(b) => out.extend_from_slice(format!("\\x{}", hex::encode(b)).as_bytes()),
            Param::Int(i) => out.extend_from_slice(i.to_string().as_bytes()),
            Param::Float(f) => out.extend_from_slice(f.to_string().as_bytes()),
            Param::Text(s) => out.extend_from_slice(s.as_bytes()),
        }
        Ok(IsNull::No)
    }
    fn accepts(_: &Type) -> bool {
        true
    }
    fn to_sql_checked(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxErr> {
        self.to_sql(ty, out)
    }
    fn encode_format(&self, ty: &Type) -> ::postgres::types::Format {
        if matches!(self.0, Param::Bytes(_)) && *ty == Type::BYTEA {
            ::postgres::types::Format::Binary
        } else {
            ::postgres::types::Format::Text
        }
    }
}

// ---------------------------------------------------------------------------
// Results: binary decoding of every common type

struct PgCell(Cell);

impl<'a> FromSql<'a> for PgCell {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> std::result::Result<Self, BoxErr> {
        Ok(PgCell(decode(ty, raw)))
    }
    fn from_sql_null(_: &Type) -> std::result::Result<Self, BoxErr> {
        Ok(PgCell(Cell::Null))
    }
    fn accepts(_: &Type) -> bool {
        true
    }
}

fn be_i16(b: &[u8]) -> i16 {
    i16::from_be_bytes([b[0], b[1]])
}
fn be_u16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}
fn be_i32(b: &[u8]) -> i32 {
    i32::from_be_bytes([b[0], b[1], b[2], b[3]])
}
fn be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}
fn be_i64(b: &[u8]) -> i64 {
    i64::from_be_bytes(b[..8].try_into().unwrap())
}

fn fallback(raw: &[u8]) -> Cell {
    match std::str::from_utf8(raw) {
        Ok(s) => Cell::Text(s.to_string()),
        Err(_) => Cell::Bytes(raw.to_vec()),
    }
}

fn pg_epoch() -> NaiveDate {
    NaiveDate::from_ymd_opt(2000, 1, 1).unwrap()
}

fn frac(micros: i64) -> String {
    if micros == 0 {
        return String::new();
    }
    let s = format!(".{micros:06}");
    s.trim_end_matches('0').to_string()
}

fn fmt_date(d: NaiveDate) -> String {
    use chrono::Datelike;
    let y = d.year();
    // not chrono's %Y: it writes "+10000" for years past 9999, PostgreSQL writes "10000"
    if y <= 0 { format!("{:04}-{:02}-{:02} BC", 1 - y, d.month(), d.day()) } else { format!("{y:04}-{:02}-{:02}", d.month(), d.day()) }
}

/// (year, month, day) of a day number counted from 2000-01-01, for years past chrono's range
/// (PostgreSQL dates go to 5874897 AD). Howard Hinnant's civil_from_days.
fn civil_from_pg_days(days: i64) -> (i64, u32, u32) {
    let z = days + 10_957 + 719_468; // 2000-01-01 is day 10957 of the Unix epoch
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// A date beyond chrono's range (only far-future ones: PostgreSQL's minimum, 4713 BC, fits).
fn fmt_far_date(days: i64) -> String {
    let (y, m, d) = civil_from_pg_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn fmt_naive(dt: NaiveDateTime) -> String {
    use chrono::{Datelike, Timelike};
    let micros = (dt.nanosecond() / 1000) as i64;
    let y = dt.year();
    let body = format!("{:02}-{:02} {:02}:{:02}:{:02}{}", dt.month(), dt.day(), dt.hour(), dt.minute(), dt.second(), frac(micros));
    if y <= 0 { format!("{:04}-{body} BC", 1 - y) } else { format!("{y:04}-{body}") }
}

fn fmt_offset(secs: i32) -> String {
    let sign = if secs < 0 { '-' } else { '+' };
    let a = secs.abs();
    let (h, m, s) = (a / 3600, (a % 3600) / 60, a % 60);
    if s != 0 {
        format!("{sign}{h:02}:{m:02}:{s:02}")
    } else if m != 0 {
        format!("{sign}{h:02}:{m:02}")
    } else {
        format!("{sign}{h:02}")
    }
}

fn fmt_time(micros: i64) -> String {
    let secs = micros / 1_000_000;
    format!("{:02}:{:02}:{:02}{}", secs / 3600, (secs % 3600) / 60, secs % 60, frac(micros % 1_000_000))
}

fn decode_numeric(b: &[u8]) -> String {
    if b.len() < 8 {
        return String::new();
    }
    let ndigits = be_i16(&b[0..]) as i32;
    let weight = be_i16(&b[2..]) as i32;
    let sign = be_u16(&b[4..]);
    let dscale = be_u16(&b[6..]) as usize;
    match sign {
        0xC000 => return "NaN".into(),
        0xD000 => return "Infinity".into(),
        0xF000 => return "-Infinity".into(),
        _ => {}
    }
    let digit = |i: i32| -> i32 {
        if i >= 0 && i < ndigits && (8 + i as usize * 2 + 1) < b.len() { be_i16(&b[8 + i as usize * 2..]) as i32 } else { 0 }
    };
    let mut s = String::new();
    if sign == 0x4000 {
        s.push('-');
    }
    if weight < 0 {
        s.push('0');
    } else {
        for i in 0..=weight {
            if i == 0 {
                s.push_str(&digit(i).to_string());
            } else {
                s.push_str(&format!("{:04}", digit(i)));
            }
        }
    }
    if dscale > 0 {
        let mut f = String::new();
        let mut k = 1;
        while f.len() < dscale {
            f.push_str(&format!("{:04}", digit(weight + k)));
            k += 1;
        }
        f.truncate(dscale);
        s.push('.');
        s.push_str(&f);
    }
    s
}

fn decode_interval(b: &[u8]) -> String {
    if b.len() < 16 {
        return String::new();
    }
    let micros = be_i64(b);
    let days = be_i32(&b[8..]);
    let months = be_i32(&b[12..]);
    let mut parts = vec![];
    let (y, mo) = (months / 12, months % 12);
    let plural = |n: i32, one: &str, many: &str| format!("{n} {}", if n.abs() == 1 { one } else { many });
    if y != 0 {
        parts.push(plural(y, "year", "years"));
    }
    if mo != 0 {
        parts.push(plural(mo, "mon", "mons"));
    }
    if days != 0 {
        parts.push(plural(days, "day", "days"));
    }
    if micros != 0 || parts.is_empty() {
        let neg = micros < 0;
        let t = fmt_time(micros.abs());
        parts.push(if neg { format!("-{t}") } else { t });
    }
    parts.join(" ")
}

fn decode_inet(b: &[u8]) -> String {
    if b.len() < 4 {
        return String::new();
    }
    let (family, bits, is_cidr, nb) = (b[0], b[1], b[2], b[3] as usize);
    let addr = &b[4..(4 + nb).min(b.len())];
    let (ip, max) = if family == 2 && addr.len() == 4 {
        (std::net::Ipv4Addr::new(addr[0], addr[1], addr[2], addr[3]).to_string(), 32)
    } else if addr.len() == 16 {
        let a: [u8; 16] = addr.try_into().unwrap();
        (std::net::Ipv6Addr::from(a).to_string(), 128)
    } else {
        return hex::encode(addr);
    };
    if is_cidr != 0 || bits != max { format!("{ip}/{bits}") } else { ip }
}

fn quote_array_elem(s: &str) -> String {
    let needs = s.is_empty()
        || s.eq_ignore_ascii_case("null")
        || s.chars().any(|c| matches!(c, '{' | '}' | ',' | '"' | '\\') || c.is_whitespace());
    if needs { format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")) } else { s.to_string() }
}

/// The server's text form of a value (used for array / composite / range elements).
fn text_of(ty: &Type, raw: &[u8]) -> String {
    match decode(ty, raw) {
        Cell::Bool(b) => if b { "t" } else { "f" }.into(),
        Cell::Bytes(b) => format!("\\x{}", hex::encode(b)),
        c => c.s(),
    }
}

fn decode_array(elem: &Type, b: &[u8]) -> String {
    if b.len() < 12 {
        return "{}".into();
    }
    let ndim = be_i32(b).max(0) as usize;
    let mut p = 12;
    let mut dims = vec![];
    let mut bounds = vec![];
    for _ in 0..ndim {
        if p + 8 > b.len() {
            return "{}".into();
        }
        let (n, lb) = (be_i32(&b[p..]).max(0), be_i32(&b[p + 4..]));
        dims.push(n as usize);
        bounds.push((lb, lb.saturating_add(n) - 1));
        p += 8;
    }
    // like the server's text form: "[0:2]={1,2,3}" when a lower bound isn't 1
    let prefix = if bounds.iter().any(|(lb, _)| *lb != 1) {
        format!("{}=", bounds.iter().map(|(lb, ub)| format!("[{lb}:{ub}]")).collect::<String>())
    } else {
        String::new()
    };
    if ndim == 0 {
        return "{}".into();
    }
    let mut elems = vec![];
    let total: usize = dims.iter().product();
    for _ in 0..total {
        if p + 4 > b.len() {
            break;
        }
        let len = be_i32(&b[p..]);
        p += 4;
        if len < 0 {
            elems.push("NULL".to_string());
        } else {
            let end = (p + len as usize).min(b.len());
            elems.push(quote_array_elem(&text_of(elem, &b[p..end])));
            p = end;
        }
    }
    fn nest(dims: &[usize], elems: &mut std::slice::Iter<String>) -> String {
        let mut parts = vec![];
        for _ in 0..dims[0] {
            if dims.len() == 1 {
                parts.push(elems.next().cloned().unwrap_or_default());
            } else {
                parts.push(nest(&dims[1..], elems));
            }
        }
        format!("{{{}}}", parts.join(","))
    }
    format!("{prefix}{}", nest(&dims, &mut elems.iter()))
}

fn decode_range(sub: &Type, b: &[u8]) -> String {
    if b.is_empty() {
        return String::new();
    }
    let flags = b[0];
    if flags & 0x01 != 0 {
        return "empty".into();
    }
    let mut p = 1;
    let mut bound = |present: bool| -> String {
        if !present || p + 4 > b.len() {
            return String::new();
        }
        let len = be_i32(&b[p..]).max(0) as usize;
        p += 4;
        let end = (p + len).min(b.len());
        let s = text_of(sub, &b[p..end]);
        p = end;
        if s.contains([',', ' ', '"', '(', ')', '[', ']']) { format!("\"{}\"", s.replace('"', "\\\"")) } else { s }
    };
    let lower = bound(flags & 0x08 == 0);
    let upper = bound(flags & 0x10 == 0);
    format!(
        "{}{lower},{upper}{}",
        if flags & 0x02 != 0 { '[' } else { '(' },
        if flags & 0x04 != 0 { ']' } else { ')' }
    )
}

/// Binary composite / record. `fields`: the composite's declared fields when known (they also
/// resolve user-defined field types, e.g. domains, that `Type::from_oid` doesn't know).
fn decode_composite(fields: &[::postgres::types::Field], b: &[u8]) -> String {
    if b.len() < 4 {
        return "()".into();
    }
    let n = be_i32(b).max(0) as usize;
    let mut p = 4;
    let mut parts = vec![];
    for _ in 0..n {
        if p + 8 > b.len() {
            break;
        }
        let oid = be_u32(&b[p..]);
        let len = be_i32(&b[p + 4..]);
        p += 8;
        if len < 0 {
            parts.push(String::new());
            continue;
        }
        let end = (p + len as usize).min(b.len());
        let i = parts.len();
        let ty = fields.get(i).map(|f| f.type_().clone()).filter(|t| t.oid() == oid).or_else(|| Type::from_oid(oid)).unwrap_or(Type::TEXT);
        let s = text_of(&ty, &b[p..end]);
        p = end;
        let needs = s.is_empty() || s.chars().any(|c| matches!(c, '(' | ')' | ',' | '"' | '\\') || c.is_whitespace());
        parts.push(if needs { format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\"\"")) } else { s });
    }
    format!("({})", parts.join(","))
}

fn be_f64(b: &[u8]) -> f64 {
    f64::from_be_bytes(b[..8].try_into().unwrap())
}

/// Points as "(x,y),(x,y)…" from consecutive f64 pairs.
fn points_text(b: &[u8], n: usize) -> Option<String> {
    if b.len() < n * 16 {
        return None;
    }
    Some((0..n).map(|i| format!("({},{})", be_f64(&b[i * 16..]), be_f64(&b[i * 16 + 8..]))).collect::<Vec<_>>().join(","))
}

/// Binary geometric types in their text form (lseg, box, line, circle, path, polygon).
fn decode_geometry(ty: &Type, b: &[u8]) -> Option<String> {
    match *ty {
        Type::LSEG => Some(format!("[{}]", points_text(b, 2)?)),
        Type::BOX => points_text(b, 2),
        Type::LINE if b.len() >= 24 => Some(format!("{{{},{},{}}}", be_f64(b), be_f64(&b[8..]), be_f64(&b[16..]))),
        Type::CIRCLE if b.len() >= 24 => Some(format!("<({},{}),{}>", be_f64(b), be_f64(&b[8..]), be_f64(&b[16..]))),
        Type::PATH if b.len() >= 5 => {
            let closed = b[0] != 0;
            let n = be_i32(&b[1..]).max(0) as usize;
            let pts = points_text(&b[5..], n)?;
            Some(if closed { format!("({pts})") } else { format!("[{pts}]") })
        }
        Type::POLYGON if b.len() >= 4 => {
            let n = be_i32(b).max(0) as usize;
            Some(format!("({})", points_text(&b[4..], n)?))
        }
        _ => None,
    }
}

/// tsvector: count, then per lexeme a NUL-terminated string, a position count and positions.
fn decode_tsvector(b: &[u8]) -> Option<String> {
    if b.len() < 4 {
        return None;
    }
    let n = be_i32(b).max(0) as usize;
    let mut p = 4;
    let mut out = vec![];
    for _ in 0..n {
        let end = p + b.get(p..)?.iter().position(|c| *c == 0)?;
        let word = std::str::from_utf8(&b[p..end]).ok()?;
        p = end + 1;
        let np = be_u16(b.get(p..p + 2)?) as usize;
        p += 2;
        let mut lex = format!("'{}'", word.replace('\'', "''"));
        let mut pos = vec![];
        for _ in 0..np {
            let v = be_u16(b.get(p..p + 2)?);
            p += 2;
            let weight = match v >> 14 {
                3 => "A",
                2 => "B",
                1 => "C",
                _ => "",
            };
            pos.push(format!("{}{weight}", v & 0x3fff));
        }
        if !pos.is_empty() {
            lex.push(':');
            lex.push_str(&pos.join(","));
        }
        out.push(lex);
    }
    Some(out.join(" "))
}

/// hstore (extension type): count, then key / value pairs with i32 lengths (-1 = NULL value).
fn decode_hstore(b: &[u8]) -> Option<String> {
    if b.len() < 4 {
        return None;
    }
    let n = be_i32(b).max(0) as usize;
    let mut p = 4;
    let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let mut out = vec![];
    for _ in 0..n {
        let kl = be_i32(b.get(p..p + 4)?).max(0) as usize;
        p += 4;
        let k = std::str::from_utf8(b.get(p..p + kl)?).ok()?;
        p += kl;
        let vl = be_i32(b.get(p..p + 4)?);
        p += 4;
        let v = if vl < 0 {
            "NULL".to_string()
        } else {
            let s = std::str::from_utf8(b.get(p..p + vl as usize)?).ok()?;
            p += vl as usize;
            q(s)
        };
        out.push(format!("{}=>{v}", q(k)));
    }
    Some(out.join(", "))
}

fn decode(ty: &Type, raw: &[u8]) -> Cell {
    match ty.kind() {
        Kind::Array(elem) => return Cell::Text(decode_array(elem, raw)),
        Kind::Domain(base) => return decode(base, raw),
        Kind::Enum(_) => return fallback(raw),
        Kind::Range(sub) => return Cell::Text(decode_range(sub, raw)),
        Kind::Composite(fields) => return Cell::Text(decode_composite(fields, raw)),
        _ => {}
    }
    let n = raw.len();
    match *ty {
        Type::BOOL if n == 1 => Cell::Bool(raw[0] != 0),
        Type::INT2 if n == 2 => Cell::Int(be_i16(raw) as i64),
        Type::INT4 if n == 4 => Cell::Int(be_i32(raw) as i64),
        Type::INT8 if n == 8 => Cell::Int(be_i64(raw)),
        Type::OID | Type::XID | Type::CID | Type::REGPROC | Type::REGCLASS | Type::REGTYPE | Type::REGPROCEDURE
        | Type::REGOPER | Type::REGOPERATOR | Type::REGNAMESPACE | Type::REGROLE | Type::REGCONFIG
        | Type::REGDICTIONARY
            if n == 4 =>
        {
            Cell::Int(be_u32(raw) as i64)
        }
        Type::XID8 if n == 8 => Cell::UInt(u64::from_be_bytes(raw.try_into().unwrap())),
        Type::FLOAT4 if n == 4 => Cell::F32(f32::from_be_bytes(raw.try_into().unwrap())),
        Type::FLOAT8 if n == 8 => Cell::Float(f64::from_be_bytes(raw.try_into().unwrap())),
        Type::NUMERIC => Cell::Text(decode_numeric(raw)),
        Type::BYTEA => Cell::Bytes(raw.to_vec()),
        Type::CHAR if n == 1 => Cell::Text((raw[0] as char).to_string()),
        Type::JSONB | Type::JSONPATH if n >= 1 => Cell::Text(String::from_utf8_lossy(&raw[1..]).into_owned()),
        Type::UUID if n == 16 => {
            let u = uuid::Uuid::from_slice(raw).map(|u| u.hyphenated().to_string()).unwrap_or_default();
            Cell::Text(u)
        }
        Type::DATE if n == 4 => {
            let d = be_i32(raw);
            Cell::Text(match d {
                i32::MAX => "infinity".into(),
                i32::MIN => "-infinity".into(),
                d => pg_epoch().checked_add_signed(Duration::days(d as i64)).map(fmt_date).unwrap_or_else(|| fmt_far_date(d as i64)),
            })
        }
        Type::TIME if n == 8 => Cell::Text(fmt_time(be_i64(raw))),
        Type::TIMETZ if n == 12 => {
            let zone = be_i32(&raw[8..]);
            Cell::Text(format!("{}{}", fmt_time(be_i64(raw)), fmt_offset(-zone)))
        }
        Type::TIMESTAMP | Type::TIMESTAMPTZ if n == 8 => {
            let us = be_i64(raw);
            if us == i64::MAX {
                return Cell::Text("infinity".into());
            }
            if us == i64::MIN {
                return Cell::Text("-infinity".into());
            }
            let base = pg_epoch().and_hms_opt(0, 0, 0).unwrap();
            let Some(dt) = base.checked_add_signed(Duration::microseconds(us)) else {
                // past chrono's range: format it by hand (in UTC for timestamptz)
                let (days, rest) = (us.div_euclid(86_400_000_000), us.rem_euclid(86_400_000_000));
                let tz = if *ty == Type::TIMESTAMPTZ { "+00" } else { "" };
                return Cell::Text(format!("{} {}{tz}", fmt_far_date(days), fmt_time(rest)));
            };
            if *ty == Type::TIMESTAMP {
                Cell::Text(fmt_naive(dt))
            } else {
                let local = chrono::Local.from_utc_datetime(&dt);
                let off = local.offset().local_minus_utc();
                Cell::Text(format!("{}{}", fmt_naive(local.naive_local()), fmt_offset(off)))
            }
        }
        Type::INTERVAL => Cell::Text(decode_interval(raw)),
        Type::MONEY if n == 8 => {
            let c = be_i64(raw);
            let sign = if c < 0 { "-" } else { "" };
            Cell::Text(format!("{sign}{}.{:02}", (c / 100).abs(), (c % 100).abs()))
        }
        Type::INET | Type::CIDR => Cell::Text(decode_inet(raw)),
        Type::MACADDR | Type::MACADDR8 => {
            Cell::Text(raw.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":"))
        }
        Type::BIT | Type::VARBIT if n >= 4 => {
            let bits = be_i32(raw).max(0) as usize;
            let s: String = (0..bits)
                .map(|i| if raw.get(4 + i / 8).is_some_and(|byte| byte & (0x80 >> (i % 8)) != 0) { '1' } else { '0' })
                .collect();
            Cell::Text(s)
        }
        Type::POINT if n == 16 => {
            let x = f64::from_be_bytes(raw[..8].try_into().unwrap());
            let y = f64::from_be_bytes(raw[8..].try_into().unwrap());
            Cell::Text(format!("({x},{y})"))
        }
        Type::PG_LSN if n == 8 => {
            let v = u64::from_be_bytes(raw.try_into().unwrap());
            Cell::Text(format!("{:X}/{:X}", v >> 32, v & 0xffff_ffff))
        }
        Type::RECORD => Cell::Text(decode_composite(&[], raw)),
        Type::TID if n == 6 => Cell::Text(format!("({},{})", be_u32(raw), be_u16(&raw[4..]))),
        Type::LSEG | Type::BOX | Type::LINE | Type::CIRCLE | Type::PATH | Type::POLYGON => {
            decode_geometry(ty, raw).map(Cell::Text).unwrap_or_else(|| Cell::Bytes(raw.to_vec()))
        }
        Type::TS_VECTOR => decode_tsvector(raw).map(Cell::Text).unwrap_or_else(|| fallback(raw)),
        _ if ty.name() == "hstore" => decode_hstore(raw).map(Cell::Text).unwrap_or_else(|| fallback(raw)),
        _ => fallback(raw),
    }
}

/// Maps a postgres type name (typname) to a value kind.
pub(crate) fn kind(t: &str) -> ValueKind {
    let lt = t.to_lowercase();
    if lt.starts_with('_') {
        return ValueKind::Other; // arrays are sent as text
    }
    match lt.as_str() {
        "int2" | "int4" | "int8" | "oid" | "xid" => ValueKind::Int,
        "float4" | "float8" => ValueKind::Float,
        "bpchar" | "varchar" | "name" | "char" | "citext" | "inet" | "cidr" | "macaddr" => ValueKind::String,
        "timestamptz" | "timestamp" => ValueKind::DateTime,
        "timetz" => ValueKind::Time,
        "interval" | "bit" | "varbit" => ValueKind::String,
        _ => kind_from_type(&lt),
    }
}

// ---------------------------------------------------------------------------
// Metadata

pub(crate) fn server_version(c: &mut Conn) -> Result<String> {
    let v = c.first("SHOW server_version", &[])?.map(|r| r[0].s()).unwrap_or_default();
    let v = v.split(' ').next().unwrap_or("").to_string();
    Ok(format!("PostgreSQL {v}"))
}

pub(crate) fn current_database(c: &mut Conn) -> Result<String> {
    Ok(c.first("SELECT current_database()", &[])?.map(|r| r[0].s()).unwrap_or_default())
}

pub(crate) fn default_schema(c: &mut Conn) -> Result<String> {
    let v = c.first("SELECT current_schema()", &[])?.and_then(|r| r[0].opt_s()).unwrap_or_default();
    Ok(if v.is_empty() { "public".into() } else { v })
}

pub(crate) fn databases(c: &mut Conn) -> Result<Vec<String>> {
    Ok(c.rows("SELECT datname FROM pg_database WHERE NOT datistemplate AND datallowconn ORDER BY datname", &[])?
        .into_iter()
        .map(|r| r[0].s())
        .collect())
}

pub(crate) fn schemas(c: &mut Conn) -> Result<Vec<SchemaInfo>> {
    let cur = default_schema(c).unwrap_or_default();
    let rows = c.rows(
        r"SELECT nspname FROM pg_namespace WHERE nspname NOT LIKE 'pg\_toast%' AND nspname NOT LIKE 'pg\_temp\_%' ORDER BY nspname",
        &[],
    )?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let n = r[0].s();
            SchemaInfo { is_default: n == cur, is_system: n == "pg_catalog" || n == "information_schema", name: n }
        })
        .collect())
}

fn schema_expr(schema: &str, n: usize) -> (String, Vec<Param>) {
    if schema.is_empty() { ("current_schema()".into(), vec![]) } else { (format!("${n}"), vec![schema.into()]) }
}

pub(crate) fn tables(c: &mut Conn, schema: &str) -> Result<Vec<Table>> {
    match tables_q(c, schema, true) {
        Err(e) if is_missing_catalog_column(&e) => tables_q(c, schema, false),
        r => r,
    }
}

fn tables_q(c: &mut Conn, schema: &str, modern: bool) -> Result<Vec<Table>> {
    let (expr, args) = schema_expr(schema, 1);
    let partition = if modern { " AND NOT c.relispartition" } else { "" };
    let rows = c.rows(
        &format!(
            r"SELECT n.nspname::text, c.relname::text, c.relkind::text,
       CASE WHEN c.relkind IN ('r','p','m') AND c.reltuples >= 0 THEN c.reltuples::bigint ELSE -1 END,
       CASE WHEN c.relkind IN ('r','p','m') THEN pg_total_relation_size(c.oid) ELSE -1 END,
       COALESCE(obj_description(c.oid, 'pg_class'), '')
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = {expr} AND c.relkind IN ('r','p','v','m','f'){partition}
ORDER BY c.relname"
        ),
        &args,
    )?;
    Ok(rows
        .into_iter()
        .map(|r| Table {
            schema: r[0].s(),
            name: r[1].s(),
            kind: match r[2].s().as_str() {
                "v" => TableKind::View,
                "m" => TableKind::MaterializedView,
                _ => TableKind::Table,
            },
            est_rows: r[3].i(),
            size_bytes: r[4].i(),
            comment: r[5].s(),
        })
        .collect())
}

/// An error from a catalog query that uses a column newer servers have (PostgreSQL < 10 / 12).
fn is_missing_catalog_column(e: &Error) -> bool {
    e.message.contains("42703") || e.message.contains("does not exist") && e.message.contains("column")
}

pub(crate) fn columns(c: &mut Conn, schema: &str) -> Result<HashMap<String, Vec<Column>>> {
    match columns_q(c, schema, true) {
        Err(e) if is_missing_catalog_column(&e) => columns_q(c, schema, false),
        r => r,
    }
}

fn columns_q(c: &mut Conn, schema: &str, modern: bool) -> Result<HashMap<String, Vec<Column>>> {
    let (expr, args) = schema_expr(schema, 1);
    let (identity, generated) = if modern { ("a.attidentity <> ''", "a.attgenerated <> ''") } else { ("false", "false") };
    let rows = c.rows(
        &format!(
            r"SELECT c.relname::text, a.attname::text, a.attnum, format_type(a.atttypid, a.atttypmod), t.typname::text,
       NOT a.attnotnull, pg_get_expr(ad.adbin, ad.adrelid),
       COALESCE((SELECT k.n FROM unnest(pk.indkey) WITH ORDINALITY k(attnum, n) WHERE k.attnum = a.attnum), 0)::int,
       {identity} OR COALESCE(pg_get_expr(ad.adbin, ad.adrelid), '') LIKE 'nextval(%',
       {generated}, COALESCE(col_description(c.oid, a.attnum), ''),
       fn.nspname::text, fc.relname::text, fa.attname::text
FROM pg_attribute a
JOIN pg_class c ON c.oid = a.attrelid
JOIN pg_namespace n ON n.oid = c.relnamespace
JOIN pg_type t ON t.oid = a.atttypid
LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
LEFT JOIN pg_index pk ON pk.indrelid = c.oid AND pk.indisprimary
LEFT JOIN LATERAL (
  SELECT co.confrelid, co.confkey[1] AS fkey FROM pg_constraint co
  WHERE co.conrelid = c.oid AND co.contype = 'f' AND array_length(co.conkey, 1) = 1 AND co.conkey[1] = a.attnum
  LIMIT 1) fk ON true
LEFT JOIN pg_class fc ON fc.oid = fk.confrelid
LEFT JOIN pg_namespace fn ON fn.oid = fc.relnamespace
LEFT JOIN pg_attribute fa ON fa.attrelid = fk.confrelid AND fa.attnum = fk.fkey
WHERE n.nspname = {expr} AND c.relkind IN ('r','p','v','m','f') AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY c.relname, a.attnum"
        ),
        &args,
    )?;
    let mut out: HashMap<String, Vec<Column>> = HashMap::new();
    for r in rows {
        let table = r[0].s();
        let typname = r[4].s();
        let list = out.entry(table).or_default();
        let pk = r[7].i() as i32;
        let mut col = Column {
            name: r[1].s(),
            ordinal: list.len() as i32 + 1,
            type_name: r[3].s(),
            kind: kind(&typname),
            data_type: typname,
            nullable: r[5].b(),
            default: r[6].opt_s(),
            pk: pk > 0,
            pk_ordinal: pk,
            auto_increment: r[8].b(),
            generated: r[9].b(),
            comment: r[10].s(),
            fk: None,
        };
        if let Some(ft) = r[12].opt_s() {
            col.fk = Some(FkRef { schema: r[11].s(), table: ft, column: r[13].s() });
        }
        list.push(col);
    }
    Ok(out)
}

fn rel_oid(c: &mut Conn, schema: &str, table: &str) -> Result<(i64, String)> {
    let (expr, mut args) = schema_expr(schema, 2);
    args.insert(0, table.into());
    let row = c.first(
        &format!(
            "SELECT c.oid::int8, c.relkind::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relname = $1 AND n.nspname = {expr}"
        ),
        &args,
    )?;
    let row = row.ok_or_else(|| not_found(format!("table {table} not found")))?;
    Ok((row[0].i(), row[1].s()))
}

fn json_list(s: &str) -> Vec<String> {
    serde_json::from_str(s).unwrap_or_default()
}

pub(crate) fn indexes(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<Index>> {
    let (oid, _) = rel_oid(c, schema, table)?;
    let rows = c.rows(
        r"SELECT ic.relname::text, i.indisunique, i.indisprimary, am.amname::text,
       EXISTS (SELECT 1 FROM pg_constraint co WHERE co.conindid = i.indexrelid AND co.conrelid = i.indrelid AND co.contype IN ('p','u','x')),
       COALESCE(pg_get_expr(i.indpred, i.indrelid, true), ''),
       array_to_json(ARRAY(SELECT pg_get_indexdef(i.indexrelid, k, true) FROM generate_series(1, i.indnkeyatts) k ORDER BY k))::text
FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_am am ON am.oid = ic.relam
WHERE i.indrelid = $1::int8::oid
ORDER BY i.indisprimary DESC, ic.relname",
        &[Param::Int(oid)],
    )?;
    Ok(rows
        .into_iter()
        .map(|r| Index {
            name: r[0].s(),
            unique: r[1].b(),
            primary: r[2].b(),
            method: r[3].s(),
            constraint: r[4].b(),
            where_clause: r[5].s(),
            columns: json_list(&r[6].s()),
        })
        .collect())
}

const FK_SELECT: &str = r"SELECT co.conname::text, n.nspname::text, c.relname::text, fn.nspname::text, fc.relname::text,
       array_to_json(ARRAY(SELECT a.attname FROM unnest(co.conkey) WITH ORDINALITY k(attnum, ord)
             JOIN pg_attribute a ON a.attrelid = co.conrelid AND a.attnum = k.attnum ORDER BY k.ord))::text,
       array_to_json(ARRAY(SELECT a.attname FROM unnest(co.confkey) WITH ORDINALITY k(attnum, ord)
             JOIN pg_attribute a ON a.attrelid = co.confrelid AND a.attnum = k.attnum ORDER BY k.ord))::text,
       co.confupdtype::text, co.confdeltype::text
FROM pg_constraint co
JOIN pg_class c ON c.oid = co.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace
JOIN pg_class fc ON fc.oid = co.confrelid JOIN pg_namespace fn ON fn.oid = fc.relnamespace
WHERE co.contype = 'f' AND ";

fn fk_action(c: &str) -> String {
    match c {
        "r" => "RESTRICT",
        "c" => "CASCADE",
        "n" => "SET NULL",
        "d" => "SET DEFAULT",
        _ => "NO ACTION",
    }
    .into()
}

fn scan_fks(rows: Vec<Vec<Cell>>) -> Vec<ForeignKey> {
    rows.into_iter()
        .map(|r| ForeignKey {
            name: r[0].s(),
            schema: r[1].s(),
            table: r[2].s(),
            ref_schema: r[3].s(),
            ref_table: r[4].s(),
            columns: json_list(&r[5].s()),
            ref_columns: json_list(&r[6].s()),
            on_update: fk_action(&r[7].s()),
            on_delete: fk_action(&r[8].s()),
        })
        .collect()
}

pub(crate) fn foreign_keys(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<ForeignKey>> {
    let (oid, _) = rel_oid(c, schema, table)?;
    let rows = c.rows(&format!("{FK_SELECT}co.conrelid = $1::int8::oid ORDER BY co.conname"), &[Param::Int(oid)])?;
    Ok(scan_fks(rows))
}

pub(crate) fn referenced_by(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<ForeignKey>> {
    let (oid, _) = rel_oid(c, schema, table)?;
    let rows = c.rows(
        &format!("{FK_SELECT}co.confrelid = $1::int8::oid ORDER BY n.nspname, c.relname, co.conname"),
        &[Param::Int(oid)],
    )?;
    Ok(scan_fks(rows))
}

pub(crate) fn triggers(c: &mut Conn, schema: &str, table: &str) -> Result<Vec<Trigger>> {
    let (oid, _) = rel_oid(c, schema, table)?;
    let rows = c.rows(
        "SELECT tgname::text, tgtype::int4, pg_get_triggerdef(oid, true) FROM pg_trigger WHERE tgrelid = $1::int8::oid AND NOT tgisinternal ORDER BY tgname",
        &[Param::Int(oid)],
    )?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let typ = r[1].i();
            let timing = if typ & 64 != 0 {
                "INSTEAD OF"
            } else if typ & 2 != 0 {
                "BEFORE"
            } else {
                "AFTER"
            };
            let ev: Vec<&str> = [(4, "INSERT"), (8, "DELETE"), (16, "UPDATE"), (32, "TRUNCATE")]
                .iter()
                .filter(|(bit, _)| typ & bit != 0)
                .map(|(_, n)| *n)
                .collect();
            Trigger { name: r[0].s(), timing: timing.into(), event: ev.join(","), definition: r[2].s() }
        })
        .collect())
}

fn quote_lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Reconstructs CREATE TABLE / VIEW from the catalog (constraints, indexes, comments, triggers).
pub(crate) fn ddl(c: &mut Conn, schema: &str, table: &str) -> Result<String> {
    let schema = if schema.is_empty() { default_schema(c)? } else { schema.to_string() };
    let (oid, kind) = rel_oid(c, &schema, table)?;
    let d = Driver::Postgres;
    let name = qualified(d, &schema, table);
    let p = [Param::Int(oid)];
    let mut b = String::new();
    match kind.as_str() {
        "v" | "m" => {
            let def = c.first("SELECT pg_get_viewdef($1::int8::oid, true)", &p)?.map(|r| r[0].s()).unwrap_or_default();
            let what = if kind == "v" { "VIEW" } else { "MATERIALIZED VIEW" };
            b.push_str(&format!("CREATE {what} {name} AS\n{};\n", def.trim_end_matches([';', ' ', '\n'])));
            if kind == "m" {
                // a materialized view's indexes (REFRESH … CONCURRENTLY needs its unique one)
                let idx = c.rows("SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i WHERE i.indrelid = $1::int8::oid ORDER BY 1", &p)?;
                if !idx.is_empty() {
                    b.push('\n');
                    for r in idx {
                        b.push_str(&format!("{};\n", r[0].s()));
                    }
                }
            }
        }
        _ => {
            let rows = c.rows(
                r"SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull,
       pg_get_expr(ad.adbin, ad.adrelid), a.attidentity::text, a.attgenerated::text,
       CASE WHEN a.attcollation <> t.typcollation AND a.attcollation <> 0 THEN (SELECT quote_ident(collname) FROM pg_collation WHERE oid = a.attcollation) END
FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid
LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
WHERE a.attrelid = $1::int8::oid AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
                &p,
            )?;
            let mut lines = vec![];
            for r in rows {
                let mut l = format!("  {} {}", quote_ident(d, &r[0].s()), r[1].s());
                if let Some(coll) = r[6].opt_s() {
                    l.push_str(&format!(" COLLATE {coll}"));
                }
                let def = r[3].opt_s();
                let (ident, generated) = (r[4].s(), r[5].s());
                if generated == "s" {
                    l.push_str(&format!(" GENERATED ALWAYS AS ({}) STORED", def.unwrap_or_default()));
                } else if ident == "a" {
                    l.push_str(" GENERATED ALWAYS AS IDENTITY");
                } else if ident == "d" {
                    l.push_str(" GENERATED BY DEFAULT AS IDENTITY");
                } else if let Some(def) = def {
                    l.push_str(&format!(" DEFAULT {def}"));
                }
                if r[2].b() {
                    l.push_str(" NOT NULL");
                }
                lines.push(l);
            }
            for r in c.rows(
                r"SELECT conname::text, pg_get_constraintdef(oid, true) FROM pg_constraint
WHERE conrelid = $1::int8::oid AND contype IN ('p','u','f','c','x')
ORDER BY CASE contype WHEN 'p' THEN 0 WHEN 'u' THEN 1 WHEN 'c' THEN 2 WHEN 'x' THEN 3 ELSE 4 END, conname",
                &p,
            )? {
                lines.push(format!("  CONSTRAINT {} {}", quote_ident(d, &r[0].s()), r[1].s()));
            }
            b.push_str(&format!("CREATE TABLE {name} (\n{}\n)", lines.join(",\n")));
            if let Ok(Some(r)) = c.first("SELECT pg_get_partkeydef($1::int8::oid)", &p) {
                if let Some(pk) = r[0].opt_s().filter(|s| !s.is_empty()) {
                    b.push_str(&format!(" PARTITION BY {pk}"));
                }
            }
            b.push_str(";\n");
            let idx = c.rows(
                r"SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i
WHERE i.indrelid = $1::int8::oid AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = i.indexrelid AND c.contype IN ('p','u','x'))
ORDER BY 1",
                &p,
            )?;
            if !idx.is_empty() {
                b.push('\n');
                for r in idx {
                    b.push_str(&format!("{};\n", r[0].s()));
                }
            }
        }
    }
    let mut comments = vec![];
    if let Ok(Some(r)) = c.first("SELECT obj_description($1::int8::oid, 'pg_class')", &p) {
        if let Some(tc) = r[0].opt_s() {
            let obj = match kind.as_str() {
                "v" => "VIEW",
                "m" => "MATERIALIZED VIEW",
                _ => "TABLE",
            };
            comments.push(format!("COMMENT ON {obj} {name} IS {};", quote_lit(&tc)));
        }
    }
    if let Ok(rows) = c.rows(
        r"SELECT a.attname::text, col_description($1::int8::oid, a.attnum) FROM pg_attribute a
WHERE a.attrelid = $1::int8::oid AND a.attnum > 0 AND NOT a.attisdropped AND col_description($1::int8::oid, a.attnum) IS NOT NULL ORDER BY a.attnum",
        &p,
    ) {
        for r in rows {
            comments.push(format!("COMMENT ON COLUMN {name}.{} IS {};", quote_ident(d, &r[0].s()), quote_lit(&r[1].s())));
        }
    }
    if !comments.is_empty() {
        b.push_str(&format!("\n{}\n", comments.join("\n")));
    }
    if let Ok(trigs) = triggers(c, &schema, table) {
        if !trigs.is_empty() {
            b.push('\n');
            for t in trigs {
                b.push_str(&format!("{};\n", t.definition));
            }
        }
    }
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_lower_bounds() {
        // int4[] '[0:2]={1,2,3}': ndim 1, no nulls, elem oid 23, dim (3, lb 0), then 3 elements
        let mut b = vec![];
        for v in [1i32, 0, 23, 3, 0] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        for v in [1i32, 2, 3] {
            b.extend_from_slice(&4i32.to_be_bytes());
            b.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(decode_array(&Type::INT4, &b), "[0:2]={1,2,3}");
        b[16..20].copy_from_slice(&1i32.to_be_bytes());
        assert_eq!(decode_array(&Type::INT4, &b), "{1,2,3}");
    }

    #[test]
    fn far_dates() {
        // agrees with chrono where both work
        for days in [-700_000i64, -1, 0, 59, 60, 365, 10_000, 1_000_000, 80_000_000] {
            let c = pg_epoch().checked_add_signed(Duration::days(days)).unwrap();
            assert_eq!(fmt_far_date(days), fmt_date(c), "{days}");
        }
        assert!(decode(&Type::DATE, &2_147_483_000i32.to_be_bytes()).s().len() > 10);
        assert!(!decode(&Type::DATE, &(180_000_000i32).to_be_bytes()).s().is_empty());
        let ts = decode(&Type::TIMESTAMP, &(9_000_000_000_000_000_000i64).to_be_bytes()).s();
        assert!(ts.contains('-') && ts.contains(':'), "{ts}");
    }

    #[test]
    fn numeric_decoding() {
        // 12345.678: ndigits 3, weight 1, sign 0, dscale 3, digits [1, 2345, 6780]
        let mut b = vec![];
        for v in [3i16, 1, 0, 3, 1, 2345, 6780] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(decode_numeric(&b), "12345.678");
        // 0.05: ndigits 1, weight -1, dscale 2, digits [500]
        let mut b = vec![];
        for v in [1i16, -1, 0, 2, 500] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(decode_numeric(&b), "0.05");
        assert_eq!(fmt_time(3_723_500_000), "01:02:03.5");
        assert_eq!(fmt_offset(3600), "+01");
        assert_eq!(fmt_offset(-19800), "-05:30");
    }

    #[test]
    fn odd_types_decoding() {
        // tsvector 'cat':3 'fat':2A
        let mut b = 2i32.to_be_bytes().to_vec();
        b.extend_from_slice(b"cat\0");
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&3u16.to_be_bytes());
        b.extend_from_slice(b"fat\0");
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&(2u16 | 0xC000).to_be_bytes());
        assert_eq!(decode_tsvector(&b).unwrap(), "'cat':3 'fat':2A");
        // box (1,1),(0,0)
        let b: Vec<u8> = [1f64, 1., 0., 0.].iter().flat_map(|f| f.to_be_bytes()).collect();
        assert_eq!(decode_geometry(&Type::BOX, &b).unwrap(), "(1,1),(0,0)");
        assert_eq!(decode_geometry(&Type::LSEG, &b).unwrap(), "[(1,1),(0,0)]");
        assert!(decode_geometry(&Type::BOX, &b[..10]).is_none(), "short input must not panic");
        // hstore a=>1, b=>NULL
        let mut h = 2i32.to_be_bytes().to_vec();
        for (k, v) in [("a", Some("1")), ("b", None)] {
            h.extend_from_slice(&(k.len() as i32).to_be_bytes());
            h.extend_from_slice(k.as_bytes());
            match v {
                Some(v) => {
                    h.extend_from_slice(&(v.len() as i32).to_be_bytes());
                    h.extend_from_slice(v.as_bytes());
                }
                None => h.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        assert_eq!(decode_hstore(&h).unwrap(), "\"a\"=>\"1\", \"b\"=>NULL");
        assert!(no_binary_type(&Type::ACLITEM) && no_binary_type(&Type::ACLITEM_ARRAY) && !no_binary_type(&Type::TEXT));
    }
}
