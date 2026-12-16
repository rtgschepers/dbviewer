//! Console thread model: blocks, persistence (ui_state `rs:thread:<conn>:<id>`), AI context.
//! OWNER: data agent.
use std::time::Instant;

use dbviewer_core::{AiEvent, AiProvider, AiTask, AiTurn, QueryResult, Value, copy};
use gpui::{Entity, SharedString, Task};
use serde::{Deserialize, Serialize};

use crate::grid::DataGrid;

pub type BlockId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    Running,
    Done,
    Error,
    Canceled,
}

/// Where a SQL block came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    #[default]
    User,
    Ai,
    History,
}

pub struct ResultEntry {
    pub result: QueryResult,
    pub grid: Option<Entity<DataGrid>>,
    /// The grid's event subscription: dropped together with the result.
    pub _sub: Option<gpui::Subscription>,
}

pub struct SqlBlock {
    pub sql: String,
    pub origin: Origin,
    pub explain: bool,
    pub state: RunState,
    #[allow(dead_code)]
    pub query_id: String,
    #[allow(dead_code)]
    pub started: Option<Instant>,
    pub results: Vec<ResultEntry>,
    pub error: String,
    /// Summary restored from a saved thread (results are not persisted).
    pub saved_summary: String,
    pub collapsed: bool,
}

/// One step of the AI's activity (shown in the collapsible activity line).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Activity {
    Status(String),
    ReadTables(Vec<String>),
    Explored { sql: String, rows: i64, error: String },
}

pub struct AiBlock {
    pub task: AiTask,
    pub prompt: String,
    pub state: RunState,
    pub request_id: String,
    pub model: String,
    pub started: Option<Instant>,
    pub duration_ms: i64,
    pub status: String,
    pub activity: Vec<Activity>,
    pub thinking: String,
    pub text: String,
    pub sql: String,
    pub writes: bool,
    pub error: String,
    pub expanded: bool,
    /// Result of running `sql` inside this card (None = not run yet).
    pub run: Option<SqlRun>,
    /// Show the full SQL (long SQL is collapsed to a few lines).
    pub sql_expanded: bool,
    /// One-line answer from the rows of the run ("Summarize").
    pub summary: Option<CardSummary>,
    /// Restored from a saved thread (not persisted): never a target of ⌘↵ "run the latest AI
    /// query", whatever its saved run state says; its Run button still works.
    pub restored: bool,
    pub _task: Option<Task<()>>,
}

/// The one-line answer of an AI card (AiTask::Summarize over the card's result).
pub struct CardSummary {
    pub state: RunState,
    pub text: String,
    pub error: String,
    pub _task: Option<Task<()>>,
}

/// One run of an AI card's SQL (shown inside the card).
pub struct SqlRun {
    pub state: RunState,
    pub results: Vec<ResultEntry>,
    pub error: String,
    /// Restored threads: the summary of the run (results are not persisted).
    pub saved_summary: String,
}

impl AiBlock {
    pub fn new(task: AiTask, prompt: String, model: String) -> AiBlock {
        AiBlock {
            task,
            prompt,
            state: RunState::Running,
            request_id: uuid::Uuid::new_v4().to_string(),
            model,
            started: Some(Instant::now()),
            duration_ms: 0,
            status: String::new(),
            activity: Vec::new(),
            thinking: String::new(),
            text: String::new(),
            sql: String::new(),
            writes: false,
            error: String::new(),
            expanded: false,
            run: None,
            sql_expanded: false,
            summary: None,
            restored: false,
            _task: None,
        }
    }

    pub fn apply_event(&mut self, ev: AiEvent) {
        match ev {
            AiEvent::Status { text } => {
                self.status = text.clone();
                if self.activity.last() != Some(&Activity::Status(text.clone())) {
                    self.activity.push(Activity::Status(text));
                }
            }
            AiEvent::Thinking { delta } => self.thinking.push_str(&delta),
            AiEvent::Text { delta } => self.text.push_str(&delta),
            AiEvent::ReadTables { tables } => self.activity.push(Activity::ReadTables(tables)),
            AiEvent::Explored { sql, rows, error } => self.activity.push(Activity::Explored { sql, rows, error }),
        }
    }

    /// "Thought for 3s · read 3 tables · ran 2 queries · 4.1s"
    pub fn activity_summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.thinking.trim().is_empty() {
            parts.push("Thought it through".to_string());
        }
        let mut tables: Vec<&String> = Vec::new();
        let mut queries = 0;
        for a in &self.activity {
            match a {
                Activity::ReadTables(t) => {
                    for x in t {
                        if !tables.contains(&x) {
                            tables.push(x);
                        }
                    }
                }
                Activity::Explored { .. } => queries += 1,
                Activity::Status(_) => {}
            }
        }
        if !tables.is_empty() {
            parts.push(format!("Read {} {}", tables.len(), if tables.len() == 1 { "table" } else { "tables" }));
        }
        if queries > 0 {
            parts.push(format!("ran {} {}", queries, if queries == 1 { "query" } else { "queries" }));
        }
        let ms = match self.started {
            Some(t) if self.state == RunState::Running => t.elapsed().as_millis() as i64,
            _ => self.duration_ms,
        };
        if ms > 0 {
            parts.push(crate::data_ui::fmt_ms(ms));
        }
        if parts.is_empty() {
            return String::new();
        }
        let mut s = parts.join(" · ");
        if let Some(first) = s.get(0..1) {
            s = first.to_uppercase() + &s[1..];
        }
        s
    }
}

pub enum BlockKind {
    Prompt(String),
    Sql(SqlBlock),
    Ai(AiBlock),
    Note { text: String, error: bool },
}

pub struct Block {
    pub id: BlockId,
    pub kind: BlockKind,
}

// ---- persistence ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ThreadDoc {
    pub id: String,
    pub title: String,
    pub conn_id: String,
    pub schema: String,
    pub provider: Option<AiProvider>,
    pub model: String,
    /// Thinking effort ("" = default).
    pub effort: String,
    /// Read block by block: one block this build can't parse (a newer build's block type) is
    /// skipped instead of failing the whole thread, which the next save would then overwrite.
    #[serde(deserialize_with = "lenient_blocks")]
    pub blocks: Vec<SavedBlock>,
    pub updated_at: String,
}

fn lenient_blocks<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<SavedBlock>, D::Error> {
    let raw: Vec<serde_json::Value> = Deserialize::deserialize(d)?;
    Ok(raw.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SavedBlock {
    Prompt { text: String },
    Sql { sql: String, #[serde(default)] origin: Origin, #[serde(default)] summary: String, #[serde(default)] error: String },
    Ai {
        #[serde(default)]
        task: AiTask,
        #[serde(default)]
        prompt: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        sql: String,
        #[serde(default)]
        writes: bool,
        #[serde(default)]
        activity: Vec<Activity>,
        #[serde(default)]
        duration_ms: i64,
        #[serde(default)]
        error: String,
        /// The card's SQL was run: its summary ("10 rows · 26 ms") or error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_summary: Option<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        run_error: String,
        /// The card's one-line answer (Summarize).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        summary: String,
    },
    Note { text: String, #[serde(default)] error: bool },
}

pub fn thread_key(conn_id: &str, id: &str) -> String {
    format!("rs:thread:{conn_id}:{id}")
}

/// "124 rows · 38 ms" / "3 rows affected" / error.
pub fn result_summary(r: &QueryResult) -> String {
    if !r.error.is_empty() {
        return r.error.clone();
    }
    let ms = crate::data_ui::fmt_ms(r.duration_ms);
    if r.has_result_set {
        let more = if r.has_more || r.truncated { "+" } else { "" };
        format!("{}{} · {}", crate::data_ui::plural(r.rows.len() as i64, "row", "rows"), more, ms)
    } else if r.rows_affected >= 0 {
        format!("{} affected · {}", crate::data_ui::plural(r.rows_affected, "row", "rows"), ms)
    } else {
        format!("Done · {ms}")
    }
}

pub fn save_block(b: &Block) -> Option<SavedBlock> {
    Some(match &b.kind {
        BlockKind::Prompt(t) => SavedBlock::Prompt { text: t.clone() },
        BlockKind::Sql(s) => {
            if s.state == RunState::Running {
                return Some(SavedBlock::Sql { sql: s.sql.clone(), origin: s.origin, summary: "Interrupted".into(), error: String::new() });
            }
            let summary = if s.results.is_empty() {
                s.saved_summary.clone()
            } else {
                s.results.iter().map(|r| result_summary(&r.result)).collect::<Vec<_>>().join("; ")
            };
            SavedBlock::Sql { sql: s.sql.clone(), origin: s.origin, summary, error: s.error.clone() }
        }
        BlockKind::Ai(a) => SavedBlock::Ai {
            task: a.task,
            prompt: a.prompt.clone(),
            text: a.text.clone(),
            sql: a.sql.clone(),
            writes: a.writes,
            activity: a.activity.clone(),
            duration_ms: a.duration_ms,
            error: if a.state == RunState::Running { "Interrupted".into() } else { a.error.clone() },
            run_summary: a.run.as_ref().map(|r| {
                if r.state == RunState::Running {
                    "Interrupted".to_string()
                } else if r.results.is_empty() {
                    r.saved_summary.clone()
                } else {
                    r.results.iter().filter(|x| x.result.error.is_empty()).map(|x| result_summary(&x.result)).collect::<Vec<_>>().join("; ")
                }
            }),
            run_error: a.run.as_ref().map(|r| r.error.clone()).unwrap_or_default(),
            summary: a.summary.as_ref().filter(|s| s.state == RunState::Done).map(|s| s.text.clone()).unwrap_or_default(),
        },
        BlockKind::Note { text, error } => SavedBlock::Note { text: text.clone(), error: *error },
    })
}

pub fn restore_block(id: BlockId, b: SavedBlock) -> Block {
    let kind = match b {
        SavedBlock::Prompt { text } => BlockKind::Prompt(text),
        SavedBlock::Sql { sql, origin, summary, error } => BlockKind::Sql(SqlBlock {
            sql,
            origin,
            explain: false,
            state: if error.is_empty() { RunState::Done } else { RunState::Error },
            query_id: String::new(),
            started: None,
            results: Vec::new(),
            error,
            saved_summary: summary,
            collapsed: false,
        }),
        SavedBlock::Ai { task, prompt, text, sql, writes, activity, duration_ms, error, run_summary, run_error, summary } => {
            let mut a = AiBlock::new(task, prompt, String::new());
            a.restored = true;
            a.state = if error.is_empty() { RunState::Done } else { RunState::Error };
            a.started = None;
            a.text = text;
            a.sql = sql;
            a.writes = writes;
            a.activity = activity;
            a.duration_ms = duration_ms;
            a.error = error;
            if run_summary.is_some() || !run_error.is_empty() {
                a.run = Some(SqlRun {
                    state: if run_error.is_empty() { RunState::Done } else { RunState::Error },
                    results: Vec::new(),
                    error: run_error,
                    saved_summary: run_summary.unwrap_or_default(),
                });
            }
            if !summary.is_empty() {
                a.summary = Some(CardSummary { state: RunState::Done, text: summary, error: String::new(), _task: None });
            }
            BlockKind::Ai(a)
        }
        SavedBlock::Note { text, error } => BlockKind::Note { text, error },
    };
    Block { id, kind }
}

/// Columns + first rows as TSV, capped at `max_bytes` (AI context / summaries).
pub fn compact_result(r: &QueryResult, max_rows: usize, max_bytes: usize) -> String {
    if !r.error.is_empty() {
        return format!("ERROR: {}", r.error);
    }
    if !r.has_result_set {
        return format!("{} rows affected", r.rows_affected.max(0));
    }
    let cols: Vec<String> = r.columns.iter().map(|c| c.name.clone()).collect();
    let rows: Vec<Vec<Value>> = r.rows.iter().take(max_rows).cloned().collect();
    let mut s = copy::render(copy::CopyFormat::Tsv, &cols, &rows, true, "NULL");
    if s.len() > max_bytes {
        let mut cut = max_bytes;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push_str("\n…");
    }
    if r.rows.len() > max_rows || r.has_more {
        s.push_str(&format!("\n({} rows total{})", r.rows.len(), if r.has_more { "+" } else { "" }));
    }
    s
}

/// Earlier turns of the thread as AI context (most recent last, capped).
pub fn history(blocks: &[Block], upto: usize) -> Vec<AiTurn> {
    let mut turns = Vec::new();
    for b in blocks.iter().take(upto) {
        match &b.kind {
            BlockKind::Prompt(t) => turns.push(AiTurn { role: "user".into(), text: t.clone(), ..Default::default() }),
            BlockKind::Ai(a) if a.task != AiTask::Name => {
                if a.text.is_empty() && a.sql.is_empty() {
                    continue;
                }
                let result = match &a.run {
                    Some(r) => match r.results.last() {
                        Some(x) => compact_result(&x.result, 20, 3000),
                        None if !r.error.is_empty() => format!("ERROR: {}", r.error),
                        None => r.saved_summary.clone(),
                    },
                    None => String::new(),
                };
                turns.push(AiTurn { role: "assistant".into(), text: a.text.clone(), sql: a.sql.clone(), result })
            }
            BlockKind::Sql(s) => {
                let result = if let Some(r) = s.results.last() {
                    compact_result(&r.result, 20, 3000)
                } else if !s.error.is_empty() {
                    format!("ERROR: {}", s.error)
                } else {
                    s.saved_summary.clone()
                };
                turns.push(AiTurn { role: "user".into(), text: "Ran this SQL".into(), sql: s.sql.clone(), result });
            }
            _ => {}
        }
    }
    let n = turns.len();
    if n > 14 {
        turns.drain(..n - 14);
    }
    turns
}

/// Safety badge of a SQL text: (writes, label, tooltip). "Read-only" or "Writes · UPDATE t".
pub fn sql_badge(driver: dbviewer_core::Driver, sql: &str) -> (bool, String, String) {
    let stmts = dbviewer_core::sqltext::split_statements(driver, sql);
    let writes: Vec<String> = stmts
        .iter()
        .filter(|s| s.writes)
        .map(|s| if s.table.is_empty() { s.kind.to_uppercase() } else { format!("{} {}", s.kind.to_uppercase(), s.table) })
        .collect();
    if writes.is_empty() {
        return (false, "Read-only".into(), "Only reads data: nothing in the database changes.".into());
    }
    let mut label = format!("Writes · {}", writes[0]);
    if writes.len() > 1 {
        label.push_str(&format!(" +{}", writes.len() - 1));
    }
    let tip = format!("Changes data: {}. Review it before running.", writes.join(", "));
    (true, label, tip)
}

/// Thread title from the first prompt: the first few words.
pub fn title_from(prompt: &str) -> SharedString {
    let words: Vec<&str> = prompt.split_whitespace().filter(|w| !w.starts_with('/')).take(6).collect();
    let mut t = words.join(" ").trim_end_matches(['?', '.', '!', ',']).to_string();
    if t.chars().count() > 40 {
        t = t.chars().take(39).collect::<String>() + "…";
    }
    if let Some(first) = t.get(0..1) {
        t = first.to_uppercase() + &t[1..];
    }
    t.into()
}

/// `@table` mentions in a prompt.
pub fn mentions(prompt: &str) -> Vec<String> {
    let mut out = Vec::new();
    for w in prompt.split_whitespace() {
        if let Some(t) = w.strip_prefix('@') {
            let t: String = t.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.' || *c == '$').collect();
            let t = t.trim_end_matches('.').to_string();
            if !t.is_empty() && !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

/// Top-level keyword positions of a SQL text (outside quotes, comments and parentheses).
fn top_level_words(sql: &str) -> Vec<(usize, String)> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut depth) = (0usize, 0i32);
    while i < b.len() {
        let c = b[i];
        match c {
            b'\'' | b'"' | b'`' => {
                let q = c;
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i += 1;
            }
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ if c.is_ascii_alphabetic() && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                if depth == 0 {
                    out.push((start, sql[start..i].to_ascii_lowercase()));
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// A plain single-table `SELECT … FROM t [WHERE …] [ORDER BY …] [LIMIT …]`: (table, schema,
/// where, order by). None for joins, aggregates, subqueries in FROM, unions, CTEs, ...
pub fn simple_select(sql: &str) -> Option<(String, String, String, String)> {
    let sql = sql.trim().trim_end_matches(';').trim();
    if sql.contains(';') {
        return None;
    }
    let words = top_level_words(sql);
    if words.first().map(|w| w.1.as_str()) != Some("select") {
        return None;
    }
    const BAD: [&str; 10] = ["join", "group", "having", "union", "intersect", "except", "distinct", "window", "into", "for"];
    if words.iter().any(|(_, w)| BAD.contains(&w.as_str())) {
        return None;
    }
    let pos = |kw: &str| words.iter().find(|(_, w)| w == kw).map(|(p, _)| *p);
    let from = pos("from")?;
    // Only `SELECT *` (or `t.*`): a table tab shows every column, so a column list or
    // expressions stay a result.
    // after the SELECT keyword, which a leading comment can move away from byte 0
    let cols = sql.get(words[0].0 + 6..from).unwrap_or("").trim();
    if !(cols == "*" || (cols.ends_with(".*") && !cols.contains([',', ' ', '(']))) {
        return None;
    }
    let after_from = from + 4;
    let w = pos("where");
    let o = words.iter().position(|(_, w)| w == "order").filter(|i| words.get(i + 1).is_some_and(|n| n.1 == "by")).map(|i| (words[i].0, words[i + 1].0 + 2));
    let l = pos("limit").or(pos("offset")).or(pos("fetch"));
    let ends: Vec<usize> = [w, o.map(|x| x.0), l].into_iter().flatten().collect();
    let from_end = ends.iter().copied().filter(|e| *e > after_from).min().unwrap_or(sql.len());
    let from_part = sql[after_from..from_end].trim();
    if from_part.is_empty() || from_part.contains([',', '(']) {
        return None;
    }
    // `schema.table [AS] alias` — an alias is fine as long as it isn't used (no dots in clauses).
    let mut it = from_part.split_whitespace();
    let name = it.next()?.to_string();
    let rest: Vec<&str> = it.collect();
    if rest.len() > 2 || (rest.len() == 2 && !rest[0].eq_ignore_ascii_case("as")) {
        return None;
    }
    let unq = |s: &str| s.trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']').to_string();
    let (schema, table) = match name.rsplit_once('.') {
        Some((s, t)) => (unq(s), unq(t)),
        None => (String::new(), unq(&name)),
    };
    let clause_end = |start: usize| ends.iter().copied().filter(|e| *e > start).min().unwrap_or(sql.len());
    let where_clause = w.map(|p| sql[p + 5..clause_end(p)].trim().to_string()).unwrap_or_default();
    let order_by = o.map(|(p, body)| sql[body..clause_end(p)].trim().to_string()).unwrap_or_default();
    if !rest.is_empty() {
        let alias = rest.last().unwrap().to_lowercase();
        let used = format!("{alias}.");
        if where_clause.to_lowercase().contains(&used) || order_by.to_lowercase().contains(&used) {
            return None;
        }
    }
    Some((table, schema, where_clause, order_by))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn simple_selects() {
        let s = |q: &str| simple_select(q);
        assert_eq!(s("SELECT * FROM users").unwrap(), ("users".into(), "".into(), "".into(), "".into()));
        assert_eq!(
            s("select * from public.\"users\" where id > 3 and name like '%a(' order by id desc limit 10;").unwrap(),
            ("users".into(), "public".into(), "id > 3 and name like '%a('".into(), "id desc".into())
        );
        assert!(s("select id, name from users").is_none());
        assert!(s("select count(*) from users").is_none());
        assert!(s("select * from a join b on a.id = b.id").is_none());
        assert!(s("select status, count(*) from o group by status").is_none());
        assert!(s("select * from (select 1) x").is_none());
        assert!(s("with x as (select 1) select * from x").is_none());
        assert!(s("select * from a, b").is_none());
        // a leading comment moves SELECT away from byte 0 (and must not panic on UTF-8)
        assert_eq!(s("-- x\nselect * from t").unwrap().0, "t");
        assert_eq!(s("--ab中\nSELECT * FROM t").unwrap().0, "t");
        // keywords inside block comments are not clauses
        assert_eq!(s("SELECT * FROM users WHERE active = 1 /* order by created_at */").unwrap().3, "");
    }

    #[test]
    fn thread_doc_skips_unknown_blocks() {
        let doc: ThreadDoc = serde_json::from_str(r#"{"title":"t","blocks":[{"type":"fromTheFuture","x":1},{"type":"prompt","text":"hi"}]}"#).unwrap();
        assert_eq!(doc.title, "t");
        assert_eq!(doc.blocks.len(), 1);
    }

    #[test]
    fn mentions_and_titles() {
        assert_eq!(mentions("count @orders by @users."), vec!["orders", "users"]);
        assert_eq!(title_from("how many orders were placed last week?").to_string(), "How many orders were placed last");
    }
}
