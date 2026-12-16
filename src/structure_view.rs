//! Structure tab: columns, indexes, foreign keys (out + referenced by), triggers and DDL, with
//! staged structure edits (add / rename / drop column, drop index) applied after a SQL preview.
//! OWNER: data agent.
use dbviewer_core::{ColumnDef, Driver, StructureChange, TableKind, TableRef, TableStructure};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
#[allow(unused_imports)]
use crate::theme::u;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex};

use crate::data_dialogs;
use crate::data_ui::{self, DIcon};
use crate::state;
use crate::views::ViewEvent;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Columns,
    Indexes,
    Keys,
    Triggers,
    Ddl,
}

struct Rename {
    col: String,
    input: Entity<InputState>,
    _sub: Subscription,
}

struct AddForm {
    name: Entity<InputState>,
    ty: Entity<InputState>,
    default: Entity<InputState>,
    nullable: bool,
}

pub struct StructureView {
    table: TableRef,
    focus: FocusHandle,
    driver: Driver,
    read_only: bool,
    st: Option<TableStructure>,
    error: Option<String>,
    loading: bool,
    tab: Tab,
    ddl: Entity<EditorState>,
    change: StructureChange,
    rename: Option<Rename>,
    add: Option<AddForm>,
}

impl EventEmitter<ViewEvent> for StructureView {}

impl Focusable for StructureView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl StructureView {
    pub fn new(table: TableRef, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ddl = cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(true).folding(true).soft_wrap(false));
        let change = StructureChange { conn_id: table.conn_id.clone(), schema: table.schema.clone(), table: table.table.clone(), ..Default::default() };
        let mut this = StructureView {
            table,
            focus: cx.focus_handle(),
            driver: Driver::Postgres,
            read_only: false,
            st: None,
            error: None,
            loading: true,
            tab: Tab::Columns,
            ddl,
            change,
            rename: None,
            add: None,
        };
        this.load(window, cx);
        this
    }

    pub fn title(&self) -> SharedString {
        format!("{} · structure", self.table.table).into()
    }

    pub fn is_dirty(&self) -> bool {
        self.change_count() > 0
    }

    pub fn status_text(&self) -> Option<SharedString> {
        let st = self.st.as_ref()?;
        let mut parts = vec![
            data_ui::plural(st.columns.len() as i64, "column", "columns"),
            data_ui::plural(st.indexes.len() as i64, "index", "indexes"),
        ];
        if st.table.est_rows >= 0 {
            parts.push(format!("~{} rows", data_ui::fmt_count(st.table.est_rows)));
        }
        if st.table.size_bytes >= 0 {
            parts.push(fmt_bytes(st.table.size_bytes));
        }
        Some(parts.join(" · ").into())
    }

    fn change_count(&self) -> usize {
        self.change.drop_columns.len() + self.change.rename_columns.len() + self.change.drop_indexes.len() + self.change.add_columns.len()
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let t = self.table.clone();
        self.loading = true;
        let task = state::run(cx, move |core| {
            let cfg = core.get_connection(&t.conn_id).ok();
            let driver = core.driver_of(&t.conn_id).unwrap_or_default();
            (cfg.map(|c| c.read_only).unwrap_or(false), driver, core.table_structure(&t.conn_id, &t.schema, &t.table))
        });
        cx.spawn_in(window, async move |this, cx| {
            let (ro, driver, res) = task.await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                this.read_only = ro;
                this.driver = driver;
                match res {
                    Ok(st) => {
                        let ddl = st.ddl.clone();
                        this.ddl.update(cx, |e, cx| e.set_value(ddl, window, cx));
                        this.st = Some(st);
                        this.error = None;
                    }
                    Err(e) => this.error = Some(e.message),
                }
                cx.emit(ViewEvent::TitleChanged);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn staged(&mut self, cx: &mut Context<Self>) {
        cx.emit(ViewEvent::TitleChanged);
        cx.notify();
    }

    fn toggle_drop_column(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(i) = self.change.drop_columns.iter().position(|c| c == name) {
            self.change.drop_columns.remove(i);
        } else {
            self.change.drop_columns.push(name.to_string());
            self.change.rename_columns.remove(name);
        }
        self.staged(cx);
    }

    fn toggle_drop_index(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(i) = self.change.drop_indexes.iter().position(|c| c == name) {
            self.change.drop_indexes.remove(i);
        } else {
            self.change.drop_indexes.push(name.to_string());
        }
        self.staged(cx);
    }

    fn start_rename(&mut self, col: &str, window: &mut Window, cx: &mut Context<Self>) {
        // DROP runs before RENAME: renaming a column staged for dropping would fail mid-apply
        if self.change.drop_columns.iter().any(|c| c == col) {
            return;
        }
        let current = self.change.rename_columns.get(col).cloned().unwrap_or_else(|| col.to_string());
        let input = cx.new(|cx| InputState::new(window, cx).default_value(current));
        let col_name = col.to_string();
        let sub = cx.subscribe_in(&input, window, move |this, input, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                let v = input.read(cx).value().trim().to_string();
                if v.is_empty() || v == col_name {
                    this.change.rename_columns.remove(&col_name);
                } else {
                    this.change.rename_columns.insert(col_name.clone(), v);
                }
                this.rename = None;
                this.staged(cx);
            }
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        self.rename = Some(Rename { col: col.to_string(), input, _sub: sub });
        cx.notify();
    }

    fn open_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("column_name"));
        let ty = cx.new(|cx| InputState::new(window, cx).placeholder("varchar(255)"));
        let default = cx.new(|cx| InputState::new(window, cx).placeholder("default (SQL)"));
        name.update(cx, |s, cx| s.focus(window, cx));
        self.add = Some(AddForm { name, ty, default, nullable: true });
        cx.notify();
    }

    fn stage_add(&mut self, cx: &mut Context<Self>) {
        let Some(f) = &self.add else { return };
        let name = f.name.read(cx).value().trim().to_string();
        let ty = f.ty.read(cx).value().trim().to_string();
        if name.is_empty() || ty.is_empty() {
            return;
        }
        let default = f.default.read(cx).value().trim().to_string();
        self.change.add_columns.push(ColumnDef { name, type_name: ty, nullable: f.nullable, default: (!default.is_empty()).then_some(default), after: String::new() });
        self.add = None;
        self.staged(cx);
    }

    fn discard(&mut self, cx: &mut Context<Self>) {
        self.change.drop_columns.clear();
        self.change.drop_indexes.clear();
        self.change.rename_columns.clear();
        self.change.add_columns.clear();
        self.add = None;
        self.rename = None;
        self.staged(cx);
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let change = self.change.clone();
        let preview = change.clone();
        let task = state::run(cx, move |core| core.preview_structure_changes(&preview));
        let weak = cx.entity().downgrade();
        cx.spawn_in(window, async move |_, cx| {
            let res = task.await;
            cx.update(|window, cx| match res {
                // Apply clicked again while the confirmation is open: one dialog, so one run
                Ok(_) if window.has_active_dialog(cx) => {}
                Ok(stmts) => {
                    let sql = stmts.iter().map(|s| format!("{};", s.trim_end_matches(';'))).collect::<Vec<_>>().join("\n");
                    let n = stmts.len();
                    data_dialogs::confirm_sql(
                        "Apply structure changes",
                        format!("{} will change the table structure. This cannot be undone.", data_ui::plural(n as i64, "statement", "statements")),
                        sql,
                        true,
                        window,
                        cx,
                        move |window, cx| {
                            let change = change.clone();
                            let weak = weak.clone();
                            let task = state::run(cx, move |core| core.apply_structure_changes(&change));
                            window
                                .spawn(cx, async move |cx| {
                                    let res = task.await;
                                    cx.update(|window, cx| {
                                        weak.update(cx, |this, cx| match res {
                                            Ok(r) if r.ok => {
                                                this.discard(cx);
                                                this.load(window, cx);
                                                cx.emit(ViewEvent::SchemaChanged { conn_id: this.table.conn_id.clone(), schema: this.table.schema.clone() });
                                                window.push_notification(gpui_component::notification::Notification::success("Structure updated"), cx);
                                            }
                                            Ok(r) => this.error = Some(r.error),
                                            Err(e) => this.error = Some(e.message),
                                        })
                                        .ok();
                                    })
                                    .ok();
                                })
                                .detach();
                        },
                    );
                }
                Err(e) => window.push_notification(format!("Cannot preview: {e}"), cx),
            })
            .ok();
        })
        .detach();
    }

    // ---- rendering -----------------------------------------------------------------------

    fn tab_button(&self, tab: Tab, label: &'static str, count: Option<usize>, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let sel = self.tab == tab;
        let hover = theme.foreground;
        h_flex()
            .id(label)
            .h_full()
            .px_3()
            .gap_1p5()
            .items_center()
            .text_size(u(13.5))
            .cursor_pointer()
            .border_b_2()
            .border_color(if sel { theme.primary } else { transparent_black() })
            .text_color(if sel { theme.foreground } else { theme.muted_foreground })
            .hover(move |s| s.text_color(hover))
            .child(label)
            .when_some(count.filter(|c| *c > 0), |el, c| el.child(div().text_size(u(12.)).text_color(theme.muted_foreground).child(c.to_string())))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.tab = tab;
                cx.notify();
            }))
    }

    fn header_row(cols: &[(&'static str, Rems)], cx: &App) -> Div {
        let theme = cx.theme();
        h_flex()
            .h(u(32.))
            .px_3()
            .flex_none()
            .bg(data_ui::recessed(cx))
            .border_b_1()
            .border_color(theme.border)
            .text_size(u(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .children(cols.iter().map(|(l, w)| if *w == u(0.) { div().flex_1().min_w_0().child(*l) } else { div().w(*w).flex_none().child(*l) }))
    }

    fn render_columns(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(st) = self.st.as_ref() else { return div().into_any_element() };
        let theme = cx.theme().clone();
        let mono = theme.mono_font_family.clone();
        let editable = !self.read_only && st.table.kind == TableKind::Table;
        let cols = [("#", u(40.)), ("Name", u(220.)), ("Type", u(200.)), ("Null", u(60.)), ("Default", u(200.)), ("Key", u(150.)), ("Comment", u(0.)), ("", u(76.))];
        let mut list = v_flex().child(Self::header_row(&cols, cx));
        for c in &st.columns {
            let dropped = self.change.drop_columns.contains(&c.name);
            let renamed = self.change.rename_columns.get(&c.name).cloned();
            let renaming = self.rename.as_ref().filter(|r| r.col == c.name).map(|r| r.input.clone());
            let name = c.name.clone();
            let name2 = c.name.clone();
            let key = {
                let mut k = Vec::new();
                if c.pk {
                    k.push("PK".to_string());
                }
                if c.auto_increment {
                    k.push("auto".into());
                }
                if let Some(fk) = &c.fk {
                    k.push(format!("→ {}.{}", fk.table, fk.column));
                }
                k.join(" ")
            };
            let fk = c.fk.clone();
            let conn = self.table.conn_id.clone();
            let schema = self.table.schema.clone();
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("col-{}", c.name)))
                    .group("colrow")
                    .h(u(34.))
                    .px_3()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .text_size(u(13.5))
                    .when(dropped, |el| el.bg(theme.red.opacity(0.07)).line_through().text_color(theme.muted_foreground))
                    .when(renamed.is_some(), |el| el.bg(theme.yellow.opacity(0.07)))
                    .child(div().w(u(40.)).text_color(theme.muted_foreground).font_family(mono.clone()).text_size(u(12.5)).child(c.ordinal.to_string()))
                    .child(
                        h_flex()
                            .w(u(220.))
                            .gap_1p5()
                            .items_center()
                            .when(c.pk, |el| el.child(Icon::new(DIcon::Key).small().text_color(theme.yellow)))
                            .child(match renaming {
                                Some(input) => div()
                                    .w(u(180.))
                                    .rounded(u(4.))
                                    .border_1()
                                    .border_color(theme.primary)
                                    .bg(data_ui::recessed(cx))
                                    .child(Input::new(&input).appearance(false).small())
                                    .into_any_element(),
                                None => match &renamed {
                                    Some(n) => h_flex()
                                        .gap_1()
                                        .child(div().line_through().text_color(theme.muted_foreground).child(c.name.clone()))
                                        .child(div().text_color(theme.yellow).child(format!("→ {n}")))
                                        .into_any_element(),
                                    None => div().font_weight(FontWeight::MEDIUM).child(c.name.clone()).into_any_element(),
                                },
                            }),
                    )
                    .child(div().w(u(200.)).truncate().font_family(mono.clone()).text_size(u(13.)).text_color(theme.blue_light).child(c.type_name.clone()))
                    .child(div().w(u(60.)).text_color(theme.muted_foreground).child(if c.nullable { "yes" } else { "no" }))
                    .child(div().w(u(200.)).truncate().font_family(mono.clone()).text_size(u(13.)).text_color(theme.muted_foreground).child(c.default.clone().unwrap_or_default()))
                    .child(
                        div()
                            .id(SharedString::from(format!("key-{}", c.name)))
                            .w(u(150.))
                            .truncate()
                            .text_size(u(12.5))
                            .text_color(if fk.is_some() { theme.link } else { theme.muted_foreground })
                            .when(fk.is_some(), |el| el.cursor_pointer())
                            .child(key)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                if let Some(fk) = &fk {
                                    let schema = if fk.schema.is_empty() { schema.clone() } else { fk.schema.clone() };
                                    cx.emit(ViewEvent::OpenStructure(TableRef { conn_id: conn.clone(), schema, table: fk.table.clone() }));
                                }
                            })),
                    )
                    .child(div().flex_1().min_w_0().truncate().text_color(theme.muted_foreground).child(c.comment.clone()))
                    .child(h_flex().w(u(76.)).justify_end().invisible().group_hover("colrow", |s| s.visible()).when(editable, |el| {
                        el.child(
                            data_ui::icon_button(SharedString::from(format!("ren-{}", c.name)), DIcon::Pen, "Rename")
                                .on_click(cx.listener(move |this, _, window, cx| this.start_rename(&name, window, cx))),
                        )
                        .child(
                            data_ui::icon_button(SharedString::from(format!("drop-{}", c.name)), if dropped { DIcon::Undo } else { DIcon::Trash }, if dropped { "Keep" } else { "Drop column" })
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_drop_column(&name2, cx))),
                        )
                    })),
            );
        }
        for (i, a) in self.change.add_columns.iter().enumerate() {
            list = list.child(
                h_flex()
                    .h(u(34.))
                    .px_3()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .bg(theme.green.opacity(0.07))
                    .text_size(u(13.5))
                    .child(div().w(u(40.)).text_color(theme.green).child("+"))
                    .child(div().w(u(220.)).font_weight(FontWeight::MEDIUM).child(a.name.clone()))
                    .child(div().w(u(200.)).font_family(mono.clone()).text_size(u(13.)).text_color(theme.blue_light).child(a.type_name.clone()))
                    .child(div().w(u(60.)).text_color(theme.muted_foreground).child(if a.nullable { "yes" } else { "no" }))
                    .child(div().w(u(200.)).font_family(mono.clone()).text_size(u(13.)).text_color(theme.muted_foreground).child(a.default.clone().unwrap_or_default()))
                    .child(div().flex_1())
                    .child(data_ui::icon_button(("rm-add", i), DIcon::X, "Remove").on_click(cx.listener(move |this, _, _, cx| {
                        if i < this.change.add_columns.len() {
                            this.change.add_columns.remove(i);
                        }
                        this.staged(cx);
                    }))),
            );
        }
        if editable {
            list = list.child(match &self.add {
                Some(f) => {
                    let field = |input: &Entity<InputState>, w: Rems| {
                        div().w(w).rounded(u(4.)).border_1().border_color(theme.border).bg(data_ui::recessed(cx)).child(Input::new(input).appearance(false).small())
                    };
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .child(field(&f.name, u(200.)))
                        .child(field(&f.ty, u(180.)))
                        .child(Checkbox::new("add-null").label("Nullable").checked(f.nullable).on_click(cx.listener(|this, v: &bool, _, cx| {
                            if let Some(f) = this.add.as_mut() {
                                f.nullable = *v;
                            }
                            cx.notify();
                        })))
                        .child(field(&f.default, u(180.)))
                        .child(Button::new("add-ok").small().primary().label("Add").on_click(cx.listener(|this, _, _, cx| this.stage_add(cx))))
                        .child(Button::new("add-cancel").small().ghost().label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                            this.add = None;
                            cx.notify();
                        })))
                        .into_any_element()
                }
                None => h_flex()
                    .px_2()
                    .py_2()
                    .child(Button::new("add-col").small().ghost().icon(Icon::new(DIcon::Plus)).label("Add column").on_click(cx.listener(|this, _, window, cx| this.open_add(window, cx))))
                    .into_any_element(),
            });
        }
        list.into_any_element()
    }

    fn render_indexes(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(st) = self.st.as_ref() else { return div().into_any_element() };
        let theme = cx.theme().clone();
        let mono = theme.mono_font_family.clone();
        let editable = !self.read_only;
        let cols = [("Name", u(260.)), ("Columns", u(0.)), ("Kind", u(120.)), ("Method", u(100.)), ("", u(44.))];
        let mut list = v_flex().child(Self::header_row(&cols, cx));
        if st.indexes.is_empty() {
            list = list.child(div().p_3().child(data_ui::muted("No indexes.", cx)));
        }
        for ix in &st.indexes {
            let dropped = self.change.drop_indexes.contains(&ix.name);
            let name = ix.name.clone();
            let kind = if ix.primary { "primary" } else if ix.unique { "unique" } else { "index" };
            let can_drop = editable && !ix.primary && !ix.constraint;
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("ix-{}", ix.name)))
                    .group("ixrow")
                    .min_h(u(34.))
                    .px_3()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .text_size(u(13.5))
                    .when(dropped, |el| el.bg(theme.red.opacity(0.07)).line_through().text_color(theme.muted_foreground))
                    .child(div().w(u(260.)).truncate().font_weight(FontWeight::MEDIUM).child(ix.name.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(mono.clone())
                            .text_size(u(13.))
                            .child(if ix.where_clause.is_empty() { ix.columns.join(", ") } else { format!("{}  WHERE {}", ix.columns.join(", "), ix.where_clause) }),
                    )
                    .child(div().w(u(120.)).text_color(if ix.primary { theme.yellow } else { theme.muted_foreground }).child(kind))
                    .child(div().w(u(100.)).text_color(theme.muted_foreground).child(ix.method.clone()))
                    .child(h_flex().w(u(44.)).justify_end().invisible().group_hover("ixrow", |s| s.visible()).when(can_drop, |el| {
                        el.child(
                            data_ui::icon_button(SharedString::from(format!("dropix-{}", ix.name)), if dropped { DIcon::Undo } else { DIcon::Trash }, if dropped { "Keep" } else { "Drop index" })
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_drop_index(&name, cx))),
                        )
                    })),
            );
        }
        list.into_any_element()
    }

    fn render_keys(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(st) = self.st.as_ref() else { return div().into_any_element() };
        let theme = cx.theme().clone();
        let mono = theme.mono_font_family.clone();
        let mut out = v_flex().gap_4().p_3();
        for (title, fks, incoming) in [("References", &st.foreign_keys, false), ("Referenced by", &st.referenced_by, true)] {
            let mut sec = v_flex().gap_1().child(data_ui::section(format!("{} · {}", title.to_uppercase(), fks.len()), cx));
            if fks.is_empty() {
                sec = sec.child(data_ui::muted(if incoming { "No other table points here." } else { "No foreign keys." }, cx));
            }
            for (i, fk) in fks.iter().enumerate() {
                let (target_table, target_schema) = if incoming { (fk.table.clone(), fk.schema.clone()) } else { (fk.ref_table.clone(), fk.ref_schema.clone()) };
                let conn = self.table.conn_id.clone();
                let schema = if target_schema.is_empty() { self.table.schema.clone() } else { target_schema };
                let text = if incoming {
                    format!("{}({})  →  {}", fk.table, fk.columns.join(", "), fk.ref_columns.join(", "))
                } else {
                    format!("{}  →  {}({})", fk.columns.join(", "), fk.ref_table, fk.ref_columns.join(", "))
                };
                let hover = theme.list_hover;
                sec = sec.child(
                    h_flex()
                        .id(SharedString::from(format!("fk-{title}-{i}")))
                        .px_3()
                        .py(u(8.))
                        .gap_3()
                        .rounded(u(5.))
                        .border_1()
                        .border_color(theme.border)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .child(Icon::new(DIcon::Link).small().text_color(theme.blue))
                        .child(div().flex_1().min_w_0().truncate().font_family(mono.clone()).text_size(u(13.)).child(text))
                        .child(div().text_size(u(12.)).text_color(theme.muted_foreground).child(fk.name.clone()))
                        .when(!fk.on_delete.is_empty(), |el| el.child(div().text_size(u(12.)).text_color(theme.muted_foreground).child(format!("ON DELETE {}", fk.on_delete))))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(ViewEvent::OpenTable(TableRef { conn_id: conn.clone(), schema: schema.clone(), table: target_table.clone() }))
                        })),
                );
            }
            out = out.child(sec);
        }
        out.into_any_element()
    }

    fn render_triggers(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(st) = self.st.as_ref() else { return div().into_any_element() };
        let theme = cx.theme().clone();
        let mut out = v_flex().gap_3().p_3();
        if st.triggers.is_empty() {
            out = out.child(data_ui::muted("No triggers.", cx));
        }
        for (i, t) in st.triggers.iter().enumerate() {
            out = out.child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_size(u(13.5))
                            .child(div().font_weight(FontWeight::MEDIUM).child(t.name.clone()))
                            .child(div().text_color(theme.muted_foreground).child(format!("{} {}", t.timing, t.event))),
                    )
                    .child(
                        gpui_component::text::TextView::markdown(("trg", i), format!("```sql\n{}\n```", t.definition.trim()))
                            .style(crate::console_blocks::md_style(cx))
                            .selectable(true),
                    ),
            );
        }
        out.into_any_element()
    }
}

fn fmt_bytes(b: i64) -> String {
    let b = b as f64;
    if b < 1024. {
        format!("{b} B")
    } else if b < 1024. * 1024. {
        format!("{:.1} KB", b / 1024.)
    } else if b < 1024. * 1024. * 1024. {
        format!("{:.1} MB", b / 1024. / 1024.)
    } else {
        format!("{:.2} GB", b / 1024. / 1024. / 1024.)
    }
}

impl Render for StructureView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = window;
        let n_changes = self.change_count();
        let (nc, ni, nk, nt) = self
            .st
            .as_ref()
            .map(|s| (s.columns.len(), s.indexes.len(), s.foreign_keys.len() + s.referenced_by.len(), s.triggers.len()))
            .unwrap_or_default();
        let tabs = h_flex()
            .h(u(40.))
            .flex_none()
            .px_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(self.tab_button(Tab::Columns, "Columns", Some(nc), cx))
            .child(self.tab_button(Tab::Indexes, "Indexes", Some(ni), cx))
            .child(self.tab_button(Tab::Keys, "Foreign keys", Some(nk), cx))
            .child(self.tab_button(Tab::Triggers, "Triggers", Some(nt), cx))
            .child(self.tab_button(Tab::Ddl, "DDL", None, cx))
            .child(div().flex_1())
            .when(n_changes > 0, |el| {
                el.child(div().px_2().text_size(u(13.)).text_color(cx.theme().yellow).child(data_ui::plural(n_changes as i64, "change", "changes")))
                    .child(Button::new("st-discard").small().ghost().label("Discard").on_click(cx.listener(|this, _, _, cx| this.discard(cx))))
                    .child(Button::new("st-apply").small().primary().label("Preview & apply…").on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))))
                    .child(data_ui::vsep(cx))
            })
            .when(self.read_only, |el| {
                el.child(
                    h_flex()
                        .gap_1p5()
                        .px_2()
                        .text_size(u(13.))
                        .text_color(cx.theme().warning)
                        .child(Icon::new(DIcon::Lock).small())
                        .child("Read-only"),
                )
            })
            .child(
                data_ui::icon_button("st-data", DIcon::Table, "Open data").on_click(cx.listener(|this, _, _, cx| cx.emit(ViewEvent::OpenTable(this.table.clone())))),
            )
            .child(data_ui::icon_button("st-refresh", DIcon::Refresh, "Reload").disabled(self.loading).on_click(cx.listener(|this, _, window, cx| this.load(window, cx))));
        let body: AnyElement = if let Some(e) = self.error.clone().filter(|_| self.st.is_none()) {
            div().p_3().child(data_ui::error_box(e, cx)).into_any_element()
        } else if self.st.is_none() {
            div().p_3().child(data_ui::muted("Loading…", cx)).into_any_element()
        } else {
            match self.tab {
                Tab::Columns => self.render_columns(cx),
                Tab::Indexes => self.render_indexes(cx),
                Tab::Keys => self.render_keys(cx),
                Tab::Triggers => self.render_triggers(cx),
                Tab::Ddl => div()
                    .size_full()
                    .bg(data_ui::recessed(cx))
                    .child(Editor::new(&self.ddl).readonly(true).bordered(false).appearance(false).h(relative(1.)))
                    .into_any_element(),
            }
        };
        let error_line = self.error.clone().filter(|_| self.st.is_some());
        v_flex()
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().background)
            .child(tabs)
            .when_some(error_line, |el, e| el.child(div().p_2().child(data_ui::error_box(e, cx))))
            .child(div().id("st-body").flex_1().min_h_0().overflow_y_scroll().child(body))
    }
}
