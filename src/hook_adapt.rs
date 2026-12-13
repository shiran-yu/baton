use crate::{Error, Res};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

/// Default child hook timeout when `--timeout` is not passed (5 s under AGY's 30 s default).
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(25);

pub struct Options {
    pub host: String,
    pub event: String,
    pub mcp_matcher: Option<String>,
    pub timeout: Option<Duration>,
    pub command: Vec<String>,
}

/// Maps a Claude Code tool name to AGY hook-matcher tool names (both AGY 1.5.30 modern
/// names and legacy aliases so converted hooks match across AGY versions).
pub fn tools(name: &str) -> &'static [&'static str] {
    match name {
        "Read" => &["read_file", "view_file"],
        "Write" => &["write_file", "write_to_file"],
        "Edit" | "MultiEdit" => &[
            "edit_file",
            "replace_file_content",
            "multi_replace_file_content",
        ],
        "Grep" => &["grep_search"],
        "Glob" => &["find_by_name"],
        "LS" => &["list_dir"],
        "Bash" => &["run_command"],
        "WebFetch" => &["read_url_content", "search_web"],
        "WebSearch" => &["search_web"],
        "Task" | "Agent" => &["invoke_subagent"],
        _ => &[],
    }
}

/// Default AGY native toolset when a Claude subagent omits `tools:` (meaning all tools).
pub const DEFAULT_AGENT_TOOLS: &[&str] = &[
    "read_file",
    "edit_file",
    "write_file",
    "run_command",
    "manage_task",
    "search_web",
    "call_mcp_tool",
];

/// Maps a Claude Code tool name to AGY 1.5.30 native agent frontmatter tool names,
/// collapsing any `mcp__*` tool into `call_mcp_tool` and replacing deprecated
/// search tools (`grep_search`, `find_by_name`, `list_dir`) with `read_file`.
pub fn agent_tools(name: &str) -> &'static [&'static str] {
    if name.starts_with("mcp__") {
        return &["call_mcp_tool"];
    }
    match name {
        "Read" | "Grep" | "Glob" | "LS" | "read_file" => &["read_file"],
        "Write" | "write_file" => &["write_file"],
        "Edit" | "MultiEdit" | "edit_file" => &["edit_file"],
        "Bash" => &["run_command", "manage_task"],
        "run_command" => &["run_command"],
        "manage_task" => &["manage_task"],
        "WebFetch" | "WebSearch" | "search_web" => &["search_web"],
        "Task" | "Agent" | "invoke_subagent" => &["invoke_subagent"],
        "call_mcp_tool" => &["call_mcp_tool"],
        "list_resources" => &["list_resources"],
        "read_resource" => &["read_resource"],
        "ask_question" => &["ask_question"],
        "schedule" => &["schedule"],
        _ => &[],
    }
}

/// Maps a Claude `disallowedTools` entry to AGY tools to subtract when `tools:` was omitted.
/// `Grep`/`Glob`/`LS` alone do not remove `read_file` since `Read` remains allowed.
pub fn disallowed_agy_tools(name: &str) -> &'static [&'static str] {
    match name {
        "Read" | "read_file" => &["read_file"],
        "Write" | "write_file" => &["write_file"],
        "Edit" | "MultiEdit" | "edit_file" => &["edit_file"],
        "Bash" => &["run_command", "manage_task"],
        "run_command" => &["run_command"],
        "manage_task" => &["manage_task"],
        "WebFetch" | "WebSearch" | "search_web" => &["search_web"],
        "Task" | "Agent" | "invoke_subagent" => &["invoke_subagent"],
        "call_mcp_tool" => &["call_mcp_tool"],
        _ => &[],
    }
}

fn claude_tool(name: &str) -> &str {
    match name {
        "run_command" => "Bash",
        "write_file" | "write_to_file" => "Write",
        "edit_file" | "replace_file_content" | "multi_replace_file_content" => "Edit",
        "read_file" | "view_file" => "Read",
        "grep_search" => "Grep",
        "find_by_name" => "Glob",
        "list_dir" => "LS",
        "read_url_content" => "WebFetch",
        "search_web" => "WebSearch",
        "invoke_subagent" => "Task",
        _ => name,
    }
}

fn agy_cwd(input: &Value) -> Option<&str> {
    input["cwd"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            input["workspacePaths"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
}

fn mcp_server_and_tool(input: &Value) -> Option<(&str, &str)> {
    if input["toolCall"]["name"].as_str() != Some("call_mcp_tool") {
        return None;
    }
    let args = input["toolCall"]["args"].as_object()?;
    let server = args
        .get("ServerName")
        .or_else(|| args.get("serverName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let tool = args
        .get("ToolName")
        .or_else(|| args.get("toolName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    Some((server, tool))
}

fn mcp_eager_tool_name(input: &Value) -> Option<&str> {
    let name = input["toolCall"]["name"].as_str()?;
    (name.starts_with("mcp_") && name != "call_mcp_tool").then_some(name)
}

fn first_str_alias(args: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
        .map(String::from)
}

fn agy_input(input: &Value, event: &str) -> Value {
    let cwd = agy_cwd(input)
        .map(|s| json!(s))
        .unwrap_or(Value::Null);
    let mut result = json!({
        "session_id": input["conversationId"],
        "cwd": cwd,
        "transcript_path": input["transcriptPath"],
        "hook_event_name": event,
    });
    if matches!(event, "PreToolUse" | "PostToolUse") {
        if let Some((server, tool)) = mcp_server_and_tool(input) {
            result["tool_name"] = json!(format!("mcp__{server}__{tool}"));
            let inner = input["toolCall"]["args"]
                .get("Arguments")
                .or_else(|| input["toolCall"]["args"].get("arguments"))
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            result["tool_input"] = inner;
        } else if let Some(raw_name) = mcp_eager_tool_name(input) {
            result["tool_name"] = json!(raw_name);
            result["tool_input"] = input["toolCall"]["args"].clone();
        } else {
            let raw_tool_name = input["toolCall"]["name"].as_str().unwrap_or("");
            let mut tool_name = claude_tool(raw_tool_name).to_string();
            let mut args = input["toolCall"]["args"].clone();
            if let Some(args) = args.as_object_mut() {
                let edit_replace_all = raw_tool_name == "edit_file"
                    || args.get("AllowMultiple").and_then(Value::as_bool) == Some(true);
                if let Some(command) =
                    first_str_alias(args, &["CommandLine", "command", "Command", "cmd"])
                {
                    args.insert("command".into(), json!(command));
                }
                if !args.get("file_path").is_some_and(Value::is_string) {
                    if let Some(path) =
                        first_str_alias(args, &["Path", "TargetFile", "AbsolutePath"])
                    {
                        args.insert("file_path".into(), json!(path));
                    }
                }
                if !args.get("content").is_some_and(Value::is_string) {
                    if let Some(content) = first_str_alias(args, &["Content", "CodeContent"]) {
                        args.insert("content".into(), json!(content));
                    }
                }
                if !args.get("old_string").is_some_and(Value::is_string) {
                    if let Some(old) = first_str_alias(args, &["Target", "TargetContent"]) {
                        args.insert("old_string".into(), json!(old));
                        if edit_replace_all && !args.contains_key("replace_all") {
                            args.insert("replace_all".into(), json!(true));
                        }
                    }
                }
                if !args.get("new_string").is_some_and(Value::is_string) {
                    if let Some(new) =
                        first_str_alias(args, &["Replacement", "ReplacementContent"])
                    {
                        args.insert("new_string".into(), json!(new));
                    }
                }
                let raw_edits = args
                    .get("Edits")
                    .or_else(|| args.get("ReplacementChunks"))
                    .and_then(Value::as_array)
                    .filter(|arr| !arr.is_empty())
                    .cloned();
                if let Some(items) = raw_edits {
                    let mapped: Vec<Value> = items
                        .iter()
                        .filter_map(Value::as_object)
                        .map(|item| {
                            let old = first_str_alias(
                                item,
                                &["old_string", "Target", "TargetContent"],
                            )
                            .unwrap_or_default();
                            let new = first_str_alias(
                                item,
                                &["new_string", "Replacement", "ReplacementContent"],
                            )
                            .unwrap_or_default();
                            let item_replace_all = edit_replace_all
                                || item.get("replace_all").and_then(Value::as_bool) == Some(true)
                                || item.get("AllowMultiple").and_then(Value::as_bool) == Some(true);
                            if item_replace_all {
                                json!({"old_string": old, "new_string": new, "replace_all": true})
                            } else {
                                json!({"old_string": old, "new_string": new})
                            }
                        })
                        .collect();
                    args.insert("edits".into(), json!(mapped));
                    tool_name = "MultiEdit".into();
                }
            }
            result["tool_name"] = json!(tool_name);
            result["tool_input"] = args;
        }
    }
    if event == "PostToolUse" {
        // AGY's PostToolUse payload does not include tool output (hooks.md: "The hook
        // doesn't get the original result in its input"), so `input["result"]` is absent
        // on AGY today; forward it defensively if a host supplies it. Hooks that need
        // tool stdout on AGY must read `transcriptPath` or ship a native `agy/` overlay.
        if !input["result"].is_null() {
            result["tool_response"] = input["result"].clone();
        }
        if let Some(err) = input["error"].as_str().filter(|s| !s.is_empty()) {
            result["error"] = json!(err);
        }
    }
    if event == "Stop" {
        result["stop_hook_active"] =
            json!(input["continuationActive"].as_bool().unwrap_or(false));
    }
    if event == "UserPromptSubmit" {
        result["prompt"] = json!(input["lastUserInput"].as_str().unwrap_or(""));
    }
    result
}

fn agy_overwrite(raw_input: &Value, updated: &Value) -> Value {
    let agy_tool = raw_input["toolCall"]["name"].as_str().unwrap_or("");
    let orig_args = raw_input["toolCall"]["args"].as_object();
    if agy_tool == "call_mcp_tool" {
        let key = if orig_args.is_some_and(|m| m.contains_key("arguments") && !m.contains_key("Arguments"))
        {
            "arguments"
        } else {
            "Arguments"
        };
        return json!({ key: updated });
    }
    let Some(updated_map) = updated.as_object() else {
        return updated.clone();
    };
    let mut out = serde_json::Map::new();
    let pick_key = |candidates: &[&str], fallback: &str| -> String {
        orig_args
            .and_then(|orig| {
                candidates
                    .iter()
                    .find(|k| orig.contains_key(**k))
                    .map(|k| (*k).to_string())
            })
            .unwrap_or_else(|| fallback.to_string())
    };
    for (k, v) in updated_map {
        match k.as_str() {
            "command" if agy_tool == "run_command" || orig_args.is_some_and(|m| m.contains_key("CommandLine")) => {
                let target = pick_key(&["CommandLine", "Command", "cmd", "command"], "CommandLine");
                out.insert(target, v.clone());
            }
            "file_path" => {
                let default = match agy_tool {
                    "write_to_file" | "replace_file_content" | "multi_replace_file_content" => {
                        "TargetFile"
                    }
                    "view_file" => "AbsolutePath",
                    _ => "Path",
                };
                let target = pick_key(&["Path", "TargetFile", "AbsolutePath", "file_path"], default);
                out.insert(target, v.clone());
            }
            "content" => {
                let default = if agy_tool == "write_to_file" {
                    "CodeContent"
                } else {
                    "Content"
                };
                let target = pick_key(&["Content", "CodeContent", "content"], default);
                out.insert(target, v.clone());
            }
            "old_string" => {
                let default = if agy_tool == "replace_file_content" {
                    "TargetContent"
                } else {
                    "Target"
                };
                let target = pick_key(&["Target", "TargetContent", "old_string"], default);
                out.insert(target, v.clone());
            }
            "new_string" => {
                let default = if agy_tool == "replace_file_content" {
                    "ReplacementContent"
                } else {
                    "Replacement"
                };
                let target = pick_key(&["Replacement", "ReplacementContent", "new_string"], default);
                out.insert(target, v.clone());
            }
            "edits" => {
                if let Some(arr) = v.as_array() {
                    if orig_args.is_some_and(|m| m.contains_key("ReplacementChunks")) {
                        let mapped: Vec<Value> = arr
                            .iter()
                            .filter_map(Value::as_object)
                            .map(|item| {
                                json!({
                                    "TargetContent": item.get("old_string").cloned().unwrap_or_else(|| json!("")),
                                    "ReplacementContent": item.get("new_string").cloned().unwrap_or_else(|| json!("")),
                                })
                            })
                            .collect();
                        out.insert("ReplacementChunks".into(), json!(mapped));
                    } else {
                        let mapped: Vec<Value> = arr
                            .iter()
                            .filter_map(Value::as_object)
                            .map(|item| {
                                json!({
                                    "Target": item.get("old_string").cloned().unwrap_or_else(|| json!("")),
                                    "Replacement": item.get("new_string").cloned().unwrap_or_else(|| json!("")),
                                })
                            })
                            .collect();
                        out.insert("Edits".into(), json!(mapped));
                    }
                } else {
                    out.insert(k.clone(), v.clone());
                }
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

// Hook commands often contain a shell and an absolute script path. Walk only existing
// ancestors; never infer a plugin root from an arbitrary working directory.
fn plugin_root(command: &[String]) -> Option<PathBuf> {
    for arg in command {
        // Try argv paths directly, then shell words for commands passed to sh -c.
        for word in std::iter::once(arg.clone()).chain(shell_words(arg)) {
            let path = Path::new(&word);
            if !path.is_absolute() {
                continue;
            }
            for parent in path.ancestors() {
                if parent.join(".claude-plugin/plugin.json").is_file()
                    || parent.join(".codex-plugin/plugin.json").is_file()
                    || parent.join("plugin.json").is_file()
                {
                    return Some(parent.to_path_buf());
                }
            }
        }
    }
    None
}

fn shell_words(text: &str) -> Vec<String> {
    let (mut quote, mut escaped, mut word) = (None, false, String::new());
    let mut words = Vec::new();
    for c in text.chars() {
        if escaped {
            word.push(c);
            escaped = false;
        } else if c == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if quote.is_none() && (c.is_whitespace() || ";()|&".contains(c)) {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn kill_process_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let pgid = format!("-{}", child.id());
        let _ = Command::new("/bin/kill")
            .args(["-TERM", "--", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let grace = Instant::now() + Duration::from_millis(100);
        while Instant::now() < grace {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
        let _ = child.wait();
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn execute(command: &[String], input: &Value, host: &str, timeout: Duration) -> Res<Output> {
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    if let Some(root) = plugin_root(command) {
        cmd.env("CLAUDE_PLUGIN_ROOT", &root);
        cmd.env("PLUGIN_ROOT", &root);
    }
    if let Some(cwd) = input["cwd"].as_str().filter(|s| !s.is_empty()) {
        cmd.env("CLAUDE_PROJECT_DIR", cwd);
        let dir = Path::new(cwd);
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    }
    if std::env::var_os("BATON_CALLER").is_none() {
        cmd.env("BATON_CALLER", host);
    }
    let mut child = cmd.spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let bytes = serde_json::to_vec(input)?;
    let start = Instant::now();
    let deadline = start + timeout;

    // Drain stdout/stderr concurrently with writing stdin so a verbose guard cannot deadlock.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&bytes);
    });
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let now = Instant::now();
        if now >= deadline {
            kill_process_group(&mut child);
            let _ = writer.join();
            let _ = out_reader.join();
            let _ = err_reader.join();
            return Err(Error::new(
                124,
                format!("hook timed out after {}ms", timeout.as_millis()),
            ));
        }
        let step = if now.duration_since(start) < Duration::from_millis(20) {
            Duration::from_millis(1)
        } else {
            Duration::from_millis(10)
        };
        std::thread::sleep(deadline.saturating_duration_since(now).min(step));
    };
    let _ = writer.join();
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn deny(host: &str, reason: &str) -> Value {
    if host == "agy" {
        json!({"decision":"deny", "reason":reason})
    } else {
        json!({"hookSpecificOutput":{"hookEventName":"PreToolUse", "permissionDecision":"deny", "permissionDecisionReason":reason}})
    }
}

fn reason(output: &Value) -> &str {
    output["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| output["reason"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("guard requested permission; this host cannot safely prompt")
}

fn ask_reason(output: &Value) -> &str {
    output["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| output["reason"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("guard requested permission")
}

fn translate_pre_tool_output(host: &str, raw_input: &Value, mut output: Value) -> Res<Value> {
    if !output.is_object() {
        return Err(Error::new(1, "guard output must be a JSON object"));
    }
    let permission = &output["hookSpecificOutput"]["permissionDecision"];
    let decision = permission.as_str().unwrap_or("");
    if !permission.is_null() && !permission.is_string() {
        return Err(Error::new(1, "guard permission decision must be a string"));
    }
    let is_ask = decision == "ask" || (decision.is_empty() && output["decision"] == "ask");
    let is_deny = decision == "deny" || output["decision"] == "block";
    if host == "agy" {
        if is_ask {
            return Ok(json!({"decision": "ask", "reason": ask_reason(&output)}));
        }
        if is_deny {
            return Ok(deny("agy", reason(&output)));
        }
    }
    if is_ask && host == "codex" {
        output["hookSpecificOutput"]["permissionDecision"] = json!("deny");
        if output["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .is_none_or(str::is_empty)
        {
            output["hookSpecificOutput"]["permissionDecisionReason"] =
                json!("guard requested permission; Codex cannot safely prompt");
        }
        return Ok(output);
    }
    if !["", "allow", "deny"].contains(&decision) {
        return Err(Error::new(1, "unknown guard permission decision"));
    }
    if host == "codex"
        && decision.is_empty()
        && output["hookSpecificOutput"].get("updatedInput").is_some()
    {
        output["hookSpecificOutput"]["permissionDecision"] = json!("allow");
    }
    if host == "agy" {
        let updated = output["hookSpecificOutput"]
            .get("updatedInput")
            .or_else(|| output.get("updatedInput"))
            .filter(|v| v.is_object());
        output = match updated {
            Some(updated) => json!({
                "decision": "allow",
                "overwrite": agy_overwrite(raw_input, updated),
            }),
            None => json!({"decision":"allow"}),
        };
    }
    Ok(output)
}

fn post_tool_feedback(output: &Value) -> String {
    let mut parts = Vec::new();
    if output["decision"] == "block" {
        if let Some(r) = output["reason"].as_str().filter(|s| !s.is_empty()) {
            parts.push(r);
        }
    }
    if let Some(ctx) = output["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .or_else(|| output["additionalContext"].as_str())
        .filter(|s| !s.is_empty())
    {
        if !parts.contains(&ctx) {
            parts.push(ctx);
        }
    }
    parts.join("\n")
}

fn mcp_matches(pattern: &str, server: &str, tool: &str) -> bool {
    let double = format!("mcp__{server}__{tool}");
    let single = format!("mcp__{server}_{tool}");
    regex::is_match(pattern, &double, true) || regex::is_match(pattern, &single, true)
}

fn mcp_matches_input(pattern: &str, raw_input: &Value) -> bool {
    if let Some((server, tool)) = mcp_server_and_tool(raw_input) {
        return mcp_matches(pattern, server, tool);
    }
    if let Some(raw_name) = mcp_eager_tool_name(raw_input) {
        if regex::is_match(pattern, raw_name, true) {
            return true;
        }
        if !raw_name.starts_with("mcp__") {
            let normalized = raw_name.replacen("mcp_", "mcp__", 1);
            if regex::is_match(pattern, &normalized, true) {
                return true;
            }
        }
    }
    false
}

pub fn run(options: &Options) -> Res<i32> {
    let pre = options.event == "PreToolUse";
    let result = adapt(options);
    match result {
        Ok((output, code)) => {
            if let Some(output) = output {
                println!("{output}");
            }
            Ok(code)
        }
        Err(error) if pre => {
            println!("{}", deny(&options.host, &format!("hook failed: {error}")));
            Ok(0)
        }
        Err(error) => Err(error),
    }
}

fn adapt(options: &Options) -> Res<(Option<Value>, i32)> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    let raw_input: Value = serde_json::from_str(&text)?;
    if !raw_input.is_object() {
        return Err(Error::new(1, "hook input must be an object"));
    }
    if options.host == "agy"
        && options.event == "UserPromptSubmit"
        && raw_input["invocationNum"].as_u64() != Some(0)
    {
        return Ok((Some(json!({})), 0));
    }
    if options.host == "agy" && matches!(options.event.as_str(), "PreToolUse" | "PostToolUse") {
        if let Some(ref pattern) = options.mcp_matcher {
            let matched = mcp_matches_input(pattern, &raw_input);
            if !matched {
                let passthrough = if options.event == "PreToolUse" {
                    json!({"decision":"allow"})
                } else {
                    json!({})
                };
                return Ok((Some(passthrough), 0));
            }
        }
    }
    let input = if options.host == "agy" {
        agy_input(&raw_input, &options.event)
    } else {
        raw_input.clone()
    };
    let result = execute(
        &options.command,
        &input,
        &options.host,
        options.timeout.unwrap_or(DEFAULT_TIMEOUT),
    )?;
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    if options.host == "codex" && result.status.code() == Some(2) {
        eprint!("{stderr}");
        return Ok((None, 2));
    }
    if options.host == "agy" && result.status.code() == Some(2) {
        let msg = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        match options.event.as_str() {
            "PreToolUse" => {
                let reason = if msg.is_empty() { "blocked by hook" } else { msg };
                return Ok((Some(deny("agy", reason)), 0));
            }
            "PostToolUse" => {
                let feedback = if msg.is_empty() {
                    "hook reported an issue"
                } else {
                    msg
                };
                let _ = crate::agy::queue_post_feedback(&raw_input, feedback);
                return Ok((Some(json!({})), 0));
            }
            "Stop" => {
                let reason = if msg.is_empty() { "blocked by hook" } else { msg };
                return Ok((Some(json!({"decision":"continue", "reason":reason})), 0));
            }
            "UserPromptSubmit" => {
                let reason = if msg.is_empty() { "blocked by hook" } else { msg };
                return Ok((
                    Some(json!({
                        "injectSteps": [{"errorMessage": {"userMessage": reason}}],
                        "terminationBehavior": "terminate"
                    })),
                    0,
                ));
            }
            _ => {}
        }
    }
    if !result.status.success() {
        return Err(Error::new(
            result.status.code().unwrap_or(1),
            if stderr.trim().is_empty() {
                format!("guard exited with {}", result.status)
            } else {
                stderr.trim().into()
            },
        ));
    }
    let parsed = serde_json::from_slice::<Value>(&result.stdout);
    if options.event == "PreToolUse" {
        // A Claude guard that allows exits 0 and prints nothing.
        let output = if stdout.trim().is_empty() {
            json!({})
        } else {
            parsed?
        };
        return Ok((
            Some(translate_pre_tool_output(&options.host, &raw_input, output)?),
            0,
        ));
    }
    if options.host == "codex" {
        // Non-tool hooks may legitimately print plain context instead of JSON.
        print!("{stdout}");
        return Ok((None, 0));
    }
    if options.event == "PostToolUse" {
        if let Ok(output) = &parsed {
            if output.is_object() {
                let feedback = post_tool_feedback(output);
                if !feedback.is_empty() {
                    let _ = crate::agy::queue_post_feedback(&raw_input, &feedback);
                }
            }
        }
        return Ok((Some(json!({})), 0));
    }
    if let Ok(output) = &parsed {
        if options.event == "Stop" && output["decision"] == "block" {
            return Ok((
                Some(
                    json!({"decision":"continue", "reason":output["reason"].as_str().unwrap_or("")}),
                ),
                0,
            ));
        }
        if options.event == "UserPromptSubmit" && output["decision"] == "block" {
            let reason = output["reason"].as_str().unwrap_or("blocked by hook");
            return Ok((
                Some(json!({
                    "injectSteps": [{"errorMessage": {"userMessage": reason}}],
                    "terminationBehavior": "terminate"
                })),
                0,
            ));
        }
    }
    let context = match &parsed {
        Ok(output) if output.is_object() => output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .or_else(|| output["additionalContext"].as_str())
            .unwrap_or(""),
        _ => stdout.trim_end(),
    };
    let output = if context.is_empty() {
        json!({})
    } else {
        json!({"injectSteps":[{"systemMessage":{"systemMessage":context}}]})
    };
    Ok((Some(output), 0))
}

/// Minimal dependency-free Thompson NFA regex engine for Claude hook MCP matchers.
/// Supports alternation (`|`), grouping (`(...)`, `(?:...)`, `(?i)`), character classes
/// (`[...]`, `[^...]`, ranges), anchors (`^`, `$`), wildcards (`.`), quantifiers
/// (`*`, `+`, `?`, lazy variants), and escapes (`\w`, `\d`, `\s`, etc.) in linear time.
mod regex {
    #[derive(Clone)]
    enum ClassItem {
        Single(char),
        Range(char, char),
        Word,
        NonWord,
        Digit,
        NonDigit,
        Space,
        NonSpace,
    }

    #[derive(Clone)]
    enum Matcher {
        Any,
        Literal(char),
        Class { negated: bool, items: Vec<ClassItem> },
    }

    impl Matcher {
        fn matches(&self, c: char, case_insensitive: bool) -> bool {
            let norm = |ch: char| {
                if case_insensitive {
                    ch.to_ascii_lowercase()
                } else {
                    ch
                }
            };
            match self {
                Matcher::Any => c != '\n',
                Matcher::Literal(l) => norm(c) == norm(*l),
                Matcher::Class { negated, items } => {
                    let cn = norm(c);
                    let hit = items.iter().any(|item| match item {
                        ClassItem::Single(ch) => cn == norm(*ch),
                        ClassItem::Range(a, b) => {
                            let (lo, hi) = (norm(*a), norm(*b));
                            cn >= lo && cn <= hi
                        }
                        ClassItem::Word => c.is_ascii_alphanumeric() || c == '_',
                        ClassItem::NonWord => !(c.is_ascii_alphanumeric() || c == '_'),
                        ClassItem::Digit => c.is_ascii_digit(),
                        ClassItem::NonDigit => !c.is_ascii_digit(),
                        ClassItem::Space => c.is_ascii_whitespace(),
                        ClassItem::NonSpace => !c.is_ascii_whitespace(),
                    });
                    if *negated { !hit } else { hit }
                }
            }
        }
    }

    enum Expr {
        Empty,
        Atom(Matcher),
        StartAnchor,
        EndAnchor,
        Concat(Vec<Expr>),
        Alt(Vec<Expr>),
        Repeat {
            inner: Box<Expr>,
            min: usize,
            max: Option<usize>,
        },
    }

    struct Parser {
        chars: Vec<char>,
        pos: usize,
    }

    impl Parser {
        fn new(pattern: &str) -> Self {
            Self {
                chars: pattern.chars().collect(),
                pos: 0,
            }
        }
        fn peek(&self) -> Option<char> {
            self.chars.get(self.pos).copied()
        }
        fn next(&mut self) -> Option<char> {
            let c = self.peek()?;
            self.pos += 1;
            Some(c)
        }
        fn parse_alt(&mut self) -> Result<Expr, ()> {
            let mut branches = vec![self.parse_concat()?];
            while self.peek() == Some('|') {
                self.next();
                branches.push(self.parse_concat()?);
            }
            Ok(if branches.len() == 1 {
                branches.pop().unwrap()
            } else {
                Expr::Alt(branches)
            })
        }
        fn parse_concat(&mut self) -> Result<Expr, ()> {
            let mut parts = Vec::new();
            while let Some(c) = self.peek() {
                if c == ')' || c == '|' {
                    break;
                }
                if let Some(expr) = self.parse_quantified()? {
                    parts.push(expr);
                }
            }
            Ok(match parts.len() {
                0 => Expr::Empty,
                1 => parts.pop().unwrap(),
                _ => Expr::Concat(parts),
            })
        }
        fn parse_quantified(&mut self) -> Result<Option<Expr>, ()> {
            let Some(atom) = self.parse_atom()? else {
                return Ok(None);
            };
            let mut expr = atom;
            while let Some(q) = self.peek() {
                let (min, max) = match q {
                    '*' => (0, None),
                    '+' => (1, None),
                    '?' => (0, Some(1)),
                    _ => break,
                };
                self.next();
                if self.peek() == Some('?') {
                    self.next();
                }
                expr = Expr::Repeat {
                    inner: Box::new(expr),
                    min,
                    max,
                };
            }
            Ok(Some(expr))
        }
        fn parse_atom(&mut self) -> Result<Option<Expr>, ()> {
            let Some(c) = self.next() else {
                return Ok(None);
            };
            match c {
                '.' => Ok(Some(Expr::Atom(Matcher::Any))),
                '^' => Ok(Some(Expr::StartAnchor)),
                '$' => Ok(Some(Expr::EndAnchor)),
                '(' => {
                    if self.peek() == Some('?') {
                        self.next();
                        match self.peek() {
                            Some(':') => {
                                self.next();
                            }
                            Some('i' | 'm' | 's' | 'x' | '-') => {
                                while let Some(ch) = self.peek() {
                                    if ch == ':' || ch == ')' {
                                        break;
                                    }
                                    self.next();
                                }
                                if self.peek() == Some(')') {
                                    self.next();
                                    return Ok(None);
                                }
                                if self.peek() == Some(':') {
                                    self.next();
                                }
                            }
                            _ => {}
                        }
                    }
                    let inner = self.parse_alt()?;
                    if self.next() != Some(')') {
                        return Err(());
                    }
                    Ok(Some(inner))
                }
                '[' => Ok(Some(Expr::Atom(self.parse_class()?))),
                '\\' => {
                    let esc = self.next().ok_or(())?;
                    Ok(Some(Expr::Atom(match esc {
                        'w' => Matcher::Class {
                            negated: false,
                            items: vec![ClassItem::Word],
                        },
                        'W' => Matcher::Class {
                            negated: false,
                            items: vec![ClassItem::NonWord],
                        },
                        'd' => Matcher::Class {
                            negated: false,
                            items: vec![ClassItem::Digit],
                        },
                        'D' => Matcher::Class {
                            negated: false,
                            items: vec![ClassItem::NonDigit],
                        },
                        's' => Matcher::Class {
                            negated: false,
                            items: vec![ClassItem::Space],
                        },
                        'S' => Matcher::Class {
                            negated: false,
                            items: vec![ClassItem::NonSpace],
                        },
                        other => Matcher::Literal(other),
                    })))
                }
                other => Ok(Some(Expr::Atom(Matcher::Literal(other)))),
            }
        }
        fn parse_class(&mut self) -> Result<Matcher, ()> {
            let negated = if self.peek() == Some('^') {
                self.next();
                true
            } else {
                false
            };
            let mut items = Vec::new();
            let mut first = true;
            while let Some(c) = self.next() {
                if c == ']' && !first {
                    return Ok(Matcher::Class { negated, items });
                }
                first = false;
                if c == '\\' {
                    let esc = self.next().ok_or(())?;
                    match esc {
                        'w' => items.push(ClassItem::Word),
                        'W' => items.push(ClassItem::NonWord),
                        'd' => items.push(ClassItem::Digit),
                        'D' => items.push(ClassItem::NonDigit),
                        's' => items.push(ClassItem::Space),
                        'S' => items.push(ClassItem::NonSpace),
                        other => items.push(ClassItem::Single(other)),
                    }
                } else if self.peek() == Some('-')
                    && self.chars.get(self.pos + 1).is_some_and(|&n| n != ']')
                {
                    self.next(); // consume '-'
                    let end = match self.next().ok_or(())? {
                        '\\' => self.next().ok_or(())?,
                        ch => ch,
                    };
                    items.push(ClassItem::Range(c, end));
                } else {
                    items.push(ClassItem::Single(c));
                }
            }
            Err(())
        }
    }

    enum Inst {
        Char(Matcher, usize),
        StartAnchor(usize),
        EndAnchor(usize),
        Split(usize, usize),
        Jmp(usize),
        Match,
    }

    struct Compiler {
        insts: Vec<Inst>,
    }

    impl Compiler {
        fn emit(&mut self, inst: Inst) -> usize {
            let id = self.insts.len();
            self.insts.push(inst);
            id
        }
        fn compile(&mut self, expr: &Expr, next: usize) -> usize {
            match expr {
                Expr::Empty => next,
                Expr::Atom(m) => self.emit(Inst::Char(m.clone(), next)),
                Expr::StartAnchor => self.emit(Inst::StartAnchor(next)),
                Expr::EndAnchor => self.emit(Inst::EndAnchor(next)),
                Expr::Concat(parts) => {
                    let mut target = next;
                    for part in parts.iter().rev() {
                        target = self.compile(part, target);
                    }
                    target
                }
                Expr::Alt(branches) => {
                    let mut targets: Vec<usize> = branches
                        .iter()
                        .map(|b| self.compile(b, next))
                        .collect();
                    let mut cur = targets.pop().unwrap_or(next);
                    while let Some(prev) = targets.pop() {
                        cur = self.emit(Inst::Split(prev, cur));
                    }
                    cur
                }
                Expr::Repeat { inner, min, max } => match (*min, *max) {
                    (0, Some(1)) => {
                        let body = self.compile(inner, next);
                        self.emit(Inst::Split(body, next))
                    }
                    (0, None) => {
                        let split = self.emit(Inst::Jmp(0));
                        let body = self.compile(inner, split);
                        self.insts[split] = Inst::Split(body, next);
                        split
                    }
                    (1, None) => {
                        let split = self.emit(Inst::Jmp(0));
                        let body = self.compile(inner, split);
                        self.insts[split] = Inst::Split(body, next);
                        body
                    }
                    _ => self.compile(inner, next),
                },
            }
        }
    }

    fn add_state(
        insts: &[Inst],
        state: usize,
        pos: usize,
        len: usize,
        out: &mut Vec<usize>,
        visited: &mut [bool],
    ) {
        if visited[state] {
            return;
        }
        visited[state] = true;
        match &insts[state] {
            Inst::Jmp(t) => add_state(insts, *t, pos, len, out, visited),
            Inst::Split(a, b) => {
                add_state(insts, *a, pos, len, out, visited);
                add_state(insts, *b, pos, len, out, visited);
            }
            Inst::StartAnchor(t) => {
                if pos == 0 {
                    add_state(insts, *t, pos, len, out, visited);
                }
            }
            Inst::EndAnchor(t) => {
                if pos == len {
                    add_state(insts, *t, pos, len, out, visited);
                }
            }
            Inst::Char(_, _) | Inst::Match => out.push(state),
        }
    }

    pub fn is_match(pattern: &str, text: &str, case_insensitive: bool) -> bool {
        if pattern.is_empty() {
            return false;
        }
        let mut parser = Parser::new(pattern);
        let Ok(expr) = parser.parse_alt() else {
            return false;
        };
        if parser.pos != parser.chars.len() {
            return false;
        }
        let mut compiler = Compiler { insts: Vec::new() };
        let match_state = compiler.emit(Inst::Match);
        let start_state = compiler.compile(&expr, match_state);
        let chars: Vec<char> = text.chars().collect();
        let len = chars.len();
        let n = compiler.insts.len();
        let mut current = Vec::new();
        let mut next = Vec::new();
        let mut visited = vec![false; n];
        for start_pos in 0..=len {
            current.clear();
            visited.fill(false);
            add_state(&compiler.insts, start_state, start_pos, len, &mut current, &mut visited);
            if current.contains(&match_state) {
                return true;
            }
            for (offset, &ch) in chars[start_pos..].iter().enumerate() {
                let pos = start_pos + offset + 1;
                next.clear();
                visited.fill(false);
                for &s in &current {
                    if let Inst::Char(m, target) = &compiler.insts[s] {
                        if m.matches(ch, case_insensitive) {
                            add_state(&compiler.insts, *target, pos, len, &mut next, &mut visited);
                        }
                    }
                }
                if next.contains(&match_state) {
                    return true;
                }
                if next.is_empty() {
                    break;
                }
                std::mem::swap(&mut current, &mut next);
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_1530_tool_tables_and_claude_reverse_map() {
        assert_eq!(tools("Read"), &["read_file", "view_file"]);
        assert_eq!(tools("Write"), &["write_file", "write_to_file"]);
        assert_eq!(
            tools("Edit"),
            &["edit_file", "replace_file_content", "multi_replace_file_content"]
        );
        assert_eq!(tools("MultiEdit"), tools("Edit"));
        assert_eq!(tools("Bash"), &["run_command"]);
        assert!(tools("WebSearch").contains(&"search_web"));
        assert!(tools("WebFetch").contains(&"search_web"));

        assert_eq!(agent_tools("Read"), &["read_file"]);
        assert_eq!(agent_tools("Grep"), &["read_file"]);
        assert_eq!(agent_tools("Glob"), &["read_file"]);
        assert_eq!(agent_tools("LS"), &["read_file"]);
        assert_eq!(agent_tools("Write"), &["write_file"]);
        assert_eq!(agent_tools("Edit"), &["edit_file"]);
        assert_eq!(agent_tools("MultiEdit"), &["edit_file"]);
        assert_eq!(agent_tools("Bash"), &["run_command", "manage_task"]);
        assert_eq!(agent_tools("WebFetch"), &["search_web"]);
        assert_eq!(agent_tools("WebSearch"), &["search_web"]);
        assert_eq!(agent_tools("Task"), &["invoke_subagent"]);
        assert_eq!(agent_tools("mcp__lean-lsp__lean_goal"), &["call_mcp_tool"]);
        assert_eq!(disallowed_agy_tools("Bash"), &["run_command", "manage_task"]);
        assert!(disallowed_agy_tools("Grep").is_empty());

        assert_eq!(claude_tool("read_file"), "Read");
        assert_eq!(claude_tool("write_file"), "Write");
        assert_eq!(claude_tool("edit_file"), "Edit");
        assert_eq!(claude_tool("view_file"), "Read");
        assert_eq!(claude_tool("write_to_file"), "Write");
        assert_eq!(claude_tool("replace_file_content"), "Edit");
        assert_eq!(claude_tool("run_command"), "Bash");
    }

    #[test]
    fn mcp_regex_matcher_handles_figma_lean_and_anchors() {
        assert!(mcp_matches("mcp__.*[Ff]igma.*__use_figma", "figma", "use_figma"));
        assert!(mcp_matches(
            "mcp__.*[Ff]igma.*__use_figma",
            "claude_ai_Figma",
            "use_figma"
        ));
        assert!(mcp_matches(
            "mcp__.*[Ff]igma.*__use_figma",
            "FIGMA",
            "use_figma"
        ));
        assert!(!mcp_matches(
            "mcp__.*[Ff]igma.*__use_figma",
            "figma",
            "get_screenshot"
        ));
        assert!(!mcp_matches(
            "mcp__.*[Ff]igma.*__use_figma",
            "lean-lsp",
            "lean_goal"
        ));
        assert!(mcp_matches("mcp__lean-lsp__.*", "lean-lsp", "lean_goal"));
        assert!(mcp_matches("^mcp__foo__bar$", "foo", "bar"));
        assert!(!mcp_matches("^mcp__foo__bar$", "foo", "bar_extra"));
        assert!(mcp_matches("mcp__foo_bar", "foo", "bar"));
        assert!(mcp_matches("(?i)mcp__.*(figma|sketch).*__use", "Figma", "use_figma"));
    }

    #[test]
    fn agy_input_normalizes_cwd_prompt_file_edits_and_post_result() {
        let edit = agy_input(
            &json!({
                "conversationId": "c1",
                "cwd": "/real/cwd",
                "workspacePaths": ["/workspace"],
                "transcriptPath": "/t.jsonl",
                "toolCall": {
                    "name": "edit_file",
                    "args": {
                        "Path": "/real/cwd/paper.tex",
                        "Target": "old text",
                        "Replacement": "new text"
                    }
                }
            }),
            "PreToolUse",
        );
        assert_eq!(edit["cwd"], "/real/cwd");
        assert_eq!(edit["tool_name"], "Edit");
        assert_eq!(edit["tool_input"]["file_path"], "/real/cwd/paper.tex");
        assert_eq!(edit["tool_input"]["old_string"], "old text");
        assert_eq!(edit["tool_input"]["new_string"], "new text");
        assert_eq!(edit["tool_input"]["replace_all"], true);

        let multi = agy_input(
            &json!({
                "toolCall": {
                    "name": "edit_file",
                    "args": {
                        "Path": "/real/cwd/paper.tex",
                        "Edits": [
                            {"Target": "a", "Replacement": "b"},
                            {"Target": "c", "Replacement": "d"}
                        ]
                    }
                }
            }),
            "PreToolUse",
        );
        assert_eq!(multi["tool_name"], "MultiEdit");
        assert_eq!(
            multi["tool_input"]["edits"],
            json!([
                {"old_string": "a", "new_string": "b", "replace_all": true},
                {"old_string": "c", "new_string": "d", "replace_all": true}
            ])
        );

        let write = agy_input(
            &json!({
                "toolCall": {
                    "name": "write_file",
                    "args": {
                        "Path": "/real/cwd/out.tex",
                        "Content": "hello"
                    }
                }
            }),
            "PreToolUse",
        );
        assert_eq!(write["tool_name"], "Write");
        assert_eq!(write["tool_input"]["file_path"], "/real/cwd/out.tex");
        assert_eq!(write["tool_input"]["content"], "hello");

        let prompt = agy_input(
            &json!({"invocationNum": 0, "lastUserInput": "/lean4:prove Foo.lean"}),
            "UserPromptSubmit",
        );
        assert_eq!(prompt["prompt"], "/lean4:prove Foo.lean");

        let post = agy_input(
            &json!({
                "toolCall": {"name": "run_command", "args": {"CommandLine": "sbatch job.sh"}},
                "result": "Submitted batch job 42"
            }),
            "PostToolUse",
        );
        assert_eq!(post["tool_response"], "Submitted batch job 42");

        let mcp = agy_input(
            &json!({
                "toolCall": {
                    "name": "call_mcp_tool",
                    "args": {
                        "ServerName": "figma",
                        "ToolName": "use_figma",
                        "Arguments": {"fileKey": "k", "code": "x()"}
                    }
                }
            }),
            "PreToolUse",
        );
        assert_eq!(mcp["tool_name"], "mcp__figma__use_figma");
        assert_eq!(mcp["tool_input"], json!({"fileKey": "k", "code": "x()"}));

        let eager_mcp = json!({
            "toolCall": {
                "name": "mcp__claude_ai_Figma__use_figma",
                "args": {"fileKey": "k2", "code": "y()"}
            }
        });
        assert!(mcp_matches_input("mcp__.*[Ff]igma.*__use_figma", &eager_mcp));
        let eager_mapped = agy_input(&eager_mcp, "PreToolUse");
        assert_eq!(eager_mapped["tool_name"], "mcp__claude_ai_Figma__use_figma");
        assert_eq!(eager_mapped["tool_input"], json!({"fileKey": "k2", "code": "y()"}));
    }

    #[test]
    fn pre_tool_ask_passthrough_on_agy_vs_deny_on_codex() {
        let raw = json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "git push"}}});
        let ask_output = json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "ask",
                "permissionDecisionReason": "confirm push"
            }
        });
        let agy_res = translate_pre_tool_output("agy", &raw, ask_output.clone()).unwrap();
        assert_eq!(agy_res, json!({"decision": "ask", "reason": "confirm push"}));

        let codex_res = translate_pre_tool_output("codex", &raw, ask_output).unwrap();
        assert_eq!(codex_res["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            codex_res["hookSpecificOutput"]["permissionDecisionReason"],
            "confirm push"
        );

        let deny_output = json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "hard block"
            }
        });
        let agy_deny = translate_pre_tool_output("agy", &raw, deny_output).unwrap();
        assert_eq!(agy_deny, json!({"decision": "deny", "reason": "hard block"}));
    }

    #[test]
    fn stop_event_maps_continuation_active_to_stop_hook_active() {
        let active = agy_input(
            &json!({
                "conversationId": "c1",
                "executionNum": 1,
                "terminationReason": "NO_TOOL_CALL",
                "continuationActive": true
            }),
            "Stop",
        );
        assert_eq!(active["stop_hook_active"], true);

        let inactive = agy_input(
            &json!({
                "conversationId": "c1",
                "executionNum": 0,
                "terminationReason": "NO_TOOL_CALL",
                "continuationActive": false
            }),
            "Stop",
        );
        assert_eq!(inactive["stop_hook_active"], false);

        let omitted = agy_input(&json!({"conversationId": "c1"}), "Stop");
        assert_eq!(omitted["stop_hook_active"], false);
    }

    #[cfg(unix)]
    #[test]
    fn execute_timeout_kills_child_process_group_including_grandchildren() {
        let pid_file = std::env::temp_dir().join(format!(
            "baton-hook-timeout-pgid-{}.pid",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&pid_file);
        let script = format!(
            "/bin/sleep 30 & child=$!; echo $child > '{}'; wait",
            pid_file.display()
        );
        let start = Instant::now();
        let err = execute(
            &["/bin/sh".into(), "-c".into(), script],
            &json!({}),
            "agy",
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert_eq!(err.code, 124);
        assert!(start.elapsed() < Duration::from_secs(3));
        if let Ok(pid_txt) = std::fs::read_to_string(&pid_file) {
            let pid = pid_txt.trim();
            if !pid.is_empty() {
                // Give the OS a brief moment to reap after SIGKILL.
                std::thread::sleep(Duration::from_millis(50));
                let alive = Command::new("/bin/kill")
                    .args(["-0", pid])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                assert!(!alive, "grandchild pid {pid} survived hook timeout");
            }
        }
        let _ = std::fs::remove_file(&pid_file);
    }
}
