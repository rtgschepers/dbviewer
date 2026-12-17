//! The AI backend: the headless Claude CLI (`claude -p`), run in an empty temp dir with its tools
//! disabled.
use super::prompt::Message;
use crate::error::{ErrorCode, Result};
use crate::util::err;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub(crate) const CLI_TIMEOUT: Duration = Duration::from_secs(240);

/// Streamed output of a model.
pub(crate) enum Delta<'a> {
    Text(&'a str),
    Thinking(&'a str),
}

static BIN_CACHE: LazyLock<Mutex<HashMap<String, Option<PathBuf>>>> = LazyLock::new(Default::default);

/// Finds a CLI. GUI apps launched from Finder do not get the shell PATH, so common install dirs
/// and the login shell are checked too. Cached.
pub(crate) fn find_binary(name: &str, refresh: bool) -> Option<PathBuf> {
    if !refresh {
        if let Some(v) = BIN_CACHE.lock().unwrap().get(name) {
            return v.clone();
        }
    }
    let found = search_binary(name);
    BIN_CACHE.lock().unwrap().insert(name.to_string(), found.clone());
    found
}

fn search_binary(name: &str) -> Option<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    let mut dirs: Vec<PathBuf> = vec![
        home.join(".local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        home.join(".npm-global/bin"),
        home.join("bin"),
        home.join(".claude/local"),
        home.join(".bun/bin"),
        home.join(".volta/bin"),
    ];
    if let Ok(path) = std::env::var("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    for d in dirs {
        let p = d.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    // the login shell knows nvm / asdf / custom PATHs
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let out = run_with_timeout(
        Command::new(&shell).args(["-lc", &format!("command -v {name}")]),
        Duration::from_secs(5),
    )?;
    let p = out.lines().map(str::trim).rfind(|l| l.starts_with('/'))?;
    let p = PathBuf::from(p);
    p.is_file().then_some(p)
}

/// The Claude CLI to run and the config folder to run it with.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeCli {
    pub bin: PathBuf,
    /// Set as CLAUDE_CONFIG_DIR; None leaves the CLI on its default (~/.claude).
    pub config_dir: Option<PathBuf>,
}

/// Where the config folder setting comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfigSource {
    Custom,
    Env,
    Shell,
    Default,
}

impl ConfigSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ConfigSource::Custom => "custom",
            ConfigSource::Env => "env",
            ConfigSource::Shell => "shell",
            ConfigSource::Default => "default",
        }
    }
}

/// Expands a leading `~` the way a shell would; paths typed in Settings are not shell-expanded.
pub(crate) fn expand_tilde(p: &str) -> PathBuf {
    expand_tilde_in(p, dirs::home_dir())
}

fn expand_tilde_in(p: &str, home: Option<PathBuf>) -> PathBuf {
    let p = p.trim();
    match home {
        Some(h) if p == "~" => h,
        Some(h) if p.starts_with("~/") => h.join(&p[2..]),
        _ => PathBuf::from(p),
    }
}

/// The CLI binary: the custom path when set (no fallback, so a typo does not run another
/// install), else the detected one.
fn resolve_bin(custom: &str, home: Option<PathBuf>, detect: impl FnOnce() -> Option<PathBuf>) -> Result<PathBuf> {
    if custom.trim().is_empty() {
        return detect().ok_or_else(|| err(ErrorCode::NotConnected, CLAUDE_MISSING));
    }
    let p = expand_tilde_in(custom, home);
    if p.is_file() {
        Ok(p)
    } else {
        Err(err(ErrorCode::NotConnected, format!("Claude CLI not found at {}. Check the path in Settings → AI.", p.display())))
    }
}

/// The config folder and where it comes from; `env` / `shell` give CLAUDE_CONFIG_DIR.
fn resolve_config_dir(custom: &str, home: Option<PathBuf>, env: Option<String>, shell: impl FnOnce() -> Option<String>) -> (PathBuf, ConfigSource) {
    let set = |v: Option<String>| v.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    if !custom.trim().is_empty() {
        return (expand_tilde_in(custom, home), ConfigSource::Custom);
    }
    if let Some(v) = set(env) {
        return (expand_tilde_in(&v, home), ConfigSource::Env);
    }
    if let Some(v) = set(shell()) {
        return (expand_tilde_in(&v, home), ConfigSource::Shell);
    }
    (home.unwrap_or_default().join(".claude"), ConfigSource::Default)
}

/// Where the CLI is (or would be) for Settings: (path, custom, found).
pub(crate) fn claude_location(custom: &str, refresh: bool) -> (Option<PathBuf>, bool, bool) {
    if custom.trim().is_empty() {
        let found = find_binary("claude", refresh);
        return (found.clone(), false, found.is_some());
    }
    let p = expand_tilde(custom);
    let ok = p.is_file();
    (Some(p), true, ok)
}

/// The config folder the CLI will use and where that comes from.
pub(crate) fn claude_config_dir(custom: &str, refresh: bool) -> (PathBuf, ConfigSource) {
    resolve_config_dir(custom, dirs::home_dir(), std::env::var("CLAUDE_CONFIG_DIR").ok(), || login_shell_var("CLAUDE_CONFIG_DIR", refresh))
}

/// The CLI and config folder to run with, or a readable error when a custom path is wrong.
pub(crate) fn claude_cli(custom_bin: &str, custom_config: &str) -> Result<ClaudeCli> {
    // a fresh install while the app runs: look again before giving up
    let bin = resolve_bin(custom_bin, dirs::home_dir(), || find_binary("claude", false).or_else(|| find_binary("claude", true)))?;
    let (dir, source) = claude_config_dir(custom_config, false);
    if source == ConfigSource::Custom && !dir.is_dir() {
        return Err(err(ErrorCode::NotConnected, format!("Claude config folder not found: {}. Check it in Settings → AI.", dir.display())));
    }
    Ok(ClaudeCli { bin, config_dir: (source != ConfigSource::Default).then_some(dir) })
}

static SHELL_VARS: LazyLock<Mutex<HashMap<String, Option<String>>>> = LazyLock::new(Default::default);

/// A variable from the login shell: apps launched from Finder do not get the shell's env. Cached.
fn login_shell_var(name: &str, refresh: bool) -> Option<String> {
    if !refresh
        && let Some(v) = SHELL_VARS.lock().unwrap().get(name)
    {
        return v.clone();
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let out = run_with_timeout(Command::new(&shell).args(["-lc", &format!("printf '{SHELL_MARK}%s{SHELL_MARK}' \"${name}\"")]), Duration::from_secs(5));
    let v = out.as_deref().and_then(marked_value);
    SHELL_VARS.lock().unwrap().insert(name.to_string(), v.clone());
    v
}

// markers on both sides skip what the profile prints before and ~/.zlogout prints after
const SHELL_MARK: &str = "__dbviewer_env__";

fn marked_value(out: &str) -> Option<String> {
    let v = out.split(SHELL_MARK).nth(1)?.trim();
    (!v.is_empty()).then(|| v.to_string())
}

fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<String> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => return None,
        }
    }
    let mut s = String::new();
    child.stdout.take()?.read_to_string(&mut s).ok()?;
    Some(s)
}

/// PATH with the common bin dirs prepended (tools the CLIs spawn need it too).
fn cli_path() -> String {
    let home = dirs::home_dir().unwrap_or_default();
    let mut parts = vec![
        home.join(".local/bin").to_string_lossy().into_owned(),
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
    ];
    let cur = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".into());
    parts.retain(|p| !cur.split(':').any(|c| c == p));
    parts.push(cur);
    parts.join(":")
}

fn work_dir() -> PathBuf {
    let d = std::env::temp_dir().join("dbviewer-ai");
    let _ = std::fs::create_dir_all(&d);
    d
}

/// The command for one CLI run, in its own process group so a cancel kills its children too.
fn cli_command(cli: &ClaudeCli, args: &[String], piped_stdin: bool) -> Command {
    let mut cmd = Command::new(&cli.bin);
    cmd.args(args)
        .current_dir(work_dir())
        .env("PATH", cli_path())
        .env("NO_COLOR", "1")
        .stdin(if piped_stdin { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = &cli.config_dir {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd
}

/// Runs a CLI, feeding `stdin_text`, calling `on_line` for every stdout line. Killed (with its
/// process group) on cancel or timeout.
fn run_cli(cli: &ClaudeCli, args: &[String], stdin_text: Option<&str>, cancel: &Arc<AtomicBool>, timeout: Duration, on_line: &mut dyn FnMut(&str)) -> Result<(bool, String)> {
    let mut cmd = cli_command(cli, args, stdin_text.is_some());
    let bin = &cli.bin;
    let mut child = cmd.spawn().map_err(|e| err(ErrorCode::NotConnected, format!("Could not start {}: {e}", bin.display())))?;
    if let Some(text) = stdin_text {
        if let Some(mut si) = child.stdin.take() {
            let text = text.to_string();
            std::thread::spawn(move || {
                let _ = si.write_all(text.as_bytes());
            });
        }
    }
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let err_buf = Arc::new(Mutex::new(String::new()));
    let eb = err_buf.clone();
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        *eb.lock().unwrap() = s;
    });
    let pid = child.id();
    let done = Arc::new(AtomicBool::new(false));
    let killed = Arc::new(AtomicBool::new(false));
    {
        let (done, killed, cancel) = (done.clone(), killed.clone(), cancel.clone());
        let timeout = timeout;
        std::thread::spawn(move || {
            let start = Instant::now();
            while !done.load(Ordering::SeqCst) {
                if cancel.load(Ordering::SeqCst) || start.elapsed() > timeout {
                    killed.store(true, Ordering::SeqCst);
                    let _ = Command::new("/bin/kill").args(["-9", "--", &format!("-{pid}")]).status();
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    }
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        on_line(&line);
    }
    let status = child.wait();
    done.store(true, Ordering::SeqCst);
    // let the stderr reader finish (bounded: a leftover grandchild may keep the pipe open)
    let until = Instant::now() + Duration::from_millis(500);
    while !err_reader.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    let stderr_text = err_buf.lock().unwrap().clone();
    if killed.load(Ordering::SeqCst) {
        if cancel.load(Ordering::SeqCst) {
            return Err(err(ErrorCode::Canceled, "canceled"));
        }
        return Err(err(ErrorCode::Internal, format!("Claude did not answer within {} s. Try again, or pick a faster model.", timeout.as_secs())));
    }
    Ok((status.map(|s| s.success()).unwrap_or(false), stderr_text))
}

fn first_error_line(texts: &[&str]) -> String {
    let mut fallback = String::new();
    for t in texts {
        for raw in t.lines() {
            let s = raw.rsplit('\r').next().unwrap_or(raw).trim();
            if s.is_empty() {
                continue;
            }
            let l = s.to_lowercase();
            if l.contains("error") || l.contains("failed") || l.contains("invalid") || l.contains("not authenticated") || l.contains("login") {
                return super::prompt::truncate_text(s, 300);
            }
            if fallback.is_empty() {
                fallback = s.to_string();
            }
        }
    }
    super::prompt::truncate_text(&fallback, 300)
}

fn combined_prompt(msgs: &[Message]) -> String {
    let mut b = String::new();
    for m in msgs {
        let c = m.content.trim();
        if c.is_empty() {
            continue;
        }
        match m.role {
            "system" => {}
            "assistant" => b.push_str(&format!("Assistant:\n{c}\n\n")),
            _ => b.push_str(&format!("{c}\n\n")),
        }
    }
    b.trim().to_string()
}

/// Runs one chat with Claude; returns the full reply.
pub(crate) fn chat(cli: &ClaudeCli, model: &str, effort: &str, msgs: &[Message], cancel: &Arc<AtomicBool>, timeout: Duration, on_delta: &mut dyn FnMut(Delta)) -> Result<String> {
    chat_claude(cli, model, effort, msgs, cancel, timeout, on_delta)
}

/// Shown when the `claude` CLI cannot be found.
pub const CLAUDE_MISSING: &str = "Claude CLI not found. Install Claude Code (npm install -g @anthropic-ai/claude-code), run `claude` once to sign in, then try again.";

fn chat_claude(cli: &ClaudeCli, model: &str, effort: &str, msgs: &[Message], cancel: &Arc<AtomicBool>, timeout: Duration, on_delta: &mut dyn FnMut(Delta)) -> Result<String> {
    let system: String = msgs.iter().filter(|m| m.role == "system").map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n\n");
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--tools",
        "",
        "--strict-mcp-config",
        "--no-session-persistence",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if !system.is_empty() {
        args.push("--system-prompt".into());
        args.push(system);
    }
    if !model.trim().is_empty() {
        args.push("--model".into());
        args.push(model.trim().into());
    }
    let effort = effort.trim().to_ascii_lowercase();
    if !effort.is_empty() && crate::model::Settings::EFFORTS.contains(&effort.as_str()) {
        args.push("--effort".into());
        args.push(effort);
    }
    let prompt = combined_prompt(msgs);
    let mut text = String::new();
    let mut result: Option<(bool, String)> = None;
    let mut errors = vec![];
    let (ok, stderr) = run_cli(cli, &args, Some(&prompt), cancel, timeout, &mut |line| {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            errors.push(line.to_string());
            return;
        };
        match v["type"].as_str() {
            Some("stream_event") => {
                let d = &v["event"]["delta"];
                match d["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(t) = d["text"].as_str() {
                            text.push_str(t);
                            on_delta(Delta::Text(t));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(t) = d["thinking"].as_str() {
                            on_delta(Delta::Thinking(t));
                        }
                    }
                    _ => {}
                }
            }
            Some("result") => {
                let is_err = v["is_error"].as_bool().unwrap_or(false) || v["subtype"].as_str().is_some_and(|s| s != "success");
                result = Some((is_err, v["result"].as_str().unwrap_or("").to_string()));
            }
            _ => {}
        }
    })?;
    match result {
        Some((true, msg)) => Err(err(ErrorCode::Internal, humanize_claude(&if msg.is_empty() { first_error_line(&[&stderr]) } else { msg }))),
        Some((false, r)) => Ok(if text.is_empty() { r } else { text }),
        None if !text.is_empty() => Ok(text),
        None => Err(err(
            if ok { ErrorCode::Internal } else { ErrorCode::NotConnected },
            humanize_claude(&first_error_line(&[&stderr, &errors.join("\n")])),
        )),
    }
}

/// Short, readable text for a Claude CLI failure.
fn humanize_claude(raw: &str) -> String {
    let t = raw.trim();
    let l = t.to_lowercase();
    if l.contains("not logged in") || l.contains("not authenticated") || l.contains("/login") || l.contains("invalid api key") || l.contains("oauth") {
        return "Claude CLI is not signed in. Run `claude` in a terminal to sign in, then try again.".into();
    }
    if l.contains("rate limit") || l.contains("usage limit") || l.contains("limit reached") || l.contains("429") {
        return format!("Claude usage limit reached: {}", super::prompt::truncate_text(t, 200));
    }
    if l.contains("overloaded") || l.contains("529") {
        return "Claude is overloaded right now. Try again in a moment.".into();
    }
    if (l.contains("model") && (l.contains("not found") || l.contains("invalid") || l.contains("not available"))) || l.contains("unknown model") {
        return format!("Claude does not know this model: {}", super::prompt::truncate_text(t, 200));
    }
    if l.contains("enotfound") || l.contains("econnrefused") || l.contains("network") || l.contains("fetch failed") || l.contains("getaddrinfo") {
        return "Claude could not reach the internet. Check your connection and try again.".into();
    }
    if t.is_empty() {
        return "Claude CLI failed without an error message.".into();
    }
    format!("Claude: {}", super::prompt::truncate_text(t, 300))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dbv-claude-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tilde_expands_only_at_the_start() {
        let home = Some(PathBuf::from("/Users/me"));
        assert_eq!(expand_tilde_in("~", home.clone()), PathBuf::from("/Users/me"));
        assert_eq!(expand_tilde_in(" ~/.claude-work ", home.clone()), PathBuf::from("/Users/me/.claude-work"));
        assert_eq!(expand_tilde_in("/opt/~/claude", home.clone()), PathBuf::from("/opt/~/claude"));
        assert_eq!(expand_tilde_in("~other/x", home.clone()), PathBuf::from("~other/x"));
        assert_eq!(expand_tilde_in("~/x", None), PathBuf::from("~/x"));
    }

    #[test]
    fn custom_binary_wins_and_never_falls_back() {
        let dir = tmp("bin");
        let bin = dir.join("claude");
        std::fs::write(&bin, "").unwrap();
        let detected = || Some(PathBuf::from("/usr/local/bin/claude"));
        assert_eq!(resolve_bin(bin.to_str().unwrap(), None, || panic!("no detection with a custom path")).unwrap(), bin);
        assert_eq!(resolve_bin("~/claude", Some(dir.clone()), || None).unwrap(), bin);
        assert_eq!(resolve_bin("", None, detected).unwrap(), PathBuf::from("/usr/local/bin/claude"));
        let e = resolve_bin(dir.join("nope").to_str().unwrap(), None, detected).unwrap_err();
        assert!(e.to_string().contains("not found at") && e.to_string().contains("nope"), "{e}");
        // a folder is not a CLI
        assert!(resolve_bin(dir.to_str().unwrap(), None, detected).is_err());
        assert!(resolve_bin("", None, || None).unwrap_err().to_string().contains("Claude CLI not found"));
    }

    #[test]
    fn config_dir_prefers_custom_then_env_then_login_shell() {
        let home = Some(PathBuf::from("/Users/me"));
        let env = || Some("/env/claude".to_string());
        let r = resolve_config_dir("~/.claude-a", home.clone(), env(), || panic!("no shell lookup with a custom folder"));
        assert_eq!(r, (PathBuf::from("/Users/me/.claude-a"), ConfigSource::Custom));
        let r = resolve_config_dir("", home.clone(), env(), || panic!("no shell lookup when the app has the env var"));
        assert_eq!(r, (PathBuf::from("/env/claude"), ConfigSource::Env));
        let r = resolve_config_dir(" ", home.clone(), Some("  ".into()), || Some("~/.claude-shell".into()));
        assert_eq!(r, (PathBuf::from("/Users/me/.claude-shell"), ConfigSource::Shell));
        let r = resolve_config_dir("", home.clone(), None, || None);
        assert_eq!(r, (PathBuf::from("/Users/me/.claude"), ConfigSource::Default));
    }

    #[test]
    fn shell_value_ignores_profile_and_logout_output() {
        let m = SHELL_MARK;
        assert_eq!(marked_value(&format!("welcome\n{m}/Users/me/.claude-work{m}bye\n")).as_deref(), Some("/Users/me/.claude-work"));
        assert_eq!(marked_value(&format!("{m}{m}")), None);
        assert_eq!(marked_value("no marker"), None);
    }

    #[test]
    fn custom_config_dir_is_passed_to_the_cli() {
        let env_of = |cmd: &Command| cmd.get_envs().find(|(k, _)| *k == "CLAUDE_CONFIG_DIR").and_then(|(_, v)| v.map(|v| v.to_os_string()));
        let cli = ClaudeCli { bin: PathBuf::from("/bin/echo"), config_dir: Some(PathBuf::from("/Users/me/.claude-work")) };
        assert_eq!(env_of(&cli_command(&cli, &[], false)), Some("/Users/me/.claude-work".into()));
        let cli = ClaudeCli { bin: PathBuf::from("/bin/echo"), config_dir: None };
        assert_eq!(env_of(&cli_command(&cli, &[], false)), None);
    }

    #[test]
    fn missing_custom_config_dir_is_an_error() {
        let dir = tmp("cfg");
        let bin = dir.join("claude");
        std::fs::write(&bin, "").unwrap();
        let e = claude_cli(bin.to_str().unwrap(), dir.join("gone").to_str().unwrap()).unwrap_err();
        assert!(e.to_string().contains("config folder not found"), "{e}");
        let cli = claude_cli(bin.to_str().unwrap(), dir.to_str().unwrap()).unwrap();
        assert_eq!(cli, ClaudeCli { bin, config_dir: Some(dir) });
    }
}
