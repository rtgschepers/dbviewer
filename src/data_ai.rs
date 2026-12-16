//! AI helpers for the data views: model defaults and streaming `Core::ai_run` events into an
//! entity (no timers: events are forwarded through a channel only while a request runs).
//! OWNER: data agent.
use dbviewer_core::{AiAnswer, AiEvent, AiProvider, AiRequest, Result};
use gpui::*;

use crate::state;

/// The model new requests start with: `settings.ai_model` ("" = Claude's own default). Claude is
/// the only provider; the argument is kept for callers and ignored.
pub fn default_model(_provider: AiProvider, cx: &App) -> String {
    state::settings(cx).ai_model.trim().to_string()
}

/// Runs an AI request on a background thread and streams its events to `on_event` on the UI
/// thread, then calls `on_done` with the answer. Drop the returned task to stop listening
/// (use `Core::cancel_ai` to stop the request itself).
pub fn run_streaming<T: 'static>(
    req: AiRequest,
    window: &mut Window,
    cx: &mut Context<T>,
    on_event: impl Fn(&mut T, AiEvent, &mut Window, &mut Context<T>) + 'static,
    on_done: impl FnOnce(&mut T, Result<AiAnswer>, &mut Window, &mut Context<T>) + 'static,
) -> Task<()> {
    let (tx, rx) = async_channel::unbounded::<AiEvent>();
    let task = state::run(cx, move |core| {
        let res = core.ai_run(&req, &mut |ev| {
            let _ = tx.try_send(ev);
        });
        drop(tx);
        res
    });
    cx.spawn_in(window, async move |this, cx| {
        while let Ok(ev) = rx.recv().await {
            if this.update_in(cx, |this, window, cx| on_event(this, ev, window, cx)).is_err() {
                return;
            }
        }
        let res = task.await;
        this.update_in(cx, |this, window, cx| on_done(this, res, window, cx)).ok();
    })
}
