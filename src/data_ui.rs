//! Small shared UI pieces for the data views (table, console, structure). OWNER: data agent.
use gpui::*;
#[allow(unused_imports)]
use crate::theme::u;
use gpui_component::{ActiveTheme as _, IconNamed};

/// Recessed background for headers and inputs (Delta).
pub const RECESSED: u32 = 0x111216;
/// Slightly raised surface (cards, bubbles).
pub const RAISED: u32 = 0x1a1d21;

/// Recessed surface of the active theme (headers, inputs, code cards, composer).
pub fn recessed(cx: &App) -> Hsla {
    if cx.theme().is_dark() { rgb(RECESSED).into() } else { rgb(0xf5f6f8).into() }
}
/// Slightly raised surface (prompt bubbles).
pub fn raised(cx: &App) -> Hsla {
    if cx.theme().is_dark() { rgb(RAISED).into() } else { rgb(0xf2f3f5).into() }
}

/// Icons from the app's embedded set used by the data views (the full set is kept).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DIcon {
    Funnel,
    FunnelX,
    Sparkles,
    Key,
    Link,
    Stop,
    Send,
    ArrowUp,
    Save,
    Rows,
    Table,
    Play,
    Wand,
    Enter,
    At,
    Undo,
    Plus,
    Copy,
    Trash,
    External,
    Pen,
    ChevronRight,
    ChevronDown,
    Download,
    Refresh,
    PanelRight,
    ArrowLeft,
    ArrowRight,
    Search,
    Clock,
    Code,
    Bot,
    Alert,
    Check,
    X,
    Lock,
    Database,
    Brain,
    Columns,
    Terminal,
    Hash,
    Bookmark,
    ListTree,
    Eraser,
    Braces,
    Minus,
    Zap,
    Timer,
    Scroll,
    Message,
    ChevronUp,
    ArrowDown,
    CaseSensitive,
    WholeWord,
}

impl IconNamed for DIcon {
    fn path(self) -> SharedString {
        use DIcon::*;
        let p = match self {
            Funnel => "icons/funnel.svg",
            FunnelX => "icons/funnel-x.svg",
            Sparkles => "icons/sparkles.svg",
            Key => "icons/key-round.svg",
            Link => "icons/link-2.svg",
            Stop => "icons/circle-stop.svg",
            Send => "icons/send-horizontal.svg",
            ArrowUp => "icons/arrow-up.svg",
            Save => "icons/save.svg",
            Rows => "icons/rows-3.svg",
            Table => "icons/table-2.svg",
            Play => "icons/play.svg",
            Wand => "icons/wand-sparkles.svg",
            Enter => "icons/corner-down-left.svg",
            At => "icons/at-sign.svg",
            Undo => "icons/undo-2.svg",
            Plus => "icons/plus.svg",
            Copy => "icons/copy.svg",
            Trash => "icons/trash.svg",
            External => "icons/external-link.svg",
            Pen => "icons/square-pen.svg",
            ChevronRight => "icons/chevron-right.svg",
            ChevronDown => "icons/chevron-down.svg",
            Download => "icons/download.svg",
            Refresh => "icons/refresh-cw.svg",
            PanelRight => "icons/panel-right.svg",
            ArrowLeft => "icons/arrow-left.svg",
            ArrowRight => "icons/arrow-right.svg",
            Search => "icons/search.svg",
            Clock => "icons/clock.svg",
            Code => "icons/code.svg",
            Bot => "icons/bot.svg",
            Alert => "icons/triangle-alert.svg",
            Check => "icons/check.svg",
            X => "icons/x.svg",
            Lock => "icons/lock.svg",
            Database => "icons/database.svg",
            Brain => "icons/brain.svg",
            Columns => "icons/columns-3.svg",
            Terminal => "icons/square-terminal.svg",
            Hash => "icons/hash.svg",
            Bookmark => "icons/bookmark.svg",
            ListTree => "icons/list-tree.svg",
            Eraser => "icons/eraser.svg",
            Braces => "icons/braces.svg",
            Minus => "icons/minus.svg",
            Zap => "icons/zap.svg",
            Timer => "icons/timer.svg",
            Scroll => "icons/scroll-text.svg",
            Message => "icons/message-square.svg",
            ChevronUp => "icons/chevron-up.svg",
            ArrowDown => "icons/arrow-down.svg",
            CaseSensitive => "icons/case-sensitive.svg",
            WholeWord => "icons/whole-word.svg",
        };
        p.into()
    }
}

/// A 1px vertical hairline used between toolbar groups.
pub fn vsep(cx: &App) -> Div {
    div().w(u(1.)).h(u(16.)).mx_1().bg(cx.theme().border)
}

/// Muted small text.
pub fn muted(text: impl Into<SharedString>, cx: &App) -> Div {
    div().text_size(u(13.)).text_color(cx.theme().muted_foreground).child(text.into())
}

/// Inline error box.
pub fn error_box(text: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .px_3()
        .py_2()
        .rounded(u(5.))
        .border_1()
        .border_color(theme.danger.opacity(0.35))
        .bg(theme.danger.opacity(0.08))
        .text_size(u(13.))
        .text_color(theme.red_light)
        .child(text.into())
}

/// Inline notice (warning) box.
pub fn notice_box(text: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .px_3()
        .py(u(6.))
        .rounded(u(5.))
        .border_1()
        .border_color(theme.warning.opacity(0.3))
        .bg(theme.warning.opacity(0.07))
        .text_size(u(13.))
        .text_color(theme.yellow_light)
        .child(text.into())
}

/// Formats a duration in ms as "38 ms" / "4.1 s".
pub fn fmt_ms(ms: i64) -> String {
    if ms < 1000 { format!("{ms} ms") } else { format!("{:.1} s", ms as f64 / 1000.0) }
}

/// Formats a count with thin thousands separators: 12 345.
pub fn fmt_count(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 { format!("-{out}") } else { out }
}

pub fn plural(n: i64, one: &str, many: &str) -> String {
    format!("{} {}", fmt_count(n), if n == 1 { one } else { many })
}

/// Read a ui_state JSON value (blocking: call from a background task).
pub fn load_ui_json<T: serde::de::DeserializeOwned>(core: &dbviewer_core::Core, key: &str) -> Option<T> {
    let raw = core.ui_state(key).ok().flatten()?;
    serde_json::from_str(&raw).ok()
}

/// Store a ui_state JSON value in the background (in order, on the writer thread).
pub fn save_ui_json<T: serde::Serialize>(cx: &App, key: String, value: &T) {
    let Ok(json) = serde_json::to_string(value) else { return };
    crate::state::ui_set(cx, key, json);
}

/// A flat toolbar icon button with tooltip.
pub fn icon_button(id: impl Into<ElementId>, icon: DIcon, tooltip: &'static str) -> gpui_component::button::Button {
    use gpui_component::Sizable as _;
    use gpui_component::button::{Button, ButtonVariants as _};
    Button::new(id).icon(gpui_component::Icon::new(icon)).ghost().small().tooltip(tooltip)
}

/// Section header label (structure view, dialogs).
pub fn section(label: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_size(u(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(cx.theme().muted_foreground)
        .child(label.into())
}
