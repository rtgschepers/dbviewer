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
    let focus = view.read(cx).focus.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        let v = view.clone();
        // without a close animation the inputs are dropped before their Blur, losing typed text
        dialog.w(px(660.)).title("Settings").child(view.clone()).on_close(move |_, _, cx| v.update(cx, |v, cx| v.save_inputs(cx)))
    });
    // the dialog would focus the first input (a Claude path); opening Settings is not editing it
    focus.focus(window, cx);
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
    /// Bumped per detection, so an older, slower one does not overwrite a newer result.
    detect_gen: u64,
    focus: FocusHandle,
    claude_path: Entity<InputState>,
    config_dir: Entity<InputState>,
    _subs: Vec<Subscription>,
}

/// Which Claude path setting.
#[derive(Clone, Copy, PartialEq)]
enum ClaudePath {
    Cli,
    ConfigDir,
}

impl SettingsView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let s = state::settings(cx).clone();
        let claude_path = cx.new(|cx| InputState::new(window, cx).placeholder("Auto-detect").default_value(s.claude_path.clone()));
        let config_dir = cx.new(|cx| InputState::new(window, cx).placeholder("Auto-detect").default_value(s.claude_config_dir.clone()));
        let save_on = |kind: ClaudePath| {
            move |this: &mut Self, input: Entity<InputState>, ev: &InputEvent, cx: &mut Context<Self>| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let v = input.read(cx).value().to_string();
                    this.save_path(kind, v, cx);
                }
            }
        };
        let subs = vec![cx.subscribe(&claude_path, save_on(ClaudePath::Cli)), cx.subscribe(&config_dir, save_on(ClaudePath::ConfigDir))];
        let mut this = SettingsView { claude: None, loaded: false, detect_gen: 0, focus: cx.focus_handle(), claude_path, config_dir, _subs: subs };
        this.detect(false, cx);
        this
    }

    /// Looks for the `claude` CLI and its config folder on a background thread (`refresh` searches again).
    fn detect(&mut self, refresh: bool, cx: &mut Context<Self>) {
        self.loaded = false;
        self.detect_gen += 1;
        let generation = self.detect_gen;
        // the current settings, not the store: a path saved a moment ago may not be written yet
        let settings = state::settings(cx).clone();
        let task = state::run(cx, move |core| state::guard(|| core.ai_providers_with(&settings, refresh)).unwrap_or_default());
        cx.spawn(async move |this, cx| {
            let providers = task.await;
            this.update(cx, |this, cx| {
                if this.detect_gen != generation {
                    return;
                }
                this.claude = providers.into_iter().find(|p| p.provider == AiProvider::Claude);
                this.loaded = true;
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn input(&self, kind: ClaudePath) -> &Entity<InputState> {
        match kind {
            ClaudePath::Cli => &self.claude_path,
            ClaudePath::ConfigDir => &self.config_dir,
        }
    }

    /// Saves a custom path ("" = auto) and detects again with it.
    fn save_path(&mut self, kind: ClaudePath, value: String, cx: &mut Context<Self>) {
        let value = value.trim().to_string();
        let s = state::settings(cx);
        let current = match kind {
            ClaudePath::Cli => &s.claude_path,
            ClaudePath::ConfigDir => &s.claude_config_dir,
        };
        if *current == value {
            return;
        }
        state::update_settings(cx, |s| match kind {
            ClaudePath::Cli => s.claude_path = value,
            ClaudePath::ConfigDir => s.claude_config_dir = value,
        });
        self.detect(false, cx);
    }

    /// Saves what is typed in both inputs but not yet saved by Enter or Blur.
    fn save_inputs(&mut self, cx: &mut Context<Self>) {
        for kind in [ClaudePath::Cli, ClaudePath::ConfigDir] {
            let v = self.input(kind).read(cx).value().to_string();
            self.save_path(kind, v, cx);
        }
    }

    fn set_path(&mut self, kind: ClaudePath, value: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input(kind).update(cx, |i, cx| i.set_value(value.clone(), window, cx));
        self.save_path(kind, value, cx);
    }

    fn choose_path(&mut self, kind: ClaudePath, window: &mut Window, cx: &mut Context<Self>) {
        let dir = kind == ClaudePath::ConfigDir;
        let paths = cx.prompt_for_paths(PathPromptOptions { files: !dir, directories: dir, multiple: false, prompt: Some("Select".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            this.update_in(cx, |this, window, cx| this.set_path(kind, path.display().to_string(), window, cx)).ok();
        })
        .detach();
    }

    /// A custom path input with Choose… and, when set, a button back to auto-detection.
    fn path_input(&self, kind: ClaudePath, custom: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let id = match kind {
            ClaudePath::Cli => "claude-cli",
            ClaudePath::ConfigDir => "claude-config",
        };
        h_flex()
            .w_full()
            .gap(u(8.))
            .child(div().flex_1().min_w_0().child(text_input(self.input(kind))))
            .child(
                Button::new(SharedString::from(format!("{id}-choose")))
                    .label("Choose…")
                    .outline()
                    .h(u(32.))
                    .on_click(cx.listener(move |this, _, window, cx| this.choose_path(kind, window, cx))),
            )
            .when(custom, |el| {
                el.child(
                    Button::new(SharedString::from(format!("{id}-auto")))
                        .label("Auto")
                        .ghost()
                        .h(u(32.))
                        .on_click(cx.listener(move |this, _, window, cx| this.set_path(kind, String::new(), window, cx))),
                )
            })
    }
}

/// A setting with a status line under its label: (text, color, monospace).
fn status_row(label: &str, ok: Option<bool>, status: (String, Hsla, bool), suffix: Option<&str>, action: Option<AnyElement>, cx: &App) -> Div {
    let c = ui(cx);
    let (text, color, mono) = status;
    h_flex()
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
                        .child(div().text_size(u(14.)).text_color(c.text).child(label.to_string()))
                        .when_some(ok, |el, ok| el.child(crate::shell_widgets::dot(if ok { c.success } else { c.warning }, 6.))),
                )
                .child(
                    h_flex()
                        .min_w_0()
                        .gap(u(6.))
                        .text_size(u(12.5))
                        .child(div().min_w_0().text_color(color).when(mono, |el| el.font_family("Menlo").truncate()).child(text))
                        .when_some(suffix, |el, s| el.child(div().flex_none().text_color(c.muted).child(s.to_string()))),
                ),
        )
        .when_some(action, |el, a| el.child(div().flex_none().child(a)))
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

        // where the claude CLI and its config folder are, or what is wrong with them
        let info = self.claude.as_ref();
        let (cli_ok, cli_status) = match info {
            _ if !self.loaded => (None, ("Looking for Claude…".to_string(), c.muted, false)),
            Some(i) if i.available => (Some(true), (i.location.clone(), c.muted, true)),
            Some(i) if i.custom_path => (Some(false), (format!("Not found: {}", i.location), c.warning, false)),
            _ => (
                Some(false),
                (
                    "Claude CLI not found. Run `npm install -g @anthropic-ai/claude-code`, then `claude` once to sign in.".to_string(),
                    c.warning,
                    false,
                ),
            ),
        };
        let (dir_ok, dir_status, dir_suffix) = match info {
            _ if !self.loaded => (None, ("Looking for config folder…".to_string(), c.muted, false), None),
            None => (None, (String::new(), c.muted, false), None),
            Some(i) if !i.config_dir_exists => (Some(false), (format!("Folder not found: {}", i.config_dir), c.warning, false), None),
            Some(i) => (
                Some(true),
                (i.config_dir.clone(), c.muted, true),
                match i.config_source.as_str() {
                    "env" => Some("from CLAUDE_CONFIG_DIR"),
                    "shell" => Some("from your shell"),
                    "default" => Some("default"),
                    _ => None,
                },
            ),
        };
        let recheck = Button::new("claude-recheck")
            .label("Check again")
            .ghost()
            .small()
            .h(u(28.))
            .disabled(!self.loaded)
            .on_click(cx.listener(|this, _, _, cx| this.detect(true, cx)))
            .into_any_element();
        let cli_row = v_flex()
            .w_full()
            .gap(u(6.))
            .pb(u(8.))
            .child(status_row("Claude CLI", cli_ok, cli_status, None, Some(recheck), cx))
            .child(self.path_input(ClaudePath::Cli, !s.claude_path.is_empty(), cx));
        let config_row = v_flex()
            .w_full()
            .gap(u(6.))
            .pb(u(8.))
            .child(status_row("Claude config folder", dir_ok, dir_status, dir_suffix, None, cx))
            .child(self.path_input(ClaudePath::ConfigDir, !s.claude_config_dir.is_empty(), cx));

        v_flex()
            .id("settings")
            .track_focus(&self.focus)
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
            .child(config_row)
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
