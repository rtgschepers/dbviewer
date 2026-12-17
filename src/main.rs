mod actions;
mod app;
mod assets;
mod connection_dialog;
mod console_model;
mod console_blocks;
mod console_view;
mod data_ai;
mod data_dialogs;
mod data_sql;
mod data_ui;
mod grid;
mod palette;
mod project_switcher;
mod result_view;
mod settings_view;
mod shell_dialogs;
mod shell_fuzzy;
mod shell_menu;
mod shell_widgets;
mod shell_workspace;
mod sidebar;
mod sql_run;
mod screenshot;
mod state;
mod structure_view;
mod table_view;
mod terminal_view;
mod theme;
mod views;

use gpui::*;
use gpui_component::{Root, TitleBar};

fn main() {
    gpui_platform::application().with_assets(assets::Assets).run(|cx: &mut App| {
        gpui_component::init(cx);
        state::init(cx);
        theme::init(cx);
        actions::init(cx);
        shell_workspace::init(cx);
        app::init(cx);

        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                state::core(cx).shutdown();
                cx.quit();
            }
        })
        .detach();

        let window_bounds = app::restore_window_bounds(cx)
            .unwrap_or_else(|| WindowBounds::Windowed(Bounds::centered(None, size(px(1360.), px(860.)), cx)));
        let options = WindowOptions {
            window_bounds: Some(window_bounds),
            window_min_size: Some(size(px(860.), px(520.))),
            titlebar: Some(TitlebarOptions {
                title: Some("DB Viewer".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(14.), px(15.))),
            }),
            app_id: Some("dbviewer".into()),
            ..TitleBar::window_options()
        };
        let window = cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| app::DbApp::new(window, cx));
            cx.new(|cx| Root::new(view, window, cx))
        });
        screenshot::after_open(window, cx);
        cx.activate(true);
    });
}
