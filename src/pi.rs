//! The pi worker (user, 2026-12-10): the pi coding agent on `step-5`, paid from a research credit
//! grant served through a third-party relay, or on another provider of ~/.pi/agent/models.json
//! named by `--model <provider>/<id>` (e.g. nebius/moonshotai/Kimi-K3.1-Pro). pi runs in any
//! repository (user, 2026-12-11: the ~/code/comps-only rule is lifted), but never on anything
//! named qmri or FlowQmap or listed in `<baton home>/pi-deny` (`guard`), because the relay sees
//! every prompt and file the model reads.
//!
//! pi has no sandbox of its own: it runs in a user+mount namespace with $HOME read-only, the
//! worktree writable in edit mode (read-only in read mode), and only the task folder (pi's
//! config copy, sessions, TMPDIR) and ~/.npm writable. The key reaches pi only through
//! `keyfob run <secret> --`, inside the namespace.
//!
//! Every deployment-specific name (the pi provider, its model, the keyfob secret, the balance
//! cache and its refresh command, the expiry file) lives outside the repository in
//! `<baton home>/pi.json` (`Config`); without that file pi is unavailable.
use crate::{
    codex,
    copilot::{self, Event},
    paths,
    result::{Meta, Tokens, Worker as Report},
    status::Progress,
    worker::Worker,
    Error, Res,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{mpsc, OnceLock},
    time::{Duration, Instant},
};

/// Whether routing, usage and the statusline use pi.
pub const PI_ROUTED: bool = true;
/// The model shown when no local config names one.
pub const DEFAULT_MODEL: &str = "step-5";
/// baton's effort is pi's --thinking level (off, minimal, low, medium, high, xhigh, max).
/// step-5's top documented reasoning_effort (user 2026-12-10: always its best state).
pub const EFFORT: &str = "max";
/// Below this balance (CNY) the grant counts as used up (user 2026-12-10: 5, was 20).
pub const MIN_LEFT: f64 = 5.0;

/// The relay's local settings, `<baton home>/pi.json`, e.g.
/// `{"provider": "relay", "model": "relay/step-5", "secret": "relay-api-key",
///   "cost_cache": "~/.cache/relay-cost.json", "cost_refresh": ["python3", "~/bin/relay-cost.py"],
///   "expiry": "~/.pi/agent/relay.json"}`.
/// `provider` names the entry in ~/.pi/agent/models.json; `secret` is the keyfob secret pi and
/// `cost_refresh` run under; `cost_cache` holds {total, used, left (CNY), fetched_at}; `expiry`
/// holds {expires_at}. Paths may start with `~/`.
#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    pub provider: String,
    pub model: String,
    pub secret: String,
    pub cost_cache: String,
    #[serde(default)]
    pub cost_refresh: Vec<String>,
    #[serde(default)]
    pub expiry: Option<String>,
    /// keyfob secret of each other provider pi may run on, e.g. {"nebius": "nebius-api-key"}.
    #[serde(default)]
    pub secrets: std::collections::BTreeMap<String, String>,
}

impl Config {
    /// A configured path with `~/` taken from $HOME.
    pub fn path(value: &str) -> PathBuf {
        match value.strip_prefix("~/") {
            Some(rest) => user_home().join(rest),
            None => PathBuf::from(value),
        }
    }
}

pub fn config_path() -> Res<PathBuf> {
    Ok(paths::home()?.join("pi.json"))
}

/// The local relay config; an error (pi unavailable) when it is missing or invalid.
pub fn config() -> Res<Config> {
    let path = config_path()?;
    if !path.exists() {
        return Err(Error::new(
            1,
            format!("pi is not configured: no {} (see pi::Config)", path.display()),
        ));
    }
    let config: Config = paths::read_json(&path)
        .map_err(|e| Error::new(1, format!("pi: invalid {}: {e}", path.display())))?;
    for (field, value) in [
        ("provider", &config.provider),
        ("model", &config.model),
        ("secret", &config.secret),
        ("cost_cache", &config.cost_cache),
    ] {
        if value.trim().is_empty() {
            return Err(Error::new(1, format!("pi: {} has no {field}", path.display())));
        }
    }
    Ok(config)
}

/// The model pi runs: the configured one, else the bare model name.
pub fn model() -> String {
    config().map_or_else(|_| DEFAULT_MODEL.into(), |c| c.model)
}

const TAIL: &str = r#"

End your reply with ONE JSON object of this shape:
{"status": "done"|"partial"|"blocked"|"needs_decision", "notes": "...", "questions": [...]}
notes is what you did, or the whole answer the Goal asks for with file:line for every number;
the lead reads nothing else. Put any decisions needed from the lead in questions.
"#;

fn user_home() -> PathBuf {
    crate::usage::user_home()
}

/// The data-safety guard: refuses any path naming qmri or FlowQmap, or containing a fragment
/// listed in `<baton home>/pi-deny` (one per line, `#` starts a comment).
pub fn guard(paths: &[&Path]) -> Result<(), String> {
    let list = paths::home().map_err(|e| e.to_string())?.join("pi-deny");
    let denied = match fs::read_to_string(&list) {
        Ok(text) => text.to_lowercase(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("pi refuses every path: cannot read {}: {e}", list.display())),
    };
    let denied: Vec<&str> = denied
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim().trim_end_matches('/'))
        .filter(|fragment| !fragment.is_empty())
        .collect();
    for path in paths {
        // Check both the path as given and where it resolves, so a symlink cannot hide either.
        let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        for p in [path.to_path_buf(), real] {
            let lower = p.to_string_lossy().to_lowercase();
            if lower.contains("qmri") || lower.contains("flowqmap") {
                return Err(format!(
                    "pi refuses {}: qmri/FlowQmap code never goes to the research credit relay",
                    path.display()
                ));
            }
            if denied.iter().any(|fragment| lower.contains(fragment)) {
                return Err(format!(
                    "pi refuses {}: its path is listed in {}",
                    path.display(),
                    list.display()
                ));
            }
        }
    }
    Ok(())
}

/// Whether pi may take work in the current directory's repository.
pub fn here() -> bool {
    crate::git::root().is_ok_and(|root| guard(&[&root]).is_ok())
}

/// The model pi takes: empty means the configured model; anything else passes through.
pub fn slug(model: &str) -> String {
    if model.is_empty() {
        self::model()
    } else {
        model.into()
    }
}

/// A binary from BATON_<NAME>, else ~/.local/bin/<name> when present, else PATH.
fn binary(name: &str) -> std::ffi::OsString {
    if let Some(v) = std::env::var_os(format!("BATON_{}", name.to_uppercase())) {
        return v;
    }
    let local = user_home().join(".local/bin").join(name);
    if local.exists() {
        local.into_os_string()
    } else {
        name.into()
    }
}

/// Insufficient balance, rate limits and quota errors mark pi exhausted.
pub fn quota_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == "402" || w == "429")
        || [
            "insufficient",
            "balance",
            "quota",
            "rate limit",
            "rate_limit",
            "too many requests",
            "payment required",
            "credit",
            "余额",
            "额度",
        ]
        .iter()
        .any(|s| lower.contains(s))
}

/// pi's config for this task: only the task's provider from ~/.pi/agent/models.json, the
/// user's settings with the task's model as the default, and the MCP servers. pi locks files
/// in its config folder, so it gets this writable copy rather than ~/.pi/agent.
fn agent_dir(dir: &Path, name: &str, model: &str) -> Res<PathBuf> {
    let src = user_home().join(".pi/agent");
    let dest = dir.join("pi-agent");
    fs::create_dir_all(&dest)?;
    let models: Value = paths::read_json(&src.join("models.json"))
        .map_err(|_| Error::new(1, "pi: cannot read ~/.pi/agent/models.json"))?;
    let provider = models["providers"][name].clone();
    if !provider.is_object() {
        return Err(Error::new(
            1,
            format!("pi: no {name} provider in ~/.pi/agent/models.json"),
        ));
    }
    let mut out = json!({"providers": {}});
    out["providers"][name] = provider;
    paths::write_json(&dest.join("models.json"), &out)?;
    let mut settings: Value =
        paths::read_json(&src.join("settings.json")).unwrap_or_else(|_| json!({}));
    if !settings.is_object() {
        settings = json!({});
    }
    let id = model.strip_prefix(&format!("{name}/")).unwrap_or(model);
    settings["defaultProvider"] = json!(name);
    settings["defaultModel"] = json!(id);
    settings["enabledModels"] = json!([model]);
    paths::write_json(&dest.join("settings.json"), &settings)?;
    if src.join("mcp.json").exists() {
        fs::copy(src.join("mcp.json"), dest.join("mcp.json"))?;
    }
    Ok(dest)
}

fn command(meta: &Meta, dir: &Path, key: &str) -> Res<Command> {
    let pi = binary("pi");
    let keyfob = binary("keyfob");
    // Test hook: integration tests use a fake worker, no namespace.
    if std::env::var("BATON_PI_NO_NS").as_deref() == Ok("1") {
        let mut c = Command::new(keyfob);
        c.args(["run", key, "--"]).arg(pi);
        return Ok(c);
    }
    static NAMESPACE: OnceLock<bool> = OnceLock::new();
    if !*NAMESPACE.get_or_init(codex::probe_private_tmp) {
        return Err(Error::new(
            1,
            "pi requires a working unshare user/mount namespace; refusing to run unsandboxed",
        ));
    }
    let home = std::env::var("HOME").map_err(|_| Error::new(1, "HOME is not set"))?;
    let mut command = Command::new("unshare");
    // cd after the mounts: a cwd taken before them would still reach the writable tree.
    command.args([
        "-rm",
        "sh",
        "-c",
        "h=$1; w=$2; m=$3; shift 3; \
         mount --bind \"$h\" \"$h\" && mount -o remount,bind,ro \"$h\" && \
         mount --bind \"$w\" \"$w\" && mount -o remount,bind,$m \"$w\" || exit 1; \
         while [ \"$1\" != -- ]; do mount --bind \"$1\" \"$1\" && mount -o remount,bind,rw \"$1\" || exit 1; shift; done; \
         shift; cd \"$w\" && exec \"$@\"",
        "sh",
        home.as_str(),
        meta.worktree.as_str(),
        if meta.mode == "read" { "ro" } else { "rw" },
    ]);
    // The task folder holds pi's config copy, its sessions and TMPDIR; ~/.npm serves npx MCP servers.
    // A folder missing now could not be created under the read-only $HOME.
    let npm = Path::new(&home).join(".npm");
    fs::create_dir_all(&npm)?;
    command.arg(dir).arg(npm);
    command.args(["--"]).arg(keyfob).args(["run", key, "--"]).arg(pi);
    Ok(command)
}

pub struct Pi;
impl Worker for Pi {
    fn turn(
        &mut self,
        dir: &Path,
        meta: &mut Meta,
        input: &str,
        resume: bool,
        progress: &mut Progress,
    ) -> Res<(codex::Outcome, Report)> {
        // The guard runs again here, whatever started the task.
        let mut checked = vec![Path::new(&meta.repo_root)];
        if meta.branch.is_empty() {
            checked.push(Path::new(&meta.worktree));
        }
        guard(&checked).map_err(Error::usage)?;
        if resume && meta.thread_id.is_none() {
            return Err(Error::usage("task has no pi session"));
        }
        let config = config()?;
        let model = slug(&meta.model);
        // "<provider>/<id>" runs on that provider when pi.json gives its secret; else the relay.
        let (provider, secret) = match model.split_once('/') {
            Some((p, _)) if config.secrets.contains_key(p) => (p.to_string(), config.secrets[p].clone()),
            _ => (config.provider.clone(), config.secret.clone()),
        };
        let agent = agent_dir(dir, &provider, &model)?;
        let tmp = dir.join("tmp");
        fs::create_dir_all(&tmp)?;
        let mut command = command(meta, dir, &secret)?;
        command
            .arg("--agent-dir")
            .arg(&agent)
            .args(["--model", &model]);
        if !meta.effort.is_empty() {
            command.args(["--thinking", &meta.effort]);
        }
        // -na: no project-local pi config from the repository. The session id is the task id, so
        // a fix round reopens the same session in the task folder.
        command
            .args(["--mode", "json", "-na", "--session-dir"])
            .arg(dir.join("pi-sessions"))
            .args(["--session-id", &meta.task]);
        codex::scrub(&mut command, &meta.task);
        command.env("BATON_WORKER", "pi");
        command.env("TMPDIR", &tmp);
        let mut child = codex::WorkerProcess(
            command
                .current_dir(&meta.worktree)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .map_err(|e| Error::new(1, format!("cannot start pi: {e}")))?,
        );
        // The prompt goes through stdin (pi prepends piped stdin to the prompt): one argv string
        // is capped at 128 KiB.
        if let Some(mut stdin) = child.stdin.take() {
            let read_only = if meta.mode == "read" {
                "\n\nYou are read-only. Inspect the files needed for this brief; never edit, create, or delete files."
            } else {
                ""
            };
            let prompt = format!("{input}{read_only}{TAIL}");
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
        let prior = progress.status.tokens.clone();
        let mut used = Tokens::default();
        let start = Instant::now();
        let mut message = String::new();
        let mut error = String::new();
        let mut failed_event = false;
        let mut exhausted = false;
        let mut timed_out = false;
        let mut disconnected = false;
        let mut exited = None;
        progress.status.phase = "working".into();
        progress.log(if resume {
            "resuming pi session"
        } else {
            "pi started"
        })?;
        loop {
            if start.elapsed().as_secs() >= meta.timeout {
                codex::kill_group(&mut child);
                timed_out = true;
                error = "worker timed out".into();
                break;
            }
            if disconnected {
                std::thread::sleep(Duration::from_millis(25));
            } else {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(Event::Out(line)) => {
                        // message_update repeats the growing message token by token; keep the log lean.
                        if !line.starts_with("{\"type\":\"message_update\"") {
                            writeln!(events, "{line}")?;
                        }
                        if let Ok(event) = serde_json::from_str::<Value>(&line) {
                            match event["type"].as_str().unwrap_or("") {
                                "session" => {
                                    if let Some(id) = event["id"].as_str().filter(|s| !s.is_empty()) {
                                        if meta.thread_id.as_deref() != Some(id) {
                                            meta.thread_id = Some(id.into());
                                            paths::write_json(&dir.join("meta.json"), meta)?;
                                        }
                                    }
                                }
                                "tool_execution_start" => {
                                    progress.status.commands += 1;
                                    let args = &event["args"];
                                    let target = args["command"]
                                        .as_str()
                                        .or(args["path"].as_str())
                                        .or(args["filePath"].as_str())
                                        .unwrap_or("");
                                    progress.status.last = codex::display_command(&format!(
                                        "{} {target}",
                                        event["toolName"].as_str().unwrap_or("tool")
                                    ));
                                    progress.log(&format!("tool: {}", progress.status.last))?;
                                }
                                "message_end" if event["message"]["role"] == "assistant" => {
                                    let m = &event["message"];
                                    let u = &m["usage"];
                                    let n = |v: &Value| v.as_u64().unwrap_or(0);
                                    used.input +=
                                        n(&u["input"]) + n(&u["cacheRead"]) + n(&u["cacheWrite"]);
                                    used.cached += n(&u["cacheRead"]);
                                    used.output += n(&u["output"]);
                                    progress.status.tokens = Tokens {
                                        premium_requests: None,
                                        input: prior.input + used.input,
                                        cached: prior.cached + used.cached,
                                        output: prior.output + used.output,
                                    };
                                    let text: String = m["content"]
                                        .as_array()
                                        .map(|items| {
                                            items
                                                .iter()
                                                .filter(|i| i["type"] == "text")
                                                .filter_map(|i| i["text"].as_str())
                                                .collect::<Vec<_>>()
                                                .join("\n")
                                        })
                                        .unwrap_or_default();
                                    if !text.trim().is_empty() {
                                        progress.status.last = crate::result::first(&text, 120);
                                        message = text.clone();
                                    }
                                    if m["stopReason"] == "error" || m["stopReason"] == "aborted" {
                                        failed_event = true;
                                        let msg = m["errorMessage"].as_str().unwrap_or("pi failed");
                                        error = codex::one_line(msg);
                                        exhausted |= quota_error(msg);
                                        progress.log(msg)?;
                                    } else if !text.trim().is_empty() {
                                        // A later reply supersedes an error pi retried past.
                                        failed_event = false;
                                        error.clear();
                                    }
                                }
                                "auto_retry_end" if event["success"] == false => {
                                    failed_event = true;
                                    let msg = event["finalError"].as_str().unwrap_or("pi failed");
                                    error = codex::one_line(msg);
                                    exhausted |= quota_error(msg);
                                    progress.log(msg)?;
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(Event::Err(line)) => {
                        // Harmless: other providers' patterns in the user's settings, a new session.
                        if line.contains("No models match pattern")
                            || line.contains("creating a new session with that id")
                        {
                            continue;
                        }
                        progress.log(&line)?;
                        if !failed_event {
                            error = crate::result::tail(&format!("{error}\n{line}"), 3000);
                        }
                    }
                    Ok(Event::ReadError(e)) => {
                        failed_event = true;
                        error = e;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => disconnected = true,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            progress.update()?;
            if exhausted {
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
        let success = !timed_out
            && !failed_event
            && !message.is_empty()
            && exited.is_some_and(|s| s.success());
        fs::write(dir.join("last.json"), &message)?;
        if !success && error.trim().is_empty() {
            error = "pi exited without a reply".into();
        }
        Ok((
            codex::Outcome {
                success,
                timed_out,
                exhausted,
                error: error.trim().into(),
            },
            copilot::report(&message, success),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_allows_any_repo_but_never_qmri() {
        let home = user_home();
        let inside = home.join("code/comps/kaggle-x");
        assert!(guard(&[&inside]).is_ok());
        assert!(guard(&[&home.join("code/poc")]).is_ok());
        assert!(guard(&[Path::new("/tmp/x")]).is_ok());
        for bad in ["qmri-net", "FlowQmap", "flowqmap_v2", "QMRI"] {
            let p = home.join("code").join(bad);
            let e = guard(&[&p]).unwrap_err();
            assert!(e.contains("qmri/FlowQmap"), "{bad}: {e}");
        }
        // Every path counts.
        assert!(guard(&[&inside, Path::new("/x/qmri")]).is_err());
    }

    #[test]
    fn quota_errors_and_model_slug() {
        for m in [
            "402 {\"msg\":\"Payment Required\"}",
            "429 Too Many Requests",
            "Insufficient balance",
            "quota exceeded",
            "账户余额不足",
        ] {
            assert!(quota_error(m), "{m}");
        }
        for m in ["401 {\"msg\":\"Invalid API Key!\"}", "connection reset", "error at line 4020"] {
            assert!(!quota_error(m), "{m}");
        }
        assert_eq!(slug(""), model());
        assert_eq!(slug("relay/step-5-mini"), "relay/step-5-mini");
    }
}
