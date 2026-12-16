//! Error type with stable codes the UI can react to. SHARED CONTRACT.
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    NotFound,
    Invalid,
    NotConnected,
    /// The connection is read-only.
    ReadOnly,
    NoPrimaryKey,
    Canceled,
    /// The connection uses PasswordMode::Ask (or has no saved password and the server wants one):
    /// ask the user, then call `Core::connect(id, Some(password))`.
    PasswordRequired,
    Db,
    Ssh,
    Unsupported,
    Internal,
}

#[derive(Clone, Debug)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Error { code, message: message.into() }
    }
    pub fn db(message: impl fmt::Display) -> Self {
        Error::new(ErrorCode::Db, clean_message(&message.to_string()))
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Error::new(ErrorCode::Invalid, message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// Makes a driver / OS error message short and human: no `IoError { … }` style wrappers, no
/// "(os error 61)" suffixes, common network failures in plain words.
pub(crate) fn clean_message(msg: &str) -> String {
    let mut s = msg.trim().to_string();
    // "IoError { Broken pipe (os error 32) }" -> "Broken pipe (os error 32)"
    loop {
        let t = s.trim();
        let Some(open) = t.find(" { ") else { break };
        let head = &t[..open];
        if !(head.ends_with("Error") && head.chars().all(|c| c.is_ascii_alphanumeric()) && t.ends_with(" }")) {
            break;
        }
        // "IoError { }": the " }" overlaps the " { " (start past end): keep the text as is
        let Some(inner) = t.get(open + 3..t.len() - 2) else { break };
        s = inner.trim().to_string();
    }
    // "(os error 61)"
    while let Some(i) = s.find(" (os error ") {
        match s[i..].find(')') {
            Some(j) => s.replace_range(i..i + j + 1, ""),
            None => break,
        }
    }
    // mysql: "Could not connect to address `host:port': reason"
    if let Some(rest) = s.strip_prefix("Could not connect to address `") {
        if let Some((addr, reason)) = rest.split_once("': ") {
            return format!("Cannot connect to {addr}: {}", connect_reason(reason));
        }
    }
    let lower = s.to_lowercase();
    let plain = [
        ("broken pipe", "the connection to the server was lost (broken pipe)"),
        ("connection reset by peer", "the connection to the server was reset"),
        ("failed to fill whole buffer", "the server closed the connection"),
        ("unexpected end of file", "the server closed the connection"),
        ("unexpected eof", "the server closed the connection"),
        ("server disconnected", "the server closed the connection"),
        ("database is locked", "the database file is locked by another program; try again in a moment"),
        ("file is not a database", "this file is not an SQLite database (or it is encrypted)"),
        ("unable to open database file", "cannot open the database file; check the path and its permissions"),
    ];
    for (needle, text) in plain {
        if lower == needle || lower.ends_with(needle) && s.len() < needle.len() + 40 {
            return text.to_string();
        }
    }
    s
}

/// Plain words for the usual reasons a TCP / socket connect fails.
pub(crate) fn connect_reason(reason: &str) -> String {
    let r = clean_message(reason);
    let l = r.to_lowercase();
    if l.contains("connection refused") {
        "connection refused. Is the server running and listening on this port?".into()
    } else if l.contains("failed to lookup address") || l.contains("nodename nor servname") || l.contains("name or service not known") || l.contains("no such host") {
        "host name not found. Check the host.".into()
    } else if l.contains("no such file or directory") {
        "socket file not found. Is the server running?".into()
    } else if l.contains("timed out") || l.contains("timeout") || l.contains("deadline has elapsed") {
        "no answer. Check the host and port, and your firewall or VPN.".into()
    } else if l.contains("no route to host") || l.contains("network is unreachable") || l.contains("host is down") {
        "host unreachable. Check your network or VPN.".into()
    } else if l.contains("permission denied") || l.contains("operation not permitted") {
        "permission denied.".into()
    } else {
        r
    }
}

/// A TLS failure, with what to do about it.
pub(crate) fn tls_message(detail: &str) -> String {
    let d = clean_message(detail);
    let l = d.to_lowercase();
    if l.contains("does not support tls") || l.contains("does not support ssl") || l.contains("ssl not") {
        return "The server does not support TLS. Set SSL mode to “disable” or “prefer”.".into();
    }
    if l.contains("certificate") || l.contains("cert") || l.contains("trust") || l.contains("hostname") || l.contains("verify") {
        return format!("The server's TLS certificate was not accepted ({d}). Use SSL mode “require” to encrypt without verifying it.");
    }
    format!("TLS handshake failed: {d}")
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Error::new(ErrorCode::Internal, clean_message(&format!("{e:#}")))
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::db(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::new(ErrorCode::Internal, clean_message(&e.to_string()))
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::clean_message;

    #[test]
    fn cleans_driver_messages() {
        assert_eq!(clean_message("IoError { Connection refused (os error 61) }"), "Connection refused");
        assert_eq!(clean_message("IoError { }"), "IoError { }");
        assert_eq!(
            clean_message("DriverError { Could not connect to address `x:1': Connection refused (os error 61) }"),
            "Cannot connect to x:1: connection refused. Is the server running and listening on this port?"
        );
        assert_eq!(
            clean_message("Could not connect to address `h.invalid:3306': failed to lookup address information: nodename nor servname provided, or not known"),
            "Cannot connect to h.invalid:3306: host name not found. Check the host."
        );
        assert!(super::tls_message("The validity period in the certificate exceeds the maximum allowed.").contains("“require”"));
        assert_eq!(clean_message("Broken pipe (os error 32)"), "the connection to the server was lost (broken pipe)");
        assert_eq!(clean_message("server disconnected"), "the server closed the connection");
        assert_eq!(clean_message("Table 'x' doesn't exist (MySQL error 1146)"), "Table 'x' doesn't exist (MySQL error 1146)");
    }
}
