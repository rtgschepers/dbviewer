//! SQL editing helpers shared by the table filter bar and the console composer: schema-aware
//! completion (columns, tables, keywords, `@table` mentions) and editor constructors.
//! OWNER: data agent.
use std::cell::RefCell;
use std::rc::Rc;

use dbviewer_core::{Driver, SchemaIndex, sqltext};
use gpui::*;
use gpui_component::input::{CompletionProvider, EditorState, Rope, RopeExt as _};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, Range as LspRange,
    TextEdit,
};

/// What the completion knows about the schema. Shared and updated in place.
#[derive(Default)]
pub struct SqlContext {
    pub driver: Driver,
    pub index: Option<SchemaIndex>,
    /// Columns of the table being filtered (offered first, without a table prefix).
    pub focus_table: Option<String>,
    /// Offer SQL completions (false = only `@table` mentions, e.g. the composer in Ask mode).
    pub sql: bool,
    /// Offer `@table` mentions.
    pub mentions: bool,
    /// (connection, schema) of the latest `load_index` request.
    pub index_for: Option<(String, String)>,
}

pub type SharedSqlContext = Rc<RefCell<SqlContext>>;

pub fn new_context(driver: Driver, sql: bool, mentions: bool) -> SharedSqlContext {
    Rc::new(RefCell::new(SqlContext { driver, sql, mentions, ..Default::default() }))
}

pub struct SqlCompletion {
    pub ctx: SharedSqlContext,
}

/// The text completion inserts for a table or column name: bare when that is valid SQL,
/// quoted for the dialect otherwise (spaces, uppercase on Postgres, keywords like `order`).
fn insert_ident(driver: Driver, name: &str) -> String {
    let plain = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !(driver == Driver::Postgres && name.chars().any(|c| c.is_ascii_uppercase()))
        && !sqltext::keywords(driver).iter().any(|k| k.eq_ignore_ascii_case(name));
    if plain { name.to_string() } else { sqltext::quote_ident(driver, name) }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Byte offset where the identifier (optionally `table.` qualified or `@`-prefixed) before
/// `offset` starts.
fn word_start(text: &str, offset: usize) -> usize {
    let before = &text[..offset];
    let mut start = offset;
    for (i, c) in before.char_indices().rev() {
        if is_ident(c) || c == '.' || c == '@' {
            start = i;
            if c == '@' {
                break;
            }
        } else {
            break;
        }
    }
    start
}

fn item(label: String, kind: CompletionItemKind, detail: Option<String>, new_text: String, range: LspRange) -> CompletionItem {
    CompletionItem {
        label,
        kind: Some(kind),
        detail,
        text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text })),
        ..Default::default()
    }
}

impl SqlCompletion {
    fn items(&self, text: &str, offset: usize) -> Vec<CompletionItem> {
        let offset = offset.min(text.len());
        if !text.is_char_boundary(offset) {
            return vec![];
        }
        let start = word_start(text, offset);
        let word = &text[start..offset];
        if word.is_empty() {
            return vec![];
        }
        let rope = Rope::from(text);
        let range = LspRange { start: rope.offset_to_position(start), end: rope.offset_to_position(offset) };
        let ctx = self.ctx.borrow();
        let mut out = Vec::new();
        let tables = ctx.index.as_ref().map(|i| i.tables.as_slice()).unwrap_or(&[]);

        if let Some(q) = word.strip_prefix('@') {
            if !ctx.mentions {
                return vec![];
            }
            let q = q.to_lowercase();
            let mut hits: Vec<_> = tables.iter().filter(|t| t.name.to_lowercase().contains(&q)).collect();
            hits.sort_by_key(|t| (!t.name.to_lowercase().starts_with(&q), t.name.len()));
            for t in hits.into_iter().take(40) {
                out.push(item(
                    format!("@{}", t.name),
                    CompletionItemKind::CLASS,
                    Some(format!("{} columns", t.columns.len())),
                    format!("@{} ", t.name),
                    range,
                ));
            }
            return out;
        }
        if !ctx.sql {
            return vec![];
        }
        let lower = word.to_lowercase();
        if let Some((tq, cq)) = lower.split_once('.') {
            // table.column
            if let Some(t) = tables.iter().find(|t| t.name.to_lowercase() == tq) {
                let prefix = &word[..word.find('.').unwrap_or(0) + 1];
                for (c, ty) in t.columns.iter().zip(t.types.iter().chain(std::iter::repeat(&String::new()))) {
                    if c.to_lowercase().starts_with(cq) {
                        out.push(item(c.clone(), CompletionItemKind::FIELD, Some(ty.clone()), format!("{prefix}{}", insert_ident(ctx.driver, c)), range));
                    }
                }
            }
            return out;
        }
        let mut seen = std::collections::HashSet::new();
        // Columns of the focus table first.
        if let Some(ft) = &ctx.focus_table {
            if let Some(t) = tables.iter().find(|t| &t.name == ft) {
                for (c, ty) in t.columns.iter().zip(t.types.iter().chain(std::iter::repeat(&String::new()))) {
                    if c.to_lowercase().starts_with(&lower) && seen.insert(c.clone()) {
                        out.push(item(c.clone(), CompletionItemKind::FIELD, Some(ty.clone()), insert_ident(ctx.driver, c), range));
                    }
                }
            }
        }
        // Tables.
        for t in tables {
            if t.name.to_lowercase().starts_with(&lower) && seen.insert(t.name.clone()) {
                out.push(item(t.name.clone(), CompletionItemKind::CLASS, Some("table".into()), insert_ident(ctx.driver, &t.name), range));
            }
        }
        // Columns of tables mentioned in the text (or all, when the index is small).
        let text_lower = text.to_lowercase();
        let all = tables.len() <= 30;
        for t in tables {
            if Some(&t.name) == ctx.focus_table.as_ref() {
                continue;
            }
            if !all && !text_lower.contains(&t.name.to_lowercase()) {
                continue;
            }
            for (c, ty) in t.columns.iter().zip(t.types.iter().chain(std::iter::repeat(&String::new()))) {
                if c.to_lowercase().starts_with(&lower) && seen.insert(c.clone()) {
                    out.push(item(c.clone(), CompletionItemKind::FIELD, Some(format!("{} · {}", t.name, ty)), insert_ident(ctx.driver, c), range));
                }
            }
            if out.len() > 80 {
                break;
            }
        }
        // Keywords.
        if word.len() >= 2 {
            for kw in sqltext::keywords(ctx.driver) {
                if kw.to_lowercase().starts_with(&lower) && !kw.eq_ignore_ascii_case(word) {
                    let insert = if word.chars().all(|c| c.is_lowercase() || !c.is_alphabetic()) { kw.to_lowercase() } else { kw.to_string() };
                    out.push(item(kw.to_string(), CompletionItemKind::KEYWORD, None, insert, range));
                }
            }
        }
        out.truncate(60);
        // Nothing to offer when the only hit is exactly what's typed.
        if out.len() == 1 && out[0].label.eq_ignore_ascii_case(word) {
            out.clear();
        }
        out
    }
}

impl CompletionProvider for SqlCompletion {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _trigger: CompletionContext,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        let s = text.to_string();
        Task::ready(Ok(CompletionResponse::Array(self.items(&s, offset))))
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        !new_text.is_empty() && new_text.chars().count() <= 2 && new_text.chars().all(|c| is_ident(c) || c == '.' || c == '@')
    }
}

/// A single-line SQL input (WHERE / ORDER BY): highlighted, Enter submits, completion.
pub fn line_editor(placeholder: &str, ctx: &SharedSqlContext, window: &mut Window, cx: &mut App) -> Entity<EditorState> {
    let placeholder = placeholder.to_string();
    let ctx = ctx.clone();
    cx.new(|cx| {
        let mut st = EditorState::new(window, cx)
            .language("sql")
            .line_number(false)
            .folding(false)
            .soft_wrap(false)
            .indent_guides(false)
            .submit_on_enter(true)
            .active_line_only_when_focused(true)
            .scroll_beyond_last_line(None)
            .searchable(false)
            .placeholder(placeholder);
        st.lsp_mut().completion_provider = Some(Rc::new(SqlCompletion { ctx }));
        st
    })
}

/// Tab accepts the open completion (like ↵), as in code editors. Call from a wrapper's
/// `capture_action::<IndentInline>` (Tab's action); returns true (and stops it) when it did.
pub fn tab_accepts_completion(editor: &Entity<EditorState>, window: &mut Window, cx: &mut App) -> bool {
    if !editor.read(cx).completion_menu_state().open {
        return false;
    }
    let action = gpui_component::input::Enter { secondary: false, shift: false };
    let done = editor.update(cx, |s, cx| s.route_overlay_action(Box::new(action), window, cx));
    if done {
        cx.stop_propagation();
    }
    done
}

/// Loads the schema index into a context (background). A result for another connection or
/// schema than the context's latest request (fast navigation) is dropped.
pub fn load_index(ctx: &SharedSqlContext, conn_id: String, schema: String, cx: &mut App) {
    let ctx = ctx.clone();
    let key = (conn_id.clone(), schema.clone());
    ctx.borrow_mut().index_for = Some(key.clone());
    let task = crate::state::run(cx, move |core| core.schema_index(&conn_id, &schema, false));
    cx.spawn(async move |_| {
        if let Ok(index) = task.await {
            let mut c = ctx.borrow_mut();
            if c.index_for.as_ref() == Some(&key) {
                c.index = Some(index);
            }
        }
    })
    .detach();
}

/// Whether a WHERE-input text reads like prose rather than a SQL condition.
pub fn where_is_prose(text: &str, columns: &[String]) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    if t.ends_with('?') {
        return true;
    }
    if t.contains(['=', '<', '>', '(', ')', '\'', '"', '`', '%']) {
        return false;
    }
    let lower = t.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    const OPS: [&str; 12] = ["like", "ilike", "in", "is", "between", "regexp", "rlike", "not", "null", "exists", "and", "or"];
    let has_col = words.iter().any(|w| columns.iter().any(|c| c.eq_ignore_ascii_case(w.trim_matches(|c: char| !is_ident(c)))));
    let has_op = words.iter().any(|w| OPS.contains(w));
    if words.len() == 1 {
        return !has_col;
    }
    if has_col && has_op {
        return false;
    }
    words.len() >= 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn word_starts() {
        assert_eq!(word_start("select us", 9), 7);
        assert_eq!(word_start("a.b", 3), 0);
        assert_eq!(word_start("hi @ord", 7), 3);
    }

    #[test]
    fn prose_detection() {
        let cols = vec!["id".to_string(), "status".to_string(), "active".to_string()];
        assert!(!where_is_prose("id = 4", &cols));
        assert!(!where_is_prose("status in ('a')", &cols));
        assert!(!where_is_prose("active", &cols));
        assert!(!where_is_prose("status is not null", &cols));
        assert!(where_is_prose("orders from last week", &cols));
        assert!(where_is_prose("customers in amsterdam", &cols));
        assert!(where_is_prose("recent", &cols));
    }
}
