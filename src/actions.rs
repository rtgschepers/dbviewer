//! App-level actions, key bindings and the macOS menu bar. OWNER: shell agent.
use gpui::{App, KeyBinding, Menu, MenuItem, OsAction, SystemMenuType, actions};
use gpui_component::input;

actions!(
    dbviewer,
    [
        Quit,
        HideApp,
        HideOtherApps,
        ShowAllApps,
        Minimize,
        Zoom,
        // shell
        OpenPalette,
        NewTerminal,
        NewChat,
        NewConnection,
        ImportEnv,
        CloseTab,
        CloseAllTabs,
        NextTab,
        PrevTab,
        SelectTab1,
        SelectTab2,
        SelectTab3,
        SelectTab4,
        SelectTab5,
        SelectTab6,
        SelectTab7,
        SelectTab8,
        SelectTab9,
        ToggleSidebar,
        FocusSidebar,
        OpenSettings,
        OpenShortcuts,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        NewProject,
        // sidebar tree (key context "Sidebar")
        SelectPrev,
        SelectNext,
        OpenSelected,
        OpenSelectedStructure,
        CollapseSelected,
        ExpandSelected,
        FilterSidebar,
    ]
);

/// All app shortcuts as (group, keys, description), for the shortcuts dialog.
pub const SHORTCUTS: &[(&str, &str, &str)] = &[
    ("General", "⌘K", "Jump to table, column, connection or command"),
    ("General", "⌘T", "New terminal for the active connection"),
    ("General", "⌘J", "New chat for the active connection"),
    ("General", "⌘N", "New connection"),
    ("General", "⌘W", "Close tab"),
    ("General", "⌘1 … ⌘9", "Go to tab 1 … 9 (⌘9: last)"),
    ("General", "⌃⇥ / ⌃⇧⇥", "Next / previous tab"),
    ("General", "⌘B", "Toggle sidebar"),
    ("General", "⌘E", "Focus sidebar"),
    ("General", "⌘,", "Settings"),
    ("General", "⌘= / ⌘- / ⌘0", "Zoom in / out / reset"),
    ("General", "⌘/", "Keyboard shortcuts"),
    ("Tabs", "Click in sidebar", "Open in a preview tab (replaced by the next one)"),
    ("Tabs", "Double-click", "Open as a permanent tab / pin the preview tab"),
    ("Tabs", "Middle-click / ⇧-click", "Close tab"),
    ("Tabs", "Drag", "Reorder tabs"),
    ("Sidebar", "Type in filter / ⌘F", "Filter tables of the open connections"),
    ("Sidebar", "Esc", "Clear the filter"),
    ("Sidebar", "↵ (in filter)", "Open the first match"),
    ("Sidebar", "↑ ↓ ← →", "Move, collapse, expand"),
    ("Sidebar", "↵", "Open table / connect"),
    ("Sidebar", "⌘↵", "Open structure"),
    ("Sidebar", "Drag a connection", "Reorder connections"),
    ("Table data", "↵ / F2 / type", "Edit cell"),
    ("Table data", "⌘S", "Review and save changes"),
    ("Table data", "⌘Z / ⇧⌘Z", "Undo / redo a staged change"),
    ("Table data", "⌘R / F5", "Refresh"),
    ("Table data", "⌘C / ⇧⌘C", "Copy / copy with headers"),
    ("Terminal", "⌘↵", "Run statement at cursor or selection"),
    ("Terminal", "⇧⌘↵", "Run all"),
    ("Terminal", "⌘.", "Cancel query"),
    ("Terminal", "⌘S", "Save query"),
    ("Chat", "↵", "Send"),
    ("Chat", "⇧↵", "New line"),
    ("Chat", "⌘↵ (empty composer)", "Run the latest AI query"),
    ("Chat", "↑ (empty composer)", "Previous question"),
    ("Chat", "⌘.", "Stop"),
    ("Chat", "⌘L", "Focus input"),
    ("Chat", "⌘K", "Clear chat"),
];

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-h", HideApp, None),
        KeyBinding::new("alt-cmd-h", HideOtherApps, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("cmd-k", OpenPalette, None),
        KeyBinding::new("cmd-p", OpenPalette, None),
        KeyBinding::new("cmd-t", NewTerminal, None),
        KeyBinding::new("cmd-j", NewChat, None),
        KeyBinding::new("cmd-n", NewConnection, Some("DbApp")),
        KeyBinding::new("cmd-w", CloseTab, None),
        KeyBinding::new("ctrl-tab", NextTab, None),
        KeyBinding::new("ctrl-shift-tab", PrevTab, None),
        KeyBinding::new("cmd-}", NextTab, None),
        KeyBinding::new("cmd-{", PrevTab, None),
        KeyBinding::new("cmd-shift-]", NextTab, None),
        KeyBinding::new("cmd-shift-[", PrevTab, None),
        KeyBinding::new("cmd-1", SelectTab1, None),
        KeyBinding::new("cmd-2", SelectTab2, None),
        KeyBinding::new("cmd-3", SelectTab3, None),
        KeyBinding::new("cmd-4", SelectTab4, None),
        KeyBinding::new("cmd-5", SelectTab5, None),
        KeyBinding::new("cmd-6", SelectTab6, None),
        KeyBinding::new("cmd-7", SelectTab7, None),
        KeyBinding::new("cmd-8", SelectTab8, None),
        KeyBinding::new("cmd-9", SelectTab9, None),
        KeyBinding::new("cmd-b", ToggleSidebar, None),
        KeyBinding::new("cmd-e", FocusSidebar, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-/", OpenShortcuts, None),
        KeyBinding::new("cmd-=", ZoomIn, None),
        KeyBinding::new("cmd-+", ZoomIn, None),
        KeyBinding::new("cmd--", ZoomOut, None),
        KeyBinding::new("cmd-0", ZoomReset, None),
        KeyBinding::new("up", SelectPrev, Some("Sidebar")),
        KeyBinding::new("down", SelectNext, Some("Sidebar")),
        KeyBinding::new("enter", OpenSelected, Some("Sidebar")),
        KeyBinding::new("cmd-enter", OpenSelectedStructure, Some("Sidebar")),
        KeyBinding::new("left", CollapseSelected, Some("Sidebar")),
        KeyBinding::new("right", ExpandSelected, Some("Sidebar")),
        KeyBinding::new("cmd-f", FilterSidebar, Some("Sidebar")),
        // staged table edits (the cell editor's own Input bindings win while it is open)
        KeyBinding::new("cmd-z", input::Undo, Some("DataGrid")),
        KeyBinding::new("cmd-shift-z", input::Redo, Some("DataGrid")),
    ]);

    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &HideApp, cx| cx.hide());
    cx.on_action(|_: &HideOtherApps, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAllApps, cx| cx.unhide_other_apps());
    cx.on_action(|_: &Minimize, cx| {
        cx.defer(|cx| {
            if let Some(window) = cx.active_window() {
                window.update(cx, |_, window, _| window.minimize_window()).ok();
            }
        })
    });
    cx.on_action(|_: &Zoom, cx| {
        cx.defer(|cx| {
            if let Some(window) = cx.active_window() {
                window.update(cx, |_, window, _| window.zoom_window()).ok();
            }
        })
    });
    cx.on_action(|_: &ZoomIn, cx| set_zoom(cx, |z| z + 0.1));
    cx.on_action(|_: &ZoomOut, cx| set_zoom(cx, |z| z - 0.1));
    cx.on_action(|_: &ZoomReset, cx| set_zoom(cx, |_| 1.0));

    set_menus(cx);
}

fn set_zoom(cx: &mut App, f: impl FnOnce(f32) -> f32) {
    let z = crate::state::settings(cx).zoom;
    let next = ((f(z) * 10.).round() / 10.).clamp(0.7, 1.6);
    if (next - z).abs() > f32::EPSILON {
        crate::state::update_settings(cx, |s| s.zoom = next);
    }
}

fn set_menus(cx: &mut App) {
    cx.set_menus([
        Menu::new("DB Viewer").items([
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide DB Viewer", HideApp),
            MenuItem::action("Hide Others", HideOtherApps),
            MenuItem::action("Show All", ShowAllApps),
            MenuItem::separator(),
            MenuItem::action("Quit DB Viewer", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Connection…", NewConnection),
            MenuItem::action("Import .env File…", ImportEnv),
            MenuItem::action("New Terminal", NewTerminal),
            MenuItem::action("New Chat", NewChat),
            MenuItem::action("New Project…", NewProject),
            MenuItem::separator(),
            MenuItem::action("Go to…", OpenPalette),
            MenuItem::separator(),
            MenuItem::action("Close Tab", CloseTab),
            MenuItem::action("Close All Tabs", CloseAllTabs),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", input::Undo, OsAction::Undo),
            MenuItem::os_action("Redo", input::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::action("Focus Sidebar", FocusSidebar),
            MenuItem::separator(),
            MenuItem::action("Zoom In", ZoomIn),
            MenuItem::action("Zoom Out", ZoomOut),
            MenuItem::action("Actual Size", ZoomReset),
            MenuItem::separator(),
            MenuItem::action("Next Tab", NextTab),
            MenuItem::action("Previous Tab", PrevTab),
            MenuItem::separator(),
            MenuItem::action("Keyboard Shortcuts", OpenShortcuts),
        ]),
        Menu::new("Window").items([MenuItem::action("Minimize", Minimize), MenuItem::action("Zoom", Zoom)]),
    ]);
}
