//! Small shared helpers.
use crate::error::{Error, ErrorCode};

pub(crate) fn err(code: ErrorCode, msg: impl Into<String>) -> Error {
    Error::new(code, msg)
}

pub(crate) fn invalid(msg: impl Into<String>) -> Error {
    Error::new(ErrorCode::Invalid, msg)
}

pub(crate) fn not_found(msg: impl Into<String>) -> Error {
    Error::new(ErrorCode::NotFound, msg)
}

pub(crate) fn internal(msg: impl Into<String>) -> Error {
    Error::new(ErrorCode::Internal, msg)
}

/// 8 random bytes as hex (same id shape as the Go version).
pub(crate) fn new_id() -> String {
    let u = uuid::Uuid::new_v4();
    hex::encode(&u.as_bytes()[..8])
}

/// RFC 3339 UTC, second precision ("2026-11-17T10:02:49Z").
pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Cuts `s` to at most `max` bytes on a char boundary.
pub(crate) fn cut_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut i = max;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

pub(crate) fn elapsed_ms(start: std::time::Instant) -> i64 {
    start.elapsed().as_millis() as i64
}

pub(crate) fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }
    path.to_string()
}
