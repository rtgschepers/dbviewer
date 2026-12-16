//! Rendering of the console thread: blocks (prompt, SQL + results, AI answer with activity line
//! and SQL card, notes), the Delta-style composer and the empty state. OWNER: data agent.
use dbviewer_core::copy::CopyFormat;
use dbviewer_core::{AiTask, QueryHistory};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
#[allow(unused_imports)]
use crate::theme::u;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::Editor;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::spinner::Spinner;
use gpui_component::text::{TextView, TextViewStyle};
use gpui_component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex};

use crate::console_model::*;
use crate::console_view::{CONTEXT, ClearThread, ConsoleView, FocusComposer, SLASH, StopRunning, ToggleMode};
use crate::data_ui::{self, DIcon};

const MAX_W: Pixels = px(900.);
const GRID_ROWS: f32 = 12.;

/// Markdown style: theme highlighting, recessed code cards.
pub fn md_style(cx: &App) -> TextViewStyle {
    let theme = cx.theme();
    TextViewStyle {
        highlight_theme: theme.highlight_theme.clone(),
        is_dark: true,
        paragraph_gap: rems(0.6),
        code_block: StyleRefinement::default()
            .bg(data_ui::recessed(cx))
            .border_1()
            .border_color(theme.border)
            .rounded(u(6.))
            .px(u(12.))
            .py(u(10.))
            .font_family(theme.mono_font_family.clone())
            .text_size(u(13.)),
        table_head: StyleRefinement::default().bg(data_ui::recessed(cx)).text_color(theme.muted_foreground),
        ..Default::default()
    }
}

fn sql_md(sql: &str) -> String {
    format!("```sql\n{}\n```", sql.trim())
}

/// "Claude · haiku" (Claude is the only provider; "" = its default model).
fn effort_label(effort: &str) -> String {
    match effort {
        "" => "Thinking".to_string(),
        "xhigh" => "Extra high".to_string(),
        e => {
            let mut c = e.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }
    }
}

fn model_label(model: &str) -> String {
    if model.is_empty() { "Claude".to_string() } else { format!("Claude · {model}") }
}

/// Lines of AI SQL shown before "Show all".
const SQL_PREVIEW_LINES: usize = 6;

impl ConsoleView {
    pub(crate) fn render_console(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let bg = theme.background;
        let thread: AnyElement = if self.blocks.is_empty() {
            self.render_empty(cx)
        } else {
            list(self.list.clone(), cx.processor(|this, ix: usize, window, cx| this.render_block(ix, window, cx)))
                .size_full()
                .into_any_element()
        };
        let composer = self.render_composer(window, cx);
        v_flex()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .bg(bg)
            .on_action(cx.listener(|this, _: &ToggleMode, _, cx| this.toggle_mode(cx)))
            .on_action(cx.listener(|this, _: &StopRunning, _, cx| this.stop(cx)))
            .on_action(cx.listener(|this, _: &FocusComposer, window, cx| this.composer.update(cx, |s, cx| s.focus(window, cx))))
            .on_action(cx.listener(|this, _: &ClearThread, window, cx| {
                // /clear can't run while busy: leave the composer alone instead of filling it
                if this.running.is_some() {
                    return;
                }
                this.set_composer("/clear".into(), Some(false), window, cx);
                this.send(window, cx);
            }))
            .child(div().flex_1().min_h_0().w_full().child(thread))
            .child(composer)
            .into_any_element()
    }

    fn render_empty(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        // a few useful commands; no-argument ones run on click, the rest go into the composer
        const IDEAS: [(&str, &str, bool); 4] = [
            ("/help", "What the console can do", true),
            ("/history", "Browse earlier queries on this connection", true),
            ("/format", "Format the SQL in the composer", false),
            ("/clear", "Start over with an empty thread", true),
        ];
        let name = if self.conn_name.is_empty() { "your database".to_string() } else { self.conn_name.clone() };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .max_w(u(620.))
                    .px_6()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(DIcon::Sparkles).text_color(theme.primary))
                            .child(div().text_size(u(20.)).font_weight(FontWeight::SEMIBOLD).child(format!("Ask {name}"))),
                    )
                    .child(
                        div()
                            .text_size(u(14.))
                            .text_color(theme.muted_foreground)
                            .child("Type SQL and it runs. Ask in plain words and the AI writes the query for you to run."),
                    )
                    .child(v_flex().pt_2().gap_0p5().children(IDEAS.iter().enumerate().map(|(i, &(cmd, desc, run))| {
                        let hover = theme.secondary_hover;
                        h_flex()
                            .id(("idea", i))
                            .h(u(34.))
                            .px(u(10.))
                            .gap_3()
                            .items_center()
                            .rounded(u(6.))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .child(Icon::new(DIcon::Terminal).small().text_color(theme.muted_foreground))
                            .child(div().w(u(84.)).font_family(theme.mono_font_family.clone()).text_size(u(13.5)).text_color(theme.foreground).child(cmd))
                            .child(div().text_size(u(13.5)).text_color(theme.muted_foreground).child(desc))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if run {
                                    this.set_composer(cmd.to_string(), Some(false), window, cx);
                                    this.send(window, cx);
                                } else {
                                    this.set_composer(format!("{cmd} "), Some(false), window, cx);
                                }
                            }))
                    })))
                    .child(div().pt_1().px(u(10.)).text_size(u(13.)).text_color(theme.muted_foreground.opacity(0.8)).child("Type @ to mention a table, / for all commands.")),
            )
            .into_any_element()
    }

    fn render_block(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(block) = self.blocks.get(ix) else { return div().into_any_element() };
        let id = block.id;
        let content = match &block.kind {
            BlockKind::Prompt(text) => self.render_prompt(id, text, cx),
            BlockKind::Sql(s) => self.render_sql(id, s, window, cx),
            BlockKind::Ai(a) => self.render_ai(id, a, cx),
            BlockKind::Note { text, error } => self.render_note(id, text, *error, cx),
        };
        let last = ix + 1 == self.blocks.len();
        div()
            .w_full()
            .flex()
            .justify_center()
            .px(u(24.))
            .pt(u(if ix == 0 { 20. } else { 7. }))
            .pb(u(if last { 24. } else { 7. }))
            .child(div().w_full().max_w(MAX_W).child(content))
            .into_any_element()
    }

    fn render_prompt(&self, id: BlockId, text: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let t = text.to_string();
        h_flex()
            .id(("prompt", id as usize))
            .group("prompt")
            .w_full()
            .px(u(14.))
            .py(u(10.))
            .gap_2()
            .items_start()
            .rounded(u(8.))
            .border_1()
            .border_color(theme.border)
            .bg(data_ui::raised(cx))
            .child(div().flex_1().min_w_0().text_size(u(14.)).text_color(theme.foreground).child(text.to_string()))
            .child(
                div().invisible().group_hover("prompt", |s| s.visible()).child(
                    data_ui::icon_button(("edit-prompt", id as usize), DIcon::Pen, "Edit and resend")
                        .on_click(cx.listener(move |this, _, window, cx| this.set_composer(t.clone(), Some(false), window, cx))),
                ),
            )
            .into_any_element()
    }

    fn render_note(&self, id: BlockId, text: &str, error: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .gap_2()
            .items_start()
            .text_size(u(13.5))
            .text_color(if error { theme.red_light } else { theme.muted_foreground })
            .child(Icon::new(if error { DIcon::Alert } else { DIcon::Message }).small().mt(u(2.)))
            .child(div().flex_1().min_w_0().child(TextView::markdown(("note", id as usize), text.to_string()).style(md_style(cx)).selectable(true)))
            .into_any_element()
    }

    fn render_sql(&self, id: BlockId, s: &SqlBlock, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let running = s.state == RunState::Running;
        let label = match (s.explain, s.origin) {
            (true, _) => "EXPLAIN",
            (_, Origin::Ai) => "AI query",
            (_, Origin::History) => "From history",
            _ => "SQL",
        };
        let meta: String = if running {
            "Running…".into()
        } else if !s.results.is_empty() {
            let shown: Vec<String> = s.results.iter().filter(|r| r.result.error.is_empty()).map(|r| result_summary(&r.result)).collect();
            shown.join(" · ")
        } else if s.state == RunState::Canceled {
            "Canceled".into()
        } else if !s.saved_summary.is_empty() {
            format!("{} · not kept", s.saved_summary)
        } else {
            String::new()
        };
        let sql = s.sql.clone();
        let sql2 = s.sql.clone();
        let sql3 = s.sql.clone();
        let sql4 = s.sql.clone();
        let collapsed = s.collapsed;
        let header = h_flex()
            .h(u(28.))
            .gap_2()
            .items_center()
            .child(
                Icon::new(if s.origin == Origin::Ai { DIcon::Sparkles } else { DIcon::Terminal })
                    .small()
                    .text_color(if s.origin == Origin::Ai { theme.primary } else { theme.muted_foreground }),
            )
            .child(div().text_size(u(13.)).font_weight(FontWeight::MEDIUM).text_color(theme.muted_foreground).child(label))
            .when(!s.explain, |el| el.child(self.sql_badge(("sql-badge", id as usize), &s.sql, cx)))
            .when(running, |el| el.child(Spinner::new().small().color(theme.muted_foreground)))
            .when(!meta.is_empty(), |el| el.child(div().text_size(u(13.)).text_color(theme.muted_foreground).child(meta)))
            .child(div().flex_1())
            .child(
                h_flex()
                    .gap_0p5()
                    .when(running, |el| {
                        el.child(
                            Button::new(("stop-sql", id as usize))
                                .small()
                                .ghost()
                                .icon(Icon::new(DIcon::Stop))
                                .label("Stop")
                                .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                        )
                    })
                    .when(!running, |el| {
                        el.child(
                            data_ui::icon_button(("rerun", id as usize), DIcon::Play, "Run again")
                                .on_click(cx.listener(move |this, _, window, cx| this.run_sql(sql.clone(), Origin::User, window, cx))),
                        )
                        .child(
                            data_ui::icon_button(("edit-sql", id as usize), DIcon::Pen, "Edit in composer")
                                .on_click(cx.listener(move |this, _, window, cx| this.set_composer(sql2.clone(), Some(true), window, cx))),
                        )
                        .when(!s.explain, |el| {
                            el.child(
                                data_ui::icon_button(("explain", id as usize), DIcon::ListTree, "EXPLAIN")
                                    .on_click(cx.listener(move |this, _, window, cx| this.run_explain(sql3.clone(), window, cx))),
                            )
                        })
                        .child(data_ui::icon_button(("copy-sql", id as usize), DIcon::Copy, "Copy SQL").on_click(move |_, window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(sql4.clone()));
                            window.push_notification("Copied SQL", cx);
                        }))
                        .child(
                            data_ui::icon_button(("collapse", id as usize), if collapsed { DIcon::ChevronRight } else { DIcon::ChevronDown }, "Collapse")
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_collapsed(id, cx))),
                        )
                    }),
            );
        let mut body = v_flex().gap_2().child(header).child(TextView::markdown(("sql", id as usize), sql_md(&s.sql)).style(md_style(cx)).selectable(true).code_block_actions(|_, _, _| div()));
        if !collapsed {
            for el in self.render_results(id, &s.results, false, false, false, cx) {
                body = body.child(el);
            }
        }
        if s.state == RunState::Error && !s.error.is_empty() {
            body = body.child(
                v_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(u(6.))
                    .border_1()
                    .border_color(theme.danger.opacity(0.35))
                    .bg(theme.danger.opacity(0.07))
                    .child(div().text_size(u(13.)).font_family(theme.mono_font_family.clone()).text_color(theme.red_light).child(s.error.clone()))
                    .child(h_flex().gap_1().child(if s.results.is_empty() && is_password_error(&s.error) {
                        let sql = s.sql.clone();
                        Button::new(("connect", id as usize))
                            .small()
                            .icon(Icon::new(DIcon::Play))
                            .label("Connect…")
                            .on_click(cx.listener(move |this, _, window, cx| this.connect_and_retry(None, sql.clone(), window, cx)))
                    } else {
                        Button::new(("fix", id as usize))
                            .small()
                            .icon(Icon::new(DIcon::Wand))
                            .label("Fix with AI")
                            .on_click(cx.listener(move |this, _, window, cx| this.fix(id, window, cx)))
                    })),
            );
        }
        if s.explain && s.state == RunState::Done {
            body = body.child(
                h_flex().child(
                    Button::new(("explain-plan", id as usize))
                        .small()
                        .icon(Icon::new(DIcon::Sparkles))
                        .label("Explain plan")
                        .on_click(cx.listener(move |this, _, window, cx| this.explain_plan(id, window, cx))),
                ),
            );
        }
        body.into_any_element()
    }

    /// Inline grids (or affected-rows lines) of a run. `in_card`: flush inside the AI card;
    /// `dim`: a re-run is in flight, the old rows stay until the new ones arrive.
    fn render_results(&self, id: BlockId, results: &[ResultEntry], in_card: bool, dim: bool, summarize: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let mut out = Vec::new();
        let mut summarize = summarize;
        for (i, r) in results.iter().enumerate() {
            if !r.result.error.is_empty() {
                continue;
            }
            if let Some(grid) = &r.grid {
                let g = grid.read(cx);
                let row_h = g.row_h();
                let hh = g.header_h();
                let h = g.natural_height().min(hh + row_h * GRID_ROWS + px(10.)).max(hh + row_h + px(10.));
                let truncated = r.result.has_more || r.result.truncated;
                let frame = div().h(h).w_full().overflow_hidden().when(dim, |el| el.opacity(0.45)).child(grid.clone());
                out.push(if in_card { frame.border_t_1().border_color(theme.border) } else { frame.rounded(u(6.)).border_1().border_color(theme.border) }.into_any_element());
                out.push(div().when(in_card, |el| el.px(u(6.)).pb(u(4.))).child(self.result_actions(id, i, r, truncated, std::mem::take(&mut summarize), cx)).into_any_element());
            } else if !r.result.has_result_set {
                out.push(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .when(in_card, |el| el.px_3().py_2().border_t_1().border_color(theme.border))
                        .text_size(u(13.))
                        .text_color(theme.green)
                        .child(Icon::new(DIcon::Check).small())
                        .child(result_summary(&r.result))
                        .into_any_element(),
                );
            }
        }
        out
    }

    /// Green "Read-only" or orange "Writes · UPDATE t" (red on red connections), with a tooltip.
    pub(crate) fn sql_badge(&self, id: impl Into<ElementId>, sql: &str, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (writes, label, tip) = sql_badge(self.driver, sql);
        let color = if !writes {
            theme.green
        } else if self.color == dbviewer_core::ConnColor::Red {
            theme.red
        } else {
            crate::theme::conn_color(dbviewer_core::ConnColor::Orange).unwrap_or(theme.warning)
        };
        let tip: SharedString = tip.into();
        div()
            .id(id)
            .flex_none()
            .px(u(6.))
            .py(u(1.))
            .rounded(u(4.))
            .bg(color.opacity(0.14))
            .text_size(u(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(color)
            .child(label)
            .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
            .into_any_element()
    }

    /// Warning pill while the thread's session holds an uncommitted transaction.
    fn tx_badge(&self, cx: &App) -> AnyElement {
        let color = cx.theme().warning;
        div()
            .id("tx-open")
            .flex_none()
            .mr_1()
            .px(u(6.))
            .py(u(1.))
            .rounded(u(4.))
            .border_1()
            .border_color(color.opacity(0.4))
            .bg(color.opacity(0.12))
            .text_size(u(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(color)
            .child("Transaction open")
            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("Run COMMIT or ROLLBACK. Closing the tab rolls it back.").build(window, cx))
            .into_any_element()
    }

    fn result_actions(&self, id: BlockId, i: usize, r: &ResultEntry, truncated: bool, summarize: bool, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.running.is_some();
        let theme = cx.theme();
        let weak = cx.entity().downgrade();
        h_flex()
            .gap_1()
            .items_center()
            .text_size(u(12.5))
            .text_color(theme.muted_foreground)
            .when(summarize, |el| {
                el.child(
                    Button::new(("summarize", id as usize))
                        .small()
                        .ghost()
                        .icon(Icon::new(DIcon::Sparkles))
                        .label("Summarize")
                        .tooltip("Answer the question in one line from these rows")
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| this.summarize(id, window, cx))),
                )
            })
            .when(truncated, |el| el.child(div().px_2().child(format!("First {} rows shown", r.result.rows.len()))))
            .child(div().flex_1())
            .child(
                Button::new(("open-tab", id as usize * 100 + i))
                    .small()
                    .ghost()
                    .icon(Icon::new(DIcon::External))
                    .label("Open in tab")
                    .on_click(cx.listener(move |this, _, _, cx| this.open_result(id, i, cx))),
            )
            .child(Button::new(("copy-as", id as usize * 100 + i)).small().ghost().icon(Icon::new(DIcon::Copy)).label("Copy as").dropdown_menu(move |menu, _, _| {
                let mut menu = menu;
                for (label, f) in [("TSV", CopyFormat::Tsv), ("CSV", CopyFormat::Csv), ("JSON", CopyFormat::Json), ("Markdown", CopyFormat::Markdown)] {
                    let weak = weak.clone();
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        weak.update(cx, |this, cx| this.copy_result(id, i, f, window, cx)).ok();
                    }));
                }
                menu
            }))
            .child(
                Button::new(("export", id as usize * 100 + i))
                    .small()
                    .ghost()
                    .icon(Icon::new(DIcon::Download))
                    .label("Export")
                    .on_click(cx.listener(move |this, _, window, cx| this.export_result(id, i, window, cx))),
            )
            .into_any_element()
    }

    fn render_ai(&self, id: BlockId, a: &AiBlock, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let running = a.state == RunState::Running;
        if a.task == AiTask::Summarize {
            // One-line answer under the query.
            return h_flex()
                .gap_2()
                .items_start()
                .pl(u(2.))
                .child(Icon::new(DIcon::Sparkles).small().text_color(theme.primary).mt(u(3.)))
                .child(if running && a.text.is_empty() {
                    h_flex().gap_2().items_center().text_size(u(13.5)).text_color(theme.muted_foreground).child(Spinner::new().small()).child("Summarizing…").into_any_element()
                } else if !a.error.is_empty() {
                    div().text_size(u(13.)).text_color(theme.muted_foreground).child(format!("Could not summarize: {}", a.error)).into_any_element()
                } else {
                    div().flex_1().min_w_0().text_size(u(14.5)).child(TextView::markdown(("sum", id as usize), a.text.clone()).style(md_style(cx)).selectable(true)).into_any_element()
                })
                .into_any_element();
        }
        let task_label = match a.task {
            AiTask::Fix | AiTask::Explain | AiTask::Convert => Some(a.prompt.clone()),
            _ => None,
        };
        let summary = a.activity_summary();
        let has_activity = !a.activity.is_empty() || !a.thinking.trim().is_empty();
        let expanded = a.expanded;
        let header = h_flex()
            .h(u(24.))
            .gap_2()
            .items_center()
            .text_size(u(13.))
            .text_color(theme.muted_foreground)
            .child(Icon::new(DIcon::Sparkles).small().text_color(theme.primary))
            .child(div().font_weight(FontWeight::MEDIUM).child(model_label(&a.model)))
            .when_some(task_label, |el, t| el.child(div().text_color(theme.foreground).truncate().child(t)))
            .when(running, |el| {
                el.child(Spinner::new().small().color(theme.muted_foreground))
                    .child(div().truncate().child(if a.status.is_empty() { "Thinking…".to_string() } else { a.status.clone() }))
                    .child(div().flex_1())
                    .child(
                        Button::new(("stop-ai", id as usize))
                            .small()
                            .ghost()
                            .icon(Icon::new(DIcon::Stop))
                            .label("Stop")
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                    )
            });
        let mut body = v_flex().gap(u(10.)).child(header);
        if has_activity && !summary.is_empty() {
            let hover = theme.foreground;
            body = body.child(
                h_flex()
                    .id(("activity", id as usize))
                    .gap_1()
                    .items_center()
                    .text_size(u(13.))
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(move |s| s.text_color(hover))
                    .child(Icon::new(if expanded { DIcon::ChevronDown } else { DIcon::ChevronRight }).small())
                    .child(summary)
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_activity(id, cx))),
            );
            if expanded {
                body = body.child(self.render_activity(a, cx));
            }
        }
        if !a.text.trim().is_empty() {
            body = body.child(div().text_size(u(14.)).child(TextView::markdown(("ai", id as usize), a.text.clone()).style(md_style(cx)).selectable(true)));
        }
        if !a.sql.is_empty() {
            body = body.child(self.render_sql_card(id, a, cx));
        }
        if a.state == RunState::Done && a.text.trim().is_empty() && a.sql.is_empty() {
            body = body.child(data_ui::muted("No answer.", cx));
        }
        match a.state {
            RunState::Error => {
                let prompt = a.prompt.clone();
                let task = a.task;
                body = body.child(
                    v_flex().gap_2().child(data_ui::error_box(a.error.clone(), cx)).when(task == AiTask::Ask, |el| {
                        el.child(h_flex().child(
                            Button::new(("retry", id as usize))
                                .small()
                                .icon(Icon::new(DIcon::Refresh))
                                .label("Retry")
                                .on_click(cx.listener(move |this, _, window, cx| this.set_composer(prompt.clone(), Some(false), window, cx))),
                        ))
                    }),
                );
            }
            RunState::Canceled => body = body.child(data_ui::muted("Stopped.", cx)),
            _ => {}
        }
        body.into_any_element()
    }

    fn render_activity(&self, a: &AiBlock, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mono = theme.mono_font_family.clone();
        let mut col = v_flex().ml(u(7.)).pl_3().gap_1p5().border_l_1().border_color(theme.border).text_size(u(13.)).text_color(theme.muted_foreground);
        for act in &a.activity {
            col = col.child(match act {
                Activity::Status(t) => div().child(t.clone()).into_any_element(),
                Activity::ReadTables(t) => h_flex()
                    .gap_1p5()
                    .flex_wrap()
                    .child(Icon::new(DIcon::Table).small())
                    .child("Read")
                    .children(t.iter().map(|n| {
                        div().px_1p5().rounded(u(4.)).bg(theme.secondary).font_family(mono.clone()).text_size(u(12.)).text_color(theme.foreground).child(n.clone())
                    }))
                    .into_any_element(),
                Activity::Explored { sql, rows, error } => v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(Icon::new(DIcon::Search).small())
                            .child(if error.is_empty() { format!("Explored · {}", data_ui::plural(*rows, "row", "rows")) } else { format!("Explored · {error}") }),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(u(4.))
                            .bg(data_ui::recessed(cx))
                            .font_family(mono.clone())
                            .text_size(u(12.))
                            .text_color(theme.foreground)
                            .child(sql.clone()),
                    )
                    .into_any_element(),
            });
        }
        if !a.thinking.trim().is_empty() {
            let t = a.thinking.trim();
            let tail: String = if t.len() > 3000 { format!("…{}", &t[t.floor_char_boundary(t.len() - 3000)..]) } else { t.to_string() };
            col = col.child(div().italic().text_color(theme.muted_foreground.opacity(0.85)).child(tail));
        }
        col.into_any_element()
    }

    /// The AI's SQL and its result in one card: meta line, SQL (long SQL collapsed), grid and
    /// actions. Nothing runs until the user presses Run; Run again replaces the result in place.
    fn render_sql_card(&self, id: BlockId, a: &AiBlock, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (writes, _, _) = sql_badge(self.driver, &a.sql);
        let run = a.run.as_ref();
        let ran = run.is_some();
        let run_busy = run.is_some_and(|r| r.state == RunState::Running);
        let busy = self.running.is_some();
        let (sql_e, sql_c) = (a.sql.clone(), a.sql.clone());
        let meta: String = match run {
            None => "Not run yet".into(),
            Some(r) if r.state == RunState::Running => "Running…".into(),
            Some(r) if !r.results.is_empty() => r.results.iter().filter(|x| x.result.error.is_empty()).map(|x| result_summary(&x.result)).collect::<Vec<_>>().join(" · "),
            Some(r) if r.state == RunState::Error => "Failed".into(),
            Some(r) if !r.saved_summary.is_empty() => format!("{} · rows not kept", r.saved_summary),
            Some(_) => String::new(),
        };
        let run_btn = {
            let b = Button::new(("run-gen", id as usize))
                .small()
                .icon(Icon::new(if ran { DIcon::Refresh } else { DIcon::Play }))
                .label(if ran { "Run again" } else { "Run" })
                .tooltip(if ran { "Run again: replaces the result" } else { "Run this query (⌘↵ in an empty composer)" })
                .loading(run_busy)
                .disabled(busy);
            let b = if ran { b.ghost() } else if writes { b.warning() } else { b.primary() };
            b.on_click(cx.listener(move |this, _, window, cx| this.run_generated(id, window, cx)))
        };
        // SQL, collapsed to a few lines when long.
        let lines: Vec<&str> = a.sql.trim().lines().collect();
        let long = lines.len() > SQL_PREVIEW_LINES + 1;
        let shown = if long && !a.sql_expanded { format!("{}\n…", lines[..SQL_PREVIEW_LINES].join("\n")) } else { a.sql.trim().to_string() };
        let code_style = md_style(cx).code_block(
            StyleRefinement::default().bg(data_ui::recessed(cx)).border_0().rounded(u(0.)).px(u(12.)).py(u(10.)).font_family(theme.mono_font_family.clone()).text_size(u(13.)),
        );
        let mut card = v_flex()
            .rounded(u(6.))
            .border_1()
            .border_color(if writes && !ran { theme.warning.opacity(0.4) } else { theme.border })
            .bg(data_ui::recessed(cx))
            .overflow_hidden()
            .child(
                h_flex()
                    .h(u(36.))
                    .pl_3()
                    .pr(u(6.))
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().text_size(u(12.5)).font_weight(FontWeight::MEDIUM).text_color(theme.muted_foreground).child("SQL"))
                    .child(self.sql_badge(("gen-badge", id as usize), &a.sql, cx))
                    .when(run_busy, |el| el.child(Spinner::new().small().color(theme.muted_foreground)))
                    .child(div().min_w_0().truncate().text_size(u(12.5)).text_color(theme.muted_foreground).child(meta))
                    .child(div().flex_1())
                    .child(
                        data_ui::icon_button(("edit-gen", id as usize), DIcon::Pen, "Edit in composer")
                            .on_click(cx.listener(move |this, _, window, cx| this.set_composer(sql_e.clone(), Some(true), window, cx))),
                    )
                    .child(data_ui::icon_button(("copy-gen", id as usize), DIcon::Copy, "Copy SQL").on_click(move |_, window, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(sql_c.clone()));
                        window.push_notification("Copied SQL", cx);
                    }))
                    .child(run_btn),
            )
            .child(div().px(u(2.)).child(TextView::markdown(("gen", id as usize), sql_md(&shown)).style(code_style).selectable(true).code_block_actions(|_, _, _| div())));
        if long {
            let hover = theme.foreground;
            card = card.child(
                h_flex()
                    .id(("gen-expand", id as usize))
                    .px_3()
                    .pb(u(8.))
                    .gap_1()
                    .items_center()
                    .text_size(u(12.5))
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(move |s| s.text_color(hover))
                    .child(Icon::new(if a.sql_expanded { DIcon::ChevronDown } else { DIcon::ChevronRight }).small())
                    .child(if a.sql_expanded { "Show less".to_string() } else { format!("Show all {} lines", lines.len()) })
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_sql_expanded(id, cx))),
            );
        }
        if writes && !ran {
            card = card.child(
                div()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_size(u(12.5))
                    .text_color(theme.yellow_light)
                    .child("This changes data. Review it, then press Run."),
            );
        }
        if let Some(r) = run {
            if r.state == RunState::Running && r.results.is_empty() {
                card = card.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .border_t_1()
                        .border_color(theme.border)
                        .text_size(u(13.))
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().small())
                        .child("Running…"),
                );
            }
            // Summarize: offered once the query ran and returned rows.
            let has_rows = r.state == RunState::Done && r.results.iter().any(|x| x.result.has_result_set && x.result.error.is_empty() && !x.result.rows.is_empty());
            let offer_summary = has_rows && a.summary.is_none() && a.task == AiTask::Ask;
            for el in self.render_results(id, &r.results, true, r.state == RunState::Running, offer_summary, cx) {
                card = card.child(el);
            }
            if r.state == RunState::Error && !r.error.is_empty() {
                card = card.child(
                    v_flex()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .bg(theme.danger.opacity(0.07))
                        .child(div().text_size(u(13.)).font_family(theme.mono_font_family.clone()).text_color(theme.red_light).child(r.error.clone()))
                        .child(h_flex().child(if r.results.is_empty() && is_password_error(&r.error) {
                            Button::new(("connect-gen", id as usize))
                                .small()
                                .icon(Icon::new(DIcon::Play))
                                .label("Connect…")
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| this.connect_and_retry(Some(id), String::new(), window, cx)))
                        } else {
                            Button::new(("fix-gen", id as usize))
                                .small()
                                .icon(Icon::new(DIcon::Wand))
                                .label("Fix with AI")
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| this.fix(id, window, cx)))
                        })),
                );
            }
            if let Some(sm) = &a.summary {
                    card = card.child(
                        h_flex()
                            .px_3()
                            .py(u(10.))
                            .gap_2()
                            .items_start()
                            .border_t_1()
                            .border_color(theme.border)
                            .child(Icon::new(DIcon::Sparkles).small().text_color(theme.primary).mt(u(3.)))
                            .child(if sm.state == RunState::Running && sm.text.is_empty() {
                                h_flex().gap_2().items_center().text_size(u(13.5)).text_color(theme.muted_foreground).child(Spinner::new().small()).child("Summarizing…").into_any_element()
                            } else if !sm.error.is_empty() {
                                div().text_size(u(13.)).text_color(theme.muted_foreground).child(format!("Could not summarize: {}", sm.error)).into_any_element()
                            } else {
                                div().flex_1().min_w_0().text_size(u(14.)).child(TextView::markdown(("card-sum", id as usize), sm.text.clone()).style(md_style(cx)).selectable(true)).into_any_element()
                            }),
                    );
            }
        }
        card.into_any_element()
    }

    // ---- composer ------------------------------------------------------------------------

    fn render_composer(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let text = self.composer_text(cx);
        let running = self.running.is_some();
        let sql = self.mode_sql;
        let line_h = u(21.);
        let editor_h = line_h * self.composer_lines.max(1) as f32 + u(2.);
        let focused = self.composer.read(cx).focus_handle(cx).is_focused(_window);
        // Slash command hints.
        let slash_hints: Vec<(&str, &str)> = if text.starts_with('/') && !text.contains(char::is_whitespace) {
            SLASH.iter().filter(|(c, _)| c.starts_with(text.trim())).copied().collect()
        } else {
            Vec::new()
        };
        let hints = (!slash_hints.is_empty()).then(|| {
            let hover = theme.list_hover;
            v_flex()
                .mb_1()
                .p_1()
                .rounded(u(6.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .children(slash_hints.into_iter().map(|(c, d)| {
                    let cmd = format!("{c} ");
                    h_flex()
                        .id(SharedString::from(format!("slash-{c}")))
                        .px_2()
                        .py(u(5.))
                        .gap_3()
                        .rounded(u(4.))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .child(div().w(u(90.)).font_family(theme.mono_font_family.clone()).text_size(u(13.)).text_color(theme.foreground).child(c))
                        .child(div().text_size(u(13.)).text_color(theme.muted_foreground).child(d))
                        .on_click(cx.listener(move |this, _, window, cx| this.set_composer(cmd.clone(), Some(false), window, cx)))
                }))
        });

        let conn_label = if self.conn_name.is_empty() { self.conn_id.clone() } else { self.conn_name.clone() };
        let schema_label = match (self.schema.is_empty(), self.driver) {
            (false, _) => self.schema.clone(),
            (true, dbviewer_core::Driver::Sqlite) => "main".to_string(),
            (true, _) => "default".to_string(),
        };
        let schemas = self.schemas.clone();
        let cur_schema = self.schema.clone();
        let weak = cx.entity().downgrade();
        let breadcrumb = Button::new("crumb")
            .small()
            .ghost()
            .icon(Icon::new(DIcon::Database))
            .label(format!("{conn_label} · {schema_label}"))
            .tooltip("Connection · schema")
            .dropdown_menu({
                let weak = weak.clone();
                move |menu, _, _| {
                    let mut menu = menu.label("Schema");
                    for s in &schemas {
                        let weak = weak.clone();
                        let s2 = s.clone();
                        menu = menu.item(PopupMenuItem::new(s.clone()).checked(*s == cur_schema).on_click(move |_, _, cx| {
                            weak.update(cx, |this, cx| this.set_schema(s2.clone(), cx)).ok();
                        }));
                    }
                    menu
                }
            });
        let cur_m = self.model.clone();
        let provider_btn = Button::new("provider")
            .small()
            .ghost()
            .icon(Icon::new(DIcon::Bot))
            .label(model_label(&self.model))
            .dropdown_caret(true)
            .tooltip("Claude model")
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu.label("Claude model");
                for m in crate::console_view::MODELS {
                    let weak = weak.clone();
                    let label = if m.is_empty() { "Default".to_string() } else { m.to_string() };
                    menu = menu.item(PopupMenuItem::new(label).checked(m == cur_m).on_click(move |_, _, cx| {
                        weak.update(cx, |this, cx| this.set_model(m.to_string(), cx)).ok();
                    }));
                }
                menu
            });
        let cur_e = self.effort.clone();
        let weak_e = cx.entity().downgrade();
        let effort_btn = Button::new("effort")
            .small()
            .ghost()
            .icon(Icon::new(DIcon::Brain))
            .label(effort_label(&self.effort))
            .dropdown_caret(true)
            .tooltip("Thinking effort")
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu.label("Thinking");
                for e in dbviewer_core::Settings::EFFORTS {
                    let weak = weak_e.clone();
                    menu = menu.item(PopupMenuItem::new(effort_label(e)).checked(e == cur_e).on_click(move |_, _, cx| {
                        weak.update(cx, |this, cx| this.set_effort(e.to_string(), cx)).ok();
                    }));
                }
                menu
            });
        let multiline = text.contains('\n');
        // valid SQL runs as typed; anything else (questions, typos) goes to the AI
        let will_run = !text.trim().is_empty() && self.will_run_sql(&text);
        let send_btn = if running {
            Button::new("stop").small().icon(Icon::new(DIcon::Stop)).tooltip("Stop (⌘. / Esc)").on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
        } else {
            Button::new("send")
                .small()
                .primary()
                .icon(Icon::new(if will_run { DIcon::Play } else { DIcon::ArrowUp }))
                .tooltip(match (will_run, multiline) {
                    (true, false) => "Run SQL (↵) · ⇧↵ newline",
                    (true, true) => "Run SQL (⌘↵) · ⇧↵ newline",
                    (false, false) => "Ask AI (↵) · ⇧↵ newline",
                    (false, true) => "Ask AI (⌘↵) · ⇧↵ newline",
                })
                .disabled(text.trim().is_empty())
                .on_click(cx.listener(|this, _, window, cx| this.send(window, cx)))
        };
        let border = if focused { theme.primary.opacity(0.55) } else { theme.border };
        div()
            .flex_none()
            .w_full()
            .flex()
            .justify_center()
            .px(u(24.))
            .pb(u(16.))
            .pt(u(8.))
            .child(
                v_flex()
                    .w_full()
                    .max_w(MAX_W)
                    .children(hints)
                    .child(
                        v_flex()
                            .w_full()
                            .rounded(u(8.))
                            .border_1()
                            .border_color(border)
                            .bg(data_ui::recessed(cx))
                            .capture_action(cx.listener(|this, _: &gpui_component::input::IndentInline, window, cx| {
                                crate::data_sql::tab_accepts_completion(&this.composer, window, cx);
                            }))
                            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                                let k = &ev.keystroke;
                                let m = k.modifiers;
                                if m.platform || m.control || m.alt || m.shift {
                                    return;
                                }
                                match k.key.as_str() {
                                    "up" | "down" => {
                                        if this.recall(k.key == "up", window, cx) {
                                            cx.stop_propagation();
                                        }
                                    }
                                    "escape" if this.running.is_some() => {
                                        this.stop(cx);
                                        cx.stop_propagation();
                                    }
                                    _ => {}
                                }
                            }))
                            .child(
                                div()
                                    .px(u(12.))
                                    .pt(u(12.))
                                    .pb(u(4.))
                                    .text_size(u(14.))
                                    .child(div().h(editor_h).child(Editor::new(&self.composer).xsmall().appearance(false).bordered(false).h(editor_h).p_0().when(!sql, |e| e.font_family(theme.font_family.clone()).text_size(u(14.))))),
                            )
                            .child(
                                h_flex()
                                    .h(u(40.))
                                    .px(u(6.))
                                    .gap_1()
                                    .items_center()
                                    .child(breadcrumb)
                                    .child(provider_btn)
                                    .child(effort_btn)
                                    .child(div().flex_1().min_w_0())
                                    .when(self.tx_open && !self.read_only, |el| el.child(self.tx_badge(cx)))
                                    .child(send_btn),
                            ),
                    ),
            )
            .into_any_element()
    }
}

/// History browser (/history): click an entry to put it in the composer.
pub fn open_history_dialog(items: Vec<QueryHistory>, weak: WeakEntity<ConsoleView>, window: &mut Window, cx: &mut App) {
    let items = std::rc::Rc::new(items);
    window.open_dialog(cx, move |d, _, cx| {
        let theme = cx.theme();
        let hover = theme.list_hover;
        let mono = theme.mono_font_family.clone();
        let rows = items.iter().enumerate().map(|(i, h)| {
            let sql = h.sql.clone();
            let weak = weak.clone();
            v_flex()
                .id(("hist", i))
                .px_3()
                .py_2()
                .gap_1()
                .border_b_1()
                .border_color(theme.border)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(div().font_family(mono.clone()).text_size(u(13.)).line_clamp(3).child(h.sql.clone()))
                .child(
                    div()
                        .text_size(u(12.))
                        .text_color(if h.error.is_empty() { theme.muted_foreground } else { theme.red_light })
                        .child(if h.error.is_empty() {
                            format!("{} · {} · {}", h.ran_at, data_ui::plural(h.row_count.max(0), "row", "rows"), data_ui::fmt_ms(h.duration_ms))
                        } else {
                            format!("{} · {}", h.ran_at, h.error.lines().next().unwrap_or(""))
                        }),
                )
                .on_click(move |_, window, cx| {
                    let sql = sql.clone();
                    window.close_dialog(cx);
                    weak.update(cx, |this, cx| this.set_composer(sql, Some(true), window, cx)).ok();
                })
        });
        d.title("Query history").w(px(760.)).child(
            v_flex()
                .id("hist-list")
                .h(u(460.))
                .overflow_y_scroll()
                .rounded(u(6.))
                .border_1()
                .border_color(theme.border)
                .when(items.is_empty(), |el| el.child(div().p_3().child(data_ui::muted("No queries yet.", cx))))
                .children(rows),
        )
    });
}

/// Errors that need a password, not a SQL fix ("connection … needs a password"). Raised before
/// any statement is sent, so the run has no results; "Connect…" then runs the SQL again.
fn is_password_error(msg: &str) -> bool {
    msg.contains("needs a password") || msg.contains("password of") && msg.contains("is not saved")
}
