//! Dev-only visual check (OWNER: integrator). Build with `--features screenshot` and run with
//! `DBVIEWER_SCREENSHOT=/path/out.png [DBVIEWER_SCREENSHOT_DELAY_MS=3000]`: renders the window
//! offscreen to a PNG after the delay and quits. No screen-recording permission needed.
use gpui::*;

pub fn after_open<V: 'static + Render>(task: Task<anyhow::Result<WindowHandle<V>>>, cx: &mut App) {
    // dev builds only: a release build ignores the variable
    let Some(path) = std::env::var_os("DBVIEWER_SCREENSHOT").filter(|_| cfg!(any(debug_assertions, feature = "screenshot"))) else {
        task.detach();
        return;
    };
    let delay = std::env::var("DBVIEWER_SCREENSHOT_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(3000u64);
    cx.spawn(async move |cx: &mut AsyncApp| {
        let handle = match task.await {
            Ok(h) => h,
            Err(e) => {
                eprintln!("screenshot: window failed: {e:#}");
                return;
            }
        };
        cx.background_executor().timer(std::time::Duration::from_millis(delay)).await;
        let result = cx.update_window(handle.into(), |_, window, _| {
            window.refresh();
        });
        let _ = result;
        cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
        let shot = cx.update_window(handle.into(), |_, window, _| capture(window));
        match shot {
            Ok(Ok(())) => {}
            Ok(Err(e)) | Err(e) => eprintln!("screenshot: {e:#}"),
        }
        let _ = (&path,);
        cx.update(|cx| cx.quit());
    })
    .detach();

    #[cfg(feature = "screenshot")]
    fn capture(window: &mut Window) -> anyhow::Result<()> {
        let path = std::env::var_os("DBVIEWER_SCREENSHOT").unwrap();
        let img = window.render_to_image()?;
        img.save(&path)?;
        eprintln!("screenshot: saved {}", std::path::Path::new(&path).display());
        Ok(())
    }
    #[cfg(not(feature = "screenshot"))]
    fn capture(_window: &mut Window) -> anyhow::Result<()> {
        anyhow::bail!("build with --features screenshot")
    }
}
