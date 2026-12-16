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

/// Runs a CLI, feeding `stdin_text`, calling `on_line` for every stdout line. Killed (with its
/// process group) on cancel or timeout.
fn run_cli(bin: &PathBuf, args: &[String], stdin_text: Option<&str>, cancel: &Arc<AtomicBool>, timeout: Duration, on_line: &mut dyn FnMut(&str)) -> Result<(bool, String)> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(work_dir())
        .env("PATH", cli_path())
        .env("NO_COLOR", "1")
        .stdin(if stdin_text.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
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
pub(crate) fn chat(model: &str, effort: &str, msgs: &[Message], cancel: &Arc<AtomicBool>, timeout: Duration, on_delta: &mut dyn FnMut(Delta)) -> Result<String> {
    chat_claude(model, effort, msgs, cancel, timeout, on_delta)
}

/// Shown when the `claude` CLI cannot be found.
pub const CLAUDE_MISSING: &str = "Claude CLI not found. Install Claude Code (npm install -g @anthropic-ai/claude-code), run `claude` once to sign in, then try again.";

fn need_claude() -> Result<PathBuf> {
    // a fresh install while the app runs: look again before giving up
    find_binary("claude", false).or_else(|| find_binary("claude", true)).ok_or_else(|| err(ErrorCode::NotConnected, CLAUDE_MISSING))
}

fn chat_claude(model: &str, effort: &str, msgs: &[Message], cancel: &Arc<AtomicBool>, timeout: Duration, on_delta: &mut dyn FnMut(Delta)) -> Result<String> {
    let bin = need_claude()?;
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
    let (ok, stderr) = run_cli(&bin, &args, Some(&prompt), cancel, timeout, &mut |line| {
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
