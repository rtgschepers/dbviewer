//! Small shared UI pieces for the shell dialogs (segmented control, labeled fields, section
//! headers, key caps). OWNER: shell agent.
use crate::theme::{u, ui};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::h_flex;
use std::rc::Rc;

/// A compact segmented control. `on_select` receives the index of the clicked option.
pub fn segmented(
    id: impl Into<ElementId>,
    options: &[&'static str],
    selected: usize,
    on_select: impl Fn(usize, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Stateful<Div> {
    let c = ui(cx);
    let on_select = Rc::new(on_select);
    h_flex()
        .id(id)
        .h(u(32.))
        .p(px(3.))
        .gap(px(2.))
        .rounded(px(5.))
        .bg(c.bg)
        .border_1()
        .border_color(c.border)
        .children(options.iter().enumerate().map(|(ix, label)| {
            let is_sel = ix == selected;
            let on_select = on_select.clone();
            div()
                .id(ix)
                .h_full()
                .flex_1()
                .px(u(12.))
                .flex()
                .items_center()
                .justify_center()
                .whitespace_nowrap()
                .rounded(px(3.))
                .text_size(u(13.))
                .cursor_pointer()
                .when(is_sel, |this| this.bg(c.selected).text_color(c.text))
                .when(!is_sel, |this| this.text_color(c.muted).hover(move |s| s.text_color(c.text)))
                .child(*label)
                .on_click(move |_, window, cx| on_select(ix, window, cx))
        }))
}

/// A small muted label above a form control.
pub fn field(label: impl Into<SharedString>, child: impl IntoElement, cx: &App) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(u(6.))
        .min_w_0()
        .flex_1()
        .child(div().text_size(u(12.5)).text_color(ui(cx).muted).child(label.into()))
        .child(child)
}

/// Small muted section header (Delta style: sentence case, medium weight).
pub fn section_label(label: impl Into<SharedString>, cx: &App) -> Div {
    div().text_size(u(12.)).font_weight(FontWeight::MEDIUM).text_color(ui(cx).muted).child(label.into())
}

/// Muted helper text.
pub fn hint(text: impl Into<SharedString>, cx: &App) -> Div {
    div().text_size(u(12.5)).text_color(ui(cx).muted).child(text.into())
}

/// A key cap label like "⌘K".
pub fn keycap(keys: impl Into<SharedString>, cx: &App) -> Div {
    let c = ui(cx);
    div()
        .flex_none()
        .px(u(6.))
        .h(u(20.))
        .flex()
        .items_center()
        .rounded(px(3.))
        .border_1()
        .border_color(c.border)
        .bg(c.elevated)
        .text_size(u(12.))
        .text_color(c.muted)
        .child(keys.into())
}

/// A 1px horizontal hairline.
pub fn hairline(cx: &App) -> Div {
    div().h(px(1.)).w_full().flex_none().bg(ui(cx).border)
}

/// Formats a row estimate compactly: 950, 12.3k, 4.1M.
pub fn compact_count(n: i64) -> Option<SharedString> {
    if n < 0 {
        return None;
    }
    let n = n as f64;
    Some(
        // the unit is picked on the rounded value: 999_950 is "1M", not "1000k"
        if n < 1000. {
            format!("{n}")
        } else if n < 999_950. {
            format!("{:.1}k", n / 1000.).replace(".0k", "k")
        } else if n < 999_950_000. {
            format!("{:.1}M", n / 1_000_000.).replace(".0M", "M")
        } else {
            format!("{:.1}B", n / 1_000_000_000.).replace(".0B", "B")
        }
        .into(),
    )
}

/// A small round dot (connection color, status).
pub fn dot(color: Hsla, size: f32) -> Div {
    div().flex_none().size(u(size)).rounded_full().bg(color)
}

/// A hollow ring (connection without color / not connected).
pub fn ring(color: Hsla, size: f32) -> Div {
    div().flex_none().size(u(size)).rounded_full().border_1().border_color(color)
}

/// A 28px ghost icon button (title bar, panel headers).
pub fn icon_button(id: impl Into<ElementId>, icon: impl Into<gpui_component::Icon>) -> gpui_component::button::Button {
    use gpui_component::button::ButtonVariants as _;
    use gpui_component::Sizable as _;
    gpui_component::button::Button::new(id).icon(icon).ghost().small().w(u(28.)).h(u(28.))
}

/// A 32px text input with 14px text (dialogs, settings).
pub fn text_input(state: &Entity<gpui_component::input::InputState>) -> gpui_component::input::Input {
    use gpui_component::Sizable as _;
    gpui_component::input::Input::new(state).large().h(u(32.))
}

#[cfg(test)]
mod tests {
    use super::compact_count;

    #[test]
    fn compact_counts_round_into_the_next_unit() {
        let c = |n| compact_count(n).unwrap().to_string();
        assert_eq!(c(950), "950");
        assert_eq!(c(12_300), "12.3k");
        assert_eq!(c(999_949), "999.9k");
        assert_eq!(c(999_950), "1M");
        assert_eq!(c(4_100_000), "4.1M");
        assert_eq!(c(999_999_999), "1B");
    }
}
