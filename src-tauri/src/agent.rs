//! Harness-neutral process supervisor for council personas.
//!
//! Each persona owns a conversation session, while each turn is one native
//! non-interactive CLI invocation. Codex uses `exec`/`exec resume`, OpenCode
//! uses `run`/`--session`, Claude Code uses print mode/`--resume`, Gemini CLI
//! uses `-p`/`--resume`, GitHub Copilot uses piped stdin/`--resume=`, and
//! Antigravity (`agy`) uses stream-json input/`--conversation`.
//!
//! Ollama has no conversations of its own: each turn posts the whole chat
//! (kept here, in memory) to the local server's `/api/chat` through `curl`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, State};

const CLAUDE_DENIED: &str = "Task,Artifact,Bash,Write,Edit,NotebookEdit,WebSearch,WebFetch,Skill,\
ToolSearch,SendMessage,Monitor,CronCreate,CronDelete,CronList,DesignSync,EnterWorktree,\
ExitWorktree,ListAgents,PushNotification,RemoteTrigger,ReportFindings,ScheduleWakeup,TaskOutput,\
TaskStop";

/// Antigravity settings for this run only: every tool that needs approval is
/// refused (nobody is there to approve it), and plan mode is off because it
/// hands its plan to an execution model.
const ANTIGRAVITY_READ_ONLY: &str = r#"{"toolPermission":"strict","agentMode":""}"#;

/// Copilot's read and search tools, the only ones a codebase review may use.
const COPILOT_READ_TOOLS: &str = "--available-tools=view,grep,glob";

const OLLAMA_DEFAULT_HOST: &str = "127.0.0.1:11434";

const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Harness {
    Codex,
    OpenCode,
    ClaudeCode,
    Gemini,
    Copilot,
    Antigravity,
    Ollama,
}

impl Harness {
    const ALL: [Harness; 7] = [
        Self::Codex,
        Self::OpenCode,
        Self::ClaudeCode,
        Self::Gemini,
        Self::Copilot,
        Self::Antigravity,
        Self::Ollama,
    ];

    fn parse(value: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|h| h.id() == value)
            .ok_or_else(|| format!("unknown AI harness: {value}"))
    }

    /// The id the frontend uses.
    fn id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::ClaudeCode => "claude-code",
            Self::Gemini => "gemini",
            Self::Copilot => "copilot",
            Self::Antigravity => "antigravity",
            Self::Ollama => "ollama",
        }
    }

    /// The CLI that must be installed for this harness to count as present.
    fn executable(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::ClaudeCode => "claude",
            Self::Gemini => "gemini",
            Self::Copilot => "copilot",
            Self::Antigravity => "agy",
            Self::Ollama => "ollama",
        }
    }

    /// The program launched for a turn, when it isn't `executable()` itself.
    fn runner(self) -> &'static str {
        match self {
            Self::Ollama => "curl",
            other => other.executable(),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::ClaudeCode => "Claude Code",
            Self::Gemini => "Gemini CLI",
            Self::Copilot => "GitHub Copilot",
            Self::Antigravity => "Antigravity",
            Self::Ollama => "Ollama",
        }
    }

    /// Harnesses whose prompt is written to stdin rather than passed as an argument.
    fn reads_stdin(self) -> bool {
        !matches!(self, Self::OpenCode | Self::ClaudeCode)
    }

    /// Harnesses that report failures in their JSON output and write only
    /// diagnostics (start-up timings, fallbacks) to stderr. Their stderr is
    /// kept back and shown only when a turn fails without saying why.
    fn quiet_stderr(self) -> bool {
        matches!(
            self,
            Self::Gemini | Self::Copilot | Self::Antigravity | Self::Ollama
        )
    }
}

struct AgentState {
    harness: Harness,
    system_prompt: String,
    model: String,
    codebase_dir: Option<PathBuf>,
    effort: String,
    session_id: Option<String>,
    child: Option<Child>,
    turn_seq: u64,
    interrupted: bool,
    suppress_end: bool,
    last_error: String,
    /// Ollama only: the finished turns of this conversation, oldest first.
    history: Vec<Value>,
    /// Ollama only: the chair message of the turn in flight.
    pending_user: Option<String>,
}

#[derive(Default)]
pub struct AgentRegistry(Mutex<HashMap<String, Arc<Mutex<AgentState>>>>);

fn valid_agent_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 160
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._/:@".contains(c))
}

/// Where the supported CLIs are commonly installed. An app launched from
/// Finder or the Dock gets launchd's minimal PATH (/usr/bin:/bin:...), not the
/// user's shell PATH, so without these a packaged build finds nothing that was
/// installed with Homebrew, npm, nvm, Bun or a vendor installer.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();

    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for relative in [
            ".local/bin",
            ".claude/local",
            ".opencode/bin",
            ".npm-global/bin",
            ".bun/bin",
            ".volta/bin",
            ".cargo/bin",
        ] {
            dirs.push(home.join(relative));
        }
        // nvm keeps one bin directory per installed Node version.
        if let Ok(versions) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            let mut bins: Vec<PathBuf> = versions
                .filter_map(Result::ok)
                .map(|entry| entry.path().join("bin"))
                .collect();
            bins.sort();
            bins.reverse(); // Prefer the newest version.
            dirs.extend(bins);
        }
    }
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));

    let mut seen = std::collections::HashSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
    dirs
}

fn executable_path(name: &str) -> Option<PathBuf> {
    search_dirs()
        .into_iter()
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// PATH handed to every CLI we launch. npm-installed CLIs are `#!/usr/bin/env
/// node` scripts, so finding `codex` is not enough: `node` must resolve too.
fn child_path() -> Option<std::ffi::OsString> {
    std::env::join_paths(search_dirs()).ok()
}

/// Which harness CLIs are installed, so the UI can default to one that exists.
#[tauri::command]
pub fn harness_status() -> HashMap<String, bool> {
    Harness::ALL
        .into_iter()
        .map(|h| {
            let present =
                executable_path(h.executable()).is_some() && executable_path(h.runner()).is_some();
            (h.id().to_string(), present)
        })
        .collect()
}

/// Models pulled into the local Ollama server, newest first as Ollama lists
/// them. Empty when the server is not running or Ollama is not installed.
#[tauri::command]
pub async fn ollama_models() -> Vec<String> {
    tauri::async_runtime::spawn_blocking(|| {
        let Some(curl) = executable_path("curl") else {
            return Vec::new();
        };
        let output = Command::new(curl)
            .args(["--silent", "--fail", "--max-time", "3", "--noproxy", "*"])
            .arg(format!("{}/api/tags", ollama_url()))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(output) = output else {
            return Vec::new();
        };
        serde_json::from_slice::<Value>(&output.stdout)
            .map(|tags| ollama_tag_names(&tags))
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

fn ollama_tag_names(tags: &Value) -> Vec<String> {
    tags["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["name"].as_str().or(m["model"].as_str()))
        .map(str::to_owned)
        .collect()
}

/// The Ollama server's base URL: `OLLAMA_HOST` (`host`, `host:port`, `:port`
/// or a URL), else 127.0.0.1:11434. A server listening on every address is
/// reached on this computer.
fn ollama_url() -> String {
    ollama_host_url(std::env::var("OLLAMA_HOST").ok().as_deref())
}

fn ollama_host_url(host: Option<&str>) -> String {
    let host = host
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .unwrap_or(OLLAMA_DEFAULT_HOST);
    let (scheme, rest) = host.split_once("://").unwrap_or(("http", host));
    let rest = rest.trim_end_matches('/');
    let (address, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (name, port) = match address.rsplit_once(':') {
        Some((name, port))
            if !name.ends_with(':')
                && !port.is_empty()
                && port.chars().all(|c| c.is_ascii_digit()) =>
        {
            (name, port.to_string())
        }
        _ => (
            address,
            if scheme == "https" { "443" } else { "11434" }.to_string(),
        ),
    };
    let name = match name {
        "" | "0.0.0.0" => "127.0.0.1",
        "[::]" | "::" => "[::1]",
        name => name,
    };
    format!("{scheme}://{name}:{port}{path}")
}

/// An empty folder that discussion-only turns run in, so CLIs that read
/// project files or instructions from their working directory find nothing.
/// Stable across turns, since Gemini keys its saved sessions by folder.
fn discussion_dir() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join("conclaive-discussion");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn checked_codebase(value: Option<String>) -> Result<Option<PathBuf>, String> {
    match value.filter(|s| !s.trim().is_empty()) {
        Some(value) => {
            let path = PathBuf::from(&value);
            if !path.is_dir() {
                return Err(format!("codebase directory does not exist: {value}"));
            }
            Ok(Some(path))
        }
        None => Ok(None),
    }
}

#[tauri::command]
pub fn agent_spawn(
    registry: State<'_, AgentRegistry>,
    agent_id: String,
    harness: String,
    system_prompt: String,
    model: String,
    codebase_dir: Option<String>,
    effort: Option<String>,
) -> Result<(), String> {
    if !valid_agent_id(&agent_id) {
        return Err(format!("invalid agent id: {agent_id}"));
    }
    if !valid_model(&model) {
        return Err(format!("invalid model id: {model}"));
    }

    let harness = Harness::parse(&harness)?;
    for program in [harness.executable(), harness.runner()] {
        if executable_path(program).is_none() {
            return Err(format!(
                "{} is not installed or was not found on PATH (expected `{}`)",
                harness.label(),
                program
            ));
        }
    }

    let effort = effort.unwrap_or_else(|| "medium".to_string());
    if !EFFORTS.contains(&effort.as_str()) {
        return Err(format!("unknown effort level: {effort}"));
    }

    let state = AgentState {
        harness,
        system_prompt,
        model,
        codebase_dir: checked_codebase(codebase_dir)?,
        effort,
        session_id: None,
        child: None,
        turn_seq: 0,
        interrupted: false,
        suppress_end: false,
        last_error: String::new(),
        history: Vec::new(),
        pending_user: None,
    };

    let mut map = registry.0.lock().map_err(|_| "registry lock poisoned")?;
    if map.contains_key(&agent_id) {
        return Err(format!("agent already running: {agent_id}"));
    }
    map.insert(agent_id, Arc::new(Mutex::new(state)));
    Ok(())
}

fn first_prompt(system_prompt: &str, message: &str) -> String {
    format!(
        "{system_prompt}\n\nThe system instructions above define your role for this conversation.\n\nChair message:\n{message}"
    )
}

fn command_for(state: &AgentState, message: &str) -> Result<Command, String> {
    let exe = executable_path(state.harness.runner())
        .ok_or_else(|| format!("{} CLI disappeared from PATH", state.harness.label()))?;
    Ok(command_with_exe(&exe, state, message))
}

/// What is written to the CLI's stdin for this turn, for harnesses that read it.
fn stdin_payload(state: &AgentState, message: &str) -> Option<String> {
    if !state.harness.reads_stdin() {
        return None;
    }
    let prompt = if state.session_id.is_none() {
        first_prompt(&state.system_prompt, message)
    } else {
        message.to_string()
    };
    Some(match state.harness {
        // `agy` never reads a plain prompt from stdin: one stream-json
        // message runs one turn, and closing stdin ends the run.
        Harness::Antigravity => format!(
            "{}\n",
            json!({"event": "user", "message": {"content": prompt}})
        ),
        Harness::Ollama => {
            let mut messages = vec![json!({"role": "system", "content": state.system_prompt})];
            messages.extend(state.history.iter().cloned());
            messages.push(json!({"role": "user", "content": message}));
            format!(
                "{}\n",
                json!({"model": state.model, "messages": messages, "stream": true})
            )
        }
        _ => prompt,
    })
}

/// Antigravity model ids often carry their effort (`gemini-3.8-flash-low`);
/// passing `--effort` as well would contradict the id.
fn model_names_effort(model: &str) -> bool {
    EFFORTS
        .iter()
        .any(|effort| model.ends_with(&format!("-{effort}")))
}

fn command_with_exe(exe: &Path, state: &AgentState, message: &str) -> Command {
    let initial = state.session_id.is_none();
    let prompt = if initial {
        first_prompt(&state.system_prompt, message)
    } else {
        message.to_string()
    };
    let mut cmd = Command::new(exe);

    match state.harness {
        Harness::Codex => {
            cmd.arg("exec");
            if let Some(session) = &state.session_id {
                cmd.args(["resume", session]);
                // Resume inherits the sandbox and working root from the
                // persisted thread. The resume subcommand does not accept
                // `--sandbox` or `--color`.
                cmd.args(["--json", "--skip-git-repo-check", "--ignore-rules"]);
            } else {
                cmd.args(["--json", "--color", "never", "--sandbox", "read-only"])
                    .arg("--skip-git-repo-check")
                    .arg("--ignore-rules");
            }
            cmd.args(["--model", &state.model])
                .args([
                    "-c",
                    &format!("model_reasoning_effort=\"{}\"", state.effort),
                ])
                // `-` is Codex's explicit "read prompt from stdin" form.
                // Positional prompts make a GUI process's non-terminal stdin
                // produce a misleading notice for every council member.
                .arg("-");
        }
        Harness::OpenCode => {
            cmd.args(["run", "--format", "json", "--model", &state.model]);
            if let Some(session) = &state.session_id {
                cmd.args(["--session", session]);
            }
            if state.effort != "medium" {
                cmd.args(["--variant", &state.effort]);
            }
            cmd.arg(prompt);

            // Inline config has the highest ordinary precedence. Discussion
            // mode gets no tools; codebase mode permits only read/search.
            let permissions = if state.codebase_dir.is_some() {
                json!({
                    "permission": {
                        "*": "deny", "read": "allow", "glob": "allow",
                        "grep": "allow", "list": "allow"
                    },
                    "mcp": {}, "plugin": []
                })
            } else {
                json!({ "permission": "deny", "mcp": {}, "plugin": [] })
            };
            cmd.env("OPENCODE_CONFIG_CONTENT", permissions.to_string());
        }
        Harness::ClaudeCode => {
            cmd.arg("-p")
                .args(["--output-format", "stream-json"])
                .arg("--verbose")
                .arg("--include-partial-messages")
                .args(["--system-prompt", &state.system_prompt])
                .args(["--model", &state.model])
                .args(["--effort", &state.effort])
                .arg("--disable-slash-commands")
                .args(["--setting-sources", ""])
                .arg("--strict-mcp-config");
            if let Some(session) = &state.session_id {
                cmd.args(["--resume", session]);
            }
            if state.codebase_dir.is_some() {
                cmd.args(["--allowedTools", "Read,Glob,Grep"])
                    .args(["--permission-mode", "dontAsk"])
                    .args(["--disallowed-tools", CLAUDE_DENIED]);
            } else {
                cmd.args(["--tools", ""]);
            }
            cmd.arg(message);
        }
        Harness::Gemini => {
            // The prompt comes from stdin; `-p ""` only selects headless mode.
            // Plan mode is Gemini's read-only mode, and headless runs refuse
            // folders that were never trusted, so the chosen one is trusted.
            cmd.args(["-p", "", "--output-format", "stream-json"])
                .args(["--approval-mode", "plan", "--skip-trust"])
                .args(["--model", &state.model]);
            if let Some(session) = &state.session_id {
                cmd.args(["--resume", session]);
            }
        }
        Harness::Copilot => {
            // Piped stdin with no `-p` runs one headless prompt and exits.
            // Discussion gets no tools at all; codebase mode only read/search.
            if state.codebase_dir.is_some() {
                cmd.arg(COPILOT_READ_TOOLS);
            } else {
                cmd.arg("--available-tools");
            }
            cmd.args(["--output-format", "json", "--no-ask-user"])
                .arg("--no-custom-instructions")
                .arg("--disable-builtin-mcps")
                .arg(format!("--model={}", state.model));
            // Medium is Copilot's own default, and some models (and `auto`)
            // refuse any effort setting, so it is only sent when it differs.
            if state.model != "auto" && state.effort != "medium" {
                cmd.arg(format!("--reasoning-effort={}", state.effort));
            }
            if let Some(session) = &state.session_id {
                // `--resume` takes an optional value, so it must use `=`.
                cmd.arg(format!("--resume={session}"));
            }
        }
        Harness::Antigravity => {
            cmd.args(["--input-format", "stream-json"])
                .args(["--output-format", "stream-json"])
                .arg("--disable-slash-commands")
                .args(["--settings", ANTIGRAVITY_READ_ONLY])
                .args(["--model", &state.model]);
            if !model_names_effort(&state.model) {
                cmd.args(["--effort", &state.effort]);
            }
            if let Some(session) = &state.session_id {
                cmd.args(["--conversation", session]);
            }
        }
        Harness::Ollama => {
            // The chat goes to stdin as JSON; the model has no tools here.
            cmd.args([
                "--silent",
                "--show-error",
                "--no-buffer",
                "--fail-with-body",
            ])
            .args(["--connect-timeout", "10", "--noproxy", "*"])
            .args(["--header", "Content-Type: application/json"])
            .args(["--data-binary", "@-"])
            .arg(format!("{}/api/chat", ollama_url()));
        }
    }

    if let Some(dir) = &state.codebase_dir {
        cmd.current_dir(dir);
    } else if matches!(
        state.harness,
        Harness::Gemini | Harness::Copilot | Harness::Antigravity
    ) {
        if let Some(dir) = discussion_dir() {
            cmd.current_dir(dir);
        }
    }
    if let Some(path) = child_path() {
        cmd.env("PATH", path);
    }

    if state.harness.reads_stdin() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

#[tauri::command]
pub fn agent_send(
    app: AppHandle,
    registry: State<'_, AgentRegistry>,
    agent_id: String,
    text: String,
) -> Result<(), String> {
    let shared = {
        let map = registry.0.lock().map_err(|_| "registry lock poisoned")?;
        map.get(&agent_id)
            .cloned()
            .ok_or_else(|| format!("no such agent: {agent_id}"))?
    };

    let (harness, stdout, stderr, turn_seq) = {
        let mut state = shared.lock().map_err(|_| "agent state lock poisoned")?;
        if let Some(child) = state.child.as_mut() {
            if child.try_wait().map_err(|e| e.to_string())?.is_none() {
                return Err(format!("{} is already answering", state.harness.label()));
            }
            state.child.take();
        }

        let stdin_payload = stdin_payload(&state, &text);
        let mut child = command_for(&state, &text)?
            .spawn()
            .map_err(|e| format!("failed to launch {}: {e}", state.harness.label()))?;
        if let Some(payload) = stdin_payload {
            let write_result = match child.stdin.take() {
                Some(mut stdin) => stdin
                    .write_all(payload.as_bytes())
                    .map_err(|e| e.to_string()),
                None => Err("child stdin unavailable".to_string()),
            };
            if let Err(error) = write_result {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "failed to send prompt to {}: {error}",
                    state.harness.label()
                ));
            }
        }
        let stdout = child.stdout.take().ok_or("child stdout unavailable")?;
        let stderr = child.stderr.take();
        state.turn_seq += 1;
        state.interrupted = false;
        state.suppress_end = false;
        state.last_error.clear();
        state.pending_user = Some(text.clone());
        let seq = state.turn_seq;
        let harness = state.harness;
        state.child = Some(child);
        (harness, stdout, stderr, seq)
    };

    // Stderr is read first so the stdout reader can wait for its last line
    // before deciding how a failed turn is reported.
    let stderr_done = stderr.map(|stderr| {
        spawn_stderr_reader(
            app.clone(),
            agent_id.clone(),
            harness,
            stderr,
            shared.clone(),
            turn_seq,
        )
    });
    spawn_stdout_reader(
        app,
        agent_id,
        harness,
        stdout,
        shared,
        turn_seq,
        stderr_done,
    );
    Ok(())
}

fn string_at<'a>(value: &'a Value, paths: &[&[&str]]) -> Option<&'a str> {
    paths.iter().find_map(|path| {
        let mut current = value;
        for key in *path {
            current = current.get(*key)?;
        }
        current.as_str()
    })
}

fn event_type(value: &Value) -> &str {
    value.get("type").and_then(Value::as_str).unwrap_or("")
}

fn session_id(harness: Harness, value: &Value) -> Option<&str> {
    let id = match harness {
        Harness::Gemini => (event_type(value) == "init")
            .then(|| string_at(value, &[&["session_id"]]))
            .flatten(),
        Harness::Copilot => match event_type(value) {
            "session.start" | "session.resume" => string_at(value, &[&["data", "sessionId"]]),
            "result" => string_at(value, &[&["sessionId"]]),
            _ => None,
        },
        Harness::Antigravity => string_at(
            value,
            &[&["result", "conversation_id"], &["conversation_id"]],
        ),
        // Ollama keeps no sessions; the history lives in AgentState.
        Harness::Ollama => None,
        Harness::Codex | Harness::OpenCode | Harness::ClaudeCode => string_at(
            value,
            &[
                &["thread_id"],
                &["session_id"],
                &["sessionID"],
                &["part", "sessionID"],
                &["message", "sessionID"],
            ],
        ),
    };
    id.filter(|id| !id.is_empty())
}

/// What one turn's reader remembers between output lines.
#[derive(Default)]
struct TurnParse {
    /// Copilot messages already streamed as deltas, so their final copy is skipped.
    streamed: HashSet<String>,
    /// The failure the CLI itself reported, if any.
    error: Option<String>,
    /// Ollama: the stream finished normally.
    done: bool,
}

/// Reply text carried by one output line.
fn event_text(harness: Harness, value: &Value, turn: &mut TurnParse) -> Option<String> {
    let text = match harness {
        Harness::ClaudeCode => {
            if event_type(value) == "stream_event"
                && value["event"].get("type").and_then(Value::as_str) == Some("content_block_delta")
            {
                value["event"]["delta"].get("text").and_then(Value::as_str)
            } else {
                None
            }
        }
        Harness::Codex => {
            let item = value.get("item")?;
            if event_type(value) == "item.completed"
                && item.get("type").and_then(Value::as_str) == Some("agent_message")
            {
                item.get("text").and_then(Value::as_str)
            } else {
                None
            }
        }
        Harness::OpenCode => {
            if event_type(value) == "text" {
                string_at(value, &[&["part", "text"], &["text"]])
            } else {
                None
            }
        }
        Harness::Gemini => {
            if event_type(value) == "message" && value["role"] == "assistant" {
                value["content"].as_str()
            } else {
                None
            }
        }
        Harness::Copilot => {
            let data = &value["data"];
            // Subagents report through their parent's tool call; only the main reply counts.
            if data["parentToolCallId"].is_string() {
                return None;
            }
            let message_id = data["messageId"].as_str().unwrap_or("").to_string();
            match event_type(value) {
                "assistant.message_delta" => {
                    turn.streamed.insert(message_id);
                    data["deltaContent"].as_str()
                }
                "assistant.message" if !turn.streamed.contains(&message_id) => {
                    data["content"].as_str()
                }
                _ => None,
            }
        }
        Harness::Antigravity => {
            let step = &value["step_update"];
            if value["event"] == "step_update" && step["step_type"] == "agent_response" {
                step["text_delta"].as_str()
            } else {
                None
            }
        }
        Harness::Ollama => value["message"]["content"].as_str(),
    };
    text.filter(|t| !t.is_empty()).map(str::to_owned)
}

fn tool_event(harness: Harness, value: &Value) -> Option<(String, String)> {
    match harness {
        Harness::ClaudeCode => {
            if event_type(value) != "assistant" {
                return None;
            }
            let block = value["message"]["content"]
                .as_array()?
                .iter()
                .find(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))?;
            Some((
                block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string(),
                tool_detail(&block["input"]),
            ))
        }
        Harness::Codex => {
            let item = value.get("item")?;
            let kind = item.get("type").and_then(Value::as_str)?;
            if !matches!(kind, "command_execution" | "mcp_tool_call" | "file_change") {
                return None;
            }
            Some((
                kind.replace('_', " "),
                string_at(item, &[&["command"], &["server"], &["path"]])
                    .unwrap_or("")
                    .to_string(),
            ))
        }
        Harness::OpenCode => {
            let kind = event_type(value);
            if !matches!(kind, "tool" | "tool_use" | "tool-call") {
                return None;
            }
            Some((
                string_at(value, &[&["part", "tool"], &["name"]])
                    .unwrap_or("tool")
                    .to_string(),
                string_at(
                    value,
                    &[
                        &["part", "state", "input", "filePath"],
                        &["part", "state", "input", "pattern"],
                    ],
                )
                .unwrap_or("")
                .to_string(),
            ))
        }
        Harness::Gemini => (event_type(value) == "tool_use").then(|| {
            (
                value["tool_name"].as_str().unwrap_or("tool").to_string(),
                tool_detail(&value["parameters"]),
            )
        }),
        Harness::Copilot => {
            let data = &value["data"];
            (event_type(value) == "tool.execution_start" && !data["parentToolCallId"].is_string())
                .then(|| {
                    (
                        data["toolName"].as_str().unwrap_or("tool").to_string(),
                        tool_detail(&data["arguments"]),
                    )
                })
        }
        Harness::Antigravity => {
            let step = &value["step_update"];
            (value["event"] == "step_update"
                && step["step_type"] == "tool"
                && step["state"] == "ACTIVE")
                .then(|| {
                    let info = &step["tool_info"];
                    (
                        info["name"]
                            .as_str()
                            .or(step["tool_name"].as_str())
                            .unwrap_or("tool")
                            .to_string(),
                        tool_detail(&info["parameters"]),
                    )
                })
        }
        Harness::Ollama => None,
    }
}

/// (input tokens including cache reads, cache reads, output tokens).
fn token_usage(harness: Harness, value: &Value) -> Option<(u64, u64, u64)> {
    let count = |v: &Value, key: &str| v.get(key).and_then(Value::as_u64).unwrap_or(0);
    match harness {
        Harness::Gemini if event_type(value) == "result" => {
            // `input_tokens` already includes `cached`.
            let stats = value.get("stats")?;
            Some((
                count(stats, "input_tokens"),
                count(stats, "cached"),
                count(stats, "output_tokens"),
            ))
        }
        Harness::Copilot if event_type(value) == "assistant.usage" => {
            // `inputTokens` already includes cache reads and writes.
            let data = &value["data"];
            Some((
                count(data, "inputTokens"),
                count(data, "cacheReadTokens"),
                count(data, "outputTokens"),
            ))
        }
        Harness::Antigravity if value["event"] == "result" => {
            // `input_tokens` excludes cache reads; thinking is counted as output.
            let usage = value["result"].get("usage")?;
            let cached = count(usage, "cache_read_tokens");
            Some((
                count(usage, "input_tokens") + cached,
                cached,
                count(usage, "output_tokens") + count(usage, "thinking_tokens"),
            ))
        }
        Harness::Ollama if value["done"] == true => Some((
            count(value, "prompt_eval_count"),
            count(value, "prompt_eval_cached_count"),
            count(value, "eval_count"),
        )),
        Harness::Codex | Harness::ClaudeCode | Harness::OpenCode => {
            let usage = match harness {
                Harness::Codex if event_type(value) == "turn.completed" => value.get("usage")?,
                Harness::ClaudeCode if event_type(value) == "result" => value.get("usage")?,
                Harness::OpenCode => value.get("part")?.get("tokens")?,
                _ => return None,
            };
            let input = usage
                .get("input_tokens")
                .or_else(|| usage.get("input"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cached = usage
                .get("cached_input_tokens")
                .or_else(|| usage.get("cache_read_input_tokens"))
                .or_else(|| usage.get("cache").and_then(|cache| cache.get("read")))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output = usage
                .get("output_tokens")
                .or_else(|| usage.get("output"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Some((input, cached, output))
        }
        _ => None,
    }
}

/// A failure the CLI reports in its own output (rather than on stderr).
fn reported_error(harness: Harness, value: &Value) -> Option<String> {
    let message = match harness {
        Harness::Gemini if event_type(value) == "result" && value["status"] != "success" => Some(
            string_at(value, &[&["error", "message"]]).unwrap_or("Gemini CLI reported an error."),
        ),
        Harness::Gemini if event_type(value) == "error" => Some(
            string_at(value, &[&["message"], &["error", "message"]])
                .unwrap_or("Gemini CLI reported an error."),
        ),
        Harness::Copilot if event_type(value) == "session.error" => {
            Some(string_at(value, &[&["data", "message"]]).unwrap_or("Copilot reported an error."))
        }
        Harness::Antigravity
            if value["event"] == "result" && value["result"]["status"] != "SUCCESS" =>
        {
            Some(
                string_at(value, &[&["result", "error"]])
                    .filter(|e| !e.trim().is_empty())
                    .unwrap_or("Antigravity reported an error."),
            )
        }
        Harness::Ollama => {
            return value["error"].as_str().map(explain_ollama_error);
        }
        _ => None,
    };
    message.map(str::to_owned)
}

fn explain_ollama_error(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("couldn't connect")
        || lower.contains("failed to connect")
        || lower.contains("connection refused")
        || lower.starts_with("curl: (7)")
    {
        format!(
            "The Ollama server isn't answering at {}. Start it with `ollama serve` or open the Ollama app, then try again.",
            ollama_url()
        )
    } else if lower.contains("not found") && lower.contains("model") {
        format!(
            "{error}. Pull it with `ollama pull <model>`, or pick an installed model in Settings."
        )
    } else {
        error.to_owned()
    }
}

fn spawn_stdout_reader(
    app: AppHandle,
    agent_id: String,
    harness: Harness,
    stdout: ChildStdout,
    shared: Arc<Mutex<AgentState>>,
    turn_seq: u64,
    stderr_done: Option<mpsc::Receiver<()>>,
) {
    std::thread::spawn(move || {
        let mut accumulated = String::new();
        let mut cost_usd = 0.0;
        let mut input_tokens = 0;
        let mut cached_input_tokens = 0;
        let mut output_tokens = 0;
        let mut result_error = false;
        let mut result_interrupted = false;
        let mut turn = TurnParse::default();

        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };

            if let Some(id) = session_id(harness, &value) {
                if let Ok(mut state) = shared.lock() {
                    if state.turn_seq == turn_seq {
                        state.session_id = Some(id.to_string());
                    }
                }
            }
            if let Some(text) = event_text(harness, &value, &mut turn) {
                accumulated.push_str(&text);
                let _ = app.emit(
                    "council://delta",
                    json!({ "agent_id": agent_id, "text": text }),
                );
            }
            if let Some((name, detail)) = tool_event(harness, &value) {
                let _ = app.emit(
                    "council://tool",
                    json!({ "agent_id": agent_id, "name": name, "detail": detail }),
                );
            }
            if let Some((input, cached, output)) = token_usage(harness, &value) {
                input_tokens += input;
                cached_input_tokens += cached;
                output_tokens += output;
            }
            if let Some(message) = reported_error(harness, &value) {
                if turn.error.is_none() {
                    let _ = app.emit(
                        "council://error",
                        json!({ "agent_id": agent_id, "message": message }),
                    );
                    turn.error = Some(message);
                }
            }
            if harness == Harness::Ollama && value["done"] == true {
                turn.done = true;
            }

            if harness == Harness::ClaudeCode && event_type(&value) == "result" {
                if accumulated.is_empty() {
                    accumulated = value
                        .get("result")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                }
                cost_usd = value
                    .get("total_cost_usd")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                result_error = value
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                result_interrupted =
                    value.get("subtype").and_then(Value::as_str) == Some("error_during_execution");
            }
            if harness == Harness::OpenCode {
                cost_usd += value
                    .get("part")
                    .and_then(|p| p.get("cost"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
            }
        }

        // Let the stderr reader record its last line before it is used below.
        // Bounded, because a CLI's own child processes can hold stderr open.
        if let Some(done) = stderr_done {
            let _ = done.recv_timeout(Duration::from_secs(2));
        }

        let (interrupted, suppress, failed, last_error) = match shared.lock() {
            Ok(mut state) if state.turn_seq == turn_seq => {
                let interrupted = state.interrupted || result_interrupted;
                let suppress = state.suppress_end;
                let exited_badly = state
                    .child
                    .take()
                    .and_then(|mut child| child.wait().ok())
                    .is_some_and(|status| !status.success());
                let failed = exited_badly || result_error || turn.error.is_some();
                // Ollama's server forgets everything: the chat is the history kept here.
                if harness == Harness::Ollama && turn.done && !failed && !interrupted {
                    if let Some(user) = state.pending_user.take() {
                        state.history.push(json!({"role": "user", "content": user}));
                        state
                            .history
                            .push(json!({"role": "assistant", "content": accumulated}));
                    }
                }
                let last_error = match &turn.error {
                    Some(error) => error.clone(),
                    None => state.last_error.clone(),
                };
                (interrupted, suppress, failed, last_error)
            }
            _ => return,
        };

        if suppress {
            return;
        }
        // Quiet harnesses only surface stderr when the turn failed without
        // reporting why in its own output.
        let last_error = if harness.quiet_stderr() && failed && !interrupted && turn.error.is_none()
        {
            let message = if last_error.is_empty() {
                format!("{} exited with an error.", harness.label())
            } else if harness == Harness::Ollama {
                explain_ollama_error(&last_error)
            } else {
                last_error
            };
            let _ = app.emit(
                "council://error",
                json!({ "agent_id": agent_id, "message": message }),
            );
            message
        } else {
            last_error
        };
        if accumulated.is_empty() && !last_error.is_empty() {
            accumulated = format!("[{}]", last_error);
        }
        let _ = app.emit(
            "council://turn_end",
            json!({
                "agent_id": agent_id,
                "text": accumulated,
                "cost_usd": cost_usd,
                "input_tokens": input_tokens,
                "cached_input_tokens": cached_input_tokens,
                "output_tokens": output_tokens,
                "interrupted": interrupted,
                "is_error": failed && !interrupted,
            }),
        );
    });
}

fn tool_detail(input: &Value) -> String {
    // Claude, Gemini and Copilot use snake_case keys; Antigravity capitalizes them.
    for key in [
        "file_path",
        "absolute_path",
        "pattern",
        "path",
        "command",
        "AbsolutePath",
        "Path",
        "Pattern",
        "SearchPath",
        "DirectoryPath",
        "Query",
    ] {
        if let Some(value) = input.get(key).and_then(Value::as_str) {
            return value.to_string();
        }
    }
    String::new()
}

/// Reads one turn's stderr. Signals on the returned channel once it has
/// read everything.
fn spawn_stderr_reader(
    app: AppHandle,
    agent_id: String,
    harness: Harness,
    stderr: std::process::ChildStderr,
    shared: Arc<Mutex<AgentState>>,
    turn_seq: u64,
) -> mpsc::Receiver<()> {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let message = line.trim();
            if message.is_empty() || benign_cli_notice(message) {
                continue;
            }
            if let Ok(mut state) = shared.lock() {
                if state.turn_seq == turn_seq {
                    state.last_error = message.to_string();
                }
            }
            if !harness.quiet_stderr() {
                let _ = app.emit(
                    "council://error",
                    json!({ "agent_id": agent_id, "message": message }),
                );
            }
        }
        let _ = done.send(());
    });
    finished
}

fn benign_cli_notice(message: &str) -> bool {
    matches!(
        message,
        "Reading prompt from stdin..." | "Reading additional input from stdin..."
    ) || message.starts_with("WARNING: proceeding, even though we could not create PATH aliases:")
        // Gemini CLI start-up diagnostics.
        || message.starts_with("[STARTUP]")
        || message.starts_with("Ripgrep is not available")
        || message.starts_with("Loaded cached credentials")
}

#[tauri::command]
pub fn agent_interrupt(registry: State<'_, AgentRegistry>, agent_id: String) -> Result<(), String> {
    let shared = {
        let map = registry.0.lock().map_err(|_| "registry lock poisoned")?;
        map.get(&agent_id)
            .cloned()
            .ok_or_else(|| format!("no such agent: {agent_id}"))?
    };
    let mut state = shared.lock().map_err(|_| "agent state lock poisoned")?;
    state.interrupted = true;
    if let Some(child) = state.child.as_mut() {
        child.kill().map_err(|e| format!("interrupt failed: {e}"))?;
    }
    Ok(())
}

fn stop_agent(shared: Arc<Mutex<AgentState>>) {
    if let Ok(mut state) = shared.lock() {
        state.suppress_end = true;
        if let Some(mut child) = state.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[tauri::command]
pub fn agent_kill(registry: State<'_, AgentRegistry>, agent_id: String) -> Result<(), String> {
    let shared = registry
        .0
        .lock()
        .map_err(|_| "registry lock poisoned")?
        .remove(&agent_id);
    if let Some(shared) = shared {
        stop_agent(shared);
    }
    Ok(())
}

#[tauri::command]
pub fn agent_kill_all(registry: State<'_, AgentRegistry>) -> Result<(), String> {
    let agents: Vec<_> = registry
        .0
        .lock()
        .map_err(|_| "registry lock poisoned")?
        .drain()
        .map(|(_, state)| state)
        .collect();
    for state in agents {
        stop_agent(state);
    }
    Ok(())
}

#[tauri::command]
pub fn devlog(message: String) {
    eprintln!("[devlog] {message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(harness: Harness) -> AgentState {
        AgentState {
            harness,
            system_prompt: "You are a careful reviewer.".into(),
            model: "test/model-1".into(),
            codebase_dir: None,
            effort: "high".into(),
            session_id: None,
            child: None,
            turn_seq: 0,
            interrupted: false,
            suppress_end: false,
            last_error: String::new(),
            history: Vec::new(),
            pending_user: None,
        }
    }

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn harness_names_are_explicit() {
        assert_eq!(Harness::parse("codex"), Ok(Harness::Codex));
        assert_eq!(Harness::parse("opencode"), Ok(Harness::OpenCode));
        assert_eq!(Harness::parse("claude-code"), Ok(Harness::ClaudeCode));
        assert_eq!(Harness::parse("gemini"), Ok(Harness::Gemini));
        assert_eq!(Harness::parse("copilot"), Ok(Harness::Copilot));
        assert_eq!(Harness::parse("antigravity"), Ok(Harness::Antigravity));
        assert_eq!(Harness::parse("ollama"), Ok(Harness::Ollama));
        assert!(Harness::parse("claude").is_err());
        for harness in Harness::ALL {
            assert_eq!(Harness::parse(harness.id()), Ok(harness));
        }
    }

    #[test]
    fn model_ids_allow_provider_paths_but_not_shell_syntax() {
        assert!(valid_model("openai/gpt-5.6-terra"));
        assert!(valid_model("anthropic:claude-sonnet@latest"));
        assert!(!valid_model("model; touch /tmp/nope"));
    }

    #[test]
    fn codex_resume_uses_supported_resume_flags() {
        let first = state(Harness::Codex);
        let first_args = args(&command_with_exe(Path::new("/bin/codex"), &first, "hello"));
        assert!(first_args
            .windows(2)
            .any(|a| a == ["--sandbox", "read-only"]));
        assert_eq!(first_args.last().map(String::as_str), Some("-"));

        let mut resumed = state(Harness::Codex);
        resumed.session_id = Some("thread-123".into());
        let resumed_args = args(&command_with_exe(
            Path::new("/bin/codex"),
            &resumed,
            "continue",
        ));
        assert_eq!(&resumed_args[..3], ["exec", "resume", "thread-123"]);
        assert!(!resumed_args.iter().any(|arg| arg == "--sandbox"));
        assert!(resumed_args.iter().any(|arg| arg == "--json"));
        assert_eq!(resumed_args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn parses_each_harness_text_event() {
        let codex = json!({"type":"item.completed","item":{"type":"agent_message","text":"c"}});
        let open = json!({"type":"text","part":{"text":"o"}});
        let claude = json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"text":"a"}}});
        let gemini = json!({"type":"message","role":"assistant","content":"g","delta":true});
        let agy = json!({"event":"step_update","step_update":{"state":"ACTIVE","step_type":"agent_response","text_delta":"y"}});
        let ollama = json!({"model":"m","message":{"role":"assistant","content":"l"},"done":false});
        let text = |h, v: &Value| event_text(h, v, &mut TurnParse::default());
        assert_eq!(text(Harness::Codex, &codex).as_deref(), Some("c"));
        assert_eq!(text(Harness::OpenCode, &open).as_deref(), Some("o"));
        assert_eq!(text(Harness::ClaudeCode, &claude).as_deref(), Some("a"));
        assert_eq!(text(Harness::Gemini, &gemini).as_deref(), Some("g"));
        assert_eq!(text(Harness::Antigravity, &agy).as_deref(), Some("y"));
        assert_eq!(text(Harness::Ollama, &ollama).as_deref(), Some("l"));
        let user = json!({"type":"message","role":"user","content":"echo"});
        assert_eq!(text(Harness::Gemini, &user), None);
    }

    #[test]
    fn ignores_known_non_error_cli_notices() {
        assert!(benign_cli_notice("Reading prompt from stdin..."));
        assert!(benign_cli_notice("Reading additional input from stdin..."));
        assert!(benign_cli_notice(
            "WARNING: proceeding, even though we could not create PATH aliases: read-only"
        ));
        assert!(!benign_cli_notice("authentication failed"));
    }

    #[test]
    fn searches_install_dirs_a_finder_launch_would_miss() {
        let dirs = search_dirs();
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(dirs.contains(&PathBuf::from("/usr/local/bin")));
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            assert!(dirs.contains(&home.join(".local/bin")));
        }
        let unique: std::collections::HashSet<_> = dirs.iter().collect();
        assert_eq!(unique.len(), dirs.len(), "search dirs must not repeat");
    }

    #[test]
    fn reports_every_harness() {
        let status = harness_status();
        for id in [
            "codex",
            "opencode",
            "claude-code",
            "gemini",
            "copilot",
            "antigravity",
            "ollama",
        ] {
            assert!(status.contains_key(id), "missing {id}");
        }
    }

    #[test]
    fn parses_codex_usage_without_inventing_a_price() {
        let event = json!({
            "type": "turn.completed",
            "usage": {"input_tokens": 120, "cached_input_tokens": 80, "output_tokens": 30}
        });
        assert_eq!(token_usage(Harness::Codex, &event), Some((120, 80, 30)));
    }

    fn has(args: &[String], pair: [&str; 2]) -> bool {
        args.windows(2).any(|a| a == pair)
    }

    #[test]
    fn gemini_reads_stdin_in_plan_mode_and_resumes_by_id() {
        let mut s = state(Harness::Gemini);
        let first = args(&command_with_exe(Path::new("/bin/gemini"), &s, "hi"));
        assert!(has(&first, ["-p", ""]));
        assert!(has(&first, ["--output-format", "stream-json"]));
        assert!(has(&first, ["--approval-mode", "plan"]));
        assert!(has(&first, ["--model", "test/model-1"]));
        assert!(!first.contains(&"hi".to_string()), "prompt goes to stdin");
        let payload = stdin_payload(&s, "hi").unwrap();
        assert!(payload.starts_with("You are a careful reviewer."));
        assert!(payload.ends_with("hi"));

        s.session_id = Some("sess-1".into());
        let resumed = args(&command_with_exe(Path::new("/bin/gemini"), &s, "next"));
        assert!(has(&resumed, ["--resume", "sess-1"]));
        assert_eq!(stdin_payload(&s, "next").as_deref(), Some("next"));
    }

    #[test]
    fn copilot_gets_no_tools_for_discussion_and_read_tools_for_code() {
        let mut s = state(Harness::Copilot);
        let talk = args(&command_with_exe(Path::new("/bin/copilot"), &s, "hi"));
        assert_eq!(
            talk[0], "--available-tools",
            "an empty tool list, before any value"
        );
        assert!(talk.contains(&"--no-ask-user".to_string()));
        assert!(talk.contains(&"--model=test/model-1".to_string()));
        assert!(talk.contains(&"--reasoning-effort=high".to_string()));
        assert!(!talk.contains(&"-p".to_string()));

        s.codebase_dir = Some(PathBuf::from("/"));
        s.session_id = Some("c1".into());
        s.model = "auto".into();
        let code = args(&command_with_exe(Path::new("/bin/copilot"), &s, "hi"));
        assert!(code.contains(&COPILOT_READ_TOOLS.to_string()));
        assert!(code.contains(&"--resume=c1".to_string()));
        assert!(
            !code.iter().any(|a| a.starts_with("--reasoning-effort")),
            "auto refuses an effort setting"
        );
    }

    #[test]
    fn copilot_streams_deltas_once_and_skips_subagents() {
        let mut turn = TurnParse::default();
        let delta =
            json!({"type":"assistant.message_delta","data":{"messageId":"m1","deltaContent":"po"}});
        let whole = json!({"type":"assistant.message","data":{"messageId":"m1","content":"pong"}});
        let unstreamed =
            json!({"type":"assistant.message","data":{"messageId":"m2","content":"late"}});
        let sub = json!({"type":"assistant.message","data":{"messageId":"m3","content":"sub","parentToolCallId":"t"}});
        let h = Harness::Copilot;
        assert_eq!(event_text(h, &delta, &mut turn).as_deref(), Some("po"));
        assert_eq!(event_text(h, &whole, &mut turn), None);
        assert_eq!(
            event_text(h, &unstreamed, &mut turn).as_deref(),
            Some("late")
        );
        assert_eq!(event_text(h, &sub, &mut turn), None);

        let start = json!({"type":"session.start","data":{"sessionId":"s1"}});
        assert_eq!(session_id(h, &start), Some("s1"));
        let error =
            json!({"type":"session.error","data":{"message":"Model \"x\" is not available."}});
        assert_eq!(
            reported_error(h, &error).as_deref(),
            Some("Model \"x\" is not available.")
        );
    }

    #[test]
    fn antigravity_sends_one_stream_json_message() {
        let mut s = state(Harness::Antigravity);
        let a = args(&command_with_exe(Path::new("/bin/agy"), &s, "hi"));
        assert!(has(&a, ["--input-format", "stream-json"]));
        assert!(has(&a, ["--settings", ANTIGRAVITY_READ_ONLY]));
        assert!(has(&a, ["--effort", "high"]));
        let line = stdin_payload(&s, "say \"hi\"").unwrap();
        assert_eq!(line.matches('\n').count(), 1);
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(value["event"], "user");
        assert!(value["message"]["content"]
            .as_str()
            .unwrap()
            .ends_with("say \"hi\""));

        s.model = "gemini-3.8-flash-low".into();
        s.session_id = Some("d42".into());
        let resumed = args(&command_with_exe(Path::new("/bin/agy"), &s, "next"));
        assert!(has(&resumed, ["--conversation", "d42"]));
        assert!(
            !resumed.contains(&"--effort".to_string()),
            "the model id names its effort"
        );
    }

    #[test]
    fn antigravity_result_reports_usage_session_and_errors() {
        let h = Harness::Antigravity;
        let ok = json!({"event":"result","result":{"conversation_id":"d42","status":"SUCCESS","usage":{"input_tokens":100,"output_tokens":5,"thinking_tokens":2,"cache_read_tokens":40}}});
        assert_eq!(token_usage(h, &ok), Some((140, 40, 7)));
        assert_eq!(session_id(h, &ok), Some("d42"));
        assert_eq!(reported_error(h, &ok), None);
        let failed = json!({"event":"result","result":{"conversation_id":"","status":"ERROR","error":"You have exhausted your quota."}});
        assert_eq!(session_id(h, &failed), None);
        assert_eq!(
            reported_error(h, &failed).as_deref(),
            Some("You have exhausted your quota.")
        );
        let tool = json!({"event":"step_update","step_update":{"state":"ACTIVE","step_type":"tool","tool_info":{"name":"view_file","parameters":{"AbsolutePath":"/p/a.rs"}}}});
        assert_eq!(
            tool_event(h, &tool),
            Some(("view_file".to_string(), "/p/a.rs".to_string()))
        );
    }

    #[test]
    fn gemini_result_reports_usage_and_errors() {
        let h = Harness::Gemini;
        let ok = json!({"type":"result","status":"success","stats":{"input_tokens":9254,"output_tokens":1,"cached":4000}});
        assert_eq!(token_usage(h, &ok), Some((9254, 4000, 1)));
        assert_eq!(reported_error(h, &ok), None);
        let init = json!({"type":"init","session_id":"g1","model":"m"});
        assert_eq!(session_id(h, &init), Some("g1"));
        let failed = json!({"type":"result","status":"error","error":{"type":"Error","message":"[API Error: quota]"}});
        assert_eq!(
            reported_error(h, &failed).as_deref(),
            Some("[API Error: quota]")
        );
    }

    #[test]
    fn ollama_posts_the_whole_chat_to_the_local_server() {
        let mut s = state(Harness::Ollama);
        assert_eq!(s.harness.runner(), "curl");
        let a = args(&command_with_exe(Path::new("/usr/bin/curl"), &s, "hi"));
        assert!(has(&a, ["--data-binary", "@-"]));
        assert!(a.last().unwrap().ends_with("/api/chat"));

        s.history = vec![
            json!({"role":"user","content":"first"}),
            json!({"role":"assistant","content":"reply"}),
        ];
        let body: Value =
            serde_json::from_str(stdin_payload(&s, "second").unwrap().trim()).unwrap();
        assert_eq!(body["model"], "test/model-1");
        assert_eq!(body["stream"], true);
        let roles: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["system", "user", "assistant", "user"]);
        assert_eq!(
            body["messages"][0]["content"],
            "You are a careful reviewer."
        );
        assert_eq!(body["messages"][3]["content"], "second");
    }

    #[test]
    fn ollama_usage_errors_and_hosts() {
        let h = Harness::Ollama;
        let done = json!({"done":true,"message":{"content":""},"prompt_eval_count":29,"prompt_eval_cached_count":3,"eval_count":2});
        assert_eq!(token_usage(h, &done), Some((29, 3, 2)));
        let partial = json!({"done":false,"message":{"content":"x"}});
        assert_eq!(token_usage(h, &partial), None);
        let missing = json!({"error":"model 'llama9' not found"});
        assert!(reported_error(h, &missing).unwrap().contains("ollama pull"));
        assert!(
            explain_ollama_error("curl: (7) Failed to connect to 127.0.0.1 port 11434")
                .contains("ollama serve")
        );
        assert_eq!(ollama_host_url(None), "http://127.0.0.1:11434");
        assert_eq!(ollama_host_url(Some("0.0.0.0")), "http://127.0.0.1:11434");
        assert_eq!(ollama_host_url(Some(":8080")), "http://127.0.0.1:8080");
        assert_eq!(
            ollama_host_url(Some("https://llm.example")),
            "https://llm.example:443"
        );
        let tags = json!({"models":[{"name":"qwen3:0.6b"},{"model":"llama3.2:latest"}]});
        assert_eq!(ollama_tag_names(&tags), ["qwen3:0.6b", "llama3.2:latest"]);
    }

    #[test]
    fn quiet_harnesses_skip_gemini_start_up_noise() {
        assert!(benign_cli_notice(
            "[STARTUP] Phase 'cleanup_ops' was started but never ended."
        ));
        assert!(benign_cli_notice(
            "Ripgrep is not available. Falling back to GrepTool."
        ));
        assert!(Harness::Gemini.quiet_stderr());
        assert!(!Harness::Codex.quiet_stderr());
    }

    /// One real turn through the same command builder and parsers the app
    /// uses: (reply, reported error, exit success).
    fn live_turn(state: &mut AgentState, message: &str) -> (String, Option<String>, bool) {
        let mut child = command_for(state, message).unwrap().spawn().unwrap();
        if let Some(payload) = stdin_payload(state, message) {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
        }
        let mut turn = TurnParse::default();
        let mut reply = String::new();
        let stdout = child.stdout.take().unwrap();
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(id) = session_id(state.harness, &value) {
                state.session_id = Some(id.to_string());
            }
            if let Some(text) = event_text(state.harness, &value, &mut turn) {
                reply.push_str(&text);
            }
            if let Some(error) = reported_error(state.harness, &value) {
                turn.error.get_or_insert(error);
            }
        }
        let ok = child.wait().unwrap().success();
        if state.harness == Harness::Ollama && ok {
            state
                .history
                .push(json!({"role": "user", "content": message}));
            state
                .history
                .push(json!({"role": "assistant", "content": reply}));
        }
        (reply, turn.error, ok)
    }

    /// Spends a few tokens on each installed CLI. Run on purpose with
    /// `CONCLAIVE_LIVE=gemini=MODEL,ollama=MODEL cargo test live_ -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_two_turn_memory() {
        let wanted = std::env::var("CONCLAIVE_LIVE").unwrap_or_default();
        for pair in wanted.split(',').filter(|p| !p.is_empty()) {
            let (id, model) = pair.split_once('=').unwrap();
            let mut s = state(Harness::parse(id).unwrap());
            s.model = model.into();
            s.effort = "low".into();
            s.system_prompt = "You are terse. Never use tools.".into();
            let (first, error, ok) = live_turn(&mut s, "Remember the word zebra. Reply only: ok");
            eprintln!(
                "[{id}] turn 1 ok={ok} error={error:?} reply={first:?} session={:?}",
                s.session_id
            );
            assert!(ok && error.is_none(), "{id} turn 1 failed");
            let (second, error, ok) = live_turn(
                &mut s,
                "Which word did I ask you to remember? Reply with that word only.",
            );
            eprintln!("[{id}] turn 2 ok={ok} error={error:?} reply={second:?}");
            assert!(ok && error.is_none(), "{id} turn 2 failed");
            assert!(
                second.to_lowercase().contains("zebra"),
                "{id} forgot the conversation"
            );
        }
    }
}
