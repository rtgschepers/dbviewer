//! Full-tab view of a console result (queries that are not a plain single-table SELECT):
//! toolbar with the SQL, the grid filling the tab (find, selection totals, copy), a footer with
//! row count, timing, Re-run, Copy as and Export. OWNER: data agent.
use dbviewer_core::copy::CopyFormat;
use dbviewer_core::{Driver, QueryRequest, QueryResult};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Editor, EditorState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex};

use crate::data_ui::{self, DIcon};
use crate::grid::{DataGrid, GridEvent};
use crate::state;
use crate::theme::u;
use crate::views::ViewEvent;

/// Rows fetched when re-running from a result tab.
const RERUN_MAX_ROWS: u32 = 10_000;

pub struct ResultView {
    conn_id: String,
    schema: String,
    sql: String,
    result: Option<QueryResult>,
    grid: Entity<DataGrid>,
    sql_view: Entity<EditorState>,
    driver: Driver,
    running: bool,
    error: Option<String>,
    sel_text: Option<SharedString>,
    run_seq: u64,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ViewEvent> for ResultView {}

impl Focusable for ResultView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.grid.focus_handle(cx)
    }
}

impl ResultView {
    /// Shows `result` right away (no re-run). Pass `None` to run `sql` (tab restore); only SQL
    /// that passes the read-only rules re-runs by itself, anything else (`DELETE … RETURNING`,
    /// `SELECT … FOR UPDATE`, `CALL`) waits for Re-run.
    pub fn new(conn_id: String, schema: String, sql: String, result: Option<QueryResult>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // Header clicks sort the rows locally (asc → desc → off).
        let grid = cx.new(|cx| {
            let mut g = DataGrid::new(cx);
            g.set_client_sort(true);
            g
        });
        let sql_one_line = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        let sql_view = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .line_number(false)
                .folding(false)
                .soft_wrap(false)
                .indent_guides(false)
                .searchable(false)
                .scroll_beyond_last_line(None)
                .default_value(sql_one_line)
        });
        sql_view.update(cx, |s, cx| s.set_readonly(true, cx));
        let subs = vec![cx.subscribe_in(&grid, window, |this, grid, ev: &GridEvent, _, cx| match ev {
            GridEvent::SelectionChanged => {
                this.sel_text = grid.read(cx).stats().text();
                cx.emit(ViewEvent::TitleChanged);
            }
            GridEvent::Navigate { table, where_clause } => {
                cx.emit(ViewEvent::OpenTableFiltered { table: table.clone(), where_clause: where_clause.clone(), order_by: String::new() })
            }
            _ => {}
        })];
        let mut this = ResultView {
            conn_id,
            schema,
            sql,
            result: None,
            grid,
            sql_view,
            driver: Driver::Postgres,
            running: false,
            error: None,
            sel_text: None,
            run_seq: 0,
            _subs: subs,
        };
        let conn = this.conn_id.clone();
        let restore = result.is_none();
        let task = state::run(cx, move |core| core.driver_of(&conn));
        cx.spawn(async move |this, cx| {
            let d = task.await;
            this.update(cx, |this, cx| {
                // unknown driver (connection deleted): never classify with the wrong dialect
                let Ok(d) = d else {
                    if restore {
                        this.running = false;
                        this.error = Some("Not re-run on restore: the connection was not found.".into());
                        cx.emit(ViewEvent::TitleChanged);
                        cx.notify();
                    }
                    return;
                };
                this.driver = d;
                let (src, conn) = (this.result.as_ref().and_then(|r| r.source.clone()), this.conn_id.clone());
                this.grid.update(cx, |g, _| {
                    g.set_source(src, d);
                    g.set_console_conn(Some(conn), d);
                });
                if restore {
                    if !dbviewer_core::sqltext::reads_only(d, &this.sql) {
                        this.running = false;
                        this.error = Some("Not re-run on restore because the statement is not a plain read. Use Re-run to run it again.".into());
                        cx.emit(ViewEvent::TitleChanged);
                        cx.notify();
                    } else {
                        this.rerun(cx);
                    }
                }
            })
            .ok();
        })
        .detach();
        match result {
            Some(r) => this.show(r, cx),
            // tab restore: runs once the driver is known (writes are not re-run)
            None => this.running = true,
        }
        this
    }

    fn show(&mut self, r: QueryResult, cx: &mut Context<Self>) {
        let (cols, rows, src, driver, conn) = (r.columns.clone(), r.rows.clone(), r.source.clone(), self.driver, self.conn_id.clone());
        self.grid.update(cx, |g, cx| {
            g.set_source(src, driver);
            g.set_console_conn(Some(conn), driver);
            g.set_result(&cols, rows, false, cx);
            g.set_editable(false, cx);
        });
        self.error = if r.error.is_empty() { None } else { Some(r.error.clone()) };
        self.result = Some(r);
        cx.emit(ViewEvent::TitleChanged);
        cx.notify();
    }

    /// Re-run button: SQL that is not a plain read (it writes, locks or changes the session) is
    /// confirmed first, since running it again applies it again.
    fn confirm_rerun(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        if dbviewer_core::sqltext::reads_only(self.driver, &self.sql) {
            self.rerun(cx);
            return;
        }
        let weak = cx.entity().downgrade();
        crate::data_dialogs::confirm_sql(
            "Run this statement again?",
            "This statement changes data (or is not a plain read). Running it again applies it again.".into(),
            self.sql.clone(),
            true,
            window,
            cx,
            move |_, cx| {
                weak.update(cx, |this, cx| {
                    if !this.running {
                        this.rerun(cx);
                    }
                })
                .ok();
            },
        );
    }

    fn rerun(&mut self, cx: &mut Context<Self>) {
        self.run_seq += 1;
        let seq = self.run_seq;
        self.running = true;
        self.error = None;
        cx.notify();
        let req = QueryRequest {
            conn_id: self.conn_id.clone(),
            query_id: uuid::Uuid::new_v4().to_string(),
            sql: self.sql.clone(),
            schema: self.schema.clone(),
            max_rows: RERUN_MAX_ROWS,
            session_id: String::new(),
        };
        let task = state::call(cx, move |core| core.run_query(&req));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                if seq != this.run_seq {
                    return;
                }
                this.running = false;
                match res {
                    Ok(results) => match results.into_iter().rev().find(|r| r.has_result_set || !r.error.is_empty()) {
                        Some(r) => this.show(r, cx),
                        None => {
                            // don't leave the previous run's rows and summary next to the error
                            this.result = None;
                            this.grid.update(cx, |g, cx| g.set_data(Vec::new(), Vec::new(), false, cx));
                            this.error = Some("The query returned no result set".into());
                        }
                    },
                    Err(e) => this.error = Some(e.message),
                }
                cx.emit(ViewEvent::TitleChanged);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn title(&self) -> SharedString {
        let one: String = self.sql.split_whitespace().collect::<Vec<_>>().join(" ");
        if one.chars().count() > 40 { format!("{}…", one.chars().take(39).collect::<String>()).into() } else { one.into() }
    }

    /// Result tabs are read-only: never anything to save.
    pub fn is_dirty(&self) -> bool {
        false
    }

    pub fn status_text(&self) -> Option<SharedString> {
        if self.running {
            return Some("Running query…".into());
        }
        let r = self.result.as_ref()?;
        let mut s = crate::console_model::result_summary(r);
        if let Some(sel) = &self.sel_text {
            s = format!("{s} · {sel}");
        }
        Some(s.into())
    }

    fn copy_as(&mut self, f: CopyFormat, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = &self.result else { return };
        let cols: Vec<String> = r.columns.iter().map(|c| c.name.clone()).collect();
        let text = dbviewer_core::copy::render(f, &cols, &r.rows, true, &crate::grid::null_text(cx));
        let note = crate::grid::copied_note(r.rows.iter().flatten());
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        window.push_notification(note.unwrap_or_else(|| "Copied".into()), cx);
    }

    fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cols = self.result.as_ref().map(|r| r.columns.iter().map(|c| c.name.clone()).collect()).unwrap_or_default();
        crate::data_dialogs::open_export_dialog(
            crate::data_dialogs::ExportSource { conn_id: self.conn_id.clone(), schema: self.schema.clone(), page: None, sql: self.sql.clone(), columns: cols, name: "query".into() },
            window,
            cx,
        );
    }
}

impl Render for ResultView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let source = self.result.as_ref().and_then(|r| r.source.clone());
        let summary = self.result.as_ref().map(crate::console_model::result_summary).unwrap_or_default();
        let truncated = self.result.as_ref().is_some_and(|r| r.has_more || r.truncated);
        let n = self.result.as_ref().map(|r| r.rows.len()).unwrap_or(0);
        let weak = cx.entity().downgrade();
        let sql = self.sql.clone();
        let toolbar = h_flex()
            .h(u(44.))
            .flex_none()
            .px_2()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .h(u(32.))
                    .px(u(10.))
                    .gap_2()
                    .items_center()
                    .rounded(u(5.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(data_ui::recessed(cx))
                    .child(div().flex_none().text_size(u(11.5)).font_weight(FontWeight::MEDIUM).text_color(theme.muted_foreground).child("SQL"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .overflow_hidden()
                            .child(Editor::new(&self.sql_view).xsmall().appearance(false).bordered(false).px_0().w_full().h(u(20.5))),
                    ),
            )
            .child(
                Button::new("rerun")
                    .small()
                    .ghost()
                    .icon(Icon::new(DIcon::Play))
                    .label("Re-run")
                    .loading(self.running)
                    .tooltip("Run again (up to 10,000 rows)")
                    .on_click(cx.listener(|this, _, window, cx| this.confirm_rerun(window, cx))),
            )
            .child(data_ui::icon_button("copy-sql", DIcon::Copy, "Copy SQL").on_click(move |_, window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(sql.clone()));
                window.push_notification("Copied SQL", cx);
            }))
            .when_some(source, |el, t| {
                el.child(
                    Button::new("open-table")
                        .small()
                        .ghost()
                        .icon(Icon::new(DIcon::Table))
                        .label("Open table")
                        .tooltip("Open the table to edit its rows")
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(ViewEvent::OpenTable(t.clone())))),
                )
            })
            .child(data_ui::icon_button("find", DIcon::Search, "Find (⌘F)").on_click(cx.listener(|this, _, window, cx| this.grid.update(cx, |g, cx| g.open_find(window, cx)))));
        let footer = h_flex()
            .h(u(38.))
            .flex_none()
            .px_3()
            .gap_2()
            .items_center()
            .border_t_1()
            .border_color(theme.border)
            .text_size(u(13.))
            .text_color(theme.muted_foreground)
            .child(summary)
            .when(truncated, |el| el.child(div().text_color(theme.yellow).child(format!("showing first {} rows", data_ui::fmt_count(n as i64)))))
            .child(div().flex_1())
            .child(Button::new("copy-as").small().ghost().icon(Icon::new(DIcon::Copy)).label("Copy as").dropdown_menu(move |menu, _, _| {
                let mut menu = menu;
                for (label, f) in [("TSV", CopyFormat::Tsv), ("CSV", CopyFormat::Csv), ("JSON", CopyFormat::Json), ("Markdown", CopyFormat::Markdown)] {
                    let weak = weak.clone();
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        weak.update(cx, |this, cx| this.copy_as(f, window, cx)).ok();
                    }));
                }
                menu
            }))
            .child(
                Button::new("export")
                    .small()
                    .ghost()
                    .icon(Icon::new(DIcon::Download))
                    .label("Export")
                    .on_click(cx.listener(|this, _, window, cx| this.export(window, cx))),
            );
        v_flex()
            .size_full()
            .bg(theme.background)
            .child(toolbar)
            .when_some(self.error.clone(), |el, e| el.child(div().p_2().child(data_ui::error_box(e, cx))))
            .child(div().flex_1().min_h_0().w_full().child(self.grid.clone()))
            .child(footer)
    }
}
