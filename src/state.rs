//! Shared app state: the `Core` handle and the user settings as GPUI globals.
//! OWNER: shell agent (additions by others are fine; keep these signatures).
use dbviewer_core::{Core, Error, ErrorCode, Settings};
use gpui::{App, AppContext as _, Global, Task};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Sender, channel, sync_channel};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub struct AppCore(pub Arc<Core>);
impl Global for AppCore {}

pub struct AppSettings(pub Settings);
impl Global for AppSettings {}

pub fn init(cx: &mut App) {
    let core = Core::open().unwrap_or_else(|e| panic!("dbviewer: cannot open app data: {e}"));
    let settings = guard(|| core.settings()).unwrap_or_default();
    cx.set_global(AppCore(core));
    cx.set_global(AppSettings(settings));
}

/// The core facade. Its methods block: call them through `run` (or `cx.background_spawn`).
pub fn core(cx: &App) -> Arc<Core> {
    cx.global::<AppCore>().0.clone()
}

/// Runs `f` with the core on a background thread. Await the task from `cx.spawn(..)`:
/// ```ignore
/// let task = state::run(cx, move |core| core.tables(&conn, &schema, false));
/// cx.spawn(async move |this, cx| { let tables = task.await; this.update(cx, |this, cx| ...) }).detach();
/// ```
pub fn run<T: Send + 'static>(cx: &App, f: impl FnOnce(&Core) -> T + Send + 'static) -> Task<T> {
    let core = core(cx);
    cx.background_spawn(async move { f(&core) })
}

/// Like `run` for fallible core calls, but a panic inside `f` (e.g. a core method that is not
/// implemented yet) becomes an `ErrorCode::Internal` error instead of taking the app down.
pub fn call<T: Send + 'static>(
    cx: &App,
    f: impl FnOnce(&Core) -> dbviewer_core::Result<T> + Send + 'static,
) -> Task<dbviewer_core::Result<T>> {
    let core = core(cx);
    cx.background_spawn(async move { guard(|| f(&core)).unwrap_or_else(Err) })
}

/// Runs `f`, turning a panic into an error.
pub fn guard<T>(f: impl FnOnce() -> T) -> dbviewer_core::Result<T> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|payload| {
        let msg = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "internal error".into());
        Error::new(ErrorCode::Internal, msg)
    })
}

/// Reads a UI state value synchronously (startup only: window bounds, last project, ...).
pub fn ui_get(cx: &App, key: &str) -> Option<String> {
    let core = core(cx);
    guard(|| core.ui_state(key)).ok().and_then(|r| r.ok()).flatten()
}

type WriteJob = Box<dyn FnOnce(&Core) + Send>;
static WRITER: OnceLock<Sender<WriteJob>> = OnceLock::new();

/// Runs a persisting write on the one writer thread, so writes land in the order they were
/// made (two quick tab-list saves on pool threads could otherwise land the older one last).
pub fn persist(cx: &App, job: impl FnOnce(&Core) + Send + 'static) {
    let tx = WRITER.get_or_init(|| {
        let core = core(cx);
        let (tx, rx) = channel::<WriteJob>();
        std::thread::Builder::new()
            .name("dbviewer-writer".into())
            .spawn(move || {
                for job in rx {
                    let _ = guard(|| job(&core));
                }
            })
            .expect("dbviewer: cannot start the writer thread");
        tx
    });
    let _ = tx.send(Box::new(job));
}

/// Waits (up to 2 s) until the queued writes are done; before the window closes / app quits.
pub fn flush_writes() {
    let Some(tx) = WRITER.get() else { return };
    let (done_tx, done_rx) = sync_channel::<()>(1);
    if tx.send(Box::new(move |_| {
        let _ = done_tx.send(());
    }))
    .is_ok()
    {
        let _ = done_rx.recv_timeout(Duration::from_secs(2));
    }
}

/// Writes a UI state value on the writer thread (in order).
pub fn ui_set(cx: &App, key: impl Into<String>, value: impl Into<String>) {
    let (key, value) = (key.into(), value.into());
    persist(cx, move |core| {
        if let Err(e) = core.set_ui_state(&key, &value) {
            eprintln!("dbviewer: could not save {key}: {e}");
        }
    });
}

pub fn settings(cx: &App) -> &Settings {
    &cx.global::<AppSettings>().0
}

/// Changes and persists the settings, then re-renders all windows.
pub fn update_settings(cx: &mut App, f: impl FnOnce(&mut Settings)) {
    let before = cx.global::<AppSettings>().0.clone();
    f(&mut cx.global_mut::<AppSettings>().0);
    let s = cx.global::<AppSettings>().0.clone();
    if s.theme != before.theme || s.zoom != before.zoom {
        crate::theme::apply(cx);
    }
    persist(cx, move |core| {
        if let Err(e) = core.save_settings(&s) {
            eprintln!("dbviewer: could not save settings: {e}");
        }
    });
    cx.refresh_windows();
}
