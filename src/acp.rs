//! Native ACP (Agent Client Protocol) JSON-RPC 2.0 stdio worker driver.

use crate::{
    brief,
    codex::{self, Outcome, WorkerProcess},
    git, paths,
    result::{self, Meta, Tokens, Worker as Report},
    status::Progress,
    usage,
    worker::{self, Worker},
    Error, Res,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::process::CommandExt,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_GRACE: Duration = Duration::from_secs(1);
const LISTED: usize = 200;
#[cfg(not(test))]
const WALK: usize = 50_000;
#[cfg(test)]
const WALK: usize = 300;

// Kept in sync with src/agy.rs so BATON_AGY_TOOLS enforces identical PreToolUse allowlists.
const READ_TOOLS: &[&str] = &["read_file", "view_file", "grep_search", "finish"];
const EDIT_TOOLS: &[&str] = &[
    "read_file",
    "view_file",
    "list_dir",
    "find_by_name",
    "grep_search",
    "write_file",
    "write_to_file",
    "edit_file",
    "replace_file_content",
    "multi_replace_file_content",
    "finish",
];

const JSON_CONTRACT_TAIL: &str = r#"

End your reply with ONE JSON object of this shape:
{"status": "done"|"partial"|"blocked"|"needs_decision", "notes": "...", "questions": [...]}
notes is what you did, or the whole answer the Goal asks for with file:line for every number;
the lead reads nothing else. Put any decisions needed from the lead in questions.
"#;

const VALID_REPORT_STATUSES: [&str; 4] = ["done", "partial", "blocked", "needs_decision"];

enum Event {
    Out(String),
    Err(String),
    ReadError(String),
}

enum RpcWait {
    Response(Value),
    TimedOut,
    Exhausted(String),
    Disconnected(String),
}

pub struct Acp {
    child: Option<WorkerProcess>,
    stdin_tx: Option<Sender<String>>,
    events: Receiver<Event>,
    dir: PathBuf,
    worktree: PathBuf,
    mode: String,
    is_agy: bool,
    initialized: bool,
    session_id: Option<String>,
    next_id: u64,
    counted: BTreeSet<String>,
    tokens: Tokens,
    preamble: Option<String>,
}

fn allowed_tools(meta: &Meta) -> String {
    if meta.mode == "edit" {
        EDIT_TOOLS.join(",")
    } else {
        READ_TOOLS.join(",")
    }
}

fn resolve_binary(raw: OsString) -> Res<OsString> {
    let path = Path::new(&raw);
    if path.is_relative() && path.components().count() > 1 {
        Ok(std::env::current_dir()?.join(path).into_os_string())
    } else {
        Ok(raw)
    }
}

/// Split an ACP command string into `(program, args)` respecting single/double quotes and
/// backslash escapes.
pub fn split_cmd(cmd: &str) -> Res<(String, Vec<String>)> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Unquoted,
        Single,
        Double,
    }

    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut state = State::Unquoted;
    let mut chars = cmd.chars().peekable();

    while let Some(c) = chars.next() {
        match state {
            State::Unquoted => match c {
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '\'' => {
                    state = State::Single;
                    in_token = true;
                }
                '"' => {
                    state = State::Double;
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    } else {
                        current.push('\\');
                    }
                }
                _ => {
                    current.push(c);
                    in_token = true;
                }
            },
            State::Single => {
                if c == '\'' {
                    state = State::Unquoted;
                } else {
                    current.push(c);
                }
            }
            State::Double => match c {
                '"' => state = State::Unquoted,
                '\\' => {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            current.push(chars.next().unwrap());
                        } else {
                            current.push('\\');
                        }
                    } else {
                        current.push('\\');
                    }
                }
                _ => current.push(c),
            },
        }
    }

    if state != State::Unquoted {
        return Err(Error::usage("unterminated quote in ACP command"));
    }
    if in_token {
        args.push(current);
    }
    let mut iter = args.into_iter();
    let prog = iter
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::usage("empty ACP command"))?;
    Ok((prog, iter.collect()))
}

fn acp_preamble(meta: &Meta, files: &[String]) -> String {
    let root = Path::new(&meta.worktree);
    let mut text = format!(
        "Workspace root: {root}\nEvery path in this brief is relative to {root}. Never list, search or read anything outside it, except a skill's SKILL.md and the files it links to under {plugins}.\n",
        root = meta.worktree,
        plugins = usage::user_home().join(".gemini/config/plugins").display()
    );
    text.push_str(if meta.mode == "read" {
        "Read only: never create or edit files and never run commands.\n"
    } else {
        "Stay inside the files listed in the brief. Never run commands; baton runs the acceptance commands.\n"
    });
    if meta.mode == "read" {
        let (paths, more) = listed(root, files);
        if !paths.is_empty() {
            text.push_str("Files in scope:\n");
            for path in paths {
                text.push_str(&format!("- {}\n", root.join(path).display()));
            }
        }
        if more {
            text.push_str(&format!(
                "This file list is incomplete (at most {LISTED} paths); use grep_search inside the root for the rest.\n"
            ));
        }
    }
    text.push('\n');
    text
}

fn listed(root: &Path, files: &[String]) -> (Vec<String>, bool) {
    let patterns: Vec<String> = files
        .iter()
        .filter_map(|line| {
            let pattern = line.split(|c: char| c == '`' || c.is_whitespace()).next()?;
            let pattern = match Path::new(pattern).strip_prefix(root) {
                Ok(relative) => relative.to_string_lossy().into_owned(),
                Err(_) if pattern.starts_with('/') => return None,
                Err(_) => pattern.into(),
            };
            let pattern = pattern.trim_start_matches("./").trim_end_matches('/');
            (!pattern.is_empty()).then(|| pattern.to_string())
        })
        .collect();
    if patterns.is_empty() {
        return (Vec::new(), false);
    }
    let (candidates, mut more): (Vec<String>, bool) =
        match git::run(root, &["ls-files", "-co", "--exclude-standard", "-z"]) {
            Ok(out) => (
                out.split('\0')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect(),
                false,
            ),
            Err(_) => {
                let mut starts: Vec<String> = patterns
                    .iter()
                    .map(|p| {
                        p.split('/')
                            .take_while(|part| !part.contains(['*', '?']))
                            .collect::<Vec<_>>()
                            .join("/")
                    })
                    .collect();
                starts.sort();
                starts.dedup();
                let mut kept: Vec<String> = Vec::new();
                for start in starts {
                    if !kept
                        .iter()
                        .any(|k| k.is_empty() || start.starts_with(&format!("{k}/")))
                    {
                        kept.push(start);
                    }
                }
                let (mut found, mut budget, mut complete) = (Vec::new(), WALK, true);
                let base = fs::canonicalize(root).unwrap_or_else(|_| root.into());
                for start in kept {
                    if fs::canonicalize(root.join(&start)).ok() != Some(base.join(&start)) {
                        continue;
                    }
                    match fs::metadata(root.join(&start)) {
                        Ok(kind) if kind.is_dir() => {
                            let prefix = if start.is_empty() {
                                start
                            } else {
                                format!("{start}/")
                            };
                            complete &= walk(
                                &root.join(&prefix),
                                &prefix,
                                &patterns,
                                &mut found,
                                &mut budget,
                            );
                        }
                        Ok(_) => found.push(start),
                        Err(_) => {}
                    }
                }
                (found, !complete)
            }
        };
    let mut matched = candidates.into_iter().filter(|path| {
        patterns
            .iter()
            .any(|p| brief::glob(p, path) || brief::glob(&format!("{p}/**"), path))
    });
    let paths = matched.by_ref().take(LISTED).collect();
    more |= matched.next().is_some();
    (paths, more)
}

fn reaches(pattern: &str, dir: &str) -> bool {
    let mut parts = pattern.split('/');
    for name in dir.split('/') {
        match parts.next() {
            None => return true,
            Some(part) if part.contains("**") => return true,
            Some(part) if !brief::glob(part, name) => return false,
            _ => {}
        }
    }
    true
}

fn walk(
    dir: &Path,
    prefix: &str,
    patterns: &[String],
    found: &mut Vec<String>,
    budget: &mut usize,
) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = format!("{prefix}{name}");
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            if ![".git", "target", "node_modules"].contains(&name.as_str())
                && patterns.iter().any(|p| reaches(p, &path))
                && !walk(&entry.path(), &format!("{path}/"), patterns, found, budget)
            {
                return false;
            }
        } else {
            found.push(path);
        }
    }
    true
}

fn select_model(model: &str, effort: &str, available_models: &[String]) -> String {
    if !effort.is_empty() {
        let with_effort = format!("{model}-{effort}");
        if available_models.iter().any(|m| m == &with_effort) {
            return with_effort;
        }
        if available_models.is_empty() && !model.ends_with(&format!("-{effort}")) {
            return with_effort;
        }
    }
    model.to_string()
}

fn available_model_ids(result: &Value) -> Vec<String> {
    result["models"]["availableModels"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m["modelId"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_usage_fields(obj: &Value) -> Option<Tokens> {
    let map = obj.as_object()?;
    let input = map
        .get("inputTokens")
        .or_else(|| map.get("input_tokens"))
        .and_then(Value::as_u64);
    let cached = map
        .get("cachedReadTokens")
        .or_else(|| map.get("cached_read_tokens"))
        .or_else(|| map.get("cacheReadTokens"))
        .or_else(|| map.get("cache_read_tokens"))
        .and_then(Value::as_u64);
    let output = map
        .get("outputTokens")
        .or_else(|| map.get("output_tokens"))
        .and_then(Value::as_u64);
    if input.is_none() && cached.is_none() && output.is_none() {
        return None;
    }
    Some(Tokens {
        input: input.unwrap_or(0),
        cached: cached.unwrap_or(0),
        output: output.unwrap_or(0),
        ..Tokens::default()
    })
}

fn extract_usage_update(params: &Value, update: &Value) -> Option<Tokens> {
    parse_usage_fields(&update["_meta"]["antigravity"]["turnUsage"])
        .or_else(|| parse_usage_fields(&params["_meta"]["antigravity"]["turnUsage"]))
        .or_else(|| parse_usage_fields(&update["usage"]))
        .or_else(|| parse_usage_fields(update))
}

fn extract_prompt_usage(result: &Value) -> Option<Tokens> {
    parse_usage_fields(&result["usage"])
        .or_else(|| parse_usage_fields(&result["_meta"]["antigravity"]["turnUsage"]))
}

fn extract_chunk_text(update: &Value) -> String {
    let content = &update["content"];
    if let Some(text) = content["text"].as_str() {
        return text.to_string();
    }
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    if let Some(items) = content.as_array() {
        let mut out = String::new();
        for item in items {
            if let Some(text) = item["text"].as_str() {
                out.push_str(text);
            }
        }
        return out;
    }
    String::new()
}

/// Extract the final valid worker JSON report object from `text`, handling plain JSON,
/// fenced markdown blocks (` ```json ... ``` `), and prose with a trailing JSON object.
pub fn extract_report(text: &str) -> Option<(String, Report)> {
    // Scan candidate JSON objects from the end so trailing reports win in O(1) even after large prose.
    for (start, _) in text.rmatch_indices('{') {
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        if let Some(Ok(value)) = stream.next() {
            if !value.is_object() {
                continue;
            }
            let end = start + stream.byte_offset();
            let raw = text[start..end].trim();
            let report = worker::parse_report(raw);
            if VALID_REPORT_STATUSES.contains(&report.status.as_str()) {
                return Some((raw.to_string(), report));
            }
        }
    }
    None
}

fn is_quota_str(is_agy: bool, msg: &str) -> bool {
    codex::quota_error("agy", msg) || (!is_agy && codex::quota_error("acp", msg))
}

fn find_quota_in_value(is_agy: bool, value: &Value) -> Option<String> {
    match value {
        Value::String(s) if is_quota_str(is_agy, s) => Some(s.clone()),
        Value::Object(map) => {
            let matched = map.values().find_map(|v| find_quota_in_value(is_agy, v))?;
            Some(
                map.get("message")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or(matched),
            )
        }
        Value::Array(items) => items.iter().find_map(|v| find_quota_in_value(is_agy, v)),
        _ => None,
    }
}

fn rpc_error_message(error: &Value) -> String {
    let base = error["message"]
        .as_str()
        .or_else(|| error.as_str())
        .unwrap_or("ACP JSON-RPC error");
    if let Some(detail) = error["data"]
        .as_str()
        .or_else(|| error["data"]["message"].as_str())
        .filter(|s| !s.is_empty() && !base.contains(*s))
    {
        format!("{base}: {detail}")
    } else {
        base.to_string()
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !out.is_absolute() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Resolve symlinks component-by-component so symlink + `..` traversal cannot appear inside root.
fn resolve_for_containment(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => resolved.push(p.as_os_str()),
            Component::RootDir => resolved.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if let Ok(canon) = fs::canonicalize(&resolved) {
                    resolved = canon;
                }
                if !resolved.pop() && !resolved.is_absolute() {
                    resolved.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => {
                resolved.push(part);
                if let Ok(canon) = fs::canonicalize(&resolved) {
                    resolved = canon;
                }
            }
        }
    }
    normalize_path(&resolved)
}

fn path_within(candidate: &Path, root: &Path) -> bool {
    let abs = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    let resolved_candidate = resolve_for_containment(&abs);
    let resolved_root = resolve_for_containment(root);
    resolved_candidate.starts_with(&resolved_root)
}

fn collect_tool_paths(tool_call: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(locations) = tool_call["locations"].as_array() {
        for loc in locations {
            if let Some(p) = loc["path"].as_str().filter(|s| !s.is_empty()) {
                out.push(p.to_string());
            }
        }
    }
    if let Some(raw) = tool_call["rawInput"].as_object() {
        for key in [
            "path",
            "filePath",
            "file_path",
            "AbsolutePath",
            "TargetFile",
            "DirectoryPath",
            "SearchPath",
            "Path",
            "target",
            "source",
            "destination",
        ] {
            if let Some(p) = raw.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                out.push(p.to_string());
            }
        }
        if let Some(paths) = raw.get("paths").and_then(Value::as_array) {
            for item in paths {
                if let Some(p) = item.as_str().filter(|s| !s.is_empty()) {
                    out.push(p.to_string());
                }
            }
        }
    }
    out
}

fn decide_permission(mode: &str, worktree: &Path, params: &Value) -> (bool, Value) {
    let tool_call = &params["toolCall"];
    let kind = tool_call["kind"].as_str().unwrap_or("").to_lowercase();
    let title = tool_call["title"].as_str().unwrap_or("").to_lowercase();
    let raw_name = tool_call["rawInput"]["name"]
        .as_str()
        .or_else(|| tool_call["name"].as_str())
        .unwrap_or("")
        .to_lowercase();

    let command_tokens = [
        "run_command",
        "terminal",
        "bash",
        "shell",
        "command",
        "exec",
        "mcp",
        "fetch",
        "url",
    ];
    let has_forbidden_name = command_tokens.iter().any(|tok| raw_name.contains(tok));
    let is_command = kind == "execute"
        || kind == "fetch"
        || has_forbidden_name
        || (kind.is_empty() && command_tokens.iter().any(|tok| title.contains(tok)));

    let is_read_op = matches!(kind.as_str(), "read" | "search")
        || (kind.is_empty()
            && [
                "read_file",
                "view_file",
                "grep_search",
                "list_dir",
                "find_by_name",
                "read ",
                "search ",
            ]
            .iter()
            .any(|tok| title.contains(tok) || raw_name.contains(tok)));

    let is_edit_op = matches!(kind.as_str(), "edit" | "delete" | "move")
        || (kind.is_empty()
            && [
                "write_file",
                "write_to_file",
                "edit_file",
                "replace_file_content",
                "multi_replace_file_content",
                "edit ",
                "write ",
            ]
            .iter()
            .any(|tok| title.contains(tok) || raw_name.contains(tok)));

    let allow = if is_command {
        false
    } else if mode == "read" {
        if !is_read_op {
            false
        } else {
            let plugins = usage::user_home().join(".gemini/config/plugins");
            let paths = collect_tool_paths(tool_call);
            paths.iter().all(|p| {
                let path = Path::new(p);
                path_within(path, worktree)
                    || (!plugins.as_os_str().is_empty() && path_within(path, &plugins))
            })
        }
    } else if is_read_op || is_edit_op {
        let plugins = usage::user_home().join(".gemini/config/plugins");
        let paths = collect_tool_paths(tool_call);
        paths.iter().all(|p| {
            let path = Path::new(p);
            path_within(path, worktree)
                || (is_read_op && !plugins.as_os_str().is_empty() && path_within(path, &plugins))
        })
    } else {
        false
    };

    let options = params["options"].as_array();
    let pick_option = |preferred_kinds: &[&str], fallback_prefix: &str| -> Option<String> {
        let opts = options?;
        for want in preferred_kinds {
            if let Some(id) = opts.iter().find_map(|o| {
                (o["kind"].as_str() == Some(*want))
                    .then(|| o["optionId"].as_str().map(String::from))
                    .flatten()
            }) {
                return Some(id);
            }
        }
        opts.iter().find_map(|o| {
            let k = o["kind"].as_str().unwrap_or("");
            let id = o["optionId"].as_str()?;
            (k.starts_with(fallback_prefix) || id.to_lowercase().contains(fallback_prefix))
                .then(|| id.to_string())
        })
    };

    let outcome = if allow {
        if let Some(option_id) = pick_option(&["allow_once", "allow", "allow_always"], "allow") {
            json!({"outcome": {"outcome": "selected", "optionId": option_id}})
        } else {
            json!({"outcome": {"outcome": "cancelled"}})
        }
    } else if let Some(option_id) = pick_option(&["reject_once", "reject", "reject_always"], "reject")
    {
        json!({"outcome": {"outcome": "selected", "optionId": option_id}})
    } else {
        json!({"outcome": {"outcome": "cancelled"}})
    };

    (allow, outcome)
}

fn reader(stream: impl Read + Send + 'static, tx: Sender<Event>, stderr: bool) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines() {
            let event = match line {
                Ok(s) if stderr => Event::Err(s),
                Ok(s) => Event::Out(s),
                Err(e) => Event::ReadError(e.to_string()),
            };
            if tx.send(event).is_err() {
                break;
            }
        }
    });
}

impl Acp {
    pub fn new(
        dir: &Path,
        meta: &Meta,
        files: &[String],
        acp_cmd: Option<&str>,
        worktree_envs: &[(String, String)],
    ) -> Res<Self> {
        let explicit_cmd = acp_cmd
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| {
                (meta.agent == "acp")
                    .then(|| std::env::var("BATON_ACP_CMD").ok())
                    .flatten()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });

        let (mut command, is_agy) = if let Some(cmd_str) = explicit_cmd {
            let (prog, args) = split_cmd(&cmd_str)?;
            let prog = resolve_binary(OsString::from(prog))?;
            let mut command = Command::new(prog);
            command.args(args);
            (command, false)
        } else {
            crate::agy::install_global_hooks()?;
            let binary = resolve_binary(
                std::env::var_os("BATON_AGY").unwrap_or_else(|| OsString::from("agy")),
            )?;
            let mut command = Command::new(binary);
            command.args(["acp", "--stdio", "--dangerously-skip-permissions"]);
            if meta.mode == "read" {
                command.args(["--add-dir", &meta.worktree]);
            }
            (command, true)
        };

        codex::scrub(&mut command, &meta.task);
        if let Some(value) = std::env::var_os("XDG_CONFIG_HOME") {
            command.env("XDG_CONFIG_HOME", value);
        }
        for (key, value) in worktree_envs {
            command.env(key, value);
        }
        if is_agy {
            command.env("BATON_WORKER", "agy");
            command.env(crate::agy::GATE_ENV, allowed_tools(meta));
        } else {
            command.env("BATON_WORKER", "acp");
        }

        let mut child = WorkerProcess(
            command
                .current_dir(&meta.worktree)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .map_err(|e| Error::new(1, format!("cannot start ACP server: {e}")))?,
        );

        let (stdin_tx, stdin_rx) = mpsc::channel::<String>();
        if let Some(mut stdin) = child.stdin.take() {
            std::thread::spawn(move || {
                while let Ok(line) = stdin_rx.recv() {
                    if writeln!(stdin, "{line}").is_err() || stdin.flush().is_err() {
                        break;
                    }
                }
            });
        }

        let (tx, events) = mpsc::channel();
        if let Some(out) = child.stdout.take() {
            reader(out, tx.clone(), false);
        }
        if let Some(err) = child.stderr.take() {
            reader(err, tx.clone(), true);
        }
        drop(tx);

        Ok(Self {
            child: Some(child),
            stdin_tx: Some(stdin_tx),
            events,
            dir: dir.into(),
            worktree: PathBuf::from(&meta.worktree),
            mode: meta.mode.clone(),
            is_agy,
            initialized: false,
            session_id: None,
            next_id: 1,
            counted: BTreeSet::new(),
            tokens: Tokens::default(),
            preamble: Some(acp_preamble(meta, files)),
        })
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn send_json(&mut self, value: &Value) -> Res<()> {
        let line = serde_json::to_string(value)?;
        self.stdin_tx
            .as_ref()
            .ok_or_else(|| Error::new(1, "ACP stdin already closed"))?
            .send(line)
            .map_err(|_| Error::new(1, "ACP server closed stdin"))
    }

    fn append_event_line(&self, line: &str) -> Res<()> {
        writeln!(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.dir.join("events.jsonl"))?,
            "{line}"
        )?;
        Ok(())
    }

    fn terminate_now(&mut self) {
        self.session_id = None;
        self.stdin_tx.take();
        if let Some(child) = self.child.as_mut() {
            codex::kill_group(child);
        }
        self.child.take();
    }

    fn handle_server_request(
        &mut self,
        id: &Value,
        method: &str,
        params: &Value,
        progress: Option<&mut Progress>,
    ) -> Res<()> {
        if method == "session/request_permission" {
            let (allowed, result) = decide_permission(&self.mode, &self.worktree, params);
            if let Some(progress) = progress {
                let label = params["toolCall"]["title"]
                    .as_str()
                    .or_else(|| params["toolCall"]["kind"].as_str())
                    .unwrap_or("tool");
                progress.log(&format!(
                    "acp permission {}: {label}",
                    if allowed { "allowed" } else { "rejected" }
                ))?;
            }
            let reply = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            });
            self.send_json(&reply)?;
        } else {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("unsupported client method: {method}"),
                }
            });
            self.send_json(&reply)?;
        }
        Ok(())
    }

    fn await_rpc_response(
        &mut self,
        expected_id: u64,
        deadline: Instant,
        progress: &mut Progress,
    ) -> Res<RpcWait> {
        let mut last_stderr = String::new();
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(RpcWait::TimedOut);
            }
            let wait = Duration::from_millis(50).min(deadline.saturating_duration_since(now));
            match self.events.recv_timeout(wait) {
                Ok(Event::Out(line)) => {
                    self.append_event_line(&line)?;
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                        if is_quota_str(self.is_agy, &line) {
                            return Ok(RpcWait::Exhausted(codex::one_line(&line)));
                        }
                        continue;
                    };
                    if let Some(method) = msg["method"].as_str() {
                        if let Some(req_id) = msg.get("id").filter(|v| !v.is_null()) {
                            self.handle_server_request(
                                req_id,
                                method,
                                &msg["params"],
                                Some(progress),
                            )?;
                        }
                        continue;
                    }
                    if msg.get("id") == Some(&json!(expected_id)) {
                        return Ok(RpcWait::Response(msg));
                    }
                }
                Ok(Event::Err(line)) => {
                    progress.log(&line)?;
                    if is_quota_str(self.is_agy, &line) {
                        return Ok(RpcWait::Exhausted(codex::one_line(&line)));
                    }
                    last_stderr = result::tail(&format!("{last_stderr}\n{line}"), 2000);
                }
                Ok(Event::ReadError(e)) => {
                    return Ok(RpcWait::Disconnected(e));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let msg = if last_stderr.trim().is_empty() {
                        "ACP server exited unexpectedly".into()
                    } else {
                        last_stderr.trim().to_string()
                    };
                    return Ok(RpcWait::Disconnected(msg));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            progress.update()?;
        }
    }

    /// Perform ACP `initialize`, `session/load` (or `session/new`), `session/set_model`, and
    /// `session/set_mode`. Returns `Ok(Ok(resumed_via_load))` on success, or
    /// `Ok(Err((outcome, report)))` for clean timeout/quota/error outcomes.
    fn ensure_session(
        &mut self,
        dir: &Path,
        meta: &mut Meta,
        resume: bool,
        turn_deadline: Instant,
        progress: &mut Progress,
    ) -> Res<std::result::Result<bool, (Outcome, Report)>> {
        if self.session_id.is_some() {
            return Ok(Ok(false));
        }

        let step_deadline = |turn_deadline: Instant| {
            turn_deadline.min(Instant::now() + HANDSHAKE_TIMEOUT)
        };

        // 1. initialize
        if !self.initialized {
            let id = self.alloc_id();
            self.send_json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "initialize",
                "params": {
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                }
            }))?;
            match self.await_rpc_response(id, step_deadline(turn_deadline), progress)? {
                RpcWait::Response(msg) => {
                    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                        let text = rpc_error_message(err);
                        if let Some(q) = find_quota_in_value(self.is_agy, err) {
                            self.terminate_now();
                            return Ok(Err(exhausted(&q)));
                        }
                        return Ok(Err(failed_outcome(format!("ACP initialize failed: {text}"))));
                    }
                    self.initialized = true;
                }
                RpcWait::TimedOut => {
                    self.terminate_now();
                    return Ok(Err(timed_out_outcome()));
                }
                RpcWait::Exhausted(msg) => {
                    self.terminate_now();
                    return Ok(Err(exhausted(&msg)));
                }
                RpcWait::Disconnected(msg) => {
                    self.terminate_now();
                    return Ok(Err(failed_outcome(format!("ACP initialize failed: {msg}"))));
                }
            }
        }

        // 2. session/load (if resuming an existing thread_id) or session/new
        let mut resumed_via_load = false;
        let mut available_models = Vec::new();
        let mut sid: Option<String> = None;

        if resume {
            if let Some(tid) = meta.thread_id.clone().filter(|s| !s.is_empty()) {
                let id = self.alloc_id();
                self.send_json(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "session/load",
                    "params": {
                        "sessionId": tid,
                        "cwd": meta.worktree,
                        "mcpServers": [],
                    }
                }))?;
                match self.await_rpc_response(id, step_deadline(turn_deadline), progress)? {
                    RpcWait::Response(msg) => {
                        if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                            if let Some(q) = find_quota_in_value(self.is_agy, err) {
                                self.terminate_now();
                                return Ok(Err(exhausted(&q)));
                            }
                            let reason = rpc_error_message(err);
                            progress.log(&format!(
                                "acp session/load unavailable ({reason}); starting fresh session"
                            ))?;
                        } else if msg.get("result").is_some_and(|v| !v.is_null()) {
                            let res = &msg["result"];
                            available_models = available_model_ids(res);
                            let loaded_sid = res["sessionId"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                                .unwrap_or(tid);
                            if meta.thread_id.as_deref() != Some(loaded_sid.as_str()) {
                                meta.thread_id = Some(loaded_sid.clone());
                                paths::write_json(&dir.join("meta.json"), meta)?;
                            }
                            sid = Some(loaded_sid);
                            resumed_via_load = true;
                            progress.log("acp resumed session via session/load")?;
                        }
                    }
                    RpcWait::TimedOut => {
                        self.terminate_now();
                        return Ok(Err(timed_out_outcome()));
                    }
                    RpcWait::Exhausted(msg) => {
                        self.terminate_now();
                        return Ok(Err(exhausted(&msg)));
                    }
                    RpcWait::Disconnected(msg) => {
                        self.terminate_now();
                        return Ok(Err(failed_outcome(format!("ACP session/load failed: {msg}"))));
                    }
                }
            }
        }

        if sid.is_none() {
            let id = self.alloc_id();
            self.send_json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/new",
                "params": {
                    "cwd": meta.worktree,
                    "mcpServers": [],
                }
            }))?;
            match self.await_rpc_response(id, step_deadline(turn_deadline), progress)? {
                RpcWait::Response(msg) => {
                    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                        let text = rpc_error_message(err);
                        if let Some(q) = find_quota_in_value(self.is_agy, err) {
                            self.terminate_now();
                            return Ok(Err(exhausted(&q)));
                        }
                        return Ok(Err(failed_outcome(format!("ACP session/new failed: {text}"))));
                    }
                    let res = &msg["result"];
                    let new_sid = res["sessionId"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| Error::new(1, "ACP session/new returned no sessionId"))?
                        .to_string();
                    available_models = available_model_ids(res);
                    meta.thread_id = Some(new_sid.clone());
                    paths::write_json(&dir.join("meta.json"), meta)?;
                    sid = Some(new_sid);
                }
                RpcWait::TimedOut => {
                    self.terminate_now();
                    return Ok(Err(timed_out_outcome()));
                }
                RpcWait::Exhausted(msg) => {
                    self.terminate_now();
                    return Ok(Err(exhausted(&msg)));
                }
                RpcWait::Disconnected(msg) => {
                    self.terminate_now();
                    return Ok(Err(failed_outcome(format!("ACP session/new failed: {msg}"))));
                }
            }
        }

        let sid = sid.unwrap();
        self.session_id = Some(sid.clone());

        // 3. session/set_model (best-effort on generic ACP servers)
        if !meta.model.is_empty() {
            let target_model = select_model(&meta.model, &meta.effort, &available_models);
            let id = self.alloc_id();
            self.send_json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/set_model",
                "params": {
                    "sessionId": sid,
                    "modelId": target_model,
                }
            }))?;
            match self.await_rpc_response(id, step_deadline(turn_deadline), progress)? {
                RpcWait::Response(msg) => {
                    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                        if let Some(q) = find_quota_in_value(self.is_agy, err) {
                            self.terminate_now();
                            return Ok(Err(exhausted(&q)));
                        }
                        progress.log(&format!(
                            "acp session/set_model ignored: {}",
                            rpc_error_message(err)
                        ))?;
                    }
                }
                RpcWait::TimedOut => {
                    self.terminate_now();
                    return Ok(Err(timed_out_outcome()));
                }
                RpcWait::Exhausted(msg) => {
                    self.terminate_now();
                    return Ok(Err(exhausted(&msg)));
                }
                RpcWait::Disconnected(msg) => {
                    self.terminate_now();
                    return Ok(Err(failed_outcome(format!(
                        "ACP session/set_model failed: {msg}"
                    ))));
                }
            }
        }

        // 4. session/set_mode (best-effort on generic ACP servers)
        let mode_id = if meta.mode == "read" {
            "default"
        } else {
            "accept-edits"
        };
        let id = self.alloc_id();
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/set_mode",
            "params": {
                "sessionId": sid,
                "modeId": mode_id,
            }
        }))?;
        match self.await_rpc_response(id, step_deadline(turn_deadline), progress)? {
            RpcWait::Response(msg) => {
                if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                    if let Some(q) = find_quota_in_value(self.is_agy, err) {
                        self.terminate_now();
                        return Ok(Err(exhausted(&q)));
                    }
                    progress.log(&format!(
                        "acp session/set_mode ignored: {}",
                        rpc_error_message(err)
                    ))?;
                }
            }
            RpcWait::TimedOut => {
                self.terminate_now();
                return Ok(Err(timed_out_outcome()));
            }
            RpcWait::Exhausted(msg) => {
                self.terminate_now();
                return Ok(Err(exhausted(&msg)));
            }
            RpcWait::Disconnected(msg) => {
                self.terminate_now();
                return Ok(Err(failed_outcome(format!(
                    "ACP session/set_mode failed: {msg}"
                ))));
            }
        }

        Ok(Ok(resumed_via_load))
    }

    fn shutdown(&mut self, mut progress: Option<&mut Progress>) {
        if self.child.is_none() {
            self.session_id = None;
            self.stdin_tx.take();
            return;
        }
        if let Some(sid) = self.session_id.take() {
            let id = self.alloc_id();
            let _ = self.send_json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/close",
                "params": { "sessionId": sid }
            }));
        }
        // Dropping stdin_tx flushes any queued session/close in the writer thread, then closes stdin.
        self.stdin_tx.take();

        let deadline = Instant::now() + CLOSE_GRACE;
        while Instant::now() < deadline {
            if let Some(child) = self.child.as_mut() {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    self.child.take();
                    return;
                }
            }
            let wait = Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now()));
            match self.events.recv_timeout(wait) {
                Ok(Event::Out(line)) => {
                    let _ = self.append_event_line(&line);
                }
                Ok(Event::Err(line)) => {
                    if let Some(p) = progress.as_deref_mut() {
                        let _ = p.log(&line);
                    }
                }
                Ok(Event::ReadError(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(child) = self.child.as_mut() {
                        if matches!(child.try_wait(), Ok(Some(_))) {
                            self.child.take();
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if let Some(p) = progress.as_deref_mut() {
                let _ = p.update();
            }
        }

        if let Some(child) = self.child.as_mut() {
            if !matches!(child.try_wait(), Ok(Some(_))) {
                codex::kill_group(child);
            }
        }
        self.child.take();
    }
}

impl Drop for Acp {
    fn drop(&mut self) {
        self.shutdown(None);
    }
}

impl Worker for Acp {
    fn turn(
        &mut self,
        dir: &Path,
        meta: &mut Meta,
        input: &str,
        resume: bool,
        progress: &mut Progress,
    ) -> Res<(Outcome, Report)> {
        if self.child.is_none() {
            return Err(Error::new(1, "ACP session closed"));
        }
        progress.status.phase = "working".into();
        progress.log(if self.session_id.is_some() {
            "acp warm follow-up turn started"
        } else if resume {
            "acp turn started (resuming)"
        } else {
            "acp turn started"
        })?;

        let deadline = Instant::now() + Duration::from_secs(meta.timeout);
        if meta.timeout == 0 || Instant::now() >= deadline {
            self.terminate_now();
            return Ok(timed_out_outcome());
        }

        let is_first_session_turn = self.session_id.is_none();
        let resumed_via_load = match self.ensure_session(dir, meta, resume, deadline, progress)? {
            Ok(loaded) => loaded,
            Err(early) => return Ok(early),
        };
        let sid = self
            .session_id
            .clone()
            .ok_or_else(|| Error::new(1, "ACP session not initialized"))?;

        let preamble = if is_first_session_turn && !resumed_via_load {
            self.preamble.take().unwrap_or_default()
        } else {
            self.preamble.take();
            String::new()
        };
        let full_prompt = if input.contains("\"needs_decision\"") {
            format!("{preamble}{input}")
        } else {
            format!("{preamble}{input}{JSON_CONTRACT_TAIL}")
        };

        let req_id = self.alloc_id();
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": full_prompt}],
            }
        }))?;

        let mut assistant_text = String::new();
        let mut last_message_id: Option<String> = None;
        let mut turn_tokens: Option<Tokens> = None;
        let mut last_stderr = String::new();

        loop {
            let now = Instant::now();
            if now >= deadline {
                self.terminate_now();
                return Ok(timed_out_outcome());
            }
            let wait = Duration::from_millis(50).min(deadline.saturating_duration_since(now));
            match self.events.recv_timeout(wait) {
                Ok(Event::Out(line)) => {
                    self.append_event_line(&line)?;
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                        if is_quota_str(self.is_agy, &line) {
                            self.terminate_now();
                            return Ok(exhausted(&line));
                        }
                        continue;
                    };

                    if let Some(method) = msg["method"].as_str() {
                        if let Some(server_id) = msg.get("id").filter(|v| !v.is_null()) {
                            self.handle_server_request(
                                server_id,
                                method,
                                &msg["params"],
                                Some(progress),
                            )?;
                            continue;
                        }
                        if method == "session/update" {
                            let params = &msg["params"];
                            let update = &params["update"];
                            match update["sessionUpdate"].as_str().unwrap_or("") {
                                "agent_message_chunk" => {
                                    let chunk = extract_chunk_text(update);
                                    if !chunk.is_empty() {
                                        let msg_id = update["messageId"].as_str().map(String::from);
                                        if let (Some(prev), Some(curr)) = (&last_message_id, &msg_id)
                                        {
                                            if prev != curr
                                                && !assistant_text.is_empty()
                                                && !assistant_text.ends_with('\n')
                                            {
                                                assistant_text.push('\n');
                                            }
                                        }
                                        if msg_id.is_some() {
                                            last_message_id = msg_id;
                                        }
                                        assistant_text.push_str(&chunk);
                                        let trimmed = assistant_text.trim();
                                        if !trimmed.is_empty() {
                                            progress.status.last =
                                                codex::one_line(&result::first(trimmed, 120));
                                        }
                                    }
                                }
                                "tool_call" | "tool_call_update" => {
                                    let tool_id = update["toolCallId"]
                                        .as_str()
                                        .or_else(|| update["id"].as_str())
                                        .unwrap_or("");
                                    let newly_seen = !tool_id.is_empty()
                                        && self.counted.insert(tool_id.to_string());
                                    if newly_seen {
                                        progress.status.commands += 1;
                                    }
                                    if let Some(label) = update["title"]
                                        .as_str()
                                        .filter(|s| !s.is_empty())
                                        .or_else(|| {
                                            update["kind"].as_str().filter(|s| !s.is_empty())
                                        })
                                    {
                                        progress.status.last = codex::display_command(label);
                                        if newly_seen {
                                            progress
                                                .log(&format!("tool: {}", progress.status.last))?;
                                        }
                                    }
                                }
                                "usage_update" => {
                                    if let Some(u) = extract_usage_update(params, update) {
                                        progress.status.tokens = Tokens {
                                            input: self.tokens.input.saturating_add(u.input),
                                            cached: self.tokens.cached.saturating_add(u.cached),
                                            output: self.tokens.output.saturating_add(u.output),
                                            ..Tokens::default()
                                        };
                                        turn_tokens = Some(u);
                                    }
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }

                    if msg.get("id") == Some(&json!(req_id)) {
                        if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                            let text = rpc_error_message(err);
                            if let Some(q) = find_quota_in_value(self.is_agy, err) {
                                self.terminate_now();
                                return Ok(exhausted(&q));
                            }
                            if let Some(u) = turn_tokens {
                                self.tokens.input = self.tokens.input.saturating_add(u.input);
                                self.tokens.cached = self.tokens.cached.saturating_add(u.cached);
                                self.tokens.output = self.tokens.output.saturating_add(u.output);
                                progress.status.tokens = self.tokens.clone();
                            }
                            return Ok(failed_outcome(text));
                        }

                        let res = &msg["result"];
                        if let Some(u) = extract_prompt_usage(res).or(turn_tokens) {
                            self.tokens.input = self.tokens.input.saturating_add(u.input);
                            self.tokens.cached = self.tokens.cached.saturating_add(u.cached);
                            self.tokens.output = self.tokens.output.saturating_add(u.output);
                            progress.status.tokens = self.tokens.clone();
                        }

                        let stop_reason = res["stopReason"].as_str().unwrap_or("");
                        if let Some((raw_json, report)) = extract_report(&assistant_text) {
                            fs::write(dir.join("last.json"), &raw_json)?;
                            return Ok((
                                Outcome {
                                    success: true,
                                    timed_out: false,
                                    exhausted: false,
                                    error: String::new(),
                                },
                                report,
                            ));
                        }
                        if stop_reason == "end_turn" && !assistant_text.trim().is_empty() {
                            let notes = result::first(assistant_text.trim(), 300);
                            let report = Report {
                                status: "done".into(),
                                notes: notes.clone(),
                                questions: Vec::new(),
                            };
                            let raw = json!({
                                "status": "done",
                                "notes": notes,
                                "questions": [],
                            })
                            .to_string();
                            fs::write(dir.join("last.json"), raw)?;
                            return Ok((
                                Outcome {
                                    success: true,
                                    timed_out: false,
                                    exhausted: false,
                                    error: String::new(),
                                },
                                report,
                            ));
                        }

                        fs::write(dir.join("last.json"), &assistant_text)?;
                        let err_msg = if assistant_text.trim().is_empty() {
                            format!("ACP prompt ended with stopReason '{stop_reason}' and empty output")
                        } else {
                            format!(
                                "ACP prompt ended with stopReason '{stop_reason}' without a JSON report"
                            )
                        };
                        return Ok(failed_outcome(err_msg));
                    }
                }
                Ok(Event::Err(line)) => {
                    progress.log(&line)?;
                    if is_quota_str(self.is_agy, &line) {
                        self.terminate_now();
                        return Ok(exhausted(&line));
                    }
                    last_stderr = result::tail(&format!("{last_stderr}\n{line}"), 2000);
                }
                Ok(Event::ReadError(e)) => {
                    self.terminate_now();
                    return Ok(failed_outcome(e));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.terminate_now();
                    let err_msg = if last_stderr.trim().is_empty() {
                        "ACP server exited before completing session/prompt".into()
                    } else {
                        last_stderr.trim().to_string()
                    };
                    return Ok(failed_outcome(err_msg));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            progress.update()?;
        }
    }

    fn finish(&mut self, progress: &mut Progress) -> Res<Option<String>> {
        self.shutdown(Some(progress));
        Ok(None)
    }
}

fn exhausted(message: &str) -> (Outcome, Report) {
    let message = codex::one_line(message);
    (
        Outcome {
            timed_out: false,
            exhausted: true,
            success: false,
            error: message.clone(),
        },
        worker::failed(message),
    )
}

fn timed_out_outcome() -> (Outcome, Report) {
    (
        Outcome {
            timed_out: true,
            exhausted: false,
            success: false,
            error: "worker timed out".into(),
        },
        worker::failed("worker timed out"),
    )
}

fn failed_outcome(message: String) -> (Outcome, Report) {
    (
        Outcome {
            timed_out: false,
            exhausted: false,
            success: false,
            error: message.clone(),
        },
        worker::failed(message),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(tag: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "baton-acp-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_meta(task: &str, worktree: &Path, mode: &str, timeout: u64) -> Meta {
        serde_json::from_value(json!({
            "task": task,
            "agent": "acp",
            "model": "gemini-4-hydrogen",
            "effort": "low",
            "mode": mode,
            "type": "implement",
            "difficulty": 1,
            "base": "HEAD",
            "base_commit": "",
            "base_branch": "",
            "repo_root": worktree.display().to_string(),
            "worktree": worktree.display().to_string(),
            "branch": "",
            "thread_id": null,
            "timeout": timeout,
            "rounds": 0,
            "auto_fix": 1,
            "closed": false
        }))
        .unwrap()
    }

    fn write_mock_server(dir: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("mock_acp.py");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn extract_report_handles_plain_fenced_prose_and_fallback() {
        // 1. Plain JSON
        let (raw, r) = extract_report(r#"{"status":"done","notes":"all set","questions":[]}"#).unwrap();
        assert_eq!(r.status, "done");
        assert_eq!(r.notes, "all set");
        assert!(raw.starts_with('{') && raw.ends_with('}'));

        // 2. Fenced markdown JSON
        let fenced = "Summary of changes:\n```json\n{\n  \"status\": \"partial\",\n  \"notes\": \"step 1 done\",\n  \"questions\": [\"continue?\"]\n}\n```\n";
        let (_, r) = extract_report(fenced).unwrap();
        assert_eq!(r.status, "partial");
        assert_eq!(r.notes, "step 1 done");
        assert_eq!(r.questions, vec!["continue?"]);

        // 3. Prose + earlier JSON + trailing JSON with escaped quotes and braces
        let prose = r#"Checked {"status":"blocked","notes":"old"} and {"unrelated": 1}.
Final: {"status":"done","notes":"brace } and \"quoted\" ok","questions":["q1"]} trailing text"#;
        let (_, r) = extract_report(prose).unwrap();
        assert_eq!(r.status, "done");
        assert_eq!(r.notes, r#"brace } and "quoted" ok"#);
        assert_eq!(r.questions, vec!["q1"]);

        // 4. Plain text (no JSON report) -> None (turn() falls back when stopReason == "end_turn")
        assert!(extract_report("Plain text without any json object").is_none());
        assert!(extract_report(r#"{"status":"unknown_status","notes":"bad"}"#).is_none());
    }

    #[test]
    fn split_cmd_handles_quotes_spaces_and_errors() {
        let (prog, args) = split_cmd("agy acp --stdio --dangerously-skip-permissions").unwrap();
        assert_eq!(prog, "agy");
        assert_eq!(args, vec!["acp", "--stdio", "--dangerously-skip-permissions"]);

        let (prog, args) =
            split_cmd(r#"python3 "/tmp/dir with spaces/mock acp.py" '--flag=a b' --msg="x \"y\"""#)
                .unwrap();
        assert_eq!(prog, "python3");
        assert_eq!(
            args,
            vec![
                "/tmp/dir with spaces/mock acp.py",
                "--flag=a b",
                "--msg=x \"y\""
            ]
        );

        let (prog, args) = split_cmd(r#"/path/to/my\ script.sh ''"#).unwrap();
        assert_eq!(prog, "/path/to/my script.sh");
        assert_eq!(args, vec![""]);

        assert!(split_cmd("   ").is_err());
        assert!(split_cmd("python3 'unterminated").is_err());
        assert!(split_cmd("python3 \"unterminated").is_err());
    }

    #[test]
    fn model_selection_and_permissions() {
        let models = vec![
            "gemini-4-hydrogen-low".to_string(),
            "gemini-4-hydrogen-high".to_string(),
            "gemini-pro-orchestrator".to_string(),
        ];
        assert_eq!(
            select_model("gemini-4-hydrogen", "low", &models),
            "gemini-4-hydrogen-low"
        );
        assert_eq!(
            select_model("gemini-pro-orchestrator", "high", &models),
            "gemini-pro-orchestrator"
        );
        assert_eq!(
            select_model("gemini-4-hydrogen", "low", &[]),
            "gemini-4-hydrogen-low"
        );
        assert_eq!(
            select_model("gemini-4-hydrogen-low", "low", &[]),
            "gemini-4-hydrogen-low"
        );

        let wt = temp_test_dir("perm-wt");
        let opts = json!([
            {"optionId": "allow-1", "kind": "allow_once"},
            {"optionId": "reject-1", "kind": "reject_once"}
        ]);

        // Read mode allows read inside worktree, rejects edit and out-of-worktree read.
        let (ok, resp) = decide_permission(
            "read",
            &wt,
            &json!({
                "toolCall": {"kind": "read", "title": "Read file", "locations": [{"path": "Cargo.toml"}]},
                "options": opts
            }),
        );
        assert!(ok);
        assert_eq!(resp["outcome"]["optionId"], "allow-1");

        let (ok, resp) = decide_permission(
            "read",
            &wt,
            &json!({
                "toolCall": {"kind": "edit", "title": "Edit file", "locations": [{"path": "Cargo.toml"}]},
                "options": opts
            }),
        );
        assert!(!ok);
        assert_eq!(resp["outcome"]["optionId"], "reject-1");

        let (ok, _) = decide_permission(
            "read",
            &wt,
            &json!({
                "toolCall": {"kind": "read", "title": "Read file", "locations": [{"path": "/etc/passwd"}]},
                "options": opts
            }),
        );
        assert!(!ok);

        // Edit mode allows edit inside worktree (even for filenames like src/command.rs),
        // and rejects command execution and path traversal.
        let (ok, resp) = decide_permission(
            "edit",
            &wt,
            &json!({
                "toolCall": {"kind": "edit", "title": "Edit src/command.rs", "locations": [{"path": "src/command.rs"}]},
                "options": opts
            }),
        );
        assert!(ok);
        assert_eq!(resp["outcome"]["optionId"], "allow-1");

        // Symlink + `..` escape is rejected.
        let link = wt.join("escape_link");
        let _ = std::os::unix::fs::symlink("/tmp", &link);
        let (ok, _) = decide_permission(
            "edit",
            &wt,
            &json!({
                "toolCall": {"kind": "edit", "title": "Edit via symlink", "locations": [{"path": "escape_link/../etc/passwd"}]},
                "options": opts
            }),
        );
        assert!(!ok);

        let (ok, resp) = decide_permission(
            "edit",
            &wt,
            &json!({
                "toolCall": {"kind": "execute", "title": "Run shell command"},
                "options": opts
            }),
        );
        assert!(!ok);
        assert_eq!(resp["outcome"]["optionId"], "reject-1");

        let (ok, resp) = decide_permission(
            "edit",
            &wt,
            &json!({
                "toolCall": {"kind": "edit", "title": "Escape", "locations": [{"path": "../outside.txt"}]},
                "options": []
            }),
        );
        assert!(!ok);
        assert_eq!(resp["outcome"]["outcome"], "cancelled");

        let _ = fs::remove_dir_all(&wt);
    }

    #[test]
    fn e2e_multi_turn_warm_session_accumulates_tokens_and_handles_rpcs() {
        let root = temp_test_dir("warm");
        let task_dir = root.join("task");
        let worktree = root.join("wt");
        fs::create_dir_all(&task_dir).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        let state_file = root.join("server_state.json");

        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys

state_path = {state_path:?}
state = {{"methods": [], "prompts": [], "perm_replies": [], "unknown_reply": None, "env_port": os.environ.get("BATON_PORT"), "model": None, "mode": None, "closed": False}}
sid = "sess-warm-001"
turn = 0

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def save():
    with open(state_path, "w") as f:
        json.dump(state, f)

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if "method" not in msg:
        if msg.get("id") == 9001:
            state["perm_replies"].append(msg["result"]["outcome"])
        elif msg.get("id") == 9002:
            state["perm_replies"].append(msg["result"]["outcome"])
        elif msg.get("id") == 9003:
            state["unknown_reply"] = msg.get("error", {{}}).get("code")
        save()
        continue
    method = msg["method"]
    req_id = msg.get("id")
    state["methods"].append(method)
    if method == "initialize":
        send({{"jsonrpc":"2.0","id":req_id,"result":{{"protocolVersion":1}}}})
    elif method == "session/new":
        send({{"jsonrpc":"2.0","id":req_id,"result":{{
            "sessionId": sid,
            "models": {{"availableModels": [{{"modelId": "gemini-4-hydrogen-low"}}]}}
        }}}})
    elif method == "session/set_model":
        state["model"] = msg["params"]["modelId"]
        send({{"jsonrpc":"2.0","id":req_id,"result":{{}}}})
    elif method == "session/set_mode":
        state["mode"] = msg["params"]["modeId"]
        send({{"jsonrpc":"2.0","id":req_id,"result":{{}}}})
    elif method == "session/prompt":
        turn += 1
        prompt_text = msg["params"]["prompt"][0]["text"]
        state["prompts"].append({{"sessionId": msg["params"]["sessionId"], "text": prompt_text}})
        if turn == 1:
            # Exercise server-to-client permission requests + unknown method + tool_call dedup + usage_update
            send({{"jsonrpc":"2.0","id":9001,"method":"session/request_permission","params":{{
                "sessionId": sid,
                "toolCall": {{"toolCallId":"tc-1","kind":"edit","title":"Edit src/a.rs","locations":[{{"path":"src/a.rs"}}]}},
                "options": [{{"optionId":"allow-once","kind":"allow_once"}},{{"optionId":"reject-once","kind":"reject_once"}}]
            }}}})
            send({{"jsonrpc":"2.0","id":9002,"method":"session/request_permission","params":{{
                "sessionId": sid,
                "toolCall": {{"toolCallId":"tc-2","kind":"execute","title":"Run rm -rf"}},
                "options": [{{"optionId":"allow-once","kind":"allow_once"}},{{"optionId":"reject-once","kind":"reject_once"}}]
            }}}})
            send({{"jsonrpc":"2.0","id":9003,"method":"terminal/create","params":{{}}}})
            # Read replies to the 3 server-to-client requests before answering prompt
            got = 0
            while got < 3:
                reply = json.loads(sys.stdin.readline())
                if reply.get("id") in (9001, 9002):
                    state["perm_replies"].append(reply["result"]["outcome"])
                elif reply.get("id") == 9003:
                    state["unknown_reply"] = reply.get("error", {{}}).get("code")
                got += 1
            send({{"jsonrpc":"2.0","method":"session/update","params":{{
                "sessionId": sid,
                "update": {{"sessionUpdate":"tool_call","toolCallId":"tc-1","title":"Edit src/a.rs","kind":"edit"}}
            }}}})
            send({{"jsonrpc":"2.0","method":"session/update","params":{{
                "sessionId": sid,
                "update": {{"sessionUpdate":"tool_call_update","toolCallId":"tc-1","title":"Edit src/a.rs","kind":"edit"}}
            }}}})
            send({{"jsonrpc":"2.0","method":"session/update","params":{{
                "sessionId": sid,
                "update": {{"sessionUpdate":"usage_update","_meta":{{"antigravity":{{"turnUsage":{{"inputTokens":100,"cachedReadTokens":20,"outputTokens":10}}}}}}}}
            }}}})
            send({{"jsonrpc":"2.0","method":"session/update","params":{{
                "sessionId": sid,
                "update": {{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"Working...```json\n{{\"status\":\"partial\",\"notes\":\"turn 1 done\",\"questions\":[]}}\n```"}}}}
            }}}})
            send({{"jsonrpc":"2.0","id":req_id,"result":{{
                "stopReason": "end_turn",
                "usage": {{"inputTokens": 120, "cachedReadTokens": 25, "outputTokens": 15}}
            }}}})
        else:
            # Turn 2: plain text fallback when stopReason == end_turn
            send({{"jsonrpc":"2.0","method":"session/update","params":{{
                "sessionId": sid,
                "update": {{"sessionUpdate":"tool_call","toolCallId":"tc-3","title":"Edit src/b.rs","kind":"edit"}}
            }}}})
            send({{"jsonrpc":"2.0","method":"session/update","params":{{
                "sessionId": sid,
                "update": {{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"Fixed verification issue cleanly."}}}}
            }}}})
            send({{"jsonrpc":"2.0","id":req_id,"result":{{
                "stopReason": "end_turn",
                "usage": {{"inputTokens": 80, "cachedReadTokens": 70, "outputTokens": 30}}
            }}}})
    elif method == "session/close":
        state["closed"] = True
        send({{"jsonrpc":"2.0","id":req_id,"result":{{}}}})
        save()
        break
    save()
"#,
            state_path = state_file.display().to_string()
        );
        let server = write_mock_server(&root, &script);
        let cmd = format!("python3 '{}'", server.display());

        let mut meta = make_meta("t-warm", &worktree, "edit", 15);
        let mut progress = Progress::new(&task_dir, &meta, true).unwrap();
        let envs = vec![("BATON_PORT".to_string(), "43210".to_string())];
        let mut acp = Acp::new(&task_dir, &meta, &["src/**".into()], Some(&cmd), &envs).unwrap();

        // Turn 1
        let (out1, rep1) = acp
            .turn(&task_dir, &mut meta, "implement feature", false, &mut progress)
            .unwrap();
        assert!(out1.success && !out1.timed_out && !out1.exhausted);
        assert_eq!(rep1.status, "partial");
        assert_eq!(rep1.notes, "turn 1 done");
        assert_eq!(meta.thread_id.as_deref(), Some("sess-warm-001"));
        assert_eq!(progress.status.commands, 1); // tc-1 deduplicated across tool_call + tool_call_update
        assert_eq!(
            (
                progress.status.tokens.input,
                progress.status.tokens.cached,
                progress.status.tokens.output
            ),
            (120, 25, 15)
        );

        // Turn 2 (--auto-fix warm reuse on SAME child and sessionId)
        let (out2, rep2) = acp
            .turn(&task_dir, &mut meta, "fix failing test", true, &mut progress)
            .unwrap();
        assert!(out2.success && !out2.timed_out && !out2.exhausted);
        assert_eq!(rep2.status, "done");
        assert_eq!(rep2.notes, "Fixed verification issue cleanly.");
        assert_eq!(progress.status.commands, 2);
        assert_eq!(
            (
                progress.status.tokens.input,
                progress.status.tokens.cached,
                progress.status.tokens.output
            ),
            (200, 95, 45)
        );

        assert_eq!(acp.finish(&mut progress).unwrap(), None);

        let saved: Value = paths::read_json(&state_file).unwrap();
        assert_eq!(saved["env_port"], "43210");
        assert_eq!(saved["model"], "gemini-4-hydrogen-low");
        assert_eq!(saved["mode"], "accept-edits");
        assert_eq!(saved["closed"], true);
        assert_eq!(saved["unknown_reply"], -32601);
        assert_eq!(saved["perm_replies"][0]["optionId"], "allow-once");
        assert_eq!(saved["perm_replies"][1]["optionId"], "reject-once");
        // Both prompts reused the exact same sessionId without re-calling initialize or session/new
        let methods: Vec<&str> = saved["methods"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            methods,
            vec![
                "initialize",
                "session/new",
                "session/set_model",
                "session/set_mode",
                "session/prompt",
                "session/prompt",
                "session/close"
            ]
        );
        assert_eq!(saved["prompts"][0]["sessionId"], "sess-warm-001");
        assert_eq!(saved["prompts"][1]["sessionId"], "sess-warm-001");
        assert!(saved["prompts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Workspace root:"));
        assert!(!saved["prompts"][1]["text"]
            .as_str()
            .unwrap()
            .contains("Workspace root:"));

        // Meta persisted to disk and events.jsonl + last.json written
        let disk_meta: Meta = paths::read_json(&task_dir.join("meta.json")).unwrap();
        assert_eq!(disk_meta.thread_id.as_deref(), Some("sess-warm-001"));
        assert!(task_dir.join("events.jsonl").exists());
        assert!(task_dir.join("last.json").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn e2e_session_load_resume_and_fallback() {
        let root = temp_test_dir("resume");
        let task_dir = root.join("task");
        let worktree = root.join("wt");
        fs::create_dir_all(&task_dir).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        let log_file = root.join("calls.json");

        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys

log_path = {log_path:?}
calls = []

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m = msg.get("method")
    rid = msg.get("id")
    calls.append({{"method": m, "params": msg.get("params")}})
    if m == "initialize":
        send({{"jsonrpc":"2.0","id":rid,"result":{{"protocolVersion":1}}}})
    elif m == "session/load":
        tid = msg["params"]["sessionId"]
        if tid == "known-session-42":
            # Replay history notification before returning load result (must not leak into turn output)
            send({{"jsonrpc":"2.0","method":"session/update","params":{{
                "sessionId": tid,
                "update": {{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{{\"status\":\"blocked\",\"notes\":\"stale history\"}}"}}}}
            }}}})
            send({{"jsonrpc":"2.0","id":rid,"result":{{"sessionId": tid}}}})
        else:
            send({{"jsonrpc":"2.0","id":rid,"error":{{"code":-32002,"message":"Session not found"}}}})
    elif m == "session/new":
        send({{"jsonrpc":"2.0","id":rid,"result":{{"sessionId": "fresh-fallback-99"}}}})
    elif m in ("session/set_model", "session/set_mode"):
        send({{"jsonrpc":"2.0","id":rid,"result":{{}}}})
    elif m == "session/prompt":
        sid = msg["params"]["sessionId"]
        send({{"jsonrpc":"2.0","method":"session/update","params":{{
            "sessionId": sid,
            "update": {{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":json.dumps({{"status":"done","notes":"ran on " + sid,"questions":[]}})}}}}
        }}}})
        send({{"jsonrpc":"2.0","id":rid,"result":{{"stopReason":"end_turn","usage":{{"inputTokens":10,"cachedReadTokens":5,"outputTokens":4}}}}}})
    elif m == "session/close":
        send({{"jsonrpc":"2.0","id":rid,"result":{{}}}})
        break
    with open(log_path, "w") as f:
        json.dump(calls, f)
with open(log_path, "w") as f:
    json.dump(calls, f)
"#,
            log_path = log_file.display().to_string()
        );
        let server = write_mock_server(&root, &script);
        let cmd = format!("python3 '{}'", server.display());

        // Case 1: warm resume succeeds via session/load
        let mut meta = make_meta("t-resume", &worktree, "edit", 15);
        meta.thread_id = Some("known-session-42".into());
        let mut progress = Progress::new(&task_dir, &meta, true).unwrap();
        let mut acp = Acp::new(&task_dir, &meta, &[], Some(&cmd), &[]).unwrap();
        let (out, rep) = acp
            .turn(&task_dir, &mut meta, "apply fix notes", true, &mut progress)
            .unwrap();
        assert!(out.success);
        assert_eq!(rep.status, "done");
        assert_eq!(rep.notes, "ran on known-session-42");
        assert_eq!(meta.thread_id.as_deref(), Some("known-session-42"));
        acp.finish(&mut progress).unwrap();

        let calls: Value = paths::read_json(&log_file).unwrap();
        let methods: Vec<&str> = calls
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["method"].as_str())
            .collect();
        assert!(methods.contains(&"session/load"));
        assert!(!methods.contains(&"session/new"));

        // Case 2: unknown thread_id falls back cleanly from session/load to session/new
        let mut meta2 = make_meta("t-resume-fallback", &worktree, "edit", 15);
        meta2.thread_id = Some("missing-session-00".into());
        let mut progress2 = Progress::new(&task_dir, &meta2, true).unwrap();
        let mut acp2 = Acp::new(&task_dir, &meta2, &[], Some(&cmd), &[]).unwrap();
        let (out2, rep2) = acp2
            .turn(&task_dir, &mut meta2, "retry fix notes", true, &mut progress2)
            .unwrap();
        assert!(out2.success);
        assert_eq!(rep2.status, "done");
        assert_eq!(rep2.notes, "ran on fresh-fallback-99");
        assert_eq!(meta2.thread_id.as_deref(), Some("fresh-fallback-99"));
        acp2.finish(&mut progress2).unwrap();

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn e2e_quota_error_detection_sets_exhausted() {
        let root = temp_test_dir("quota");
        let task_dir = root.join("task");
        let worktree = root.join("wt");
        fs::create_dir_all(&task_dir).unwrap();
        fs::create_dir_all(&worktree).unwrap();

        // 1. JSON-RPC error carrying RESOURCE_EXHAUSTED
        let rpc_script = r#"#!/usr/bin/env python3
import json, sys
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    msg = json.loads(raw)
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        send({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1}})
    elif m == "session/new":
        send({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"s-q1"}})
    elif m in ("session/set_model", "session/set_mode"):
        send({"jsonrpc":"2.0","id":rid,"result":{}})
    elif m == "session/prompt":
        send({"jsonrpc":"2.0","id":rid,"error":{"code":-32000,"message":"RESOURCE_EXHAUSTED: individual quota reached"}})
        break
"#;
        let server1 = write_mock_server(&root, rpc_script);
        let cmd1 = format!("python3 '{}'", server1.display());
        let mut meta1 = make_meta("t-quota-rpc", &worktree, "read", 15);
        let mut progress1 = Progress::new(&task_dir, &meta1, true).unwrap();
        let mut acp1 = Acp::new(&task_dir, &meta1, &[], Some(&cmd1), &[]).unwrap();
        let (out1, rep1) = acp1
            .turn(&task_dir, &mut meta1, "hello", false, &mut progress1)
            .unwrap();
        assert!(out1.exhausted);
        assert!(!out1.success && !out1.timed_out);
        assert_eq!(rep1.status, "failed");
        acp1.finish(&mut progress1).unwrap();

        // 2. Stderr carrying quota error
        let stderr_script = r#"#!/usr/bin/env python3
import json, sys, time
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    msg = json.loads(raw)
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        send({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1}})
    elif m == "session/new":
        send({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"s-q2"}})
    elif m in ("session/set_model", "session/set_mode"):
        send({"jsonrpc":"2.0","id":rid,"result":{}})
    elif m == "session/prompt":
        sys.stderr.write("ERROR: credits balance is too low for this account\n")
        sys.stderr.flush()
        time.sleep(5)
"#;
        let server2_path = root.join("mock_acp_stderr.py");
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&server2_path, stderr_script).unwrap();
            fs::set_permissions(&server2_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cmd2 = format!("python3 '{}'", server2_path.display());
        let mut meta2 = make_meta("t-quota-stderr", &worktree, "read", 15);
        let mut progress2 = Progress::new(&task_dir, &meta2, true).unwrap();
        let mut acp2 = Acp::new(&task_dir, &meta2, &[], Some(&cmd2), &[]).unwrap();
        let (out2, rep2) = acp2
            .turn(&task_dir, &mut meta2, "hello", false, &mut progress2)
            .unwrap();
        assert!(out2.exhausted);
        assert!(!out2.success && !out2.timed_out);
        assert_eq!(rep2.status, "failed");
        acp2.finish(&mut progress2).unwrap();

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn e2e_timeout_kills_child_process_group_cleanly() {
        let root = temp_test_dir("timeout");
        let task_dir = root.join("task");
        let worktree = root.join("wt");
        fs::create_dir_all(&task_dir).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        let pid_file = root.join("grandchild.pid");

        let script = format!(
            r#"#!/usr/bin/env python3
import json, subprocess, sys, time

pid_path = {pid_path:?}
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    msg = json.loads(raw)
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        send({{"jsonrpc":"2.0","id":rid,"result":{{"protocolVersion":1}}}})
    elif m == "session/new":
        send({{"jsonrpc":"2.0","id":rid,"result":{{"sessionId":"s-timeout"}}}})
    elif m in ("session/set_model", "session/set_mode"):
        send({{"jsonrpc":"2.0","id":rid,"result":{{}}}})
    elif m == "session/prompt":
        # Spawn a grandchild in the same process group to prove kill_group reaps the whole group.
        gc = subprocess.Popen(["/bin/sleep", "30"])
        with open(pid_path, "w") as f:
            f.write(str(gc.pid))
        time.sleep(30)
"#,
            pid_path = pid_file.display().to_string()
        );
        let server = write_mock_server(&root, &script);
        let cmd = format!("python3 '{}'", server.display());
        let mut meta = make_meta("t-timeout", &worktree, "read", 1);
        let mut progress = Progress::new(&task_dir, &meta, true).unwrap();
        let mut acp = Acp::new(&task_dir, &meta, &[], Some(&cmd), &[]).unwrap();

        let start = Instant::now();
        let (out, rep) = acp
            .turn(&task_dir, &mut meta, "hang forever", false, &mut progress)
            .unwrap();
        let elapsed = start.elapsed();
        assert!(out.timed_out);
        assert!(!out.success && !out.exhausted);
        assert_eq!(rep.status, "failed");
        assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
        acp.finish(&mut progress).unwrap();

        // Confirm the mock server actually spawned the grandchild and kill_group reaped it.
        let raw_pid = fs::read_to_string(&pid_file)
            .expect("mock server should have recorded grandchild pid before timeout");
        let pid = raw_pid.trim();
        assert!(!pid.is_empty());
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut alive = true;
        while Instant::now() < deadline {
            let status = Command::new("/bin/kill")
                .args(["-0", pid])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if status.map_or(true, |s| !s.success()) {
                alive = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!alive, "grandchild pid {pid} survived process-group kill");

        let _ = fs::remove_dir_all(&root);
    }
}
