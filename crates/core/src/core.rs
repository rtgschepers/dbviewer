//! The `Core` facade. SHARED CONTRACT: public signatures. The implementation lives in private
//! modules (store, secrets, conn, ssh, driver/*, meta, query, changes, export, envimport, ai, ...).
//!
//! Data lives in `~/Library/Application Support/dbviewer/` (state.sqlite + secrets.json), the
//! same files as the Go version of DB Viewer, so existing projects and connections carry over.
use crate::error::Result;
use crate::model::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use crate::conn::{Manager, Pool};
use crate::error::ErrorCode;
use crate::meta::{self, Cache};
use crate::query::{self, Runner};
use crate::store::{self as st, Store};
use crate::util::{err, invalid};

pub struct Core {
    data_dir: PathBuf,
    pub(crate) store: Store,
    pub(crate) conns: Manager,
    pub(crate) meta: Cache,
    pub(crate) runner: Runner,
    pub(crate) ai: crate::ai::AiState,
    /// Passwords of "ask" connections that worked this session (memory only, never stored), so a
    /// dropped connection reconnects without prompting again.
    ask_passwords: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

impl Core {
    /// Opens the default data dir (`~/Library/Application Support/dbviewer`).
    pub fn open() -> Result<Arc<Core>> {
        let dir = dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("dbviewer");
        // tunnels an earlier, crashed instance left behind (off the startup path)
        std::thread::spawn(crate::ssh::kill_orphans);
        Core::open_in(dir)
    }

    /// Opens (and creates) the app state in `dir`. Used by tests with a temp dir.
    pub fn open_in(dir: PathBuf) -> Result<Arc<Core>> {
        let store = Store::open(&dir)?;
        Ok(Arc::new(Core {
            data_dir: dir,
            store,
            conns: Manager::default(),
            meta: Cache::default(),
            runner: Runner::default(),
            ai: Default::default(),
            ask_passwords: Default::default(),
        }))
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Closes all connections and SSH tunnels (call on quit).
    pub fn shutdown(&self) {
        let ids: Vec<String> = self.conns.pools.lock().unwrap().keys().cloned().collect();
        for id in &ids {
            self.runner.close_connection(id);
        }
        self.conns.close_all();
        crate::ssh::kill_all();
    }

    /// Drops pools, caches and sessions of a connection (deleted / reconfigured).
    fn forget_connection(&self, id: &str) {
        // a connect in flight (slow SSH host) must not install its pool after this
        self.conns.bump(id);
        self.ask_passwords.lock().unwrap().remove(id);
        self.runner.close_connection(id);
        self.conns.remove(id);
        self.conns.errors.lock().unwrap().remove(id);
        self.meta.invalidate(id, "");
    }

    /// The open pool of a connection; "save" connections connect on demand, "ask" ones use the
    /// session's password (or a blank one) and return PasswordRequired when that fails.
    pub(crate) fn pool(&self, id: &str) -> Result<Arc<Pool>> {
        if id.is_empty() {
            return Err(invalid("connId is required"));
        }
        if let Some(p) = self.conns.get(id) {
            // after the Mac slept, idle connections are most likely dead, and an SSH session
            // usually is too (its process may linger until ServerAlive gives up)
            let slept = p.sleep_gap();
            let stale_tunnel = p.has_tunnel() && slept > crate::conn::TUNNEL_SLEEP_LIMIT;
            if p.tunnel_alive() && !stale_tunnel {
                if slept > crate::conn::IDLE_SLEEP_LIMIT {
                    p.flush_idle();
                }
                return Ok(p);
            }
            // the SSH tunnel died (or slept too long): reopen it with the same credentials (also
            // for "ask" connections, whose password the pool holds)
            return match self.reopen(id, &p) {
                Ok(np) => Ok(np),
                Err(e) => {
                    if self.conns.get(id).is_some_and(|cur| cur.id == p.id) {
                        self.runner.close_connection(id);
                        self.conns.remove(id);
                        self.meta.invalidate(id, "");
                    }
                    self.conns.set_error(id, &e.message);
                    Err(e)
                }
            };
        }
        let generation = self.conns.generation(id);
        let cfg = self.store.connection(id)?;
        let lock = self.conns.lock_for(id);
        let _g = lock.lock().unwrap();
        if let Some(p) = self.conns.get(id) {
            return Ok(p);
        }
        self.connect_inner(cfg, None, generation)?;
        self.conns.get(id).ok_or_else(|| err(ErrorCode::NotConnected, "not connected"))
    }

    /// Runs an idempotent read on the connection's pool; when the connection turned out to be
    /// gone (sleep, network change, dead SSH tunnel), recovers the pool once and retries.
    pub(crate) fn with_pool<T>(&self, id: &str, f: impl Fn(&Arc<Pool>) -> Result<T>) -> Result<T> {
        let p = self.pool(id)?;
        match f(&p) {
            Err(e) if crate::conn::is_conn_lost(&e) => {
                let p2 = self.recover(id, &p)?;
                f(&p2)
            }
            r => r,
        }
    }

    /// After a lost connection: drops the idle connections and, when the server (or tunnel) is
    /// not reachable through the pool any more, reopens the pool with the same settings.
    pub(crate) fn recover(&self, id: &str, p: &Arc<Pool>) -> Result<Arc<Pool>> {
        p.flush_idle();
        let healthy = p.tunnel_alive() && p.get().map(|mut c| c.ping()).unwrap_or(false);
        if healthy {
            return Ok(p.clone());
        }
        self.reopen(id, p)
    }

    /// Replaces the pool `p` with a freshly opened one (same settings and credentials), unless
    /// another thread did that already.
    fn reopen(&self, id: &str, p: &Arc<Pool>) -> Result<Arc<Pool>> {
        let lock = self.conns.lock_for(id);
        let _g = lock.lock().unwrap();
        let generation = self.conns.generation(id);
        match self.conns.get(id) {
            Some(cur) if cur.id != p.id => return Ok(cur), // someone else reconnected meanwhile
            Some(_) => {}
            // disconnected / deleted meanwhile, or a reopen queued before ours failed
            None => return Err(err(ErrorCode::NotConnected, "not connected")),
        }
        let (ssh_pw, ssh_pp) = self.ssh_secrets(&p.cfg);
        let np = match Pool::open(p.cfg.clone(), p.password.clone(), ssh_pw, ssh_pp) {
            Ok(np) => np,
            Err(e) => {
                self.conns.set_error(id, &e.message);
                // drop the dead pool here, under the lock: callers queued behind this attempt
                // then fail fast instead of each retrying the whole (slow) open
                if self.conns.get(id).is_some_and(|cur| cur.id == p.id) {
                    self.runner.close_connection(id);
                    self.conns.remove(id);
                    self.conns.set_error(id, &e.message);
                    self.meta.invalidate(id, "");
                }
                return Err(e);
            }
        };
        self.runner.close_connection(id);
        self.conns.replace_if(id, np.clone(), generation)?;
        self.meta.invalidate(id, "");
        Ok(np)
    }

    fn ssh_secrets(&self, cfg: &ConnectionConfig) -> (Option<String>, Option<String>) {
        let pw = cfg.ssh.password.clone().or_else(|| {
            if cfg.id.is_empty() { None } else { self.store.secret(&cfg.id, st::SECRET_SSH_PASSWORD).ok().flatten() }
        });
        let pp = cfg.ssh.key_passphrase.clone().or_else(|| {
            if cfg.id.is_empty() { None } else { self.store.secret(&cfg.id, st::SECRET_SSH_PASSPHRASE).ok().flatten() }
        });
        (pw, pp)
    }

    /// Opens and installs the pool. `generation`: `conns.generation(id)` read before the config
    /// was loaded; when the connection is forgotten meanwhile, the new pool is not installed.
    fn connect_inner(&self, cfg: ConnectionConfig, password: Option<String>, generation: u64) -> Result<ConnectionStatus> {
        let id = cfg.id.clone();
        let ask = cfg.password_mode == PasswordMode::Ask;
        let pw = match &password {
            Some(p) => p.clone(),
            // "ask" without a password: the one that worked this session, else try a blank one
            // (servers without a password); an auth failure then asks for it
            None if ask => self.ask_passwords.lock().unwrap().get(&id).cloned().unwrap_or_default(),
            None => self.store.secret(&id, st::SECRET_PASSWORD)?.unwrap_or_default(),
        };
        let (ssh_pw, ssh_pp) = self.ssh_secrets(&cfg);
        self.conns.connecting.lock().unwrap().insert(id.clone());
        let res = Pool::open(cfg.clone(), pw.clone(), ssh_pw, ssh_pp);
        self.conns.connecting.lock().unwrap().remove(&id);
        let pool = match res {
            Ok(p) => p,
            Err(mut e) => {
                if password.is_none() && cfg.driver != Driver::Sqlite && e.code == ErrorCode::Db && crate::conn::is_auth_failure(&e.message) {
                    if ask {
                        self.ask_passwords.lock().unwrap().remove(&id);
                        e = err(ErrorCode::PasswordRequired, format!("connection {:?} needs a password", cfg.name));
                    } else if cfg.password_mode == PasswordMode::Save && !cfg.has_password {
                        e = err(
                            ErrorCode::PasswordRequired,
                            format!("the password of {:?} is not saved; enter it (it will be saved for next time)", cfg.name),
                        );
                    }
                }
                self.conns.set_error(&id, &e.message);
                return Err(e);
            }
        };
        if ask {
            self.ask_passwords.lock().unwrap().insert(id.clone(), pw.clone());
        }
        if cfg.password_mode == PasswordMode::Save {
            if let Some(p) = password.filter(|p| !p.is_empty()) {
                // entered at the prompt and known to work: keep it
                let _ = self.store.save_secret(&id, st::SECRET_PASSWORD, &p);
            }
        }
        let status = pool.status();
        if self.conns.replace_if(&id, pool, generation)?.is_some() {
            self.runner.close_connection(&id);
        }
        self.meta.invalidate(&id, "");
        Ok(status)
    }

    // -- projects ------------------------------------------------------------------------------

    /// All projects in display order (A-Z unless reordered by hand); creates "Default" when there is none.
    pub fn projects(&self) -> Result<Vec<Project>> {
        let mut list = self.store.projects()?;
        crate::order::sort_projects(&mut list, self.store.custom_project_order()?);
        Ok(list)
    }
    /// Creates (empty id) or renames a project.
    pub fn save_project(&self, p: Project) -> Result<Project> {
        self.store.save_project(p)
    }
    /// Deletes a project with its connections and saved queries.
    pub fn delete_project(&self, id: &str) -> Result<()> {
        let ids = self.store.delete_project(id)?;
        for cid in ids {
            self.forget_connection(&cid);
        }
        Ok(())
    }
    /// Stores a hand-picked project order; from then on projects keep it instead of A-Z.
    pub fn reorder_projects(&self, ids: &[String]) -> Result<()> {
        self.store.reorder_projects(ids)
    }
    /// Whether projects were reordered by hand; false = listed A-Z.
    pub fn custom_project_order(&self) -> Result<bool> {
        self.store.custom_project_order()
    }
    /// Back to the A-Z project order.
    pub fn reset_project_order(&self) -> Result<()> {
        self.store.reset_project_order()
    }

    // -- saved queries / UI state / settings ---------------------------------------------------

    pub fn saved_queries(&self, project_id: &str) -> Result<Vec<SavedQuery>> {
        self.store.saved_queries(project_id)
    }
    /// Creates (empty id) or updates.
    pub fn save_query(&self, q: SavedQuery) -> Result<SavedQuery> {
        self.store.save_query(q)
    }
    pub fn delete_saved_query(&self, id: &str) -> Result<()> {
        self.store.delete_saved_query(id)
    }
    /// Free-form key/value UI state (open tabs, column widths, filters, window size, ...).
    pub fn ui_state(&self, key: &str) -> Result<Option<String>> {
        self.store.ui_state(key)
    }
    pub fn set_ui_state(&self, key: &str, value: &str) -> Result<()> {
        self.store.set_ui_state(key, value)
    }
    /// User settings (defaults when none are stored yet).
    pub fn settings(&self) -> Settings {
        self.store
            .ui_state(Settings::KEY)
            .ok()
            .flatten()
            .and_then(|s| parse_settings(&s))
            .unwrap_or_default()
            .normalized()
    }
    pub fn save_settings(&self, s: &Settings) -> Result<()> {
        let raw = serde_json::to_string(s).map_err(|e| crate::util::internal(e.to_string()))?;
        self.store.set_ui_state(Settings::KEY, &raw)
    }

    // -- connections ---------------------------------------------------------------------------

    /// Connections of a project in display order (environment, then name, unless reordered by hand); "" = all.
    pub fn connections(&self, project_id: &str) -> Result<Vec<ConnectionConfig>> {
        let mut list = self.store.connections(project_id)?;
        if !project_id.is_empty() {
            let custom = self.store.projects()?.iter().any(|p| p.id == project_id && p.custom_order);
            crate::order::sort_connections(&mut list, custom);
        }
        Ok(list)
    }
    /// Connections per project id in one query; projects without any are left out.
    pub fn connection_counts(&self) -> Result<std::collections::HashMap<String, usize>> {
        self.store.connection_counts()
    }
    pub fn get_connection(&self, id: &str) -> Result<ConnectionConfig> {
        self.store.connection(id)
    }
    /// Creates (empty id) or updates; stores write-only secrets in secrets.json. Disconnects an
    /// open connection when connection-relevant fields changed.
    pub fn save_connection(&self, cfg: ConnectionConfig) -> Result<ConnectionConfig> {
        let id = cfg.id.clone();
        let old = if id.is_empty() { None } else { self.store.connection(&id).ok() };
        // a changed password must reach the open pool too (reopen reuses the pool's password)
        let password_changed = old.is_some()
            && cfg.password.as_ref().is_some_and(|new| self.store.secret(&id, st::SECRET_PASSWORD).ok().flatten().unwrap_or_default() != *new);
        let saved = self.store.save_connection(cfg)?;
        if let Some(old) = old {
            // only connection-relevant changes close an open connection
            let strip = |c: &ConnectionConfig| {
                let mut c = c.clone();
                c.name.clear();
                c.color = ConnColor::None;
                c.sort_order = 0;
                c.updated_at.clear();
                c.created_at.clear();
                c.project_id.clear();
                c.password = None;
                c.ssh.password = None;
                c.ssh.key_passphrase = None;
                c
            };
            if strip(&old) != strip(&saved) || saved.has_password != old.has_password || password_changed {
                self.forget_connection(&id);
            }
        }
        Ok(saved)
    }
    pub fn delete_connection(&self, id: &str) -> Result<()> {
        self.forget_connection(id);
        self.store.delete_connection(id)
    }
    pub fn duplicate_connection(&self, id: &str) -> Result<ConnectionConfig> {
        let src = self.store.connection(id)?;
        let mut cp = src.clone();
        cp.id.clear();
        cp.name = format!("{} copy", src.name);
        if src.has_password {
            cp.password = self.store.secret(id, st::SECRET_PASSWORD)?;
        }
        if src.ssh.has_password {
            cp.ssh.password = self.store.secret(id, st::SECRET_SSH_PASSWORD)?;
        }
        if src.ssh.has_key_passphrase {
            cp.ssh.key_passphrase = self.store.secret(id, st::SECRET_SSH_PASSPHRASE)?;
        }
        self.store.save_connection(cp)
    }
    /// Stores a hand-picked connection order (moving the connections into `project_id`), which that project keeps.
    pub fn reorder_connections(&self, project_id: &str, ids: &[String]) -> Result<()> {
        self.store.reorder_connections(project_id, ids)
    }
    /// Back to the default connection order (environment, then name) for one project.
    pub fn reset_connection_order(&self, project_id: &str) -> Result<()> {
        self.store.reset_connection_order(project_id)
    }
    /// Tests an (unsaved) config: opens a connection (and SSH tunnel), pings, closes.
    /// Uses `cfg.password` when set, else the stored password of `cfg.id`.
    pub fn test_connection(&self, cfg: &ConnectionConfig) -> Result<TestResult> {
        let mut cfg = cfg.clone();
        st::normalize(&mut cfg)?;
        let pw = match &cfg.password {
            Some(p) => p.clone(),
            None if !cfg.id.is_empty() => self.store.secret(&cfg.id, st::SECRET_PASSWORD)?.unwrap_or_default(),
            None => String::new(),
        };
        let (ssh_pw, ssh_pp) = self.ssh_secrets(&cfg);
        let start = std::time::Instant::now();
        let pool = Pool::open(cfg, pw, ssh_pw, ssh_pp)?;
        let ms = start.elapsed().as_millis() as i64;
        let v = pool.server_version.clone();
        pool.close();
        Ok(TestResult { message: format!("Connected to {v}"), server_version: v, latency_ms: ms })
    }
    /// Opens the connection (pool + SSH tunnel). `password`: for PasswordMode::Ask, or to retry
    /// after ErrorCode::PasswordRequired (it is saved when the mode is Save).
    pub fn connect(&self, id: &str, password: Option<String>) -> Result<ConnectionStatus> {
        let generation = self.conns.generation(id);
        let cfg = self.store.connection(id)?;
        let lock = self.conns.lock_for(id);
        let _g = lock.lock().unwrap();
        self.connect_inner(cfg, password, generation)
    }
    pub fn disconnect(&self, id: &str) -> Result<()> {
        // keeps the session's "ask" password: reconnecting later should not prompt again
        let pw = self.ask_passwords.lock().unwrap().get(id).cloned();
        self.forget_connection(id);
        if let Some(pw) = pw {
            self.ask_passwords.lock().unwrap().insert(id.to_string(), pw);
        }
        Ok(())
    }
    pub fn connection_status(&self, id: &str) -> ConnectionStatus {
        if let Some(p) = self.conns.get(id) {
            return p.status();
        }
        let read_only = self.store.connection(id).map(|c| c.read_only).unwrap_or(false);
        ConnectionStatus {
            conn_id: id.to_string(),
            connecting: self.conns.connecting.lock().unwrap().contains(id),
            read_only,
            error: self.conns.errors.lock().unwrap().get(id).cloned().unwrap_or_default(),
            ..Default::default()
        }
    }
    pub fn connection_statuses(&self) -> Vec<ConnectionStatus> {
        let cfgs = self.store.connections("").unwrap_or_default();
        cfgs.iter()
            .map(|c| match self.conns.get(&c.id) {
                Some(p) => p.status(),
                None => ConnectionStatus {
                    conn_id: c.id.clone(),
                    connecting: self.conns.connecting.lock().unwrap().contains(&c.id),
                    read_only: c.read_only,
                    error: self.conns.errors.lock().unwrap().get(&c.id).cloned().unwrap_or_default(),
                    ..Default::default()
                },
            })
            .collect()
    }
    /// Switches the current database (postgres reconnects, mysql changes the default schema).
    pub fn use_database(&self, id: &str, database: &str) -> Result<ConnectionStatus> {
        if database.is_empty() {
            return Err(invalid("database is required"));
        }
        let p = self.pool(id)?;
        if p.driver == Driver::Sqlite {
            return Err(invalid("SQLite has a single database per file"));
        }
        let mut cfg = p.cfg.clone();
        cfg.database = database.to_string();
        if cfg.driver == Driver::Postgres {
            cfg.default_schema.clear();
        }
        let (ssh_pw, ssh_pp) = self.ssh_secrets(&cfg);
        let generation = self.conns.generation(id);
        let np = Pool::open(cfg, p.password.clone(), ssh_pw, ssh_pp)?;
        let status = np.status();
        self.runner.close_connection(id);
        self.conns.replace_if(id, np, generation)?;
        self.meta.invalidate(id, "");
        Ok(status)
    }
    /// Parses a Laravel-style .env text (DB_CONNECTION, DB_HOST, ... or DATABASE_URL).
    pub fn parse_env(&self, text: &str) -> Result<EnvImportResult> {
        Ok(crate::envimport::parse(text, None))
    }
    /// Parses a connection URL (postgres://, mysql://, sqlite:, jdbc:...) or a key=value DSN.
    pub fn parse_connection_string(&self, text: &str) -> Result<EnvImportResult> {
        crate::envimport::parse_connection_string(text)
    }
    pub fn import_env_file(&self, path: &Path) -> Result<EnvImportResult> {
        crate::envimport::parse_file(path)
    }

    // -- schema / metadata ---------------------------------------------------------------------

    pub fn databases(&self, conn_id: &str) -> Result<Vec<String>> {
        self.with_pool(conn_id, |p| meta::databases(&mut *p.get()?))
    }
    pub fn schemas(&self, conn_id: &str) -> Result<Vec<SchemaInfo>> {
        self.with_pool(conn_id, |p| meta::schemas(&mut *p.get()?))
    }
    /// Cached per (connection, schema); `refresh` reloads.
    pub fn tables(&self, conn_id: &str, schema: &str, refresh: bool) -> Result<Vec<Table>> {
        self.with_pool(conn_id, |p| self.meta.tables(p, schema, refresh))
    }
    pub fn columns(&self, conn_id: &str, schema: &str, table: &str) -> Result<Vec<Column>> {
        self.with_pool(conn_id, |p| self.meta.columns(p, schema, table, false))
    }
    pub fn table_structure(&self, conn_id: &str, schema: &str, table: &str) -> Result<TableStructure> {
        self.with_pool(conn_id, |p| self.table_structure_on(p, schema, table))
    }
    fn table_structure_on(&self, p: &Arc<Pool>, schema: &str, table: &str) -> Result<TableStructure> {
        let sc = p.schema(schema);
        let mut t = self.meta.table(p, schema, table);
        if t.is_none() {
            t = self.meta.tables(p, schema, true)?.into_iter().find(|x| x.name == table);
        }
        let t = t.ok_or_else(|| err(ErrorCode::NotFound, format!("table {sc}.{table} not found")))?;
        let mut out = TableStructure { columns: self.meta.columns(p, schema, table, false)?, ..Default::default() };
        let mut c = p.get()?;
        if matches!(t.kind, TableKind::Table | TableKind::MaterializedView) {
            out.indexes = meta::indexes(&mut c, &sc, table).unwrap_or_default();
        }
        if t.kind == TableKind::Table {
            out.foreign_keys = meta::foreign_keys(&mut c, &sc, table).unwrap_or_default();
            out.referenced_by = meta::referenced_by(&mut c, &sc, table).unwrap_or_default();
        }
        out.triggers = meta::triggers(&mut c, &sc, table).unwrap_or_default();
        out.ddl = match meta::ddl(&mut c, &sc, table) {
            Ok(d) => d,
            Err(e) => format!("-- DDL not available: {e}"),
        };
        out.table = t;
        Ok(out)
    }
    pub fn ddl(&self, conn_id: &str, schema: &str, table: &str) -> Result<String> {
        self.with_pool(conn_id, |p| meta::ddl(&mut *p.get()?, &p.schema(schema), table))
    }
    /// Table + column names of a schema (cached; for search and SQL autocomplete).
    pub fn schema_index(&self, conn_id: &str, schema: &str, refresh: bool) -> Result<SchemaIndex> {
        self.with_pool(conn_id, |p| self.meta.index(p, schema, refresh))
    }
    /// Fuzzy search over connections, cached schema indexes of open connections (tables,
    /// `table column` queries) and saved queries of a project. Best first.
    pub fn search_objects(&self, project_id: &str, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let conns = self.store.connections(project_id)?;
        let mut indexes = vec![];
        for c in &conns {
            // only open connections: the palette never connects implicitly
            let Some(p) = self.conns.get(&c.id) else { continue };
            let mut cached = self.meta.cached(&c.id);
            if !cached.iter().any(|(s, _)| *s == p.default_schema) {
                if let Ok(e) = self.meta.load(&p, "", false) {
                    cached.push((p.default_schema.clone(), e));
                }
            }
            for (schema, e) in cached {
                indexes.push(meta::index_of(&c.id, &schema, &e));
            }
        }
        let saved = self.store.saved_queries(project_id).unwrap_or_default();
        Ok(meta::search(query, &conns, &indexes, &saved, limit))
    }
    pub fn preview_structure_changes(&self, change: &StructureChange) -> Result<Vec<String>> {
        self.with_pool(&change.conn_id, |p| self.structure_statements(p, change))
    }
    pub fn apply_structure_changes(&self, change: &StructureChange) -> Result<ApplyResult> {
        let p = self.pool(&change.conn_id)?;
        if p.read_only {
            return Err(err(ErrorCode::ReadOnly, format!("connection {:?} is read-only", p.cfg.name)));
        }
        let stmts = self.structure_statements(&p, change)?;
        let res = crate::changes::apply_structure(&p, stmts);
        self.meta.invalidate(&change.conn_id, &p.schema(&change.schema));
        res
    }

    fn structure_statements(&self, p: &Arc<Pool>, change: &StructureChange) -> Result<Vec<String>> {
        let cols = self.meta.columns(p, &change.schema, &change.table, true)?;
        let idx = if change.drop_indexes.is_empty() {
            vec![]
        } else {
            let mut c = p.get()?;
            meta::indexes(&mut c, &p.schema(&change.schema), &change.table)?
        };
        crate::changes::structure_statements(p, change, &cols, &idx)
    }

    // -- data ----------------------------------------------------------------------------------

    /// One page of a table (where / order by / column filters). `source` is set when the table
    /// has a primary key.
    pub fn fetch_page(&self, req: &PageRequest) -> Result<QueryResult> {
        self.with_pool(&req.conn_id, |p| {
            query::check_fragments(p, &[&req.where_clause, &req.order_by])?;
            let cols = self.meta.columns(p, &req.schema, &req.table, false)?;
            let t = self.meta.table(p, &req.schema, &req.table);
            query::fetch_page(p, req, &cols, t.as_ref())
        })
    }
    /// Exact COUNT(*) with the request's filters.
    pub fn count_rows(&self, req: &PageRequest) -> Result<i64> {
        self.with_pool(&req.conn_id, |p| {
            let cols = self.meta.columns(p, &req.schema, &req.table, false)?;
            query::count_rows(p, req, &cols)
        })
    }
    /// Full value of a truncated cell.
    pub fn cell_value(&self, req: &CellRequest) -> Result<Value> {
        self.with_pool(&req.conn_id, |p| {
            let cols = self.meta.columns(p, &req.schema, &req.table, false)?;
            query::cell_value(p, req, &cols)
        })
    }
    /// The SQL apply_changes would run (for the "Save changes" preview).
    pub fn preview_changes(&self, cs: &ChangeSet) -> Result<Vec<String>> {
        self.with_pool(&cs.conn_id, |p| {
            let cols = self.meta.columns(p, &cs.schema, &cs.table, false)?;
            crate::changes::preview(p, cs, &cols)
        })
    }
    /// Applies staged edits in one transaction. Rejected on read-only connections.
    pub fn apply_changes(&self, cs: &ChangeSet) -> Result<ApplyResult> {
        let p = self.pool(&cs.conn_id)?;
        if p.read_only {
            return Err(err(ErrorCode::ReadOnly, format!("connection {:?} is read-only", p.cfg.name)));
        }
        let cols = self.meta.columns(&p, &cs.schema, &cs.table, false)?;
        crate::changes::apply(&p, cs, &cols)
    }
    pub fn copy_as_sql(&self, req: &CopySqlRequest) -> Result<String> {
        self.with_pool(&req.conn_id, |p| {
            let cols = if self.meta.table(p, &req.schema, &req.table).is_some() {
                self.meta.columns(p, &req.schema, &req.table, false).unwrap_or_default()
            } else {
                vec![]
            };
            crate::changes::rows_as_sql(p, req, &cols)
        })
    }
    /// Streams the whole source to `req.path`.
    pub fn export(&self, req: &ExportRequest) -> Result<ExportResult> {
        let p = self.pool(&req.conn_id)?;
        let (cols, table) = match &req.page {
            Some(pg) => (self.meta.columns(&p, &pg.schema, &pg.table, false)?, self.meta.table(&p, &pg.schema, &pg.table)),
            None => (vec![], None),
        };
        crate::export::export(&p, req, &cols, table.as_ref())
    }
    /// Searches a term in all text-ish columns of the schema's tables. Cancel with
    /// cancel_query(search_id). `progress` is called from the calling thread.
    pub fn find_in_database(&self, req: &FindRequest, progress: &mut dyn FnMut(FindProgress)) -> Result<Vec<FindResult>> {
        let p = self.pool(&req.conn_id)?;
        let tables = self.meta.tables(&p, &req.schema, false)?;
        let mut cols = std::collections::HashMap::new();
        for t in &tables {
            if let Ok(c) = self.meta.columns(&p, &req.schema, &t.name, false) {
                cols.insert(t.name.clone(), c);
            }
        }
        query::find(&self.runner, &p, req, &tables, &cols, progress)
    }

    // -- console -------------------------------------------------------------------------------

    /// Runs one or more statements; one result per statement (stops at the first error, which
    /// is reported in that result's `error`). Records history. Rejects writes on read-only
    /// connections (ErrorCode::ReadOnly).
    pub fn run_query(&self, req: &QueryRequest) -> Result<Vec<QueryResult>> {
        let p = self.pool(&req.conn_id)?;
        let hist = |h: QueryHistory| {
            let _ = self.store.add_history(h);
        };
        let ctx = query::ConsoleCtx { runner: &self.runner, history: &hist };
        let out = query::run(&ctx, &p, req)?;
        // a connection that died while idle (sleep, network change): when the very first
        // statement failed on it and the script only reads, run it once more on a fresh one.
        // The server may have run the failed statement already, so this is only for scripts that
        // pass the read-only connection rules (no writes, locking reads, SET, CALL, BEGIN, …).
        let lost = out.len() == 1
            && !out[0].error.is_empty()
            && !out[0].error.starts_with("canceled")
            && crate::conn::is_conn_lost(&crate::Error::db(&out[0].error))
            && crate::sqltok::script_reads_only(p.driver, &req.sql);
        if lost {
            let p2 = self.recover(&req.conn_id, &p)?;
            if !req.session_id.is_empty() {
                self.runner.close_session(&req.session_id);
            }
            return query::run(&ctx, &p2, req);
        }
        Ok(out)
    }
    /// Cancels a running query / find by id. Returns whether something was cancelled.
    pub fn cancel_query(&self, query_id: &str) -> bool {
        self.runner.cancel(query_id)
    }
    /// Whether a console session holds a transaction, for a reopened tab; runs no query.
    pub fn session_in_transaction(&self, session_id: &str) -> bool {
        self.runner.in_transaction(session_id)
    }
    /// Releases a console session (SET/USE/BEGIN state). Rolls back an open transaction.
    pub fn close_session(&self, session_id: &str) {
        self.runner.close_session(session_id)
    }
    /// EXPLAIN (postgres: EXPLAIN (FORMAT TEXT), mysql: EXPLAIN FORMAT=TREE when available,
    /// sqlite: EXPLAIN QUERY PLAN) as a result set.
    pub fn explain(&self, req: &QueryRequest) -> Result<QueryResult> {
        let p = self.pool(&req.conn_id)?;
        query::explain(&self.runner, &p, req)
    }
    pub fn history(&self, conn_id: &str, search: &str, limit: usize) -> Result<Vec<QueryHistory>> {
        self.store.history(conn_id, search, limit)
    }
    pub fn clear_history(&self, conn_id: &str) -> Result<()> {
        self.store.clear_history(conn_id)
    }
    /// The driver of a saved connection (cheap, from the store).
    pub fn driver_of(&self, conn_id: &str) -> Result<Driver> {
        self.store.driver_of(conn_id)
    }

    // -- AI ------------------------------------------------------------------------------------

    /// Installed/reachable AI providers with their models (cheap after the first call: cached;
    /// `refresh` re-detects).
    pub fn ai_providers(&self, refresh: bool) -> Vec<AiProviderInfo> {
        self.ai_providers_impl(&self.settings(), refresh)
    }
    /// Like `ai_providers`, with the Claude paths from `settings` (not yet saved ones included).
    pub fn ai_providers_with(&self, settings: &Settings, refresh: bool) -> Vec<AiProviderInfo> {
        self.ai_providers_impl(settings, refresh)
    }
    /// Runs an AI task. Builds the schema context itself (picks relevant tables, FKs, pinned
    /// tables), streams progress through `on_event` (called on the calling thread). Cancel with
    /// cancel_ai(request_id) -> ErrorCode::Canceled.
    pub fn ai_run(&self, req: &AiRequest, on_event: &mut dyn FnMut(AiEvent)) -> Result<AiAnswer> {
        self.ai_run_impl(req, on_event)
    }
    pub fn cancel_ai(&self, request_id: &str) -> bool {
        self.cancel_ai_impl(request_id)
    }
    /// Inline ghost-text completion. Ollama support was removed: always None.
    pub fn ai_inline_complete(&self, conn_id: &str, schema: &str, before: &str, after: &str) -> Result<Option<String>> {
        // Ollama ghost text was removed; kept for API compatibility
        let _ = (conn_id, schema, before, after);
        Ok(None)
    }
}

/// Parses stored settings. A field with an unexpected type falls back to its default instead of
/// resetting every setting.
fn parse_settings(raw: &str) -> Option<Settings> {
    if let Ok(s) = serde_json::from_str::<Settings>(raw) {
        return Some(s);
    }
    let serde_json::Value::Object(stored) = serde_json::from_str::<serde_json::Value>(raw).ok()? else { return None };
    let serde_json::Value::Object(mut merged) = serde_json::to_value(Settings::default()).ok()? else { return None };
    for (k, v) in stored {
        let mut trial = merged.clone();
        trial.insert(k.clone(), v.clone());
        if serde_json::from_value::<Settings>(serde_json::Value::Object(trial)).is_ok() {
            merged.insert(k, v);
        }
    }
    serde_json::from_value(serde_json::Value::Object(merged)).ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn settings_survive_a_bad_field() {
        let s = super::parse_settings(r#"{"theme":"light","pageSize":"lots","aiModel":"opus"}"#).unwrap();
        assert_eq!((s.theme.as_str(), s.page_size, s.ai_model.as_str()), ("light", 500, "opus"));
    }

    #[test]
    fn settings_saved_before_the_claude_paths_still_load() {
        let raw = r#"{"theme":"light","zoom":1.2,"density":"compact","pageSize":250,"nullStyle":"NULL","dateStyle":"iso","aiEnabled":true,
            "aiModel":"sonnet","aiProvider":"claude","aiNameProvider":"claude","aiNameModel":"haiku","aiEffort":""}"#;
        let s = super::parse_settings(raw).unwrap();
        assert_eq!((s.page_size, s.ai_model.as_str()), (250, "sonnet"));
        assert_eq!((s.claude_path.as_str(), s.claude_config_dir.as_str()), ("", ""));
        // a bad value for a new field only resets that field
        let s = super::parse_settings(r#"{"pageSize":1000,"claudePath":42,"claudeConfigDir":"~/c"}"#).unwrap();
        assert_eq!((s.page_size, s.claude_path.as_str(), s.claude_config_dir.as_str()), (1000, "", "~/c"));
    }
}
