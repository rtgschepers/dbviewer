//! Workspace model shared by the shell: projects, the current project's connections, saved
//! queries and connection statuses. A global entity; other modules may read it through the
//! helpers at the bottom (`connection`, `status`, `project_id`). OWNER: shell agent.
use crate::state;
use dbviewer_core::{ConnectionConfig, ConnectionStatus, Project, Result, SavedQuery};
use gpui::*;
use std::collections::{HashMap, HashSet};

pub const KEY_PROJECT: &str = "rs:project";

#[derive(Clone, Debug)]
pub enum WsEvent {
    /// The current project changed (or loaded for the first time).
    ProjectChanged,
    /// Projects list, connections or saved queries reloaded.
    Changed,
    /// A connection status changed.
    StatusChanged(String),
}

pub struct Workspace {
    pub projects: Vec<Project>,
    /// Projects were reordered by hand (by the Go build): listed by sort_order instead of A-Z.
    pub custom_project_order: bool,
    pub project_id: String,
    pub connections: Vec<ConnectionConfig>,
    pub statuses: HashMap<String, ConnectionStatus>,
    pub saved: Vec<SavedQuery>,
    pub loaded: bool,
    pub load_error: Option<String>,
    connecting: HashSet<String>,
    /// Bumped per load_project: only the latest load's result is applied.
    load_gen: u64,
    /// A superseded load that changed the project still owes its ProjectChanged event.
    project_change_pending: bool,
}

impl EventEmitter<WsEvent> for Workspace {}

struct GlobalWorkspace(Entity<Workspace>);
impl Global for GlobalWorkspace {}

pub fn init(cx: &mut App) {
    let preferred = state::ui_get(cx, KEY_PROJECT).unwrap_or_default();
    let ws = cx.new(|cx| {
        let mut ws = Workspace {
            projects: Vec::new(),
            custom_project_order: false,
            project_id: preferred,
            connections: Vec::new(),
            statuses: HashMap::new(),
            saved: Vec::new(),
            loaded: false,
            load_error: None,
            connecting: HashSet::new(),
            load_gen: 0,
            project_change_pending: false,
        };
        ws.load(cx);
        ws
    });
    cx.set_global(GlobalWorkspace(ws));
}

pub fn ws(cx: &App) -> Entity<Workspace> {
    cx.global::<GlobalWorkspace>().0.clone()
}

/// The saved config of a connection of the current project.
pub fn connection(cx: &App, id: &str) -> Option<ConnectionConfig> {
    ws(cx).read(cx).connections.iter().find(|c| c.id == id).cloned()
}

/// The last known status of a connection.
pub fn status(cx: &App, id: &str) -> Option<ConnectionStatus> {
    ws(cx).read(cx).statuses.get(id).cloned()
}

pub fn project_id(cx: &App) -> String {
    ws(cx).read(cx).project_id.clone()
}

impl Workspace {
    pub fn project(&self) -> Option<&Project> {
        self.projects.iter().find(|p| p.id == self.project_id)
    }

    pub fn project_name(&self) -> SharedString {
        self.project().map(|p| p.name.clone()).unwrap_or_else(|| "DB Viewer".into()).into()
    }

    pub fn conn(&self, id: &str) -> Option<&ConnectionConfig> {
        self.connections.iter().find(|c| c.id == id)
    }

    pub fn is_connected(&self, id: &str) -> bool {
        self.statuses.get(id).is_some_and(|s| s.connected)
    }

    pub fn is_connecting(&self, id: &str) -> bool {
        self.connecting.contains(id)
    }

    /// Loads the projects, then the current project.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        let task = state::call(cx, |core| Ok((core.projects()?, core.custom_project_order().unwrap_or(false))));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| match res {
                Ok((projects, custom)) => {
                    this.projects = projects;
                    this.custom_project_order = custom;
                    if !this.projects.iter().any(|p| p.id == this.project_id) {
                        this.project_id = this.projects.first().map(|p| p.id.clone()).unwrap_or_default();
                    }
                    this.load_project(true, cx);
                }
                Err(e) => {
                    this.load_error = Some(e.message);
                    this.loaded = true;
                    cx.emit(WsEvent::ProjectChanged);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// (Re)loads connections, saved queries and statuses of the current project.
    fn load_project(&mut self, project_changed: bool, cx: &mut Context<Self>) {
        let pid = self.project_id.clone();
        self.load_gen += 1;
        let load_gen = self.load_gen;
        self.project_change_pending |= project_changed;
        let task = state::call(cx, move |core| {
            let conns = core.connections(&pid)?;
            let saved = core.saved_queries(&pid).unwrap_or_default();
            let statuses = state::guard(|| core.connection_statuses()).unwrap_or_default();
            Ok((conns, saved, statuses))
        });
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                // an older load (e.g. of the project switched away from) must not win
                if load_gen != this.load_gen {
                    return;
                }
                let project_changed = std::mem::take(&mut this.project_change_pending);
                match res {
                    Ok((conns, saved, statuses)) => {
                        this.connections = conns;
                        this.saved = saved;
                        for s in statuses {
                            this.statuses.insert(s.conn_id.clone(), s);
                        }
                        this.load_error = None;
                    }
                    Err(e) => this.load_error = Some(e.message),
                }
                this.loaded = true;
                cx.emit(if project_changed { WsEvent::ProjectChanged } else { WsEvent::Changed });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reloads connections and saved queries (after a save / delete / reorder).
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.load_project(false, cx);
    }

    pub fn reload_projects(&mut self, cx: &mut Context<Self>) {
        let task = state::call(cx, |core| Ok((core.projects()?, core.custom_project_order().unwrap_or(false))));
        cx.spawn(async move |this, cx| {
            if let Ok((projects, custom)) = task.await {
                this.update(cx, |this, cx| {
                    this.projects = projects;
                    this.custom_project_order = custom;
                    cx.emit(WsEvent::Changed);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    pub fn switch_project(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.project_id == id {
            return;
        }
        self.project_id = id.to_string();
        state::ui_set(cx, KEY_PROJECT, id);
        self.connections.clear();
        self.saved.clear();
        self.load_project(true, cx);
        cx.notify();
    }

    /// Opens a connection. Resolves with the status (or the error, e.g. PasswordRequired).
    pub fn connect(&mut self, id: &str, password: Option<String>, cx: &mut Context<Self>) -> Task<Result<ConnectionStatus>> {
        let id = id.to_string();
        self.connecting.insert(id.clone());
        cx.emit(WsEvent::StatusChanged(id.clone()));
        cx.notify();
        let task = {
            let id = id.clone();
            state::call(cx, move |core| core.connect(&id, password))
        };
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                this.connecting.remove(&id);
                match &res {
                    Ok(status) => {
                        this.statuses.insert(id.clone(), status.clone());
                    }
                    Err(e) if e.code != dbviewer_core::ErrorCode::PasswordRequired => {
                        let st = this.statuses.entry(id.clone()).or_default();
                        st.conn_id = id.clone();
                        st.connected = false;
                        st.error = e.message.clone();
                    }
                    Err(_) => {}
                }
                cx.emit(WsEvent::StatusChanged(id.clone()));
                cx.notify();
            })
            .ok();
            res
        })
    }

    pub fn disconnect(&mut self, id: &str, cx: &mut Context<Self>) {
        let id = id.to_string();
        let task = {
            let id = id.clone();
            state::call(cx, move |core| core.disconnect(&id))
        };
        cx.spawn(async move |this, cx| {
            let _ = task.await;
            this.update(cx, |this, cx| {
                if let Some(st) = this.statuses.get_mut(&id) {
                    st.connected = false;
                    st.error.clear();
                }
                cx.emit(WsEvent::StatusChanged(id));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Updates a status after `use_database` or a reconnect elsewhere.
    pub fn set_status(&mut self, status: ConnectionStatus, cx: &mut Context<Self>) {
        let id = status.conn_id.clone();
        self.statuses.insert(id.clone(), status);
        cx.emit(WsEvent::StatusChanged(id));
        cx.notify();
    }

    pub fn reorder_connections(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        // Optimistic: reorder locally, then persist.
        let mut sorted = Vec::with_capacity(self.connections.len());
        for id in &ids {
            if let Some(c) = self.connections.iter().find(|c| &c.id == id) {
                sorted.push(c.clone());
            }
        }
        if sorted.len() == self.connections.len() {
            self.connections = sorted;
        }
        // the store now keeps this order for the project instead of environment, then name
        if let Some(p) = self.projects.iter_mut().find(|p| p.id == self.project_id) {
            p.custom_order = true;
        }
        cx.emit(WsEvent::Changed);
        cx.notify();
        let pid = self.project_id.clone();
        let task = state::call(cx, move |core| core.reorder_connections(&pid, &ids));
        cx.spawn(async move |_, _| {
            if let Err(e) = task.await {
                eprintln!("dbviewer: reorder failed: {e}");
            }
        })
        .detach();
    }

    /// Drops the hand-made connection order so the project lists by environment, then name.
    pub fn reset_connection_order(&mut self, cx: &mut Context<Self>) {
        let pid = self.project_id.clone();
        let task = state::call(cx, move |core| core.reset_connection_order(&pid));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| match res {
                Ok(()) => {
                    if let Some(p) = this.projects.iter_mut().find(|p| p.id == this.project_id) {
                        p.custom_order = false;
                    }
                    this.reload(cx);
                }
                Err(e) => eprintln!("dbviewer: reset order failed: {e}"),
            })
            .ok();
        })
        .detach();
    }

    /// Drops the hand-made project order so projects list A-Z.
    pub fn reset_project_order(&mut self, cx: &mut Context<Self>) {
        let task = state::call(cx, |core| core.reset_project_order());
        cx.spawn(async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| match res {
                Ok(()) => this.reload_projects(cx),
                Err(e) => eprintln!("dbviewer: reset order failed: {e}"),
            })
            .ok();
        })
        .detach();
    }
}
