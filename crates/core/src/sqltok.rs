//! Small SQL tokenizer for the three dialects: statement splitting, read-only classification
//! and statement inspection (port of the Go `sqltok` package). It does not parse SQL; it only
//! has to agree with the servers on comments, strings, identifiers and keywords.
use crate::model::Driver;
use std::collections::HashSet;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Word,
    Ident,
    Str,
    Number,
    Param,
    Punct,
}

#[derive(Clone, Debug)]
pub(crate) struct Token {
    pub kind: Kind,
    pub text: String,
    /// Lowercased name for Word / Ident (unquoted), "" otherwise.
    pub lower: String,
    pub start: usize,
    pub end: usize,
}

impl Token {
    pub fn is(&self, w: &str) -> bool {
        self.kind == Kind::Word && self.lower == w
    }
    pub fn name(&self) -> &str {
        if matches!(self.kind, Kind::Word | Kind::Ident) { &self.lower } else { "" }
    }
    fn punct(&self, p: &str) -> bool {
        self.kind == Kind::Punct && self.text == p
    }
}

#[derive(Default, Debug)]
pub(crate) struct Tokens {
    pub tokens: Vec<Token>,
    pub unterminated: bool,
}

fn is_word_start(c: u8) -> bool {
    c == b'_' || c.is_ascii_alphabetic()
}
fn is_word_byte(c: u8) -> bool {
    is_word_start(c) || c.is_ascii_digit()
}
fn prev_is_word_char(s: &[u8], i: usize) -> bool {
    i > 0 && (is_word_byte(s[i - 1]) || s[i - 1] == b'$')
}

fn skip_line(s: &[u8], i: usize) -> usize {
    match s[i..].iter().position(|&c| c == b'\n') {
        Some(j) => i + j + 1,
        None => s.len(),
    }
}

fn skip_block_comment(s: &[u8], mut i: usize, nested: bool) -> (usize, bool) {
    let n = s.len();
    let mut depth = 0i32;
    while i < n {
        if s[i] == b'/' && i + 1 < n && s[i + 1] == b'*' {
            if depth == 0 || nested {
                depth += 1;
            }
            i += 2;
            continue;
        }
        if s[i] == b'*' && i + 1 < n && s[i + 1] == b'/' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return (i, true);
            }
            continue;
        }
        i += 1;
    }
    (n, false)
}

fn skip_quoted(s: &[u8], mut i: usize, q: u8, backslash: bool) -> (usize, bool) {
    let n = s.len();
    i += 1;
    while i < n {
        let c = s[i];
        if c == b'\\' && backslash {
            i += 2;
            continue;
        }
        if c == q {
            if i + 1 < n && s[i + 1] == q {
                i += 2;
                continue;
            }
            return (i + 1, true);
        }
        i += 1;
    }
    (n, false)
}

pub(crate) fn unquote(s: &str, q: char) -> String {
    let mut t = s;
    if t.len() >= 2 && t.starts_with(q) && t.ends_with(q) {
        t = &t[1..t.len() - 1];
    } else if t.starts_with(q) {
        t = &t[1..];
    }
    let qq: String = [q, q].iter().collect();
    t.replace(&qq, &q.to_string())
}

fn dollar_tag(s: &[u8]) -> Option<usize> {
    for j in 1..s.len() {
        let c = s[j];
        if c == b'$' {
            return Some(j + 1);
        }
        if !(c == b'_' || c.is_ascii_alphabetic() || c >= 0x80 || (j > 1 && c.is_ascii_digit())) {
            return None;
        }
    }
    None
}

fn find_sub(h: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || h.len() < needle.len() {
        return None;
    }
    h.windows(needle.len()).position(|w| w == needle)
}

fn char_at(sql: &str, i: usize) -> (char, usize) {
    let c = sql[i..].chars().next().unwrap_or('\u{FFFD}');
    (c, c.len_utf8())
}

/// Splits sql into tokens. Comments and whitespace are dropped.
pub(crate) fn tokenize(d: Driver, sql: &str) -> Tokens {
    tokenize_opts(d, sql, d == Driver::Mysql)
}

/// `backslash`: MySQL strings use backslash escapes (the default `sql_mode`). Off, strings end at
/// the first unpaired quote, as with NO_BACKSLASH_ESCAPES / ANSI_QUOTES: read-only checks look at
/// MySQL text both ways, so a server in either mode cannot see a statement they did not.
fn tokenize_opts(d: Driver, sql: &str, backslash: bool) -> Tokens {
    let s = sql.as_bytes();
    let n = s.len();
    let mysql = d == Driver::Mysql;
    let pg = d == Driver::Postgres;
    let sqlite = d == Driver::Sqlite;
    let mut r = Tokens::default();
    let mut exec_depth = 0;
    let mut i = 0;
    let add = |r: &mut Tokens, k: Kind, st: usize, e: usize, lower: String| {
        let e = e.min(n);
        let mut e2 = e;
        while e2 < n && !sql.is_char_boundary(e2) {
            e2 += 1;
        }
        r.tokens.push(Token { kind: k, text: sql[st..e2].to_string(), lower, start: st, end: e2 });
    };
    while i < n {
        let c = s[i];
        if matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0c | 0x0b) {
            i += 1;
        } else if c == b'-' && i + 1 < n && s[i + 1] == b'-' && (!mysql || i + 2 >= n || s[i + 2] <= b' ') {
            i = skip_line(s, i);
        } else if c == b'#' && mysql {
            i = skip_line(s, i);
        } else if c == b'/' && i + 1 < n && s[i + 1] == b'*' {
            if mysql && i + 2 < n && (s[i + 2] == b'!' || s[i + 2] == b'+') {
                let mut j = i + 3;
                if s[i + 2] == b'!' {
                    while j < n && j < i + 9 && s[j].is_ascii_digit() {
                        j += 1;
                    }
                }
                exec_depth += 1;
                i = j;
                continue;
            }
            let (j, ok) = skip_block_comment(s, i, pg);
            if !ok {
                r.unterminated = true;
            }
            i = j;
        } else if c == b'*' && i + 1 < n && s[i + 1] == b'/' && exec_depth > 0 {
            exec_depth -= 1;
            i += 2;
        } else if c == b'\'' {
            let (j, ok) = skip_quoted(s, i, b'\'', mysql && backslash);
            add(&mut r, Kind::Str, i, j, String::new());
            r.unterminated |= !ok;
            i = j;
        } else if (c == b'E' || c == b'e') && pg && i + 1 < n && s[i + 1] == b'\'' && !prev_is_word_char(s, i) {
            let (j, ok) = skip_quoted(s, i + 1, b'\'', true);
            add(&mut r, Kind::Str, i, j, String::new());
            r.unterminated |= !ok;
            i = j;
        } else if (c == b'U' || c == b'u')
            && pg
            && i + 2 < n
            && s[i + 1] == b'&'
            && (s[i + 2] == b'\'' || s[i + 2] == b'"')
            && !prev_is_word_char(s, i)
        {
            let q = s[i + 2];
            let (j, ok) = skip_quoted(s, i + 2, q, false);
            if q == b'\'' {
                add(&mut r, Kind::Str, i, j, String::new());
            } else {
                let lower = unquote(&sql[i + 2..j.min(n)], '"').to_lowercase();
                add(&mut r, Kind::Ident, i, j, lower);
            }
            r.unterminated |= !ok;
            i = j;
        } else if matches!(c, b'X' | b'x' | b'B' | b'b' | b'N' | b'n')
            && i + 1 < n
            && s[i + 1] == b'\''
            && !prev_is_word_char(s, i)
        {
            let (j, ok) = skip_quoted(s, i + 1, b'\'', mysql && backslash);
            add(&mut r, Kind::Str, i, j, String::new());
            r.unterminated |= !ok;
            i = j;
        } else if c == b'"' {
            if mysql {
                let (j, ok) = skip_quoted(s, i, b'"', backslash);
                add(&mut r, Kind::Str, i, j, String::new());
                r.unterminated |= !ok;
                i = j;
            } else {
                let (j, ok) = skip_quoted(s, i, b'"', false);
                let lower = unquote(&sql[i..j.min(n)], '"').to_lowercase();
                add(&mut r, Kind::Ident, i, j, lower);
                r.unterminated |= !ok;
                i = j;
            }
        } else if c == b'`' && !pg {
            let (j, ok) = skip_quoted(s, i, b'`', false);
            let lower = unquote(&sql[i..j.min(n)], '`').to_lowercase();
            add(&mut r, Kind::Ident, i, j, lower);
            r.unterminated |= !ok;
            i = j;
        } else if c == b'[' && sqlite {
            let j = match s[i..].iter().position(|&x| x == b']') {
                Some(j) => j,
                None => {
                    r.unterminated = true;
                    n - i - 1
                }
            };
            let inner_end = (i + j).max(i + 1).min(n);
            let lower = sql.get(i + 1..inner_end).unwrap_or("").to_lowercase();
            add(&mut r, Kind::Ident, i, i + j + 1, lower);
            i += j + 1;
        } else if c == b'$' && pg {
            if let Some(tl) = dollar_tag(&s[i..]) {
                let tag = &s[i..i + tl];
                let j = match find_sub(&s[i + tl..], tag) {
                    Some(e) => i + tl + e + tl,
                    None => {
                        r.unterminated = true;
                        n
                    }
                };
                add(&mut r, Kind::Str, i, j, String::new());
                i = j;
            } else if i + 1 < n && s[i + 1].is_ascii_digit() {
                let mut j = i + 1;
                while j < n && s[j].is_ascii_digit() {
                    j += 1;
                }
                add(&mut r, Kind::Param, i, j, String::new());
                i = j;
            } else {
                add(&mut r, Kind::Punct, i, i + 1, String::new());
                i += 1;
            }
        } else if c == b'?' {
            let mut j = i + 1;
            while sqlite && j < n && s[j].is_ascii_digit() {
                j += 1;
            }
            add(&mut r, Kind::Param, i, j, String::new());
            i = j;
        } else if (c == b':' || c == b'@')
            && i + 1 < n
            && is_word_start(s[i + 1])
            && !(c == b':' && i > 0 && s[i - 1] == b':')
        {
            // note: @@var starts with '@' followed by '@' (not a word start) -> handled below
            let mut j = i + 1;
            while j < n && is_word_byte(s[j]) {
                j += 1;
            }
            add(&mut r, Kind::Param, i, j, String::new());
            i = j;
        } else if c == b'@' && i + 2 < n && s[i + 1] == b'@' {
            let mut j = i + 2;
            while j < n && (is_word_byte(s[j]) || s[j] == b'.') {
                j += 1;
            }
            add(&mut r, Kind::Param, i, j, String::new());
            i = j;
        } else if c.is_ascii_digit() || (c == b'.' && i + 1 < n && s[i + 1].is_ascii_digit()) {
            let mut j = i;
            while j < n
                && (is_word_byte(s[j])
                    || s[j] == b'.'
                    || ((s[j] == b'+' || s[j] == b'-') && j > i && (s[j - 1] == b'e' || s[j - 1] == b'E')))
            {
                j += 1;
            }
            add(&mut r, Kind::Number, i, j, String::new());
            i = j;
        } else if is_word_start(c) {
            let mut j = i;
            while j < n {
                if is_word_byte(s[j]) || (s[j] == b'$' && !mysql && j > i) {
                    j += 1;
                    continue;
                }
                if s[j] >= 0x80 {
                    let (ch, sz) = char_at(sql, j);
                    if ch.is_alphanumeric() {
                        j += sz;
                        continue;
                    }
                }
                break;
            }
            add(&mut r, Kind::Word, i, j, sql[i..j].to_lowercase());
            i = j;
        } else if c >= 0x80 {
            if !sql.is_char_boundary(i) {
                i += 1;
                continue;
            }
            let (ch, sz) = char_at(sql, i);
            if ch.is_alphabetic() {
                let mut j = i + sz;
                while j < n {
                    if is_word_byte(s[j]) {
                        j += 1;
                        continue;
                    }
                    if s[j] >= 0x80 && sql.is_char_boundary(j) {
                        let (c2, s2) = char_at(sql, j);
                        if c2.is_alphanumeric() {
                            j += s2;
                            continue;
                        }
                    }
                    break;
                }
                add(&mut r, Kind::Word, i, j, sql[i..j].to_lowercase());
                i = j;
            } else {
                add(&mut r, Kind::Punct, i, i + sz, String::new());
                i += sz;
            }
        } else {
            let mut j = i + 1;
            if c == b':' && j < n && s[j] == b':' {
                j += 1;
            }
            add(&mut r, Kind::Punct, i, j, String::new());
            i = j;
        }
    }
    if exec_depth > 0 {
        r.unterminated = true;
    }
    r
}

/// One statement of a script.
pub(crate) struct Range {
    pub start: usize,
    pub end: usize,
    pub tokens: Vec<Token>,
}

/// `CREATE [OR REPLACE] [DEFINER=…] TRIGGER | PROCEDURE | FUNCTION | EVENT …`: its
/// BEGIN … END body holds `;`s that don't end the statement (the keyword must come before any
/// parenthesis, so `CREATE TABLE t (function int)` doesn't count).
fn is_trigger_body(cur: &[Token]) -> bool {
    if cur.len() < 2 || !cur[0].is("create") {
        return false;
    }
    cur[1..].iter().take(8).take_while(|t| !t.punct("(")).any(|t| t.is("trigger") || t.is("procedure") || t.is("function") || t.is("event"))
}

/// Splits a script into statements on top-level ';'. Token-less statements are dropped.
pub(crate) fn split(d: Driver, sql: &str) -> Vec<Range> {
    split_tokens(tokenize(d, sql))
}

fn split_tokens(res: Tokens) -> Vec<Range> {
    let mut out = vec![];
    let mut cur: Vec<Token> = vec![];
    let mut depth = 0i32;
    let mut begin_depth = 0i32;
    // CASE … END expressions / statements inside a body: their END doesn't close the BEGIN
    let mut case_depth = 0i32;
    let toks = res.tokens;
    let flush = |cur: &mut Vec<Token>, out: &mut Vec<Range>| {
        if !cur.is_empty() {
            let start = cur[0].start;
            let end = cur[cur.len() - 1].end;
            out.push(Range { start, end, tokens: std::mem::take(cur) });
        }
    };
    for i in 0..toks.len() {
        let t = &toks[i];
        if t.punct("(") {
            depth += 1;
        } else if t.punct(")") {
            if depth > 0 {
                depth -= 1;
            }
        } else if t.is("begin") && is_trigger_body(&cur) {
            begin_depth += 1;
        } else if t.is("case") && begin_depth > 0 && !(i > 0 && toks[i - 1].is("end")) {
            case_depth += 1;
        } else if t.is("end") && begin_depth > 0 {
            let next = toks.get(i + 1);
            // END IF / LOOP / WHILE / REPEAT close blocks whose openers aren't counted
            if next.is_some_and(|n| n.is("if") || n.is("loop") || n.is("while") || n.is("repeat")) {
            } else if case_depth > 0 {
                case_depth -= 1; // END or END CASE
            } else {
                begin_depth -= 1;
            }
        }
        if t.punct(";") && depth == 0 && begin_depth == 0 {
            flush(&mut cur, &mut out);
            continue;
        }
        cur.push(t.clone());
    }
    flush(&mut cur, &mut out);
    out
}

// ---------------------------------------------------------------------------
// Classification

#[derive(Clone, Debug, Default)]
pub(crate) struct Class {
    pub first: String,
    pub main: String,
    pub returns_rows: bool,
    /// "" when the statement may run on a read-only connection, else why not.
    pub read_only: String,
}

fn set(words: &[&'static str]) -> HashSet<&'static str> {
    words.iter().copied().collect()
}

static ROW_FIRST: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    set(&[
        "select", "show", "explain", "describe", "desc", "pragma", "values", "table", "call", "fetch", "execute",
        "analyze", "check", "optimize", "repair", "checksum", "handler", "help",
    ])
});

static READ_FIRST: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| set(&["select", "with", "show", "describe", "desc", "explain", "values", "table"]));

static WRITE_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    set(&[
        "insert", "update", "delete", "merge", "upsert", "replace", "create", "alter", "drop", "truncate", "rename",
        "grant", "revoke", "set", "reset", "call", "do", "copy", "handler", "lock", "unlock", "begin", "commit",
        "rollback", "savepoint", "prepare", "execute", "deallocate", "discard", "listen", "notify", "unlisten",
        "vacuum", "analyze", "analyse", "cluster", "reindex", "refresh", "into", "outfile", "dumpfile", "kill",
        "shutdown", "flush", "purge", "install", "uninstall", "optimize", "repair", "attach", "detach", "set_var",
        "persist", "persist_only", "xa", "binlog",
    ])
});

static WRITE_FUNCS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    set(&[
        "set_config", "pg_terminate_backend", "pg_cancel_backend", "pg_reload_conf", "pg_rotate_logfile",
        "pg_switch_wal", "pg_create_restore_point", "pg_promote", "nextval", "setval", "pg_file_write",
        "pg_read_file", "pg_read_binary_file", "pg_ls_dir", "pg_stat_reset", "pg_stat_statements_reset",
        "query_to_xml", "query_to_xmlschema", "query_to_xml_and_xmlschema", "cursor_to_xml",
        "pg_import_system_collations", "txid_current", "pg_current_xact_id", "get_lock", "release_lock",
        "release_all_locks", "load_file", "sys_exec", "sys_eval", "load_extension", "writefile", "readfile", "edit",
        "fts3_tokenizer",
    ])
});

const WRITE_FUNC_PREFIXES: &[&str] = &[
    "pg_advisory", "pg_try_advisory", "lo_", "dblink", "pg_logical_", "pg_replication_", "pg_create_", "pg_drop_",
    "pg_copy_", "pg_write_", "pg_stat_reset", "pg_wal_replay",
];

static READ_PRAGMAS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    set(&[
        "table_info", "table_xinfo", "table_list", "index_list", "index_info", "index_xinfo", "foreign_key_list",
        "foreign_key_check", "database_list", "collation_list", "function_list", "module_list", "pragma_list",
        "compile_options", "integrity_check", "quick_check", "page_count", "page_size", "freelist_count", "encoding",
        "user_version", "schema_version", "application_id", "data_version", "journal_mode", "foreign_keys",
        "query_only", "max_page_count", "auto_vacuum",
    ])
});

static SETTABLE_PRAGMAS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    set(&[
        "user_version", "application_id", "journal_mode", "foreign_keys", "query_only", "page_size", "schema_version",
        "max_page_count", "auto_vacuum",
    ])
});

fn is_write_word(toks: &[Token], k: usize) -> bool {
    let t = &toks[k];
    if t.kind != Kind::Word {
        return false;
    }
    let next = toks.get(k + 1);
    let next_is = |w: &str| next.is_some_and(|n| n.is(w));
    match t.lower.as_str() {
        "start" => next_is("transaction"),
        "release" => next_is("savepoint"),
        "load" => next_is("data") || next_is("xml") || next_is("index") || next.is_some_and(|n| n.kind == Kind::Str),
        "set" => !(k > 0 && (toks[k - 1].is("character") || toks[k - 1].is("char"))),
        "replace" => !next.is_some_and(|n| n.punct("(")),
        w => WRITE_WORDS.contains(w),
    }
}

pub(crate) fn is_write_func(name: &str) -> bool {
    WRITE_FUNCS.contains(name) || WRITE_FUNC_PREFIXES.iter().any(|p| name.starts_with(p))
}

pub(crate) fn classify(d: Driver, toks: &[Token]) -> Class {
    let mut c = Class::default();
    let mut i = 0;
    while i < toks.len() && toks[i].punct("(") {
        i += 1;
    }
    if i >= toks.len() {
        c.read_only = "empty statement".into();
        return c;
    }
    if toks[i].kind == Kind::Word {
        c.first = toks[i].lower.clone();
    }
    c.main = c.first.clone();
    if c.first == "with" {
        c.main = main_after_with(&toks[i + 1..]);
    }
    let has_returning = toks.iter().any(|t| t.is("returning"));
    c.returns_rows = if c.first == "with" {
        matches!(c.main.as_str(), "select" | "values" | "table") || has_returning
    } else if ROW_FIRST.contains(c.first.as_str()) {
        true
    } else {
        has_returning
    };
    c.read_only = read_only_reason(d, &c, toks);
    c
}

fn main_after_with(toks: &[Token]) -> String {
    let mut depth = 0;
    for t in toks {
        if t.kind == Kind::Punct {
            if t.text == "(" {
                depth += 1;
            } else if t.text == ")" {
                depth -= 1;
            }
            continue;
        }
        if depth == 0 && t.kind == Kind::Word {
            if let "select" | "insert" | "update" | "delete" | "merge" | "values" | "table" | "replace" = t.lower.as_str() {
                return t.lower.clone();
            }
        }
    }
    String::new()
}

fn read_only_reason(d: Driver, c: &Class, toks: &[Token]) -> String {
    const GENERIC: &str = "only SELECT, WITH … SELECT, SHOW, DESCRIBE, EXPLAIN, VALUES and TABLE are allowed";
    if c.first == "pragma" && d == Driver::Sqlite {
        return pragma_reason(toks);
    }
    if !READ_FIRST.contains(c.first.as_str()) {
        return GENERIC.into();
    }
    if c.first == "with" && !matches!(c.main.as_str(), "select" | "values" | "table") {
        return "data-modifying WITH statements are not allowed".into();
    }
    if c.first == "show" {
        if toks.iter().any(|t| t.punct(";")) {
            return "multiple statements are not allowed".into();
        }
        return String::new();
    }
    for (k, t) in toks.iter().enumerate() {
        match t.kind {
            Kind::Punct if t.text == ";" => return "multiple statements are not allowed".into(),
            Kind::Word if is_write_word(toks, k) => {
                if (t.lower == "analyze" || t.lower == "analyse") && c.first == "explain" {
                    return "EXPLAIN ANALYZE executes the statement and is not allowed".into();
                }
                if t.lower == "into" {
                    return "SELECT … INTO is not allowed".into();
                }
                if matches!(t.lower.as_str(), "update" | "share" | "lock") {
                    return "locking reads (FOR UPDATE / LOCK IN SHARE MODE) are not allowed".into();
                }
                return format!("{} is not allowed", t.lower.to_uppercase());
            }
            _ => {}
        }
        if matches!(t.kind, Kind::Word | Kind::Ident)
            && toks.get(k + 1).is_some_and(|n| n.punct("("))
            && is_write_func(&t.lower)
        {
            return format!("{}() is not allowed", t.lower);
        }
    }
    String::new()
}

fn pragma_reason(toks: &[Token]) -> String {
    let mut k = 1;
    if k + 1 < toks.len() && toks[k + 1].punct(".") {
        k += 2;
    }
    if k >= toks.len() || !READ_PRAGMAS.contains(toks[k].name()) {
        return "this PRAGMA is not allowed".into();
    }
    let name = toks[k].name().to_string();
    let rest = &toks[k + 1..];
    if rest.is_empty() {
        return String::new();
    }
    if rest[0].punct("=") {
        return "changing PRAGMA values is not allowed".into();
    }
    if rest[0].punct("(") {
        if SETTABLE_PRAGMAS.contains(name.as_str()) {
            return "changing PRAGMA values is not allowed".into();
        }
        if rest.len() <= 3 && rest[rest.len() - 1].text == ")" {
            return String::new();
        }
    }
    "this PRAGMA is not allowed".into()
}

/// MySQL text is checked a second time without backslash escapes (see `tokenize_opts`).
fn alt_tokens(d: Driver, s: &str) -> Option<Tokens> {
    (d == Driver::Mysql && s.contains('\\')).then(|| tokenize_opts(d, s, false))
}

/// MySQL: `stmt` is one statement for us but more than one for a server that reads strings
/// without backslash escapes.
pub(crate) fn hides_statements(d: Driver, stmt: &str) -> bool {
    alt_tokens(d, stmt).is_some_and(|t| split_tokens(t).len() > 1)
}

/// Validates a WHERE / ORDER BY fragment for a read-only connection ("" = fine).
pub(crate) fn check_fragment(d: Driver, s: &str) -> String {
    let why = fragment_reason(tokenize(d, s));
    match alt_tokens(d, s) {
        Some(alt) if why.is_empty() => fragment_reason(alt),
        _ => why,
    }
}

fn fragment_reason(res: Tokens) -> String {
    if res.unterminated {
        return "unterminated string or comment".into();
    }
    let toks = &res.tokens;
    for (k, t) in toks.iter().enumerate() {
        if t.punct(";") {
            return "';' is not allowed".into();
        }
        if is_write_word(toks, k) {
            return format!("{} is not allowed", t.lower.to_uppercase());
        }
        if matches!(t.kind, Kind::Word | Kind::Ident)
            && toks.get(k + 1).is_some_and(|n| n.text == "(")
            && is_write_func(&t.lower)
        {
            return format!("{}() is not allowed", t.lower);
        }
    }
    String::new()
}

/// The checks every WHERE / ORDER BY fragment of a table page passes, on writable connections
/// too ("" = fine): the fragment is pasted into a SELECT that reloads by itself (tab restore,
/// refresh, paging), so it must not be able to end that SELECT and start another statement, turn
/// it into SELECT … INTO, or call a function that changes data.
pub(crate) fn check_fragment_safe(d: Driver, s: &str) -> String {
    let check = |res: Tokens| -> String {
        if res.unterminated {
            return "unterminated string or comment".into();
        }
        let toks = &res.tokens;
        for (k, t) in toks.iter().enumerate() {
            if t.punct(";") {
                return "';' is not allowed".into();
            }
            if t.is("into") || t.is("outfile") || t.is("dumpfile") {
                return format!("{} is not allowed", t.lower.to_uppercase());
            }
            if matches!(t.kind, Kind::Word | Kind::Ident) && toks.get(k + 1).is_some_and(|n| n.punct("(")) && is_write_func(&t.lower) {
                return format!("{}() is not allowed", t.lower);
            }
        }
        String::new()
    };
    let why = check(tokenize(d, s));
    match alt_tokens(d, s) {
        Some(alt) if why.is_empty() => check(alt),
        _ => why,
    }
}

/// Read-only check of a single statement ("" = allowed).
pub(crate) fn read_only_check(d: Driver, stmt: &str) -> String {
    let why = read_only_reason_of(d, tokenize(d, stmt));
    match alt_tokens(d, stmt) {
        Some(alt) if why.is_empty() => read_only_reason_of(d, alt),
        _ => why,
    }
}

fn read_only_reason_of(d: Driver, res: Tokens) -> String {
    let unterminated = res.unterminated;
    let rs = split_tokens(res);
    if rs.len() != 1 {
        return if rs.is_empty() { "empty statement".into() } else { "multiple statements are not allowed".into() };
    }
    if unterminated {
        return "unterminated string, identifier or comment".into();
    }
    classify(d, &rs[0].tokens).read_only
}

/// Whether every statement of `sql` only reads (the read-only connection rules: SELECT, SHOW,
/// EXPLAIN without ANALYZE, PRAGMA reads, …; no locking reads, SET, CALL or transaction control).
/// The bar for running SQL without the user asking for it right now.
pub(crate) fn script_reads_only(d: Driver, sql: &str) -> bool {
    let check = |res: Tokens| -> bool {
        if res.unterminated {
            return false;
        }
        let rs = split_tokens(res);
        !rs.is_empty() && rs.iter().all(|r| classify(d, &r.tokens).read_only.is_empty())
    };
    check(tokenize(d, sql)) && alt_tokens(d, sql).is_none_or(check)
}

// ---------------------------------------------------------------------------
// Inspection

#[derive(Clone, Debug, Default)]
pub(crate) struct Info {
    pub class: Class,
    pub writes: bool,
    pub table: String,
    pub no_where: bool,
    pub target_schema: String,
    pub target_table: String,
}

static WRITE_MAIN: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    set(&[
        "insert", "update", "delete", "merge", "upsert", "replace", "truncate", "create", "alter", "drop", "rename",
        "grant", "revoke", "comment", "copy", "load", "call", "do", "execute", "import", "refresh", "vacuum",
        "reindex", "cluster", "optimize", "repair", "reassign", "attach", "detach",
        // admin statements that change server / table state (the console confirms them too)
        "kill", "flush", "lock", "unlock", "analyze", "purge", "shutdown", "install", "uninstall",
    ])
});

fn is_dml(w: &str) -> bool {
    matches!(w, "insert" | "update" | "delete" | "merge")
}

fn table_noise(w: &str) -> bool {
    matches!(
        w,
        "only" | "if" | "not" | "exists" | "lateral" | "ignore" | "low_priority" | "high_priority" | "delayed" | "quick"
    )
}

fn table_intro(w: &str) -> bool {
    matches!(w, "from" | "join" | "into" | "update" | "table" | "view")
}

pub(crate) fn inspect(d: Driver, toks: &[Token]) -> Info {
    let class = classify(d, toks);
    let mut start = 0;
    while start < toks.len() && toks[start].punct("(") {
        start += 1;
    }
    let mut info = Info { writes: writes(d, &class, toks), ..Default::default() };
    let ctes = cte_names(&class, &toks[start..]);
    info.table = first_table(&toks[start..], &ctes);
    info.class = class;
    if info.class.main == "update" || info.class.main == "delete" {
        inspect_target(d, &mut info, &toks[start..]);
    }
    info
}

fn after_for_or_key(toks: &[Token], k: usize) -> bool {
    k > 0 && (toks[k - 1].is("for") || toks[k - 1].is("key"))
}

fn writes(d: Driver, c: &Class, toks: &[Token]) -> bool {
    if WRITE_MAIN.contains(c.main.as_str()) {
        return true;
    }
    match c.first.as_str() {
        "with" => {
            for (k, t) in toks.iter().enumerate() {
                if (t.kind == Kind::Word && is_dml(&t.lower) && !after_for_or_key(toks, k)) || t.is("into") {
                    return true;
                }
            }
            calls_write_func(toks)
        }
        "explain" => {
            // EXPLAIN ANALYZE runs the statement: DML, SELECT … INTO, CREATE TABLE … AS,
            // EXECUTE of a prepared statement and REFRESH MATERIALIZED VIEW all write
            let mut analyze = false;
            let mut write = false;
            for (k, t) in toks.iter().enumerate() {
                analyze |= t.is("analyze") || t.is("analyse");
                write |= t.kind == Kind::Word
                    && ((is_dml(&t.lower) && !after_for_or_key(toks, k))
                        || matches!(t.lower.as_str(), "into" | "create" | "execute" | "refresh" | "upsert" | "call" | "do")
                        || (t.lower == "replace" && is_write_word(toks, k)));
            }
            analyze && (write || calls_write_func(toks))
        }
        "select" | "values" => toks.iter().any(|t| t.is("into")) || calls_write_func(toks),
        "pragma" => d == Driver::Sqlite && !pragma_reason(toks).is_empty(),
        // server-wide or account settings (a session SET only changes this connection)
        "set" => toks.iter().any(|t| {
            (t.kind == Kind::Word && matches!(t.lower.as_str(), "global" | "persist" | "persist_only" | "password"))
                || (t.kind == Kind::Param && {
                    let p = t.text.to_lowercase();
                    p.starts_with("@@global.") || p.starts_with("@@persist")
                })
        }),
        // MySQL replication / binary log administration
        "reset" => toks.get(1).is_some_and(|n| matches!(n.lower.as_str(), "master" | "slave" | "replica" | "binary" | "persist")),
        "change" => toks.get(1).is_some_and(|n| matches!(n.lower.as_str(), "master" | "replication")),
        "start" | "stop" => toks.get(1).is_some_and(|n| matches!(n.lower.as_str(), "slave" | "replica" | "group_replication")),
        _ => false,
    }
}

fn calls_write_func(toks: &[Token]) -> bool {
    toks.iter().enumerate().any(|(k, t)| {
        matches!(t.kind, Kind::Word | Kind::Ident) && toks.get(k + 1).is_some_and(|n| n.punct("(")) && is_write_func(&t.lower)
    })
}

fn cte_names(c: &Class, toks: &[Token]) -> HashSet<String> {
    let mut names = HashSet::new();
    if c.first != "with" {
        return names;
    }
    let mut depth = 0;
    for k in 1..toks.len() {
        let t = &toks[k];
        if t.kind == Kind::Punct {
            if t.text == "(" {
                depth += 1;
            } else if t.text == ")" {
                depth -= 1;
            }
            continue;
        }
        if depth != 0 {
            continue;
        }
        let prev = &toks[k - 1];
        if (prev.is("with") || prev.is("recursive") || prev.punct(","))
            && matches!(t.kind, Kind::Word | Kind::Ident)
            && !t.is("recursive")
        {
            names.insert(t.lower.clone());
        }
        if t.kind == Kind::Word && t.lower == c.main {
            break;
        }
    }
    names
}

fn is_keyword_after_intro(w: &str) -> bool {
    matches!(w, "select" | "values" | "set" | "where" | "default" | "using" | "on" | "as" | "with" | "outfile" | "dumpfile")
}

fn qualified_name(toks: &[Token], mut j: usize) -> (Vec<&Token>, usize) {
    let mut parts = vec![];
    while j < toks.len() && matches!(toks[j].kind, Kind::Word | Kind::Ident) {
        parts.push(&toks[j]);
        j += 1;
        if j + 1 < toks.len() && toks[j].punct(".") {
            j += 1;
            continue;
        }
        break;
    }
    (parts, j)
}

/// A name as written, without quotes.
pub(crate) fn ident_text(t: &Token) -> String {
    if t.kind != Kind::Ident || t.text.len() < 2 {
        return t.text.clone();
    }
    match t.text.as_bytes()[0] {
        b'"' => unquote(&t.text, '"'),
        b'`' => unquote(&t.text, '`'),
        b'[' => t.text[1..t.text.len() - 1].to_string(),
        _ => t.lower.clone(),
    }
}

fn stored_name(d: Driver, t: &Token) -> String {
    if t.kind == Kind::Word && d == Driver::Postgres { t.lower.clone() } else { ident_text(t) }
}

fn first_table(toks: &[Token], cte: &HashSet<String>) -> String {
    let mut depths = vec![0; toks.len()];
    let mut d = 0;
    for (k, t) in toks.iter().enumerate() {
        if t.punct("(") {
            d += 1;
        }
        depths[k] = d;
        if t.punct(")") && d > 0 {
            d -= 1;
        }
    }
    let first = toks.first().map(|t| t.lower.as_str()).unwrap_or("");
    for pass in 0..2 {
        for (k, t) in toks.iter().enumerate() {
            if t.kind != Kind::Word || (pass == 0 && depths[k] != 0) {
                continue;
            }
            let w = t.lower.as_str();
            if !table_intro(w) && !(k == 0 && matches!(w, "truncate" | "describe" | "desc")) {
                continue;
            }
            if k > 0 && w == "update" && after_for_or_key(toks, k) {
                continue;
            }
            if w == "table" && first == "show" && !(k > 0 && toks[k - 1].is("create")) {
                continue;
            }
            let mut j = k + 1;
            while j < toks.len() {
                if toks[j].kind == Kind::Word && table_noise(&toks[j].lower) {
                    j += 1;
                } else if toks[j].is("or") && w == "update" {
                    j += 2;
                } else {
                    break;
                }
            }
            let (name, next) = qualified_name(toks, j);
            if name.is_empty() {
                continue;
            }
            if (w == "from" || w == "join") && toks.get(next).is_some_and(|n| n.punct("(")) {
                continue;
            }
            let last = name[name.len() - 1];
            if last.kind == Kind::Word && (cte.contains(&last.lower) || is_keyword_after_intro(&last.lower)) {
                continue;
            }
            return ident_text(last);
        }
    }
    String::new()
}

fn inspect_target(d: Driver, info: &mut Info, toks: &[Token]) {
    let main = info.class.main.clone();
    let mut main_idx: isize = 0;
    if info.class.first == "with" {
        main_idx = -1;
        let mut depth = 0;
        for (k, t) in toks.iter().enumerate() {
            if t.punct("(") {
                depth += 1;
            } else if t.punct(")") {
                depth -= 1;
            } else if depth == 0 && t.is(&main) {
                main_idx = k as isize;
                break;
            }
        }
        if main_idx < 0 {
            return;
        }
    }
    let body = &toks[(main_idx as usize + 1).min(toks.len())..];
    let (mut where_, mut limit, mut join, mut from, mut multi) = (false, false, false, false, false);
    let mut seen_set = false;
    let mut depth = 0;
    for (k, t) in body.iter().enumerate() {
        if t.kind == Kind::Punct {
            match t.text.as_str() {
                "(" => depth += 1,
                ")" => depth -= 1,
                "," => {
                    if depth == 0 && !seen_set && (main == "update" || !from) {
                        multi = true;
                    }
                }
                _ => {}
            }
            continue;
        }
        if depth != 0 || t.kind != Kind::Word {
            continue;
        }
        match t.lower.as_str() {
            "where" => where_ = true,
            "limit" => limit = true,
            "join" => {
                if d == Driver::Mysql
                    && !(k > 0
                        && (body[k - 1].is("left") || body[k - 1].is("right") || body[k - 1].is("outer") || body[k - 1].is("cross")))
                {
                    join = true;
                }
            }
            "set" => seen_set = true,
            "from" => {
                if main == "update" {
                    multi = true;
                } else {
                    from = true;
                }
            }
            "using" => multi = true,
            _ => {}
        }
    }
    info.no_where = !where_ && !limit && !join;
    if !info.no_where || info.class.first == "with" || multi {
        return;
    }
    let mut j = 1;
    while j < toks.len() && (toks[j].is("low_priority") || toks[j].is("quick") || toks[j].is("ignore")) {
        j += 1;
    }
    if j + 1 < toks.len() && toks[j].is("or") {
        j += 2;
    }
    if main == "delete" {
        if j >= toks.len() || !toks[j].is("from") {
            return;
        }
        j += 1;
    }
    let (name, next) = qualified_name(toks, j);
    if name.is_empty() || name.len() > 2 || name[name.len() - 1].is("only") || name[0].is("only") {
        return;
    }
    let mut rest = &toks[next.min(toks.len())..];
    if rest.first().is_some_and(|t| t.is("as")) {
        rest = &rest[1..];
    }
    if rest
        .first()
        .is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Ident) && !t.is("set") && !t.is("returning"))
    {
        rest = &rest[1..];
    }
    if main == "update" && !rest.first().is_some_and(|t| t.is("set")) {
        return;
    }
    if main == "delete" && rest.first().is_some_and(|t| !t.is("returning")) {
        return;
    }
    info.target_table = stored_name(d, name[name.len() - 1]);
    if name.len() == 2 {
        info.target_schema = stored_name(d, name[0]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ro(d: Driver, s: &str) -> String {
        read_only_check(d, s)
    }

    #[test]
    fn admin_statements_write() {
        let w = |d: Driver, s: &str| inspect(d, &split(d, s)[0].tokens).writes;
        for s in ["KILL 4711", "FLUSH TABLES WITH READ LOCK", "ANALYZE TABLE orders", "LOCK TABLES orders WRITE", "UNLOCK TABLES"] {
            assert!(w(Driver::Mysql, s), "{s}");
        }
        assert!(!w(Driver::Mysql, "SELECT 1"));
        assert!(!w(Driver::Mysql, "SET @a = 1"));
    }

    #[test]
    fn writes_detection() {
        let w = |d: Driver, s: &str| crate::sqltext::split_statements(d, s).iter().any(|x| x.writes);
        let (pg, my, lite) = (Driver::Postgres, Driver::Mysql, Driver::Sqlite);
        for (d, s) in [
            (pg, "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x"),
            (pg, "with x as (update t set a = 1 returning *) select count(*) from x"),
            (my, "SELECT * FROM t INTO OUTFILE '/tmp/x'"),
            (pg, "SELECT * INTO copy_t FROM t"),
            (pg, "EXPLAIN ANALYZE DELETE FROM t"),
            (pg, "EXPLAIN ANALYSE DELETE FROM t"),
            (pg, "EXPLAIN (ANALYZE, BUFFERS) UPDATE t SET a = 1"),
            (pg, "EXPLAIN ANALYZE CREATE TABLE x AS SELECT 1"),
            (pg, "EXPLAIN ANALYZE SELECT * INTO x FROM t"),
            (pg, "EXPLAIN ANALYZE EXECUTE stmt(1)"),
            (pg, "EXPLAIN ANALYZE SELECT setval('s', 1)"),
            (my, "CALL cleanup()"),
            (pg, "DO $$ BEGIN DELETE FROM t; END $$"),
            (my, "REPLACE INTO t VALUES (1)"),
            (pg, "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE"),
            (pg, "COPY t FROM '/tmp/x.csv'"),
            (my, "SET GLOBAL max_connections = 10"),
            (my, "SET PERSIST sql_mode = ''"),
            (my, "SET @@global.read_only = 1"),
            (my, "SET PASSWORD FOR 'u'@'%' = 'x'"),
            (my, "RESET MASTER"),
            (my, "CHANGE REPLICATION SOURCE TO SOURCE_HOST = 'h'"),
            (my, "STOP REPLICA"),
            (lite, "PRAGMA user_version = 3"),
            (lite, "PRAGMA journal_mode = WAL"),
            (lite, "VACUUM"),
            (pg, "/* note */ DELETE FROM t WHERE id = 1"),
            (pg, "-- note\nDELETE FROM t WHERE id = 1"),
            (my, "# note\nDELETE FROM t WHERE id = 1"),
            (my, "/*! DELETE FROM t */"),
            (pg, "select 1; delete from t where id = 1"),
            (pg, "select nextval('s')"),
        ] {
            assert!(w(d, s), "should write: {s}");
        }
        for (d, s) in [
            (pg, "select * from t"),
            (pg, "with x as (select 1) select * from x"),
            (pg, "explain select * from t"),
            (pg, "EXPLAIN (ANALYZE false) SELECT 1"),
            (pg, "set search_path to public"),
            (my, "SET NAMES utf8mb4"),
            (my, "SELECT * FROM t FOR UPDATE"),
            (lite, "pragma table_info(t)"),
            (my, "select replace(a, 'x', 'y') from t"),
        ] {
            assert!(!w(d, s), "should not count as a write: {s}");
        }
    }

    #[test]
    fn reads_only_scripts() {
        let (pg, my, lite) = (Driver::Postgres, Driver::Mysql, Driver::Sqlite);
        for (d, s) in [
            (pg, "select 1"),
            (pg, "select 1; select 2"),
            (my, "show tables"),
            (lite, "pragma table_info(t)"),
            (pg, "explain select * from t"),
            (pg, "-- c\n(select 1)"),
            (my, "select 'a\\\\b'"),
        ] {
            assert!(script_reads_only(d, s), "should be read-only: {s}");
        }
        for (d, s) in [
            (pg, ""),
            (pg, "select 1; delete from t"),
            (pg, "select * from t for update"),
            (my, "select * from t lock in share mode"),
            (pg, "explain analyze select 1"),
            (pg, "explain analyse select 1"),
            (pg, "set search_path to x"),
            (my, "call p()"),
            (pg, "begin"),
            (pg, "commit"),
            (pg, "with d as (delete from t returning *) select * from d"),
            (pg, "select nextval('s')"),
            (pg, "select 'unterminated"),
            (lite, "pragma user_version = 1"),
            // a server with NO_BACKSLASH_ESCAPES / ANSI_QUOTES sees two statements here
            (my, "SELECT 'a\\'; DELETE FROM t; -- '"),
            (my, "SELECT \"a\\\"; DELETE FROM t; -- \""),
        ] {
            assert!(!script_reads_only(d, s), "should not be read-only: {s}");
        }
        assert_ne!(read_only_check(my, "SELECT 'a\\'; DELETE FROM t; -- '"), "");
        assert!(hides_statements(my, "SELECT 'a\\'; DELETE FROM t; -- '"));
        assert!(!hides_statements(my, "SELECT 'a\\\\b'"));
        assert!(!hides_statements(pg, "SELECT 'a\\'; DELETE FROM t; -- '"));
    }

    #[test]
    fn page_fragments() {
        let ok = |d: Driver, s: &str| check_fragment_safe(d, s).is_empty();
        for (d, s) in [
            (Driver::Postgres, ""),
            (Driver::Postgres, "id = 1 AND name = 'a;b'"),
            (Driver::Mysql, "status = 'update' OR `set` = 1"),
            (Driver::Postgres, "created_at > now() - interval '1 day'"),
            (Driver::Mysql, "name DESC, id"),
        ] {
            assert!(ok(d, s), "should pass: {s}");
        }
        for (d, s) in [
            (Driver::Mysql, "1=1); DELETE FROM t WHERE (1=1"),
            (Driver::Mysql, "id LIMIT 1; DELETE FROM t; SELECT 1 FROM dual ORDER BY 1"),
            (Driver::Mysql, "id LIMIT 1 INTO OUTFILE '/tmp/x'"),
            (Driver::Postgres, "nextval('s') > 0"),
            (Driver::Postgres, "pg_advisory_lock(1) IS NOT NULL"),
            (Driver::Postgres, "name = 'x"),
            (Driver::Postgres, "id = 1 /* open"),
            (Driver::Mysql, "name = 'x\\' OR 1=1; DELETE FROM t; -- '"),
        ] {
            assert!(!ok(d, s), "should be refused: {s}");
        }
    }

    #[test]
    fn splitting() {
        let r = split(Driver::Postgres, "select 1; select ';' ; $$a;b$$; -- x;\n");
        assert_eq!(r.len(), 3);
        let r = split(Driver::Mysql, "select 1 # c;\n; select `a;b`");
        assert_eq!(r.len(), 2);
        let r = split(Driver::Sqlite, "create trigger t after insert on a begin update b set x=1; end; select 1");
        assert_eq!(r.len(), 2);
        // CASE … END inside a trigger body does not end it
        let r = split(
            Driver::Sqlite,
            "CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE b SET v = CASE WHEN NEW.x > 0 THEN 1 ELSE 2 END WHERE id = NEW.id; END; select 1",
        );
        assert_eq!(r.len(), 2);
        // procedure bodies, MySQL CASE statements and END WHILE
        let r = split(
            Driver::Mysql,
            "CREATE PROCEDURE p() BEGIN CASE WHEN 1 THEN SELECT 1; END CASE; WHILE 0 DO SELECT 2; END WHILE; SELECT 3; END; select 4",
        );
        assert_eq!(r.len(), 2);
        let r = split(Driver::Mysql, "create table t (function int); begin; select 1; commit");
        assert_eq!(r.len(), 4);
    }

    #[test]
    fn read_only() {
        assert_eq!(ro(Driver::Postgres, "select * from t"), "");
        assert_ne!(ro(Driver::Postgres, "select setval('s', 1)"), "");
        assert_ne!(ro(Driver::Mysql, "select * from t into outfile 'x'"), "");
        assert_ne!(ro(Driver::Mysql, "delete from t"), "");
        assert_eq!(ro(Driver::Mysql, "select replace(a,'x','y') from t"), "");
        assert_ne!(ro(Driver::Postgres, "with d as (delete from t returning *) select * from d"), "");
        assert_eq!(ro(Driver::Sqlite, "pragma table_info(t)"), "");
        assert_ne!(ro(Driver::Sqlite, "pragma user_version = 3"), "");
        assert_ne!(ro(Driver::Postgres, "explain analyze select 1"), "");
        assert_eq!(ro(Driver::Mysql, "show create table t"), "");
    }

    #[test]
    fn inspection() {
        let r = &split(Driver::Mysql, "UPDATE `shop`.orders SET a = 1")[0];
        let i = inspect(Driver::Mysql, &r.tokens);
        assert!(i.writes && i.no_where);
        assert_eq!(i.target_schema, "shop");
        assert_eq!(i.target_table, "orders");
        let r = &split(Driver::Postgres, "delete from t where id = 1")[0];
        let i = inspect(Driver::Postgres, &r.tokens);
        assert!(i.writes && !i.no_where);
        assert_eq!(i.table, "t");
        let r = &split(Driver::Postgres, "with x as (select 1) select * from x join orders o on true")[0];
        let i = inspect(Driver::Postgres, &r.tokens);
        assert_eq!(i.table, "orders");
        assert!(!i.writes);
    }
}
