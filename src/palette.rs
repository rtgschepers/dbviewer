//! Command palette (⌘K): fuzzy jump to tables, columns (`orders total`), connections, saved
//! queries, recent tables, projects and app actions. OWNER: shell agent.
use crate::actions::*;
use crate::assets::Lucide;
use crate::shell_fuzzy;
use crate::shell_widgets::keycap;
use crate::shell_workspace;
use crate::state;
use crate::theme::{u, ui};
use dbviewer_core::{SearchHit, SearchHitKind, TableRef};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::input::{Escape, Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_component::{Icon, IconName, Sizable as _, h_flex, v_flex};

const MAX_RESULTS: usize = 60;

#[derive(Clone)]
pub enum PaletteItem {
    Table { table: TableRef },
    Connection(String),
    Saved(String),
    Project(String),
    Action(&'static str),
}

impl PaletteItem {
    fn same(&self, other: &PaletteItem) -> bool {
        match (self, other) {
            (PaletteItem::Table { table: a }, PaletteItem::Table { table: b }) => a == b,
            (PaletteItem::Connection(a), PaletteItem::Connection(b))
            | (PaletteItem::Saved(a), PaletteItem::Saved(b))
            | (PaletteItem::Project(a), PaletteItem::Project(b)) => a == b,
            (PaletteItem::Action(a), PaletteItem::Action(b)) => a == b,
            _ => false,
        }
    }
}

pub enum PaletteEvent {
    /// `secondary`: ⌘↵ (open as a permanent tab / structure).
    Confirm { item: PaletteItem, secondary: bool },
    Dismiss,
}

impl EventEmitter<PaletteEvent> for CommandPalette {}

struct Entry {
    item: PaletteItem,
    icon: &'static str,
    label: SharedString,
    positions: Vec<usize>,
    hint: Option<SharedString>,
    keys: Option<&'static str>,
    score: i64,
}

/// (id, label, keys, icon)
const ACTIONS: &[(&str, &str, &str, &str)] = &[
    ("new-terminal", "New terminal", "⌘T", "square-terminal"),
    ("new-chat", "New chat", "⌘J", "bot-message-square"),
    ("new-connection", "New connection…", "⌘N", "plus"),
    ("import-env", "Import .env file…", "", "file-up"),
    ("new-project", "New project…", "", "folder-plus"),
    ("settings", "Settings", "⌘,", "settings"),
    ("shortcuts", "Keyboard shortcuts", "⌘/", "keyboard"),
    ("toggle-sidebar", "Toggle sidebar", "⌘B", "panel-left"),
    ("focus-sidebar", "Focus sidebar", "⌘E", "panel-left"),
    ("zoom-in", "Zoom in", "⌘=", "maximize-2"),
    ("zoom-out", "Zoom out", "⌘-", "minimize-2"),
    ("zoom-reset", "Reset zoom", "⌘0", "rotate-ccw"),
    ("close-tab", "Close tab", "⌘W", "x"),
    ("close-all-tabs", "Close all tabs", "", "x"),
    ("theme-dark", "Theme: Dark", "", "moon"),
    ("theme-light", "Theme: Light", "", "sun"),
    ("theme-system", "Theme: System", "", "monitor"),
];

/// Dispatches a palette action id (from `PaletteItem::Action`).
pub fn run_action(id: &str, window: &mut Window, cx: &mut App) {
    let action: Option<Box<dyn Action>> = match id {
        "new-terminal" => Some(Box::new(NewTerminal)),
        "new-chat" => Some(Box::new(NewChat)),
        "new-connection" => Some(Box::new(NewConnection)),
        "import-env" => Some(Box::new(ImportEnv)),
        "new-project" => Some(Box::new(NewProject)),
        "settings" => Some(Box::new(OpenSettings)),
        "shortcuts" => Some(Box::new(OpenShortcuts)),
        "toggle-sidebar" => Some(Box::new(ToggleSidebar)),
        "focus-sidebar" => Some(Box::new(FocusSidebar)),
        "zoom-in" => Some(Box::new(ZoomIn)),
        "zoom-out" => Some(Box::new(ZoomOut)),
        "zoom-reset" => Some(Box::new(ZoomReset)),
        "close-tab" => Some(Box::new(CloseTab)),
        "close-all-tabs" => Some(Box::new(CloseAllTabs)),
        "theme-dark" | "theme-light" | "theme-system" => {
            let t = id.trim_start_matches("theme-").to_string();
            state::update_settings(cx, |s| s.theme = t);
            None
        }
        _ => None,
    };
    if let Some(a) = action {
        window.dispatch_action(a, cx);
    }
}

pub struct CommandPalette {
    input: Entity<InputState>,
    recent: Vec<TableRef>,
    entries: Vec<Entry>,
    selected: usize,
    generation: u64,
    searching: bool,
    scroll: ScrollHandle,
    _sub: Subscription,
}

impl CommandPalette {
    pub fn new(recent: Vec<TableRef>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Jump to a table, column, connection or command…"));
        let sub = cx.subscribe_in(&input, window, |this, input, ev: &InputEvent, _, cx| match ev {
            InputEvent::Change => {
                let q = input.read(cx).value().to_string();
                this.update_query(q, cx);
            }
            InputEvent::PressEnter { secondary, .. } => this.confirm(*secondary, cx),
            _ => {}
        });
        input.update(cx, |i, cx| i.focus(window, cx));
        let mut this = CommandPalette {
            input,
            recent,
            entries: Vec::new(),
            selected: 0,
            generation: 0,
            searching: false,
            scroll: ScrollHandle::new(),
            _sub: sub,
        };
        this.update_query(String::new(), cx);
        this
    }

    fn local_entries(&self, q: &str, cx: &App) -> Vec<Entry> {
        let ws = shell_workspace::ws(cx);
        let ws = ws.read(cx);
        let conn_name = |id: &str| ws.conn(id).map(|c| c.name.clone()).unwrap_or_default();
        let mut out = Vec::new();
        if q.is_empty() {
            for (i, t) in self.recent.iter().take(8).enumerate() {
                if ws.conn(&t.conn_id).is_none() {
                    continue;
                }
                out.push(Entry {
                    item: PaletteItem::Table { table: t.clone() },
                    icon: "rotate-ccw-clock",
                    label: t.table.clone().into(),
                    positions: Vec::new(),
                    hint: Some(join_hint(&conn_name(&t.conn_id), &t.schema)),
                    keys: None,
                    score: 10_000 - i as i64,
                });
            }
        }
        for (id, label, keys, icon) in ACTIONS {
            if let Some((score, positions)) = shell_fuzzy::score(q, label) {
                out.push(Entry {
                    item: PaletteItem::Action(id),
                    icon,
                    label: (*label).into(),
                    positions,
                    hint: None,
                    keys: (!keys.is_empty()).then_some(*keys),
                    score: if q.is_empty() { 0 } else { score - 200 },
                });
            }
        }
        for p in &ws.projects {
            if p.id == ws.project_id {
                continue;
            }
            let label = format!("Switch to project {}", p.name);
            if !q.is_empty()
                && let Some((score, positions)) = shell_fuzzy::score(q, &label)
            {
                out.push(Entry {
                    item: PaletteItem::Project(p.id.clone()),
                    icon: "folder",
                    label: label.into(),
                    positions,
                    hint: None,
                    keys: None,
                    score: score - 250,
                });
            }
        }
        // Connections locally too (works before any schema index exists).
        if !q.is_empty() {
            for c in &ws.connections {
                if let Some((score, positions)) = shell_fuzzy::score(q, &c.name) {
                    out.push(Entry {
                        item: PaletteItem::Connection(c.id.clone()),
                        icon: "database",
                        label: c.name.clone().into(),
                        positions,
                        hint: Some(if ws.is_connected(&c.id) { "connected".into() } else { "connect".into() }),
                        keys: None,
                        score: score - 100,
                    });
                }
            }
        }
        out
    }

    fn update_query(&mut self, q: String, cx: &mut Context<Self>) {
        let q = q.trim().to_string();
        self.entries = self.local_entries(&q, cx);
        self.sort();
        self.selected = 0;
        self.scroll.scroll_to_item(0);
        self.generation += 1;
        cx.notify();
        if q.is_empty() {
            self.searching = false;
            return;
        }
        let generation = self.generation;
        let pid = shell_workspace::project_id(cx);
        self.searching = true;
        let query = q.clone();
        let task = state::call(cx, move |core| core.search_objects(&pid, &query, MAX_RESULTS));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.searching = false;
                if let Ok(hits) = res {
                    // keep the row the user arrowed to while the search ran
                    let moved_to = this.entries.get(this.selected).filter(|_| this.selected > 0).map(|e| e.item.clone());
                    let mut entries = this.local_entries(&q, cx);
                    // Core results replace the local connection matches.
                    if hits.iter().any(|h| h.kind == SearchHitKind::Connection) {
                        entries.retain(|e| !matches!(e.item, PaletteItem::Connection(_)));
                    }
                    entries.extend(hits.into_iter().map(|h| entry_from_hit(h, cx)));
                    this.entries = entries;
                    this.sort();
                    this.selected = moved_to.and_then(|m| this.entries.iter().position(|e| e.item.same(&m))).unwrap_or(0);
                    this.scroll.scroll_to_item(this.selected);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn sort(&mut self) {
        self.entries.sort_by(|a, b| b.score.cmp(&a.score));
        self.entries.truncate(MAX_RESULTS);
    }

    fn confirm(&mut self, secondary: bool, cx: &mut Context<Self>) {
        match self.entries.get(self.selected) {
            Some(e) => cx.emit(PaletteEvent::Confirm { item: e.item.clone(), secondary }),
            None => cx.emit(PaletteEvent::Dismiss),
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            return;
        }
        let len = self.entries.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }
}

fn join_hint(conn: &str, schema: &str) -> SharedString {
    if schema.is_empty() { conn.to_string().into() } else { format!("{conn} · {schema}").into() }
}

fn entry_from_hit(h: SearchHit, cx: &App) -> Entry {
    let ws = shell_workspace::ws(cx);
    let conn_name = ws.read(cx).conn(&h.conn_id).map(|c| c.name.clone()).unwrap_or_default();
    // Without a space the user is looking for a table: rank tables above column hits.
    let table_bias = match h.kind {
        SearchHitKind::Table | SearchHitKind::View | SearchHitKind::MaterializedView if !h.label.contains(' ') && h.column.is_empty() => 1_000_000,
        _ => 0,
    };
    let score = (h.score * 100.) as i64 + if h.column.is_empty() { table_bias } else { 0 };
    let (item, icon, hint) = match h.kind {
        SearchHitKind::Table | SearchHitKind::View | SearchHitKind::MaterializedView | SearchHitKind::Column => {
            let icon = match h.kind {
                SearchHitKind::View => "eye",
                SearchHitKind::MaterializedView => "layers",
                SearchHitKind::Column => "columns-3",
                _ => "table",
            };
            (
                PaletteItem::Table { table: TableRef { conn_id: h.conn_id.clone(), schema: h.schema.clone(), table: h.table.clone() } },
                icon,
                Some(join_hint(&conn_name, &h.schema)),
            )
        }
        SearchHitKind::SavedQuery => (PaletteItem::Saved(h.saved_id.clone()), "bookmark", (!conn_name.is_empty()).then(|| conn_name.clone().into())),
        SearchHitKind::Connection => {
            let connected = ws.read(cx).is_connected(&h.conn_id);
            (PaletteItem::Connection(h.conn_id.clone()), "database", Some(if connected { "connected".into() } else { "connect".into() }))
        }
    };
    Entry { item, icon, label: h.label.into(), positions: h.positions, hint, keys: None, score }
}

#[cfg(any(debug_assertions, feature = "screenshot"))]
impl CommandPalette {
    /// DBG-HARNESS (dev builds only)
    pub fn dbg_input(&self) -> Entity<InputState> {
        self.input.clone()
    }
    pub fn dbg_query(&mut self, q: String, cx: &mut Context<Self>) {
        self.update_query(q, cx);
    }
}

impl Focusable for CommandPalette {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for CommandPalette {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = ui(cx);
        let rows: Vec<AnyElement> = self
            .entries
            .iter()
            .enumerate()
            .map(|(ix, e)| {
                let selected = ix == self.selected;
                h_flex()
                    .id(ix)
                    .h(u(34.))
                    .flex_none()
                    .px(u(12.))
                    .gap(u(10.))
                    .rounded(px(4.))
                    .text_size(u(14.))
                    .when(selected, |el| el.bg(c.selected))
                    .when(!selected, |el| el.hover(|s| s.bg(c.hover)))
                    .child(Icon::new(Lucide(e.icon)).size(u(15.)).text_color(c.muted))
                    .child(
                        div()
                            .flex_none()
                            .max_w(u(330.))
                            .truncate()
                            .text_color(c.text)
                            .child(shell_fuzzy::highlighted(e.label.clone(), &e.positions, c.match_fg)),
                    )
                    .child(div().flex_1().min_w_0().truncate().text_size(u(13.)).text_color(c.placeholder).children(e.hint.clone()))
                    .when_some(e.keys, |el, k| el.child(keycap(k, cx)))
                    .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                        this.selected = ix;
                        this.confirm(ev.modifiers().platform, cx);
                    }))
                    .into_any_element()
            })
            .collect();
        let empty = rows.is_empty();

        v_flex()
            .w(u(660.))
            .max_h(u(500.))
            .bg(c.popover)
            .border_1()
            .border_color(c.border)
            .rounded(px(8.))
            .shadow_lg()
            .overflow_hidden()
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.move_selection(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.move_selection(1, cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|_, _: &Escape, _, cx| cx.emit(PaletteEvent::Dismiss)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(PaletteEvent::Dismiss)))
            .child(
                h_flex()
                    .flex_none()
                    .h(u(48.))
                    .px(u(14.))
                    .gap(u(8.))
                    .border_b_1()
                    .border_color(c.border)
                    .child(Icon::new(IconName::Search).size(u(16.)).text_color(c.placeholder))
                    .child(div().flex_1().child(Input::new(&self.input).large().appearance(false))),
            )
            .child(
                v_flex()
                    .id("palette-results")
                    .flex_shrink(1.)
                    .min_h_0()
                    .p(u(6.))
                    .track_scroll(&self.scroll)
                    .overflow_y_scroll()
                    .children(rows)
                    .when(empty, |el| {
                        el.child(div().px(u(12.)).py(u(10.)).text_size(u(14.)).text_color(c.placeholder).child(if self.searching {
                            "Searching…"
                        } else {
                            "No matches. Tables of open connections are searchable."
                        }))
                    }),
            )
            .child(
                h_flex()
                    .flex_none()
                    .h(u(34.))
                    .px(u(14.))
                    .gap(u(14.))
                    .border_t_1()
                    .border_color(c.border)
                    .text_size(u(12.5))
                    .text_color(c.placeholder)
                    .child(h_flex().gap(u(4.)).child(keycap("↵", cx)).child("open"))
                    .child(h_flex().gap(u(4.)).child(keycap("⌘↵", cx)).child("open in new tab"))
                    .child(h_flex().gap(u(4.)).child(keycap("esc", cx)).child("close"))
                    .child(div().flex_1())
                    .child("“orders total” finds columns"),
            )
    }
}
