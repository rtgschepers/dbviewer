//! Connection pools (one per open connection, lazily grown up to MAX_CONNS), their SSH
//! tunnels, and read-only enforcement helpers.
use crate::driver::{self, CancelHandle, Conn};
use crate::error::{ErrorCode, Result};
use crate::model::*;
use crate::ssh::{self, Tunnel};
use crate::util::err;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_CONNS: usize = 16;
/// Idle connections older than this are pinged before reuse.
const PING_AFTER: Duration = Duration::from_secs(60);
/// The system slept longer than this since the pool was last used: drop idle connections.
pub(crate) const IDLE_SLEEP_LIMIT: Duration = Duration::from_secs(10);
/// ... and reopen the SSH tunnel (ServerAlive gives up after 45 s; the server side sooner).
pub(crate) const TUNNEL_SLEEP_LIMIT: Duration = Duration::from_secs(45);

static POOL_SEQ: AtomicU64 = AtomicU64::new(1);

struct PoolState {
    idle: Vec<(Conn, Instant)>,
    open: usize,
}

pub(crate) struct Pool {
    /// Effective config (database may differ from the saved one after use_database).
    pub cfg: ConnectionConfig,
    pub driver: Driver,
    pub password: String,
    pub read_only: bool,
    pub server_version: String,
    pub database: String,
    pub default_schema: String,
    /// Unique per pool instance (sessions detect a replaced pool).
    pub id: u64,
    state: Mutex<PoolState>,
    cv: Condvar,
    tunnel: Option<Tunnel>,
    closed: AtomicBool,
    /// Monotonic + wall clock of the last use. `Instant` stops while the Mac sleeps, the wall
    /// clock does not: the difference is the time spent asleep.
    last_use: Mutex<(Instant, std::time::SystemTime)>,
}

impl Pool {
    /// Opens the tunnel (if any) and a first connection.
    pub fn open(cfg: ConnectionConfig, password: String, ssh_password: Option<String>, ssh_passphrase: Option<String>) -> Result<Arc<Pool>> {
        let tunnel = if cfg.ssh.enabled && cfg.driver != Driver::Sqlite {
            Some(ssh::open(&cfg, ssh_password.as_deref(), ssh_passphrase.as_deref())?)
        } else {
            None
        };
        let read_only = cfg.read_only;
        let mut tunnel = tunnel;
        let mut c = match driver::connect(&cfg, &password, read_only, tunnel.as_ref().map(|t| t.port)) {
            Ok(c) => c,
            Err(mut e) => {
                let mut recovered = None;
                if let Some(t) = &tunnel {
                    // the tunnel is up but the database behind it did not answer: say so
                    std::thread::sleep(Duration::from_millis(150));
                    if let Some(line) = t.last_error().filter(|l| l.contains("open failed") || l.contains("connect failed")) {
                        // a local database that listens on only one of 127.0.0.1 / ::1
                        if let Some(alt) = loopback_alternative(&cfg) {
                            let mut alt_cfg = cfg.clone();
                            alt_cfg.host = alt.into();
                            if let Ok(t2) = ssh::open(&alt_cfg, ssh_password.as_deref(), ssh_passphrase.as_deref()) {
                                if let Ok(c2) = driver::connect(&cfg, &password, read_only, Some(t2.port)) {
                                    recovered = Some((c2, t2));
                                }
                            }
                        }
                        if recovered.is_none() {
                            e = err(
                                ErrorCode::Ssh,
                                format!("The database at {} is not reachable from SSH host {} ({line})", ssh::remote_target(&cfg), t.host),
                            );
                        }
                    }
                }
                match recovered {
                    Some((c2, t2)) => {
                        tunnel = Some(t2);
                        c2
                    }
                    None => return Err(e),
                }
            }
        };
        let (server_version, database, default_schema) = match cfg.driver {
            Driver::Postgres => (
                driver::postgres::server_version(&mut c).unwrap_or_default(),
                driver::postgres::current_database(&mut c).unwrap_or_default(),
                driver::postgres::default_schema(&mut c).unwrap_or_else(|_| "public".into()),
            ),
            Driver::Mysql => {
                let db = driver::mysql::current_database(&mut c).unwrap_or_default();
                (driver::mysql::server_version(&mut c).unwrap_or_default(), db.clone(), db)
            }
            Driver::Sqlite => (driver::sqlite::server_version(&mut c).unwrap_or_default(), "main".into(), "main".into()),
        };
        Ok(Arc::new(Pool {
            driver: cfg.driver,
            cfg,
            password,
            read_only,
            server_version,
            database,
            default_schema,
            id: POOL_SEQ.fetch_add(1, Ordering::Relaxed),
            state: Mutex::new(PoolState { idle: vec![(c, Instant::now())], open: 1 }),
            cv: Condvar::new(),
            tunnel,
            closed: AtomicBool::new(false),
            last_use: Mutex::new((Instant::now(), std::time::SystemTime::now())),
        }))
    }

    /// Resolves "" to the default schema.
    pub fn schema(&self, s: &str) -> String {
        if s.is_empty() { self.default_schema.clone() } else { s.to_string() }
    }

    /// Drops idle connections (after a lost connection they are most likely all dead).
    pub fn flush_idle(&self) {
        let mut st = self.state.lock().unwrap();
        let n = st.idle.len();
        st.idle.clear();
        st.open = st.open.saturating_sub(n);
        self.cv.notify_all();
    }

    /// Time the system spent asleep since the previous call (marks the pool as used now).
    pub fn sleep_gap(&self) -> Duration {
        let mut lu = self.last_use.lock().unwrap();
        let (mono, wall) = *lu;
        let now = (Instant::now(), std::time::SystemTime::now());
        *lu = now;
        let wall_gap = now.1.duration_since(wall).unwrap_or_default();
        wall_gap.saturating_sub(now.0.duration_since(mono))
    }

    pub fn has_tunnel(&self) -> bool {
        self.tunnel.is_some()
    }

    pub fn tunnel_alive(&self) -> bool {
        self.tunnel.as_ref().is_none_or(|t| t.alive())
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let mut st = self.state.lock().unwrap();
        let n = st.idle.len();
        st.idle.clear();
        st.open = st.open.saturating_sub(n);
        self.cv.notify_all();
    }

    pub fn status(&self) -> ConnectionStatus {
        ConnectionStatus {
            conn_id: self.cfg.id.clone(),
            connected: true,
            connecting: false,
            server_version: self.server_version.clone(),
            database: self.database.clone(),
            default_schema: self.default_schema.clone(),
            read_only: self.read_only,
            error: String::new(),
        }
    }

    fn connect_one(&self) -> Result<Conn> {
        driver::connect(&self.cfg, &self.password, self.read_only, self.tunnel.as_ref().map(|t| t.port))
    }

    /// A connection from the pool (waits up to 15 s when all are busy).
    pub fn get(self: &Arc<Self>) -> Result<PooledConn> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut st = self.state.lock().unwrap();
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return Err(err(ErrorCode::NotConnected, format!("connection {:?} is closed", self.cfg.name)));
            }
            if !self.tunnel_alive() {
                let why = self.tunnel.as_ref().and_then(|t| t.last_error()).map(|l| format!(" ({l})")).unwrap_or_default();
                return Err(err(ErrorCode::Ssh, format!("SSH tunnel lost{why}")));
            }
            if let Some((mut c, since)) = st.idle.pop() {
                if since.elapsed() > PING_AFTER {
                    drop(st);
                    let ok = c.ping();
                    st = self.state.lock().unwrap();
                    if !ok {
                        st.open = st.open.saturating_sub(1);
                        continue;
                    }
                }
                return Ok(PooledConn { pool: self.clone(), conn: Some(c), discard: false });
            }
            if st.open < MAX_CONNS {
                st.open += 1;
                drop(st);
                return match self.connect_one() {
                    Ok(c) => Ok(PooledConn { pool: self.clone(), conn: Some(c), discard: false }),
                    Err(e) => {
                        let mut st = self.state.lock().unwrap();
                        st.open = st.open.saturating_sub(1);
                        self.cv.notify_one();
                        Err(e)
                    }
                };
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(err(
                    ErrorCode::Db,
                    "all connections of this connection are busy; close some console tabs or wait for running queries",
                ));
            }
            st = self.cv.wait_timeout(st, deadline - now).unwrap().0;
        }
    }

    /// Opens a fresh connection outside the pool limits (cancellation).
    pub fn side_conn(&self) -> Result<Conn> {
        self.connect_one()
    }
}

/// For a database on the SSH host's loopback: the other loopback address to try.
fn loopback_alternative(cfg: &ConnectionConfig) -> Option<&'static str> {
    if !cfg.socket.is_empty() {
        return None;
    }
    match cfg.host.trim().trim_matches(['[', ']']).to_lowercase().as_str() {
        "" | "127.0.0.1" | "localhost" => Some("::1"),
        "::1" => Some("127.0.0.1"),
        _ => None,
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// A checked-out connection; returns to the pool on drop unless discarded.
pub(crate) struct PooledConn {
    pub pool: Arc<Pool>,
    conn: Option<Conn>,
    discard: bool,
}

impl PooledConn {
    /// Do not return this connection to the pool (session state changed / broken).
    pub fn discard(&mut self) {
        self.discard = true;
    }
    pub fn cancel_handle(&self) -> Option<CancelHandle> {
        self.conn.as_ref().and_then(|c| c.cancel_handle())
    }
}

impl std::ops::Deref for PooledConn {
    type Target = Conn;
    fn deref(&self) -> &Conn {
        self.conn.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for PooledConn {
    fn deref_mut(&mut self) -> &mut Conn {
        self.conn.as_mut().unwrap()
    }
}

impl Drop for PooledConn {
    fn drop(&mut self) {
        let Some(c) = self.conn.take() else { return };
        let mut st = self.pool.state.lock().unwrap();
        if self.discard || self.pool.closed.load(Ordering::SeqCst) || c.is_broken() {
            st.open = st.open.saturating_sub(1);
            drop(st);
            drop(c);
        } else {
            st.idle.push((c, Instant::now()));
        }
        self.pool.cv.notify_one();
    }
}

/// Runs `f` on `c`. On read-only connections, or when `force_ro_tx` is set, `f` runs inside a
/// read-only transaction that is always rolled back, so nothing it runs can write or outlive
/// the call. SQLite: read-only connections open the file read-only; a forced read on a writable
/// file switches the connection to PRAGMA query_only for the duration.
pub(crate) fn with_read<T>(c: &mut PooledConn, force_ro_tx: bool, f: impl FnOnce(&mut Conn) -> Result<T>) -> Result<T> {
    let read_only = c.pool.read_only;
    if !force_ro_tx && !read_only {
        return f(c);
    }
    match c.driver() {
        Driver::Sqlite if !read_only => {
            c.batch("PRAGMA query_only = 1")?;
            if let Err(e) = c.batch("BEGIN") {
                let _ = c.batch("PRAGMA query_only = 0");
                return Err(e);
            }
            let r = f(c);
            let _ = c.batch("ROLLBACK");
            if c.batch("PRAGMA query_only = 0").is_err() {
                c.discard();
            }
            r
        }
        d => {
            c.batch(begin_read_only(d))?;
            let r = f(c);
            if c.batch("ROLLBACK").is_err() {
                c.discard();
            }
            r
        }
    }
}

pub(crate) fn begin_read_only(d: Driver) -> &'static str {
    match d {
        Driver::Postgres => "BEGIN READ ONLY",
        Driver::Mysql => "START TRANSACTION READ ONLY",
        Driver::Sqlite => "BEGIN",
    }
}

/// The error means the connection (or the SSH tunnel under it) is gone: worth one retry with a
/// fresh connection for idempotent reads.
pub(crate) fn is_conn_lost(e: &crate::error::Error) -> bool {
    if !matches!(e.code, ErrorCode::Db | ErrorCode::Ssh | ErrorCode::NotConnected | ErrorCode::Internal) {
        return false;
    }
    let m = e.message.to_lowercase();
    [
        "connection to the server was lost",
        "connection to the server was reset",
        "server closed the connection",
        "server has gone away",
        "lost connection to mysql server",
        "ssh tunnel lost",
        "connection closed",
        "connection is closed",
        "broken pipe",
        "connection reset",
        "connection refused",
        "not connected",
        "terminating connection",
        "unexpected packet",
        "packet out of sync",
        "is closed",
    ]
    .iter()
    .any(|n| m.contains(n))
}

/// Database login rejected for its credentials.
pub(crate) fn is_auth_failure(msg: &str) -> bool {
    [
        "1045",
        "Access denied for user",
        "28P01",
        "28000",
        "password authentication failed",
        "no password supplied",
        "failed SASL auth",
        "password missing",
        "invalid password",
    ]
    .iter()
    .any(|s| msg.contains(s))
}

/// Open pools and last connect errors by connection id.
#[derive(Default)]
pub(crate) struct Manager {
    pub pools: Mutex<HashMap<String, Arc<Pool>>>,
    pub errors: Mutex<HashMap<String, String>>,
    pub connecting: Mutex<std::collections::HashSet<String>>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Bumped when a connection is forgotten (disconnect, delete, reconfigure): a connect that
    /// started before must not install its pool afterwards.
    gens: Mutex<HashMap<String, u64>>,
}

impl Manager {
    pub fn get(&self, id: &str) -> Option<Arc<Pool>> {
        self.pools.lock().unwrap().get(id).cloned()
    }

    /// Serializes connects of one connection (sidebar + grid must not open two pools).
    pub fn lock_for(&self, id: &str) -> Arc<Mutex<()>> {
        self.locks.lock().unwrap().entry(id.to_string()).or_default().clone()
    }

    /// Installs a pool; returns the replaced one (closed).
    pub fn replace(&self, id: &str, p: Arc<Pool>) -> Option<Arc<Pool>> {
        self.errors.lock().unwrap().remove(id);
        let old = self.pools.lock().unwrap().insert(id.to_string(), p);
        if let Some(o) = &old {
            o.close();
        }
        old
    }

    pub fn generation(&self, id: &str) -> u64 {
        self.gens.lock().unwrap().get(id).copied().unwrap_or(0)
    }

    /// Marks every connect of `id` that is in flight as stale (see `replace_if`).
    pub fn bump(&self, id: &str) {
        *self.gens.lock().unwrap().entry(id.to_string()).or_default() += 1;
    }

    /// Installs a pool unless the connection was forgotten since `generation` was read; then
    /// the new pool is closed and NotConnected returned.
    pub fn replace_if(&self, id: &str, p: Arc<Pool>, generation: u64) -> Result<Option<Arc<Pool>>> {
        let gens = self.gens.lock().unwrap();
        if gens.get(id).copied().unwrap_or(0) != generation {
            drop(gens);
            p.close();
            return Err(err(ErrorCode::NotConnected, "the connection was closed or changed while it was opening"));
        }
        // still holding `gens`: a concurrent forget waits and then removes this pool
        Ok(self.replace(id, p))
    }

    pub fn remove(&self, id: &str) -> Option<Arc<Pool>> {
        let old = self.pools.lock().unwrap().remove(id);
        if let Some(o) = &old {
            o.close();
        }
        old
    }

    pub fn set_error(&self, id: &str, e: &str) {
        self.errors.lock().unwrap().insert(id.to_string(), e.to_string());
    }

    pub fn close_all(&self) {
        let pools: Vec<Arc<Pool>> = self.pools.lock().unwrap().drain().map(|(_, p)| p).collect();
        for p in pools {
            p.close();
        }
    }
}
