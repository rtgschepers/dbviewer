//! SSH tunnels through the system `ssh` binary (agent, ~/.ssh/config, ProxyJump and known_hosts
//! all work as in a terminal). A tunnel is a local port forward to the database endpoint as seen
//! from the SSH host.
//!
//! - ssh runs under a tiny `/bin/sh` babysitter that kills it when the app process is gone, so a
//!   crashed or force-quit app leaves no tunnels behind; Drop / shutdown kill the process group.
//! - Readiness is read from ssh's own `-v` output ("Local forwarding listening on …"), so the
//!   database normally never sees probe connections. Only for an ssh build that logs no
//!   listener, a TCP probe through the tunnel is tried after 12 s.
//! - Options from ~/.ssh/config that would break a plain `-N -L` tunnel (ControlMaster,
//!   RemoteCommand, RequestTTY, ForkAfterAuthentication, LocalCommand) are overridden.
//! - `StrictHostKeyChecking=accept-new` is passed too (there is no terminal to confirm an
//!   unknown host key), which overrides a stricter setting in ~/.ssh/config: unknown hosts are
//!   added to known_hosts, changed keys are still rejected.
//! - A port taken between picking and binding (race) is retried with another port.
use crate::error::{ErrorCode, Result};
use crate::model::{ConnectionConfig, Driver};
use crate::util::{err, expand_home};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Process groups of running tunnels (killed on shutdown even while a pool is still referenced).
static TUNNEL_PGIDS: std::sync::LazyLock<Mutex<std::collections::HashSet<u32>>> = std::sync::LazyLock::new(Default::default);

fn kill_group(pgid: u32, signal: &str) {
    let _ = Command::new("/bin/kill").args([signal, "--", &format!("-{pgid}")]).stderr(Stdio::null()).status();
}

/// Kills every SSH tunnel process (app shutdown).
pub(crate) fn kill_all() {
    let pgids: Vec<u32> = TUNNEL_PGIDS.lock().unwrap().drain().collect();
    for pgid in pgids {
        kill_group(pgid, "-TERM");
    }
}

pub(crate) struct Tunnel {
    child: Mutex<Child>,
    pub port: u16,
    pub host: String,
    askpass: Option<std::path::PathBuf>,
    /// Last non-debug stderr lines of ssh (channel errors, disconnect reasons).
    tail: Arc<Mutex<VecDeque<String>>>,
}

impl Tunnel {
    /// Whether the ssh process is still running.
    pub fn alive(&self) -> bool {
        matches!(self.child.lock().unwrap().try_wait(), Ok(None))
    }

    /// The most recent problem ssh reported ("channel 2: open failed: connect failed: …").
    pub fn last_error(&self) -> Option<String> {
        self.tail.lock().unwrap().back().cloned()
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let mut c = self.child.lock().unwrap();
        let pgid = c.id();
        TUNNEL_PGIDS.lock().unwrap().remove(&pgid);
        kill_group(pgid, "-TERM");
        let deadline = Instant::now() + Duration::from_millis(500);
        while matches!(c.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if matches!(c.try_wait(), Ok(None)) {
            kill_group(pgid, "-KILL");
            let _ = c.wait();
        }
        if let Some(p) = &self.askpass {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn free_port() -> Result<u16> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

fn ssh_binary() -> String {
    for p in ["/usr/bin/ssh", "/opt/homebrew/bin/ssh", "/usr/local/bin/ssh"] {
        if std::path::Path::new(p).exists() {
            return p.to_string();
        }
    }
    "ssh".to_string()
}

/// SSH_AUTH_SOCK for the agent. Apps started from Finder inherit launchd's agent socket; when the
/// variable is missing, or points at a socket that no longer exists (an old terminal session's
/// forwarded agent, a restarted agent), ask launchd. A working value is never replaced.
fn agent_socket() -> Option<String> {
    let usable = |s: &str| !s.is_empty() && std::path::Path::new(s).exists();
    if let Ok(s) = std::env::var("SSH_AUTH_SOCK") {
        if usable(&s) {
            return None;
        }
    }
    let out = Command::new("/bin/launchctl").args(["getenv", "SSH_AUTH_SOCK"]).stderr(Stdio::null()).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    usable(&s).then_some(s)
}

/// Marker options that only dbviewer's tunnels use (to recognise orphans).
const MARKER: [&str; 3] = ["ControlPath=none", "PermitLocalCommand=no", "LogLevel=DEBUG1"];

/// Kills ssh tunnels left behind by an earlier dbviewer process that died without cleaning up
/// (its babysitter gone too, so the ssh process was re-parented to launchd). Only processes of
/// this user whose command line carries all of dbviewer's tunnel options are touched.
pub(crate) fn kill_orphans() {
    let Ok(out) = Command::new("/bin/ps").args(["-x", "-o", "pid=,ppid=,command="]).stderr(Stdio::null()).output() else { return };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (it.next().and_then(|p| p.parse::<u32>().ok()), it.next()) else { continue };
        let cmd: Vec<&str> = it.collect();
        let is_ssh = cmd.first().is_some_and(|c| c.ends_with("/ssh") || *c == "ssh");
        if ppid != "1" || !is_ssh || !cmd.contains(&"-N") || !cmd.contains(&"-L") || !MARKER.iter().all(|m| cmd.contains(m)) {
            continue;
        }
        let _ = Command::new("/bin/kill").args(["-TERM", &pid.to_string()]).stderr(Stdio::null()).status();
    }
}

/// "host:2222" typed into the SSH host field (IPv6 literals excluded): host and port.
fn split_host_port(host: &str) -> (String, Option<u16>) {
    let h = host.trim();
    if let Some((a, b)) = h.rsplit_once(':') {
        if !a.contains(':') && !a.is_empty() {
            if let Ok(p) = b.parse::<u16>() {
                return (a.to_string(), Some(p));
            }
        }
    }
    (h.trim_matches(['[', ']']).to_string(), None)
}

/// The forward target ("host:port" or a remote socket path) for a config.
pub(crate) fn remote_target(cfg: &ConnectionConfig) -> String {
    if !cfg.socket.is_empty() {
        return match cfg.driver {
            // postgres: socket directory
            Driver::Postgres => {
                let port = if cfg.port == 0 { 5432 } else { cfg.port };
                format!("{}/.s.PGSQL.{port}", cfg.socket.trim_end_matches('/'))
            }
            _ => cfg.socket.clone(),
        };
    }
    let host = if cfg.host.is_empty() { "127.0.0.1".to_string() } else { cfg.host.trim_matches(['[', ']']).to_string() };
    let port = if cfg.port == 0 { cfg.driver.default_port() } else { cfg.port };
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

/// Turns ssh's stderr into a short message that says what failed.
pub(crate) fn explain_failure(host: &str, stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("debug") && !l.starts_with("Warning: Permanently added") && !l.starts_with("Transferred:"))
        .collect();
    let find = |needles: &[&str]| lines.iter().find(|l| needles.iter().any(|n| l.to_lowercase().contains(&n.to_lowercase()))).copied();
    let detail = |l: Option<&str>| l.map(|s| format!(" ({s})")).unwrap_or_default();
    if let Some(l) = find(&["REMOTE HOST IDENTIFICATION HAS CHANGED", "Host key verification failed", "host key for", "Offending"]) {
        return format!(
            "SSH host key of {host} changed or cannot be verified: if the server was reinstalled, remove its old entry from ~/.ssh/known_hosts (ssh-keygen -R {host}){}",
            detail(Some(l))
        );
    }
    if find(&["Could not resolve hostname", "nodename nor servname", "Name or service not known"]).is_some() {
        return format!("SSH host {host} not found. Check the host name, or the Host entry in ~/.ssh/config.");
    }
    if let Some(l) = find(&["Connection refused", "Operation timed out", "Connection timed out", "No route to host", "Network is unreachable", "Connection closed by", "Connection reset", "kex_exchange_identification"]) {
        return format!("SSH host {host} is unreachable{}", detail(Some(l)));
    }
    if let Some(l) = find(&["Too many authentication failures"]) {
        return format!("SSH login to {host} failed: too many keys were offered; set a key file in the connection or IdentitiesOnly in ~/.ssh/config{}", detail(Some(l)));
    }
    if let Some(l) = find(&["Permission denied", "Authentication failed", "no more authentication methods"]) {
        let agent = if lines.iter().any(|l| l.contains("agent")) { "" } else { " Is your key loaded in ssh-agent (ssh-add)?" };
        return format!("SSH authentication to {host} failed{}.{agent} Check the SSH user and key / password.", detail(Some(l)));
    }
    if let Some(l) = find(&["Load key", "no such identity", "invalid format", "bad permissions", "UNPROTECTED PRIVATE KEY", "incorrect passphrase"]) {
        return format!("SSH key problem{}", detail(Some(l)));
    }
    if let Some(l) = find(&["Address already in use", "cannot listen to port", "Could not request local forwarding"]) {
        return format!("SSH could not open the local tunnel port{}", detail(Some(l)));
    }
    if let Some(l) = find(&["Bad configuration option", "bad configuration", "Unsupported option", "terminating,"]) {
        return format!("SSH configuration error{}", detail(Some(l)));
    }
    match lines.last() {
        Some(l) => format!("SSH tunnel to {host} failed: {l}"),
        None => format!("SSH tunnel to {host} failed"),
    }
}

fn is_port_race(stderr: &str) -> bool {
    stderr.contains("Address already in use") || stderr.contains("cannot listen to port") || stderr.contains("Could not request local forwarding")
}

/// What to do after a failed attempt.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Retry {
    No,
    /// Our local port was taken between picking and binding: try another port.
    Race,
    /// A forward from ~/.ssh/config failed (its port is busy), ours did not: try again without
    /// ExitOnForwardFailure.
    Lenient,
}

fn retry_kind(stderr: &str, our_port: u16) -> Retry {
    if !is_port_race(stderr) && !stderr.contains("port forwarding failed") {
        return Retry::No;
    }
    let ours = [format!("]:{our_port}:"), format!("port: {our_port}"), format!(":{our_port}: Address already in use")];
    if stderr.lines().any(|l| (l.contains("Address already in use") || l.contains("cannot listen to port")) && ours.iter().any(|o| l.contains(o.as_str()))) {
        Retry::Race
    } else if stderr.lines().any(|l| l.contains("Address already in use") || l.contains("cannot listen to port") || l.contains("port forwarding failed")) {
        Retry::Lenient
    } else {
        Retry::Race
    }
}

/// Opens a tunnel for `cfg` (ssh.enabled). `password` / `passphrase` are the stored SSH secrets.
pub(crate) fn open(cfg: &ConnectionConfig, password: Option<&str>, passphrase: Option<&str>) -> Result<Tunnel> {
    let mut last = None;
    let mut strict = true;
    for _ in 0..4 {
        match open_once(cfg, password, passphrase, strict) {
            Ok(t) => return Ok(t),
            Err((e, retry)) => {
                match retry {
                    Retry::No => return Err(e),
                    Retry::Race => {}
                    Retry::Lenient if strict => strict = false,
                    Retry::Lenient => return Err(e),
                }
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| err(ErrorCode::Ssh, "SSH tunnel failed")))
}

/// The ssh argument list (without the babysitter).
#[cfg(test)]
fn ssh_args(cfg: &ConnectionConfig, port: u16, use_secret: bool) -> Vec<String> {
    ssh_args_with(cfg, port, use_secret, true)
}

/// `strict_forwards`: ExitOnForwardFailure=yes. Turned off when a LocalForward / RemoteForward
/// from ~/.ssh/config fails (port in use) while our own forward is fine.
fn ssh_args_with(cfg: &ConnectionConfig, port: u16, use_secret: bool, strict_forwards: bool) -> Vec<String> {
    let ssh = &cfg.ssh;
    let (host, typed_port) = split_host_port(&ssh.host);
    let mut a: Vec<String> = vec!["-N".into(), "-T".into(), "-v".into()];
    for o in [
        if strict_forwards { "ExitOnForwardFailure=yes" } else { "ExitOnForwardFailure=no" },
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
        "ConnectTimeout=15",
        "StrictHostKeyChecking=accept-new",
        "ControlMaster=no",
        "ControlPath=none",
        "RemoteCommand=none",
        "RequestTTY=no",
        "ForkAfterAuthentication=no",
        "PermitLocalCommand=no",
        "LogLevel=DEBUG1",
    ] {
        a.push("-o".into());
        a.push(o.into());
    }
    if let Ok(kh) = std::env::var("DBVIEWER_SSH_KNOWN_HOSTS") {
        // tests: never touch the user's ~/.ssh/known_hosts
        a.push("-o".into());
        a.push(format!("UserKnownHostsFile={kh}"));
    }
    a.push("-L".into());
    a.push(format!("127.0.0.1:{port}:{}", remote_target(cfg)));
    // a port typed after the host wins; 22 is the form's default, so an alias's Port from
    // ~/.ssh/config is not overridden by it
    if let Some(p) = typed_port.or(if ssh.port != 0 && ssh.port != 22 { Some(ssh.port) } else { None }) {
        a.push("-p".into());
        a.push(p.to_string());
    }
    if !ssh.user.trim().is_empty() {
        a.push("-l".into());
        a.push(ssh.user.trim().into());
    }
    let method = ssh.auth_method.as_str();
    if !ssh.key_path.trim().is_empty() && method != "password" {
        a.push("-i".into());
        a.push(expand_home(ssh.key_path.trim()));
        if method == "key" {
            a.push("-o".into());
            a.push("IdentitiesOnly=yes".into());
        }
    }
    if use_secret {
        a.push("-o".into());
        a.push("NumberOfPasswordPrompts=1".into());
        if method == "password" {
            a.push("-o".into());
            a.push("PreferredAuthentications=password,keyboard-interactive".into());
        }
    } else {
        a.push("-o".into());
        a.push("BatchMode=yes".into());
    }
    a.push("--".into());
    a.push(host);
    a
}

/// Kills ssh when this process is gone (crash, force quit): the shell polls our pid.
const BABYSITTER: &str = r#"app=$1; shift; "$@" & c=$!; trap 'kill $c 2>/dev/null; exit 0' TERM INT HUP
while kill -0 "$app" 2>/dev/null && kill -0 "$c" 2>/dev/null; do sleep 2; done
kill $c 2>/dev/null; wait $c"#;

fn open_once(cfg: &ConnectionConfig, password: Option<&str>, passphrase: Option<&str>, strict: bool) -> std::result::Result<Tunnel, (crate::error::Error, Retry)> {
    let ssh = &cfg.ssh;
    let host = ssh.host.trim().to_string();
    if host.is_empty() {
        return Err((err(ErrorCode::Invalid, "SSH host is required"), Retry::No));
    }
    let port = free_port().map_err(|e| (e, Retry::No))?;
    let secret = match ssh.auth_method.as_str() {
        "password" => password.filter(|s| !s.is_empty()),
        _ => passphrase.filter(|s| !s.is_empty()),
    };
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(BABYSITTER).arg("dbviewer-ssh").arg(std::process::id().to_string()).arg(ssh_binary());
    cmd.args(ssh_args_with(cfg, port, secret.is_some(), strict));
    if let Some(sock) = agent_socket() {
        cmd.env("SSH_AUTH_SOCK", sock);
    }
    let mut askpass = None;
    if let Some(secret) = secret {
        // ssh asks the helper for the password / passphrase; the secret travels in the env
        let path = std::env::temp_dir().join(format!("dbviewer-askpass-{}.sh", crate::util::new_id()));
        let write = || -> std::io::Result<()> {
            std::fs::write(&path, "#!/bin/sh\nprintf '%s\\n' \"$DBVIEWER_SSH_SECRET\"\n")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        };
        write().map_err(|e| (e.into(), Retry::No))?;
        cmd.env("SSH_ASKPASS", &path)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("DISPLAY", std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into()))
            .env("DBVIEWER_SSH_SECRET", secret);
        askpass = Some(path);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let cleanup = |askpass: &Option<std::path::PathBuf>| {
        if let Some(p) = askpass {
            let _ = std::fs::remove_file(p);
        }
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            cleanup(&askpass);
            return Err((err(ErrorCode::Ssh, format!("cannot start ssh: {e}")), Retry::No));
        }
    };
    let pgid = child.id();
    // stderr reader: signals readiness, keeps the last meaningful lines
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let all: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    // Ready: our forward listens; Announced: ssh is about to bind it (older builds log nothing
    // else); Failed: our port could not be bound (lenient mode keeps ssh running)
    #[derive(PartialEq)]
    enum Sig {
        Ready,
        Announced,
        Failed,
    }
    let (tx, rx) = mpsc::channel::<Sig>();
    {
        let stderr = child.stderr.take().unwrap();
        let (tail, all) = (tail.clone(), all.clone());
        // only our own forward counts (~/.ssh/config may add LocalForwards of its own)
        let ours = [format!("127.0.0.1 port {port}"), format!("127.0.0.1:{port} "), format!("port {port}.")];
        std::thread::spawn(move || {
            let mut ready_sent = false;
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                let l = line.trim().to_string();
                if !ready_sent && ours.iter().any(|o| l.contains(o.as_str())) {
                    if l.contains("Local forwarding listening on") {
                        ready_sent = true;
                        let _ = tx.send(Sig::Ready);
                    } else if l.contains("Local connections to") {
                        let _ = tx.send(Sig::Announced);
                    }
                }
                if !ready_sent && retry_kind(&l, port) == Retry::Race && l.contains(&port.to_string()) {
                    ready_sent = true;
                    let _ = tx.send(Sig::Failed);
                }
                if !ready_sent {
                    let mut a = all.lock().unwrap();
                    if a.len() < 64 * 1024 {
                        a.push_str(&l);
                        a.push('\n');
                    }
                }
                if !l.is_empty() && !l.starts_with("debug") {
                    let mut t = tail.lock().unwrap();
                    t.push_back(l);
                    while t.len() > 20 {
                        t.pop_front();
                    }
                }
            }
        });
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut announced: Option<Instant> = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Sig::Ready) => break,
            Ok(Sig::Announced) => announced = Some(Instant::now()),
            Ok(Sig::Failed) => {
                kill_group(pgid, "-KILL");
                let _ = child.wait();
                cleanup(&askpass);
                return Err((err(ErrorCode::Ssh, "SSH could not open the local tunnel port"), Retry::Race));
            }
            Err(_) => {}
        }
        if let Ok(Some(_)) = child.try_wait() {
            std::thread::sleep(Duration::from_millis(50)); // let the reader drain
            cleanup(&askpass);
            let stderr = all.lock().unwrap().clone();
            return Err((err(ErrorCode::Ssh, explain_failure(&host, &stderr)), retry_kind(&stderr, port)));
        }
        // announced and still running a moment later without a bind error: listening
        if announced.is_some_and(|t| t.elapsed() > Duration::from_millis(1500)) {
            break;
        }
        // fallback for ssh builds that do not log the listener: probe after a while
        let waited = Duration::from_secs(30) - deadline.saturating_duration_since(Instant::now());
        if waited > Duration::from_secs(12) && TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
            break;
        }
        if Instant::now() > deadline {
            kill_group(pgid, "-KILL");
            let _ = child.wait();
            cleanup(&askpass);
            let stderr = all.lock().unwrap().clone();
            let why = explain_failure(&host, &stderr);
            return Err((err(ErrorCode::Ssh, format!("SSH tunnel to {host} timed out ({why})")), Retry::No));
        }
    }
    TUNNEL_PGIDS.lock().unwrap().insert(pgid);
    Ok(Tunnel { child: Mutex::new(child), port, host, askpass, tail })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_failures() {
        let m = explain_failure("h.example", "debug1: x\nssh: Could not resolve hostname h.example: nodename nor servname provided, or not known\n");
        assert!(m.starts_with("SSH host h.example not found"), "{m}");
        let m = explain_failure("h", "app@h: Permission denied (publickey).\n");
        assert!(m.contains("authentication") && m.contains("Permission denied (publickey)"), "{m}");
        let m = explain_failure("h", "@@@@\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n");
        assert!(m.contains("known_hosts"), "{m}");
        let m = explain_failure("h", "ssh: connect to host h port 22: Connection refused\n");
        assert!(m.contains("unreachable"), "{m}");
        assert!(is_port_race("bind [127.0.0.1]:5555: Address already in use\n"));
        assert_eq!(retry_kind("bind [127.0.0.1]:5555: Address already in use\nchannel_setup_fwd_listener_tcpip: cannot listen to port: 5555\n", 5555), Retry::Race);
        assert_eq!(retry_kind("bind [127.0.0.1]:8080: Address already in use\nchannel_setup_fwd_listener_tcpip: cannot listen to port: 8080\nCould not request local forwarding.\n", 5555), Retry::Lenient);
        assert_eq!(retry_kind("Permission denied (publickey).\n", 5555), Retry::No);
    }

    #[test]
    fn args_override_config_pitfalls() {
        let cfg = ConnectionConfig {
            driver: Driver::Mysql,
            host: "localhost".into(),
            port: 3306,
            ssh: crate::model::SshTunnel { enabled: true, host: "x.hypernode.io".into(), port: 22, user: "app".into(), auth_method: "auto".into(), ..Default::default() },
            ..Default::default()
        };
        let a = ssh_args(&cfg, 40000, false).join(" ");
        assert!(a.contains("-L 127.0.0.1:40000:localhost:3306"));
        assert!(a.contains("ControlMaster=no") && a.contains("RemoteCommand=none") && a.contains("BatchMode=yes"));
        assert!(a.ends_with("-- x.hypernode.io"));
        assert!(a.contains("-l app"));
        // 22 is the form default: an alias's Port in ~/.ssh/config must win over it
        assert!(!a.contains("-p 22"), "{a}");
        let mut cfg2 = cfg.clone();
        cfg2.ssh.host = "jump.example:2222".into();
        let a = ssh_args(&cfg2, 40000, false).join(" ");
        assert!(a.contains("-p 2222") && a.ends_with("-- jump.example"), "{a}");
        cfg2.ssh.host = "x.example".into();
        cfg2.ssh.port = 2200;
        assert!(ssh_args(&cfg2, 40000, false).join(" ").contains("-p 2200"));
    }

    #[test]
    fn babysitter_kills_ssh_with_the_app() {
        // a stand-in "app" process that exits: the babysitter must kill its child
        let mut app = Command::new("/bin/sleep").arg("1").spawn().unwrap();
        let mut sh = Command::new("/bin/sh")
            .arg("-c")
            .arg(BABYSITTER)
            .arg("x")
            .arg(app.id().to_string())
            .arg("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let _ = app.wait();
        let start = Instant::now();
        while matches!(sh.try_wait(), Ok(None)) && start.elapsed() < Duration::from_secs(8) {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(matches!(sh.try_wait(), Ok(Some(_))), "babysitter did not exit");
    }
}
