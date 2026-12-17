//! Terminal tab: SQL editor on top, the last run's results below (one tab per statement).
//! The editor text is kept per tab in ui_state `rs:terminal:<conn>:<id>`. OWNER: data agent.
use std::time::Instant;

use dbviewer_core::copy::CopyFormat;
use dbviewer_core::{ConnColor, Driver, ErrorCode, QueryRequest, QueryResult, SavedQuery, sqltext};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Editor, EditorState, InputEvent};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::spinner::Spinner;
use gpui_component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use serde::{Deserialize, Serialize};

use crate::console_model::{ResultEntry, result_summary};
use crate::data_dialogs;
use crate::data_sql::{self, SharedSqlContext};
use crate::data_ui::{self, DIcon};
use crate::shell_workspace;
use crate::sql_run::{self, SqlTab, TxState};
use crate::state;
use crate::theme::u;
use crate::views::ViewEvent;

actions!(terminal_view, [RunStatement, RunScript, CancelQuery, SaveQuery]);

pub(crate) const CONTEXT: &str = "TerminalView";

struct KeysBound;
impl Global for KeysBound {}

fn ensure_keys(cx: &mut App) {
    if cx.has_global::<KeysBound>() {
        return;
    }
    cx.set_global(KeysBound);
    cx.bind_keys([
        // in the editor ⌘↵ arrives as its PressEnter event; this one serves the result grid
        KeyBinding::new("cmd-enter", RunStatement, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-enter", RunScript, Some(CONTEXT)),
        KeyBinding::new("cmd-.", CancelQuery, Some(CONTEXT)),
        KeyBinding::new("cmd-s", SaveQuery, Some(CONTEXT)),
    ]);
}

/// Rows a run keeps per result set.
const MAX_ROWS: u32 = 1000;

/// What a terminal tab keeps between restarts.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalDoc {
    pub id: String,
    pub title: String,
    pub conn_id: String,
    pub schema: String,
    pub sql: String,
}

pub fn terminal_key(conn_id: &str, id: &str) -> String {
    format!("rs:terminal:{conn_id}:{id}")
}

/// Drag payload of the editor / results splitter.
#[derive(Clone)]
struct SplitDrag;

pub struct TerminalView {
    tab_id: String,
    conn_id: String,
    schema: String,
    driver: Driver,
    conn_name: String,
    color: ConnColor,
    read_only: bool,
    project_id: String,
    schemas: Vec<String>,
    editor: Entity<EditorState>,
    sql_ctx: SharedSqlContext,
    title: SharedString,
    titled: bool,
    results: Vec<ResultEntry>,
    active: usize,
    /// The run failed as a whole (connect, read-only, canceled): no per-statement results.
    run_error: Option<String>,
    /// SQL of the last run (Connect… runs it again).
    ran_sql: String,
    /// The last run was an EXPLAIN: Connect… must explain again, not run the statement.
    ran_explain: bool,
    /// Query id of the running statement(s).
    running: Option<String>,
    canceling: bool,
    started: Option<Instant>,
    status: Option<SharedString>,
    tx: TxState,
    /// Editor share of the tab's height (the splitter moves it).
    split: f32,
    /// The saved doc was read; saving earlier would overwrite it with an empty editor.
    loaded: bool,
    _ticker: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ViewEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.read(cx).focus_handle(cx)
    }
}

impl TerminalView {
    /// A terminal persisted under `tab_id`: restores its editor text when one was saved, else
    /// starts with `sql` (or empty).
    pub fn with_id(tab_id: String, conn_id: String, schema: String, sql: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        ensure_keys(cx);
        let sql_ctx = data_sql::new_context(Driver::Postgres, true, false);
        let editor = cx.new(|cx| {
            let mut st = EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .folding(false)
                .soft_wrap(false)
                .indent_guides(false)
                .placeholder("SELECT * FROM …   ⌘↵ to run");
            st.lsp_mut().completion_provider = Some(std::rc::Rc::new(data_sql::SqlCompletion { ctx: sql_ctx.clone() }));
            st
        });
        let prefilled = sql.is_some();
        if let Some(sql) = sql {
            editor.update(cx, |s, cx| {
                s.set_value(sql.clone(), window, cx);
                s.set_selected_range(sql.len()..sql.len(), cx);
            });
        }
        let subs = vec![cx.subscribe_in(&editor, window, Self::on_editor_event), sql_run::watch_session(tab_id.clone(), cx)];
        let mut this = TerminalView {
            tab_id,
            conn_id,
            schema,
            driver: Driver::Postgres,
            conn_name: String::new(),
            color: ConnColor::None,
            read_only: false,
            project_id: String::new(),
            schemas: Vec::new(),
            editor,
            sql_ctx,
            title: "Terminal".into(),
            titled: false,
            results: Vec::new(),
            active: 0,
            run_error: None,
            ran_sql: String::new(),
            ran_explain: false,
            running: None,
            canceling: false,
            started: None,
            status: None,
            tx: TxState::default(),
            split: 0.42,
            loaded: false,
            _ticker: None,
            _subs: subs,
        };
        this.init(prefilled, window, cx);
        this
    }

    fn init(&mut self, prefilled: bool, window: &mut Window, cx: &mut Context<Self>) {
        data_sql::load_index(&self.sql_ctx, self.conn_id.clone(), self.schema.clone(), cx);
        let conn = self.conn_id.clone();
        let key = terminal_key(&self.conn_id, &self.tab_id);
        let task = state::run(cx, move |core| {
            let cfg = core.get_connection(&conn).ok();
            let driver = core.driver_of(&conn).unwrap_or_default();
            let doc: Option<TerminalDoc> = data_ui::load_ui_json(core, &key);
            let schemas: Vec<String> = core.schemas(&conn).map(|v| v.into_iter().filter(|s| !s.is_system).map(|s| s.name).collect()).unwrap_or_default();
            (cfg, driver, doc, schemas)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (cfg, driver, doc, schemas) = task.await;
            this.update_in(cx, |this, window, cx| {
                if let Some(cfg) = cfg {
                    this.conn_name = cfg.name;
                    this.color = cfg.color;
                    this.read_only = cfg.read_only;
                    this.project_id = cfg.project_id;
                }
                this.driver = driver;
                this.sql_ctx.borrow_mut().driver = driver;
                this.schemas = schemas;
                if let Some(doc) = doc.filter(|_| !prefilled) {
                    if !doc.title.is_empty() {
                        this.title = doc.title.into();
                        this.titled = true;
                    }
                    if !doc.schema.is_empty() && doc.schema != this.schema {
                        this.schema = doc.schema;
                        data_sql::load_index(&this.sql_ctx, this.conn_id.clone(), this.schema.clone(), cx);
                    }
                    // text typed while the doc was loading wins
                    if this.editor_text(cx).is_empty() {
                        this.editor.update(cx, |s, cx| s.set_value(doc.sql, window, cx));
                    }
                }
                this.loaded = true;
                if prefilled {
                    this.save_doc(cx);
                }
                cx.emit(ViewEvent::TitleChanged);
                cx.notify();
            })
            .ok();
            // Dev-only: fill the editor and press keys ("cmd-enter") through the real input path.
            #[cfg(debug_assertions)]
            if let Ok(sql) = std::env::var("DBVIEWER_DEBUG_TERMINAL_SQL") {
                let at = std::env::var("DBVIEWER_DEBUG_TERMINAL_CURSOR").ok().and_then(|v| v.parse::<usize>().ok());
                this.update_in(cx, |this, window, cx| {
                    this.editor.update(cx, |s, cx| {
                        s.set_value(sql.clone(), window, cx);
                        let at = at.unwrap_or(sql.len()).min(sql.len());
                        s.set_selected_range(at..at, cx);
                        s.focus(window, cx);
                    });
                })
                .ok();
                // dev-only: Keystroke::parse wants 'static
                let keys: &'static str = Box::leak(std::env::var("DBVIEWER_DEBUG_TERMINAL_KEYS").unwrap_or_default().into_boxed_str());
                for key in keys.split_whitespace() {
                    cx.background_executor().timer(std::time::Duration::from_millis(400)).await;
                    if let Ok(ks) = gpui::Keystroke::parse(key) {
                        cx.update(|window, cx| {
                            window.dispatch_keystroke(ks, cx);
                        })
                        .ok();
                    }
                }
            }
        })
        .detach();
    }

    /// The id under which this terminal is persisted (pass to `TerminalView::with_id`); also its
    /// session id.
    pub fn tab_id(&self) -> &str {
        &self.tab_id
    }

    /// Query id of the running query, to cancel it when the tab closes.
    pub fn running_query(&self) -> Option<String> {
        self.running.clone()
    }

    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    pub fn is_dirty(&self) -> bool {
        false
    }

    pub fn status_text(&self) -> Option<SharedString> {
        if self.running.is_some() {
            return Some("Running…".into());
        }
        self.status.clone()
    }

    fn editor_text(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    fn save_doc(&self, cx: &mut Context<Self>) {
        if !self.loaded {
            return;
        }
        let doc = TerminalDoc {
            id: self.tab_id.clone(),
            title: if self.titled { self.title.to_string() } else { String::new() },
            conn_id: self.conn_id.clone(),
            schema: self.schema.clone(),
            sql: self.editor_text(cx),
        };
        data_ui::save_ui_json(cx, terminal_key(&self.conn_id, &self.tab_id), &doc);
    }

    fn on_editor_event(&mut self, _: &Entity<EditorState>, ev: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            InputEvent::Change => self.save_doc(cx),
            InputEvent::PressEnter { secondary: true, .. } => self.run_at_cursor(window, cx),
            _ => {}
        }
    }

    // ---- running -------------------------------------------------------------------------

    pub(crate) fn run_at_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (text, sel, cursor) = {
            let e = self.editor.read(cx);
            (e.value().to_string(), e.selected_range(), e.cursor())
        };
        if let Some(sql) = sql_to_run(self.driver, &text, sel, cursor) {
            self.run(sql, false, window, cx);
        }
    }

    pub(crate) fn run_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor_text(cx);
        if !text.trim().is_empty() {
            self.run(text, false, window, cx);
        }
    }

    fn explain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (text, sel, cursor) = {
            let e = self.editor.read(cx);
            (e.value().to_string(), e.selected_range(), e.cursor())
        };
        if let Some(sql) = sql_to_run(self.driver, &text, sel, cursor) {
            self.run(sql, true, window, cx);
        }
    }

    /// Runs `sql` (EXPLAIN of it with `explain`), confirming risky writes first.
    fn run(&mut self, sql: String, explain: bool, window: &mut Window, cx: &mut Context<Self>) {
        if sql.trim().is_empty() || self.running.is_some() {
            return;
        }
        if !explain && let Some(msg) = sql_run::risk_message(self.driver, self.color, &self.conn_name, &sql) {
            let weak = cx.entity().downgrade();
            let sql2 = sql.clone();
            data_dialogs::confirm_sql("Run this statement?", msg, sql, true, window, cx, move |window, cx| {
                weak.update(cx, |this, cx| this.start(sql2.clone(), false, window, cx)).ok();
            });
            return;
        }
        self.start(sql, explain, window, cx);
    }

    fn start(&mut self, sql: String, explain: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let query_id = uuid::Uuid::new_v4().to_string();
        self.running = Some(query_id.clone());
        self.canceling = false;
        self.started = Some(Instant::now());
        self.results.clear();
        self.active = 0;
        self.run_error = None;
        self.status = None;
        self.ran_sql = sql.clone();
        self.ran_explain = explain;
        let req = QueryRequest { conn_id: self.conn_id.clone(), query_id, sql: sql.clone(), schema: self.schema.clone(), max_rows: MAX_ROWS, session_id: self.tab_id.clone() };
        let ddl = !explain && sql_run::is_ddl(self.driver, &sql);
        let task = state::run(cx, move |core| if explain { core.explain(&req).map(|r| vec![r]) } else { core.run_query(&req) });
        // redraw the elapsed time while it runs
        self._ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(100)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        }));
        cx.emit(ViewEvent::TitleChanged);
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, window, cx| this.finished(sql, res, explain, ddl, window, cx)).ok();
        })
        .detach();
        cx.notify();
    }

    fn finished(&mut self, sql: String, res: dbviewer_core::Result<Vec<QueryResult>>, explain: bool, ddl: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.running = None;
        self.canceling = false;
        self._ticker = None;
        // EXPLAIN, and a run canceled before its first statement, report no transaction state
        if let Ok(results) = &res
            && !explain
            && let Some(last) = results.last()
        {
            sql_run::set_tx_open(self, last.in_transaction, cx);
        }
        match res {
            Ok(results) if results.is_empty() => self.run_error = Some("Canceled".into()),
            Ok(results) => {
                let ok = results.iter().any(|r| r.error.is_empty());
                // the failed statement is what needs looking at
                self.active = results.iter().position(|r| !r.error.is_empty()).unwrap_or(0);
                self.results = sql_run::make_entries(results, &self.conn_id, self.driver, false, window, cx);
                if ok && !self.titled && let Some(t) = title_for(self.driver, &sql) {
                    self.title = t.into();
                    self.titled = true;
                    self.save_doc(cx);
                }
            }
            Err(e) if e.code == ErrorCode::Canceled => self.run_error = Some("Canceled".into()),
            Err(e) => self.run_error = Some(e.message),
        }
        self.status = self.results.get(self.active).map(|r| result_summary(&r.result).into());
        if ddl {
            data_sql::load_index(&self.sql_ctx, self.conn_id.clone(), self.schema.clone(), cx);
            cx.emit(ViewEvent::SchemaChanged { conn_id: self.conn_id.clone(), schema: self.schema.clone() });
        }
        cx.emit(ViewEvent::TitleChanged);
        cx.notify();
    }

    /// The run returns by itself once canceled, with the session's transaction state.
    pub(crate) fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some(query_id) = self.running.clone() else { return };
        self.canceling = true;
        state::run(cx, move |core| core.cancel_query(&query_id)).detach();
        cx.notify();
    }

    /// After a "needs a password" error: asks for it, connects and runs the same SQL again.
    fn connect_and_retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        sql_run::connect_and_retry(self.conn_id.clone(), window, cx, |this, res, window, cx| match res {
            Ok(()) => {
                let sql = this.ran_sql.clone();
                let explain = this.ran_explain;
                this.run(sql, explain, window, cx)
            }
            Err(e) => {
                this.run_error = Some(e);
                cx.notify();
            }
        });
    }

    // ---- editor tools --------------------------------------------------------------------

    /// Formats the selection, or the whole script; one undo step.
    fn format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |s, cx| {
            let sel = s.selected_range();
            let text = s.value().to_string();
            if sel.is_empty() {
                if !text.trim().is_empty() {
                    s.replace_all(sqltext::format_sql(&text), window, cx);
                }
            } else if let Some(part) = text.get(sel) {
                s.replace(sqltext::format_sql(part), window, cx);
            }
            s.focus(window, cx);
        });
        self.save_doc(cx);
    }

    /// Adds a query from the history below the script, with the cursor in it.
    fn insert_sql(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |s, cx| {
            let text = s.value().to_string();
            let next = if text.trim().is_empty() { sql } else { format!("{}\n\n{}", text.trim_end(), sql) };
            let len = next.len();
            s.replace_all(next, window, cx);
            s.set_selected_range(len..len, cx);
            s.focus(window, cx);
        });
        self.save_doc(cx);
    }

    fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        sql_run::open_history(self.conn_id.clone(), window, cx, move |sql, window, cx| {
            weak.update(cx, |this, cx| this.insert_sql(sql, window, cx)).ok();
        });
    }

    /// Saves the selection (or the whole script) as a saved query.
    fn save_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (text, sel) = {
            let e = self.editor.read(cx);
            (e.value().to_string(), e.selected_range())
        };
        let sql = text.get(sel).filter(|s| !s.trim().is_empty()).unwrap_or(&text).trim().to_string();
        if sql.is_empty() {
            return;
        }
        let (project_id, conn_id) = (self.project_id.clone(), self.conn_id.clone());
        let default = if self.titled { self.title.to_string() } else { String::new() };
        crate::shell_dialogs::prompt_text(window, cx, "Save query", "Name", default, "Save", move |name, window, cx| {
            let name = name.trim().to_string();
            if name.is_empty() {
                return;
            }
            let q = SavedQuery { project_id: project_id.clone(), conn_id: conn_id.clone(), name: name.clone(), sql: sql.clone(), ..Default::default() };
            let task = state::call(cx, move |core| core.save_query(q));
            window
                .spawn(cx, async move |cx| {
                    let res = task.await;
                    cx.update(|window, cx| match res {
                        Ok(_) => {
                            shell_workspace::ws(cx).update(cx, |ws, cx| ws.reload(cx));
                            crate::shell_dialogs::notify_ok(window, cx, format!("Saved “{name}”"));
                        }
                        Err(e) => crate::shell_dialogs::notify_error(window, cx, format!("Could not save: {}", e.message)),
                    })
                    .ok();
                })
                .detach();
        });
    }

    fn set_schema(&mut self, schema: String, cx: &mut Context<Self>) {
        if schema == self.schema {
            return;
        }
        self.schema = schema;
        data_sql::load_index(&self.sql_ctx, self.conn_id.clone(), self.schema.clone(), cx);
        self.save_doc(cx);
        cx.emit(ViewEvent::TitleChanged);
        cx.notify();
    }

    /// Selects the statement of a result in the editor.
    fn go_to_statement(&mut self, stmt: String, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |s, cx| {
            let text = s.value().to_string();
            if let Some(at) = text.find(stmt.trim()) {
                s.set_selected_range(at..at + stmt.trim().len(), cx);
            }
            s.focus(window, cx);
        });
    }

    // ---- results -------------------------------------------------------------------------

    /// The active result with the statement that produced it.
    fn active_result(&self) -> Option<(&ResultEntry, String)> {
        let r = self.results.get(self.active)?;
        let stmt = if r.result.statement.trim().is_empty() { self.ran_sql.clone() } else { r.result.statement.clone() };
        Some((r, stmt))
    }

    fn open_result(&mut self, cx: &mut Context<Self>) {
        if let Some(ev) = self.active_result().map(|(r, sql)| sql_run::open_result_event(&self.conn_id, &self.schema, &r.result, sql)) {
            cx.emit(ev);
        }
    }

    fn export_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((r, sql)) = self.active_result() {
            sql_run::export_result(&self.conn_id, &self.schema, sql, &r.result, window, cx);
        }
    }

    fn copy_result(&mut self, format: CopyFormat, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((r, _)) = self.active_result() {
            sql_run::copy_result(&r.result, format, window, cx);
        }
    }

    fn select_result(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.active = ix;
        self.status = self.results.get(ix).map(|r| result_summary(&r.result).into());
        cx.emit(ViewEvent::TitleChanged);
        cx.notify();
    }

    fn resize_split(&mut self, ev: &DragMoveEvent<SplitDrag>, _: &mut Window, cx: &mut Context<Self>) {
        let b = ev.bounds;
        if b.size.height <= px(0.) {
            return;
        }
        let frac = ((ev.event.position.y - b.top()) / b.size.height).clamp(0.12, 0.85);
        if (frac - self.split).abs() > 0.001 {
            self.split = frac;
            cx.notify();
        }
    }
}

impl SqlTab for TerminalView {
    fn conn_id(&self) -> &str {
        &self.conn_id
    }

    fn tx_state(&mut self) -> &mut TxState {
        &mut self.tx
    }

    fn sql_busy(&self) -> bool {
        self.running.is_some()
    }

    fn grid_selection(&mut self, text: Option<SharedString>, cx: &mut Context<Self>) {
        self.status = text.or_else(|| self.results.get(self.active).map(|r| result_summary(&r.result).into()));
        cx.emit(ViewEvent::TitleChanged);
    }
}

/// What ⌘↵ runs: the selection when there is one, else the statement at the cursor.
pub fn sql_to_run(driver: Driver, text: &str, selection: std::ops::Range<usize>, cursor: usize) -> Option<String> {
    if let Some(sel) = text.get(selection).filter(|s| !s.trim().is_empty()) {
        return Some(sel.trim().to_string());
    }
    if text.trim().is_empty() {
        return None;
    }
    let cursor = cursor.min(text.len());
    sqltext::statement_at(driver, text, cursor).map(|s| s.sql.trim().to_string()).filter(|s| !s.is_empty())
}

/// Tab title after the first run: "SELECT users".
fn title_for(driver: Driver, sql: &str) -> Option<String> {
    let s = sqltext::split_statements(driver, sql).into_iter().next()?;
    let t = if s.table.is_empty() { s.kind.to_uppercase() } else { format!("{} {}", s.kind.to_uppercase(), s.table) };
    Some(t).filter(|t| !t.trim().is_empty())
}

/// Label of a result tab: "Result 2", "OK · 3 affected", "Error", "Canceled".
fn result_label(r: &QueryResult, ix: usize) -> String {
    if !r.error.is_empty() {
        return if r.error.starts_with("canceled") { "Canceled".into() } else { "Error".into() };
    }
    if r.has_result_set {
        return format!("Result {}", ix + 1);
    }
    if r.rows_affected >= 0 { format!("OK · {} affected", data_ui::fmt_count(r.rows_affected)) } else { "OK".into() }
}

/// One line of a statement, cut for display.
fn one_line(sql: &str) -> String {
    let s = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > 300 { s.chars().take(299).collect::<String>() + "…" } else { s }
}

impl TerminalView {
    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let running = self.running.is_some();
        let conn_label = if self.conn_name.is_empty() { self.conn_id.clone() } else { self.conn_name.clone() };
        let schema_label = match (self.schema.is_empty(), self.driver) {
            (false, _) => self.schema.clone(),
            (true, Driver::Sqlite) => "main".to_string(),
            (true, _) => "default".to_string(),
        };
        let (schemas, cur_schema, weak) = (self.schemas.clone(), self.schema.clone(), cx.entity().downgrade());
        let crumb = Button::new("crumb")
            .small()
            .ghost()
            .icon(Icon::new(DIcon::Database))
            .label(format!("{conn_label} · {schema_label}"))
            .tooltip("Connection · schema")
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu.label("Schema");
                for s in &schemas {
                    let (weak, s2) = (weak.clone(), s.clone());
                    menu = menu.item(PopupMenuItem::new(s.clone()).checked(*s == cur_schema).on_click(move |_, _, cx| {
                        weak.update(cx, |this, cx| this.set_schema(s2.clone(), cx)).ok();
                    }));
                }
                menu
            });
        let run_btn = if running {
            Button::new("cancel")
                .small()
                .danger()
                .icon(Icon::new(DIcon::Stop))
                .label(if self.canceling { "Canceling…" } else { "Cancel" })
                .tooltip("Cancel (⌘.)")
                .on_click(cx.listener(|this, _, _, cx| this.cancel(cx)))
        } else {
            Button::new("run")
                .small()
                .primary()
                .icon(Icon::new(DIcon::Play))
                .label("Run")
                .tooltip("Run statement at cursor (⌘↵)")
                .on_click(cx.listener(|this, _, window, cx| this.run_at_cursor(window, cx)))
        };
        h_flex()
            .h(u(40.))
            .flex_none()
            .px_2()
            .gap_1()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(run_btn)
            .child(
                Button::new("run-all")
                    .small()
                    .ghost()
                    .icon(Icon::new(DIcon::Play))
                    .label("Run all")
                    .tooltip("Run all (⇧⌘↵)")
                    .disabled(running)
                    .on_click(cx.listener(|this, _, window, cx| this.run_script(window, cx))),
            )
            .child(
                Button::new("explain")
                    .small()
                    .ghost()
                    .icon(Icon::new(DIcon::ListTree))
                    .label("Explain")
                    .tooltip("Show the query plan")
                    .disabled(running)
                    .on_click(cx.listener(|this, _, window, cx| this.explain(window, cx))),
            )
            .child(
                Button::new("format")
                    .small()
                    .ghost()
                    .icon(Icon::new(DIcon::Braces))
                    .label("Format")
                    .tooltip("Format selection or script")
                    .on_click(cx.listener(|this, _, window, cx| this.format(window, cx))),
            )
            .child(data_ui::vsep(cx))
            .child(
                Button::new("history")
                    .small()
                    .ghost()
                    .icon(Icon::new(DIcon::Clock))
                    .label("History")
                    .tooltip("Past queries")
                    .on_click(cx.listener(|this, _, window, cx| this.open_history(window, cx))),
            )
            .child(
                Button::new("save")
                    .small()
                    .ghost()
                    .icon(Icon::new(DIcon::Bookmark))
                    .label("Save")
                    .tooltip("Save query (⌘S)")
                    .on_click(cx.listener(|this, _, window, cx| this.save_query(window, cx))),
            )
            .child(div().flex_1().min_w_0())
            .when(self.tx.open && !self.read_only, |el| el.child(sql_run::tx_badge(cx)))
            .when(self.read_only, |el| {
                el.child(
                    h_flex()
                        .id("read-only")
                        .flex_none()
                        .mr_1()
                        .px(u(6.))
                        .py(u(1.))
                        .gap_1()
                        .items_center()
                        .rounded(u(4.))
                        .bg(theme.secondary)
                        .text_size(u(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(DIcon::Lock).xsmall())
                        .child("Read-only")
                        .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("Read-only connection: writes are blocked.").build(window, cx)),
                )
            })
            .child(crumb)
            .into_any_element()
    }

    fn render_results(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if let Some(started) = self.started.filter(|_| self.running.is_some()) {
            let secs = started.elapsed().as_secs_f32();
            return h_flex()
                .p_4()
                .gap_3()
                .items_center()
                .text_size(u(13.))
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small().color(theme.muted_foreground))
                .child(format!("{} {secs:.1} s", if self.canceling { "Canceling…" } else { "Running…" }))
                .into_any_element();
        }
        if let Some(err) = &self.run_error {
            let connect = sql_run::is_password_error(err);
            return v_flex()
                .p_3()
                .gap_2()
                .child(data_ui::error_box(err.clone(), cx))
                .when(connect, |el| {
                    el.child(h_flex().child(
                        Button::new("connect")
                            .small()
                            .icon(Icon::new(DIcon::Play))
                            .label("Connect…")
                            .on_click(cx.listener(|this, _, window, cx| this.connect_and_retry(window, cx))),
                    ))
                })
                .into_any_element();
        }
        if self.results.is_empty() {
            return div()
                .p_4()
                .text_size(u(13.))
                .text_color(theme.muted_foreground)
                .child("⌘↵ runs the statement at the cursor. ⇧⌘↵ runs all.")
                .into_any_element();
        }
        let tabs = self.results.iter().enumerate().map(|(i, r)| {
            let active = i == self.active;
            let failed = !r.result.error.is_empty();
            let count = (r.result.has_result_set && !failed).then(|| data_ui::fmt_count(r.result.rows.len() as i64));
            let hover = theme.secondary_hover;
            h_flex()
                .id(("res-tab", i))
                .h_full()
                .px_3()
                .gap_1p5()
                .items_center()
                .border_r_1()
                .border_color(theme.border)
                .text_size(u(12.5))
                .cursor_pointer()
                .when(active, |el| el.bg(theme.background).text_color(theme.foreground).font_weight(FontWeight::MEDIUM))
                .when(!active, |el| el.text_color(theme.muted_foreground).hover(move |s| s.bg(hover)))
                .when(failed, |el| el.text_color(theme.red_light).child(Icon::new(DIcon::Alert).xsmall()))
                .child(result_label(&r.result, i))
                .when_some(count, |el, n| el.child(div().text_color(theme.muted_foreground).child(n)))
                .tooltip({
                    let stmt: SharedString = one_line(&r.result.statement).into();
                    move |window, cx| gpui_component::tooltip::Tooltip::new(stmt.clone()).build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| this.select_result(i, cx)))
        });
        let Some((entry, stmt)) = self.active_result() else { return div().into_any_element() };
        let r = &entry.result;
        let has_rows = r.has_result_set && r.error.is_empty();
        let weak = cx.entity().downgrade();
        let bar = h_flex()
            .h(u(30.))
            .flex_none()
            .pr_1()
            .gap_1()
            .items_center()
            .bg(data_ui::recessed(cx))
            .border_b_1()
            .border_color(theme.border)
            .child(h_flex().id("res-tabs").h_full().min_w_0().overflow_x_scroll().children(tabs))
            .child(div().flex_1())
            .when(r.error.is_empty(), |el| el.child(div().px_2().flex_none().text_size(u(12.5)).text_color(theme.muted_foreground).child(result_summary(r))))
            .when(has_rows, |el| {
                el.child(
                    Button::new("open-tab")
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(DIcon::External))
                        .label("Open in tab")
                        .on_click(cx.listener(|this, _, _, cx| this.open_result(cx))),
                )
                .child(Button::new("copy-as").xsmall().ghost().icon(Icon::new(DIcon::Copy)).label("Copy as").dropdown_menu(move |menu, _, _| {
                    let mut menu = menu;
                    for (label, f) in [("TSV", CopyFormat::Tsv), ("CSV", CopyFormat::Csv), ("JSON", CopyFormat::Json), ("Markdown", CopyFormat::Markdown)] {
                        let weak = weak.clone();
                        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                            weak.update(cx, |this, cx| this.copy_result(f, window, cx)).ok();
                        }));
                    }
                    menu
                }))
                .child(
                    Button::new("export")
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(DIcon::Download))
                        .label("Export")
                        .on_click(cx.listener(|this, _, window, cx| this.export_result(window, cx))),
                )
            });
        let stmt_line = one_line(&stmt);
        let body: AnyElement = if !r.error.is_empty() {
            let canceled = r.error.starts_with("canceled");
            let connect = r.rows.is_empty() && sql_run::is_password_error(&r.error);
            let stmt2 = stmt.clone();
            v_flex()
                .id("res-error")
                .p_3()
                .gap_2()
                .overflow_y_scroll()
                .child(div().text_size(u(13.)).font_weight(FontWeight::MEDIUM).text_color(theme.red_light).child(if canceled { "Canceled" } else { "Query failed" }))
                .child(div().text_size(u(13.)).font_family(theme.mono_font_family.clone()).text_color(theme.foreground).child(r.error.clone()))
                .child(div().text_size(u(12.)).font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(stmt_line))
                .child(
                    h_flex()
                        .gap_1()
                        .when(connect, |el| {
                            el.child(
                                Button::new("connect")
                                    .small()
                                    .icon(Icon::new(DIcon::Play))
                                    .label("Connect…")
                                    .on_click(cx.listener(|this, _, window, cx| this.connect_and_retry(window, cx))),
                            )
                        })
                        .child(
                            Button::new("goto")
                                .small()
                                .ghost()
                                .label("Go to statement")
                                .on_click(cx.listener(move |this, _, window, cx| this.go_to_statement(stmt2.clone(), window, cx))),
                        ),
                )
                .into_any_element()
        } else if let Some(grid) = &entry.grid {
            let truncated = r.has_more || r.truncated;
            v_flex()
                .size_full()
                .child(div().flex_1().min_h_0().w_full().child(grid.clone()))
                .when(truncated, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .px_3()
                            .py_1()
                            .border_t_1()
                            .border_color(theme.border)
                            .text_size(u(12.))
                            .text_color(theme.yellow)
                            .child(format!("First {} rows. Add a LIMIT or open in a tab.", data_ui::fmt_count(r.rows.len() as i64))),
                    )
                })
                .into_any_element()
        } else {
            v_flex()
                .p_3()
                .gap_1()
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .text_size(u(13.))
                        .text_color(theme.green)
                        .child(Icon::new(DIcon::Check).small())
                        .child(result_summary(r)),
                )
                .child(div().text_size(u(12.)).font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(stmt_line))
                .into_any_element()
        };
        v_flex().size_full().child(bar).child(div().flex_1().min_h_0().w_full().child(body)).into_any_element()
    }
}

impl Render for TerminalView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let toolbar = self.render_toolbar(cx);
        let results = self.render_results(cx);
        let hover = theme.primary.opacity(0.4);
        v_flex()
            .key_context(CONTEXT)
            .size_full()
            .bg(theme.background)
            .on_action(cx.listener(|this, _: &RunStatement, window, cx| {
                // the editor's own ⌘↵ (PressEnter) already ran it
                if !this.editor.read(cx).focus_handle(cx).is_focused(window) {
                    this.run_at_cursor(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RunScript, window, cx| this.run_script(window, cx)))
            .on_action(cx.listener(|this, _: &CancelQuery, _, cx| this.cancel(cx)))
            .on_action(cx.listener(|this, _: &SaveQuery, window, cx| this.save_query(window, cx)))
            // ⌘. is the editor's code-actions key: cancel instead while a query runs
            .capture_action(cx.listener(|this, _: &gpui_component::input::ToggleCodeActions, _, cx| {
                if this.running.is_some() {
                    this.cancel(cx);
                    cx.stop_propagation();
                }
            }))
            .child(toolbar)
            .child(
                v_flex()
                    .id("terminal-body")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .on_drag_move(cx.listener(Self::resize_split))
                    .child(
                        div()
                            .flex_none()
                            .h(relative(self.split))
                            .w_full()
                            .capture_action(cx.listener(|this, _: &gpui_component::input::IndentInline, window, cx| {
                                data_sql::tab_accepts_completion(&this.editor, window, cx);
                            }))
                            .child(Editor::new(&self.editor).appearance(false).bordered(false).size_full()),
                    )
                    .child(
                        div()
                            .id("terminal-split")
                            .flex_none()
                            .h(u(5.))
                            .w_full()
                            .border_t_1()
                            .border_color(theme.border)
                            .bg(data_ui::recessed(cx))
                            .cursor_row_resize()
                            .hover(move |s| s.bg(hover))
                            .on_drag(SplitDrag, |_, _, _, cx| cx.new(|_| EmptyView)),
                    )
                    .child(div().flex_1().min_h_0().w_full().child(results)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn statement_under_cursor_or_selection() {
        let text = "select 1;\nselect 2;\n\nupdate t set a = 1 where id = 3;";
        let d = Driver::Postgres;
        // cursor inside the second statement
        assert_eq!(sql_to_run(d, text, 13..13, 13).unwrap(), "select 2");
        // right after a statement's ';' still counts as that statement
        assert_eq!(sql_to_run(d, text, 9..9, 9).unwrap(), "select 1");
        // cursor on the blank line: the nearest statement before it
        assert_eq!(sql_to_run(d, text, 20..20, 20).unwrap(), "select 2");
        assert!(sql_to_run(d, text, 30..30, 30).unwrap().starts_with("update t"));
        // a selection wins over the cursor
        assert_eq!(sql_to_run(d, text, 0..18, 18).unwrap(), "select 1;\nselect 2");
        // a selection of only whitespace falls back to the cursor
        assert_eq!(sql_to_run(d, text, 19..20, 2).unwrap(), "select 1");
        assert!(sql_to_run(d, "   \n ", 0..0, 2).is_none());
        // a cursor past the end is clamped
        assert_eq!(sql_to_run(d, "select 1", 0..0, 99).unwrap(), "select 1");
        // a ';' inside a string or comment does not split, and multibyte text keeps byte offsets
        let text = "select 'a;é' -- x;y\n;\nselect 2";
        assert_eq!(sql_to_run(d, text, 9..9, 9).unwrap(), "select 'a;é'");
        assert_eq!(sql_to_run(d, text, 28..28, 28).unwrap(), "select 2");
    }

    #[test]
    fn labels_and_titles() {
        let mut r = QueryResult { has_result_set: true, rows_affected: -1, ..Default::default() };
        assert_eq!(result_label(&r, 1), "Result 2");
        r.has_result_set = false;
        r.rows_affected = 1234;
        assert_eq!(result_label(&r, 0), "OK · 1,234 affected");
        r.rows_affected = -1;
        assert_eq!(result_label(&r, 0), "OK");
        r.error = "canceled: the query was canceled".into();
        assert_eq!(result_label(&r, 0), "Canceled");
        r.error = "syntax error".into();
        assert_eq!(result_label(&r, 0), "Error");
        assert_eq!(title_for(Driver::Postgres, "select * from users where id = 1; delete from x").unwrap(), "SELECT users");
        assert!(title_for(Driver::Postgres, "  ").is_none());
        assert_eq!(one_line("select\n  1,\n  2"), "select 1, 2");
    }

    #[test]
    fn terminal_doc_roundtrip() {
        let doc = TerminalDoc { id: "t1".into(), title: "SELECT users".into(), conn_id: "c".into(), schema: "public".into(), sql: "select 1".into() };
        let back: TerminalDoc = serde_json::from_str(&serde_json::to_string(&doc).unwrap()).unwrap();
        assert_eq!(back.sql, "select 1");
        assert_eq!(back.schema, "public");
        // fields missing in older or newer saves fall back to defaults
        let partial: TerminalDoc = serde_json::from_str(r#"{"sql":"x","future":1}"#).unwrap();
        assert_eq!(partial.sql, "x");
        assert_eq!(terminal_key("c", "t1"), "rs:terminal:c:t1");
    }
}
