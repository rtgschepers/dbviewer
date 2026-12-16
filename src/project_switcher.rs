//! Project switcher: the searchable popover under the title-bar project button, with a
//! connection count per project and New / Rename / Delete in the footer. OWNER: shell agent.
use crate::assets::Lucide;
use crate::shell_fuzzy;
use crate::shell_widgets::{icon_button, keycap};
use crate::shell_workspace;
use crate::state;
use crate::theme::{u, ui};
use dbviewer_core::Project;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::input::{Escape, Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_component::scroll::{Scrollbar, ScrollbarMode};
use gpui_component::{Icon, IconName, h_flex, v_flex};
use std::collections::HashMap;
use std::sync::Arc;

const ROW_H: f32 = 28.;
/// List height before it scrolls: about 13.5 rows, so a cut-off row hints at more.
const LIST_MAX_H: f32 = 392.;

pub enum SwitcherEvent {
    Switch(String),
    New,
    Rename,
    Delete,
    SortAz,
    Dismiss,
}

impl EventEmitter<SwitcherEvent> for ProjectSwitcher {}

struct Row {
    id: String,
    name: SharedString,
    positions: Vec<usize>,
}

pub struct ProjectSwitcher {
    input: Entity<InputState>,
    rows: Vec<Row>,
    total: usize,
    filtering: bool,
    /// None until the counts query returns.
    counts: Option<HashMap<String, usize>>,
    selected: usize,
    scroll: ScrollHandle,
    /// The project list the rows were built from.
    seen: Vec<Project>,
    _subs: [Subscription; 2],
}

/// Indexes of the projects matching `query` with their match positions; best match first, ties
/// keep the list order.
fn filter(names: &[&str], query: &str) -> Vec<(usize, Vec<usize>)> {
    let mut hits: Vec<(usize, i64, Vec<usize>)> = names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| shell_fuzzy::score(query, n).map(|(s, p)| (i, s, p)))
        .collect();
    if !query.trim().is_empty() {
        hits.sort_by_key(|a| std::cmp::Reverse(a.1));
    }
    hits.into_iter().map(|(i, _, p)| (i, p)).collect()
}

/// Moves the highlight by `delta`, wrapping like the command palette.
fn step(selected: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        (selected as isize + delta).rem_euclid(len as isize) as usize
    }
}

impl ProjectSwitcher {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find project…"));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, input, ev: &InputEvent, _, cx| match ev {
                InputEvent::Change => {
                    let q = input.read(cx).value().to_string();
                    this.update_query(&q, cx);
                }
                InputEvent::PressEnter { .. } => this.confirm(cx),
                _ => {}
            },
        );
        // Projects can load or change while open (startup, a menu command): rebuild the rows then.
        let ws_sub = cx.observe(&shell_workspace::ws(cx), |this: &mut Self, ws, cx| {
            if ws.read(cx).projects != this.seen {
                let q = this.input.read(cx).value().to_string();
                this.update_query(&q, cx);
            }
        });
        input.update(cx, |i, cx| i.focus(window, cx));
        let mut this = ProjectSwitcher {
            input,
            rows: Vec::new(),
            total: 0,
            filtering: false,
            counts: None,
            selected: 0,
            scroll: ScrollHandle::new(),
            seen: Vec::new(),
            _subs: [sub, ws_sub],
        };
        this.update_query("", cx);
        let task = state::call(cx, |core| core.connection_counts());
        cx.spawn(async move |this, cx| {
            if let Ok(counts) = task.await {
                this.update(cx, |this, cx| {
                    this.counts = Some(counts);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
        this
    }

    pub fn input_focus(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }

    fn update_query(&mut self, q: &str, cx: &mut Context<Self>) {
        let ws = shell_workspace::ws(cx);
        let ws = ws.read(cx);
        let names: Vec<&str> = ws.projects.iter().map(|p| p.name.as_str()).collect();
        self.rows = filter(&names, q)
            .into_iter()
            .map(|(i, positions)| {
                let p = &ws.projects[i];
                Row {
                    id: p.id.clone(),
                    name: p.name.clone().into(),
                    positions,
                }
            })
            .collect();
        self.total = ws.projects.len();
        self.seen = ws.projects.clone();
        self.filtering = !q.trim().is_empty();
        // Open on the current project; while typing, on the best match.
        self.selected = if self.filtering {
            0
        } else {
            self.rows
                .iter()
                .position(|r| r.id == ws.project_id)
                .unwrap_or(0)
        };
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        match self.rows.get(self.selected) {
            Some(r) => cx.emit(SwitcherEvent::Switch(r.id.clone())),
            None => cx.emit(SwitcherEvent::Dismiss),
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = step(self.selected, delta, self.rows.len());
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> Div {
        let c = ui(cx);
        if self.filtering {
            let hint = |keys: &[&'static str], label: &'static str| {
                h_flex()
                    .gap(u(4.))
                    .children(keys.iter().map(|k| keycap(*k, cx)))
                    .child(label)
            };
            return h_flex()
                .flex_none()
                .h(u(34.))
                .px(u(14.))
                .gap(u(14.))
                .border_t_1()
                .border_color(c.border)
                .text_size(u(12.))
                .text_color(c.placeholder)
                .child(hint(&["↑", "↓"], "select"))
                .child(hint(&["↵"], "open"))
                .child(hint(&["esc"], "close"));
        }
        let custom_order = shell_workspace::ws(cx).read(cx).custom_project_order;
        let button = |id: &'static str,
                      icon: Option<Icon>,
                      label: &'static str,
                      color: Hsla,
                      ev: fn() -> SwitcherEvent| {
            h_flex()
                .id(id)
                .h(u(28.))
                .px(u(10.))
                .gap(u(6.))
                .rounded(px(5.))
                .text_color(color)
                .cursor_pointer()
                .hover(|s| s.bg(c.hover))
                .children(icon.map(|i| i.size(u(13.))))
                .child(label)
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(ev())))
        };
        h_flex()
            .flex_none()
            .p(u(6.))
            .gap(u(2.))
            .border_t_1()
            .border_color(c.border)
            .text_size(u(13.))
            .child(button(
                "ps-new",
                Some(Icon::new(IconName::Plus)),
                "New…",
                c.muted,
                || SwitcherEvent::New,
            ))
            .child(button(
                "ps-rename",
                Some(Icon::new(Lucide("pencil"))),
                "Rename…",
                c.muted,
                || SwitcherEvent::Rename,
            ))
            .when(custom_order, |el| {
                el.child(
                    icon_button("ps-sort", Icon::new(Lucide("sort-ascending")))
                        .tooltip("Sort A–Z")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(SwitcherEvent::SortAz))),
                )
            })
            .child(div().flex_1())
            .child(button("ps-delete", None, "Delete…", c.danger, || {
                SwitcherEvent::Delete
            }))
    }
}

#[cfg(any(debug_assertions, feature = "screenshot"))]
impl ProjectSwitcher {
    /// DBG-HARNESS (dev builds only)
    pub fn dbg_query(&mut self, q: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |i, cx| i.set_value(q.clone(), window, cx));
        self.update_query(&q, cx);
    }
}

impl Focusable for ProjectSwitcher {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for ProjectSwitcher {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = ui(cx);
        let current = shell_workspace::project_id(cx);
        let tnum = FontFeatures(Arc::new(vec![("tnum".into(), 1)]));
        let rows: Vec<AnyElement> =
            self.rows
                .iter()
                .enumerate()
                .map(|(ix, r)| {
                    let is_current = r.id == current;
                    let highlighted = ix == self.selected;
                    let count = self
                        .counts
                        .as_ref()
                        .map(|m| m.get(&r.id).copied().unwrap_or(0));
                    h_flex()
                        .id(ix)
                        .h(u(ROW_H))
                        .flex_none()
                        .px(u(8.))
                        .gap(u(8.))
                        .rounded(px(5.))
                        .cursor_pointer()
                        .when(is_current, |el| el.bg(c.accent_soft))
                        .when(highlighted && !is_current, |el| el.bg(c.hover))
                        .child(div().w(u(14.)).flex_none().flex().justify_center().when(
                            is_current,
                            |el| {
                                el.child(
                                    Icon::new(IconName::Check).size(u(13.)).text_color(c.accent),
                                )
                            },
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(c.text)
                                .when(is_current, |el| el.font_weight(FontWeight::MEDIUM))
                                .child(shell_fuzzy::highlighted(
                                    r.name.clone(),
                                    &r.positions,
                                    c.match_fg,
                                )),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(u(12.))
                                .text_color(c.muted)
                                .font_features(tnum.clone())
                                .children(count.map(|n| n.to_string())),
                        )
                        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered && this.selected != ix {
                                this.selected = ix;
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected = ix;
                            this.confirm(cx);
                        }))
                        .into_any_element()
                })
                .collect();
        let empty = rows.is_empty();
        let heading = match (self.filtering, self.total) {
            (true, total) => format!("{} OF {total} PROJECTS", self.rows.len()),
            (false, 1) => "1 PROJECT".to_string(),
            (false, total) => format!("{total} PROJECTS"),
        };
        let focused = self.input.focus_handle(cx).is_focused(window);
        let overflows = self.rows.len() as f32 * ROW_H + 8. > LIST_MAX_H;

        v_flex()
            .w(u(320.))
            .text_size(u(13.))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.move_selection(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.move_selection(1, cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|_, _: &Escape, _, cx| cx.emit(SwitcherEvent::Dismiss)))
            .child(
                h_flex()
                    .flex_none()
                    .h(u(32.))
                    .m(u(8.))
                    .px(u(10.))
                    .gap(u(8.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if focused { c.accent } else { c.border })
                    .bg(c.bg)
                    .child(Icon::new(IconName::Search).size(u(13.)).text_color(c.muted))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.input).appearance(false)),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .justify_between()
                    .px(u(14.))
                    .pt(u(2.))
                    .pb(u(4.))
                    .text_size(u(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c.muted)
                    .child(heading)
                    .child("CONNECTIONS"),
            )
            .child(
                div()
                    .relative()
                    .flex_none()
                    .child(
                        v_flex()
                            .id("switcher-list")
                            .max_h(u(LIST_MAX_H))
                            .py(u(4.))
                            .pl(u(6.))
                            // room for the scrollbar, which only shows once the list overflows
                            .when(overflows, |el| el.pr(px(14.)))
                            .when(!overflows, |el| el.pr(u(6.)))
                            .track_scroll(&self.scroll)
                            .overflow_y_scroll()
                            .children(rows)
                            .when(empty, |el| {
                                el.child(
                                    div()
                                        .h(u(ROW_H))
                                        .px(u(30.))
                                        .flex()
                                        .items_center()
                                        .text_color(c.placeholder)
                                        .child("No matches"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .child(Scrollbar::vertical(&self.scroll).mode(ScrollbarMode::Always)),
                    ),
            )
            .child(self.render_footer(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::{filter, step};

    #[test]
    fn empty_query_keeps_every_project_in_order() {
        let names = ["b", "a", "c"];
        let ix: Vec<usize> = filter(&names, "  ").into_iter().map(|(i, _)| i).collect();
        assert_eq!(ix, vec![0, 1, 2]);
    }

    #[test]
    fn query_ranks_best_match_first_and_keeps_order_on_ties() {
        let names = [
            "buffalo",
            "dugros-integrations",
            "dugros",
            "dugros-akeneo7",
            "debondt",
        ];
        let hits = filter(&names, "dug");
        let ix: Vec<usize> = hits.iter().map(|(i, _)| *i).collect();
        assert_eq!(ix, vec![2, 3, 1], "shorter exact prefix match first");
        assert_eq!(hits[0].1, vec![0, 1, 2]);
        assert!(filter(&names, "xyz").is_empty());
    }

    #[test]
    fn step_wraps() {
        assert_eq!(step(0, -1, 3), 2);
        assert_eq!(step(2, 1, 3), 0);
        assert_eq!(step(1, 1, 3), 2);
        assert_eq!(step(0, 1, 0), 0);
    }
}
