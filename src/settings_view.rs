//! Settings dialog (⌘,) and the keyboard shortcuts dialog (⌘/). OWNER: shell agent.
use crate::actions::SHORTCUTS;
use crate::shell_widgets::{hairline, keycap, section_label, segmented, text_input};
use crate::state;
use crate::theme::{u, ui};
use dbviewer_core::{AiProvider, AiProviderInfo};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::menu::DropdownMenu as _;
use gpui_component::switch::Switch;
use gpui_component::{Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex};

pub fn open_settings(window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| SettingsView::new(window, cx));
    window.open_dialog(cx, move |dialog, _, _| dialog.w(px(660.)).title("Settings").child(view.clone()));
}

pub fn open_shortcuts(window: &mut Window, cx: &mut App) {
    // The dialog focuses its first input (the filter) itself.
    let view = cx.new(|cx| ShortcutsView::new(window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.w(px(720.)).title("Keyboard shortcuts").child(view.clone())
    });
}

// ---------------------------------------------------------------------------- settings

pub struct SettingsView {
    /// The Claude CLI, once detection finished.
    claude: Option<AiProviderInfo>,
    loaded: bool,
}

impl SettingsView {
    fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = SettingsView { claude: None, loaded: false };
        this.detect(false, cx);
        this
    }

    /// Looks for the `claude` CLI on a background thread (`refresh` searches again).
    fn detect(&mut self, refresh: bool, cx: &mut Context<Self>) {
        self.loaded = false;
        let task = state::run(cx, move |core| state::guard(|| core.ai_providers(refresh)).unwrap_or_default());
        cx.spawn(async move |this, cx| {
            let providers = task.await;
            this.update(cx, |this, cx| {
                this.claude = providers.into_iter().find(|p| p.provider == AiProvider::Claude);
                this.loaded = true;
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

/// Value written to `ai_name_model` when tab naming by AI is off (the first words are used).
pub const NAME_OFF: &str = dbviewer_core::Settings::NAME_OFF;

/// A 32px select-like button with a dropdown of `options` (label, value).
fn select(id: &'static str, current: &str, options: Vec<(String, String)>, width: f32, on_pick: impl Fn(String, &mut Window, &mut App) + 'static) -> impl IntoElement {
    let label = options.iter().find(|(_, v)| v == current).map(|(l, _)| l.clone()).unwrap_or_else(|| current.to_string());
    let current = current.to_string();
    let on_pick = std::rc::Rc::new(on_pick);
    Button::new(id)
        .label(label)
        .outline()
        .dropdown_caret(true)
        .w(u(width))
        .h(u(32.))
        .dropdown_menu(move |menu, _, _| {
            let mut menu = crate::shell_menu::menu(menu);
            for (l, v) in &options {
                let (v2, pick) = (v.clone(), on_pick.clone());
                menu = menu.item(crate::shell_menu::item(l.clone()).checked(*v == current).on_click(move |_, w, cx| pick(v2.clone(), w, cx)));
            }
            menu
        })
}

/// Claude model choices: (label, value), `first` names the "" / off entry.
fn model_options(first: (&str, &str)) -> Vec<(String, String)> {
    let mut out = vec![(first.0.to_string(), first.1.to_string())];
    out.extend(["haiku", "sonnet", "opus"].iter().map(|m| (capitalize(m), m.to_string())));
    out
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn row(label: &str, hint: Option<&str>, control: impl IntoElement, cx: &App) -> Div {
    let c = ui(cx);
    h_flex()
        .w_full()
        .min_h(u(44.))
        .gap(u(16.))
        .justify_between()
        .child(
            v_flex()
                .min_w_0()
                .flex_1()
                .child(div().text_size(u(14.)).text_color(c.text).child(label.to_string()))
                .when_some(hint, |el, h| el.child(div().text_size(u(12.5)).text_color(c.muted).child(h.to_string()))),
        )
        .child(div().flex_none().child(control))
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = ui(cx);
        let s = state::settings(cx).clone();
        let theme_ix = match s.theme.as_str() {
            "light" => 1,
            "system" => 2,
            _ => 0,
        };
        let page_sizes: [u32; 5] = [100, 250, 500, 1000, 5000];
        let page_ix = page_sizes.iter().position(|p| *p == s.page_size).unwrap_or(2);
        let nulls = ["NULL", "null", "∅", "empty"];
        let null_ix = nulls.iter().position(|n| *n == s.null_style).unwrap_or(0);
        let name_value = s.ai_name_model.clone();

        let zoom = h_flex()
            .gap(u(4.))
            .child(Button::new("zoom-out").icon(IconName::Minus).small().ghost().w(u(28.)).h(u(28.)).on_click(|_, w, cx| {
                w.dispatch_action(Box::new(crate::actions::ZoomOut), cx)
            }))
            .child(div().w(u(48.)).text_center().text_size(u(13.5)).child(format!("{}%", (s.zoom * 100.).round())))
            .child(Button::new("zoom-in").icon(IconName::Plus).small().ghost().w(u(28.)).h(u(28.)).on_click(|_, w, cx| {
                w.dispatch_action(Box::new(crate::actions::ZoomIn), cx)
            }));

        let default_model = select("ai-model", &s.ai_model, model_options(("Default", "")), 160., |v, _, cx| {
            state::update_settings(cx, |s| s.ai_model = v);
        });
        let tab_names = select("name-model", &name_value, model_options(("Off", NAME_OFF)), 160., |v, _, cx| {
            state::update_settings(cx, |s| s.ai_name_model = v);
        });

        // where the claude CLI is, or how to get it
        let found = self.claude.as_ref().filter(|i| i.available).map(|i| i.location.clone());
        let (cli_text, cli_color, cli_mono) = match (&found, self.loaded) {
            (_, false) => ("Looking for the claude CLI…".to_string(), c.muted, false),
            (Some(path), true) => (path.clone(), c.muted, true),
            (None, true) => (
                "Claude CLI not found. Install Claude Code (npm install -g @anthropic-ai/claude-code), run `claude` once to sign in, then check again.".to_string(),
                c.warning,
                false,
            ),
        };
        let cli_row = h_flex()
            .w_full()
            .min_h(u(44.))
            .gap(u(16.))
            .justify_between()
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap(u(2.))
                    .child(
                        h_flex()
                            .gap(u(8.))
                            .child(div().text_size(u(14.)).text_color(c.text).child("Claude CLI"))
                            .when(self.loaded, |el| el.child(crate::shell_widgets::dot(if found.is_some() { c.success } else { c.warning }, 6.))),
                    )
                    .child(
                        div()
                            .text_size(u(12.5))
                            .text_color(cli_color)
                            .when(cli_mono, |el| el.font_family("Menlo").truncate())
                            .child(cli_text),
                    ),
            )
            .child(
                Button::new("claude-recheck")
                    .label("Check again")
                    .ghost()
                    .small()
                    .h(u(28.))
                    .disabled(!self.loaded)
                    .on_click(cx.listener(|this, _, _, cx| this.detect(true, cx))),
            );

        v_flex()
            .id("settings")
            .w_full()
            .max_h(u(620.))
            .overflow_y_scroll()
            .gap(u(4.))
            .child(section_label("Appearance", cx))
            .child(row(
                "Theme",
                None,
                segmented("theme", &["Dark", "Light", "System"], theme_ix, |ix, _, cx| {
                    let t = ["dark", "light", "system"][ix].to_string();
                    state::update_settings(cx, |s| s.theme = t);
                }, cx),
                cx,
            ))
            .child(row("Zoom", Some("⌘= / ⌘- / ⌘0"), zoom, cx))
            .child(row(
                "Grid density",
                None,
                segmented("density", &["Compact", "Comfortable"], (s.density == "comfortable") as usize, |ix, _, cx| {
                    let d = ["compact", "comfortable"][ix].to_string();
                    state::update_settings(cx, |s| s.density = d);
                }, cx),
                cx,
            ))
            .child(hairline(cx).mt(u(10.)).mb(u(14.)))
            .child(section_label("Data", cx))
            .child(row(
                "Page size",
                Some("Rows per page for newly opened tables"),
                segmented("page-size", &["100", "250", "500", "1000", "5000"], page_ix, move |ix, _, cx| {
                    let p = page_sizes[ix];
                    state::update_settings(cx, |s| s.page_size = p);
                }, cx),
                cx,
            ))
            .child(row(
                "NULL values",
                None,
                segmented("null-style", &["NULL", "null", "∅", "empty"], null_ix, move |ix, _, cx| {
                    let n = nulls[ix].to_string();
                    state::update_settings(cx, |s| s.null_style = n);
                }, cx),
                cx,
            ))
            .child(row(
                "Dates",
                None,
                segmented("date-style", &["ISO", "Local"], (s.date_style == "local") as usize, |ix, _, cx| {
                    let d = ["iso", "local"][ix].to_string();
                    state::update_settings(cx, |s| s.date_style = d);
                }, cx),
                cx,
            ))
            .child(hairline(cx).mt(u(10.)).mb(u(14.)))
            .child(section_label("AI", cx))
            .child(row(
                "AI features",
                Some("Ask questions in consoles, AI filters, fix and explain"),
                Switch::new("ai-enabled").checked(s.ai_enabled).small().on_click(|v: &bool, _, cx| {
                    let v = *v;
                    state::update_settings(cx, |s| s.ai_enabled = v);
                }),
                cx,
            ))
            .child(cli_row)
            .child(row("Default model", Some("Model for questions, filters, fix and explain"), default_model, cx))
            .child(row("Tab names", Some("Names new console tabs from your first question (Off uses its first words)"), tab_names, cx))
            .child(div().pt(u(8.)).text_size(u(11.5)).text_color(c.placeholder).child(format!("Data: {}", crate::app::data_dir_label(cx))))
    }
}

// ---------------------------------------------------------------------------- shortcuts

pub struct ShortcutsView {
    filter: Entity<InputState>,
    _sub: Subscription,
}

impl ShortcutsView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter shortcuts…"));
        let sub = cx.subscribe(&filter, |_, _, ev: &InputEvent, cx| {
            if let InputEvent::Change = ev {
                cx.notify();
            }
        });
        ShortcutsView { filter, _sub: sub }
    }
}

impl Render for ShortcutsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = ui(cx);
        let q = self.filter.read(cx).value().trim().to_lowercase();
        let mut groups: Vec<(&str, Vec<(&str, &str)>)> = Vec::new();
        for (group, keys, desc) in SHORTCUTS {
            if !q.is_empty() && !desc.to_lowercase().contains(&q) && !keys.to_lowercase().contains(&q) && !group.to_lowercase().contains(&q) {
                continue;
            }
            match groups.iter_mut().find(|(g, _)| g == group) {
                Some((_, v)) => v.push((keys, desc)),
                None => groups.push((group, vec![(keys, desc)])),
            }
        }
        let empty = groups.is_empty();
        let col = |groups: Vec<(&str, Vec<(&str, &str)>)>| {
            v_flex().flex_1().min_w_0().gap(u(12.)).children(groups.into_iter().map(|(g, items)| {
                v_flex().gap(u(2.)).child(section_label(g.to_string(), cx).mb(u(4.))).children(items.into_iter().map(|(k, d)| {
                    h_flex()
                        .h(u(28.))
                        .gap(u(8.))
                        .justify_between()
                        .child(div().min_w_0().truncate().text_size(u(13.5)).text_color(c.text).child(d.to_string()))
                        .child(keycap(k.to_string(), cx))
                }))
            }))
        };
        let half = groups.len().div_ceil(2);
        let right = groups.split_off(half);
        v_flex()
            .w_full()
            .gap(u(12.))
            .child(text_input(&self.filter))
            .child(
                h_flex()
                    .id("shortcuts")
                    .items_start()
                    .gap(u(24.))
                    .max_h(u(520.))
                    .overflow_y_scroll()
                    .child(col(groups))
                    .child(col(right)),
            )
            .when(empty, |el| el.child(div().text_size(u(12.5)).text_color(c.muted).child("No shortcut matches.")))
    }
}
