//! Sidebar: connections of the current project as a lazy tree (connection → schemas → tables /
//! views → columns), filter, keyboard navigation, context menus, drag to reorder, saved queries.
//! OWNER: shell agent.
use crate::actions::{
    CollapseSelected, ExpandSelected, FilterSidebar, OpenSelected, OpenSelectedStructure, SelectNext, SelectPrev,
};
use crate::assets::Lucide;
use crate::shell_dialogs::{confirm, ensure_connected, notify_error, prompt_text};
use crate::shell_fuzzy;
use crate::shell_menu;
use crate::shell_widgets::{compact_count, dot, icon_button, ring};
use crate::shell_workspace::{self, WsEvent};
use crate::state;
use crate::theme::{conn_color, u, ui};
use dbviewer_core::{Column, ConnectionConfig, Driver, SavedQuery, SchemaInfo, Table, TableKind, TableRef};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::input::{Input, InputEvent, InputState, MoveDown};
use gpui_component::menu::{ContextMenuExt as _, PopupMenu};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{Icon, IconName, h_flex, v_flex};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

const INDENT: f32 = 14.;
const BASE_PAD: f32 = 10.;

pub enum SidebarEvent {
    OpenTable { table: TableRef, preview: bool, focus: bool },
    OpenStructure(TableRef),
    OpenTerminal { conn_id: String, schema: String, sql: Option<String> },
    OpenChat { conn_id: String, schema: String },
    /// A connection was deleted: close its tabs.
    ConnectionRemoved(String),
}

impl EventEmitter<SidebarEvent> for Sidebar {}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    ConnHeader,
    Conn(String),
    Schema(String, String),
    Others(String),
    Group(String, String, bool),
    Table(String, String, String),
    Column(String, String, String, String),
    Msg(String, usize),
    SavedHeader,
    Saved(String),
}

impl Key {
    fn conn_id(&self) -> Option<&str> {
        match self {
            Key::Conn(c) | Key::Schema(c, _) | Key::Others(c) | Key::Group(c, _, _) | Key::Table(c, _, _) | Key::Column(c, _, _, _) | Key::Msg(c, _) => {
                Some(c)
            }
            _ => None,
        }
    }
    fn selectable(&self) -> bool {
        !matches!(self, Key::Msg(..) | Key::ConnHeader)
    }
}

#[derive(Clone)]
enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    fn ready(&self) -> Option<&T> {
        match self {
            Load::Ready(t) => Some(t),
            _ => None,
        }
    }
}

#[derive(Default)]
struct ConnTree {
    schemas: Option<Load<Vec<SchemaInfo>>>,
    tables: HashMap<String, Load<Vec<Table>>>,
    columns: HashMap<(String, String), Load<Vec<Column>>>,
    databases: Vec<String>,
    /// Latest request per load ("s", "t:<schema>", "c:<schema>.<table>"): a completion that is
    /// not the latest (or whose tree was removed meanwhile) is dropped.
    loads: HashMap<String, u64>,
}

#[derive(Clone)]
enum RowKind {
    Header,
    Conn { color: Option<Hsla>, read_only: bool, connected: bool, connecting: bool, error: bool, driver: Driver },
    Schema,
    Others,
    Group,
    Table(TableKind),
    Column { pk: bool, fk: bool },
    Msg { error: bool },
    SavedHeader,
    Saved,
}

#[derive(Clone)]
struct Row {
    key: Key,
    depth: usize,
    label: SharedString,
    kind: RowKind,
    expanded: bool,
    expandable: bool,
    detail: Option<SharedString>,
    positions: Vec<usize>,
}

/// Drag payload for reordering connections.
#[derive(Clone)]
pub struct DraggedConn {
    id: String,
    name: SharedString,
}

impl Render for DraggedConn {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = ui(cx);
        h_flex()
            .h(u(28.))
            .px(u(10.))
            .gap(u(6.))
            .rounded(px(4.))
            .bg(c.selected)
            .border_1()
            .border_color(c.border)
            .text_size(u(13.))
            .text_color(c.text)
            .child(Icon::new(Lucide("database")).size(u(13.)).text_color(c.muted))
            .child(self.name.clone())
    }
}

pub struct Sidebar {
    trees: HashMap<String, ConnTree>,
    /// Source of ConnTree.loads sequence numbers (never reused, also across removed trees).
    load_seq: u64,
    expanded: HashSet<Key>,
    rows: Rc<Vec<Row>>,
    selected: Option<Key>,
    active: Option<TableRef>,
    filter: Entity<InputState>,
    filter_text: String,
    /// The filter also searches inside collapsed connections, schemas and groups (off: only
    /// what is open). Toggled from the filter box, remembered in ui_state.
    search_all: bool,
    scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subs: Vec<Subscription>,
}

const KEY_SIDEBAR: &str = "rs:sidebar";

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SidebarPrefs {
    search_all: bool,
}

impl Sidebar {
    fn toggle_search_all(&mut self, cx: &mut Context<Self>) {
        self.search_all = !self.search_all;
        crate::data_ui::save_ui_json(cx, KEY_SIDEBAR.to_string(), &SidebarPrefs { search_all: self.search_all });
        self.rebuild(cx);
        self.select_first_match(cx);
        cx.notify();
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter tables…").clean_on_escape());
        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(&filter, window, |this, input, ev: &InputEvent, window, cx| match ev {
            InputEvent::Change => {
                let text = input.read(cx).value().trim().to_string();
                if text != this.filter_text {
                    this.filter_text = text;
                    this.rebuild(cx);
                    this.select_first_match(cx);
                    cx.notify();
                }
            }
            InputEvent::PressEnter { secondary, .. } => {
                if let Some(key) = this.selected.clone() {
                    this.open_key(&key, !*secondary, *secondary, window, cx);
                }
            }
            _ => {}
        }));
        let ws = shell_workspace::ws(cx);
        subs.push(cx.subscribe_in(&ws, window, |this, _, ev: &WsEvent, window, cx| this.on_ws_event(ev, window, cx)));
        // rows hold no theme colors (they are read at render time): a repaint is enough
        subs.push(cx.observe_global::<gpui_component::Theme>(|_, cx| cx.notify()));
        let mut this = Sidebar {
            trees: HashMap::new(),
            load_seq: 0,
            expanded: HashSet::new(),
            rows: Rc::new(Vec::new()),
            selected: None,
            active: None,
            filter,
            filter_text: String::new(),
            search_all: crate::data_ui::load_ui_json::<SidebarPrefs>(&crate::state::core(cx), KEY_SIDEBAR).is_some_and(|p| p.search_all),
            scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subs: subs,
        };
        this.rebuild(cx);
        this
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_none() {
            self.selected = self.rows.iter().find(|r| r.key.selectable()).map(|r| r.key.clone());
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |i, cx| {
            i.focus(window, cx);
            i.select_all(window, cx);
        });
    }

    /// Expands (connecting if needed), selects and focuses a connection row.
    pub fn reveal_connection(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let key = Key::Conn(id.to_string());
        if !self.expanded.contains(&key) {
            self.expand_conn(id.to_string(), window, cx);
        }
        self.selected = Some(key.clone());
        if let Some(ix) = self.rows.iter().position(|r| r.key == key) {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Center);
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// DBG-HARNESS (dev builds only)
    #[cfg(any(debug_assertions, feature = "screenshot"))]
    pub fn dbg(&mut self, cmd: &str, arg: &str, window: &mut Window, cx: &mut Context<Self>) {
        match cmd {
            "filter" => {
                let a = arg.to_string();
                self.filter.update(cx, |i, cx| i.set_value(a, window, cx));
                self.filter_text = arg.to_string();
                self.rebuild(cx);
                self.select_first_match(cx);
            }
            "expandtable" => {
                let p: Vec<&str> = arg.split(':').collect();
                let [conn, schema, table] = p[..] else { return };
                let key = Key::Table(conn.into(), schema.into(), table.into());
                self.set_expanded(&key, true, window, cx);
            }
            "collapsegroup" => {
                let p: Vec<&str> = arg.split(':').collect();
                let [conn, schema, group] = p[..] else { return };
                let key = Key::Group(conn.into(), schema.into(), group == "views");
                self.set_expanded(&key, false, window, cx);
            }
            "select" => {
                self.move_selection(arg.parse().unwrap_or(1), cx);
                window.focus(&self.focus_handle, cx);
            }
            _ => {}
        }
    }

    /// Highlights the table of the active tab.
    pub fn set_active(&mut self, table: Option<TableRef>, cx: &mut Context<Self>) {
        if self.active != table {
            self.active = table;
            cx.notify();
        }
    }

    fn on_ws_event(&mut self, ev: &WsEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            WsEvent::ProjectChanged => {
                self.trees.clear();
                self.expanded.clear();
                self.selected = None;
                self.restore_expanded(window, cx);
            }
            WsEvent::Changed => {}
            WsEvent::StatusChanged(id) => {
                let (connected, connecting) = {
                    let ws = shell_workspace::ws(cx);
                    let ws = ws.read(cx);
                    (ws.is_connected(id), ws.is_connecting(id))
                };
                if !connected {
                    self.trees.remove(id);
                    if !connecting {
                        // Disconnected or failed: collapse its tree.
                        self.expanded.retain(|k| k.conn_id() != Some(id.as_str()));
                    }
                } else if self.expanded.contains(&Key::Conn(id.clone())) && self.trees.get(id).is_none_or(|t| t.schemas.is_none()) {
                    self.load_schemas(id.clone(), false, cx);
                }
            }
        }
        self.rebuild(cx);
        cx.notify();
    }

    /// Re-expands connections that were connected (e.g. after a project switch back).
    fn restore_expanded(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let ws = shell_workspace::ws(cx);
        let connected: Vec<String> = ws.read(cx).connections.iter().filter(|c| ws.read(cx).is_connected(&c.id)).map(|c| c.id.clone()).collect();
        for id in connected {
            self.expanded.insert(Key::Conn(id.clone()));
            self.load_schemas(id, false, cx);
        }
    }

    // ------------------------------------------------------------------ loading

    fn tree(&mut self, conn_id: &str) -> &mut ConnTree {
        self.trees.entry(conn_id.to_string()).or_default()
    }

    fn begin_load(&mut self, conn_id: &str, key: String) -> u64 {
        self.load_seq += 1;
        let seq = self.load_seq;
        self.tree(conn_id).loads.insert(key, seq);
        seq
    }

    fn is_latest(&self, conn_id: &str, key: &str, seq: u64) -> bool {
        self.trees.get(conn_id).and_then(|t| t.loads.get(key)) == Some(&seq)
    }

    fn load_schemas(&mut self, conn_id: String, refresh: bool, cx: &mut Context<Self>) {
        self.tree(&conn_id).schemas = Some(Load::Loading);
        let seq = self.begin_load(&conn_id, "s".into());
        let driver = shell_workspace::connection(cx, &conn_id).map(|c| c.driver).unwrap_or_default();
        let task = {
            let id = conn_id.clone();
            state::call(cx, move |core| {
                let schemas = core.schemas(&id)?;
                let dbs = if driver == Driver::Postgres { core.databases(&id).unwrap_or_default() } else { Vec::new() };
                Ok((schemas, dbs))
            })
        };
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                if !this.is_latest(&conn_id, "s", seq) {
                    return;
                }
                match res {
                    Ok((schemas, dbs)) => {
                        let (_, main, _) = this.split_schemas(&conn_id, &schemas, cx);
                        let tree = this.tree(&conn_id);
                        tree.databases = dbs;
                        let reload: Vec<String> = if refresh { tree.tables.keys().cloned().collect() } else { Vec::new() };
                        tree.schemas = Some(Load::Ready(schemas));
                        for s in main {
                            this.expanded.insert(Key::Schema(conn_id.clone(), s.clone()));
                            if !this.tree(&conn_id).tables.contains_key(&s) {
                                this.load_tables(conn_id.clone(), s, false, cx);
                            }
                        }
                        for s in reload {
                            this.load_tables(conn_id.clone(), s, true, cx);
                        }
                    }
                    Err(e) => this.tree(&conn_id).schemas = Some(Load::Failed(e.message)),
                }
                this.rebuild(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_tables(&mut self, conn_id: String, schema: String, refresh: bool, cx: &mut Context<Self>) {
        let had = self.tree(&conn_id).tables.get(&schema).and_then(|l| l.ready().cloned());
        if had.is_none() {
            self.tree(&conn_id).tables.insert(schema.clone(), Load::Loading);
        }
        let key = format!("t:{schema}");
        let seq = self.begin_load(&conn_id, key.clone());
        let task = {
            let (id, s) = (conn_id.clone(), schema.clone());
            state::call(cx, move |core| core.tables(&id, &s, refresh))
        };
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                if !this.is_latest(&conn_id, &key, seq) {
                    return;
                }
                let load = match res {
                    Ok(t) => Load::Ready(t),
                    Err(e) => Load::Failed(e.message),
                };
                this.tree(&conn_id).tables.insert(schema.clone(), load);
                if refresh {
                    this.tree(&conn_id).columns.retain(|(s, _), _| s != &schema);
                }
                this.rebuild(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_columns(&mut self, conn_id: String, schema: String, table: String, cx: &mut Context<Self>) {
        let k = (schema.clone(), table.clone());
        if matches!(self.tree(&conn_id).columns.get(&k), Some(Load::Ready(_)) | Some(Load::Loading)) {
            return;
        }
        self.tree(&conn_id).columns.insert(k.clone(), Load::Loading);
        let key = format!("c:{schema}.{table}");
        let seq = self.begin_load(&conn_id, key.clone());
        let task = {
            let (id, s, t) = (conn_id.clone(), schema, table);
            state::call(cx, move |core| core.columns(&id, &s, &t))
        };
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                if !this.is_latest(&conn_id, &key, seq) {
                    return;
                }
                let load = match res {
                    Ok(c) => Load::Ready(c),
                    Err(e) => Load::Failed(e.message),
                };
                this.tree(&conn_id).columns.insert(k, load);
                this.rebuild(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reloads the tables of a schema (after DDL in a console / structure tab).
    pub fn reload_schema(&mut self, conn_id: &str, schema: &str, cx: &mut Context<Self>) {
        let schema = if schema.is_empty() {
            shell_workspace::status(cx, conn_id).map(|s| s.default_schema).unwrap_or_default()
        } else {
            schema.to_string()
        };
        if self.trees.get(conn_id).is_some_and(|t| t.tables.contains_key(&schema)) {
            self.load_tables(conn_id.to_string(), schema, true, cx);
        }
    }

    fn refresh_conn(&mut self, conn_id: &str, cx: &mut Context<Self>) {
        if shell_workspace::ws(cx).read(cx).is_connected(conn_id) {
            self.load_schemas(conn_id.to_string(), true, cx);
        }
    }

    // ------------------------------------------------------------------ rows

    /// Visible schemas split in (all visible, main names, other names).
    fn split_schemas(&self, conn_id: &str, schemas: &[SchemaInfo], cx: &App) -> (Vec<SchemaInfo>, Vec<String>, Vec<String>) {
        let mut vis: Vec<SchemaInfo> = schemas.iter().filter(|s| !s.is_system).cloned().collect();
        if vis.is_empty() {
            vis = schemas.to_vec();
        }
        vis.sort_by(|a, b| b.is_default.cmp(&a.is_default).then_with(|| a.name.cmp(&b.name)));
        let db = shell_workspace::status(cx, conn_id).map(|s| s.database).unwrap_or_default();
        let primary: Vec<String> = vis.iter().filter(|s| s.is_default || (!db.is_empty() && s.name == db)).map(|s| s.name.clone()).collect();
        let main: Vec<String> = if vis.len() > 1 {
            if primary.is_empty() { vis.iter().take(1).map(|s| s.name.clone()).collect() } else { primary }
        } else {
            vis.iter().map(|s| s.name.clone()).collect()
        };
        let others = vis.iter().filter(|s| !main.contains(&s.name)).map(|s| s.name.clone()).collect();
        (vis, main, others)
    }

    fn rebuild(&mut self, cx: &App) {
        let ws = shell_workspace::ws(cx);
        let ws = ws.read(cx);
        let q = self.filter_text.clone();
        let filtering = !q.is_empty();
        // `deep`: the filter also looks inside collapsed items (and opens them to show hits)
        let deep = filtering && self.search_all;
        let muted_msg = |key: Key, depth: usize, text: String, error: bool| Row {
            key,
            depth,
            label: text.into(),
            kind: RowKind::Msg { error },
            expanded: false,
            expandable: false,
            detail: None,
            positions: Vec::new(),
        };
        let mut rows: Vec<Row> = Vec::new();
        rows.push(Row {
            key: Key::ConnHeader,
            depth: 0,
            label: "Connections".into(),
            kind: RowKind::Header,
            expanded: true,
            expandable: false,
            detail: None,
            positions: Vec::new(),
        });
        let mut msg_ix = 0usize;
        let mut next_msg = |conn: &str| {
            msg_ix += 1;
            Key::Msg(conn.to_string(), msg_ix)
        };
        if !ws.loaded {
            rows.push(muted_msg(next_msg(""), 0, "Loading…".into(), false));
        } else if let Some(err) = &ws.load_error {
            rows.push(muted_msg(next_msg(""), 0, err.clone(), true));
        } else if ws.connections.is_empty() {
            rows.push(muted_msg(next_msg(""), 0, "No connections yet".into(), false));
        }

        for c in &ws.connections {
            let conn_key = Key::Conn(c.id.clone());
            let tree = self.trees.get(&c.id);
            let status = ws.statuses.get(&c.id);
            let connected = status.is_some_and(|s| s.connected);
            let conn_match = if filtering { shell_fuzzy::contains(&q, &c.name) } else { None };

            // Rows under this connection (built first so filtering can drop empty connections).
            let mut sub: Vec<Row> = Vec::new();
            let mut sub_matches = 0usize;
            let expanded = self.expanded.contains(&conn_key);
            if expanded && tree.is_none_or(|t| t.schemas.is_none()) {
                let text = if ws.is_connecting(&c.id) { "Connecting…" } else { "Loading…" };
                sub.push(muted_msg(next_msg(&c.id), 1, text.into(), false));
            }
            if let (true, Some(tree)) = (expanded || deep, tree) {
                match &tree.schemas {
                    None => {}
                    Some(Load::Loading) => {
                        if expanded {
                            sub.push(muted_msg(next_msg(&c.id), 1, "Loading…".into(), false));
                        }
                    }
                    Some(Load::Failed(e)) => {
                        if expanded {
                            sub.push(muted_msg(next_msg(&c.id), 1, e.clone(), true));
                        }
                    }
                    Some(Load::Ready(schemas)) => {
                        let (vis, main, others) = self.split_schemas(&c.id, schemas, cx);
                        let show_schemas = vis.len() > 1;
                        let push_schema = |name: &str, lvl: usize, sub: &mut Vec<Row>, next_msg: &mut dyn FnMut(&str) -> Key| -> usize {
                            let skey = Key::Schema(c.id.clone(), name.to_string());
                            let base = if show_schemas { lvl + 1 } else { lvl };
                            let s_expanded = !show_schemas || self.expanded.contains(&skey);
                            // shallow filtering skips collapsed schemas entirely
                            let tables = if s_expanded || deep { tree.tables.get(name) } else { None };
                            let mut trows: Vec<Row> = Vec::new();
                            let mut matches = 0usize;
                            match tables {
                                None => {}
                                Some(Load::Loading) => {
                                    if s_expanded && !filtering {
                                        trows.push(muted_msg(next_msg(&c.id), base, "Loading…".into(), false))
                                    }
                                }
                                Some(Load::Failed(e)) => {
                                    if s_expanded && !filtering {
                                        trows.push(muted_msg(next_msg(&c.id), base, e.clone(), true))
                                    }
                                }
                                Some(Load::Ready(list)) => {
                                    let has_views = list.iter().any(|t| t.kind != TableKind::Table);
                                    // Tables sit one level under their "Tables" / "Views" group row.
                                    let tdepth = if has_views { base + 1 } else { base };
                                    for views in [false, true] {
                                        let mut group: Vec<Row> = Vec::new();
                                        for t in list.iter().filter(|t| (t.kind != TableKind::Table) == views) {
                                            let tkey = Key::Table(c.id.clone(), name.to_string(), t.name.clone());
                                            let m = if filtering { shell_fuzzy::contains(&q, &t.name) } else { None };
                                            let t_expanded = self.expanded.contains(&tkey);
                                            // Matching columns of expanded tables.
                                            let mut crows: Vec<Row> = Vec::new();
                                            if t_expanded {
                                                match tree.columns.get(&(name.to_string(), t.name.clone())) {
                                                    Some(Load::Ready(cols)) => {
                                                        for col in cols {
                                                            let cm = if filtering { shell_fuzzy::contains(&q, &col.name) } else { None };
                                                            if filtering && cm.is_none() && m.is_none() {
                                                                continue;
                                                            }
                                                            crows.push(Row {
                                                                key: Key::Column(c.id.clone(), name.to_string(), t.name.clone(), col.name.clone()),
                                                                depth: tdepth + 1,
                                                                label: col.name.clone().into(),
                                                                kind: RowKind::Column { pk: col.pk, fk: col.fk.is_some() },
                                                                expanded: false,
                                                                expandable: false,
                                                                detail: Some(col.type_name.clone().into()),
                                                                positions: cm.map(|m| m.1).unwrap_or_default(),
                                                            });
                                                        }
                                                    }
                                                    Some(Load::Failed(e)) => crows.push(muted_msg(next_msg(&c.id), tdepth + 1, e.clone(), true)),
                                                    _ => crows.push(muted_msg(next_msg(&c.id), tdepth + 1, "Loading…".into(), false)),
                                                }
                                            }
                                            if filtering && m.is_none() && crows.is_empty() {
                                                continue;
                                            }
                                            matches += 1;
                                            group.push(Row {
                                                key: tkey,
                                                depth: tdepth,
                                                label: t.name.clone().into(),
                                                kind: RowKind::Table(t.kind),
                                                expanded: t_expanded,
                                                expandable: true,
                                                detail: compact_count(t.est_rows),
                                                positions: m.map(|m| m.1).unwrap_or_default(),
                                            });
                                            group.extend(crows);
                                        }
                                        if group.is_empty() {
                                            continue;
                                        }
                                        if has_views {
                                            let gkey = Key::Group(c.id.clone(), name.to_string(), views);
                                            let collapsed = !deep && self.expanded.contains(&gkey);
                                            trows.push(Row {
                                                key: gkey,
                                                depth: base,
                                                label: if views { "Views".into() } else { "Tables".into() },
                                                kind: RowKind::Group,
                                                expanded: !collapsed,
                                                expandable: true,
                                                detail: Some(group.iter().filter(|r| matches!(r.kind, RowKind::Table(_))).count().to_string().into()),
                                                positions: Vec::new(),
                                            });
                                            if collapsed {
                                                if filtering {
                                                    // hits in a collapsed group don't count when only open items are searched
                                                    matches -= group.iter().filter(|r| matches!(r.kind, RowKind::Table(_))).count();
                                                }
                                                continue;
                                            }
                                        }
                                        trows.extend(group);
                                    }
                                    if trows.is_empty() && s_expanded && !filtering {
                                        trows.push(muted_msg(next_msg(&c.id), base, "No tables".into(), false));
                                    }
                                }
                            }
                            if filtering && matches == 0 {
                                return 0;
                            }
                            if show_schemas {
                                sub.push(Row {
                                    key: skey,
                                    depth: lvl,
                                    label: name.to_string().into(),
                                    kind: RowKind::Schema,
                                    expanded: s_expanded || deep,
                                    expandable: true,
                                    detail: None,
                                    positions: Vec::new(),
                                });
                            }
                            if s_expanded || deep {
                                sub.extend(trows);
                            }
                            matches
                        };
                        for s in &main {
                            sub_matches += push_schema(s, 1, &mut sub, &mut next_msg);
                        }
                        if !others.is_empty() {
                            let okey = Key::Others(c.id.clone());
                            let open = self.expanded.contains(&okey);
                            let mut orows = Vec::new();
                            let mut om = 0;
                            if open || deep {
                                for s in &others {
                                    om += push_schema(s, 2, &mut orows, &mut next_msg);
                                }
                            }
                            if !filtering || om > 0 {
                                sub.push(Row {
                                    key: okey,
                                    depth: 1,
                                    label: if c.driver == Driver::Postgres { "Other schemas".into() } else { "Other databases".into() },
                                    kind: RowKind::Others,
                                    expanded: open || deep,
                                    expandable: true,
                                    detail: Some(others.len().to_string().into()),
                                    positions: Vec::new(),
                                });
                                sub.extend(orows);
                            }
                            sub_matches += om;
                        }
                    }
                }
            }
            if filtering && conn_match.is_none() && sub_matches == 0 {
                continue;
            }
            rows.push(Row {
                key: conn_key,
                depth: 0,
                label: c.name.clone().into(),
                kind: RowKind::Conn {
                    color: conn_color(c.color),
                    read_only: c.read_only,
                    connected,
                    connecting: ws.is_connecting(&c.id),
                    error: status.is_some_and(|s| !s.connected && !s.error.is_empty()),
                    driver: c.driver,
                },
                expanded: expanded || (deep && sub_matches > 0),
                expandable: true,
                detail: None,
                positions: conn_match.map(|m| m.1).unwrap_or_default(),
            });
            if expanded || deep {
                rows.extend(sub);
            }
        }

        // Saved queries.
        let saved: Vec<&SavedQuery> = ws
            .saved
            .iter()
            .filter(|s| !filtering || shell_fuzzy::contains(&q, &s.name).is_some())
            .collect();
        if !saved.is_empty() {
            let open = !self.expanded.contains(&Key::SavedHeader) || filtering;
            rows.push(Row {
                key: Key::SavedHeader,
                depth: 0,
                label: "Saved queries".into(),
                kind: RowKind::SavedHeader,
                expanded: open,
                expandable: true,
                detail: Some(saved.len().to_string().into()),
                positions: Vec::new(),
            });
            if open {
                for s in saved {
                    rows.push(Row {
                        key: Key::Saved(s.id.clone()),
                        depth: 0,
                        label: s.name.clone().into(),
                        kind: RowKind::Saved,
                        expanded: false,
                        expandable: false,
                        detail: ws.conn(&s.conn_id).map(|c| c.name.clone().into()),
                        positions: if filtering { shell_fuzzy::contains(&q, &s.name).map(|m| m.1).unwrap_or_default() } else { Vec::new() },
                    });
                }
            }
        }
        if filtering && rows.len() == 1 {
            rows.push(muted_msg(next_msg(""), 0, "No matches in the open connections".into(), false));
        }
        if self.selected.as_ref().is_some_and(|s| !rows.iter().any(|r| &r.key == s)) {
            self.selected = None;
        }
        self.rows = Rc::new(rows);
    }

    fn select_first_match(&mut self, cx: &mut Context<Self>) {
        if self.filter_text.is_empty() {
            return;
        }
        let first = self
            .rows
            .iter()
            .position(|r| !r.positions.is_empty() && matches!(r.kind, RowKind::Table(_)))
            .or_else(|| self.rows.iter().position(|r| !r.positions.is_empty()));
        if let Some(ix) = first {
            self.selected = Some(self.rows[ix].key.clone());
            self.scroll.scroll_to_item(ix, ScrollStrategy::Center);
        }
        cx.notify();
    }

    // ------------------------------------------------------------------ actions

    fn toggle(&mut self, key: &Key, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.rows.iter().find(|r| &r.key == key).is_some_and(|r| r.expanded);
        self.set_expanded(key, !open, window, cx);
    }

    fn set_expanded(&mut self, key: &Key, expand: bool, window: &mut Window, cx: &mut Context<Self>) {
        match key {
            Key::Conn(id) => {
                if expand {
                    self.expand_conn(id.clone(), window, cx);
                } else {
                    self.expanded.remove(key);
                }
            }
            Key::Schema(id, s) => {
                if expand {
                    self.expanded.insert(key.clone());
                    if !self.tree(id).tables.contains_key(s) {
                        self.load_tables(id.clone(), s.clone(), false, cx);
                    }
                } else {
                    self.expanded.remove(key);
                }
            }
            Key::Table(id, s, t) => {
                if expand {
                    self.expanded.insert(key.clone());
                    self.load_columns(id.clone(), s.clone(), t.clone(), cx);
                } else {
                    self.expanded.remove(key);
                }
            }
            // Groups and saved queries are expanded by default: the set holds collapsed ones.
            Key::Group(..) | Key::SavedHeader => {
                if expand {
                    self.expanded.remove(key);
                } else {
                    self.expanded.insert(key.clone());
                }
            }
            Key::Others(_) => {
                if expand {
                    self.expanded.insert(key.clone());
                } else {
                    self.expanded.remove(key);
                }
            }
            _ => return,
        }
        self.rebuild(cx);
        cx.notify();
    }

    fn expand_conn(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.expanded.insert(Key::Conn(id.clone()));
        let weak = cx.entity().downgrade();
        ensure_connected(&id.clone(), window, cx, move |_, cx| {
            weak.update(cx, |this, cx| {
                if this.trees.get(&id).is_none_or(|t| !matches!(t.schemas, Some(Load::Ready(_)) | Some(Load::Loading))) {
                    this.load_schemas(id, false, cx);
                }
                this.rebuild(cx);
                cx.notify();
            })
            .ok();
        });
        self.rebuild(cx);
    }

    /// Enter / double click: open tables, connect connections, toggle the rest.
    fn open_key(&mut self, key: &Key, permanent: bool, structure: bool, window: &mut Window, cx: &mut Context<Self>) {
        match key {
            Key::Table(id, s, t) | Key::Column(id, s, t, _) => {
                let table = TableRef { conn_id: id.clone(), schema: s.clone(), table: t.clone() };
                if structure {
                    cx.emit(SidebarEvent::OpenStructure(table));
                } else {
                    cx.emit(SidebarEvent::OpenTable { table, preview: !permanent, focus: permanent });
                }
            }
            Key::Saved(id) => self.open_saved(id, cx),
            Key::Conn(id) => {
                if !self.expanded.contains(key) {
                    self.expand_conn(id.clone(), window, cx);
                } else {
                    self.expanded.remove(key);
                    self.rebuild(cx);
                }
            }
            _ => self.toggle(key, window, cx),
        }
        cx.notify();
    }

    fn open_saved(&mut self, id: &str, cx: &mut Context<Self>) {
        let ws = shell_workspace::ws(cx);
        let ws = ws.read(cx);
        let Some(q) = ws.saved.iter().find(|s| s.id == id) else { return };
        let conn_id = if q.conn_id.is_empty() || ws.conn(&q.conn_id).is_none() {
            ws.connections.iter().find(|c| ws.is_connected(&c.id)).or(ws.connections.first()).map(|c| c.id.clone())
        } else {
            Some(q.conn_id.clone())
        };
        if let Some(conn_id) = conn_id {
            cx.emit(SidebarEvent::OpenTerminal { conn_id, schema: String::new(), sql: Some(q.sql.clone()) });
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let selectable: Vec<usize> = self.rows.iter().enumerate().filter(|(_, r)| r.key.selectable()).map(|(i, _)| i).collect();
        if selectable.is_empty() {
            return;
        }
        let cur = self.selected.as_ref().and_then(|s| selectable.iter().position(|&i| &self.rows[i].key == s));
        let next = match cur {
            Some(p) => (p as isize + delta).clamp(0, selectable.len() as isize - 1) as usize,
            None => 0,
        };
        let ix = selectable[next];
        self.selected = Some(self.rows[ix].key.clone());
        self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn collapse_or_parent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.selected.clone() else { return };
        let Some(ix) = self.rows.iter().position(|r| r.key == key) else { return };
        let row = &self.rows[ix];
        if row.expandable && row.expanded {
            self.set_expanded(&key, false, window, cx);
            return;
        }
        // Select the parent (closest row above with a smaller depth that is expandable).
        let depth = row.depth;
        if let Some(p) = self.rows[..ix].iter().rposition(|r| r.depth < depth && r.expandable) {
            self.selected = Some(self.rows[p].key.clone());
            self.scroll.scroll_to_item(p, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn expand_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.selected.clone() else { return };
        if let Some(row) = self.rows.iter().find(|r| r.key == key)
            && row.expandable
            && !row.expanded
        {
            self.set_expanded(&key, true, window, cx);
        }
    }

    fn edit_connection(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let task = {
            let id = id.to_string();
            state::call(cx, move |core| core.get_connection(&id))
        };
        cx.spawn_in(window, async move |_, cx| {
            let res = task.await;
            cx.update(|window, cx| match res {
                Ok(cfg) => crate::connection_dialog::open(Some(cfg), window, cx),
                Err(e) => notify_error(window, cx, e.message),
            })
            .ok();
        })
        .detach();
    }

    fn duplicate_connection(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let task = {
            let id = id.to_string();
            state::call(cx, move |core| core.duplicate_connection(&id))
        };
        cx.spawn_in(window, async move |_, cx| {
            let res = task.await;
            cx.update(|window, cx| match res {
                Ok(_) => shell_workspace::ws(cx).update(cx, |ws, cx| ws.reload(cx)),
                Err(e) => notify_error(window, cx, e.message),
            })
            .ok();
        })
        .detach();
    }

    fn delete_connection(&mut self, c: &ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        let id = c.id.clone();
        let weak = cx.entity().downgrade();
        confirm(window, cx, "Delete connection", format!("Delete “{}”? Its saved password is removed too.", c.name), "Delete", true, move |window, cx| {
            let task = {
                let id = id.clone();
                state::call(cx, move |core| core.delete_connection(&id))
            };
            let id = id.clone();
            let weak = weak.clone();
            window
                .spawn(cx, async move |cx| {
                    let res = task.await;
                    cx.update(|window, cx| match res {
                        Ok(()) => {
                            shell_workspace::ws(cx).update(cx, |ws, cx| ws.reload(cx));
                            weak.update(cx, |this, cx| {
                                this.trees.remove(&id);
                                cx.emit(SidebarEvent::ConnectionRemoved(id.clone()));
                            })
                            .ok();
                        }
                        Err(e) => notify_error(window, cx, e.message),
                    })
                    .ok();
                })
                .detach();
        });
    }

    fn use_database(&mut self, conn_id: &str, db: &str, window: &mut Window, cx: &mut Context<Self>) {
        let task = {
            let (id, db) = (conn_id.to_string(), db.to_string());
            state::call(cx, move |core| core.use_database(&id, &db))
        };
        let id = conn_id.to_string();
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, window, cx| match res {
                Ok(status) => {
                    shell_workspace::ws(cx).update(cx, |ws, cx| ws.set_status(status, cx));
                    this.trees.remove(&id);
                    this.load_schemas(id.clone(), false, cx);
                }
                Err(e) => notify_error(window, cx, e.message),
            })
            .ok();
        })
        .detach();
    }

    fn set_default_schema(&mut self, conn_id: &str, schema: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut cfg) = shell_workspace::connection(cx, conn_id) else { return };
        cfg.default_schema = schema.to_string();
        cfg.password = None;
        let task = state::call(cx, move |core| core.save_connection(cfg));
        cx.spawn_in(window, async move |_, cx| {
            let res = task.await;
            cx.update(|window, cx| match res {
                Ok(_) => shell_workspace::ws(cx).update(cx, |ws, cx| ws.reload(cx)),
                Err(e) => notify_error(window, cx, e.message),
            })
            .ok();
        })
        .detach();
    }

    fn rename_saved(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(q) = shell_workspace::ws(cx).read(cx).saved.iter().find(|s| s.id == id).cloned() else { return };
        let name = q.name.clone();
        prompt_text(window, cx, "Rename saved query", "Name", name, "Rename", move |name, window, cx| {
            let name = name.trim().to_string();
            if name.is_empty() {
                return;
            }
            // the current copy: the query may have been edited while the prompt was open
            let mut q = shell_workspace::ws(cx).read(cx).saved.iter().find(|s| s.id == q.id).cloned().unwrap_or_else(|| q.clone());
            q.name = name;
            let task = state::call(cx, move |core| core.save_query(q));
            window
                .spawn(cx, async move |cx| {
                    let res = task.await;
                    cx.update(|window, cx| match res {
                        Ok(_) => shell_workspace::ws(cx).update(cx, |ws, cx| ws.reload(cx)),
                        Err(e) => notify_error(window, cx, e.message),
                    })
                    .ok();
                })
                .detach();
        });
    }

    fn delete_saved(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(q) = shell_workspace::ws(cx).read(cx).saved.iter().find(|s| s.id == id).cloned() else { return };
        let id = id.to_string();
        confirm(window, cx, "Delete saved query", format!("Delete “{}”?", q.name), "Delete", true, move |window, cx| {
            let task = {
                let id = id.clone();
                state::call(cx, move |core| core.delete_saved_query(&id))
            };
            window
                .spawn(cx, async move |cx| {
                    let res = task.await;
                    cx.update(|window, cx| match res {
                        Ok(_) => shell_workspace::ws(cx).update(cx, |ws, cx| ws.reload(cx)),
                        Err(e) => notify_error(window, cx, e.message),
                    })
                    .ok();
                })
                .detach();
        });
    }

    fn drop_conn(&mut self, dragged: &str, before: &str, cx: &mut Context<Self>) {
        if dragged == before {
            return;
        }
        let ws = shell_workspace::ws(cx);
        let mut ids: Vec<String> = ws.read(cx).connections.iter().map(|c| c.id.clone()).filter(|id| id != dragged).collect();
        let at = ids.iter().position(|id| id == before).unwrap_or(ids.len());
        ids.insert(at, dragged.to_string());
        ws.update(cx, |ws, cx| ws.reorder_connections(ids, cx));
    }

    // ------------------------------------------------------------------ context menus

    fn build_menu(weak: WeakEntity<Sidebar>, dbs: Vec<String>, key: &Key, menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
        let item = |label: &str, icon: Option<Icon>, f: Box<dyn Fn(&mut Sidebar, &mut Window, &mut Context<Sidebar>)>| {
            let weak = weak.clone();
            let it = shell_menu::item(label.to_string()).on_click(move |_, window, cx| {
                weak.update(cx, |this, cx| f(this, window, cx)).ok();
            });
            match icon {
                Some(i) => it.icon(i),
                None => it,
            }
        };
        let menu = shell_menu::menu(menu);
        let ws = shell_workspace::ws(cx);
        match key.clone() {
            Key::Conn(id) => {
                let Some(conn) = ws.read(cx).conn(&id).cloned() else { return menu };
                let connected = ws.read(cx).is_connected(&id);
                let mut menu = if connected {
                    let id2 = id.clone();
                    menu.item(item("Disconnect", Some(Icon::new(Lucide("unplug"))), Box::new(move |_, _, cx| {
                        shell_workspace::ws(cx).update(cx, |ws, cx| ws.disconnect(&id2, cx));
                    })))
                } else {
                    let id2 = id.clone();
                    menu.item(item("Connect", Some(Icon::new(Lucide("plug"))), Box::new(move |this, w, cx| this.expand_conn(id2.clone(), w, cx))))
                };
                let (id2, id3) = (id.clone(), id.clone());
                menu = menu
                    .item(
                        item("New terminal", Some(Icon::new(IconName::SquareTerminal)), Box::new(move |_, _, cx| {
                            cx.emit(SidebarEvent::OpenTerminal { conn_id: id2.clone(), schema: String::new(), sql: None });
                        }))
                        .keys("⌘T"),
                    )
                    .item(
                        item("New chat", Some(Icon::new(Lucide("bot-message-square"))), Box::new(move |_, _, cx| {
                            cx.emit(SidebarEvent::OpenChat { conn_id: id3.clone(), schema: String::new() });
                        }))
                        .keys("⌘J"),
                    )
                    .item({
                        let id = id.clone();
                        item("Refresh", Some(Icon::new(IconName::RefreshCw)), Box::new(move |this, _, cx| this.refresh_conn(&id, cx)))
                    });
                if connected && conn.driver == Driver::Postgres && dbs.len() > 1 {
                    let current = ws.read(cx).statuses.get(&id).map(|s| s.database.clone()).unwrap_or_default();
                    let weak = weak.clone();
                    let id = id.clone();
                    menu = menu.submenu("Switch database", window, cx, move |sub, _, _| {
                        let mut sub = shell_menu::menu(sub);
                        for db in &dbs {
                            let (weak, id, db2) = (weak.clone(), id.clone(), db.clone());
                            sub = sub.item(shell_menu::item(db.clone()).checked(*db == current).on_click(move |_, window, cx| {
                                weak.update(cx, |this, cx| this.use_database(&id, &db2, window, cx)).ok();
                            }));
                        }
                        sub
                    });
                }
                let name = conn.name.clone();
                let mut menu = menu.separator();
                if ws.read(cx).project().is_some_and(|p| p.custom_order) {
                    menu = menu.item(item("Sort by environment", Some(Icon::new(Lucide("sort-ascending"))), Box::new(|_, _, cx| {
                        shell_workspace::ws(cx).update(cx, |ws, cx| ws.reset_connection_order(cx));
                    })));
                }
                menu
                    .item({
                        let id = id.clone();
                        item("Edit…", Some(Icon::new(Lucide("pencil"))), Box::new(move |this, w, cx| this.edit_connection(&id, w, cx)))
                    })
                    .item({
                        let id = id.clone();
                        item("Duplicate", Some(Icon::new(IconName::Copy)), Box::new(move |this, w, cx| this.duplicate_connection(&id, w, cx)))
                    })
                    .item(item("Copy name", Some(Icon::new(Lucide("clipboard-copy"))), Box::new(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(name.clone())))))
                    .separator()
                    .item(item("Delete…", Some(Icon::new(Lucide("trash"))), Box::new(move |this, w, cx| this.delete_connection(&conn, w, cx))).danger())
            }
            Key::Schema(id, s) => {
                let (id2, s2) = (id.clone(), s.clone());
                let (id3, s3) = (id.clone(), s.clone());
                let (id4, s4) = (id.clone(), s.clone());
                let (id6, s6) = (id.clone(), s.clone());
                let s5 = s.clone();
                menu.item(item("New terminal", Some(Icon::new(IconName::SquareTerminal)), Box::new(move |_, _, cx| {
                    cx.emit(SidebarEvent::OpenTerminal { conn_id: id2.clone(), schema: s2.clone(), sql: None });
                })))
                .item(item("New chat", Some(Icon::new(Lucide("bot-message-square"))), Box::new(move |_, _, cx| {
                    cx.emit(SidebarEvent::OpenChat { conn_id: id6.clone(), schema: s6.clone() });
                })))
                .item(item("Refresh", Some(Icon::new(IconName::RefreshCw)), Box::new(move |this, _, cx| {
                    this.load_tables(id3.clone(), s3.clone(), true, cx)
                })))
                .separator()
                .item(item("Set as default schema", Some(Icon::new(Lucide("pin"))), Box::new(move |this, w, cx| this.set_default_schema(&id4, &s4, w, cx))))
                .item(item("Copy name", Some(Icon::new(Lucide("clipboard-copy"))), Box::new(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(s5.clone())))))
            }
            Key::Table(id, s, t) | Key::Column(id, s, t, _) => {
                let table = TableRef { conn_id: id.clone(), schema: s.clone(), table: t.clone() };
                let (t1, t2, t3) = (table.clone(), table.clone(), table.clone());
                let name = t.clone();
                let col = if let Key::Column(.., c) = key { Some(c.clone()) } else { None };
                let sql = format!("SELECT * FROM {} LIMIT 100", dbviewer_core::sqltext::quote_ident(shell_workspace::connection(cx, &id).map(|c| c.driver).unwrap_or_default(), &t));
                let (id5, s5) = (id.clone(), s.clone());
                let copy = col.clone().unwrap_or(name);
                menu.item(item("Open", Some(Icon::new(Lucide("table"))), Box::new(move |_, _, cx| {
                    cx.emit(SidebarEvent::OpenTable { table: t1.clone(), preview: false, focus: true })
                })))
                .item(
                    item("Open structure", Some(Icon::new(Lucide("columns-3"))), Box::new(move |_, _, cx| cx.emit(SidebarEvent::OpenStructure(t2.clone()))))
                        .keys("⌘↵"),
                )
                .item(item("Query in terminal", Some(Icon::new(IconName::SquareTerminal)), Box::new(move |_, _, cx| {
                    cx.emit(SidebarEvent::OpenTerminal { conn_id: t3.conn_id.clone(), schema: t3.schema.clone(), sql: Some(sql.clone()) })
                })))
                .separator()
                .item(item("Copy name", Some(Icon::new(Lucide("clipboard-copy"))), Box::new(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy.clone())))))
                .item(item("Refresh", Some(Icon::new(IconName::RefreshCw)), Box::new(move |this, _, cx| this.load_tables(id5.clone(), s5.clone(), true, cx))))
            }
            Key::Saved(id) => {
                let (i1, i2, i3) = (id.clone(), id.clone(), id.clone());
                menu.item(item("Open in terminal", Some(Icon::new(IconName::SquareTerminal)), Box::new(move |this, _, cx| this.open_saved(&i1, cx))))
                    .item(item("Rename…", Some(Icon::new(Lucide("pencil"))), Box::new(move |this, w, cx| this.rename_saved(&i2, w, cx))))
                    .separator()
                    .item(item("Delete…", Some(Icon::new(Lucide("trash"))), Box::new(move |this, w, cx| this.delete_saved(&i3, w, cx))).danger())
            }
            Key::ConnHeader => menu.item(item("New connection…", Some(Icon::new(IconName::Plus)), Box::new(|_, w, cx| crate::connection_dialog::open(None, w, cx))).keys("⌘N")),
            _ => menu,
        }
    }

    // ------------------------------------------------------------------ render

    fn render_row(&self, ix: usize, row: &Row, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let c = ui(cx);
        let key = row.key.clone();
        let is_selected = self.selected.as_ref() == Some(&key);
        let is_active = match (&key, &self.active) {
            (Key::Table(id, s, t), Some(a)) => &a.conn_id == id && &a.schema == s && &a.table == t,
            _ => false,
        };
        let pad = u(BASE_PAD + row.depth as f32 * INDENT);
        let label_color = match &row.kind {
            RowKind::Conn { connected, .. } if !connected => c.muted,
            RowKind::Msg { error: true } => c.danger,
            RowKind::Msg { .. } | RowKind::Others => c.muted,
            RowKind::Header | RowKind::SavedHeader => c.muted,
            _ => c.text,
        };
        let header = matches!(row.kind, RowKind::Header | RowKind::SavedHeader);
        let id = ElementId::Name(format!("sb-{ix}").into());

        let chevron = |expanded: bool| {
            Icon::new(if expanded { IconName::ChevronDown } else { IconName::ChevronRight }).size(u(13.)).text_color(c.placeholder)
        };

        let mut el = h_flex()
            .id(id)
            .group("sb-row")
            .h(u(30.))
            .w_full()
            .flex_none()
            .pl(pad)
            // room for the overlay scrollbar, so row actions and counts never sit under it
            .pr(u(16.))
            .gap(u(7.))
            .text_size(u(14.))
            .cursor_default()
            .when(header, |el| el.items_end().pb(u(5.)).text_size(u(12.)).font_weight(FontWeight::MEDIUM))
            .map(|el| {
                if is_selected && focused {
                    el.bg(c.selected)
                } else if is_active || is_selected {
                    el.bg(c.elevated)
                } else if matches!(row.kind, RowKind::Msg { .. } | RowKind::Header) {
                    el
                } else {
                    el.hover(|s| s.bg(c.hover))
                }
            })
            .text_color(label_color);

        // Leading chevron / spacer.
        let leading_chevron = match &row.kind {
            RowKind::Conn { .. } | RowKind::Schema | RowKind::Others | RowKind::Group | RowKind::SavedHeader => Some(row.expanded),
            _ => None,
        };
        match (&row.kind, leading_chevron) {
            (RowKind::Table(_), _) => {
                let k2 = key.clone();
                el = el.child(
                    div()
                        .id(("sb-chev", ix))
                        .flex_none()
                        .size(u(12.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(!row.expanded, |d| d.invisible().group_hover("sb-row", |s| s.visible()))
                        .child(chevron(row.expanded))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.selected = Some(k2.clone());
                            this.toggle(&k2, window, cx);
                        })),
                );
            }
            (_, Some(expanded)) if !matches!(row.kind, RowKind::SavedHeader) => {
                el = el.child(chevron(expanded));
            }
            (RowKind::Column { .. }, _) | (RowKind::Saved, _) | (RowKind::Msg { .. }, _) => {
                if !matches!(row.kind, RowKind::Saved) {
                    el = el.child(div().w(u(12.)).flex_none());
                }
            }
            _ => {}
        }

        // Icon.
        match &row.kind {
            RowKind::Conn { color, connected, .. } => {
                let col = color.unwrap_or(c.muted);
                el = el.child(div().w(u(12.)).flex_none().flex().justify_center().child(if *connected || color.is_some() {
                    dot(if *connected { col } else { col.opacity(0.55) }, 8.)
                } else {
                    ring(c.placeholder, 8.)
                }));
            }
            RowKind::Schema => el = el.child(Icon::new(Lucide("database")).size(u(14.)).text_color(c.muted)),
            RowKind::Group => el = el.child(Icon::new(Lucide(if row.expanded { "folder-open" } else { "folder" })).size(u(14.)).text_color(c.muted)),
            RowKind::Table(kind) => {
                let icon = match kind {
                    TableKind::Table => Lucide("table"),
                    TableKind::View => Lucide("eye"),
                    TableKind::MaterializedView => Lucide("layers"),
                };
                el = el.child(Icon::new(icon).size(u(14.)).text_color(if is_active { c.accent } else { c.muted }));
            }
            RowKind::Column { pk, fk } => {
                el = el.child(if *pk {
                    Icon::new(Lucide("key-round")).size(u(12.)).text_color(c.warning)
                } else if *fk {
                    Icon::new(Lucide("link")).size(u(12.)).text_color(c.accent)
                } else {
                    Icon::new(Lucide("circle-small")).size(u(12.)).text_color(c.placeholder)
                });
            }
            RowKind::Saved => el = el.child(Icon::new(Lucide("bookmark")).size(u(14.)).text_color(c.muted)),
            _ => {}
        }

        // Label.
        el = el.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .when(matches!(row.kind, RowKind::Column { .. }), |d| d.text_size(u(13.5)))
                .child(shell_fuzzy::highlighted(row.label.clone(), &row.positions, c.match_fg)),
        );

        // Trailing.
        match &row.kind {
            RowKind::Conn { read_only, connecting, error, driver, .. } => {
                let id_str = key.conn_id().unwrap_or_default().to_string();
                el = el
                    .when(*read_only, |el| el.child(Icon::new(Lucide("lock")).size(u(11.)).text_color(c.placeholder)))
                    .when(*connecting, |el| el.child(div().text_size(u(12.)).text_color(c.placeholder).child("connecting…")))
                    .when(*error && !*connecting, |el| el.child(Icon::new(IconName::TriangleAlert).size(u(12.)).text_color(c.danger)))
                    .child(
                        div()
                            .flex_none()
                            .text_size(u(11.5))
                            .text_color(c.placeholder)
                            .group_hover("sb-row", |s| s.invisible())
                            .child(match driver {
                                Driver::Postgres => "PG",
                                Driver::Mysql => "MY",
                                Driver::Sqlite => "SQ",
                            }),
                    )
                    .child(
                        div()
                            .id(("sb-terminal", ix))
                            .absolute()
                            .right(u(13.))
                            .size(u(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .invisible()
                            .group_hover("sb-row", |s| s.visible())
                            .hover(|s| s.bg(c.selected))
                            .child(Icon::new(IconName::SquareTerminal).size(u(14.)).text_color(c.muted))
                            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("New terminal").build(window, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.stop_propagation();
                                cx.emit(SidebarEvent::OpenTerminal { conn_id: id_str.clone(), schema: String::new(), sql: None });
                            })),
                    )
                    .relative();
            }
            RowKind::Header => {
                el = el.relative().child(
                    div()
                        .id("sb-add-conn")
                        .absolute()
                        .right(u(13.))
                        .size(u(22.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .hover(|s| s.bg(c.selected))
                        .child(Icon::new(IconName::Plus).size(u(14.)).text_color(c.muted))
                        .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("New connection").build(window, cx))
                        .on_click(|_, window, cx| crate::connection_dialog::open(None, window, cx)),
                );
            }
            _ => {
                if let Some(d) = &row.detail {
                    el = el.child(
                        div()
                            .flex_none()
                            .max_w(u(120.))
                            .truncate()
                            .text_size(u(12.5))
                            .text_color(c.placeholder)
                            .when(matches!(row.kind, RowKind::Column { .. }), |d| d.font_family(cx_mono(cx)))
                            .child(d.clone()),
                    );
                }
            }
        }

        if matches!(row.kind, RowKind::Msg { .. } | RowKind::Header) {
            let weak = cx.entity().downgrade();
            return el.context_menu(move |menu, window, cx| Sidebar::build_menu(weak.clone(), Vec::new(), &key, menu, window, cx)).into_any_element();
        }

        // Clicks.
        let k = key.clone();
        el = el.on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
            this.selected = Some(k.clone());
            window.focus(&this.focus_handle, cx);
            let double = ev.click_count() >= 2;
            match &k {
                Key::Table(..) | Key::Column(..) => this.open_key(&k, double, false, window, cx),
                Key::Saved(_) => {
                    if double {
                        this.open_key(&k, true, false, window, cx)
                    }
                }
                Key::Conn(_) => {
                    if !double {
                        this.toggle(&k, window, cx)
                    }
                }
                _ => {
                    if !double {
                        this.toggle(&k, window, cx)
                    }
                }
            }
            cx.notify();
        }));

        // Drag connections to reorder.
        if let Key::Conn(id) = &key {
            let target = id.clone();
            el = el
                .on_drag(DraggedConn { id: id.clone(), name: row.label.clone() }, |d, _, _, cx| cx.new(|_| d.clone()))
                .drag_over::<DraggedConn>(move |style, _, _, _| style.border_t_1().border_color(c.accent))
                .on_drop(cx.listener(move |this, d: &DraggedConn, _, cx| this.drop_conn(&d.id, &target, cx)));
        }

        // Right click selects the row the menu is for.
        let k = key.clone();
        el = el.on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, _, _, cx| {
                this.selected = Some(k.clone());
                cx.notify();
            }),
        );
        let weak = cx.entity().downgrade();
        el.context_menu(move |menu, window, cx| {
            let Some(sidebar) = weak.upgrade() else { return menu };
            let dbs = key.conn_id().and_then(|id| sidebar.read(cx).trees.get(id)).map(|t| t.databases.clone()).unwrap_or_default();
            Sidebar::build_menu(weak.clone(), dbs, &key, menu, window, cx)
        })
        .into_any_element()
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = ui(cx);
        let ws = shell_workspace::ws(cx);
        let ws = ws.read(cx);
        let n = ws.connections.len();
        let connected = ws.connections.iter().filter(|c| ws.is_connected(&c.id)).count();
        let text = format!(
            "{n} connection{}{}",
            if n == 1 { "" } else { "s" },
            if connected > 0 { format!(" · {connected} open") } else { String::new() }
        );
        h_flex()
            .h(u(40.))
            .flex_none()
            .px(u(12.))
            .gap(u(8.))
            .border_t_1()
            .border_color(c.border)
            .text_size(u(13.))
            .text_color(c.muted)
            .child(Icon::new(Lucide("database")).size(u(14.)).text_color(c.placeholder))
            .child(div().flex_1().truncate().child(text))
            .child(
                icon_button("sb-new-conn", Icon::new(IconName::Plus))
                    .tooltip("New connection (⌘N)")
                    .on_click(|_, window, cx| crate::connection_dialog::open(None, window, cx)),
            )
    }
}

fn cx_mono(cx: &App) -> SharedString {
    gpui_component::ActiveTheme::theme(cx).mono_font_family.clone()
}

impl Focusable for Sidebar {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Sidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = ui(cx);
        let rows = self.rows.clone();
        let count = rows.len();
        let list = uniform_list(
            "sidebar-tree",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                let rows = this.rows.clone();
                let focused = this.focus_handle.contains_focused(window, cx);
                range.filter_map(|ix| rows.get(ix).map(|row| this.render_row(ix, row, focused, cx))).collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll)
        .size_full();

        v_flex()
            .size_full()
            .bg(c.sidebar)
            .child(
                div().px(u(10.)).pt(u(10.)).pb(u(6.)).flex_none().child(
                    Input::new(&self.filter)
                        .h(u(30.))
                        .cleanable(true)
                        .prefix(Icon::new(IconName::Search).size(u(14.)).text_color(c.placeholder))
                        .suffix({
                            let on = self.search_all;
                            div()
                                .id("search-all")
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(u(22.))
                                .rounded(u(4.))
                                .cursor_pointer()
                                .when(on, |el| el.bg(c.accent.opacity(0.16)))
                                .hover(|s| s.bg(c.hover))
                                .child(Icon::new(IconName::ChevronsUpDown).size(u(14.)).text_color(if on { c.accent } else { c.placeholder }))
                                .tooltip(move |window, cx| {
                                    gpui_component::tooltip::Tooltip::new(if on { "Searching collapsed items too" } else { "Search collapsed items too" }).build(window, cx)
                                })
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_search_all(cx)))
                        }),
                ),
            )
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                // ↓ in the filter moves into the tree.
                if this.filter.read(cx).focus_handle(cx).is_focused(window) {
                    cx.stop_propagation();
                    if this.selected.is_none() {
                        this.move_selection(1, cx);
                    }
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                }
            }))
            .child(
                div()
                    .id("sidebar-tree-wrap")
                    .key_context("Sidebar")
                    .track_focus(&self.focus_handle)
                    .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
                    .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
                    .on_action(cx.listener(|this, _: &OpenSelected, window, cx| {
                        if let Some(k) = this.selected.clone() {
                            this.open_key(&k, true, false, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &OpenSelectedStructure, window, cx| {
                        if let Some(k) = this.selected.clone() {
                            this.open_key(&k, true, true, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &CollapseSelected, window, cx| this.collapse_or_parent(window, cx)))
                    .on_action(cx.listener(|this, _: &ExpandSelected, window, cx| this.expand_selected(window, cx)))
                    .on_action(cx.listener(|this, _: &FilterSidebar, window, cx| this.focus_filter(window, cx)))
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(list)
                    .vertical_scrollbar(&self.scroll),
            )
            .child(self.render_footer(cx))
    }
}
