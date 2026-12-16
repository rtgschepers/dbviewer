//! Laravel-style .env files and pasted connection strings (URLs, JDBC, Go MySQL DSNs, libpq
//! key=value, .env lines) -> a prefilled ConnectionConfig. Port of the Go `envimport` package.
use crate::error::Result;
use crate::model::*;
use crate::util::invalid;
use std::collections::BTreeMap;
use std::path::Path;

fn new_config() -> ConnectionConfig {
    ConnectionConfig::default()
}

/// KEY=VALUE lines -> vars (+ warnings for undefined ${VAR} references).
fn parse_vars(text: &str) -> (BTreeMap<String, String>, Vec<String>) {
    let mut vars = BTreeMap::new();
    let mut warnings = vec![];
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for line in text.lines() {
        let mut line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export") {
            if rest.starts_with([' ', '\t']) {
                line = rest.trim();
            }
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim().to_string();
        let v = v.trim();
        let val = if let Some(rest) = v.strip_prefix('"') {
            expand(&scan_quoted(rest, '"', true), &vars, &k, &mut warnings)
        } else if let Some(rest) = v.strip_prefix('\'') {
            scan_quoted(rest, '\'', false)
        } else {
            let v = match v.find(" #") {
                Some(i) => v[..i].trim(),
                None => v,
            };
            expand(v, &vars, &k, &mut warnings)
        };
        vars.insert(k, val);
    }
    (vars, warnings)
}

fn scan_quoted(s: &str, q: char, escapes: bool) -> String {
    let mut b = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if escapes && c == '\\' {
            if let Some(n) = it.next() {
                b.push(match n {
                    'n' => '\n',
                    't' => '\t',
                    other => other,
                });
            }
            continue;
        }
        if c == q {
            if !escapes && it.peek() == Some(&q) {
                b.push(q);
                it.next();
                continue;
            }
            return b;
        }
        b.push(c);
    }
    b
}

fn expand(v: &str, vars: &BTreeMap<String, String>, key: &str, warnings: &mut Vec<String>) -> String {
    let mut out = String::new();
    let mut rest = v;
    while let Some(i) = rest.find("${") {
        let after = &rest[i + 2..];
        let Some(end) = after.find('}') else { break };
        let name = &after[..end];
        let valid = !name.is_empty()
            && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        out.push_str(&rest[..i]);
        if valid {
            match vars.get(name) {
                Some(val) => out.push_str(val),
                None => warnings.push(format!("{key}: ${{{name}}} is not defined (expanded to an empty string)")),
            }
        } else {
            out.push_str(&rest[i..i + 2 + end + 1]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn nullish(v: &str) -> bool {
    matches!(v.to_lowercase().as_str(), "null" | "(null)" | "empty" | "(empty)")
}

const DB_KEYS: &[&str] = &["DB_CONNECTION", "DB_HOST", "DB_PORT", "DB_SOCKET", "DB_DATABASE", "DB_USERNAME", "DB_PASSWORD", "DATABASE_URL", "DB_URL"];

fn driver_for(scheme: &str) -> Option<Driver> {
    match scheme.to_lowercase().as_str() {
        "postgres" | "postgresql" | "pgsql" | "pg" => Some(Driver::Postgres),
        "mysql" | "mariadb" | "mysqlx" => Some(Driver::Mysql),
        "sqlite" | "sqlite3" | "file" => Some(Driver::Sqlite),
        _ => None,
    }
}

fn mask_url(raw: &str) -> String {
    if let (Some(j), Some(at)) = (raw.find("://"), raw.rfind('@')) {
        if j < at {
            if let Some(k) = raw[j + 3..at].find(':') {
                return format!("{}••••{}", &raw[..j + 3 + k + 1], &raw[at..]);
            }
        }
    }
    raw.to_string()
}

/// Laravel .env text -> config. `base_dir` resolves relative SQLite paths.
pub(crate) fn parse(text: &str, base_dir: Option<&Path>) -> EnvImportResult {
    let (mut vars, warnings) = parse_vars(text);
    for v in vars.values_mut() {
        if nullish(v) {
            v.clear();
        }
    }
    let mut res = EnvImportResult { warnings, ..Default::default() };
    for k in DB_KEYS.iter().chain(["APP_NAME", "APP_ENV"].iter()) {
        if let Some(v) = vars.get(*k) {
            let shown = match *k {
                "DB_PASSWORD" if !v.is_empty() => "••••".to_string(),
                "DATABASE_URL" | "DB_URL" => mask_url(v),
                _ => v.clone(),
            };
            res.found.insert(k.to_string(), shown);
        }
    }
    let get = |k: &str| vars.get(k).cloned().unwrap_or_default();
    let mut c = new_config();
    let mut have_driver = false;
    let mut from_url = false;
    let url = if !get("DATABASE_URL").is_empty() { get("DATABASE_URL") } else { get("DB_URL") };
    if !url.is_empty() {
        let mut r2 = EnvImportResult::default();
        match parse_url(&mut c, &mut r2, &url, false) {
            Ok(()) => {
                from_url = true;
                have_driver = true;
                let ignored: Vec<&str> = ["DB_CONNECTION", "DB_HOST", "DB_PORT", "DB_DATABASE", "DB_USERNAME", "DB_PASSWORD", "DB_SOCKET"]
                    .into_iter()
                    .filter(|k| !get(k).is_empty() && !url_left_empty(&c, k))
                    .collect();
                if !ignored.is_empty() {
                    res.warnings.push(format!("DATABASE_URL takes precedence; ignored {}", ignored.join(", ")));
                }
            }
            Err(e) => res.warnings.push(format!("DATABASE_URL ignored: {e}")),
        }
    }
    if !have_driver {
        match get("DB_CONNECTION").to_lowercase().as_str() {
            "pgsql" | "postgres" | "postgresql" => {
                c.driver = Driver::Postgres;
                have_driver = true;
            }
            "mysql" | "mariadb" => {
                c.driver = Driver::Mysql;
                have_driver = true;
            }
            "sqlite" => {
                c.driver = Driver::Sqlite;
                have_driver = true;
            }
            "" => {
                if vars.contains_key("DB_HOST") {
                    c.driver = Driver::Mysql;
                    have_driver = true;
                    res.warnings.push("DB_CONNECTION missing, assuming mysql".into());
                }
            }
            other => res.warnings.push(format!("unsupported DB_CONNECTION {other}")),
        }
    }
    let use_key = |k: &str, c: &ConnectionConfig| -> Option<String> {
        let v = get(k);
        if v.is_empty() || (from_url && !url_left_empty(c, k)) { None } else { Some(v) }
    };
    if let Some(v) = use_key("DB_HOST", &c) {
        c.host = v;
    }
    if let Some(v) = use_key("DB_PORT", &c) {
        match v.parse() {
            Ok(p) => c.port = p,
            Err(_) => res.warnings.push(format!("invalid DB_PORT {v}")),
        }
    }
    if let Some(v) = use_key("DB_SOCKET", &c) {
        c.socket = v;
    }
    if let Some(v) = use_key("DB_USERNAME", &c) {
        c.user = v;
    }
    if let Some(v) = vars.get("DB_PASSWORD") {
        if !from_url || c.password.is_none() {
            c.password = Some(v.clone());
        }
    }
    if let Some(v) = use_key("DB_DATABASE", &c) {
        if c.driver == Driver::Sqlite {
            c.file_path = v;
        } else {
            c.database = v;
        }
    }
    if have_driver && c.driver == Driver::Sqlite {
        if c.file_path.is_empty() {
            c.file_path = "database/database.sqlite".into();
        }
        if c.file_path == ":memory:" {
            res.warnings.push(
                "in-memory SQLite database (:memory:) cannot be opened from outside the app; pick the database file".into(),
            );
            c.file_path.clear();
        } else if let Some(b) = base_dir {
            if !Path::new(&c.file_path).is_absolute() && !c.file_path.starts_with("~/") {
                c.file_path = b.join(&c.file_path).to_string_lossy().into_owned();
            }
        }
        c.host.clear();
        c.port = 0;
        c.socket.clear();
        c.user.clear();
        c.password = None;
    }
    if !c.socket.is_empty() && (c.host == "127.0.0.1" || c.host == "localhost") {
        res.warnings.push("both DB_HOST and DB_SOCKET set; the socket is used".into());
    }
    if have_driver && c.driver == Driver::Postgres && c.database.is_empty() {
        c.database = "postgres".into();
    }
    let app = get("APP_NAME");
    c.name = if !app.is_empty() && !c.database.is_empty() {
        format!("{app} ({})", c.database)
    } else if !c.database.is_empty() {
        c.database.clone()
    } else if !c.file_path.is_empty() {
        Path::new(&c.file_path).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    } else {
        String::new()
    };
    if matches!(get("APP_ENV").to_lowercase().as_str(), "production" | "prod") {
        c.color = ConnColor::Red;
        c.read_only = true;
        res.warnings.push("APP_ENV=production: color set to red and read-only enabled".into());
    }
    if !have_driver {
        res.warnings.push("no database settings found".into());
    }
    res.config = c;
    res
}

fn url_left_empty(c: &ConnectionConfig, key: &str) -> bool {
    match key {
        "DB_HOST" => c.host.is_empty(),
        "DB_PORT" => c.port == 0,
        "DB_DATABASE" => c.database.is_empty() && c.file_path.is_empty(),
        "DB_USERNAME" => c.user.is_empty(),
        "DB_PASSWORD" => c.password.is_none(),
        "DB_SOCKET" => c.socket.is_empty(),
        "DB_CONNECTION" => false,
        _ => true,
    }
}

pub(crate) fn parse_file(path: &Path) -> Result<EnvImportResult> {
    let text = std::fs::read_to_string(path).map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    let mut res = parse(&text, path.parent());
    res.source_path = path.to_string_lossy().into_owned();
    Ok(res)
}

// ---------------------------------------------------------------------------
// Connection strings

const ERR_UNKNOWN: &str = "unrecognized connection string: paste a URL (mysql://, postgres://, sqlite://…), a JDBC URL, a Go MySQL DSN (user:pass@tcp(host:3306)/db), libpq key=value pairs or .env lines";

fn is_env_line(l: &str) -> bool {
    let mut l = l.trim_start();
    if let Some(r) = l.strip_prefix("export") {
        if r.starts_with(char::is_whitespace) {
            l = r.trim_start();
        }
    }
    let mut chars = l.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_uppercase()) {
        return false;
    }
    let rest: String = l.chars().skip_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_').collect();
    rest.trim_start().starts_with('=')
}

fn has_scheme(s: &str) -> bool {
    let Some(i) = s.find(':') else { return false };
    let sch = &s[..i];
    !sch.is_empty()
        && sch.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && sch.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

fn is_libpq(s: &str) -> bool {
    let t = s.trim_start();
    let key: String = t.chars().take_while(|c| c.is_ascii_lowercase() || *c == '_').collect();
    !key.is_empty() && t[key.len()..].trim_start().starts_with('=')
}

/// user:pass@tcp(host:port)/db?params -> (userinfo, proto, addr, db, query)
fn split_mysql_dsn(s: &str) -> Option<(String, String, String, String, String)> {
    let mut proto_at = None;
    for p in ["@tcp(", "@tcp6(", "@unix("] {
        if let Some(i) = s.rfind(p) {
            if proto_at.is_none_or(|j| i > j) {
                proto_at = Some(i);
            }
        }
    }
    let (userinfo, rest) = match proto_at {
        Some(i) => (s[..i].to_string(), &s[i + 1..]),
        None => (String::new(), s),
    };
    let open = rest.find('(')?;
    let proto = &rest[..open];
    if !matches!(proto, "tcp" | "tcp6" | "unix") {
        return None;
    }
    let close = rest[open..].find(')')? + open;
    let addr = rest[open + 1..close].to_string();
    let after = rest[close + 1..].strip_prefix('/')?;
    let (db, q) = match after.split_once('?') {
        Some((d, q)) => (d, q),
        None => (after, ""),
    };
    Some((userinfo, proto.to_string(), addr, db.to_string(), q.to_string()))
}

fn trim_quotes(mut s: &str) -> &str {
    while s.len() >= 2 {
        let (f, l) = (s.as_bytes()[0], s.as_bytes()[s.len() - 1]);
        if matches!(f, b'"' | b'\'' | b'`') && f == l {
            s = s[1..s.len() - 1].trim();
        } else {
            break;
        }
    }
    s
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() {
            let h = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
            out.push(h(b[i + 1]) * 16 + h(b[i + 2]));
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

pub(crate) fn parse_connection_string(text: &str) -> Result<EnvImportResult> {
    let s = text.trim().trim_start_matches('\u{feff}');
    let s = trim_quotes(s);
    if s.is_empty() {
        return Err(invalid("the connection string is empty"));
    }
    let mut res = EnvImportResult::default();
    let mut c = new_config();
    if s.lines().any(is_env_line) {
        let mut r = parse(text, None);
        if r.warnings.iter().any(|w| w == "no database settings found") {
            return Err(invalid("no database settings found in the pasted lines (DB_CONNECTION, DB_HOST… or DATABASE_URL)"));
        }
        r.found.insert("format".into(), "env".into());
        return Ok(r);
    }
    if s.to_lowercase().starts_with("jdbc:") {
        res.found.insert("format".into(), "jdbc".into());
        parse_url(&mut c, &mut res, &s[5..], true)?;
    } else if let Some((userinfo, proto, addr, db, q)) = split_mysql_dsn(s).filter(|_| !s.contains("://")) {
        res.found.insert("format".into(), "mysql-dsn".into());
        c.driver = Driver::Mysql;
        if !userinfo.is_empty() {
            match userinfo.split_once(':') {
                Some((u, p)) => {
                    c.user = u.into();
                    c.password = Some(p.into());
                }
                None => c.user = userinfo,
            }
        }
        if proto == "unix" {
            c.socket = addr;
        } else {
            set_host_port(&mut c, &mut res, &addr)?;
        }
        c.database = unescape(&db);
        apply_query(&mut c, &mut res, &q);
    } else if has_scheme(s) {
        res.found.insert("format".into(), "url".into());
        parse_url(&mut c, &mut res, s, false)?;
    } else if is_libpq(s) {
        res.found.insert("format".into(), "libpq".into());
        parse_libpq(&mut c, &mut res, s)?;
    } else {
        return Err(invalid(ERR_UNKNOWN));
    }
    finish(&mut c);
    summarize(&mut res, &c);
    res.config = c;
    Ok(res)
}

fn finish(c: &mut ConnectionConfig) {
    if c.driver == Driver::Postgres && c.database.is_empty() {
        c.database = "postgres".into();
    }
    c.name = if c.driver == Driver::Sqlite && !c.file_path.is_empty() {
        Path::new(&c.file_path).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    } else if !c.database.is_empty() && !c.host.is_empty() && c.host != "127.0.0.1" && c.host != "localhost" {
        format!("{} @ {}", c.database, c.host)
    } else if !c.database.is_empty() {
        c.database.clone()
    } else if !c.host.is_empty() {
        c.host.clone()
    } else if !c.socket.is_empty() {
        format!("{} (socket)", c.driver.label().to_lowercase())
    } else {
        String::new()
    };
}

fn summarize(res: &mut EnvImportResult, c: &ConnectionConfig) {
    let mut add = |k: &str, v: String| {
        if !v.is_empty() {
            res.found.insert(k.into(), v);
        }
    };
    add("driver", format!("{:?}", c.driver).to_lowercase());
    add("host", c.host.clone());
    if c.port != 0 {
        add("port", c.port.to_string());
    }
    add("socket", c.socket.clone());
    add("user", c.user.clone());
    add("database", c.database.clone());
    add("file", c.file_path.clone());
    add("sslMode", c.ssl_mode.clone());
    add("schema", c.default_schema.clone());
    if let Some(p) = &c.password {
        res.found.insert("password".into(), if p.is_empty() { String::new() } else { "••••".into() });
    }
}

fn set_host_port(c: &mut ConnectionConfig, res: &mut EnvImportResult, hp: &str) -> Result<()> {
    if hp.is_empty() {
        return Ok(());
    }
    let mut hp = hp;
    if hp.contains(',') {
        res.warnings.push("several hosts given; using the first one".into());
        hp = hp.split(',').next().unwrap_or("");
    }
    let (host, port) = if let Some(rest) = hp.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(|| invalid(format!("unterminated IPv6 address {hp:?}")))?;
        (&rest[..end], rest[end + 1..].trim_start_matches(':'))
    } else if hp.matches(':').count() == 1 {
        hp.split_once(':').unwrap()
    } else {
        (hp, "")
    };
    c.host = unescape(host);
    if !port.is_empty() {
        let p: u16 = port.parse().ok().filter(|p| *p > 0).ok_or_else(|| invalid(format!("invalid port {port:?}")))?;
        c.port = p;
    }
    Ok(())
}

fn map_ssl(v: &str) -> Option<&'static str> {
    Some(match v.trim().to_lowercase().as_str() {
        "disable" | "disabled" | "false" | "0" | "off" | "no" => "disable",
        "allow" | "prefer" | "preferred" => "prefer",
        "require" | "required" | "true" | "1" | "on" | "yes" | "skip-verify" => "require",
        "verify-ca" | "verify_ca" => "verify-ca",
        "verify-full" | "verify_full" | "verify_identity" | "verify-identity" => "verify-full",
        _ => return None,
    })
}

const SILENT_QUERY: &[&str] = &[
    "application_name", "parsetime", "loc", "timeout", "readtimeout", "writetimeout", "connect_timeout",
    "allownativepasswords", "characterencoding", "useunicode", "servertimezone", "collation", "interpolateparams",
    "multistatements", "clientfoundrows", "columnswithalias", "autoreconnect", "zerodatetimebehavior",
    "allowpublickeyretrieval", "target_session_attrs",
];

fn apply_query(c: &mut ConnectionConfig, res: &mut EnvImportResult, query: &str) {
    if query.is_empty() {
        return;
    }
    let mut pairs: Vec<(String, String)> = query
        .split(['&', ';'])
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (unescape(&k.replace('+', " ")), unescape(&v.replace('+', " ")))
        })
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    pairs.dedup_by(|a, b| a.0 == b.0);
    let mut ignored = vec![];
    for (k, v) in pairs {
        let lk = k.to_lowercase();
        match lk.as_str() {
            "sslmode" | "ssl-mode" | "ssl_mode" | "tls" | "ssl" | "usessl" => match map_ssl(&v) {
                Some(m) => c.ssl_mode = m.into(),
                None => res.warnings.push(format!("unknown {k} value {v:?}; SSL mode left at default")),
            },
            "socket" | "unix_socket" | "unixsocket" => c.socket = v,
            "host" => {
                if v.starts_with('/') {
                    c.socket = v;
                } else if c.host.is_empty() {
                    c.host = v;
                }
            }
            "port" => {
                if let (Ok(p), 0) = (v.parse(), c.port) {
                    c.port = p;
                }
            }
            "dbname" | "database" => {
                if c.database.is_empty() {
                    c.database = v;
                }
            }
            "user" | "username" => {
                if c.user.is_empty() {
                    c.user = v;
                }
            }
            "password" => {
                if c.password.is_none() {
                    c.password = Some(v);
                }
            }
            "schema" | "search_path" | "currentschema" => c.default_schema = v.split(',').next().unwrap_or("").trim().to_string(),
            "charset" => res.warnings.push(format!("charset={v} ignored (utf8mb4 is always used)")),
            "characterencoding" => {}
            _ => {
                if !SILENT_QUERY.contains(&lk.as_str()) {
                    ignored.push(k);
                }
            }
        }
    }
    if !ignored.is_empty() {
        res.warnings.push(format!("ignored parameters: {}", ignored.join(", ")));
    }
}

/// scheme://user:pass@host:port/db?params; the authority is split on the LAST '@'.
fn parse_url(c: &mut ConnectionConfig, res: &mut EnvImportResult, s: &str, _jdbc: bool) -> Result<()> {
    let colon = s.find(':').filter(|i| *i > 0).ok_or_else(|| invalid(ERR_UNKNOWN))?;
    let (scheme, rest) = (&s[..colon], &s[colon + 1..]);
    c.driver = driver_for(scheme)
        .ok_or_else(|| invalid(format!("unsupported scheme {scheme:?} (mysql, mariadb, postgres, postgresql, sqlite, file)")))?;
    if c.driver == Driver::Sqlite {
        return parse_sqlite_url(c, res, rest);
    }
    let mut rest = rest.strip_prefix("//").ok_or_else(|| invalid(format!("expected {scheme}://host/database")))?;
    if let Some(i) = rest.find('#') {
        if !rest[i..].contains('@') {
            rest = &rest[..i];
        }
    }
    let (userinfo, rest) = match rest.rfind('@') {
        Some(at) => (&rest[..at], &rest[at + 1..]),
        None => ("", rest),
    };
    let (hostpart, path) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let (path, query) = match path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (path, ""),
    };
    if !userinfo.is_empty() {
        match userinfo.split_once(':') {
            Some((u, p)) => {
                c.user = unescape(u);
                c.password = Some(unescape(p));
            }
            None => c.user = unescape(userinfo),
        }
    }
    set_host_port(c, res, hostpart)?;
    let db = path.trim_start_matches('/');
    if !db.is_empty() {
        c.database = unescape(db);
    }
    apply_query(c, res, query);
    Ok(())
}

fn parse_sqlite_url(c: &mut ConnectionConfig, res: &mut EnvImportResult, rest: &str) -> Result<()> {
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let path = if let Some(p) = path.strip_prefix("///") {
        format!("/{p}")
    } else if let Some(p) = path.strip_prefix("//") {
        p.strip_prefix("localhost").unwrap_or(p).to_string()
    } else {
        path.to_string()
    };
    let path = unescape(&path);
    if path.is_empty() || path == ":memory:" {
        return Err(invalid("the SQLite URL has no file path"));
    }
    if !path.starts_with("~/") && !Path::new(&path).is_absolute() {
        res.warnings.push(format!("relative SQLite path {path:?}; pick the file to make it absolute"));
    }
    c.file_path = path;
    if query.split('&').any(|kv| kv == "mode=ro" || kv == "immutable=1") {
        c.read_only = true;
        res.warnings.push("mode=ro: read-only enabled".into());
    }
    Ok(())
}

fn parse_libpq(c: &mut ConnectionConfig, res: &mut EnvImportResult, s: &str) -> Result<()> {
    let mut kv: BTreeMap<String, String> = BTreeMap::new();
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && b[i].is_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let eq = b[i..].iter().position(|&ch| ch == '=').ok_or_else(|| {
            let word: String = b[i..].iter().take_while(|ch| !ch.is_whitespace()).collect();
            invalid(format!("expected key=value at {word:?}"))
        })?;
        let key: String = b[i..i + eq].iter().collect::<String>().trim().to_lowercase();
        i += eq + 1;
        while i < b.len() && b[i] == ' ' {
            i += 1;
        }
        let mut val = String::new();
        if i < b.len() && b[i] == '\'' {
            i += 1;
            let mut closed = false;
            while i < b.len() {
                if b[i] == '\\' && i + 1 < b.len() {
                    val.push(b[i + 1]);
                    i += 2;
                    continue;
                }
                if b[i] == '\'' {
                    i += 1;
                    closed = true;
                    break;
                }
                val.push(b[i]);
                i += 1;
            }
            if !closed {
                return Err(invalid(format!("unterminated quoted value for {key}")));
            }
        } else {
            while i < b.len() && !b[i].is_whitespace() {
                if b[i] == '\\' && i + 1 < b.len() {
                    i += 1;
                }
                val.push(b[i]);
                i += 1;
            }
        }
        kv.insert(key, val);
    }
    const KNOWN: &[&str] = &[
        "host", "hostaddr", "port", "dbname", "user", "password", "sslmode", "options", "application_name", "connect_timeout",
        "sslrootcert", "sslcert", "sslkey", "target_session_attrs", "client_encoding", "passfile", "service",
    ];
    if !kv.keys().any(|k| KNOWN.contains(&k.as_str())) {
        return Err(invalid(ERR_UNKNOWN));
    }
    c.driver = Driver::Postgres;
    if let Some(h) = kv.get("host").filter(|h| !h.is_empty()) {
        if h.starts_with('/') {
            c.socket = h.clone();
        } else {
            set_host_port(c, res, h.split(',').next().unwrap_or(""))?;
        }
        if h.contains(',') {
            res.warnings.push("several hosts given; using the first one".into());
        }
    } else if let Some(h) = kv.get("hostaddr").filter(|h| !h.is_empty()) {
        c.host = h.clone();
    }
    if let Some(p) = kv.get("port").filter(|p| !p.is_empty()) {
        c.port = p.split(',').next().unwrap_or("").parse().map_err(|_| invalid(format!("invalid port {p:?}")))?;
    }
    c.database = kv.get("dbname").cloned().unwrap_or_default();
    c.user = kv.get("user").cloned().unwrap_or_default();
    if let Some(p) = kv.get("password") {
        c.password = Some(p.clone());
    }
    if let Some(v) = kv.get("sslmode") {
        match map_ssl(v) {
            Some(m) => c.ssl_mode = m.into(),
            None => res.warnings.push(format!("unknown sslmode {v:?}")),
        }
    }
    if let Some(o) = kv.get("options") {
        if let Some(i) = o.find("search_path=") {
            let v = &o[i + "search_path=".len()..];
            c.default_schema = v.split_whitespace().next().unwrap_or("").split(',').next().unwrap_or("").to_string();
        }
    }
    let ignored: Vec<&str> = kv
        .keys()
        .map(String::as_str)
        .filter(|k| !matches!(*k, "host" | "hostaddr" | "port" | "dbname" | "user" | "password" | "sslmode" | "options" | "application_name" | "connect_timeout"))
        .collect();
    if !ignored.is_empty() {
        res.warnings.push(format!("ignored parameters: {}", ignored.join(", ")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_files() {
        let r = parse(
            "APP_NAME=Shop\nAPP_ENV=production\nDB_CONNECTION=mysql\nDB_HOST=127.0.0.1\nDB_PORT=3307\nDB_DATABASE=shop\nDB_USERNAME=u\nDB_PASSWORD=\"p#w\" # c\nexport X=${DB_DATABASE}_x\n",
            None,
        );
        let c = &r.config;
        assert_eq!(c.driver, Driver::Mysql);
        assert_eq!(c.port, 3307);
        assert_eq!(c.password.as_deref(), Some("p#w"));
        assert_eq!(c.name, "Shop (shop)");
        assert!(c.read_only && c.color == ConnColor::Red);
        assert_eq!(r.found["DB_PASSWORD"], "••••");
        let r = parse("DATABASE_URL=postgres://a:b%40c@db.example.com:6432/app?sslmode=require\nDB_HOST=x\n", None);
        assert_eq!(r.config.driver, Driver::Postgres);
        assert_eq!(r.config.password.as_deref(), Some("b@c"));
        assert_eq!(r.config.ssl_mode, "require");
        assert!(r.warnings.iter().any(|w| w.contains("ignored DB_HOST")));
    }

    #[test]
    fn connection_strings() {
        let r = parse_connection_string("mysql://root:p@ss@localhost:3306/shop?charset=utf8mb4").unwrap();
        assert_eq!(r.config.password.as_deref(), Some("p@ss"));
        assert_eq!(r.config.database, "shop");
        let r = parse_connection_string("user:pw@tcp(10.0.0.1:3307)/db?parseTime=true").unwrap();
        assert_eq!(r.config.host, "10.0.0.1");
        assert_eq!(r.config.port, 3307);
        assert_eq!(r.found["format"], "mysql-dsn");
        let r = parse_connection_string("host=/tmp port=5433 dbname=x user=me password='a b'").unwrap();
        assert_eq!(r.config.socket, "/tmp");
        assert_eq!(r.config.password.as_deref(), Some("a b"));
        let r = parse_connection_string("jdbc:postgresql://h:5432/db?currentSchema=s").unwrap();
        assert_eq!(r.config.default_schema, "s");
        let r = parse_connection_string("sqlite:///tmp/a.db?mode=ro").unwrap();
        assert_eq!(r.config.file_path, "/tmp/a.db");
        assert!(r.config.read_only);
        assert!(parse_connection_string("hello world").is_err());
    }
}
