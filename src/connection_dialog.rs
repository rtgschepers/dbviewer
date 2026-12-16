//! New / edit connection dialog: driver, network or socket, credentials, SQLite file, SSH tunnel,
//! color, read-only, SSL; paste a URL / Laravel .env to fill the form; Test; Save.
//! OWNER: shell agent.
use crate::shell_dialogs::notify_ok;
use crate::shell_widgets::{field, hint, segmented, text_input};
use crate::shell_workspace;
use crate::state;
use crate::assets::Lucide;
use crate::theme::{conn_color, u, ui};
use dbviewer_core::{ConnColor, ConnectionConfig, Driver, EnvImportResult, PasswordMode, SshTunnel};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::menu::DropdownMenu as _;
use gpui_component::switch::Switch;
use gpui_component::{Disableable as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex, v_flex};
use std::collections::HashSet;

const SSL_MODES: &[(&str, &str)] =
    &[("", "Default"), ("disable", "Disable"), ("prefer", "Prefer"), ("require", "Require"), ("verify-ca", "Verify CA"), ("verify-full", "Verify full")];

/// Opens the dialog. `existing` = edit (or a prefilled new config with an empty id).
pub fn open(existing: Option<ConnectionConfig>, window: &mut Window, cx: &mut App) {
    let title: SharedString = if existing.as_ref().is_some_and(|c| !c.id.is_empty()) { "Edit connection".into() } else { "New connection".into() };
    let form = cx.new(|cx| ConnectionForm::new(existing, window, cx));
    let focus = form.read(cx).name.clone();
    let first = std::cell::Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first.replace(false) {
            focus.update(cx, |i, cx| i.focus(window, cx));
        }
        dialog.w(px(620.)).title(title.clone()).child(form.clone())
    });
}

#[derive(Clone, PartialEq)]
enum TestState {
    Idle,
    Running,
    Ok(String),
    Failed(String),
}

pub struct ConnectionForm {
    original: ConnectionConfig,
    driver: Driver,
    socket_mode: bool,
    save_password: bool,
    pw_touched: bool,
    color: ConnColor,
    read_only: bool,
    ssl_mode: String,
    ssh_enabled: bool,
    ssh_auth: String,
    ssh_pw_touched: bool,
    ssh_pass_touched: bool,
    advanced: bool,
    env_note: Option<(bool, Vec<String>)>,
    env_len: usize,
    test: TestState,
    saving: bool,
    error: Option<String>,
    /// Required fields the user has left; empty ones only turn red after that or a save attempt.
    left: HashSet<&'static str>,
    tried: bool,

    paste: Entity<InputState>,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    socket: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    database: Entity<InputState>,
    default_schema: Entity<InputState>,
    file_path: Entity<InputState>,
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_user: Entity<InputState>,
    ssh_key: Entity<InputState>,
    ssh_pass: Entity<InputState>,
    ssh_pw: Entity<InputState>,
    _subs: Vec<Subscription>,
}

fn input(window: &mut Window, cx: &mut Context<ConnectionForm>, placeholder: &str, value: &str) -> Entity<InputState> {
    let placeholder = placeholder.to_string();
    let value = value.to_string();
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
}

fn port_text(p: u16) -> String {
    if p == 0 { String::new() } else { p.to_string() }
}

/// "Fill in Name" / "Fill in Host, User and Database".
fn missing_text(missing: &[&str]) -> Option<String> {
    match missing {
        [] => None,
        [one] => Some(format!("Fill in {one}")),
        [rest @ .., last] => Some(format!("Fill in {} and {last}", rest.join(", "))),
    }
}

impl ConnectionForm {
    fn new(existing: Option<ConnectionConfig>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut c = existing.unwrap_or_else(|| ConnectionConfig { host: "127.0.0.1".into(), ..Default::default() });
        // older connections left Host empty and connect to 127.0.0.1; show that so the required check passes
        if c.driver != Driver::Sqlite && c.socket.is_empty() && c.host.trim().is_empty() {
            c.host = "127.0.0.1".into();
        }
        let saved_hint = |has: bool| if has { "•••••••• (saved)" } else { "" };
        let paste = cx.new(|cx| InputState::new(window, cx).placeholder("Paste a connection URL or .env to fill the form"));
        let name = input(window, cx, "my-database", &c.name);
        let host = input(window, cx, "127.0.0.1", &c.host);
        let port = input(window, cx, &c.driver.default_port().to_string(), &port_text(c.port));
        let socket = input(window, cx, "/tmp/mysql.sock", &c.socket);
        let user = input(window, cx, "", &c.user);
        let password = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(saved_hint(c.has_password)));
        // no "postgres" placeholder: Database is required now, so an empty field is not a default
        let database = input(window, cx, "", &c.database);
        let default_schema = input(window, cx, if c.driver == Driver::Postgres { "public" } else { "same as database" }, &c.default_schema);
        let file_path = input(window, cx, "/path/to/database.sqlite", &c.file_path);
        let ssh_host = input(window, cx, "host or ~/.ssh/config alias", &c.ssh.host);
        let ssh_port = input(window, cx, "22", &port_text(c.ssh.port));
        let ssh_user = input(window, cx, "from ~/.ssh/config", &c.ssh.user);
        let ssh_key = input(window, cx, "~/.ssh/id_ed25519", &c.ssh.key_path);
        let ssh_pass = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(saved_hint(c.ssh.has_key_passphrase)));
        let ssh_pw = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(saved_hint(c.ssh.has_password)));

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(&paste, window, |this, input, ev: &InputEvent, window, cx| match ev {
            InputEvent::Change => {
                let text = input.read(cx).value().to_string();
                let grew = text.len() > this.env_len + 8;
                this.env_len = text.len();
                if grew && looks_like_connection_text(&text) {
                    this.fill_from(text, window, cx);
                }
            }
            InputEvent::PressEnter { .. } => {
                let text = input.read(cx).value().to_string();
                this.fill_from(text, window, cx);
            }
            _ => {}
        }));
        subs.push(cx.subscribe(&password, |this, _, ev: &InputEvent, _| {
            if let InputEvent::Change = ev {
                this.pw_touched = true;
            }
        }));
        subs.push(cx.subscribe(&ssh_pw, |this, _, ev: &InputEvent, _| {
            if let InputEvent::Change = ev {
                this.ssh_pw_touched = true;
            }
        }));
        subs.push(cx.subscribe(&ssh_pass, |this, _, ev: &InputEvent, _| {
            if let InputEvent::Change = ev {
                this.ssh_pass_touched = true;
            }
        }));
        let required = [
            (&name, "Name"),
            (&host, "Host"),
            (&socket, "Socket path"),
            (&user, "User"),
            (&database, "Database"),
            (&file_path, "Database file"),
            (&ssh_host, "SSH host"),
            (&ssh_key, "Key file"),
            (&ssh_pw, "SSH password"),
        ];
        for (i, label) in required {
            subs.push(cx.subscribe(i, move |this, _, ev: &InputEvent, cx| match ev {
                InputEvent::Blur => {
                    if this.left.insert(label) {
                        cx.notify();
                    }
                }
                // keeps the Save button and the red borders in step with what is typed
                InputEvent::Change => cx.notify(),
                _ => {}
            }));
        }
        for i in [&name, &host, &port, &socket, &user, &password, &database, &default_schema, &file_path] {
            subs.push(cx.subscribe_in(i, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.save(window, cx);
                }
            }));
        }

        ConnectionForm {
            driver: c.driver,
            socket_mode: !c.socket.is_empty(),
            save_password: c.password_mode == PasswordMode::Save,
            pw_touched: false,
            color: c.color,
            read_only: c.read_only,
            ssl_mode: c.ssl_mode.clone(),
            ssh_enabled: c.ssh.enabled,
            ssh_auth: if c.ssh.auth_method.is_empty() { "auto".into() } else { c.ssh.auth_method.clone() },
            ssh_pw_touched: false,
            ssh_pass_touched: false,
            advanced: !c.ssl_mode.is_empty() || !c.default_schema.is_empty(),
            env_note: None,
            env_len: 0,
            test: TestState::Idle,
            saving: false,
            error: None,
            left: HashSet::new(),
            tried: false,
            original: c,
            paste,
            name,
            host,
            port,
            socket,
            user,
            password,
            database,
            default_schema,
            file_path,
            ssh_host,
            ssh_port,
            ssh_user,
            ssh_key,
            ssh_pass,
            ssh_pw,
            _subs: subs,
        }
    }

    fn val(&self, i: &Entity<InputState>, cx: &App) -> String {
        i.read(cx).value().trim().to_string()
    }

    /// Labels of the fields the current driver and mode need to connect, with whether each is filled.
    fn required(&self, cx: &App) -> Vec<(&'static str, bool)> {
        let has = |i: &Entity<InputState>| !self.val(i, cx).is_empty();
        let mut list = vec![("Name", has(&self.name))];
        if self.driver == Driver::Sqlite {
            list.push(("Database file", has(&self.file_path)));
            return list;
        }
        if self.socket_mode {
            list.push(("Socket path", has(&self.socket)));
        } else {
            list.push(("Host", has(&self.host)));
        }
        list.push(("User", has(&self.user)));
        list.push(("Database", has(&self.database)));
        if self.ssh_enabled {
            list.push(("SSH host", has(&self.ssh_host)));
            match self.ssh_auth.as_str() {
                "key" => list.push(("Key file", has(&self.ssh_key))),
                // a saved password counts until the field is edited; not trimmed, spaces are valid in a password
                "password" => list.push((
                    "SSH password",
                    if self.ssh_pw_touched { !self.ssh_pw.read(cx).value().is_empty() } else { self.original.ssh.has_password },
                )),
                _ => {}
            }
        }
        list
    }

    fn missing(&self, cx: &App) -> Vec<&'static str> {
        self.required(cx).into_iter().filter(|(_, filled)| !filled).map(|(label, _)| label).collect()
    }

    fn bad(&self, label: &str, cx: &App) -> bool {
        (self.tried || self.left.contains(label)) && self.missing(cx).contains(&label)
    }

    /// A text input that gets a red border while it is a required field left empty.
    fn req_input(&self, label: &'static str, i: &Entity<InputState>, cx: &App) -> gpui_component::input::Input {
        let danger = ui(cx).danger;
        text_input(i).when(self.bad(label, cx), |el| el.border_color(danger))
    }

    /// The config the form describes (write-only secrets set when touched).
    fn build(&self, cx: &App) -> ConnectionConfig {
        let mut c = self.original.clone();
        c.driver = self.driver;
        c.name = self.val(&self.name, cx);
        if c.name.is_empty() {
            c.name = match self.driver {
                Driver::Sqlite => std::path::Path::new(&self.val(&self.file_path, cx))
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "SQLite".into()),
                _ => {
                    let db = self.val(&self.database, cx);
                    let host = self.val(&self.host, cx);
                    if db.is_empty() { host } else { db }
                }
            };
        }
        if self.driver == Driver::Sqlite {
            c.file_path = self.val(&self.file_path, cx);
            c.host.clear();
            c.port = 0;
            c.socket.clear();
            c.ssh.enabled = false;
        } else {
            if self.socket_mode {
                c.socket = self.val(&self.socket, cx);
            } else {
                c.socket.clear();
                c.host = self.val(&self.host, cx);
                c.port = self.val(&self.port, cx).parse().unwrap_or(0);
            }
            c.user = self.val(&self.user, cx);
            c.database = self.val(&self.database, cx);
            c.password_mode = if self.save_password { PasswordMode::Save } else { PasswordMode::Ask };
            c.password = if self.pw_touched || !self.save_password {
                Some(if self.save_password { self.password.read(cx).value().to_string() } else { String::new() })
            } else {
                None
            };
            c.default_schema = self.val(&self.default_schema, cx);
            c.ssl_mode = self.ssl_mode.clone();
            c.ssh = SshTunnel {
                enabled: self.ssh_enabled,
                host: self.val(&self.ssh_host, cx),
                port: self.val(&self.ssh_port, cx).parse().unwrap_or(0),
                user: self.val(&self.ssh_user, cx),
                auth_method: self.ssh_auth.clone(),
                key_path: self.val(&self.ssh_key, cx),
                password: self.ssh_pw_touched.then(|| self.ssh_pw.read(cx).value().to_string()),
                key_passphrase: self.ssh_pass_touched.then(|| self.ssh_pass.read(cx).value().to_string()),
                ..self.original.ssh.clone()
            };
        }
        c.color = self.color;
        c.read_only = self.read_only;
        if c.project_id.is_empty() {
            c.project_id = shell_workspace::project_id(cx);
        }
        c
    }

    /// Like `build`, but for Test: an untouched password field means "use the stored one",
    /// and a typed password is sent even in Ask mode.
    fn build_for_test(&self, cx: &App) -> ConnectionConfig {
        let mut c = self.build(cx);
        let typed = self.password.read(cx).value().to_string();
        c.password = if self.pw_touched { Some(typed) } else { None };
        c
    }

    fn set_driver(&mut self, driver: Driver, window: &mut Window, cx: &mut Context<Self>) {
        if self.driver == driver {
            return;
        }
        let old_port = self.val(&self.port, cx);
        if old_port == self.driver.default_port().to_string() {
            self.port.update(cx, |i, cx| i.set_value("", window, cx));
        }
        self.driver = driver;
        let port_ph = driver.default_port().to_string();
        self.port.update(cx, |i, cx| i.set_placeholder(port_ph, window, cx));
        let schema_ph = if driver == Driver::Postgres { "public" } else { "same as database" };
        self.default_schema.update(cx, |i, cx| i.set_placeholder(schema_ph, window, cx));
        self.test = TestState::Idle;
        cx.notify();
    }

    fn fill_from(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let is_env = text.contains("DB_") || text.contains("DATABASE_URL=");
        let task = state::call(cx, move |core| if is_env { core.parse_env(&text) } else { core.parse_connection_string(&text) });
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, window, cx| match res {
                Ok(r) => this.apply_import(r, window, cx),
                Err(e) => {
                    this.env_note = Some((false, vec![e.message]));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn import_env_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Import".into()) });
        let core = state::core(cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let res = cx
                .background_spawn(async move { state::guard(|| core.import_env_file(&path)).unwrap_or_else(Err) })
                .await;
            this.update_in(cx, |this, window, cx| match res {
                Ok(r) => this.apply_import(r, window, cx),
                Err(e) => {
                    this.env_note = Some((false, vec![e.message]));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn apply_import(&mut self, r: EnvImportResult, window: &mut Window, cx: &mut Context<Self>) {
        let c = r.config;
        self.set_driver(c.driver, window, cx);
        let set = |i: &Entity<InputState>, v: &str, window: &mut Window, cx: &mut Context<Self>| {
            let v = v.to_string();
            i.update(cx, |i, cx| i.set_value(v, window, cx));
        };
        if !c.name.is_empty() && self.val(&self.name, cx).is_empty() {
            set(&self.name, &c.name, window, cx);
        }
        if c.driver == Driver::Sqlite {
            set(&self.file_path, &c.file_path, window, cx);
        } else {
            self.socket_mode = !c.socket.is_empty();
            set(&self.host, &c.host, window, cx);
            set(&self.port, &port_text(c.port), window, cx);
            set(&self.socket, &c.socket, window, cx);
            set(&self.user, &c.user, window, cx);
            set(&self.database, &c.database, window, cx);
            if !c.default_schema.is_empty() {
                set(&self.default_schema, &c.default_schema, window, cx);
            }
            if let Some(pw) = c.password.as_deref() {
                set(&self.password, pw, window, cx);
                self.pw_touched = true;
                self.save_password = true;
            }
            if !c.ssl_mode.is_empty() {
                self.ssl_mode = c.ssl_mode.clone();
            }
        }
        let mut lines = vec![if r.source_path.is_empty() {
            format!("Filled from {}", if r.found.is_empty() { "URL".to_string() } else { r.found.keys().cloned().collect::<Vec<_>>().join(", ") })
        } else {
            format!("Imported {}", r.source_path)
        }];
        lines.extend(r.warnings);
        self.env_note = Some((true, lines));
        self.paste.update(cx, |i, cx| i.set_value("", window, cx));
        self.env_len = 0;
        self.test = TestState::Idle;
        cx.notify();
    }

    fn browse_sqlite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Choose".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            this.update_in(cx, |this, window, cx| {
                let p = path.display().to_string();
                this.file_path.update(cx, |i, cx| i.set_value(p, window, cx));
                if this.val(&this.name, cx).is_empty()
                    && let Some(stem) = path.file_stem()
                {
                    let stem = stem.to_string_lossy().to_string();
                    this.name.update(cx, |i, cx| i.set_value(stem, window, cx));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn run_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.test = TestState::Running;
        cx.notify();
        let cfg = self.build_for_test(cx);
        let task = state::call(cx, move |core| core.test_connection(&cfg));
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update(cx, |this, cx| {
                this.test = match res {
                    Ok(r) => {
                        let mut parts = vec!["Connected".to_string()];
                        if !r.server_version.is_empty() {
                            parts.push(r.server_version.clone());
                        }
                        parts.push(format!("{} ms", r.latency_ms));
                        if !r.message.is_empty() {
                            parts.push(r.message.clone());
                        }
                        TestState::Ok(parts.join(" · "))
                    }
                    Err(e) => TestState::Failed(e.message),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.error = None;
        self.tried = true;
        if !self.missing(cx).is_empty() {
            cx.notify();
            return;
        }
        let cfg = self.build(cx);
        // a typo would otherwise become port 0, which silently means the driver default
        if cfg.driver != Driver::Sqlite {
            let bad_port = |t: String| !t.is_empty() && !t.parse::<u16>().is_ok_and(|p| p > 0);
            let msg = if !self.socket_mode && bad_port(self.val(&self.port, cx)) {
                Some("Port must be a number from 1 to 65535 (empty for the default).")
            } else if self.ssh_enabled && bad_port(self.val(&self.ssh_port, cx)) {
                Some("SSH port must be a number from 1 to 65535 (empty for 22).")
            } else {
                None
            };
            if let Some(msg) = msg {
                self.error = Some(msg.into());
                cx.notify();
                return;
            }
        }
        self.saving = true;
        self.error = None;
        cx.notify();
        let is_new = cfg.id.is_empty();
        let task = state::call(cx, move |core| core.save_connection(cfg));
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match res {
                    Ok(saved) => {
                        shell_workspace::ws(cx).update(cx, |ws, cx| ws.reload(cx));
                        window.close_dialog(cx);
                        notify_ok(window, cx, if is_new { format!("Added {}", saved.name) } else { format!("Saved {}", saved.name) });
                    }
                    Err(e) => {
                        this.error = Some(e.message);
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn render_color_swatches(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = ui(cx);
        h_flex().gap(u(6.)).children(ConnColor::ALL.iter().map(|&color| {
            let selected = self.color == color;
            let fill = conn_color(color);
            div()
                .id(SharedString::from(format!("swatch-{color:?}")))
                .size(u(18.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .border_2()
                .border_color(if selected { c.text } else { transparent_black() })
                .child(match fill {
                    Some(f) => div().size(u(12.)).rounded_full().bg(f),
                    None => div().size(u(12.)).rounded_full().border_1().border_color(c.muted),
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.color = color;
                    cx.notify();
                }))
        }))
    }

    fn render_card(&self, cx: &App) -> Div {
        let c = ui(cx);
        v_flex().gap(u(12.)).p(u(14.)).rounded(px(6.)).border_1().border_color(c.border).bg(c.sidebar)
    }
}

/// `field` with a red `*` after the label.
fn req_field(label: &'static str, child: impl IntoElement, cx: &App) -> Div {
    let c = ui(cx);
    div()
        .flex()
        .flex_col()
        .gap(u(6.))
        .min_w_0()
        .flex_1()
        .child(h_flex().gap(u(2.)).text_size(u(12.5)).child(div().text_color(c.muted).child(label)).child(div().text_color(c.danger).child("*")))
        .child(child)
}

fn looks_like_connection_text(text: &str) -> bool {
    text.contains("://") || text.contains("DB_") || text.contains("DATABASE_URL") || text.starts_with("jdbc:") || text.contains("@unix(")
}

impl Render for ConnectionForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = ui(cx);
        let is_sqlite = self.driver == Driver::Sqlite;
        let driver_ix = match self.driver {
            Driver::Postgres => 0,
            Driver::Mysql => 1,
            Driver::Sqlite => 2,
        };
        let weak = cx.entity().downgrade();

        // 1. driver + transport
        let top = h_flex()
            .gap(u(12.))
            .items_end()
            .child(field(
                "Driver",
                segmented(
                    "driver",
                    &["PostgreSQL", "MySQL", "SQLite"],
                    driver_ix,
                    {
                        let weak = weak.clone();
                        move |ix, window, cx| {
                            let d = [Driver::Postgres, Driver::Mysql, Driver::Sqlite][ix];
                            weak.update(cx, |this, cx| this.set_driver(d, window, cx)).ok();
                        }
                    },
                    cx,
                ),
                cx,
            ))
            .when(!is_sqlite, |el| {
                let weak = weak.clone();
                el.child(field(
                    "Connect via",
                    segmented(
                        "transport",
                        &["TCP / IP", "Unix socket"],
                        self.socket_mode as usize,
                        move |ix, _, cx| {
                            weak.update(cx, |this, cx| {
                                this.socket_mode = ix == 1;
                                cx.notify();
                            })
                            .ok();
                        },
                        cx,
                    ),
                    cx,
                ))
            });

        // 2. paste URL / .env
        let paste = v_flex()
            .gap(u(4.))
            .child(
                h_flex()
                    .gap(u(6.))
                    .child(
                        div().flex_1().min_w_0().child(
                            text_input(&self.paste)
                                .prefix(Icon::new(Lucide("link")).size(u(13.)).text_color(c.placeholder)),
                        ),
                    )
                    .child(
                        Button::new("fill")
                            .label("Fill")
                            .h(u(32.))
                            .ghost()
                            .on_click(cx.listener(|this, _, window, cx| {
                                let text = this.paste.read(cx).value().to_string();
                                this.fill_from(text, window, cx);
                            })),
                    )
                    .child(
                        Button::new("import-env")
                            .icon(Icon::new(Lucide("file-up")))
                            .w(u(32.))
                            .h(u(32.))
                            .ghost()
                            .tooltip("Import a .env file")
                            .on_click(cx.listener(|this, _, window, cx| this.import_env_file(window, cx))),
                    ),
            )
            .when_some(self.env_note.clone(), |el, (ok, lines)| {
                el.children(lines.into_iter().enumerate().map(move |(i, l)| {
                    div()
                        .text_size(u(12.))
                        .text_color(if !ok { c.danger } else if i == 0 { c.success } else { c.warning })
                        .child(l)
                }))
            });

        // 3. main card
        let mut card = self.render_card(cx).child(req_field("Name", self.req_input("Name", &self.name, cx), cx));
        if is_sqlite {
            card = card.child(req_field(
                "Database file",
                h_flex()
                    .gap(u(6.))
                    .child(div().flex_1().min_w_0().child(self.req_input("Database file", &self.file_path, cx)))
                    .child(Button::new("browse").label("Browse…").outline().large().h(u(32.)).on_click(cx.listener(|this, _, w, cx| this.browse_sqlite(w, cx)))),
                cx,
            ));
        } else {
            card = card
                .child(if self.socket_mode {
                    h_flex().child(req_field("Socket path", self.req_input("Socket path", &self.socket, cx), cx))
                } else {
                    h_flex()
                        .gap(u(8.))
                        .child(req_field("Host", self.req_input("Host", &self.host, cx), cx).flex_grow(1.))
                        .child(div().w(u(120.)).flex_none().child(field("Port", text_input(&self.port), cx)))
                })
                .child(
                    h_flex()
                        .gap(u(8.))
                        .items_start()
                        .child(req_field("User", self.req_input("User", &self.user, cx), cx))
                        .child(field(
                            "Password",
                            v_flex()
                                .gap(u(6.))
                                .child(text_input(&self.password).mask_toggle())
                                .child(
                                    h_flex()
                                        .gap(u(8.))
                                        .child(
                                            Switch::new("save-pw")
                                                .checked(self.save_password)
                                                .label("Save password")
                                                .small()
                                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                                    this.save_password = *checked;
                                                    cx.notify();
                                                })),
                                        )
                                        .when(!self.save_password, |el| el.child(hint("Asked on connect", cx))),
                                ),
                            cx,
                        )),
                )
                .child(req_field("Database", self.req_input("Database", &self.database, cx), cx));
        }

        // 4. SSH
        let ssh = (!is_sqlite).then(|| {
            let mut card = self.render_card(cx).child(
                h_flex()
                    .gap(u(10.))
                    .child(
                        Switch::new("ssh-enabled").checked(self.ssh_enabled).small().on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.ssh_enabled = *checked;
                            cx.notify();
                        })),
                    )
                    .child(
                        v_flex()
                            .child(div().text_size(u(14.)).child("SSH tunnel"))
                            .when(!self.ssh_enabled, |el| el.child(hint("Reach the database through a bastion host", cx))),
                    ),
            );
            if self.ssh_enabled {
                let auth_ix = match self.ssh_auth.as_str() {
                    "key" => 1,
                    "password" => 2,
                    _ => 0,
                };
                let weak = weak.clone();
                card = card
                    .child(
                        h_flex()
                            .gap(u(8.))
                            .child(req_field("SSH host", self.req_input("SSH host", &self.ssh_host, cx), cx).flex_grow(1.))
                            .child(div().w(u(120.)).flex_none().child(field("Port", text_input(&self.ssh_port), cx))),
                    )
                    .child(
                        h_flex().gap(u(8.)).items_start().child(field("SSH user", text_input(&self.ssh_user), cx)).child(field(
                            "Authentication",
                            segmented(
                                "ssh-auth",
                                &["Default", "Key file", "Password"],
                                auth_ix,
                                move |ix, _, cx| {
                                    weak.update(cx, |this, cx| {
                                        this.ssh_auth = ["auto", "key", "password"][ix].into();
                                        cx.notify();
                                    })
                                    .ok();
                                },
                                cx,
                            ),
                            cx,
                        )),
                    );
                card = match auth_ix {
                    1 => card.child(
                        h_flex()
                            .gap(u(8.))
                            .child(req_field("Key file", self.req_input("Key file", &self.ssh_key, cx), cx))
                            .child(field("Passphrase", text_input(&self.ssh_pass), cx)),
                    ),
                    2 => card.child(req_field("SSH password", self.req_input("SSH password", &self.ssh_pw, cx), cx)),
                    _ => card.child(hint("Uses ssh-agent, your default ~/.ssh keys and ~/.ssh/config. User and port may stay empty.", cx)),
                };
            }
            card
        });

        // 5. environment
        let env = self
            .render_card(cx)
            .child(
                h_flex()
                    .justify_between()
                    .child(h_flex().gap(u(10.)).child(hint("Color", cx)).child(self.render_color_swatches(cx)))
                    .child(
                        Switch::new("read-only")
                            .checked(self.read_only)
                            .label("Read-only")
                            .small()
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.read_only = *checked;
                                cx.notify();
                            })),
                    ),
            )
            .when(self.read_only, |el| el.child(hint("Edits, deletes and schema changes are blocked for this connection.", cx)))
            .when(self.color == ConnColor::Red && !self.read_only, |el| {
                el.child(div().text_size(u(12.)).text_color(c.warning).child("Red means production: every save asks for an extra confirmation."))
            });

        // 6. advanced
        let advanced = (!is_sqlite).then(|| {
            let ssl_label = SSL_MODES.iter().find(|(v, _)| *v == self.ssl_mode).map(|(_, l)| *l).unwrap_or("Default");
            let current = self.ssl_mode.clone();
            let weak = weak.clone();
            v_flex()
                .gap(u(8.))
                .child(
                    h_flex()
                        .id("adv-toggle")
                        .gap(u(4.))
                        .cursor_pointer()
                        .text_size(u(12.))
                        .text_color(c.muted)
                        .hover(|s| s.text_color(c.text))
                        .child(Icon::new(if self.advanced { IconName::ChevronDown } else { IconName::ChevronRight }).size(u(12.)))
                        .child("Advanced")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.advanced = !this.advanced;
                            cx.notify();
                        })),
                )
                .when(self.advanced, |el| {
                    el.child(
                        h_flex()
                            .gap(u(8.))
                            .items_end()
                            .child(field("Default schema", text_input(&self.default_schema), cx))
                            .child(field(
                                "SSL mode",
                                Button::new("ssl-mode").label(ssl_label).h(u(32.)).outline().dropdown_caret(true).dropdown_menu(move |menu, _, _| {
                                    let mut menu = crate::shell_menu::menu(menu);
                                    for (value, label) in SSL_MODES {
                                        let weak = weak.clone();
                                        menu = menu.item(crate::shell_menu::item(*label).checked(current == *value).on_click(move |_, _, cx| {
                                            weak.update(cx, |this, cx| {
                                                this.ssl_mode = value.to_string();
                                                cx.notify();
                                            })
                                            .ok();
                                        }));
                                    }
                                    menu
                                }),
                                cx,
                            )),
                    )
                })
        });

        // footer: test result + buttons
        let test_line = match &self.test {
            TestState::Idle => None,
            TestState::Running => Some((c.muted, "Testing…".to_string())),
            TestState::Ok(s) => Some((c.success, format!("✓ {s}"))),
            TestState::Failed(s) => Some((c.danger, s.clone())),
        };
        let missing = missing_text(&self.missing(cx));
        let message = if self.tried && missing.is_some() { missing.clone() } else { self.error.clone() };
        let footer = v_flex()
            .gap(u(8.))
            .when_some(test_line, |el, (color, text)| el.child(div().text_size(u(12.)).text_color(color).child(text)))
            .when_some(message, |el, e| el.child(div().text_size(u(12.)).text_color(c.danger).child(e)))
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        Button::new("test")
                            .label("Test")
                            .h(u(32.))
                            .outline()
                            .loading(self.test == TestState::Running)
                            .on_click(cx.listener(|this, _, window, cx| this.run_test(window, cx))),
                    )
                    .child(
                        h_flex()
                            .gap(u(6.))
                            .child(Button::new("cancel").label("Cancel").h(u(32.)).ghost().on_click(|_, window, cx| window.close_dialog(cx)))
                            .child(
                                Button::new("save")
                                    .label("Save")
                                    .h(u(32.))
                                    .px(u(16.))
                                    .primary()
                                    .loading(self.saving)
                                    .disabled(missing.is_some())
                                    .when_some(missing, |b, m| b.tooltip(m))
                                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                            ),
                    ),
            );

        // The body scrolls; the footer (Test / Save) stays visible on short windows.
        let max_body = (window.viewport_size().height - px(240.)).max(px(200.));
        v_flex()
            .w_full()
            .gap(u(16.))
            .text_size(u(14.))
            .child(
                v_flex()
                    .id("connection-form")
                    .w_full()
                    .max_h(max_body)
                    .overflow_y_scroll()
                    .gap(u(16.))
                    .child(top)
                    .child(paste)
                    .child(card)
                    .children(ssh)
                    .child(env)
                    .children(advanced),
            )
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::missing_text;

    #[test]
    fn missing_fields_read_as_a_list() {
        assert_eq!(missing_text(&[]), None);
        assert_eq!(missing_text(&["Name"]).as_deref(), Some("Fill in Name"));
        assert_eq!(missing_text(&["Host", "User"]).as_deref(), Some("Fill in Host and User"));
        assert_eq!(missing_text(&["Host", "User", "Database"]).as_deref(), Some("Fill in Host, User and Database"));
    }
}
