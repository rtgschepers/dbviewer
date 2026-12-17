//! Table tab: filter bar (WHERE / ORDER BY with completion and "Ask AI"), column filters,
//! data grid, paging, staged edits with save preview, record panel, export, FK navigation
//! history, find in database. OWNER: data agent.
use std::collections::BTreeSet;

use dbviewer_core::{
    AiRequest, AiTask, ColumnFilter, ConnColor, Driver, FilterOp, PageRequest, QueryResult, TableRef, Value, sqltext,
};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
#[allow(unused_imports)]
use crate::theme::u;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex};
use serde::{Deserialize, Serialize};

use crate::data_dialogs;
use crate::data_sql::{self, SharedSqlContext};
use crate::data_ui::{self, DIcon};
use crate::grid::{DataGrid, GridEvent};
use crate::state;
use crate::views::ViewEvent;

actions!(table_view, [OpenFind, SaveChanges, Refresh, FindInDatabase, NavBack, NavForward, FocusFilter, AddRow, ToggleRecord, ExportData]);

const CONTEXT: &str = "TableView";

struct KeysBound;
impl Global for KeysBound {}

fn ensure_keys(cx: &mut App) {
    if cx.has_global::<KeysBound>() {
        return;
    }
    cx.set_global(KeysBound);
    cx.bind_keys([
        KeyBinding::new("cmd-s", SaveChanges, Some(CONTEXT)),
        KeyBinding::new("cmd-r", Refresh, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-f", FindInDatabase, Some(CONTEXT)),
        KeyBinding::new("cmd-[", NavBack, Some(CONTEXT)),
        KeyBinding::new("cmd-]", NavForward, Some(CONTEXT)),
        KeyBinding::new("cmd-f", OpenFind, Some(CONTEXT)),
        KeyBinding::new("cmd-l", FocusFilter, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-n", AddRow, Some(CONTEXT)),
        KeyBinding::new("cmd-i", ToggleRecord, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-e", ExportData, Some(CONTEXT)),
    ]);
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
struct SavedFilters {
    #[serde(rename = "where")]
    where_clause: String,
    order_by: String,
    filters: Vec<ColumnFilter>,
}

#[derive(Clone, Debug, PartialEq)]
struct NavState {
    table: TableRef,
    filters: SavedFilters,
}

const OPS: [(FilterOp, &str); 15] = [
    (FilterOp::Eq, "="),
    (FilterOp::Ne, "≠"),
    (FilterOp::Contains, "contains"),
    (FilterOp::NotContains, "not contains"),
    (FilterOp::StartsWith, "starts with"),
    (FilterOp::EndsWith, "ends with"),
    (FilterOp::Gt, ">"),
    (FilterOp::Gte, "≥"),
    (FilterOp::Lt, "<"),
    (FilterOp::Lte, "≤"),
    (FilterOp::IsNull, "is NULL"),
    (FilterOp::NotNull, "is not NULL"),
    (FilterOp::In, "in"),
    (FilterOp::NotIn, "not in"),
    (FilterOp::Between, "between"),
];

fn op_label(op: FilterOp) -> &'static str {
    OPS.iter().find(|(o, _)| *o == op).map(|(_, l)| *l).unwrap_or("=")
}

struct FilterPopover {
    col: String,
    anchor: Point<Pixels>,
    op: FilterOp,
    value: Entity<InputState>,
    value2: Entity<InputState>,
    _subs: Vec<Subscription>,
}

struct RecordField {
    col: usize,
    input: Entity<InputState>,
    _sub: Subscription,
}

struct RecordPanel {
    row: Option<usize>,
    json: bool,
    fields: Vec<RecordField>,
    json_view: Entity<EditorState>,
}

pub struct TableView {
    table: TableRef,
    focus: FocusHandle,
    driver: Driver,
    read_only: bool,
    color: ConnColor,
    has_pk: bool,
    ready: bool,
    grid: Entity<DataGrid>,
    sql_ctx: SharedSqlContext,
    where_input: Entity<EditorState>,
    order_input: Entity<EditorState>,
    filters: Vec<ColumnFilter>,
    applied: SavedFilters,
    page_size: u32,
    offset: i64,
    result: Option<QueryResult>,
    exact_total: Option<i64>,
    counting: bool,
    /// Bumped per Count click: only the latest count clears the spinner.
    count_gen: u64,
    loading: bool,
    error: Option<String>,
    load_task: Option<Task<()>>,
    history: Vec<NavState>,
    hist_ix: usize,
    popover: Option<FilterPopover>,
    record: Option<RecordPanel>,
    ai_busy: Option<String>,
    ai_error: Option<String>,
    where_prose: bool,
    pending_where: Option<(String, String)>,
    pending_nav: Option<SavedFilters>,
    pending_inputs: bool,
    pending_cols: Option<Vec<dbviewer_core::Column>>,
    meta_cols: Vec<dbviewer_core::Column>,
    dirty: bool,
    sel_text: Option<SharedString>,
    record_stale: bool,
    // read by the dev-build debug hooks only
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    debug_find: bool,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    debug_edit_done: bool,
    /// Bumped on every page load; stale async results (counts) are dropped.
    load_gen: u64,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ViewEvent> for TableView {}

impl Focusable for TableView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.grid.focus_handle(cx)
    }
}

impl TableView {
    pub fn new(table: TableRef, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(table, None, window, cx)
    }

    /// Opens a table with a WHERE clause applied (FK navigation from another tab).
    #[allow(dead_code)]
    pub fn new_filtered(table: TableRef, where_clause: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(table, Some((where_clause, String::new())), window, cx)
    }

    /// Opens a table with a WHERE and ORDER BY applied (a console query opened as a table).
    pub fn new_query(table: TableRef, where_clause: String, order_by: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(table, Some((where_clause, order_by)), window, cx)
    }

    fn build(table: TableRef, where_clause: Option<(String, String)>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        ensure_keys(cx);
        let grid = cx.new(DataGrid::new);
        let sql_ctx = data_sql::new_context(Driver::Postgres, true, false);
        sql_ctx.borrow_mut().focus_table = Some(table.table.clone());
        let where_input = data_sql::line_editor("e.g. status = 'open'  ·  or ask in plain words", &sql_ctx, window, cx);
        let order_input = data_sql::line_editor("column DESC", &sql_ctx, window, cx);
        let subs = vec![
            cx.subscribe_in(&grid, window, Self::on_grid_event),
            cx.subscribe_in(&where_input, window, |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.submit_where(window, cx),
                InputEvent::Change => this.update_prose(cx),
                _ => {}
            }),
            cx.subscribe_in(&order_input, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.apply_filters(true, window, cx);
                }
            }),
        ];
        let page_size = state::settings(cx).page_size.clamp(10, 10_000);
        let mut this = TableView {
            table: table.clone(),
            focus: cx.focus_handle(),
            driver: Driver::Postgres,
            read_only: false,
            color: ConnColor::None,
            has_pk: false,
            ready: false,
            grid,
            sql_ctx,
            where_input,
            order_input,
            filters: Vec::new(),
            applied: SavedFilters::default(),
            page_size,
            offset: 0,
            result: None,
            exact_total: None,
            counting: false,
            count_gen: 0,
            loading: true,
            error: None,
            load_task: None,
            history: Vec::new(),
            hist_ix: 0,
            popover: None,
            record: None,
            ai_busy: None,
            ai_error: None,
            where_prose: false,
            pending_where: where_clause,
            pending_nav: None,
            pending_inputs: false,
            pending_cols: None,
            meta_cols: Vec::new(),
            dirty: false,
            sel_text: None,
            record_stale: false,
            debug_find: false,
            debug_edit_done: false,
            load_gen: 0,
            _subs: subs,
        };
        let page = this.page_size as i64;
        this.grid.update(cx, |g, cx| {
            g.reserve_rows(page);
            g.set_loading(true, cx);
        });
        this.init_table(window, cx);
        this
    }

    fn filter_key(t: &TableRef) -> String {
        format!("rs:filters:{}:{}.{}", t.conn_id, t.schema, t.table)
    }

    /// Loads connection info, metadata and saved filters, then the first page.
    fn init_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let t = self.table.clone();
        let explicit_where = self.pending_where.take();
        self.ready = false;
        self.loading = true;
        let grid_key = format!("rs:colwidths:{}:{}.{}", t.conn_id, t.schema, t.table);
        self.grid.update(cx, |g, cx| g.set_width_key(grid_key, cx));
        data_sql::load_index(&self.sql_ctx, t.conn_id.clone(), t.schema.clone(), cx);
        self.sql_ctx.borrow_mut().focus_table = Some(t.table.clone());
        let task = state::run(cx, move |core| {
            let cfg = core.get_connection(&t.conn_id).ok();
            let driver = core.driver_of(&t.conn_id).unwrap_or_default();
            let saved: Option<SavedFilters> = data_ui::load_ui_json(core, &Self::filter_key(&t));
            let cols = core.columns(&t.conn_id, &t.schema, &t.table).unwrap_or_default();
            let st = core.table_structure(&t.conn_id, &t.schema, &t.table).ok();
            (cfg, driver, saved, cols, st)
        });
        self.load_task = Some(cx.spawn_in(window, async move |this, cx| {
            let (cfg, driver, saved, cols, st) = task.await;
            this.update_in(cx, |this, window, cx| {
                if let Some(cfg) = cfg {
                    this.read_only = cfg.read_only;
                    this.color = cfg.color;
                }
                this.driver = driver;
                this.sql_ctx.borrow_mut().driver = driver;
                this.has_pk = cols.iter().any(|c| c.pk);
                let mut saved = saved.unwrap_or_default();
                if let Some((w, o)) = explicit_where {
                    saved = SavedFilters { where_clause: w, order_by: o, ..Default::default() };
                }
                this.set_inputs(&saved, window, cx);
                this.filters = saved.filters.clone();
                this.applied = saved;
                let source = this.table.clone();
                this.grid.update(cx, |g, _| {
                    g.set_source(Some(source), driver);
                    if let Some(st) = st {
                        g.set_links(st.foreign_keys, st.referenced_by);
                    }
                });
                if this.result.is_none() && !cols.is_empty() {
                    // Real column headers right away (skeleton rows until the data arrives).
                    let gcols: Vec<crate::grid::GridColumn> = cols
                        .iter()
                        .map(|c| crate::grid::GridColumn {
                            name: c.name.clone(),
                            type_name: c.type_name.clone(),
                            kind: c.kind,
                            nullable: c.nullable,
                            pk: c.pk,
                            fk: c.fk.clone(),
                            has_default: c.default.is_some() || c.generated,
                            auto_increment: c.auto_increment,
                        })
                        .collect();
                    this.grid.update(cx, |g, cx| g.set_data(gcols, Vec::new(), false, cx));
                    this.refresh_record(cx);
                }
                this.pending_cols = Some(cols);
                this.ready = true;
                if this.history.is_empty() {
                    this.history.push(NavState { table: this.table.clone(), filters: this.applied.clone() });
                    this.hist_ix = 0;
                }
                this.load(false, cx);
            })
            .ok();
        }));
    }

    fn set_inputs(&mut self, f: &SavedFilters, window: &mut Window, cx: &mut Context<Self>) {
        let (w, o) = (f.where_clause.clone(), f.order_by.clone());
        self.where_input.update(cx, |s, cx| s.set_value(w, window, cx));
        self.order_input.update(cx, |s, cx| s.set_value(o, window, cx));
        self.update_prose(cx);
    }

    #[allow(dead_code)]
    pub fn table_ref(&self) -> &TableRef {
        &self.table
    }

    pub fn title(&self) -> SharedString {
        self.table.table.clone().into()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn status_text(&self) -> Option<SharedString> {
        if let Some(e) = &self.error {
            return Some(format!("Error: {}", e.lines().next().unwrap_or("")).into());
        }
        let r = self.result.as_ref()?;
        let mut parts = Vec::new();
        let n = r.rows.len() as i64;
        if n == 0 {
            parts.push("No rows".to_string());
        } else {
            let range = format!("{}–{}", data_ui::fmt_count(self.offset + 1), data_ui::fmt_count(self.offset + n));
            let total = self.total_label();
            parts.push(match total {
                Some(t) => format!("{range} of {t}"),
                None => range,
            });
        }
        parts.push(data_ui::fmt_ms(r.duration_ms));
        if let Some(sel) = &self.sel_text {
            parts.push(sel.to_string());
        }
        Some(parts.join(" · ").into())
    }

    /// Navigates this tab to a table + WHERE (FK navigation), keeping back/forward history.
    pub fn navigate(&mut self, table: TableRef, where_clause: String, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate_query(table, where_clause, String::new(), window, cx);
    }

    /// Like `navigate`, with an ORDER BY too ("" = none).
    pub fn navigate_query(&mut self, table: TableRef, where_clause: String, order_by: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty {
            window.push_notification("Save or discard your changes before navigating", cx);
            return;
        }
        self.record_history();
        let state = NavState { table, filters: SavedFilters { where_clause, order_by, ..Default::default() } };
        self.history.truncate(self.hist_ix + 1);
        self.history.push(state.clone());
        self.hist_ix = self.history.len() - 1;
        self.go_to(state, window, cx);
    }

    fn record_history(&mut self) {
        let cur = NavState { table: self.table.clone(), filters: self.applied.clone() };
        if let Some(slot) = self.history.get_mut(self.hist_ix) {
            *slot = cur;
        } else {
            self.history.push(cur);
            self.hist_ix = self.history.len() - 1;
        }
    }

    fn go_to(&mut self, state: NavState, window: &mut Window, cx: &mut Context<Self>) {
        self.popover = None;
        self.offset = 0;
        self.exact_total = None;
        if state.table != self.table {
            self.table = state.table.clone();
            self.pending_where = None;
            self.result = None;
            self.has_pk = false;
            // Re-init metadata for the new table, then apply the filters of the history entry.
            self.pending_nav = Some(state.filters.clone());
            self.init_table(window, cx);
            cx.emit(ViewEvent::TitleChanged);
        } else {
            self.set_inputs(&state.filters, window, cx);
            self.filters = state.filters.filters.clone();
            self.applied = state.filters;
            self.load(false, cx);
        }
        cx.notify();
    }

    fn nav_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.hist_ix == 0 || self.dirty {
            return;
        }
        self.record_history();
        self.hist_ix -= 1;
        let st = self.history[self.hist_ix].clone();
        self.go_to(st, window, cx);
    }

    fn nav_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.hist_ix + 1 >= self.history.len() || self.dirty {
            return;
        }
        self.record_history();
        self.hist_ix += 1;
        let st = self.history[self.hist_ix].clone();
        self.go_to(st, window, cx);
    }

    // ---- loading -------------------------------------------------------------------------

    fn page_request(&self) -> PageRequest {
        PageRequest {
            conn_id: self.table.conn_id.clone(),
            schema: self.table.schema.clone(),
            table: self.table.table.clone(),
            where_clause: self.applied.where_clause.trim().to_string(),
            order_by: self.applied.order_by.trim().to_string(),
            limit: self.page_size,
            offset: self.offset,
            column_filters: self.applied.filters.clone(),
            count_total: false,
        }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.load(true, cx);
    }

    fn load(&mut self, keep_view: bool, cx: &mut Context<Self>) {
        if !self.ready {
            return;
        }
        if let Some(f) = self.pending_nav.take() {
            // Filters of a history entry for a table that was just (re)initialized.
            self.filters = f.filters.clone();
            self.applied = f;
            self.pending_inputs = true;
        }
        let req = self.page_request();
        self.loading = true;
        self.error = None;
        self.load_gen += 1;
        let max_row = self.offset + self.page_size as i64;
        self.grid.update(cx, |g, cx| {
            g.reserve_rows(max_row);
            g.set_loading(true, cx);
        });
        cx.notify();
        #[cfg(debug_assertions)]
        let slow = std::env::var("DBVIEWER_DEBUG_SLOW_LOAD").ok().and_then(|v| v.parse::<u64>().ok());
        let task = state::call(cx, move |core| {
            #[cfg(debug_assertions)]
            if let Some(ms) = slow {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            core.fetch_page(&req)
        });
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                this.loading = false;
                this.grid.update(cx, |g, cx| g.set_loading(false, cx));
                match res {
                    Ok(r) => {
                        let editable = !this.read_only && (r.source.is_some() || this.has_pk);
                        let cols = this.pending_cols.take();
                        let offset = this.offset;
                        let filtered: BTreeSet<String> = this.applied.filters.iter().map(|f| f.column.clone()).collect();
                        let sort = parse_order(&this.applied.order_by);
                        let rows = r.rows.clone();
                        let columns = r.columns.clone();
                        let more = r.has_more || offset > 0;
                        // Result columns lack PK / FK / defaults: re-apply the table metadata on
                        // every load (refresh, paging, save), not only the first.
                        let meta = cols.clone().unwrap_or_else(|| this.meta_cols.clone());
                        this.grid.update(cx, |g, cx| {
                            g.set_row_offset(offset);
                            g.set_result(&columns, rows, keep_view, cx);
                            g.set_column_meta(&meta, cx);
                            g.set_editable(editable, cx);
                            g.set_more_rows(more, cx);
                            g.set_filtered_columns(filtered, cx);
                            g.set_sort_indicators(sort, cx);
                            g.set_empty_text("No rows");
                        });
                        if let Some(cols) = cols {
                            this.meta_cols = cols;
                        }
                        if r.total >= 0 {
                            this.exact_total = Some(r.total);
                        }
                        this.result = Some(r);
                    }
                    Err(e) => {
                        this.error = Some(e.message.clone());
                    }
                }
                this.refresh_record(cx);
                #[cfg(debug_assertions)]
                if std::env::var("DBVIEWER_DEBUG_FIND").is_ok() {
                    this.debug_find = true;
                }
                cx.emit(ViewEvent::TitleChanged);
                cx.notify();
            })
            .ok();
        }));
    }

    fn total_label(&self) -> Option<String> {
        if let Some(t) = self.exact_total {
            return Some(data_ui::fmt_count(t));
        }
        let r = self.result.as_ref()?;
        if r.total >= 0 {
            return Some(data_ui::fmt_count(r.total));
        }
        let no_filter = self.applied.where_clause.trim().is_empty() && self.applied.filters.is_empty();
        if no_filter && r.estimated_total >= 0 {
            return Some(format!("~{}", data_ui::fmt_count(r.estimated_total)));
        }
        if !r.has_more {
            return Some(data_ui::fmt_count(self.offset + r.rows.len() as i64));
        }
        None
    }

    fn count_rows(&mut self, cx: &mut Context<Self>) {
        let req = self.page_request();
        let load_gen = self.load_gen;
        self.count_gen += 1;
        let count_gen = self.count_gen;
        self.counting = true;
        cx.notify();
        let task = state::call(cx, move |core| core.count_rows(&req));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                if count_gen == this.count_gen {
                    this.counting = false;
                }
                if load_gen != this.load_gen {
                    return;
                }
                match res {
                    Ok(n) => this.exact_total = Some(n),
                    Err(e) => this.error = Some(e.message),
                }
                cx.emit(ViewEvent::TitleChanged);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_page(&mut self, offset: i64, cx: &mut Context<Self>) {
        if self.dirty {
            return;
        }
        self.offset = offset.max(0);
        self.load(false, cx);
    }

    // ---- filters -------------------------------------------------------------------------

    fn update_prose(&mut self, cx: &mut Context<Self>) {
        let text = self.where_input.read(cx).value().to_string();
        let cols: Vec<String> = self.grid.read(cx).columns().iter().map(|c| c.name.clone()).collect();
        let prose = state::settings(cx).ai_enabled && data_sql::where_is_prose(&text, &cols);
        if prose != self.where_prose {
            self.where_prose = prose;
            cx.notify();
        }
        if self.ai_error.is_some() {
            self.ai_error = None;
            cx.notify();
        }
    }

    fn submit_where(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.where_prose {
            self.ask_ai_filter(window, cx);
        } else {
            self.apply_filters(true, window, cx);
        }
    }

    /// Reads the inputs, persists them and reloads from the first page.
    fn apply_filters(&mut self, reset_page: bool, _window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty {
            return;
        }
        let f = SavedFilters {
            where_clause: self.where_input.read(cx).value().trim().to_string(),
            order_by: self.order_input.read(cx).value().trim().to_string(),
            filters: self.filters.clone(),
        };
        self.applied = f.clone();
        data_ui::save_ui_json(cx, Self::filter_key(&self.table), &f);
        self.record_history();
        if reset_page {
            self.offset = 0;
        }
        self.exact_total = None;
        self.load(false, cx);
    }

    fn ask_ai_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.where_input.read(cx).value().trim().to_string();
        if prompt.is_empty() || self.ai_busy.is_some() {
            return;
        }
        let provider = dbviewer_core::AiProvider::Claude;
        let id = uuid::Uuid::new_v4().to_string();
        let req = AiRequest {
            request_id: id.clone(),
            conn_id: self.table.conn_id.clone(),
            schema: self.table.schema.clone(),
            provider,
            model: crate::data_ai::default_model(provider, cx),
            task: AiTask::Filter,
            prompt: prompt.clone(),
            table: self.table.table.clone(),
            tables: vec![self.table.table.clone()],
            allow_explore: true,
            ..Default::default()
        };
        self.ai_busy = Some(id.clone());
        self.ai_error = None;
        cx.notify();
        let task = state::run(cx, move |core| core.ai_run(&req, &mut |_| {}));
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, window, cx| {
                // canceled (best effort) or replaced by a newer request: drop the answer
                if this.ai_busy.as_deref() != Some(id.as_str()) {
                    return;
                }
                this.ai_busy = None;
                match res {
                    Ok(ans) if !ans.sql.trim().is_empty() => {
                        let w = ans.sql.trim().trim_start_matches("WHERE ").trim_start_matches("where ").trim().trim_end_matches(';').to_string();
                        this.where_input.update(cx, |s, cx| s.set_value(w, window, cx));
                        this.where_prose = false;
                        this.apply_filters(true, window, cx);
                    }
                    Ok(ans) => this.ai_error = Some(if ans.text.is_empty() { "The AI returned no filter".into() } else { ans.text }),
                    Err(e) if e.code == dbviewer_core::ErrorCode::Canceled => {}
                    Err(e) => this.ai_error = Some(e.message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel_ai(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.ai_busy.take() {
            state::run(cx, move |core| core.cancel_ai(&id)).detach();
            cx.notify();
        }
    }

    fn sort_column(&mut self, col: usize, additive: bool, desc: Option<Option<bool>>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.grid.read(cx).columns().get(col).map(|c| c.name.clone()) else { return };
        let current = self.order_input.read(cx).value().to_string();
        // an additive sort rewrites the whole ORDER BY: don't drop expressions it can't parse
        if additive && parse_order(&current).len() != current.split(',').filter(|p| !p.trim().is_empty()).count() {
            window.push_notification("ORDER BY has expressions a header sort can't keep; edit it by hand", cx);
            return;
        }
        let mut sort = parse_order(&current);
        let pos = sort.iter().position(|(n, _)| *n == name);
        let next = match desc {
            Some(explicit) => explicit,
            None => match pos.map(|i| sort[i].1) {
                None => Some(false),
                Some(false) => Some(true),
                Some(true) => None,
            },
        };
        if !additive {
            sort.retain(|(n, _)| *n == name);
        }
        match (pos.filter(|_| additive).or(sort.iter().position(|(n, _)| *n == name)), next) {
            (Some(i), Some(d)) => sort[i].1 = d,
            (Some(i), None) => {
                sort.remove(i);
            }
            (None, Some(d)) => sort.push((name, d)),
            (None, None) => {}
        }
        let text = sort
            .iter()
            .map(|(n, d)| format!("{}{}", sqltext::quote_ident(self.driver, n), if *d { " DESC" } else { "" }))
            .collect::<Vec<_>>()
            .join(", ");
        self.order_input.update(cx, |s, cx| s.set_value(text, window, cx));
        self.apply_filters(true, window, cx);
    }

    fn open_filter_popover(&mut self, col: usize, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.grid.read(cx).columns().get(col).map(|c| c.name.clone()) else { return };
        let existing = self.filters.iter().find(|f| f.column == name).cloned();
        let (op, v1, v2) = match &existing {
            Some(f) => match f.op {
                FilterOp::In | FilterOp::NotIn => (f.op, f.values.join(", "), String::new()),
                FilterOp::Between => (f.op, f.values.first().cloned().unwrap_or_default(), f.values.get(1).cloned().unwrap_or_default()),
                _ => (f.op, f.value.clone(), String::new()),
            },
            None => (FilterOp::Eq, String::new(), String::new()),
        };
        let value = cx.new(|cx| InputState::new(window, cx).placeholder("value").default_value(v1));
        let value2 = cx.new(|cx| InputState::new(window, cx).placeholder("and").default_value(v2));
        let subs = vec![
            cx.subscribe_in(&value, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.apply_popover(window, cx);
                }
            }),
            cx.subscribe_in(&value2, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.apply_popover(window, cx);
                }
            }),
        ];
        value.update(cx, |s, cx| s.focus(window, cx));
        self.popover = Some(FilterPopover { col: name, anchor: point(bounds.left(), bounds.bottom() + px(2.)), op, value, value2, _subs: subs });
        cx.notify();
    }

    fn apply_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.popover.as_ref() else { return };
        let v1 = p.value.read(cx).value().to_string();
        let v2 = p.value2.read(cx).value().to_string();
        // an empty IN list keeps the popover open (instead of silently closing it)
        if matches!(p.op, FilterOp::In | FilterOp::NotIn) && v1.split([',', '\n']).all(|s| s.trim().is_empty()) {
            window.push_notification("Enter at least one value", cx);
            return;
        }
        let Some(p) = self.popover.take() else { return };
        let mut f = ColumnFilter { column: p.col.clone(), op: p.op, ..Default::default() };
        match p.op {
            FilterOp::IsNull | FilterOp::NotNull => {}
            FilterOp::In | FilterOp::NotIn => {
                f.values = v1.split([',', '\n']).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                if f.values.is_empty() {
                    return;
                }
            }
            FilterOp::Between => f.values = vec![v1.trim().to_string(), v2.trim().to_string()],
            _ => f.value = v1,
        }
        self.filters.retain(|x| x.column != p.col);
        self.filters.push(f);
        self.apply_filters(true, window, cx);
        self.grid.focus_handle(cx).focus(window, cx);
    }

    fn remove_filter(&mut self, col: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.filters.retain(|f| f.column != col);
        self.popover = None;
        self.apply_filters(true, window, cx);
    }

    fn clear_all_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filters.clear();
        self.where_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.apply_filters(true, window, cx);
    }

    // ---- grid events ---------------------------------------------------------------------

    fn on_grid_event(&mut self, _: &Entity<DataGrid>, ev: &GridEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            GridEvent::SelectionChanged => {
                self.sel_text = self.grid.read(cx).stats().text();
                self.refresh_record(cx);
                cx.emit(ViewEvent::TitleChanged);
            }
            GridEvent::EditsChanged => {
                let dirty = self.grid.read(cx).has_changes();
                if dirty != self.dirty {
                    self.dirty = dirty;
                }
                self.refresh_record(cx);
                cx.emit(ViewEvent::TitleChanged);
                cx.notify();
            }
            GridEvent::Sort { col, additive } => {
                if !self.dirty {
                    self.sort_column(*col, *additive, None, window, cx)
                }
            }
            GridEvent::SortSet { col, desc } => {
                if !self.dirty {
                    self.sort_column(*col, false, Some(*desc), window, cx)
                }
            }
            GridEvent::FilterColumn { col, bounds } => self.open_filter_popover(*col, *bounds, window, cx),
            GridEvent::FilterByValue { col, value, exclude } => {
                let Some(name) = self.grid.read(cx).columns().get(*col).map(|c| c.name.clone()) else { return };
                let f = match value {
                    Value::Null => ColumnFilter { column: name.clone(), op: if *exclude { FilterOp::NotNull } else { FilterOp::IsNull }, ..Default::default() },
                    v => ColumnFilter {
                        column: name.clone(),
                        op: if *exclude { FilterOp::Ne } else { FilterOp::Eq },
                        value: v.as_display().unwrap_or_default(),
                        ..Default::default()
                    },
                };
                self.filters.retain(|x| x.column != name);
                self.filters.push(f);
                self.apply_filters(true, window, cx);
            }
            GridEvent::Navigate { table, where_clause } => {
                if window.modifiers().shift {
                    cx.emit(ViewEvent::OpenTableFiltered { table: table.clone(), where_clause: where_clause.clone(), order_by: String::new() });
                } else {
                    self.navigate(table.clone(), where_clause.clone(), window, cx);
                }
            }
            GridEvent::SearchTable { term, case_sensitive } => self.search_table(term, *case_sensitive, window, cx),
            GridEvent::EditBlocked => {
                let msg = if self.read_only {
                    "This connection is read-only"
                } else if !self.has_pk {
                    "This table has no primary key, so rows cannot be edited"
                } else {
                    "Editing is not available here"
                };
                window.push_notification(msg, cx);
            }
        }
    }

    /// Turns a find-bar term into a WHERE filter over the text-like columns.
    fn search_table(&mut self, term: &str, case_sensitive: bool, window: &mut Window, cx: &mut Context<Self>) {
        use dbviewer_core::ValueKind as K;
        let cols: Vec<String> = self
            .grid
            .read(cx)
            .columns()
            .iter()
            .filter(|c| matches!(c.kind, K::String | K::Text | K::Json | K::Uuid | K::Other | K::Date | K::DateTime | K::Time | K::Decimal))
            .map(|c| c.name.clone())
            .collect();
        if cols.is_empty() {
            window.push_notification("This table has no text columns to search", cx);
            return;
        }
        // the term is matched literally: quoted for the dialect, LIKE wildcards escaped
        let pat = sqltext::like_literal(self.driver, "%", term, "%");
        let lit = sqltext::quote_literal(self.driver, term);
        let conds: Vec<String> = cols
            .iter()
            .map(|c| {
                let q = sqltext::quote_ident(self.driver, c);
                match (self.driver, case_sensitive) {
                    (Driver::Postgres, false) => format!("CAST({q} AS TEXT) ILIKE {pat}"),
                    (Driver::Postgres, true) => format!("CAST({q} AS TEXT) LIKE {pat}"),
                    (Driver::Mysql, true) => format!("{q} LIKE BINARY {pat}"),
                    (Driver::Sqlite, true) => format!("instr({q}, {lit}) > 0"),
                    _ => format!("{q} LIKE {pat}"),
                }
            })
            .collect();
        let w = conds.join(" OR ");
        self.where_input.update(cx, |s, cx| s.set_value(w, window, cx));
        self.where_prose = false;
        self.apply_filters(true, window, cx);
    }

    // ---- edits ---------------------------------------------------------------------------

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.grid.update(cx, |g, cx| g.commit_edit(window, cx));
        if !self.grid.read(cx).has_changes() {
            return;
        }
        let cs = self.grid.read(cx).change_set(&self.table);
        let weak = cx.entity().downgrade();
        data_dialogs::open_save_dialog(cs, self.color == ConnColor::Red, window, cx, move |result, window, cx| {
            weak.update(cx, |this, cx| this.after_save(result, window, cx)).ok();
        });
    }

    fn after_save(&mut self, res: dbviewer_core::ApplyResult, window: &mut Window, cx: &mut Context<Self>) {
        window.push_notification(
            gpui_component::notification::Notification::success(format!(
                "Saved · {} affected · {}",
                data_ui::plural(res.rows_affected, "row", "rows"),
                data_ui::fmt_ms(res.duration_ms)
            )),
            cx,
        );
        self.dirty = false;
        self.load(true, cx);
    }

    fn discard(&mut self, cx: &mut Context<Self>) {
        self.grid.update(cx, |g, cx| g.discard_changes(cx));
        self.dirty = false;
        cx.emit(ViewEvent::TitleChanged);
        cx.notify();
    }

    fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut page = self.page_request();
        page.offset = 0;
        let cols: Vec<String> = self.grid.read(cx).columns().iter().map(|c| c.name.clone()).collect();
        data_dialogs::open_export_dialog(
            data_dialogs::ExportSource {
                conn_id: self.table.conn_id.clone(),
                schema: self.table.schema.clone(),
                page: Some(page),
                sql: String::new(),
                columns: cols,
                name: self.table.table.clone(),
            },
            window,
            cx,
        );
    }

    fn find_in_database(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        data_dialogs::open_find_dialog(self.table.conn_id.clone(), self.table.schema.clone(), self.driver, window, cx, move |table, where_clause, window, cx| {
            weak.update(cx, |this, cx| {
                if table == this.table {
                    this.navigate(table, where_clause, window, cx);
                } else {
                    cx.emit(ViewEvent::OpenTableFiltered { table, where_clause, order_by: String::new() });
                }
            })
            .ok();
        });
    }

    // ---- record panel --------------------------------------------------------------------

    fn toggle_record(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.record.is_some() {
            self.record = None;
        } else {
            let json_view = cx.new(|cx| EditorState::new(window, cx).language("json").line_number(false).folding(false).soft_wrap(true).searchable(false));
            self.record = Some(RecordPanel { row: None, json: false, fields: Vec::new(), json_view });
            self.refresh_record_in(window, cx);
        }
        cx.notify();
    }

    fn refresh_record(&mut self, cx: &mut Context<Self>) {
        if self.record.is_some() {
            self.record_stale = true;
            cx.notify();
        }
    }

    fn refresh_record_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.record_stale = false;
        let Some(panel) = self.record.as_mut() else { return };
        let grid = self.grid.read(cx);
        let row = grid.cursor().map(|(r, _)| r);
        let editable = grid.is_editable();
        let null = crate::grid::null_text(cx);
        if row.is_none() {
            panel.row = None;
            panel.fields.clear();
            return;
        }
        let r = row.unwrap_or(0);
        let ncols = grid.columns().len();
        let values: Vec<Value> = (0..ncols).map(|c| grid.value(r, c).clone()).collect();
        let names: Vec<String> = grid.columns().iter().map(|c| c.name.clone()).collect();
        // JSON view.
        let mut obj = serde_json::Map::new();
        for (n, v) in names.iter().zip(&values) {
            obj.insert(n.clone(), value_json(v));
        }
        let json = serde_json::to_string_pretty(&serde_json::Value::Object(obj)).unwrap_or_default();
        panel.json_view.update(cx, |e, cx| e.set_value(json, window, cx));
        let rebuild = panel.row != Some(r) || panel.fields.len() != ncols;
        panel.row = Some(r);
        if rebuild {
            let grid_entity = self.grid.clone();
            panel.fields = values
                .iter()
                .enumerate()
                .map(|(c, v)| {
                    let text = match v {
                        Value::Null | Value::Default => String::new(),
                        v => crate::grid::display_text(v, ""),
                    };
                    let ph: SharedString = match v {
                        Value::Null => null.clone().into(),
                        Value::Default => "DEFAULT".into(),
                        _ => "".into(),
                    };
                    // the field shows display text (newlines as ⏎, long values cut): editing that
                    // would write it back, so such values are read-only here (edit them in the grid)
                    let lossless = match v {
                        Value::LongText { .. } | Value::Binary { .. } => false,
                        Value::Text { v } => text == *v,
                        _ => true,
                    };
                    let input = cx.new(|cx| InputState::new(window, cx).default_value(text).placeholder(ph));
                    input.update(cx, |s, cx| s.set_readonly(!editable || !lossless, cx));
                    let grid_entity = grid_entity.clone();
                    let sub = cx.subscribe_in(&input, window, move |this, input, ev: &InputEvent, _window, cx| {
                        if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                            let text = input.read(cx).value().to_string();
                            let Some(r) = this.record.as_ref().and_then(|p| p.row) else { return };
                            grid_entity.update(cx, |g, cx| {
                                if !g.is_editable() {
                                    return;
                                }
                                let cur = g.value(r, c).clone();
                                let same = match &cur {
                                    Value::Null | Value::Default => text.is_empty(),
                                    v => crate::grid::display_text(v, "") == text,
                                };
                                if let Some(col) = g.columns().get(c).filter(|_| !same) {
                                    let v = crate::grid::parse_input(col, &text);
                                    g.set_cells(vec![((r, c), v)], cx);
                                }
                            });
                        }
                    });
                    RecordField { col: c, input, _sub: sub }
                })
                .collect();
        }
    }

    // ---- rendering -----------------------------------------------------------------------

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let can_back = self.hist_ix > 0;
        let can_fwd = self.hist_ix + 1 < self.history.len();
        let label = |t: &'static str| div().flex_none().text_size(u(12.5)).font_weight(FontWeight::MEDIUM).text_color(muted).child(t);
        let field = |el: AnyElement| {
            h_flex()
                .h(u(32.))
                .px(u(10.))
                .gap_2()
                .items_center()
                .rounded(u(5.))
                .border_1()
                .border_color(border)
                .bg(data_ui::recessed(cx))
                .child(el)
        };
        let ai_busy = self.ai_busy.is_some();
        let where_field = field(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .items_center()
                .child(label("WHERE"))
                .child(div().flex_1().min_w_0().flex().items_center().overflow_hidden().capture_action(cx.listener(|this, _: &gpui_component::input::IndentInline, window, cx| {
                    crate::data_sql::tab_accepts_completion(&this.where_input, window, cx);
                })).child(Editor::new(&self.where_input).xsmall().appearance(false).bordered(false).px_0().w_full().h(u(20.5))))
                .when(self.where_prose || ai_busy, |el| {
                    el.child(
                        Button::new("ask-ai-filter")
                            .small()
                            .ghost()
                            .icon(Icon::new(DIcon::Sparkles))
                            .label(if ai_busy { "Thinking…" } else { "Ask AI" })
                            .loading(ai_busy)
                            .tooltip("Turn this sentence into a WHERE clause (↵)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.ai_busy.is_some() {
                                    this.cancel_ai(cx);
                                } else {
                                    this.ask_ai_filter(window, cx);
                                }
                            })),
                    )
                })
                .into_any_element(),
        )
        .flex_1()
        .min_w_0();
        let order_field = field(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(label("ORDER BY"))
                .child(div().flex_1().min_w_0().flex().items_center().overflow_hidden().capture_action(cx.listener(|this, _: &gpui_component::input::IndentInline, window, cx| {
                    crate::data_sql::tab_accepts_completion(&this.order_input, window, cx);
                })).child(Editor::new(&self.order_input).xsmall().appearance(false).bordered(false).px_0().w_full().h(u(20.5))))
                .into_any_element(),
        )
        // WHERE gets the room; ORDER BY shrinks first on narrow windows.
        .w(relative(0.3))
        .min_w(u(150.))
        .max_w(u(300.))
        .flex_shrink(1.);
        h_flex()
            .h(u(44.))
            .flex_none()
            .px_2()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(border)
            .child(
                data_ui::icon_button("nav-back", DIcon::ArrowLeft, "Back (⌘[)")
                    .disabled(!can_back)
                    .on_click(cx.listener(|this, _, window, cx| this.nav_back(window, cx))),
            )
            .child(
                data_ui::icon_button("nav-fwd", DIcon::ArrowRight, "Forward (⌘])")
                    .disabled(!can_fwd)
                    .on_click(cx.listener(|this, _, window, cx| this.nav_forward(window, cx))),
            )
            .child(where_field)
            .child(order_field)
            .child(
                data_ui::icon_button("refresh", DIcon::Refresh, "Refresh (⌘R)")
                    .loading(self.loading && self.result.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
            )
            .into_any_element()
    }

    fn render_filter_chips(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.applied.filters.is_empty() && self.ai_error.is_none() {
            return None;
        }
        let theme = cx.theme();
        let chips = self.applied.filters.iter().map(|f| {
            let col = f.column.clone();
            let val = match f.op {
                FilterOp::IsNull | FilterOp::NotNull => String::new(),
                FilterOp::In | FilterOp::NotIn => format!("({})", f.values.join(", ")),
                FilterOp::Between => format!("{} and {}", f.values.first().cloned().unwrap_or_default(), f.values.get(1).cloned().unwrap_or_default()),
                _ => format!("'{}'", f.value),
            };
            h_flex()
                .id(SharedString::from(format!("chip-{col}")))
                .h(u(26.))
                .pl_2()
                .pr_1()
                .gap_1()
                .items_center()
                .rounded(u(4.))
                .bg(theme.primary.opacity(0.12))
                .border_1()
                .border_color(theme.primary.opacity(0.3))
                .text_size(u(13.))
                .child(div().text_color(theme.foreground).child(col.clone()))
                .child(div().text_color(theme.muted_foreground).child(op_label(f.op)))
                .child(div().font_family(theme.mono_font_family.clone()).text_color(theme.foreground).child(val))
                .child(
                    Button::new(SharedString::from(format!("rm-{col}")))
                        .small()
                        .ghost()
                        .icon(Icon::new(DIcon::X))
                        .on_click(cx.listener(move |this, _, window, cx| this.remove_filter(&col, window, cx))),
                )
        });
        Some(
            h_flex()
                .flex_none()
                .flex_wrap()
                .px_2()
                .py_1()
                .gap_1p5()
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .children(chips)
                .when(!self.applied.filters.is_empty(), |el| {
                    el.child(
                        Button::new("clear-filters")
                            .small()
                            .ghost()
                            .label("Clear all")
                            .on_click(cx.listener(|this, _, window, cx| this.clear_all_filters(window, cx))),
                    )
                })
                .when_some(self.ai_error.clone(), |el, e| {
                    el.child(div().text_size(u(13.)).text_color(theme.red_light).child(format!("AI: {}", e.lines().next().unwrap_or(""))))
                })
                .into_any_element(),
        )
    }

    fn render_bottom(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (upd, ins, del) = self.grid.read(cx).change_counts();
        let editable = self.grid.read(cx).is_editable();
        let n = self.result.as_ref().map(|r| r.rows.len() as i64).unwrap_or(0);
        let has_more = self.result.as_ref().is_some_and(|r| r.has_more);
        let offset = self.offset;
        let page = self.page_size as i64;
        let range = if self.loading && self.result.is_none() { "Loading…".to_string() } else if n == 0 { "0 rows".to_string() } else { format!("{}–{}", data_ui::fmt_count(offset + 1), data_ui::fmt_count(offset + n)) };
        let total = self.total_label();
        let dirty = self.dirty;
        let mut left = h_flex().gap_1().items_center();
        if self.read_only {
            left = left.child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .px_2()
                    .text_size(u(13.))
                    .text_color(theme.warning)
                    .child(Icon::new(DIcon::Lock).small())
                    .child("Read-only connection"),
            );
        } else if !editable && self.result.is_some() {
            left = left.child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .px_2()
                    .text_size(u(13.))
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(DIcon::Lock).small())
                    .child("No primary key · read-only"),
            );
        } else {
            left = left
                .child(
                    Button::new("add-row")
                        .small()
                        .ghost()
                        .icon(Icon::new(DIcon::Plus))
                        .label("Row")
                        .tooltip("Add row (⇧⌘N)")
                        .on_click(cx.listener(|this, _, window, cx| this.grid.update(cx, |g, cx| {
                            g.add_row(window, cx);
                        }))),
                )
                .child(
                    data_ui::icon_button("dup-row", DIcon::Copy, "Duplicate selected rows")
                        .on_click(cx.listener(|this, _, _, cx| this.grid.update(cx, |g, cx| g.duplicate_selected_rows(cx)))),
                )
                .child(
                    data_ui::icon_button("del-row", DIcon::Trash, "Delete selected rows (⌘⌫)")
                        .on_click(cx.listener(|this, _, _, cx| this.grid.update(cx, |g, cx| g.delete_selected_rows(cx)))),
                );
        }
        if dirty {
            let mut parts = Vec::new();
            if upd > 0 {
                parts.push(format!("{upd} edited"));
            }
            if ins > 0 {
                parts.push(format!("{ins} new"));
            }
            if del > 0 {
                parts.push(format!("{del} deleted"));
            }
            left = left
                .child(data_ui::vsep(cx))
                .child(div().px_1().text_size(u(13.)).text_color(theme.yellow).child(parts.join(" · ")))
                .child(Button::new("discard").small().ghost().label("Discard").on_click(cx.listener(|this, _, _, cx| this.discard(cx))))
                .child(
                    Button::new("save")
                        .small()
                        .primary()
                        .icon(Icon::new(DIcon::Save))
                        .label("Save ⌘S")
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                );
        }
        let sizes = [100u32, 250, 500, 1000, 5000];
        let cur_size = self.page_size;
        let record_open = self.record.is_some();
        h_flex()
            .h(u(38.))
            .flex_none()
            .px_2()
            .gap_1()
            .items_center()
            .justify_between()
            .border_t_1()
            .border_color(theme.border)
            .child(left.flex_none())
            .child(
                // On narrow windows the tool icons at the end clip first, never Save / paging.
                h_flex()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_1()
                    .items_center()
                    .child(
                        data_ui::icon_button("prev-page", DIcon::ArrowLeft, "Previous page")
                            .disabled(offset == 0 || dirty)
                            .on_click(cx.listener(move |this, _, _, cx| this.set_page(offset - page, cx))),
                    )
                    .child(
                        div()
                            .text_size(u(13.))
                            .text_color(theme.muted_foreground)
                            .child(match &total {
                                Some(t) => format!("{range} of {t}"),
                                None => range,
                            }),
                    )
                    .child(
                        data_ui::icon_button("next-page", DIcon::ArrowRight, "Next page")
                            .disabled(!has_more || dirty)
                            .on_click(cx.listener(move |this, _, _, cx| this.set_page(offset + page, cx))),
                    )
                    .when(self.exact_total.is_none(), |el| {
                        el.child(
                            Button::new("count")
                                .small()
                                .ghost()
                                .label("Count")
                                .loading(self.counting)
                                .tooltip("Count matching rows exactly")
                                .on_click(cx.listener(|this, _, _, cx| this.count_rows(cx))),
                        )
                    })
                    .child(
                        Button::new("page-size")
                            .small()
                            .ghost()
                            .label(format!("{cur_size} / page"))
                            .dropdown_menu({
                                let weak = cx.entity().downgrade();
                                move |menu, _, _| {
                                    let mut menu = menu;
                                    for s in sizes {
                                        let weak = weak.clone();
                                        menu = menu.item(PopupMenuItem::new(format!("{s} rows")).checked(s == cur_size).on_click(move |_, _, cx| {
                                            weak.update(cx, |this, cx| {
                                                this.page_size = s;
                                                this.set_page(0, cx);
                                            })
                                            .ok();
                                        }));
                                    }
                                    menu
                                }
                            }),
                    )
                    .child(data_ui::vsep(cx))
                    .child(data_ui::icon_button("export", DIcon::Download, "Export… (⇧⌘E)").on_click(cx.listener(|this, _, window, cx| this.export(window, cx))))
                    .child(
                        data_ui::icon_button("find-db", DIcon::Search, "Find in database (⇧⌘F)")
                            .on_click(cx.listener(|this, _, window, cx| this.find_in_database(window, cx))),
                    )
                    .child(
                        data_ui::icon_button("structure", DIcon::ListTree, "Structure")
                            .on_click(cx.listener(|this, _, _, cx| cx.emit(ViewEvent::OpenStructure(this.table.clone())))),
                    )
                    .child(
                        data_ui::icon_button("terminal", DIcon::Terminal, "New terminal")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let sql = format!("SELECT * FROM {} LIMIT 100", sqltext::quote_ident(this.driver, &this.table.table));
                                cx.emit(ViewEvent::OpenTerminal { conn_id: this.table.conn_id.clone(), schema: this.table.schema.clone(), sql: Some(sql) })
                            })),
                    )
                    .child(
                        data_ui::icon_button("record", DIcon::PanelRight, "Record panel (⌘I)")
                            .toggled(record_open)
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_record(window, cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_record(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.record_stale {
            self.refresh_record_in(window, cx);
        }
        let panel = self.record.as_ref()?;
        let theme = cx.theme();
        let grid = self.grid.read(cx);
        let json = panel.json;
        let header = h_flex()
            .h(u(40.))
            .px_3()
            .gap_1()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(u(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(match panel.row {
                        Some(r) if grid.is_inserted(r) => "New row".to_string(),
                        Some(r) => format!("Row {}", self.offset + r as i64 + 1),
                        None => "No row selected".into(),
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("rec-json")
                            .small()
                            .ghost()
                            .label(if json { "Fields" } else { "JSON" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(p) = this.record.as_mut() {
                                    p.json = !p.json;
                                }
                                cx.notify();
                            })),
                    )
                    .child(data_ui::icon_button("rec-close", DIcon::X, "Close").on_click(cx.listener(|this, _, window, cx| this.toggle_record(window, cx)))),
            );
        let body: AnyElement = if panel.row.is_none() {
            div().p_3().child(data_ui::muted("Select a row to see it here.", cx)).into_any_element()
        } else if json {
            div().flex_1().min_h_0().child(Editor::new(&panel.json_view).readonly(true).bordered(false).appearance(false).h(relative(1.))).into_any_element()
        } else {
            let r = panel.row.unwrap_or(0);
            v_flex()
                .id("record-fields")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_2()
                .gap_2()
                // fields can be stale for a frame after the table (and its columns) changed
                .children(panel.fields.iter().filter_map(|f| grid.columns().get(f.col).map(|col| (f, col))).map(|(f, col)| {
                    let dirty = grid.is_dirty_cell(r, f.col);
                    v_flex()
                        .gap(u(3.))
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .text_size(u(12.5))
                                .child(div().font_weight(FontWeight::MEDIUM).text_color(if dirty { theme.yellow } else { theme.foreground }).child(col.name.clone()))
                                .when(col.pk, |el| el.child(Icon::new(DIcon::Key).small().text_color(theme.yellow)))
                                .when(col.fk.is_some(), |el| el.child(Icon::new(DIcon::Link).small().text_color(theme.blue)))
                                .child(div().text_color(theme.muted_foreground).child(col.type_name.clone())),
                        )
                        .child(
                            div()
                                .rounded(u(4.))
                                .border_1()
                                .border_color(if dirty { theme.yellow.opacity(0.5) } else { theme.border })
                                .bg(data_ui::recessed(cx))
                                .font_family(theme.mono_font_family.clone())
                                .text_size(u(13.))
                                .child(Input::new(&f.input).appearance(false).bordered(false).small()),
                        )
                }))
                .into_any_element()
        };
        Some(
            v_flex()
                .w(u(360.))
                .flex_none()
                .h_full()
                .border_l_1()
                .border_color(theme.border)
                .child(header)
                .child(body)
                .into_any_element(),
        )
    }

    fn render_popover(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = self.popover.as_ref()?;
        let theme = cx.theme();
        let op = p.op;
        let col = p.col.clone();
        let weak = cx.entity().downgrade();
        let has_existing = self.filters.iter().any(|f| f.column == col);
        let needs_value = !matches!(op, FilterOp::IsNull | FilterOp::NotNull);
        let card = v_flex()
            .occlude()
            .w(u(320.))
            .p_3()
            .gap_2()
            .rounded(u(6.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.popover = None;
                cx.notify();
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    this.popover = None;
                    this.grid.focus_handle(cx).focus(window, cx);
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_size(u(13.5)).font_weight(FontWeight::MEDIUM).child(col.clone()))
                    .child(
                        Button::new("filter-op")
                            .small()
                            .outline()
                            .label(op_label(op))
                            .dropdown_caret(true)
                            .dropdown_menu(move |menu, _, _| {
                                let mut menu = menu;
                                for (o, l) in OPS {
                                    let weak = weak.clone();
                                    menu = menu.item(PopupMenuItem::new(l).checked(o == op).on_click(move |_, _, cx| {
                                        weak.update(cx, |this, cx| {
                                            if let Some(p) = this.popover.as_mut() {
                                                p.op = o;
                                            }
                                            cx.notify();
                                        })
                                        .ok();
                                    }));
                                }
                                menu
                            }),
                    ),
            )
            .when(needs_value, |el| {
                el.child(
                    div()
                        .rounded(u(4.))
                        .border_1()
                        .border_color(theme.border)
                        .bg(data_ui::recessed(cx))
                        .font_family(theme.mono_font_family.clone())
                        .child(Input::new(&p.value).appearance(false).small()),
                )
                .when(op == FilterOp::Between, |el| {
                    el.child(
                        div()
                            .rounded(u(4.))
                            .border_1()
                            .border_color(theme.border)
                            .bg(data_ui::recessed(cx))
                            .font_family(theme.mono_font_family.clone())
                            .child(Input::new(&p.value2).appearance(false).small()),
                    )
                })
                .when(matches!(op, FilterOp::In | FilterOp::NotIn), |el| el.child(data_ui::muted("Separate values with commas", cx)))
            })
            .child(
                h_flex()
                    .gap_1()
                    .justify_end()
                    .when(has_existing, |el| {
                        let col = col.clone();
                        el.child(Button::new("filter-clear").small().ghost().label("Remove").on_click(cx.listener(move |this, _, window, cx| this.remove_filter(&col, window, cx))))
                    })
                    .child(Button::new("filter-apply").small().primary().label("Apply").on_click(cx.listener(|this, _, window, cx| this.apply_popover(window, cx)))),
            );
        Some(deferred(anchored().position(p.anchor).snap_to_window_with_margin(px(8.)).child(card)).with_priority(5).into_any_element())
    }
}

impl Render for TableView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(debug_assertions)]
        if self.result.is_some() && !self.debug_edit_done {
            if let Ok(text) = std::env::var("DBVIEWER_DEBUG_EDIT") {
                self.debug_edit_done = true;
                // Drives the real input path: a double-click on cell (1, 2), a click inside the
                // editor, typing, then optionally ↵ and ⌘S.
                let enter = std::env::var("DBVIEWER_DEBUG_EDIT_ENTER").is_ok();
                let save = std::env::var("DBVIEWER_DEBUG_EDIT_SAVE").is_ok();
                let grid = self.grid.clone();
                cx.spawn_in(window, async move |_, cx| {
                    cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
                    let Ok(center) = cx.update(|_, cx| grid.read(cx).debug_cell_center(1, 2)) else { return };
                    for click in [1usize, 2] {
                        cx.update(|window, cx| {
                            window.dispatch_event(PlatformInput::MouseDown(MouseDownEvent { button: MouseButton::Left, position: center, modifiers: Modifiers::default(), click_count: click, first_mouse: false }), cx);
                            window.dispatch_event(PlatformInput::MouseUp(MouseUpEvent { button: MouseButton::Left, position: center, modifiers: Modifiers::default(), click_count: click }), cx);
                        })
                        .ok();
                        cx.background_executor().timer(std::time::Duration::from_millis(80)).await;
                    }
                    cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
                    // A click inside the editor must keep it open.
                    cx.update(|window, cx| {
                        window.dispatch_event(PlatformInput::MouseDown(MouseDownEvent { button: MouseButton::Left, position: center, modifiers: Modifiers::default(), click_count: 1, first_mouse: false }), cx);
                        window.dispatch_event(PlatformInput::MouseUp(MouseUpEvent { button: MouseButton::Left, position: center, modifiers: Modifiers::default(), click_count: 1 }), cx);
                        window.refresh();
                    })
                    .ok();
                    cx.background_executor().timer(std::time::Duration::from_millis(200)).await;
                    if let Ok(ks) = gpui::Keystroke::parse("cmd-a") {
                        cx.update(|window, cx| window.dispatch_keystroke(ks, cx)).ok();
                    }
                    for ch in text.chars() {
                        let ks = {
                            let key = if ch == ' ' { "space".to_string() } else { ch.to_string() };
                            match gpui::Keystroke::parse(Box::leak(key.into_boxed_str())) { Ok(k) => k, Err(_) => continue }
                        };
                        cx.update(|window, cx| window.dispatch_keystroke(ks, cx)).ok();
                        cx.background_executor().timer(std::time::Duration::from_millis(60)).await;
                    }
                    if enter {
                        if let Ok(ks) = gpui::Keystroke::parse("enter") {
                            cx.update(|window, cx| window.dispatch_keystroke(ks, cx)).ok();
                        }
                    }
                    if std::env::var("DBVIEWER_DEBUG_EDIT_UNDO").is_ok() {
                        cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
                        if let Ok(ks) = gpui::Keystroke::parse("cmd-z") {
                            cx.update(|window, cx| window.dispatch_keystroke(ks, cx)).ok();
                        }
                    }
                    if save {
                        cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
                        if let Ok(ks) = gpui::Keystroke::parse("cmd-s") {
                            cx.update(|window, cx| window.dispatch_keystroke(ks, cx)).ok();
                        }
                    }
                })
                .detach();
            }
        }
        #[cfg(debug_assertions)]
        if std::mem::take(&mut self.debug_find) {
            let term = std::env::var("DBVIEWER_DEBUG_FIND").unwrap_or_default();
            self.grid.update(cx, |g, cx| g.find_text(term, window, cx));
        }
        if self.pending_inputs {
            self.pending_inputs = false;
            let f = self.applied.clone();
            self.set_inputs(&f, window, cx);
        }
        let theme = cx.theme();
        let bg = theme.background;
        let toolbar = self.render_toolbar(cx);
        let chips = self.render_filter_chips(cx);
        let bottom = self.render_bottom(cx);
        let record = self.render_record(window, cx);
        let popover = self.render_popover(cx);
        let error = self.error.clone();
        v_flex()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .bg(bg)
            .on_action(cx.listener(|this, _: &SaveChanges, window, cx| this.save(window, cx)))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| this.reload(cx)))
            .on_action(cx.listener(|this, _: &FindInDatabase, window, cx| this.find_in_database(window, cx)))
            .on_action(cx.listener(|this, _: &NavBack, window, cx| this.nav_back(window, cx)))
            .on_action(cx.listener(|this, _: &NavForward, window, cx| this.nav_forward(window, cx)))
            .on_action(cx.listener(|this, _: &FocusFilter, window, cx| this.where_input.update(cx, |s, cx| s.focus(window, cx))))
            .on_action(cx.listener(|this, _: &OpenFind, window, cx| this.grid.update(cx, |g, cx| g.open_find(window, cx))))
            .on_action(cx.listener(|this, _: &AddRow, window, cx| {
                this.grid.update(cx, |g, cx| {
                    g.add_row(window, cx);
                })
            }))
            .on_action(cx.listener(|this, _: &ToggleRecord, window, cx| this.toggle_record(window, cx)))
            .on_action(cx.listener(|this, _: &ExportData, window, cx| this.export(window, cx)))
            .on_mouse_down(MouseButton::Navigate(NavigationDirection::Back), cx.listener(|this, _, window, cx| this.nav_back(window, cx)))
            .on_mouse_down(MouseButton::Navigate(NavigationDirection::Forward), cx.listener(|this, _, window, cx| this.nav_forward(window, cx)))
            .child(toolbar)
            .children(chips)
            .when_some(error, |el, e| el.child(div().p_2().child(data_ui::error_box(e, cx))))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div().flex_1().min_w_0().h_full().relative().child(self.grid.clone()),
                    )
                    .children(record),
            )
            .child(bottom)
            .children(popover)
    }
}

/// Parses a simple ORDER BY (`"a" DESC, b`) into (column, desc).
fn parse_order(text: &str) -> Vec<(String, bool)> {
    text.split(',')
        .filter_map(|part| {
            let p = part.trim();
            if p.is_empty() {
                return None;
            }
            let lower = p.to_lowercase();
            let (col, desc) = if lower.ends_with(" desc") {
                (&p[..p.len() - 5], true)
            } else if lower.ends_with(" asc") {
                (&p[..p.len() - 4], false)
            } else {
                (p, false)
            };
            let col = col.trim().trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']');
            // plain column names only (no expressions like `lower(a)` or `a NULLS LAST`)
            (!col.is_empty() && !col.contains([' ', '(', ')', '\''])).then(|| (col.to_string(), desc))
        })
        .collect()
}

fn value_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool { v } => serde_json::Value::Bool(*v),
        Value::Int { v } => serde_json::json!(v),
        Value::Float { v } => serde_json::json!(v),
        Value::Text { v } => serde_json::from_str::<serde_json::Value>(v)
            .ok()
            .filter(|j| j.is_object() || j.is_array())
            .unwrap_or_else(|| serde_json::Value::String(v.clone())),
        other => serde_json::Value::String(other.as_display().unwrap_or_default()),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_order;

    #[test]
    fn order_parsing() {
        assert_eq!(parse_order("\"a\" DESC, b"), vec![("a".to_string(), true), ("b".to_string(), false)]);
        assert!(parse_order("").is_empty());
        assert_eq!(parse_order("date_trunc('day', created) DESC, id"), vec![("id".to_string(), false)]);
        assert!(parse_order("a NULLS LAST").is_empty());
    }
}
