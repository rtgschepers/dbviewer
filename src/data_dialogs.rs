//! Dialogs of the data views: save-changes preview, export, find in database, and a generic
//! SQL preview/confirm. OWNER: data agent.
use std::rc::Rc;

use dbviewer_core::{
    ApplyResult, ChangeSet, Driver, ExportFormat, ExportRequest, FindProgress, FindRequest, FindResult, PageRequest, TableRef,
    sqltext,
};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
#[allow(unused_imports)]
use crate::theme::u;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex};

use crate::data_ui::{self, DIcon};
use crate::state;

fn sql_view(text: String, window: &mut Window, cx: &mut App) -> Entity<EditorState> {
    cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(true).folding(false).soft_wrap(true).searchable(false).default_value(text))
}

fn frame(cx: &App) -> Div {
    div().rounded(u(5.)).border_1().border_color(cx.theme().border).bg(data_ui::recessed(cx)).overflow_hidden()
}

// ---- save changes --------------------------------------------------------------------------

type SaveDone = Rc<dyn Fn(ApplyResult, &mut Window, &mut App)>;

pub struct SaveView {
    cs: ChangeSet,
    editor: Entity<EditorState>,
    count: usize,
    /// Preview height: fits short change sets, scrolls long ones.
    height: f32,
    red: bool,
    applying: bool,
    error: Option<String>,
    on_done: SaveDone,
}

impl SaveView {
    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.applying {
            return;
        }
        self.applying = true;
        self.error = None;
        cx.notify();
        let cs = self.cs.clone();
        let task = state::run(cx, move |core| core.apply_changes(&cs));
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, window, cx| {
                this.applying = false;
                match res {
                    Ok(r) if r.ok => {
                        window.close_dialog(cx);
                        (this.on_done)(r, window, cx);
                    }
                    Ok(r) => {
                        let stmt = r.failed_index.and_then(|i| r.statements.get(i)).cloned().unwrap_or_default();
                        this.error = Some(if stmt.is_empty() { r.error } else { format!("{}\n\nin: {stmt}", r.error) });
                    }
                    Err(e) => this.error = Some(e.message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for SaveView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let n = self.count;
        v_flex()
            .gap_2()
            .child(data_ui::muted(
                format!(
                    "{} will run in one transaction on {}.{}.",
                    data_ui::plural(n as i64, "statement", "statements"),
                    self.cs.schema,
                    self.cs.table
                ),
                cx,
            ))
            .when(self.red, |el| el.child(data_ui::notice_box("This is a production (red) connection. Double-check before applying.", cx)))
            .child(frame(cx).h(u(self.height)).child(Editor::new(&self.editor).readonly(true).bordered(false).appearance(false).h(relative(1.))))
            .when_some(self.error.clone(), |el, e| el.child(data_ui::error_box(e, cx)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("save-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child({
                        let b = Button::new("save-apply").label(if self.applying { "Applying…" } else { "Apply changes" }).loading(self.applying);
                        let b = if self.red { b.danger() } else { b.primary() };
                        b.on_click(cx.listener(|this, _, window, cx| this.apply(window, cx)))
                    }),
            )
            .text_color(theme.foreground)
    }
}

/// Shows the SQL of a change set (preview_changes) and applies it on confirm.
pub fn open_save_dialog(
    cs: ChangeSet,
    red: bool,
    window: &mut Window,
    cx: &mut App,
    on_done: impl Fn(ApplyResult, &mut Window, &mut App) + 'static,
) {
    let preview_cs = cs.clone();
    let task = state::run(cx, move |core| core.preview_changes(&preview_cs));
    let on_done: SaveDone = Rc::new(on_done);
    window
        .spawn(cx, async move |cx| {
            let res = task.await;
            cx.update(|window, cx| match res {
                // ⌘S pressed again while the preview is open: one dialog, so one Apply
                Ok(_) if window.has_active_dialog(cx) => {}
                Ok(stmts) => {
                    let text = stmts.iter().map(|s| format!("{};", s.trim_end_matches(';'))).collect::<Vec<_>>().join("\n\n");
                    let lines: usize = text.lines().map(|l| l.chars().count() / 90 + 1).sum();
                    let height = (lines as f32 * 20. + 24.).clamp(84., 320.);
                    let editor = sql_view(text, window, cx);
                    let view = cx.new(|_| SaveView { cs, editor, count: stmts.len(), height, red, applying: false, error: None, on_done });
                    window.open_dialog(cx, move |d, _, _| d.title("Save changes").w(px(720.)).child(view.clone()));
                }
                Err(e) => window.push_notification(format!("Cannot preview changes: {e}"), cx),
            })
            .ok();
        })
        .detach();
}

// ---- generic SQL confirm -------------------------------------------------------------------

/// Asks to confirm running `sql` (writes on red connections, UPDATE/DELETE without WHERE).
pub fn confirm_sql(title: &str, message: String, sql: String, danger: bool, window: &mut Window, cx: &mut App, on_ok: impl Fn(&mut Window, &mut App) + 'static) {
    let editor = sql_view(sql, window, cx);
    let on_ok = Rc::new(on_ok);
    let title = SharedString::from(title.to_string());
    window.open_dialog(cx, move |d, _, cx| {
        let on_ok = on_ok.clone();
        d.title(title.clone()).w(px(620.)).child(
            v_flex()
                .gap_2()
                .child(data_ui::notice_box(message.clone(), cx))
                .child(frame(cx).h(u(180.)).child(Editor::new(&editor).readonly(true).bordered(false).appearance(false).h(relative(1.))))
                .child(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("confirm-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                        .child({
                            let b = Button::new("confirm-run").label("Run");
                            let b = if danger { b.danger() } else { b.primary() };
                            b.on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                on_ok(window, cx);
                            })
                        }),
                ),
        )
    });
}

// ---- export --------------------------------------------------------------------------------

pub struct ExportSource {
    pub conn_id: String,
    pub schema: String,
    pub page: Option<PageRequest>,
    pub sql: String,
    pub columns: Vec<String>,
    /// Base file name (table name or "query").
    pub name: String,
}

pub struct ExportView {
    src: ExportSource,
    format: ExportFormat,
    header: bool,
    selected: Vec<bool>,
    running: bool,
    error: Option<String>,
}

impl ExportView {
    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let dir = dirs_downloads();
        let name = format!("{}.{}", self.src.name, self.format.extension());
        // busy from the save panel on: a second click must not open a second panel / export
        self.running = true;
        self.error = None;
        cx.notify();
        let rx = cx.prompt_for_new_path(&dir, Some(&name));
        let columns: Vec<String> = if self.selected.iter().all(|s| *s) {
            Vec::new()
        } else {
            self.src.columns.iter().zip(&self.selected).filter(|(_, s)| **s).map(|(c, _)| c.clone()).collect()
        };
        let req_base = ExportRequest {
            conn_id: self.src.conn_id.clone(),
            page: self.src.page.clone(),
            sql: self.src.sql.clone(),
            format: self.format,
            path: String::new(),
            include_header: self.header,
            sql_table: self.src.page.as_ref().map(|p| p.table.clone()).unwrap_or_else(|| "export".into()),
            columns,
            schema: self.src.schema.clone(),
        };
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                this.update(cx, |this, cx| {
                    this.running = false;
                    cx.notify();
                })
                .ok();
                return;
            };
            let mut req = req_base;
            req.path = path.to_string_lossy().to_string();
            let Ok(task) = this.update(cx, |_, cx| state::run(cx, move |core| core.export(&req))) else {
                return;
            };
            let res = task.await;
            this.update_in(cx, |this, window, cx| {
                this.running = false;
                match res {
                    Ok(r) => {
                        window.close_dialog(cx);
                        window.push_notification(
                            gpui_component::notification::Notification::success(format!(
                                "Exported {} to {}",
                                data_ui::plural(r.rows, "row", "rows"),
                                r.path
                            )),
                            cx,
                        );
                    }
                    Err(e) => this.error = Some(e.message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

fn dirs_downloads() -> std::path::PathBuf {
    std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("Downloads")).unwrap_or_else(|| ".".into())
}

impl Render for ExportView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let formats = ExportFormat::ALL;
        let fmt_label = |f: ExportFormat| match f {
            ExportFormat::Csv => "CSV",
            ExportFormat::Tsv => "TSV",
            ExportFormat::Json => "JSON",
            ExportFormat::Sql => "SQL INSERT",
            ExportFormat::Markdown => "Markdown",
        };
        let all = self.selected.iter().all(|s| *s);
        v_flex()
            .gap_3()
            .child(
                v_flex().gap_1().child(data_ui::section("FORMAT", cx)).child(h_flex().gap_1().children(formats.iter().map(|f| {
                    let f = *f;
                    let sel = f == self.format;
                    let b = Button::new(SharedString::from(format!("fmt-{}", f.extension()))).small().label(fmt_label(f));
                    let b = if sel { b.primary() } else { b.outline() };
                    b.on_click(cx.listener(move |this, _, _, cx| {
                        this.format = f;
                        cx.notify();
                    }))
                }))),
            )
            .when(matches!(self.format, ExportFormat::Csv | ExportFormat::Tsv), |el| {
                el.child(Checkbox::new("exp-header").label("Include header row").checked(self.header).on_click(cx.listener(|this, v: &bool, _, cx| {
                    this.header = *v;
                    cx.notify();
                })))
            })
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .justify_between()
                            .child(data_ui::section(format!("COLUMNS · {}/{}", self.selected.iter().filter(|s| **s).count(), self.selected.len()), cx))
                            .child(Button::new("exp-all").small().ghost().label(if all { "None" } else { "All" }).on_click(cx.listener(move |this, _, _, cx| {
                                let v = !all;
                                this.selected.iter_mut().for_each(|s| *s = v);
                                cx.notify();
                            }))),
                    )
                    .child(
                        div()
                            .id("exp-cols")
                            .max_h(u(220.))
                            .overflow_y_scroll()
                            .p_2()
                            .rounded(u(5.))
                            .border_1()
                            .border_color(theme.border)
                            .child(h_flex().flex_wrap().gap_x_4().gap_y_1().children(self.src.columns.iter().enumerate().map(|(i, c)| {
                                Checkbox::new(SharedString::from(format!("exp-col-{i}"))).label(c.clone()).checked(self.selected[i]).on_click(cx.listener(
                                    move |this, v: &bool, _, cx| {
                                        this.selected[i] = *v;
                                        cx.notify();
                                    },
                                ))
                            }))),
                    ),
            )
            .child(data_ui::muted(
                if self.src.page.is_some() { "Exports every row matching the current filters (all pages)." } else { "Runs the query again and exports all rows." },
                cx,
            ))
            .when_some(self.error.clone(), |el, e| el.child(data_ui::error_box(e, cx)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("exp-cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("exp-run")
                            .primary()
                            .icon(Icon::new(DIcon::Download))
                            .label("Export…")
                            .loading(self.running)
                            .disabled(!self.selected.iter().any(|s| *s))
                            .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
                    ),
            )
    }
}

pub fn open_export_dialog(src: ExportSource, window: &mut Window, cx: &mut App) {
    let n = src.columns.len();
    let title: SharedString = format!("Export {}", src.name).into();
    let view = cx.new(|_| ExportView { src, format: ExportFormat::Csv, header: true, selected: vec![true; n], running: false, error: None });
    window.open_dialog(cx, move |d, _, _| d.title(title.clone()).w(px(560.)).child(view.clone()));
}

// ---- find in database ----------------------------------------------------------------------

type FindOpen = Rc<dyn Fn(TableRef, String, &mut Window, &mut App)>;

pub struct FindView {
    conn_id: String,
    schema: String,
    driver: Driver,
    input: Entity<InputState>,
    mode: &'static str,
    case_sensitive: bool,
    search_id: Option<String>,
    progress: Option<FindProgress>,
    results: Vec<FindResult>,
    error: Option<String>,
    /// The last search: term, mode and case sensitivity (the controls may change afterwards).
    term: String,
    term_mode: &'static str,
    term_case: bool,
    on_open: FindOpen,
    _sub: Subscription,
}

impl FindView {
    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let term = self.input.read(cx).value().trim().to_string();
        if term.is_empty() {
            return;
        }
        self.cancel(cx);
        let id = uuid::Uuid::new_v4().to_string();
        let req = FindRequest {
            conn_id: self.conn_id.clone(),
            search_id: id.clone(),
            schema: self.schema.clone(),
            tables: Vec::new(),
            term: term.clone(),
            mode: self.mode.into(),
            case_sensitive: self.case_sensitive,
            limit_per_table: 50,
        };
        self.term = term;
        self.term_mode = self.mode;
        self.term_case = self.case_sensitive;
        self.search_id = Some(id.clone());
        self.results.clear();
        self.error = None;
        self.progress = None;
        cx.notify();
        let (tx, rx) = async_channel::unbounded::<FindProgress>();
        let task = state::run(cx, move |core| core.find_in_database(&req, &mut |p| {
            let _ = tx.try_send(p);
        }));
        let pid = id.clone();
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(p) = rx.recv().await {
                if this.update(cx, |this, cx| {
                    // a newer search replaced this one
                    if this.search_id.as_deref() != Some(pid.as_str()) {
                        return;
                    }
                    this.progress = Some(p);
                    cx.notify();
                })
                .is_err()
                {
                    return;
                }
            }
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                // a canceled search that still finished must not touch a newer one
                if this.search_id.as_deref() != Some(id.as_str()) {
                    return;
                }
                this.search_id = None;
                match res {
                    Ok(r) => this.results = r,
                    Err(e) if e.code == dbviewer_core::ErrorCode::Canceled => {}
                    Err(e) => this.error = Some(e.message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.search_id.take() {
            state::run(cx, move |core| core.cancel_query(&id)).detach();
            cx.notify();
        }
    }

    fn open(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = self.results.get(ix) else { return };
        // the same condition the search used (term quoted for the dialect, LIKE wildcards escaped)
        let conds: Vec<String> = r
            .matched_columns
            .iter()
            .map(|c| sqltext::find_filter(self.driver, c, self.term_mode, &self.term, self.term_case))
            .collect();
        let table = TableRef { conn_id: self.conn_id.clone(), schema: if r.schema.is_empty() { self.schema.clone() } else { r.schema.clone() }, table: r.table.clone() };
        let w = conds.join(" OR ");
        window.close_dialog(cx);
        (self.on_open)(table, w, window, cx);
    }
}

impl Render for FindView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let running = self.search_id.is_some();
        let modes = [("contains", "Contains"), ("exact", "Exact"), ("starts_with", "Starts with")];
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(frame(cx).flex_1().px_1().child(Input::new(&self.input).appearance(false)))
                    .child(if running {
                        Button::new("find-stop").icon(Icon::new(DIcon::Stop)).label("Stop").on_click(cx.listener(|this, _, _, cx| this.cancel(cx)))
                    } else {
                        Button::new("find-run").primary().icon(Icon::new(DIcon::Search)).label("Search").on_click(cx.listener(|this, _, window, cx| this.run(window, cx)))
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .children(modes.iter().map(|(m, l)| {
                        let m = *m;
                        let b = Button::new(SharedString::from(format!("mode-{m}"))).small().label(*l);
                        let b = if self.mode == m { b.primary() } else { b.ghost() };
                        b.on_click(cx.listener(move |this, _, _, cx| {
                            this.mode = m;
                            cx.notify();
                        }))
                    }))
                    .child(Checkbox::new("find-case").label("Case sensitive").checked(self.case_sensitive).on_click(cx.listener(|this, v: &bool, _, cx| {
                        this.case_sensitive = *v;
                        cx.notify();
                    }))),
            )
            .when_some(self.progress.clone().filter(|_| running), |el, p| {
                el.child(data_ui::muted(format!("Searching {} · {}/{} tables · {} with matches", p.table, p.done, p.total, p.hits), cx))
            })
            .when_some(self.error.clone(), |el, e| el.child(data_ui::error_box(e, cx)))
            .child(
                v_flex()
                    .id("find-results")
                    .h(u(280.))
                    .overflow_y_scroll()
                    .rounded(u(5.))
                    .border_1()
                    .border_color(theme.border)
                    .when(self.results.is_empty() && !running, |el| {
                        el.child(div().p_3().child(data_ui::muted(if self.term.is_empty() { "Search every text column of this schema." } else { "No matches." }, cx)))
                    })
                    .children(self.results.iter().enumerate().map(|(i, r)| {
                        let hover = theme.list_hover;
                        // a table whose search query failed: shown with its error, not openable
                        if !r.result.error.is_empty() {
                            return h_flex()
                                .id(i)
                                .px_3()
                                .py(u(6.))
                                .gap_2()
                                .border_b_1()
                                .border_color(theme.border)
                                .child(Icon::new(DIcon::Table).small().text_color(theme.muted_foreground))
                                .child(div().text_size(u(13.)).child(r.table.clone()))
                                .child(div().truncate().text_size(u(12.)).text_color(theme.danger).child(format!("search failed: {}", r.result.error.lines().next().unwrap_or(""))));
                        }
                        h_flex()
                            .id(i)
                            .px_3()
                            .py(u(6.))
                            .gap_2()
                            .justify_between()
                            .border_b_1()
                            .border_color(theme.border)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .min_w_0()
                                    .child(Icon::new(DIcon::Table).small().text_color(theme.muted_foreground))
                                    .child(div().text_size(u(13.)).child(r.table.clone()))
                                    .child(div().truncate().text_size(u(12.)).text_color(theme.muted_foreground).child(r.matched_columns.join(", "))),
                            )
                            .child(div().flex_none().text_size(u(12.)).text_color(theme.muted_foreground).child(format!(
                                "{}{}",
                                r.result.rows.len(),
                                if r.result.has_more { "+" } else { "" }
                            )))
                            .on_click(cx.listener(move |this, _, window, cx| this.open(i, window, cx)))
                    })),
            )
    }
}

pub fn open_find_dialog(
    conn_id: String,
    schema: String,
    driver: Driver,
    window: &mut Window,
    cx: &mut App,
    on_open: impl Fn(TableRef, String, &mut Window, &mut App) + 'static,
) {
    let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find a value in every table…"));
    input.update(cx, |s, cx| s.focus(window, cx));
    let on_open: FindOpen = Rc::new(on_open);
    let view = cx.new(|cx| {
        let sub = cx.subscribe_in(&input, window, |this: &mut FindView, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.run(window, cx);
            }
        });
        FindView {
            conn_id,
            schema: schema.clone(),
            driver,
            input,
            mode: "contains",
            case_sensitive: false,
            search_id: None,
            progress: None,
            results: Vec::new(),
            error: None,
            term: String::new(),
            term_mode: "contains",
            term_case: false,
            on_open,
            _sub: sub,
        }
    });
    let title: SharedString = format!("Find in {}", if schema.is_empty() { "database".to_string() } else { schema }).into();
    let v2 = view.clone();
    window.open_dialog(cx, move |d, _, _| {
        let v3 = v2.clone();
        d.title(title.clone()).w(px(640.)).child(view.clone()).on_close(move |_, _, cx| v3.update(cx, |v, cx| v.cancel(cx)))
    });
}
