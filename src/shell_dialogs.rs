//! Small shell dialogs and helpers: confirm, text prompt, password prompt, connect-with-password,
//! notifications. OWNER: shell agent.
use crate::shell_workspace;
use crate::theme::u;
use dbviewer_core::ErrorCode;
use gpui::*;
use gpui_component::button::ButtonVariant;
use gpui_component::dialog::AlertDialog;
use gpui_component::input::{InputEvent, InputState};
use gpui_component::notification::Notification;
use gpui_component::{WindowExt as _, v_flex};
use std::cell::Cell;
use std::rc::Rc;

pub fn notify_error(window: &mut Window, cx: &mut App, message: impl Into<SharedString>) {
    window.push_notification(Notification::error(message.into()), cx);
}

pub fn notify_ok(window: &mut Window, cx: &mut App, message: impl Into<SharedString>) {
    window.push_notification(Notification::success(message.into()), cx);
}

/// Confirmation dialog; `on_ok` runs when confirmed.
pub fn confirm(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    ok_text: impl Into<SharedString>,
    danger: bool,
    on_ok: impl Fn(&mut Window, &mut App) + 'static,
) {
    let (title, description, ok_text) = (title.into(), description.into(), ok_text.into());
    let on_ok = Rc::new(on_ok);
    window.open_alert_dialog(cx, move |alert: AlertDialog, _, _| {
        let on_ok = on_ok.clone();
        let alert = alert
            .confirm()
            .width(px(400.))
            .title(title.clone())
            .description(description.clone())
            .ok_text(ok_text.clone());
        let alert = if danger { alert.ok_variant(ButtonVariant::Danger) } else { alert };
        alert.on_ok(move |_, window, cx| {
                on_ok(window, cx);
                true
            })
    });
}

/// Single-line text prompt (rename project, new project, save query name ...).
pub fn prompt_text(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    placeholder: impl Into<SharedString>,
    default: impl Into<SharedString>,
    ok_text: impl Into<SharedString>,
    on_ok: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    prompt(window, cx, title.into(), None, placeholder.into(), default.into(), ok_text.into(), false, Rc::new(on_ok));
}

/// Password prompt (PasswordMode::Ask / ErrorCode::PasswordRequired).
pub fn prompt_password(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    on_ok: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    prompt(window, cx, title.into(), Some(description.into()), "Password".into(), "".into(), "Connect".into(), true, Rc::new(on_ok));
}

#[allow(clippy::too_many_arguments)]
fn prompt(
    window: &mut Window,
    cx: &mut App,
    title: SharedString,
    description: Option<SharedString>,
    placeholder: SharedString,
    default: SharedString,
    ok_text: SharedString,
    masked: bool,
    on_ok: Rc<dyn Fn(String, &mut Window, &mut App)>,
) {
    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).masked(masked).default_value(default));
    // Enter submits.
    let sub = {
        let on_ok = on_ok.clone();
        window.subscribe(&input, cx, move |input, ev: &InputEvent, window, cx: &mut App| {
            if let InputEvent::PressEnter { .. } = ev {
                let value = input.read(cx).value().to_string();
                window.close_dialog(cx);
                on_ok(value, window, cx);
            }
        })
    };
    let sub = Rc::new(Cell::new(Some(sub)));
    let first = Cell::new(true);
    window.open_alert_dialog(cx, move |alert: AlertDialog, window, cx| {
        if first.replace(false) {
            input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        }
        let input_ok = input.clone();
        let on_ok = on_ok.clone();
        let sub = sub.clone();
        let alert = alert.confirm().width(px(400.)).title(title.clone());
        let alert = match description.clone() {
            Some(d) => alert.description(d),
            None => alert,
        };
        alert
            .child(v_flex().w_full().pt(u(4.)).child(crate::shell_widgets::text_input(&input)))
            .ok_text(ok_text.clone())
            .on_ok(move |_, window, cx| {
                let value = input_ok.read(cx).value().to_string();
                on_ok(value, window, cx);
                true
            })
            .on_close(move |_, _, _| {
                sub.take();
            })
    });
}

/// Makes sure `conn_id` is connected (asking for a password when needed), then runs `then`.
/// Errors are shown as notifications. `then` always runs later (never inside the caller).
pub fn ensure_connected(conn_id: &str, window: &mut Window, cx: &mut App, then: impl FnOnce(&mut Window, &mut App) + 'static) {
    let ws = shell_workspace::ws(cx);
    if ws.read(cx).is_connected(conn_id) {
        // Deferred: callers usually hold a mutable borrow of the entity `then` updates.
        window.defer(cx, then);
        return;
    }
    connect_with(conn_id.to_string(), None, Box::new(then), window, cx);
}

fn connect_with(
    conn_id: String,
    password: Option<String>,
    then: Box<dyn FnOnce(&mut Window, &mut App)>,
    window: &mut Window,
    cx: &mut App,
) {
    let ws = shell_workspace::ws(cx);
    let task = ws.update(cx, |ws, cx| ws.connect(&conn_id, password, cx));
    window
        .spawn(cx, async move |cx| {
            let res = task.await;
            cx.update(|window, cx| match res {
                Ok(_) => then(window, cx),
                Err(e) if e.code == ErrorCode::PasswordRequired => {
                    let name = shell_workspace::connection(cx, &conn_id).map(|c| c.name).unwrap_or_default();
                    let then = Cell::new(Some(then));
                    let id = conn_id.clone();
                    prompt_password(
                        window,
                        cx,
                        format!("Connect to {name}"),
                        if e.message.is_empty() { "Enter the password for this connection.".to_string() } else { e.message.clone() },
                        move |pw, window, cx| {
                            if let Some(then) = then.take() {
                                connect_with(id.clone(), Some(pw), then, window, cx);
                            }
                        },
                    );
                }
                Err(e) => {
                    let name = shell_workspace::connection(cx, &conn_id).map(|c| c.name).unwrap_or_default();
                    notify_error(window, cx, format!("{name}: {}", e.message));
                }
            })
            .ok();
        })
        .detach();
}
