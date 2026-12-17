//! Chat tab: an AI thread with the database; hand-typed SQL belongs in `terminal_view.rs`.
//! Model in `console_model.rs`, block rendering in `console_blocks.rs`. OWNER: data agent.
use std::time::Instant;

use dbviewer_core::{AiAnswer, AiProvider, AiRequest, AiTask, ConnColor, Driver, ErrorCode, QueryRequest, QueryResult, SavedQuery, sqltext};
use gpui::*;
use gpui_component::input::{EditorState, InputEvent};

use crate::console_model::*;
use crate::data_ai;
use crate::data_dialogs;
use crate::data_sql::{self, SharedSqlContext};
use crate::data_ui;
use crate::sql_run::{self, SqlTab, TxState};
use crate::state;
use crate::views::ViewEvent;

actions!(console_view, [StopRunning, FocusComposer, ClearThread]);

pub(crate) const CONTEXT: &str = "ConsoleView";

struct KeysBound;
impl Global for KeysBound {}

fn ensure_keys(cx: &mut App) {
    if cx.has_global::<KeysBound>() {
        return;
    }
    cx.set_global(KeysBound);
    cx.bind_keys([
        KeyBinding::new("cmd-.", StopRunning, Some(CONTEXT)),
        KeyBinding::new("cmd-l", FocusComposer, Some(CONTEXT)),
        KeyBinding::new("cmd-k", ClearThread, Some(CONTEXT)),
    ]);
}

pub(crate) enum Running {
    Sql { block: BlockId, query_id: String },
    Ai { block: BlockId, request_id: String },
}

pub(crate) const SLASH: [(&str, &str); 8] = [
    ("/explain", "Explain the last SQL (or the SQL after the command)"),
    ("/fix", "Fix the last failed query"),
    ("/format", "Format the last SQL in a terminal"),
    ("/convert", "Convert SQL from another dialect: /convert mysql …"),
    ("/history", "Open a past query in a terminal"),
    ("/save", "Save the last SQL as a saved query: /save name"),
    ("/clear", "Clear this thread"),
    ("/help", "Show what the chat can do"),
];

/// Claude models offered in the composer ("" = Claude's own default).
pub(crate) const MODELS: [&str; 4] = ["", "haiku", "sonnet", "opus"];

/// Whether a saved model name is a Claude model we can pass on.
fn model_ok(m: &str) -> bool {
    MODELS.contains(&m) || m.starts_with("claude-")
}

pub struct ConsoleView {
    pub(crate) thread_id: String,
    pub(crate) conn_id: String,
    pub(crate) schema: String,
    pub(crate) focus: FocusHandle,
    pub(crate) driver: Driver,
    pub(crate) conn_name: String,
    pub(crate) color: ConnColor,
    pub(crate) read_only: bool,
    pub(crate) project_id: String,
    pub(crate) title: SharedString,
    pub(crate) titled: bool,
    pub(crate) blocks: Vec<Block>,
    next_id: BlockId,
    pub(crate) list: ListState,
    pub(crate) composer: Entity<EditorState>,
    pub(crate) sql_ctx: SharedSqlContext,
    pub(crate) composer_lines: usize,
    entries: Vec<String>,
    recall: Option<usize>,
    pub(crate) provider: AiProvider,
    pub(crate) model: String,
    /// Thinking effort for `claude --effort` ("" = default).
    pub(crate) effort: String,
    pub(crate) schemas: Vec<String>,
    pub(crate) running: Option<Running>,
    pub(crate) status: Option<SharedString>,
    /// The thread's session is inside a transaction (from the last run's results).
    pub(crate) tx: TxState,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ViewEvent> for ConsoleView {}

impl Focusable for ConsoleView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.read(cx).focus_handle(cx)
    }
}

impl ConsoleView {
    /// A thread persisted under `tab_id` (ui_state `rs:thread:<conn>:<tab_id>`): restores its
    /// blocks when one was saved, else starts a fresh thread with that id.
    pub fn with_id(tab_id: String, conn_id: String, schema: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let thread_id = tab_id;
        ensure_keys(cx);
        // prose composer: only `@table` mentions complete
        let sql_ctx = data_sql::new_context(Driver::Postgres, false, true);
        let composer = cx.new(|cx| {
            let mut st = EditorState::new(window, cx)
                .language("sql")
                .line_number(false)
                .folding(false)
                .soft_wrap(true)
                .indent_guides(false)
                .searchable(false)
                .submit_on_enter(true)
                .active_line_only_when_focused(true)
                .placeholder("Ask anything…   @ mentions a table · / for commands");
            st.lsp_mut().completion_provider = Some(std::rc::Rc::new(data_sql::SqlCompletion { ctx: sql_ctx.clone() }));
            st.set_highlighter("text", cx);
            st
        });
        let subs = vec![cx.subscribe_in(&composer, window, Self::on_composer_event), sql_run::watch_session(thread_id.clone(), cx)];
        let provider = AiProvider::Claude;
        let model = data_ai::default_model(provider, cx);
        let list = ListState::new(0, ListAlignment::Top, px(1200.));
        list.set_follow_mode(FollowMode::Tail);
        let mut this = ConsoleView {
            thread_id,
            conn_id,
            schema,
            focus: cx.focus_handle(),
            driver: Driver::Postgres,
            conn_name: String::new(),
            color: ConnColor::None,
            read_only: false,
            project_id: String::new(),
            title: "Chat".into(),
            titled: false,
            blocks: Vec::new(),
            next_id: 1,
            list,
            composer,
            sql_ctx,
            composer_lines: 1,
            entries: Vec::new(),
            recall: None,
            provider,
            model,
            effort: state::settings(cx).ai_effort.clone(),
            schemas: Vec::new(),
            running: None,
            status: None,
            tx: TxState::default(),
            _subs: subs,
        };
        this.init(window, cx);
        this
    }

    fn init(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let conn = self.conn_id.clone();
        let key = thread_key(&self.conn_id, &self.thread_id);
        data_sql::load_index(&self.sql_ctx, self.conn_id.clone(), self.schema.clone(), cx);
        let task = state::run(cx, move |core| {
            let cfg = core.get_connection(&conn).ok();
            let driver = core.driver_of(&conn).unwrap_or_default();
            let doc: Option<ThreadDoc> = data_ui::load_ui_json(core, &key);
            let schemas: Vec<String> = core.schemas(&conn).map(|v| v.into_iter().filter(|s| !s.is_system).map(|s| s.name).collect()).unwrap_or_default();
            (cfg, driver, doc, schemas)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (cfg, driver, doc, schemas) = task.await;
            this.update(cx, |this, cx| {
                if let Some(cfg) = cfg {
                    this.conn_name = cfg.name;
                    this.color = cfg.color;
                    this.read_only = cfg.read_only;
                    this.project_id = cfg.project_id;
                }
                this.driver = driver;
                this.sql_ctx.borrow_mut().driver = driver;
                this.schemas = schemas;
                if let Some(doc) = doc {
                    this.restore_doc(doc);
                }
                cx.emit(ViewEvent::TitleChanged);
                cx.notify();
            })
            .ok();
            // Dev-only: preload a thread / run SQL for offscreen screenshots.
            #[cfg(debug_assertions)]
            this.update_in(cx, |this, window, cx| {
                if let Some(doc) = std::env::var("DBVIEWER_DEBUG_THREAD").ok().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str::<ThreadDoc>(&s).ok()) {
                    this.restore_doc(doc);
                }
                if let Ok(sql) = std::env::var("DBVIEWER_DEBUG_CONSOLE_RUN") {
                    this.run_sql(sql, Origin::User, window, cx);
                }
            })
            .ok();
            #[cfg(debug_assertions)]
            {
                // Sends each entry through the composer like a user would (entries split by ";;").
                if let Ok(all) = std::env::var("DBVIEWER_DEBUG_SEND") {
                    for entry in all.split(";;").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                        loop {
                            let busy = this.update(cx, |this, _| this.running.is_some()).unwrap_or(false);
                            if !busy {
                                break;
                            }
                            cx.background_executor().timer(std::time::Duration::from_millis(50)).await;
                        }
                        this.update_in(cx, |this, window, cx| {
                            this.composer.update(cx, |s, cx| s.set_value(entry.clone(), window, cx));
                            this.update_composer(cx);
                            this.send(window, cx);
                        })
                        .ok();
                        cx.background_executor().timer(std::time::Duration::from_millis(100)).await;
                    }
                }
                if std::env::var("DBVIEWER_DEBUG_OPEN_RESULT").is_ok() {
                    cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
                    this.update(cx, |this, cx| {
                        if let Some(id) = this.blocks.iter().rev().find(|b| matches!(&b.kind, BlockKind::Sql(s) if !s.results.is_empty())).map(|b| b.id) {
                            this.open_result(id, 0, cx);
                        }
                    })
                    .ok();
                }
                // Find / sort in the last inline result grid.
                if std::env::var("DBVIEWER_DEBUG_GRID_FIND").is_ok() || std::env::var("DBVIEWER_DEBUG_GRID_SORT").is_ok() {
                    cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
                    this.update_in(cx, |this, window, cx| {
                        let grid = this.blocks.iter().rev().find_map(|b| match &b.kind {
                            BlockKind::Sql(s) => s.results.iter().rev().find_map(|r| r.grid.clone()),
                            _ => None,
                        });
                        if let Some(g) = grid {
                            g.update(cx, |g, cx| {
                                if let Some(col) = std::env::var("DBVIEWER_DEBUG_GRID_SORT").ok().and_then(|v| v.parse::<usize>().ok()) {
                                    g.toggle_client_sort(col, cx);
                                    g.toggle_client_sort(col, cx);
                                }
                                if let Ok(term) = std::env::var("DBVIEWER_DEBUG_GRID_FIND") {
                                    g.find_text(term, window, cx);
                                }
                            });
                        }
                    })
                    .ok();
                }
                // Types into the focused composer key by key (the real input path).
                if let Ok(text) = std::env::var("DBVIEWER_DEBUG_TYPE") {
                    cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
                    this.update_in(cx, |this, window, cx| this.composer.update(cx, |s, cx| s.focus(window, cx))).ok();
                    cx.background_executor().timer(std::time::Duration::from_millis(100)).await;
                    // DBVIEWER_DEBUG_KEYS=1: the text is space-separated keystrokes ("cmd-enter").
                    let keys: Vec<String> = if std::env::var("DBVIEWER_DEBUG_KEYS").is_ok() {
                        text.split_whitespace().map(|s| s.to_string()).collect()
                    } else {
                        text.chars().map(|ch| if ch == ' ' { "space".to_string() } else { ch.to_string() }).collect()
                    };
                    for key in keys {
                        if key == "wait" {
                            cx.background_executor().timer(std::time::Duration::from_millis(600)).await;
                            continue;
                        }
                        if let Ok(ks) = gpui::Keystroke::parse(Box::leak(key.into_boxed_str())) {
                            cx.update(|window, cx| {
                                window.dispatch_keystroke(ks, cx);
                            })
                            .ok();
                        }
                        cx.background_executor().timer(std::time::Duration::from_millis(30)).await;
                    }
                }
                if let Ok(text) = std::env::var("DBVIEWER_DEBUG_COMPOSER") {
                    cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
                    this.update_in(cx, |this, window, cx| {
                        this.composer.update(cx, |s, cx| s.set_value(text.clone(), window, cx));
                        this.update_composer(cx);
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    fn restore_doc(&mut self, doc: ThreadDoc) {
        if !doc.title.is_empty() {
            self.title = doc.title.into();
            self.titled = true;
        }
        // Claude is the only provider: threads saved with another one keep only a Claude model.
        if doc.provider.is_some() {
            self.model = if doc.provider == Some(AiProvider::Claude) && model_ok(&doc.model) { doc.model } else { String::new() };
        }
        self.provider = AiProvider::Claude;
        if dbviewer_core::Settings::EFFORTS.contains(&doc.effort.as_str()) && !doc.effort.is_empty() {
            self.effort = doc.effort;
        }
        if !doc.schema.is_empty() {
            self.schema = doc.schema;
        }
        let mut blocks: Vec<Block> = Vec::new();
        for b in doc.blocks {
            // Threads saved before the merged AI card: the AI card was followed by a separate
            // "AI query" block with its run. Fold that run back into the card.
            if let SavedBlock::Sql { sql, origin: Origin::Ai, summary, error } = &b {
                if let Some(BlockKind::Ai(a)) = blocks.last_mut().map(|x| &mut x.kind) {
                    if a.run.is_none() && a.sql.trim() == sql.trim() {
                        a.run = Some(SqlRun {
                            state: if error.is_empty() { RunState::Done } else { RunState::Error },
                            results: Vec::new(),
                            error: error.clone(),
                            saved_summary: summary.clone(),
                        });
                        continue;
                    }
                }
            }
            let id = self.next_id;
            self.next_id += 1;
            blocks.push(restore_block(id, b));
        }
        // ↑ recalls the thread's earlier prompts, oldest first
        let prompts = blocks.iter().filter_map(|b| match &b.kind {
            BlockKind::Prompt(t) => Some(t.clone()),
            _ => None,
        });
        let mut entries: Vec<String> = prompts.collect();
        entries.append(&mut self.entries);
        self.entries = entries;
        // blocks sent while the saved thread was loading stay (after it); their runs still
        // find them by id (restored ids are new, above theirs)
        blocks.append(&mut self.blocks);
        self.blocks = blocks;
        self.list.reset(self.blocks.len());
        self.list.set_follow_mode(FollowMode::Tail);
    }

    #[allow(dead_code)]
    pub fn conn_id(&self) -> &str {
        &self.conn_id
    }

    /// The id under which this thread is persisted (pass to `ConsoleView::with_id`).
    #[allow(dead_code)]
    pub fn tab_id(&self) -> &str {
        &self.thread_id
    }

    #[allow(dead_code)]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    pub fn is_dirty(&self) -> bool {
        false
    }

    pub fn status_text(&self) -> Option<SharedString> {
        match &self.running {
            Some(Running::Sql { .. }) => return Some("Running query…".into()),
            Some(Running::Ai { .. }) => return Some("Asking Claude…".into()),
            None => {}
        }
        self.status.clone()
    }

    // ---- blocks --------------------------------------------------------------------------

    fn push(&mut self, kind: BlockKind) -> BlockId {
        let id = self.next_id;
        self.next_id += 1;
        let n = self.blocks.len();
        self.blocks.push(Block { id, kind });
        self.list.splice(n..n, 1);
        self.list.set_follow_mode(FollowMode::Tail);
        id
    }

    pub(crate) fn index_of(&self, id: BlockId) -> Option<usize> {
        self.blocks.iter().position(|b| b.id == id)
    }

    pub(crate) fn changed(&mut self, id: BlockId, cx: &mut Context<Self>) {
        if let Some(ix) = self.index_of(id) {
            self.list.remeasure_items(ix..ix + 1);
        }
        cx.notify();
    }

    fn ai_mut(&mut self, id: BlockId) -> Option<&mut AiBlock> {
        self.blocks.iter_mut().find(|b| b.id == id).and_then(|b| match &mut b.kind {
            BlockKind::Ai(a) => Some(a),
            _ => None,
        })
    }

    fn sql_mut(&mut self, id: BlockId) -> Option<&mut SqlBlock> {
        self.blocks.iter_mut().find(|b| b.id == id).and_then(|b| match &mut b.kind {
            BlockKind::Sql(s) => Some(s),
            _ => None,
        })
    }

    fn note(&mut self, text: impl Into<String>, error: bool, cx: &mut Context<Self>) {
        self.push(BlockKind::Note { text: text.into(), error });
        cx.notify();
    }

    pub(crate) fn save_thread(&self, cx: &mut Context<Self>) {
        let doc = ThreadDoc {
            id: self.thread_id.clone(),
            title: if self.titled { self.title.to_string() } else { String::new() },
            conn_id: self.conn_id.clone(),
            schema: self.schema.clone(),
            provider: Some(self.provider),
            model: self.model.clone(),
            effort: self.effort.clone(),
            blocks: self.blocks.iter().filter_map(save_block).collect(),
            updated_at: unix_secs_string(),
        };
        data_ui::save_ui_json(cx, thread_key(&self.conn_id, &self.thread_id), &doc);
    }

    fn set_title(&mut self, title: SharedString, cx: &mut Context<Self>) {
        if title.trim().is_empty() {
            return;
        }
        self.title = title;
        self.titled = true;
        cx.emit(ViewEvent::TitleChanged);
        self.save_thread(cx);
    }

    /// Titles the thread from its first prompt: the first words right away, then a short name
    /// from Claude (`settings.ai_name_model`, skipped when "off"). The AI name only replaces the
    /// first-words title, never a title that changed in the meantime.
    fn auto_title(&mut self, prompt: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.titled {
            return;
        }
        let first_words = title_from(prompt);
        self.set_title(first_words.clone(), cx);
        let name_model = state::settings(cx).ai_name_model.trim().to_string();
        if name_model == dbviewer_core::Settings::NAME_OFF {
            return;
        }
        let req = AiRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            conn_id: self.conn_id.clone(),
            schema: self.schema.clone(),
            provider: AiProvider::Claude,
            model: name_model,
            task: AiTask::Name,
            prompt: prompt.to_string(),
            ..Default::default()
        };
        let task = state::run(cx, move |core| core.ai_run(&req, &mut |_| {}));
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(ans) = task.await {
                let t = ans.text.trim().trim_matches(['"', '\'', '.']).lines().next().unwrap_or("").trim().to_string();
                if !t.is_empty() && t.chars().count() < 60 {
                    this.update(cx, |this, cx| {
                        if this.title == first_words {
                            this.set_title(t.into(), cx);
                        }
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    // ---- composer ------------------------------------------------------------------------

    fn on_composer_event(&mut self, _: &Entity<EditorState>, ev: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            InputEvent::Change => {
                self.update_composer(cx);
                cx.notify();
            }
            InputEvent::PressEnter { secondary, .. } => {
                if *secondary && self.composer_text(cx).trim().is_empty() {
                    self.run_latest_ai(window, cx);
                } else {
                    self.send(window, cx);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn composer_text(&self, cx: &App) -> String {
        self.composer.read(cx).value().to_string()
    }

    fn update_composer(&mut self, cx: &mut Context<Self>) {
        self.composer_lines = self.composer_text(cx).split('\n').count().clamp(1, 14);
    }

    pub(crate) fn set_composer(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |s, cx| {
            s.set_value(text, window, cx);
            s.focus(window, cx);
        });
        self.update_composer(cx);
        cx.notify();
    }

    /// ↑ / ↓ on the composer: recall earlier entries while the composer is empty or shows one.
    pub(crate) fn recall(&mut self, up: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let text = self.composer_text(cx);
        let showing_recalled = self.recall.and_then(|i| self.entries.get(i)).is_some_and(|e| *e == text);
        if !text.is_empty() && !showing_recalled {
            return false;
        }
        if self.entries.is_empty() {
            return false;
        }
        let next = match (self.recall.filter(|_| showing_recalled), up) {
            (None, true) => Some(self.entries.len() - 1),
            (None, false) => return false,
            (Some(i), true) => Some(i.saturating_sub(1)),
            (Some(i), false) if i + 1 < self.entries.len() => Some(i + 1),
            (Some(_), false) => None,
        };
        self.recall = next;
        let value = next.map(|i| self.entries[i].clone()).unwrap_or_default();
        self.composer.update(cx, |s, cx| {
            s.set_value(value.clone(), window, cx);
            let len = value.len();
            s.set_selected_range(len..len, cx);
        });
        self.update_composer(cx);
        cx.notify();
        true
    }

    pub(crate) fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer_text(cx);
        let text = text.trim().to_string();
        if text.is_empty() || self.running.is_some() {
            return;
        }
        self.entries.retain(|e| *e != text);
        self.entries.push(text.clone());
        self.recall = None;
        self.composer.update(cx, |s, cx| s.set_value("", window, cx));
        self.update_composer(cx);
        if text.starts_with('/') {
            self.slash(&text, window, cx);
        } else {
            self.ask(text, window, cx);
        }
        cx.notify();
    }

    fn last_sql(&self) -> Option<String> {
        self.blocks.iter().rev().find_map(|b| match &b.kind {
            BlockKind::Sql(s) if !s.explain => Some(s.sql.clone()),
            BlockKind::Ai(a) if !a.sql.is_empty() => Some(a.sql.clone()),
            _ => None,
        })
    }

    fn slash(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (cmd, rest) = text.split_once(char::is_whitespace).map(|(c, r)| (c, r.trim())).unwrap_or((text, ""));
        match cmd {
            "/explain" => {
                let sql = if rest.is_empty() { self.last_sql() } else { Some(rest.to_string()) };
                match sql {
                    Some(sql) => self.start_ai(AiTask::Explain, "Explain this query".into(), sql, String::new(), String::new(), window, cx),
                    None => self.note("Nothing to explain yet: run a query first, or write /explain SELECT …", true, cx),
                }
            }
            "/fix" => {
                let failed = self.blocks.iter().rev().find_map(|b| match &b.kind {
                    BlockKind::Sql(s) if s.state == RunState::Error => Some(b.id),
                    _ => None,
                });
                match failed {
                    Some(id) => self.fix(id, window, cx),
                    None => self.note("No failed query in this thread.", false, cx),
                }
            }
            "/format" => {
                let sql = if rest.is_empty() { self.last_sql() } else { Some(rest.to_string()) };
                match sql {
                    Some(sql) => self.open_in_terminal(sqltext::format_sql(&sql), cx),
                    None => self.note("No SQL to format yet.", true, cx),
                }
            }
            "/convert" => {
                let (dialect, sql) = rest.split_once(char::is_whitespace).map(|(d, s)| (d.to_string(), s.trim().to_string())).unwrap_or((rest.to_string(), String::new()));
                let sql = if sql.is_empty() { self.last_sql().unwrap_or_default() } else { sql };
                if sql.is_empty() {
                    self.note("Usage: /convert <dialect> <sql>", true, cx);
                } else {
                    let prompt = format!("Convert from {} to {}", if dialect.is_empty() { "another dialect" } else { &dialect }, self.driver.label());
                    self.start_ai(AiTask::Convert, prompt, sql, String::new(), dialect, window, cx);
                }
            }
            "/history" => self.open_history(window, cx),
            "/save" => self.save_query(rest.to_string(), cx),
            "/clear" => self.clear(cx),
            "/help" | "/?" => {
                let mut s = String::from("**Ask in plain words** and the AI writes and runs the SQL. To write SQL yourself, open a terminal (⌘T).\n\n");
                s.push_str("- `@table` pins a table into the AI's context\n- ↑ recalls earlier questions · ⌘. stops · ⇧↵ new line\n\n");
                for (c, d) in SLASH {
                    s.push_str(&format!("- `{c}` — {d}\n"));
                }
                self.note(s, false, cx);
            }
            _ => self.note(format!("Unknown command {cmd}. Try /help."), true, cx),
        }
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.stop(cx);
        self.blocks.clear();
        self.list.reset(0);
        self.status = None;
        self.save_thread(cx);
        cx.notify();
    }

    fn save_query(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(sql) = self.last_sql() else {
            self.note("Nothing to save yet.", true, cx);
            return;
        };
        let name = if name.is_empty() { self.title.to_string() } else { name };
        let q = SavedQuery { project_id: self.project_id.clone(), conn_id: self.conn_id.clone(), name: name.clone(), sql, ..Default::default() };
        let task = state::run(cx, move |core| core.save_query(q));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| match res {
                Ok(_) => this.note(format!("Saved query **{name}**."), false, cx),
                Err(e) => this.note(format!("Could not save: {e}"), true, cx),
            })
            .ok();
        })
        .detach();
    }

    /// A picked query opens in a terminal: the chat composer only talks to the AI.
    fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        sql_run::open_history(self.conn_id.clone(), window, cx, move |sql, _, cx| {
            weak.update(cx, |this, cx| this.open_in_terminal(sql, cx)).ok();
        });
    }

    pub(crate) fn open_in_terminal(&mut self, sql: String, cx: &mut Context<Self>) {
        cx.emit(ViewEvent::OpenTerminal { conn_id: self.conn_id.clone(), schema: self.schema.clone(), sql: Some(sql) });
    }

    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        match self.running.take() {
            Some(Running::Sql { query_id, .. }) => {
                state::run(cx, move |core| core.cancel_query(&query_id)).detach();
            }
            Some(Running::Ai { request_id, block }) => {
                state::run(cx, move |core| core.cancel_ai(&request_id)).detach();
                // dropping the task means ai_finished never runs for this card: finish it here
                if let Some(a) = self.ai_mut(block) {
                    a.state = RunState::Canceled;
                    a._task = None;
                    a.duration_ms = a.started.map(|t| t.elapsed().as_millis() as i64).unwrap_or(0);
                }
                self.changed(block, cx);
                self.save_thread(cx);
            }
            None => {}
        }
        cx.notify();
    }

    // ---- SQL -----------------------------------------------------------------------------

    /// Runs SQL in a new block (confirming risky writes first). Returns nothing: the block is
    /// pushed when the run starts.
    pub(crate) fn run_sql(&mut self, sql: String, origin: Origin, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(msg) = sql_run::risk_message(self.driver, self.color, &self.conn_name, &sql) {
            let weak = cx.entity().downgrade();
            let sql2 = sql.clone();
            data_dialogs::confirm_sql("Run this statement?", msg, sql, true, window, cx, move |window, cx| {
                let sql = sql2.clone();
                weak.update(cx, |this, cx| this.do_run_sql(sql, origin, false, window, cx)).ok();
            });
            return;
        }
        self.do_run_sql(sql, origin, false, window, cx);
    }

    pub(crate) fn run_explain(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.do_run_sql(sql, Origin::User, true, window, cx);
    }

    fn do_run_sql(&mut self, sql: String, origin: Origin, explain: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let query_id = uuid::Uuid::new_v4().to_string();
        let id = self.push(BlockKind::Sql(SqlBlock {
            sql: sql.clone(),
            origin,
            explain,
            state: RunState::Running,
            query_id: query_id.clone(),
            started: Some(Instant::now()),
            results: Vec::new(),
            error: String::new(),
            saved_summary: String::new(),
            collapsed: false,
        }));
        self.running = Some(Running::Sql { block: id, query_id: query_id.clone() });
        // persisted right away (as "Interrupted") so quitting mid-run keeps the statement
        self.save_thread(cx);
        let req = QueryRequest {
            conn_id: self.conn_id.clone(),
            query_id,
            sql: sql.clone(),
            schema: self.schema.clone(),
            max_rows: 1000,
            session_id: self.thread_id.clone(),
        };
        let ddl = sql_run::is_ddl(self.driver, &sql);
        let task = state::run(cx, move |core| if explain { core.explain(&req).map(|r| vec![r]) } else { core.run_query(&req) });
        cx.emit(ViewEvent::TitleChanged);
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, window, cx| this.sql_finished(id, res, ddl, window, cx)).ok();
        })
        .detach();
        cx.notify();
    }

    fn sql_finished(&mut self, id: BlockId, res: dbviewer_core::Result<Vec<QueryResult>>, ddl: bool, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(&self.running, Some(Running::Sql { block, .. }) if *block == id) {
            self.running = None;
        }
        // EXPLAIN does not report the session's transaction state
        let explain = self.sql_mut(id).is_some_and(|s| s.explain);
        if let Ok(results) = &res
            && !explain
        {
            sql_run::set_tx_open(self, results.last().is_some_and(|r| r.in_transaction), cx);
        }
        let (state, error, results) = match res {
            Ok(results) => {
                let failed = results.iter().find(|r| !r.error.is_empty()).map(|r| r.error.clone());
                (if failed.is_some() { RunState::Error } else { RunState::Done }, failed.unwrap_or_default(), results)
            }
            Err(e) if e.code == ErrorCode::Canceled => (RunState::Canceled, "Canceled".to_string(), Vec::new()),
            Err(e) => (RunState::Error, e.message, Vec::new()),
        };
        let entries = sql_run::make_entries(results, &self.conn_id, self.driver, true, window, cx);
        let is_ai = matches!(self.blocks.iter().find(|b| b.id == id).map(|b| &b.kind), Some(BlockKind::Ai(_)));
        if is_ai {
            if let Some(a) = self.ai_mut(id) {
                a.run = Some(SqlRun { state, results: entries, error: error.clone(), saved_summary: String::new() });
            }
        } else if let Some(s) = self.sql_mut(id) {
            s.state = state;
            s.error = error;
            s.results = entries;
        }
        self.status = self.results_of(id).and_then(|r| r.last()).map(|r| result_summary(&r.result).into());
        if ddl {
            data_sql::load_index(&self.sql_ctx, self.conn_id.clone(), self.schema.clone(), cx);
            cx.emit(ViewEvent::SchemaChanged { conn_id: self.conn_id.clone(), schema: self.schema.clone() });
        }
        self.changed(id, cx);
        cx.emit(ViewEvent::TitleChanged);
        self.save_thread(cx);
    }

    /// The live results of a SQL block or an AI card.
    pub(crate) fn results_of(&self, id: BlockId) -> Option<&Vec<ResultEntry>> {
        self.blocks.iter().find(|b| b.id == id).and_then(|b| match &b.kind {
            BlockKind::Sql(s) => Some(&s.results),
            BlockKind::Ai(a) => a.run.as_ref().map(|r| &r.results),
            _ => None,
        })
    }

    /// Runs an AI card's SQL inside the card (replacing an earlier run).
    fn run_in_ai(&mut self, ai: BlockId, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let Some(sql) = self.ai_mut(ai).map(|a| a.sql.clone()).filter(|s| !s.is_empty()) else { return };
        let query_id = uuid::Uuid::new_v4().to_string();
        if let Some(a) = self.ai_mut(ai) {
            // Run again: keep the old rows (dimmed) until the new ones replace them in place.
            match a.run.as_mut() {
                Some(r) => {
                    r.state = RunState::Running;
                    r.error.clear();
                }
                None => a.run = Some(SqlRun { state: RunState::Running, results: Vec::new(), error: String::new(), saved_summary: String::new() }),
            }
            a.summary = None;
        }
        self.running = Some(Running::Sql { block: ai, query_id: query_id.clone() });
        let req = QueryRequest { conn_id: self.conn_id.clone(), query_id, sql: sql.clone(), schema: self.schema.clone(), max_rows: 1000, session_id: self.thread_id.clone() };
        let ddl = sql_run::is_ddl(self.driver, &sql);
        let task = state::call(cx, move |core| core.run_query(&req));
        cx.emit(ViewEvent::TitleChanged);
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, window, cx| this.sql_finished(ai, res, ddl, window, cx)).ok();
        })
        .detach();
        self.changed(ai, cx);
    }

    /// ⌘↵ on an empty composer: run the AI query just proposed. Only the thread's last block
    /// counts, written in this session and not run yet: a held or repeated ⌘↵ never reaches an
    /// older card or one restored from disk. A query that writes is always confirmed.
    fn run_latest_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let Some(b) = self.blocks.last() else { return };
        let BlockKind::Ai(a) = &b.kind else { return };
        if a.sql.is_empty() || a.run.is_some() || a.restored || a.state != RunState::Done {
            return;
        }
        let (id, sql) = (b.id, a.sql.clone());
        if !sqltext::reads_only(self.driver, &sql) {
            let msg = sql_run::risk_message(self.driver, self.color, &self.conn_name, &sql).unwrap_or_else(|| "This query changes data (or is not a plain read). Run it?".into());
            let weak = cx.entity().downgrade();
            data_dialogs::confirm_sql("Run this statement?", msg, sql, true, window, cx, move |window, cx| {
                weak.update(cx, |this, cx| this.run_in_ai(id, window, cx)).ok();
            });
            return;
        }
        self.run_in_ai(id, window, cx);
    }

    // ---- AI ------------------------------------------------------------------------------

    fn ask(&mut self, prompt: String, window: &mut Window, cx: &mut Context<Self>) {
        if !state::settings(cx).ai_enabled {
            self.push(BlockKind::Prompt(prompt));
            self.note("AI is off in Settings. To run SQL, open a terminal (⌘T).", true, cx);
            return;
        }
        // push first: the title save (and start_ai's) then already holds the prompt
        self.push(BlockKind::Prompt(prompt.clone()));
        self.auto_title(&prompt, window, cx);
        self.start_ai(AiTask::Ask, prompt, String::new(), String::new(), String::new(), window, cx);
    }

    pub(crate) fn fix(&mut self, sql_block: BlockId, window: &mut Window, cx: &mut Context<Self>) {
        let Some((sql, error)) = self.blocks.iter().find(|b| b.id == sql_block).and_then(|b| match &b.kind {
            BlockKind::Sql(s) => Some((s.sql.clone(), s.error.clone())),
            BlockKind::Ai(a) => a.run.as_ref().filter(|r| !r.error.is_empty()).map(|r| (a.sql.clone(), r.error.clone())),
            _ => None,
        }) else {
            return;
        };
        let first = error.lines().next().unwrap_or("").to_string();
        self.start_ai(AiTask::Fix, format!("Fix: {first}"), sql, error, String::new(), window, cx);
    }

    /// Explain the plan of an EXPLAIN block.
    pub(crate) fn explain_plan(&mut self, sql_block: BlockId, window: &mut Window, cx: &mut Context<Self>) {
        let Some((sql, plan)) = self.blocks.iter().find(|b| b.id == sql_block).and_then(|b| match &b.kind {
            BlockKind::Sql(s) => Some((s.sql.clone(), s.results.last().map(|r| compact_result(&r.result, 200, 12_000)).unwrap_or_default())),
            _ => None,
        }) else {
            return;
        };
        self.start_ai(AiTask::Explain, "Explain this plan".into(), sql, String::new(), plan, window, cx);
    }

    /// "Summarize" on an AI card that ran: answers the question in one line from the rows.
    pub(crate) fn summarize(&mut self, ai: BlockId, window: &mut Window, cx: &mut Context<Self>) {
        let Some((prompt, sql, ctx)) = self.ai_mut(ai).and_then(|a| {
            let r = a.run.as_ref()?.results.iter().rev().find(|r| r.result.has_result_set && r.result.error.is_empty())?;
            Some((a.prompt.clone(), a.sql.clone(), compact_result(&r.result, 60, 8000)))
        }) else {
            return;
        };
        if !state::settings(cx).ai_enabled {
            self.note("AI features are turned off in Settings.", true, cx);
            return;
        }
        let req = AiRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            conn_id: self.conn_id.clone(),
            schema: self.schema.clone(),
            provider: AiProvider::Claude,
            model: self.model.clone(),
            effort: self.effort.clone(),
            task: AiTask::Summarize,
            prompt,
            sql,
            context: ctx,
            ..Default::default()
        };
        let task = data_ai::run_streaming(
            req,
            window,
            cx,
            move |this: &mut Self, ev, _, cx| {
                if let (Some(s), dbviewer_core::AiEvent::Text { delta }) = (this.ai_mut(ai).and_then(|a| a.summary.as_mut()), ev) {
                    s.text.push_str(&delta);
                }
                this.changed(ai, cx);
            },
            move |this: &mut Self, res, _, cx| {
                if let Some(s) = this.ai_mut(ai).and_then(|a| a.summary.as_mut()) {
                    s._task = None;
                    match res {
                        Ok(ans) => {
                            s.state = RunState::Done;
                            if !ans.text.trim().is_empty() {
                                s.text = ans.text.trim().to_string();
                            }
                        }
                        Err(e) => {
                            s.state = if e.code == ErrorCode::Canceled { RunState::Canceled } else { RunState::Error };
                            s.error = e.message;
                        }
                    }
                }
                this.changed(ai, cx);
                this.save_thread(cx);
            },
        );
        if let Some(a) = self.ai_mut(ai) {
            a.summary = Some(CardSummary { state: RunState::Running, text: String::new(), error: String::new(), _task: Some(task) });
        }
        self.changed(ai, cx);
    }

    pub(crate) fn toggle_sql_expanded(&mut self, id: BlockId, cx: &mut Context<Self>) {
        if let Some(a) = self.ai_mut(id) {
            a.sql_expanded = !a.sql_expanded;
        }
        self.changed(id, cx);
    }

    /// Starts an AI block for a task and streams it.
    pub(crate) fn start_ai(&mut self, task: AiTask, prompt: String, sql: String, error: String, context: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        if !state::settings(cx).ai_enabled {
            self.note("AI features are turned off in Settings.", true, cx);
            return;
        }
        let upto = self.blocks.len();
        let history = history(&self.blocks, upto.saturating_sub(if task == AiTask::Ask { 1 } else { 0 }));
        let block = AiBlock::new(task, prompt.clone(), self.model.clone());
        let request_id = block.request_id.clone();
        let id = self.push(BlockKind::Ai(block));
        let req = AiRequest {
            request_id: request_id.clone(),
            conn_id: self.conn_id.clone(),
            schema: self.schema.clone(),
            provider: self.provider,
            model: self.model.clone(),
            effort: self.effort.clone(),
            task,
            prompt: prompt.clone(),
            sql,
            error,
            context,
            tables: mentions(&prompt),
            history,
            allow_explore: true,
            ..Default::default()
        };
        self.running = Some(Running::Ai { block: id, request_id });
        cx.emit(ViewEvent::TitleChanged);
        let t = data_ai::run_streaming(
            req,
            window,
            cx,
            move |this: &mut Self, ev, _, cx| {
                if let Some(a) = this.ai_mut(id) {
                    a.apply_event(ev);
                }
                this.changed(id, cx);
            },
            move |this: &mut Self, res, window, cx| this.ai_finished(id, res, window, cx),
        );
        if let Some(a) = self.ai_mut(id) {
            a._task = Some(t);
        }
        // persisted right away (as "Interrupted") so quitting mid-answer keeps the question
        self.save_thread(cx);
        cx.notify();
    }

    fn ai_finished(&mut self, id: BlockId, res: dbviewer_core::Result<AiAnswer>, _window: &mut Window, cx: &mut Context<Self>) {
        if matches!(&self.running, Some(Running::Ai { block, .. }) if *block == id) {
            self.running = None;
        }
        if let Some(a) = self.ai_mut(id) {
            a.duration_ms = a.started.map(|t| t.elapsed().as_millis() as i64).unwrap_or(0);
            if a.state != RunState::Canceled {
                match res {
                    Ok(ans) => {
                        a.state = RunState::Done;
                        if !ans.text.trim().is_empty() {
                            a.text = ans.text;
                        }
                        a.sql = ans.sql.trim().to_string();
                        a.writes = ans.writes;
                        a.duration_ms = if ans.duration_ms > 0 { ans.duration_ms } else { a.duration_ms };
                        if !ans.tables_read.is_empty() && !a.activity.iter().any(|x| matches!(x, Activity::ReadTables(_))) {
                            a.activity.push(Activity::ReadTables(ans.tables_read));
                        }
                    }
                    Err(e) if e.code == ErrorCode::Canceled => a.state = RunState::Canceled,
                    Err(e) => {
                        a.state = RunState::Error;
                        a.error = e.message;
                    }
                }
            }
        }
        self.changed(id, cx);
        cx.emit(ViewEvent::TitleChanged);
        self.save_thread(cx);
    }

    /// After a "needs a password" error: asks for the password, connects, then runs the block
    /// again (`ai` = the AI card whose SQL failed, else the SQL text), with the usual confirmation.
    pub(crate) fn connect_and_retry(&mut self, ai: Option<BlockId>, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        sql_run::connect_and_retry(self.conn_id.clone(), window, cx, move |this, res, window, cx| match res {
            Ok(()) => match ai {
                Some(ai) => this.run_generated(ai, window, cx),
                None => this.run_sql(sql.clone(), Origin::User, window, cx),
            },
            Err(e) => this.note(e, true, cx),
        });
    }

    /// Runs the SQL of an AI card inside the card (Run button), confirming risky writes.
    pub(crate) fn run_generated(&mut self, ai: BlockId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sql) = self.ai_mut(ai).map(|a| a.sql.clone()).filter(|s| !s.is_empty()) else { return };
        if let Some(msg) = sql_run::risk_message(self.driver, self.color, &self.conn_name, &sql) {
            let weak = cx.entity().downgrade();
            data_dialogs::confirm_sql("Run this statement?", msg, sql, true, window, cx, move |window, cx| {
                weak.update(cx, |this, cx| this.run_in_ai(ai, window, cx)).ok();
            });
            return;
        }
        self.run_in_ai(ai, window, cx);
    }

    pub(crate) fn set_model(&mut self, model: String, cx: &mut Context<Self>) {
        self.provider = AiProvider::Claude;
        self.model = model;
        self.save_thread(cx);
        cx.notify();
    }

    /// Thinking effort for this thread; also the default for new chats.
    pub(crate) fn set_effort(&mut self, effort: String, cx: &mut Context<Self>) {
        self.effort = effort.clone();
        state::update_settings(cx, move |s| s.ai_effort = effort);
        self.save_thread(cx);
        cx.notify();
    }

    pub(crate) fn set_schema(&mut self, schema: String, cx: &mut Context<Self>) {
        if schema == self.schema {
            return;
        }
        self.schema = schema;
        data_sql::load_index(&self.sql_ctx, self.conn_id.clone(), self.schema.clone(), cx);
        self.save_thread(cx);
        cx.emit(ViewEvent::TitleChanged);
        cx.notify();
    }

    /// Result `ix` of a SQL block or AI card, with the statement that produced it.
    fn result_at(&self, block: BlockId, ix: usize) -> Option<(&ResultEntry, String)> {
        let b = self.blocks.iter().find(|b| b.id == block)?;
        let (results, sql) = match &b.kind {
            BlockKind::Sql(s) => (&s.results, &s.sql),
            BlockKind::Ai(a) => (&a.run.as_ref()?.results, &a.sql),
            _ => return None,
        };
        let r = results.get(ix)?;
        let stmt = if r.result.statement.trim().is_empty() { sql.clone() } else { r.result.statement.clone() };
        Some((r, stmt))
    }

    pub(crate) fn open_result(&mut self, block: BlockId, ix: usize, cx: &mut Context<Self>) {
        let Some(ev) = self.result_at(block, ix).map(|(r, sql)| sql_run::open_result_event(&self.conn_id, &self.schema, &r.result, sql)) else { return };
        cx.emit(ev);
    }

    pub(crate) fn export_result(&mut self, block: BlockId, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((r, sql)) = self.result_at(block, ix) {
            sql_run::export_result(&self.conn_id, &self.schema, sql, &r.result, window, cx);
        }
    }

    pub(crate) fn copy_result(&mut self, block: BlockId, ix: usize, format: dbviewer_core::copy::CopyFormat, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((r, _)) = self.result_at(block, ix) {
            sql_run::copy_result(&r.result, format, window, cx);
        }
    }

    pub(crate) fn toggle_activity(&mut self, id: BlockId, cx: &mut Context<Self>) {
        if let Some(a) = self.ai_mut(id) {
            a.expanded = !a.expanded;
        }
        self.changed(id, cx);
    }

    pub(crate) fn toggle_collapsed(&mut self, id: BlockId, cx: &mut Context<Self>) {
        if let Some(s) = self.sql_mut(id) {
            s.collapsed = !s.collapsed;
        }
        self.changed(id, cx);
    }

}

/// Seconds since the Unix epoch, as a string (`ThreadDoc.updated_at`).
fn unix_secs_string() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    secs.to_string()
}

impl SqlTab for ConsoleView {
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
        self.status = text;
        cx.emit(ViewEvent::TitleChanged);
    }
}

impl Render for ConsoleView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_console(window, cx)
    }
}
