//! The Claude Code headless worker (`claude -p --output-format stream-json --verbose`):
//! lets non-Claude leads (Antigravity `agy`, Codex, or shell) dispatch bounded edit or read
//! briefs to Claude Code in an isolated worktree (edit) or strictly read-only toolset (read).
use crate::{
    codex::{self, Outcome, WorkerProcess},
    copilot::{self, Event},
    git, paths, process,
    quota::Usage,
    result::{Meta, Tokens, Worker as Report},
    status::Progress,
    worker::Worker,
    Error, Res,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

/// Official Claude Code CLI alias for the latest Opus model (user policy: reliability over cost).
pub const MODEL: &str = "opus";
/// Highest non-max effort supported by Claude Code (`claude --help`: low, medium, high, xhigh, max).
pub const EFFORT: &str = "xhigh";
/// Maximum allowed nested baton delegation depth to prevent infinite agent-calls-agent loops.
pub const MAX_DEPTH: u32 = 2;

pub const READ_TOOLS: &str = "Read,Grep,Glob";
pub const EDIT_TOOLS: &str = "Read,Grep,Glob,Edit,Write,Bash";
pub const READ_DISALLOWED_TOOLS: &str =
    "Edit,Write,MultiEdit,NotebookEdit,Bash,WebFetch,WebSearch";

const TAIL: &str = r#"

End your reply with ONE JSON object of this shape:
{"status": "done"|"partial"|"blocked"|"needs_decision", "notes": "...", "questions": [...]}
notes is what you did, or the whole answer the Goal asks for with file:line for every number;
the lead reads nothing else. Put any decisions needed from the lead in questions.
"#;

/// Current baton delegation nesting depth from `BATON_DEPTH` (default 0).
pub fn depth() -> Res<u32> {
    match std::env::var("BATON_DEPTH") {
        Err(_) => Ok(0),
        Ok(raw) if raw.trim().is_empty() => Ok(0),
        Ok(raw) => raw
            .trim()
            .parse::<u32>()
            .map_err(|_| Error::usage(format!("invalid BATON_DEPTH value: {raw}"))),
    }
}

/// Reject nested baton delegations once `BATON_DEPTH >= MAX_DEPTH`.
pub fn guard_depth() -> Res<u32> {
    let current = depth()?;
    if current >= MAX_DEPTH {
        return Err(Error::usage(format!(
            "refusing nested baton delegation: BATON_DEPTH is {current} (max {MAX_DEPTH})"
        )));
    }
    Ok(current)
}

/// Claude-specific quota, rate-limit, and auth failure detection.
pub fn quota_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == "429")
        || [
            "usage limit",
            "rate limit",
            "rate_limit",
            "quota",
            "hit your limit",
            "you've hit your",
            "limit reached",
            "session limit",
            "weekly limit",
            "5-hour limit",
            "5h limit",
            "credit balance",
            "authentication required",
            "not logged in",
            "please run /login",
            "invalid api key",
            "oauth token",
        ]
        .iter()
        .any(|s| lower.contains(s))
}

/// Whether a limit message is about this run's model alone ("You've hit your Fable limit").
pub fn one_model_limit(message: &str, model: &str) -> bool {
    let (message, model) = (message.to_lowercase(), model.to_lowercase());
    let words: Vec<&str> = message
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.contains(|c: char| c.is_ascii_alphabetic()))
        .collect();
    model
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|name| !["", "claude"].contains(name))
        .any(|name| words.windows(2).any(|w| w == [name, "limit"]))
}

/// Check cached Claude Code quota before spawning a headless process.
/// Returns `Ok(())` when no Claude quota cache exists (fresh machine or fake-worker tests)
/// or when all active windows still have remaining capacity.
pub fn preflight_quota(home: &Path) -> Res<()> {
    if std::env::var("BATON_CLAUDE_IGNORE_QUOTA").as_deref() == Ok("1") {
        return Ok(());
    }
    let usage = Usage::cached(home);
    let source = usage.source("claude");
    if source.is_null() {
        return Ok(());
    }
    if source["exhausted"] == true {
        let msg = source["error"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("claude quota marked exhausted");
        return Err(Error::new(4, msg));
    }
    let now = paths::now();
    if let Some(windows) = source["windows"].as_array() {
        for w in windows {
            let label = w["window"]
                .as_str()
                .or_else(|| w["name"].as_str())
                .or_else(|| w["id"].as_str())
                .unwrap_or("quota");
            let used = w["used"]
                .as_f64()
                .or_else(|| w["used_fraction"].as_f64())
                .or_else(|| w["used_percent"].as_f64().map(|v| v / 100.0))
                .or_else(|| w["remaining_fraction"].as_f64().map(|v| 1.0 - v));
            let resets_at = w["resets_at"].as_u64().unwrap_or(0);
            if let Some(used) = used {
                if used >= 1.0 && (resets_at == 0 || resets_at > now) {
                    return Err(Error::new(
                        4,
                        format!("claude {label} bucket exhausted (0% remaining)"),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Construct the `claude -p` command with mode-appropriate permissions, scrubbed env,
/// `CLAUDECODE` removal, `BATON_WORKER=claude`, and incremented `BATON_DEPTH`.
pub fn build_command(meta: &Meta, binary: &OsStr, next_depth: u32) -> Command {
    let mut command = Command::new(binary);
    let model = if meta.model.is_empty() {
        MODEL
    } else {
        meta.model.as_str()
    };
    command.args([
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--disable-slash-commands",
        "--strict-mcp-config",
        "--exclude-dynamic-system-prompt-sections",
        "--model",
        model,
    ]);
    if !meta.effort.is_empty() {
        command.args(["--effort", &meta.effort]);
    }
    if meta.mode == "read" {
        command
            .args([
                "--tools",
                READ_TOOLS,
                "--allowedTools",
                READ_TOOLS,
                "--disallowedTools",
                READ_DISALLOWED_TOOLS,
                "--permission-mode",
                "dontAsk",
                "--permission-prompts",
                "none",
                "--add-dir",
            ])
            .arg(&meta.worktree);
    } else {
        command.args([
            "--tools",
            EDIT_TOOLS,
            "--permission-mode",
            "bypassPermissions",
            "--permission-prompts",
            "none",
        ]);
    }
    codex::scrub(&mut command, &meta.task);
    for name in ["XDG_CONFIG_HOME", "XDG_CACHE_HOME", "CLAUDE_CONFIG_DIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    // Never let Claude Code refuse to spawn due to inherited nested-session markers.
    command
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .env_remove("CLAUDE_CODE_SESSION_ID");
    command.env("BATON_WORKER", "claude");
    command.env("BATON_DEPTH", next_depth.to_string());
    command
}

fn usage_tokens(u: &Value) -> Option<Tokens> {
    if !u.is_object() {
        return None;
    }
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let cache_read = n(&u["cache_read_input_tokens"]);
    let cache_write = n(&u["cache_creation_input_tokens"]);
    let input = n(&u["input_tokens"])
        .saturating_add(cache_read)
        .saturating_add(cache_write);
    let output = n(&u["output_tokens"]);
    Some(Tokens {
        input,
        cached: cache_read,
        output,
        premium_requests: None,
    })
}

/// Incremental state accumulated from `claude -p --output-format stream-json --verbose`.
#[derive(Default)]
pub struct StreamState {
    pub session_id: Option<String>,
    pub commands: usize,
    pub last: String,
    pub message: String,
    pub structured_output: Option<String>,
    pub error: String,
    pub failed: bool,
    pub exhausted: bool,
    pub cost_usd: Option<f64>,
    pub num_turns: Option<u64>,
    pub tokens: Tokens,
    authoritative_tokens: bool,
    seen_tools: BTreeSet<String>,
    per_message_tokens: BTreeMap<String, Tokens>,
}

impl StreamState {
    /// Process one parsed JSON line from Claude Code `stream-json` stdout.
    /// Returns optional log lines to record.
    pub fn apply(&mut self, event: &Value) -> Vec<String> {
        let mut logs = Vec::new();
        if let Some(id) = event["session_id"].as_str().filter(|s| !s.is_empty()) {
            self.session_id = Some(id.to_string());
        }
        match event["type"].as_str().unwrap_or("") {
            "system" => {
                if event["subtype"] == "init" {
                    if let Some(model) = event["model"].as_str().filter(|s| !s.is_empty()) {
                        logs.push(format!("claude init: {model}"));
                    }
                }
            }
            "assistant" => {
                let msg = &event["message"];
                if let Some(items) = msg["content"].as_array() {
                    let mut texts = Vec::new();
                    for item in items {
                        match item["type"].as_str().unwrap_or("") {
                            "tool_use" => {
                                let tool_id = item["id"]
                                    .as_str()
                                    .map(String::from)
                                    .unwrap_or_else(|| format!("anon-{}", self.seen_tools.len()));
                                if self.seen_tools.insert(tool_id) {
                                    self.commands += 1;
                                    let name = item["name"].as_str().unwrap_or("tool");
                                    let input = &item["input"];
                                    let target = input["command"]
                                        .as_str()
                                        .or(input["file_path"].as_str())
                                        .or(input["path"].as_str())
                                        .or(input["pattern"].as_str())
                                        .unwrap_or("");
                                    let label = if target.is_empty() {
                                        name.to_string()
                                    } else {
                                        codex::display_command(&format!("{name} {target}"))
                                    };
                                    self.last = label.clone();
                                    logs.push(format!("tool: {label}"));
                                }
                            }
                            "text" => {
                                if let Some(t) =
                                    item["text"].as_str().filter(|s| !s.trim().is_empty())
                                {
                                    texts.push(t);
                                }
                            }
                            _ => {}
                        }
                    }
                    if !texts.is_empty() {
                        let joined = texts.join("\n");
                        self.last = crate::result::first(&joined, 120);
                        self.message = joined;
                    }
                }
                if !self.authoritative_tokens {
                    if let Some(tok) = usage_tokens(&msg["usage"]) {
                        let msg_id = msg["id"]
                            .as_str()
                            .map(String::from)
                            .unwrap_or_else(|| format!("m-{}", self.per_message_tokens.len()));
                        self.per_message_tokens.insert(msg_id, tok);
                        self.tokens = self.per_message_tokens.values().fold(
                            Tokens::default(),
                            |mut acc, t| {
                                acc.input = acc.input.saturating_add(t.input);
                                acc.cached = acc.cached.saturating_add(t.cached);
                                acc.output = acc.output.saturating_add(t.output);
                                acc
                            },
                        );
                    }
                }
            }
            "result" => {
                if let Some(tok) = usage_tokens(&event["usage"]) {
                    self.tokens = tok;
                    self.authoritative_tokens = true;
                }
                self.cost_usd = event["total_cost_usd"].as_f64();
                self.num_turns = event["num_turns"].as_u64();
                if let Some(cost) = self.cost_usd {
                    let turns = self.num_turns.unwrap_or(0);
                    logs.push(format!("claude result: {turns} turns, ${cost:.4}"));
                }
                let subtype = event["subtype"].as_str().unwrap_or("");
                let is_error = event["is_error"] == true || subtype.starts_with("error");
                if is_error {
                    self.failed = true;
                    let from_errors = event["errors"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .filter(|s| !s.is_empty());
                    let msg = event["result"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(String::from)
                        .or(from_errors)
                        .or_else(|| event["error"].as_str().map(String::from))
                        .unwrap_or_else(|| format!("claude failed ({subtype})"));
                    self.error = codex::one_line(&msg);
                    self.exhausted |= quota_error(&msg);
                    logs.push(msg);
                } else {
                    if event["structured_output"].is_object() {
                        self.structured_output = Some(event["structured_output"].to_string());
                    }
                    if let Some(text) = event["result"].as_str().filter(|s| !s.trim().is_empty()) {
                        self.message = text.to_string();
                        self.last = crate::result::first(text, 120);
                    }
                }
            }
            "error" => {
                self.failed = true;
                let msg = event["error"]["message"]
                    .as_str()
                    .or(event["message"].as_str())
                    .or(event["error"].as_str())
                    .unwrap_or("claude error");
                self.error = codex::one_line(msg);
                self.exhausted |= quota_error(msg);
                logs.push(msg.to_string());
            }
            _ => {}
        }
        logs
    }

    pub fn final_payload(&self) -> &str {
        self.structured_output
            .as_deref()
            .unwrap_or(&self.message)
    }
}

#[derive(Default)]
pub struct Claude {
    brief: Option<String>,
}

impl Worker for Claude {
    fn turn(
        &mut self,
        dir: &Path,
        meta: &mut Meta,
        input: &str,
        resume: bool,
        progress: &mut Progress,
    ) -> Res<(Outcome, Report)> {
        let current_depth = guard_depth()?;
        let home = dir
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| paths::home().unwrap_or_default());
        preflight_quota(&home)?;

        let binary = process::executable("claude");
        let binary =
            if Path::new(&binary).components().count() > 1 && Path::new(&binary).is_relative() {
                std::env::current_dir()?.join(binary).into_os_string()
            } else {
                binary
            };
        let mut command = build_command(meta, &binary, current_depth + 1);

        // Because `--no-session-persistence` avoids cluttering the user's interactive session list,
        // an automatic fix round starts a fresh `-p` turn with the original brief and current diff.
        let body = if !resume {
            self.brief = Some(input.to_string());
            input.to_string()
        } else if let Some(orig) = &self.brief {
            let diff = if !meta.base_commit.is_empty() {
                git::run(Path::new(&meta.worktree), &["diff", &meta.base_commit, "--"])
                    .unwrap_or_default()
            } else {
                String::new()
            };
            format!("{orig}\n\n{input}\n\nCurrent diff:\n{diff}")
        } else {
            // Explicit `baton fix` already includes brief, fix notes, and diff.
            input.to_string()
        };

        let mut child = WorkerProcess(
            command
                .current_dir(&meta.worktree)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .map_err(|e| Error::new(1, format!("cannot start claude: {e}")))?,
        );

        if let Some(mut stdin) = child.stdin.take() {
            let mode_note = if meta.mode == "read" {
                "\n\nYou are read-only. Inspect the files needed for this brief; never edit, create, or delete files."
            } else {
                "\n\nStay inside the files listed in the brief."
            };
            let prompt = format!("{body}{mode_note}{TAIL}");
            std::thread::spawn(move || {
                let _ = stdin.write_all(prompt.as_bytes());
            });
        }

        let (tx, rx) = mpsc::channel();
        if let Some(stdout) = child.stdout.take() {
            copilot::reader(stdout, tx.clone(), false);
        }
        if let Some(stderr) = child.stderr.take() {
            copilot::reader(stderr, tx.clone(), true);
        }
        drop(tx);

        let mut events = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("events.jsonl"))?;
        let prior_tokens = progress.status.tokens.clone();
        let prior_commands = progress.status.commands;
        let start = Instant::now();
        let mut state = StreamState::default();
        let mut timed_out = false;
        let mut disconnected = false;
        let mut exited = None;

        progress.status.phase = "working".into();
        progress.log(if resume {
            "starting claude fix turn"
        } else {
            "claude started"
        })?;

        loop {
            if start.elapsed().as_secs() >= meta.timeout {
                codex::kill_group(&mut child);
                timed_out = true;
                state.error = "worker timed out".into();
                break;
            }
            if disconnected {
                std::thread::sleep(Duration::from_millis(25));
            } else {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(Event::Out(line)) => {
                        writeln!(events, "{line}")?;
                        if let Ok(event) = serde_json::from_str::<Value>(&line) {
                            let logs = state.apply(&event);
                            if let Some(id) = state.session_id.as_deref() {
                                if meta.thread_id.as_deref() != Some(id) {
                                    meta.thread_id = Some(id.to_string());
                                    paths::write_json(&dir.join("meta.json"), meta)?;
                                }
                            }
                            progress.status.commands = prior_commands + state.commands;
                            if !state.last.is_empty() {
                                progress.status.last = state.last.clone();
                            }
                            progress.status.tokens = Tokens {
                                premium_requests: None,
                                input: prior_tokens.input.saturating_add(state.tokens.input),
                                cached: prior_tokens.cached.saturating_add(state.tokens.cached),
                                output: prior_tokens.output.saturating_add(state.tokens.output),
                            };
                            for msg in logs {
                                progress.log(&msg)?;
                            }
                        }
                    }
                    Ok(Event::Err(line)) => {
                        progress.log(&line)?;
                        if quota_error(&line) {
                            state.exhausted = true;
                            state.failed = true;
                            state.error = codex::one_line(&line);
                        } else if !state.failed {
                            state.error =
                                crate::result::tail(&format!("{}\n{line}", state.error), 3000);
                        }
                    }
                    Ok(Event::ReadError(e)) => {
                        state.failed = true;
                        state.error = e;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => disconnected = true,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            progress.update()?;
            if state.exhausted {
                codex::kill_group(&mut child);
                break;
            }
            if exited.is_none() {
                exited = child.try_wait()?;
            }
            if disconnected && exited.is_some() {
                break;
            }
        }

        let payload = state.final_payload().to_string();
        let success = !timed_out
            && !state.failed
            && !payload.is_empty()
            && exited.is_some_and(|s| s.success());
        fs::write(dir.join("last.json"), &payload)?;
        if !success && state.error.trim().is_empty() {
            state.error = "claude exited without a reply".into();
        }
        Ok((
            Outcome {
                success,
                timed_out,
                exhausted: state.exhausted,
                error: state.error.trim().into(),
            },
            copilot::report(&payload, success),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_meta(mode: &str) -> Meta {
        Meta {
            task: "t-claude-1".into(),
            agent: "claude".into(),
            model: MODEL.into(),
            effort: EFFORT.into(),
            mode: mode.into(),
            task_type: "implement".into(),
            difficulty: 2,
            base: "HEAD".into(),
            base_commit: "abc123".into(),
            base_branch: "main".into(),
            repo_root: "/tmp/repo".into(),
            worktree: "/tmp/wt/t-claude-1".into(),
            branch: "baton/t-claude-1".into(),
            thread_id: None,
            timeout: 600,
            rounds: 0,
            auto_fix: 1,
            closed: false,
            acp: false,
            acp_cmd: None,
        }
    }

    #[test]
    fn build_command_edit_and_read_flags_and_env() {
        let edit_meta = sample_meta("edit");
        let cmd = build_command(&edit_meta, OsStr::new("/usr/bin/claude"), 1);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for pair in [
            ("-p", ""),
            ("--output-format", "stream-json"),
            ("--verbose", ""),
            ("--no-session-persistence", ""),
            ("--disable-slash-commands", ""),
            ("--strict-mcp-config", ""),
            ("--model", "opus"),
            ("--effort", "xhigh"),
            ("--tools", EDIT_TOOLS),
            ("--permission-mode", "bypassPermissions"),
            ("--permission-prompts", "none"),
        ] {
            if pair.1.is_empty() {
                assert!(args.iter().any(|a| a == pair.0), "missing {}: {args:?}", pair.0);
            } else {
                assert!(
                    args.windows(2).any(|w| w[0] == pair.0 && w[1] == pair.1),
                    "missing {} {}: {args:?}",
                    pair.0,
                    pair.1
                );
            }
        }
        assert!(!args.iter().any(|a| a == "--disallowedTools"));
        let envs: BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(envs.get("BATON_WORKER").and_then(|v| v.as_deref()), Some("claude"));
        assert_eq!(envs.get("BATON_DEPTH").and_then(|v| v.as_deref()), Some("1"));
        assert_eq!(envs.get("BATON_TASK").and_then(|v| v.as_deref()), Some("t-claude-1"));
        assert_eq!(envs.get("CLAUDECODE").and_then(|v| v.as_deref()), None);
        assert_eq!(
            envs.get("CLAUDE_CODE_ENTRYPOINT").and_then(|v| v.as_deref()),
            None
        );

        let read_meta = sample_meta("read");
        let read_cmd = build_command(&read_meta, OsStr::new("/usr/bin/claude"), 2);
        let read_args: Vec<String> = read_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for (flag, val) in [
            ("--tools", READ_TOOLS),
            ("--allowedTools", READ_TOOLS),
            ("--disallowedTools", READ_DISALLOWED_TOOLS),
            ("--permission-mode", "dontAsk"),
            ("--permission-prompts", "none"),
            ("--add-dir", "/tmp/wt/t-claude-1"),
        ] {
            assert!(
                read_args.windows(2).any(|w| w[0] == flag && w[1] == val),
                "missing {flag} {val}: {read_args:?}"
            );
        }
        assert!(!read_args.iter().any(|a| a == "bypassPermissions"));
    }

    #[test]
    fn stream_json_parses_init_tools_tokens_and_result() {
        let mut state = StreamState::default();
        state.apply(&json!({
            "type": "system",
            "subtype": "init",
            "session_id": "sess-abc-123",
            "model": "claude-opus-5-5"
        }));
        assert_eq!(state.session_id.as_deref(), Some("sess-abc-123"));

        // Assistant turn with tool_use + duplicate partial event for the same tool_use id
        let tool_event = json!({
            "type": "assistant",
            "session_id": "sess-abc-123",
            "message": {
                "id": "msg_1",
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "tu_1", "name": "Read", "input": {"file_path": "src/main.rs"}}
                ],
                "usage": {
                    "input_tokens": 100,
                    "cache_creation_input_tokens": 50,
                    "cache_read_input_tokens": 300,
                    "output_tokens": 40
                }
            }
        });
        state.apply(&tool_event);
        state.apply(&tool_event); // duplicate id must not double count
        assert_eq!(state.commands, 1);
        assert_eq!(state.last, "Read src/main.rs");
        assert_eq!(state.tokens.input, 450);
        assert_eq!(state.tokens.cached, 300);
        assert_eq!(state.tokens.output, 40);

        // Final result overrides with authoritative totals
        state.apply(&json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "session_id": "sess-abc-123",
            "num_turns": 2,
            "total_cost_usd": 0.042,
            "result": "Done. {\"status\":\"done\",\"notes\":\"inspected main.rs\",\"questions\":[]}",
            "usage": {
                "input_tokens": 200,
                "cache_creation_input_tokens": 100,
                "cache_read_input_tokens": 700,
                "output_tokens": 85
            }
        }));
        assert!(!state.failed);
        assert!(!state.exhausted);
        assert_eq!(state.tokens.input, 1000);
        assert_eq!(state.tokens.cached, 700);
        assert_eq!(state.tokens.output, 85);
        assert_eq!(state.num_turns, Some(2));
        assert_eq!(state.cost_usd, Some(0.042));
        let report = copilot::report(state.final_payload(), true);
        assert_eq!(report.status, "done");
        assert_eq!(report.notes, "inspected main.rs");
    }

    #[test]
    fn stream_json_handles_structured_output_and_quota_errors() {
        let mut ok_state = StreamState::default();
        ok_state.apply(&json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "structured_output": {"status": "done", "notes": "from schema", "questions": []}
        }));
        let report = copilot::report(ok_state.final_payload(), true);
        assert_eq!(report.status, "done");
        assert_eq!(report.notes, "from schema");

        let mut err_state = StreamState::default();
        err_state.apply(&json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
            "result": "You've hit your limit · resets 5pm (UTC)"
        }));
        assert!(err_state.failed);
        assert!(err_state.exhausted);
        assert!(err_state.error.contains("hit your limit"));

        for m in [
            "Rate limit reached",
            "HTTP 429 Too Many Requests",
            "You've hit your 5-hour limit",
            "Please run /login",
            "usage limit exceeded",
        ] {
            assert!(quota_error(m), "{m}");
        }
        for m in ["recursion limit exceeded", "file not found", "error at line 4290"] {
            assert!(!quota_error(m), "{m}");
        }

        assert!(one_model_limit("You've hit your Fable limit · resets Dec 27", "fable"));
        assert!(one_model_limit("You've hit your Opus limit", "claude-opus-5-5"));
        for m in ["You've hit your 5-hour limit", "You've hit your session limit", "You've hit your limit"] {
            assert!(!one_model_limit(m, "claude-opus-5-5"), "{m}");
        }
    }
}
