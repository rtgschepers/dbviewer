//! App state: projects, connections, history, saved queries and UI state in
//! `state.sqlite`, connection secrets in `secrets.json` (0600) or, in macOS release builds, the
//! Keychain (see `secrets.rs`). Same files and schema as the Go version of DB Viewer.
use crate::error::{ErrorCode, Result};
use crate::model::*;
use crate::secrets::SecretStore;
use crate::util::{err, internal, invalid, new_id, not_found, now_rfc3339};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) const SECRET_PASSWORD: &str = "password";
pub(crate) const SECRET_SSH_PASSWORD: &str = "ssh-password";
pub(crate) const SECRET_SSH_PASSPHRASE: &str = "ssh-passphrase";

const HISTORY_LIMIT: i64 = 5000;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS projects (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  sort_order INTEGER NOT NULL DEFAULT 0,
  custom_order INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS connections (
  id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  config TEXT NOT NULL,
  sort_order INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS query_history (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  conn_id TEXT NOT NULL,
  sql TEXT NOT NULL,
  ran_at TEXT NOT NULL,
  duration_ms INTEGER NOT NULL DEFAULT 0,
  row_count INTEGER NOT NULL DEFAULT -1,
  error TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS ix_history_conn ON query_history(conn_id, id);
CREATE TABLE IF NOT EXISTS saved_queries (
  id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  conn_id TEXT NOT NULL DEFAULT '',
  name TEXT NOT NULL,
  sql TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS ui_state (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
"#;

/// ui_state key set once the user reorders projects by hand (same key as the Go build).
const CUSTOM_PROJECT_ORDER_KEY: &str = "order:customProjects";

/// Adds columns that CREATE TABLE IF NOT EXISTS skips on databases from older builds.
fn migrate(db: &Connection) -> Result<()> {
    let has: bool = db.query_row("SELECT COUNT(*) > 0 FROM pragma_table_info('projects') WHERE name = 'custom_order'", [], |r| r.get(0))?;
    if !has {
        // DEFAULT 0: existing sort_order values come from creation order, not a choice
        db.execute_batch("ALTER TABLE projects ADD COLUMN custom_order INTEGER NOT NULL DEFAULT 0")?;
    }
    Ok(())
}

pub(crate) fn secret_key(conn_id: &str, kind: &str) -> String {
    format!("conn:{conn_id}:{kind}")
}

// ---------------------------------------------------------------------------
// Secrets file

pub(crate) struct Secrets {
    pub(crate) path: PathBuf,
    pub(crate) mu: Mutex<()>,
}

impl Secrets {
    pub(crate) fn new(dir: &Path) -> Secrets {
        Secrets { path: dir.join("secrets.json"), mu: Mutex::new(()) }
    }

    fn load(&self) -> Result<BTreeMap<String, String>> {
        match std::fs::read(&self.path) {
            Ok(b) if b.is_empty() => Ok(BTreeMap::new()),
            Ok(b) => serde_json::from_slice(&b).map_err(|e| internal(format!("secrets.json: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Atomic write: temp file (0600) in the same dir, fsync, rename.
    pub(crate) fn save(&self, m: &BTreeMap<String, String>) -> Result<()> {
        use std::io::Write;
        let b = serde_json::to_vec_pretty(m).map_err(|e| internal(e.to_string()))?;
        let dir = self.path.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(format!(".secrets-{}.tmp", new_id()));
        let res = (|| -> std::io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            f.write_all(&b)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &self.path)
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res.map_err(Into::into)
    }
}

impl SecretStore for Secrets {
    fn get(&self, key: &str) -> Result<Option<String>> {
        let _g = self.mu.lock().unwrap();
        Ok(self.load()?.get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        let _g = self.mu.lock().unwrap();
        let mut m = self.load()?;
        m.insert(key.to_string(), value.to_string());
        self.save(&m)
    }

    fn delete(&self, key: &str) -> Result<()> {
        let _g = self.mu.lock().unwrap();
        let mut m = self.load()?;
        if m.remove(key).is_none() {
            return Ok(());
        }
        self.save(&m)
    }

    fn keys(&self) -> Result<Vec<String>> {
        Ok(self.all()?.into_keys().collect())
    }

    fn all(&self) -> Result<BTreeMap<String, String>> {
        let _g = self.mu.lock().unwrap();
        self.load()
    }
}

// ---------------------------------------------------------------------------
// Store

pub(crate) struct Store {
    db: Mutex<Connection>,
    pub(crate) secrets: Box<dyn SecretStore>,
}

/// Parses a stored config JSON leniently (nulls, Go-era aliases).
pub(crate) fn parse_config(raw: &str) -> Result<ConnectionConfig> {
    let mut v: serde_json::Value = serde_json::from_str(raw).map_err(|e| internal(format!("connection config: {e}")))?;
    // nulls of known fields (Go wrote "params": null) become defaults; unknown keys are kept
    // verbatim in `extra`
    const KNOWN: &[&str] = &[
        "id", "projectId", "name", "driver", "host", "port", "socket", "user", "passwordMode", "password",
        "hasPassword", "database", "filePath", "defaultSchema", "sslMode", "params", "ssh", "color", "readOnly",
        "sortOrder", "createdAt", "updatedAt",
    ];
    const KNOWN_SSH: &[&str] = &[
        "enabled", "host", "port", "user", "authMethod", "keyPath", "password", "keyPassphrase", "hasPassword",
        "hasKeyPassphrase",
    ];
    if let serde_json::Value::Object(m) = &mut v {
        m.retain(|k, x| !(x.is_null() && KNOWN.contains(&k.as_str())));
        if let Some(serde_json::Value::Object(p)) = m.get_mut("params") {
            p.retain(|_, x| x.is_string());
        }
        if let Some(serde_json::Value::Object(ssh)) = m.get_mut("ssh") {
            ssh.retain(|k, x| !(x.is_null() && KNOWN_SSH.contains(&k.as_str())));
        }
    }
    if let serde_json::Value::Object(m) = &mut v {
        if let Some(serde_json::Value::String(d)) = m.get_mut("driver") {
            match d.to_lowercase().as_str() {
                "pgsql" | "postgresql" | "postgres" => *d = "postgres".into(),
                "mariadb" | "mysql" => *d = "mysql".into(),
                "sqlite" | "sqlite3" => *d = "sqlite".into(),
                _ => {}
            }
        }
        for (k, def, ok) in [
            ("color", "none", &["none", "green", "yellow", "orange", "red", "blue", "purple"][..]),
            ("passwordMode", "save", &["save", "ask"][..]),
        ] {
            if let Some(serde_json::Value::String(s)) = m.get_mut(k) {
                if !ok.contains(&s.as_str()) {
                    *s = def.into();
                }
            }
        }
        if let Some(serde_json::Value::Object(ssh)) = m.get_mut("ssh") {
            if let Some(serde_json::Value::Number(n)) = ssh.get("port") {
                if n.as_u64().is_none_or(|p| p > 65535) {
                    ssh.remove("port");
                }
            }
        }
        if let Some(serde_json::Value::Number(n)) = m.get("port") {
            if n.as_u64().is_none_or(|p| p > 65535) {
                m.remove("port");
            }
        }
        if let Some(serde_json::Value::Number(n)) = m.get("sortOrder") {
            if n.as_i64().is_none() {
                m.remove("sortOrder");
            }
        }
    }
    serde_json::from_value(v).map_err(|e| internal(format!("connection config: {e}")))
}

/// Fills defaults and validates a config (no secrets touched).
pub(crate) fn normalize(c: &mut ConnectionConfig) -> Result<()> {
    c.name = c.name.trim().to_string();
    if c.driver == Driver::Sqlite && c.file_path.trim().is_empty() {
        return Err(invalid("SQLite file path is required"));
    }
    if c.name.is_empty() {
        c.name = if c.driver == Driver::Sqlite {
            Path::new(&c.file_path).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
        } else if !c.database.is_empty() {
            c.database.clone()
        } else {
            match c.driver {
                Driver::Postgres => "postgres".into(),
                Driver::Mysql => "mysql".into(),
                Driver::Sqlite => "sqlite".into(),
            }
        };
    }
    match c.ssl_mode.as_str() {
        "" | "disable" | "prefer" | "require" | "verify-ca" | "verify-full" => {}
        other => {
            return Err(invalid(format!(
                "unknown SSL mode {other:?} (disable, prefer, require, verify-ca, verify-full)"
            )));
        }
    }
    match c.ssh.auth_method.as_str() {
        "" | "agent" => c.ssh.auth_method = "auto".into(),
        "auto" | "key" | "password" => {}
        other => return Err(invalid(format!("unknown SSH auth method {other:?} (auto, key, password)"))),
    }
    Ok(())
}

fn row_to_config(raw: String, so: i64, ca: String, ua: String) -> Result<ConnectionConfig> {
    let mut c = parse_config(&raw)?;
    c.sort_order = so;
    c.created_at = ca;
    c.updated_at = ua;
    Ok(c)
}

impl Store {
    pub(crate) fn open(dir: &Path) -> Result<Store> {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        let db = Connection::open(dir.join("state.sqlite"))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.pragma_update(None, "foreign_keys", 1)?;
        let _: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        db.execute_batch(SCHEMA_SQL)?;
        migrate(&db)?;
        let s = Store { db: Mutex::new(db), secrets: crate::secrets::open(dir) };
        s.ensure_default_project()?;
        Ok(s)
    }

    fn ensure_default_project(&self) -> Result<()> {
        let db = self.db.lock().unwrap();
        let n: i64 = db.query_row("SELECT COUNT(*) FROM projects", [], |r| r.get(0))?;
        if n == 0 {
            db.execute("INSERT INTO projects (id, name, sort_order) VALUES (?, ?, 0)", params![new_id(), "Default"])?;
        }
        Ok(())
    }

    // -- projects --------------------------------------------------------------------------

    pub(crate) fn projects(&self) -> Result<Vec<Project>> {
        self.ensure_default_project()?;
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT id, name, sort_order, custom_order FROM projects ORDER BY sort_order, name")?;
        let rows = st.query_map([], |r| Ok(Project { id: r.get(0)?, name: r.get(1)?, sort_order: r.get(2)?, custom_order: r.get(3)? }))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn save_project(&self, mut p: Project) -> Result<Project> {
        p.name = p.name.trim().to_string();
        if p.name.is_empty() {
            return Err(invalid("project name is required"));
        }
        let db = self.db.lock().unwrap();
        if p.id.is_empty() {
            p.id = new_id();
            p.custom_order = false;
            p.sort_order = db.query_row("SELECT COALESCE(MAX(sort_order), -1) + 1 FROM projects", [], |r| r.get(0))?;
            db.execute("INSERT INTO projects (id, name, sort_order) VALUES (?, ?, ?)", params![p.id, p.name, p.sort_order])?;
            return Ok(p);
        }
        let n = db.execute("UPDATE projects SET name = ?, sort_order = ? WHERE id = ?", params![p.name, p.sort_order, p.id])?;
        if n == 0 {
            return Err(not_found(format!("project {} not found", p.id)));
        }
        // custom_order only changes through reorder / reset, so report the stored value
        p.custom_order = db.query_row("SELECT custom_order FROM projects WHERE id = ?", [&p.id], |r| r.get(0))?;
        Ok(p)
    }

    /// Deletes a project with its connections and saved queries; returns the connection ids.
    pub(crate) fn delete_project(&self, id: &str) -> Result<Vec<String>> {
        let n: i64 = self.db.lock().unwrap().query_row("SELECT COUNT(*) FROM projects", [], |r| r.get(0))?;
        if n <= 1 {
            return Err(invalid("cannot delete the last project"));
        }
        let conns = self.connections(id)?;
        let ids: Vec<String> = conns.into_iter().map(|c| c.id).collect();
        // all rows or none; the passwords only go once the rows are gone for good
        {
            let mut db = self.db.lock().unwrap();
            let tx = db.transaction()?;
            tx.execute("DELETE FROM saved_queries WHERE project_id = ?", [id])?;
            for cid in &ids {
                tx.execute("DELETE FROM query_history WHERE conn_id = ?", [cid])?;
            }
            tx.execute("DELETE FROM connections WHERE project_id = ?", [id])?;
            tx.execute("DELETE FROM projects WHERE id = ?", [id])?;
            tx.commit()?;
        }
        for cid in &ids {
            self.delete_secrets(cid);
        }
        Ok(ids)
    }

    /// Stores a hand-picked project order, which replaces the A-Z default.
    pub(crate) fn reorder_projects(&self, ids: &[String]) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        for (i, id) in ids.iter().enumerate() {
            tx.execute("UPDATE projects SET sort_order = ? WHERE id = ?", params![i as i64, id])?;
        }
        tx.execute(
            "INSERT INTO ui_state (key, value) VALUES (?, '1') ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [CUSTOM_PROJECT_ORDER_KEY],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Whether projects follow sort_order instead of the A-Z default.
    pub(crate) fn custom_project_order(&self) -> Result<bool> {
        Ok(self.ui_state(CUSTOM_PROJECT_ORDER_KEY)?.is_some_and(|v| !v.is_empty()))
    }

    pub(crate) fn reset_project_order(&self) -> Result<()> {
        self.set_ui_state(CUSTOM_PROJECT_ORDER_KEY, "")
    }

    // -- connections -----------------------------------------------------------------------

    /// Makes the has* flags reflect what is really in the secret store. Returns whether
    /// anything changed.
    fn sync_secret_flags(c: &mut ConnectionConfig, keys: &HashSet<String>) -> bool {
        let has = |k: &str| keys.contains(&secret_key(&c.id, k));
        let (pw, sp, kp) = (has(SECRET_PASSWORD), has(SECRET_SSH_PASSWORD), has(SECRET_SSH_PASSPHRASE));
        let changed = c.has_password != pw || c.ssh.has_password != sp || c.ssh.has_key_passphrase != kp;
        c.has_password = pw;
        c.ssh.has_password = sp;
        c.ssh.has_key_passphrase = kp;
        changed
    }

    fn secret_keys(&self) -> Result<HashSet<String>> {
        Ok(self.secrets.keys()?.into_iter().collect())
    }

    fn store_flags(db: &Connection, c: &ConnectionConfig) {
        let mut c = c.clone();
        c.password = None;
        c.ssh.password = None;
        c.ssh.key_passphrase = None;
        if let Ok(raw) = serde_json::to_string(&c) {
            let _ = db.execute("UPDATE connections SET config = ? WHERE id = ?", params![raw, c.id]);
        }
    }

    /// Connections per project id; projects without any are left out.
    pub(crate) fn connection_counts(&self) -> Result<HashMap<String, usize>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT project_id, COUNT(*) FROM connections GROUP BY project_id")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize)))?;
        Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
    }

    /// Connections of a project ("" = all), without secrets.
    pub(crate) fn connections(&self, project_id: &str) -> Result<Vec<ConnectionConfig>> {
        let db = self.db.lock().unwrap();
        let mut q = "SELECT config, sort_order, created_at, updated_at FROM connections".to_string();
        if !project_id.is_empty() {
            q.push_str(" WHERE project_id = ?1");
        }
        q.push_str(" ORDER BY sort_order, created_at");
        let mut st = db.prepare(&q)?;
        let map = |r: &rusqlite::Row| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?));
        let raw: Vec<(String, i64, String, String)> = if project_id.is_empty() {
            st.query_map([], map)?.collect::<rusqlite::Result<_>>()?
        } else {
            st.query_map([project_id], map)?.collect::<rusqlite::Result<_>>()?
        };
        drop(st);
        let mut out = Vec::with_capacity(raw.len());
        for (r, so, ca, ua) in raw {
            // a row this version cannot read (e.g. an unknown driver) is skipped, not fatal
            if let Ok(c) = row_to_config(r, so, ca, ua) {
                out.push(c);
            }
        }
        // keys() fails until the Keychain blob was read; the stored flags stand in until then
        if let Ok(keys) = self.secret_keys() {
            for c in &mut out {
                if Self::sync_secret_flags(c, &keys) {
                    Self::store_flags(&db, c);
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn connection(&self, id: &str) -> Result<ConnectionConfig> {
        let db = self.db.lock().unwrap();
        let row = db
            .query_row("SELECT config, sort_order, created_at, updated_at FROM connections WHERE id = ?", [id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
            })
            .optional()?;
        let Some((raw, so, ca, ua)) = row else {
            return Err(not_found(format!("connection {id} not found")));
        };
        let mut c = row_to_config(raw, so, ca, ua)?;
        if let Ok(keys) = self.secret_keys() {
            if Self::sync_secret_flags(&mut c, &keys) {
                Self::store_flags(&db, &c);
            }
        }
        Ok(c)
    }

    pub(crate) fn driver_of(&self, id: &str) -> Result<Driver> {
        let db = self.db.lock().unwrap();
        let raw: Option<String> =
            db.query_row("SELECT config FROM connections WHERE id = ?", [id], |r| r.get(0)).optional()?;
        let raw = raw.ok_or_else(|| not_found(format!("connection {id} not found")))?;
        Ok(parse_config(&raw)?.driver)
    }

    /// Creates (empty id) or updates a connection, applying write-only secrets.
    pub(crate) fn save_connection(&self, mut c: ConnectionConfig) -> Result<ConnectionConfig> {
        normalize(&mut c)?;
        let is_new = c.id.is_empty();
        {
            let db = self.db.lock().unwrap();
            let exists: i64 = db.query_row("SELECT COUNT(*) FROM projects WHERE id = ?", [&c.project_id], |r| r.get(0))?;
            if exists == 0 {
                return Err(invalid(format!("project {:?} does not exist", c.project_id)));
            }
            if is_new {
                c.id = new_id();
                c.created_at = now_rfc3339();
                c.sort_order = db.query_row(
                    "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM connections WHERE project_id = ?",
                    [&c.project_id],
                    |r| r.get(0),
                )?;
            }
        }
        if !is_new {
            let old = self.connection(&c.id)?;
            c.created_at = old.created_at;
            for (k, v) in old.extra {
                c.extra.entry(k).or_insert(v);
            }
            for (k, v) in old.ssh.extra {
                c.ssh.extra.entry(k).or_insert(v);
            }
            c.has_password = old.has_password;
            c.ssh.has_password = old.ssh.has_password;
            c.ssh.has_key_passphrase = old.ssh.has_key_passphrase;
        }
        c.updated_at = now_rfc3339();
        let id = c.id.clone();
        self.apply_secret(&id, SECRET_PASSWORD, c.password.take(), &mut c.has_password)?;
        self.apply_secret(&id, SECRET_SSH_PASSWORD, c.ssh.password.take(), &mut c.ssh.has_password)?;
        self.apply_secret(&id, SECRET_SSH_PASSPHRASE, c.ssh.key_passphrase.take(), &mut c.ssh.has_key_passphrase)?;
        if c.password_mode == PasswordMode::Ask && c.has_password {
            let _ = self.secrets.delete(&secret_key(&id, SECRET_PASSWORD));
            c.has_password = false;
        }
        let raw = serde_json::to_string(&c).map_err(|e| internal(e.to_string()))?;
        let db = self.db.lock().unwrap();
        if is_new {
            db.execute(
                "INSERT INTO connections (id, project_id, config, sort_order, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
                params![c.id, c.project_id, raw, c.sort_order, c.created_at, c.updated_at],
            )?;
        } else {
            db.execute(
                "UPDATE connections SET project_id = ?, config = ?, sort_order = ?, updated_at = ? WHERE id = ?",
                params![c.project_id, raw, c.sort_order, c.updated_at, c.id],
            )?;
        }
        Ok(c)
    }

    fn apply_secret(&self, conn_id: &str, kind: &str, v: Option<String>, has: &mut bool) -> Result<()> {
        let Some(v) = v else { return Ok(()) };
        let key = secret_key(conn_id, kind);
        if v.is_empty() {
            self.secrets.delete(&key)?;
            *has = false;
        } else {
            self.secrets.set(&key, &v)?;
            *has = true;
        }
        Ok(())
    }

    /// Stores a secret of a saved connection and updates its flag.
    pub(crate) fn save_secret(&self, conn_id: &str, kind: &str, value: &str) -> Result<()> {
        self.secrets.set(&secret_key(conn_id, kind), value)?;
        let c = self.connection(conn_id)?;
        Self::store_flags(&self.db.lock().unwrap(), &c);
        Ok(())
    }

    pub(crate) fn secret(&self, conn_id: &str, kind: &str) -> Result<Option<String>> {
        self.secrets.get(&secret_key(conn_id, kind))
    }

    fn delete_secrets(&self, conn_id: &str) {
        for k in [SECRET_PASSWORD, SECRET_SSH_PASSWORD, SECRET_SSH_PASSPHRASE] {
            let _ = self.secrets.delete(&secret_key(conn_id, k));
        }
    }

    pub(crate) fn delete_connection(&self, id: &str) -> Result<()> {
        {
            let db = self.db.lock().unwrap();
            db.execute("DELETE FROM connections WHERE id = ?", [id])?;
            db.execute("DELETE FROM query_history WHERE conn_id = ?", [id])?;
        }
        self.delete_secrets(id);
        Ok(())
    }

    /// Stores a hand-picked connection order for a project, which replaces its default order.
    pub(crate) fn reorder_connections(&self, project_id: &str, ids: &[String]) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        for (i, id) in ids.iter().enumerate() {
            tx.execute(
                "UPDATE connections SET sort_order = ?, project_id = ? WHERE id = ?",
                params![i as i64, project_id, id],
            )?;
        }
        // keep the project id inside the JSON config in sync
        for id in ids {
            let raw: Option<String> =
                tx.query_row("SELECT config FROM connections WHERE id = ?", [id], |r| r.get(0)).optional()?;
            if let Some(raw) = raw {
                if let Ok(mut c) = parse_config(&raw) {
                    if c.project_id != project_id {
                        c.project_id = project_id.to_string();
                        if let Ok(s) = serde_json::to_string(&c) {
                            tx.execute("UPDATE connections SET config = ? WHERE id = ?", params![s, id])?;
                        }
                    }
                }
            }
        }
        tx.execute("UPDATE projects SET custom_order = 1 WHERE id = ?", [project_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Puts the connections of a project back on the default order (environment, then name).
    pub(crate) fn reset_connection_order(&self, project_id: &str) -> Result<()> {
        let n = self.db.lock().unwrap().execute("UPDATE projects SET custom_order = 0 WHERE id = ?", [project_id])?;
        if n == 0 {
            return Err(not_found(format!("project {project_id} not found")));
        }
        Ok(())
    }

    // -- history ---------------------------------------------------------------------------

    pub(crate) fn add_history(&self, mut h: QueryHistory) -> Result<()> {
        if h.ran_at.is_empty() {
            h.ran_at = now_rfc3339();
        }
        h.sql = mask_secrets(&h.sql);
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO query_history (conn_id, sql, ran_at, duration_ms, row_count, error) VALUES (?, ?, ?, ?, ?, ?)",
            params![h.conn_id, h.sql, h.ran_at, h.duration_ms, h.row_count, h.error],
        )?;
        let n: i64 = db.query_row("SELECT COUNT(*) FROM query_history WHERE conn_id = ?", [&h.conn_id], |r| r.get(0))?;
        if n > HISTORY_LIMIT + 100 {
            db.execute(
                "DELETE FROM query_history WHERE conn_id = ?1 AND id <= (
  SELECT id FROM query_history WHERE conn_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2)",
                params![h.conn_id, HISTORY_LIMIT],
            )?;
        }
        Ok(())
    }

    pub(crate) fn history(&self, conn_id: &str, search: &str, limit: usize) -> Result<Vec<QueryHistory>> {
        let limit = if limit == 0 || limit > 5000 { 200 } else { limit } as i64;
        let db = self.db.lock().unwrap();
        let mut q = "SELECT id, conn_id, sql, ran_at, duration_ms, row_count, error FROM query_history WHERE 1=1".to_string();
        let mut args: Vec<rusqlite::types::Value> = vec![];
        if !conn_id.is_empty() {
            q.push_str(" AND conn_id = ?");
            args.push(conn_id.to_string().into());
        }
        if !search.is_empty() {
            q.push_str(" AND sql LIKE ? ESCAPE '\\'");
            let esc = search.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            args.push(format!("%{esc}%").into());
        }
        q.push_str(" ORDER BY id DESC LIMIT ?");
        args.push(limit.into());
        let mut st = db.prepare(&q)?;
        let rows = st.query_map(rusqlite::params_from_iter(args), |r| {
            Ok(QueryHistory {
                id: r.get(0)?,
                conn_id: r.get(1)?,
                sql: r.get(2)?,
                ran_at: r.get(3)?,
                duration_ms: r.get(4)?,
                row_count: r.get(5)?,
                error: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn clear_history(&self, conn_id: &str) -> Result<()> {
        let db = self.db.lock().unwrap();
        if conn_id.is_empty() {
            db.execute("DELETE FROM query_history", [])?;
        } else {
            db.execute("DELETE FROM query_history WHERE conn_id = ?", [conn_id])?;
        }
        Ok(())
    }

    // -- saved queries ---------------------------------------------------------------------

    pub(crate) fn saved_queries(&self, project_id: &str) -> Result<Vec<SavedQuery>> {
        let db = self.db.lock().unwrap();
        let mut q = "SELECT id, project_id, conn_id, name, sql, created_at, updated_at FROM saved_queries".to_string();
        if !project_id.is_empty() {
            q.push_str(" WHERE project_id = ?1");
        }
        q.push_str(" ORDER BY name COLLATE NOCASE");
        let mut st = db.prepare(&q)?;
        let map = |r: &rusqlite::Row| {
            Ok(SavedQuery {
                id: r.get(0)?,
                project_id: r.get(1)?,
                conn_id: r.get(2)?,
                name: r.get(3)?,
                sql: r.get(4)?,
                created_at: r.get(5)?,
                updated_at: r.get(6)?,
            })
        };
        let out = if project_id.is_empty() {
            st.query_map([], map)?.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            st.query_map([project_id], map)?.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(out)
    }

    pub(crate) fn save_query(&self, mut q: SavedQuery) -> Result<SavedQuery> {
        q.name = q.name.trim().to_string();
        if q.name.is_empty() {
            return Err(invalid("name is required"));
        }
        if q.project_id.is_empty() {
            return Err(invalid("projectId is required"));
        }
        q.updated_at = now_rfc3339();
        let db = self.db.lock().unwrap();
        if q.id.is_empty() {
            q.id = new_id();
            q.created_at = q.updated_at.clone();
            db.execute(
                "INSERT INTO saved_queries (id, project_id, conn_id, name, sql, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![q.id, q.project_id, q.conn_id, q.name, q.sql, q.created_at, q.updated_at],
            )?;
            return Ok(q);
        }
        let n = db.execute(
            "UPDATE saved_queries SET project_id = ?, conn_id = ?, name = ?, sql = ?, updated_at = ? WHERE id = ?",
            params![q.project_id, q.conn_id, q.name, q.sql, q.updated_at, q.id],
        )?;
        if n == 0 {
            return Err(err(ErrorCode::NotFound, format!("saved query {} not found", q.id)));
        }
        if let Some(ca) =
            db.query_row("SELECT created_at FROM saved_queries WHERE id = ?", [&q.id], |r| r.get(0)).optional()?
        {
            q.created_at = ca;
        }
        Ok(q)
    }

    pub(crate) fn delete_saved_query(&self, id: &str) -> Result<()> {
        self.db.lock().unwrap().execute("DELETE FROM saved_queries WHERE id = ?", [id])?;
        Ok(())
    }

    // -- ui state --------------------------------------------------------------------------

    pub(crate) fn ui_state(&self, key: &str) -> Result<Option<String>> {
        let db = self.db.lock().unwrap();
        Ok(db.query_row("SELECT value FROM ui_state WHERE key = ?", [key], |r| r.get(0)).optional()?)
    }

    pub(crate) fn set_ui_state(&self, key: &str, value: &str) -> Result<()> {
        let db = self.db.lock().unwrap();
        if value.is_empty() {
            db.execute("DELETE FROM ui_state WHERE key = ?", [key])?;
        } else {
            db.execute(
                "INSERT INTO ui_state (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        Ok(())
    }
}

/// Replaces password literals in CREATE/ALTER USER/ROLE-style statements with '***'.
pub(crate) fn mask_secrets(sql: &str) -> String {
    // IDENTIFIED [WITH x] BY|AS '...', PASSWORD [=|(] '...', ENCRYPTED PASSWORD '...', SECRET '...'
    let lower = sql.to_ascii_lowercase();
    let b = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    let mut copied = 0;
    while i < b.len() {
        // keywords inside literals / quoted names don't count: skip them whole
        if matches!(b[i], b'\'' | b'"' | b'`') {
            let q = b[i];
            i += 1;
            while i < b.len() {
                if b[i] == q {
                    if i + 1 < b.len() && b[i + 1] == q {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        let rest = &lower[i..];
        let word_start = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        let mut kw_end = None;
        if word_start {
            if rest.starts_with("identified") {
                let mut j = i + "identified".len();
                j = skip_ws(b, j);
                if lower[j..].starts_with("with") {
                    j = skip_ws(b, j + 4);
                    while j < b.len() && !b[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    j = skip_ws(b, j);
                }
                if lower[j..].starts_with("by") {
                    kw_end = Some(j + 2);
                } else if lower[j..].starts_with("as") {
                    kw_end = Some(j + 2);
                }
            } else if rest.starts_with("password") {
                let mut j = i + "password".len();
                let k = skip_ws(b, j);
                if k < b.len() && (b[k] == b'=' || b[k] == b'(') {
                    j = k + 1;
                }
                kw_end = Some(j);
            } else if rest.starts_with("secret") {
                kw_end = Some(i + "secret".len());
            }
        }
        if let Some(e) = kw_end {
            let s = skip_ws(b, e);
            if s < b.len() && (b[s] == b'\'' || b[s] == b'"') {
                let q = b[s];
                let mut j = s + 1;
                let mut closed = false;
                while j < b.len() {
                    if b[j] == q {
                        if j + 1 < b.len() && b[j + 1] == q {
                            j += 2;
                            continue;
                        }
                        closed = true;
                        j += 1;
                        break;
                    }
                    j += 1;
                }
                if closed {
                    out.push_str(&sql[copied..e]);
                    out.push_str(" '***'");
                    copied = j;
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
        while i < b.len() && !sql.is_char_boundary(i) {
            i += 1;
        }
    }
    out.push_str(&sql[copied..]);
    out
}

fn skip_ws(b: &[u8], mut j: usize) -> usize {
    while j < b.len() && b[j].is_ascii_whitespace() {
        j += 1;
    }
    j
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_passwords() {
        assert_eq!(mask_secrets("CREATE USER a IDENTIFIED BY 'x''y'"), "CREATE USER a IDENTIFIED BY '***'");
        assert_eq!(mask_secrets("ALTER ROLE a PASSWORD 'secret'"), "ALTER ROLE a PASSWORD '***'");
        assert_eq!(mask_secrets("select 1"), "select 1");
        // the word password inside a literal is not a keyword
        assert_eq!(mask_secrets("SELECT * FROM t WHERE name = 'password' AND x = 'y'"), "SELECT * FROM t WHERE name = 'password' AND x = 'y'");
        assert_eq!(mask_secrets("ALTER USER 'pw' IDENTIFIED BY 's3cret'"), "ALTER USER 'pw' IDENTIFIED BY '***'");
    }

    #[test]
    fn store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("dbv-store-{}", new_id()));
        let s = Store::open(&dir).unwrap();
        let p = s.projects().unwrap();
        assert_eq!(p.len(), 1);
        let c = ConnectionConfig {
            project_id: p[0].id.clone(),
            driver: Driver::Mysql,
            database: "shop".into(),
            password: Some("pw".into()),
            ..Default::default()
        };
        let c = s.save_connection(c).unwrap();
        assert!(c.has_password);
        assert_eq!(c.name, "shop");
        assert_eq!(s.secret(&c.id, SECRET_PASSWORD).unwrap().as_deref(), Some("pw"));
        let got = s.connection(&c.id).unwrap();
        assert!(got.password.is_none());
        assert!(got.has_password);
        s.add_history(QueryHistory { conn_id: c.id.clone(), sql: "select 1".into(), ..Default::default() }).unwrap();
        assert_eq!(s.history(&c.id, "sel", 10).unwrap().len(), 1);
        s.set_ui_state("k", "v").unwrap();
        assert_eq!(s.ui_state("k").unwrap().as_deref(), Some("v"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Opens a copy of the real app state (read with mode=ro, never written) and loads
    /// projects, connections, saved queries and settings. Skipped when there is none.
    #[test]
    fn real_state_copy_loads() {
        let Some(home) = dirs::config_dir() else { return };
        let src = home.join("dbviewer").join("state.sqlite");
        if !src.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("dbv-real-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        {
            let ro = Connection::open_with_flags(
                format!("file:{}?mode=ro", src.display()),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
            )
            .unwrap();
            let dst = dir.join("state.sqlite").to_string_lossy().into_owned();
            ro.execute("VACUUM INTO ?1", [dst]).unwrap();
        }
        let raw_count: i64 = Connection::open(dir.join("state.sqlite"))
            .unwrap()
            .query_row("SELECT COUNT(*) FROM connections", [], |r| r.get(0))
            .unwrap();
        let s = Store::open(&dir).unwrap();
        let projects = s.projects().unwrap();
        assert!(!projects.is_empty());
        let conns = s.connections("").unwrap();
        assert_eq!(conns.len() as i64, raw_count, "every stored connection parses");
        for c in &conns {
            // round trip keeps every key the Go app wrote
            let back = serde_json::to_value(c).unwrap();
            assert!(back.get("projectId").is_some() && back.get("ssh").is_some());
            assert!(c.password.is_none());
        }
        s.saved_queries("").unwrap();
        s.history("", "", 5).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dbv-store-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn project_by_id(s: &Store, id: &str) -> Project {
        s.projects().unwrap().into_iter().find(|p| p.id == id).expect("project")
    }

    #[test]
    fn project_order_flag() {
        let dir = temp_dir();
        let s = Store::open(&dir).unwrap();
        assert!(!s.custom_project_order().unwrap(), "new store starts on A-Z");
        let a = s.save_project(Project { name: "B".into(), ..Default::default() }).unwrap();
        let mut ids = vec![a.id.clone()];
        ids.extend(s.projects().unwrap().into_iter().map(|p| p.id).filter(|id| *id != a.id));
        s.reorder_projects(&ids).unwrap();
        assert!(s.custom_project_order().unwrap(), "reorder sets the custom project order");
        assert_eq!(project_by_id(&s, &a.id).sort_order, 0);

        drop(s);
        let s = Store::open(&dir).unwrap();
        assert!(s.custom_project_order().unwrap(), "survives a reopen");
        s.reset_project_order().unwrap();
        assert!(!s.custom_project_order().unwrap(), "reset clears it");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn connection_order_flag() {
        let dir = temp_dir();
        let s = Store::open(&dir).unwrap();
        let p = s.save_project(Project { name: "P".into(), ..Default::default() }).unwrap();
        let other = s.save_project(Project { name: "Other".into(), ..Default::default() }).unwrap();
        assert!(!p.custom_order && !project_by_id(&s, &p.id).custom_order, "new project starts on the default order");
        let mut ids = vec![];
        for n in ["one", "two"] {
            let c = ConnectionConfig { project_id: p.id.clone(), name: n.into(), driver: Driver::Sqlite, file_path: format!("{n}.sqlite"), ..Default::default() };
            ids.insert(0, s.save_connection(c).unwrap().id);
        }
        s.reorder_connections(&p.id, &ids).unwrap();
        assert!(project_by_id(&s, &p.id).custom_order, "reorder sets the project's custom order");
        assert!(!project_by_id(&s, &other.id).custom_order, "another project keeps its order");
        // renaming must not clear the flag, even when the caller sends false
        let renamed = s.save_project(Project { id: p.id.clone(), name: "P2".into(), custom_order: false, ..Default::default() }).unwrap();
        assert!(renamed.custom_order, "rename cleared the custom order");

        drop(s);
        let s = Store::open(&dir).unwrap();
        assert!(project_by_id(&s, &p.id).custom_order, "survives a reopen");
        s.reset_connection_order(&p.id).unwrap();
        assert!(!project_by_id(&s, &p.id).custom_order, "reset clears it");
        let e = s.reset_connection_order("missing").unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn connection_counts_per_project() {
        let dir = temp_dir();
        let s = Store::open(&dir).unwrap();
        let a = s.save_project(Project { name: "A".into(), ..Default::default() }).unwrap();
        let b = s.save_project(Project { name: "B".into(), ..Default::default() }).unwrap();
        for (pid, n) in [(&a.id, "one"), (&a.id, "two"), (&b.id, "three")] {
            let c = ConnectionConfig { project_id: pid.clone(), name: n.into(), driver: Driver::Sqlite, file_path: format!("{n}.sqlite"), ..Default::default() };
            s.save_connection(c).unwrap();
        }
        let empty = s.save_project(Project { name: "C".into(), ..Default::default() }).unwrap();
        let counts = s.connection_counts().unwrap();
        assert_eq!(counts.get(&a.id), Some(&2));
        assert_eq!(counts.get(&b.id), Some(&1));
        assert_eq!(counts.get(&empty.id), None, "a project without connections is left out");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn migrate_adds_custom_order() {
        let dir = temp_dir();
        // a state db from a build before custom_order existed, with sort_order values from creation
        {
            let db = Connection::open(dir.join("state.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, sort_order INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO projects (id, name, sort_order) VALUES ('a', 'Zeta', 0), ('b', 'Alpha', 1);",
            )
            .unwrap();
        }
        let s = Store::open(&dir).unwrap();
        let ps = s.projects().unwrap();
        assert_eq!(ps.len(), 2);
        assert!(ps.iter().all(|p| !p.custom_order), "projects start on the default order after migration");
        assert!(!s.custom_project_order().unwrap());
        s.reorder_connections("a", &[]).unwrap();
        assert!(project_by_id(&s, "a").custom_order, "custom_order column is writable after migration");
        // a second open must not try to add the column again
        drop(s);
        Store::open(&dir).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unknown_keys_round_trip() {
        let raw = r#"{"id":"x","projectId":"p","driver":"mysql","futureKey":{"a":1},"ssh":{"enabled":true,"jump":"h"}}"#;
        let c = parse_config(raw).unwrap();
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v["futureKey"]["a"], 1);
        assert_eq!(v["ssh"]["jump"], "h");
    }

    #[test]
    fn parses_go_configs() {
        let raw = r#"{"id":"x","projectId":"p","name":"n","driver":"pgsql","host":"","port":0,"params":null,"ssh":{"enabled":false,"port":22},"color":"","passwordMode":"","sortOrder":0}"#;
        let c = parse_config(raw).unwrap();
        assert_eq!(c.driver, Driver::Postgres);
        assert_eq!(c.color, ConnColor::None);
        assert_eq!(c.ssh.port, 22);
    }
}
