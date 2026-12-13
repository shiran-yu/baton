use crate::{
    brief,
    codex::{self, Outcome, WorkerProcess},
    git, paths, process,
    result::{Meta, Tokens, Worker as Report},
    status::Progress,
    usage,
    worker::{self, Worker},
    Error, Res,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

enum Event {
    Out(String),
    Err(String),
    ReadError(String),
}

pub struct Agy {
    child: Option<WorkerProcess>,
    input: Option<ChildStdin>,
    events: Receiver<Event>,
    dir: PathBuf,
    timeout: u64,
    denied: Option<String>,
    counted: BTreeSet<(String, u64)>,
    usage: BTreeSet<(String, u64)>,
    tokens: Tokens,
    preamble: Option<String>,
}

// Strongest first. The Claude 4.6 models draw on the 3p-weekly bucket and leave agy on
// 2026-11-02; Gemini 3.8 Flash stays.
// pub const MODELS: [&str; 3] = ["claude-opus-4-6-thinking", "claude-sonnet-4-6", GEMINI];
// pub const GEMINI: &str = "gemini-3.8-flash";

// Model policy (user 2026-11-13, Pro plan); route.rs and main.rs read it from here.
// - Argon is the top tier (Claude's strongest): judgement work runs Argon while its own weekly
//   bucket allows, else Hydrogen.
// - Hydrogen is Sonnet's counterpart: tool work (mechanical, docs, research sweeps, D1) runs on it.
// - Every model runs at the highest effort `agy models` lists for it (Argon high, Hydrogen xhigh
//   today); Flash, at its highest, is the last fallback. The caller's --model and --effort win.
// Superseded 2026-11-18 (user): one chain for all work, strongest first: Argon (own weekly bucket),
// then Neon, then Hydrogen (both on the Gemini group's buckets), then Flash; each at its highest
// listed effort (Argon high, Neon and Hydrogen xhigh today).
// Superseded 2026-11-24 (user): Carbon first (listed since agy 1.5.16 as low, medium, high), then
// Argon, Neon, Hydrogen, Flash; each at its highest listed effort (Carbon high).
// Superseded 2026-12-01 (user; the account is Google AI Pro, which 0.1.15 misnamed Ultra): agy
// 1.5.21 lists neither Argon nor Flash (the models page: Enterprise only), so Carbon, Neon,
// Hydrogen, each at its highest listed effort.
// Superseded 2026-12-05 (user, Google AI Pro): a chain per task type (`chain`), each tier with
// its own effort, and quota balancing between agy's two groups (Gemini; Claude and GPT, `3p`):
// the first listed, allowed tier whose buckets all have >= 25 % left wins, else the first listed
// and allowed one. Measured since 2026-12-01: every agy task ran Carbon high, Gemini weekly at
// ~0.6 % while the 3p group sat unused at 75 %; Carbon is strong at review, weaker at coding.
pub const CARBON: &str = "gemini-4-carbon";
pub const ARGON: &str = "gemini-4-argon";
pub const NEON: &str = "gemini-4-neon";
pub const HYDROGEN: &str = "gemini-4-hydrogen";
// agy's Claude 5.5 models, on the 3p buckets (Claude and GPT models).
pub const OPUS: &str = "claude-opus-5-5";
#[allow(dead_code)] // kept from the 2026-12-05 policy
pub const SONNET: &str = "claude-sonnet-5-5";
#[cfg(test)] // Enterprise-only since 2026-12-01: only the tests' older lists name it
pub const FLASH: &str = "gemini-3.8-flash";
// Strongest first: a model agy does not list falls back to the next one it does.
// pub const MODELS: [&str; 3] = [ARGON, HYDROGEN, FLASH];
// pub const MODELS: [&str; 4] = [ARGON, NEON, HYDROGEN, FLASH];
pub const MODELS: [&str; 3] = [CARBON, NEON, HYDROGEN];
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// A bucket below this remaining fraction (weekly or 5 h) yields to a later tier whose buckets
/// are above it. 0 since 2026-12-12 (user): the first tier keeps the work until it is spent.
// pub const BALANCE: f64 = 0.25; // 2026-12-05: the Gemini group and the 3p group share the work
pub const BALANCE: f64 = 0.0;

// Tool-like work went to Hydrogen until 2026-11-18; a review is always judgement.
// pub fn tool_work(task_type: &str, difficulty: u8) -> bool {
//     task_type != "review"
//         && (["mechanical", "docs", "research"].contains(&task_type) || difficulty <= 1)
// }

/// One entry of a task's chain: a model and its effort (None: the highest `agy models` lists).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tier {
    pub model: &'static str,
    pub effort: Option<&'static str>,
}

const fn tier(model: &'static str, effort: Option<&'static str>) -> Tier {
    Tier { model, effort }
}

/// The policy's chain for a task type, preferred first (user 2026-12-12): every task runs
/// Gemini 4 Neon at xhigh until its buckets run out, then Claude Opus 5.5 at its highest listed
/// effort. No balancing between the groups (`BALANCE` is 0): Opus takes over only when Neon's
/// quota is spent.
// Until 2026-12-12 a chain per task type (user 2026-12-05): code writing Opus first, review
// Carbon first, research at medium, docs/mechanical/test on Hydrogen low.
// pub fn chain(task_type: &str) -> Vec<Tier> {
//     match task_type {
//         "review" => vec![tier(CARBON, Some("high")), tier(NEON, Some("high")), tier(OPUS, None), tier(HYDROGEN, Some("high"))],
//         "research" => vec![tier(CARBON, Some("medium")), tier(NEON, Some("medium")), tier(OPUS, Some("medium")), tier(HYDROGEN, Some("medium"))],
//         "docs" | "mechanical" | "test" => vec![tier(HYDROGEN, Some("low")), tier(NEON, Some("low")), tier(SONNET, Some("low"))],
//         _ => vec![tier(OPUS, None), tier(NEON, Some("high")), tier(CARBON, Some("high")), tier(HYDROGEN, Some("high"))],
//     }
// }
pub fn chain(_task_type: &str) -> Vec<Tier> {
    vec![tier(NEON, Some("xhigh")), tier(OPUS, None)]
}

/// The policy's models for a task, preferred first (route.rs gates each by its buckets).
// Until 2026-12-05 one chain for every task (2026-11-18):
// pub fn tiers(_task_type: &str, _difficulty: u8) -> Vec<&'static str> {
//     // vec![ARGON, NEON, HYDROGEN]
//     vec![CARBON, NEON, HYDROGEN]
// }
pub fn tiers(task_type: &str, _difficulty: u8) -> Vec<&'static str> {
    chain(task_type).iter().map(|t| t.model).collect()
}

/// The chain with quota balancing applied: the first tier that `allowed` and `balanced` both
/// pass moves to the front (pass 1); otherwise the chain is unchanged (pass 2 is then simply the
/// first allowed one). route.rs and `first` share it.
pub fn balanced(
    chain: &[Tier],
    allowed: impl Fn(&str) -> bool,
    balanced: impl Fn(&str) -> bool,
) -> Vec<Tier> {
    let mut order = chain.to_vec();
    if let Some(i) = order.iter().position(|t| allowed(t.model) && balanced(t.model)) {
        let t = order.remove(i);
        order.insert(0, t);
    }
    order
}

/// Whether a `/usage` bucket meters a model. On Pro, Argon has its own weekly bucket; the other
/// Gemini models share the Gemini group's 5 h and weekly buckets; Claude and GPT the 3p group's.
/// `argon_bucket`: the account's /usage lists an Argon bucket. Without one (2026-11-24: Argon is in
/// the Gemini group) Argon is metered like the other Gemini models.
// pub fn meters(model: &str, bucket: &str) -> bool {
pub fn meters(model: &str, bucket: &str, argon_bucket: bool) -> bool {
    let argon = bucket.starts_with("gemini-argon");
    // if model.starts_with(ARGON) {
    if model.starts_with(ARGON) && argon_bucket {
        argon
    } else if model.starts_with("claude-") || model.starts_with("gpt-") {
        bucket.starts_with("3p-")
    } else {
        bucket.starts_with("gemini-") && !argon
    }
}

// `agy models`, one slug per line.
fn offered() -> Vec<String> {
    process::capture(
        Command::new(process::executable("agy")).arg("models"),
        Duration::from_secs(30),
    )
    .map(|out| {
        out.lines()
            .filter_map(|line| line.split('\t').next())
            .map(String::from)
            .collect()
    })
    .unwrap_or_default()
}

/// The model and effort of a run, checked against `agy models` (free, about 3 s).
pub fn choose(model: &str, effort: Option<String>) -> (String, Option<String>) {
    // let listed: Vec<String> = process::capture(
    //     Command::new(process::executable("agy")).arg("models"),
    //     Duration::from_secs(30),
    // )
    // .map(|out| {
    //     out.lines()
    //         .filter_map(|line| line.split('\t').next())
    //         .map(String::from)
    //         .collect()
    // })
    // .unwrap_or_default();
    pick(model, effort, &offered())
}

/// The chain's first tier that agy lists, `allowed` (the quota) passes and `balanced` (25 % left
/// in every bucket metering it) passes; else the first listed and allowed; else the chain's last
/// (agy then refuses it with its own quota message). The tier's effort if agy lists it for the
/// model, else the highest listed.
pub fn policy(
    chain: &[Tier],
    allowed: impl Fn(&str) -> bool,
    balanced: impl Fn(&str) -> bool,
) -> (String, Option<String>) {
    first(chain, allowed, balanced, &offered())
}

// An empty list (agy models failed) leaves only the quota to decide, and agy picks the effort.
fn first(
    chain: &[Tier],
    allowed: impl Fn(&str) -> bool,
    balanced: impl Fn(&str) -> bool,
    listed: &[String],
) -> (String, Option<String>) {
    let offered = |model: &str| {
        listed.is_empty() || listed.iter().any(|s| s == model) || !efforts(listed, model).is_empty()
    };
    let last = chain.last().copied().unwrap_or(tier(HYDROGEN, None));
    let tier = self::balanced(chain, |m| offered(m) && allowed(m), balanced)
        .into_iter()
        .find(|t| offered(t.model) && allowed(t.model))
        .unwrap_or(last);
    let (model, highest) = pick(tier.model, None, listed);
    // Never pass an effort agy does not list for the model.
    let effort = match tier.effort {
        Some(e) if efforts(listed, &model).contains(&e) => Some(e.to_string()),
        _ => highest,
    };
    (model, effort)
}

// A model from MODELS falls back to the next one agy lists; any other model is kept. The effort
// is the given one, else the highest listed as `<model>-<effort>`; a model listed only bare takes
// none (agy refuses --effort for it). An empty list changes nothing.
fn pick(model: &str, effort: Option<String>, listed: &[String]) -> (String, Option<String>) {
    let bare = |m: &str| listed.iter().any(|s| s == m);
    let model = MODELS
        .iter()
        .position(|m| *m == model)
        .and_then(|i| {
            MODELS[i..]
                .iter()
                .find(|m| bare(m) || !efforts(listed, m).is_empty())
        })
        .copied()
        .unwrap_or(model);
    let levels = efforts(listed, model);
    let effort = if levels.is_empty() && bare(model) {
        None
    } else {
        effort.or_else(|| {
            EFFORTS
                .iter()
                .rev()
                .find(|e| levels.contains(e))
                .map(|e| e.to_string())
        })
    };
    (model.into(), effort)
}

fn efforts<'a>(listed: &'a [String], model: &str) -> Vec<&'a str> {
    listed
        .iter()
        .filter_map(|s| s.strip_prefix(model)?.strip_prefix('-'))
        .filter(|e| EFFORTS.contains(e))
        .collect()
}

const LISTED: usize = 200;
// Directory entries the ## Files walk may visit outside git.
#[cfg(not(test))]
const WALK: usize = 50_000;
#[cfg(test)]
const WALK: usize = 300;

// agy is never told its workspace otherwise and resolves relative brief paths by searching from /.
fn preamble(meta: &Meta, files: &[String]) -> String {
    let root = Path::new(&meta.worktree);
    // let mut text = format!(
    //     "Workspace root: {root}\nEvery path in this brief is relative to {root}. Never list, search or read anything outside it.\n",
    //     root = meta.worktree
    // );
    // Skills live in the installed plugins; without the exception a literal model (Hydrogen
    // medium, 2026-11-13) refused to open them.
    let mut text = format!(
        "Workspace root: {root}\nEvery path in this brief is relative to {root}. Never list, search or read anything outside it, except a skill's SKILL.md and the files it links to under {plugins}.\n",
        root = meta.worktree,
        plugins = usage::user_home().join(".gemini/config/plugins").display()
    );
    // The custom agents' instructions, now that workers run agy's default agent.
    text.push_str(if meta.mode == "read" {
        "Read only: never create or edit files and never run commands. Call finish with the result object.\n"
    } else {
        "Stay inside the files listed in the brief. Never run commands; baton runs the acceptance commands. Call finish with the result object.\n"
    });
    // Read agents have no listing or file search tools, so name the files explicitly.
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

// Expand the brief's ## Files globs to root-relative paths: git's file list, else a bounded walk.
fn listed(root: &Path, files: &[String]) -> (Vec<String>, bool) {
    let patterns: Vec<String> = files
        .iter()
        .filter_map(|line| {
            // A Files line may carry a note after the path.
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
                // Start at each pattern's leading literal directory, not at the root.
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
                    // A start through a symlink or .. would leave the root.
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

// Whether a file under dir can match pattern; a matched directory covers everything under it.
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

// Returns false when the entry budget ran out.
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
        // file_type does not follow symlinks, so the walk never leaves the root.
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

// agy bills custom agents (`--agent`, `.agents/agents/*`, `~/.gemini/config/agents/*`) at 4x the
// default agent since 1.5.17 (google-antigravity/antigravity-cli#1890), so workers run the default
// agent. Its tools are cut down by a PreToolUse hook that allows only these names; the hook sees
// agy's canonical names (read_file, write_file, edit_file), the older names are kept for safety.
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
// Backstop if a hook is skipped: no shell, MCP or web, whatever the user's agy settings allow.
const DENY: &str = r#"{"permissions":{"deny":["command(*)","mcp(*)","read_url(*)","execute_url(*)","download_url(*)"]}}"#;
pub const GATE_ENV: &str = "BATON_AGY_TOOLS";

fn tools(meta: &Meta) -> &'static [&'static str] {
    if meta.mode == "edit" {
        EDIT_TOOLS
    } else {
        READ_TOOLS
    }
}

// The hook lives in agy's global hooks file, so it covers read runs in the user's own folder and
// worktrees outside trusted workspaces. Without BATON_AGY_TOOLS (the user's own sessions) it
// allows at once and never starts baton.
fn gate_command(baton: &Path) -> String {
    let quoted = baton.display().to_string().replace('\'', "'\\''");
    format!("[ -z \"${GATE_ENV}\" ] && echo '{{\"decision\":\"allow\"}}' || '{quoted}' agy-gate")
}

fn drain_command(baton: &Path) -> String {
    let quoted = baton.display().to_string().replace('\'', "'\\''");
    format!("'{quoted}' agy-post-drain")
}

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "m68k"
    )
))]
const O_NOFOLLOW: i32 = 0o100000;
#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "m68k"
    ))
))]
const O_NOFOLLOW: i32 = 0o400000;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const O_NOFOLLOW: i32 = 0x100;
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
const O_NOFOLLOW: i32 = 0;

fn post_feedback_fallback_dir() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(runtime).join("baton-post-feedback");
    }
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(cache).join("baton").join("post-feedback");
    }
    let home = usage::user_home();
    if !home.as_os_str().is_empty() {
        return home.join(".cache").join("baton").join("post-feedback");
    }
    std::env::temp_dir().join(format!("baton-post-feedback-{}", std::process::id()))
}

#[cfg(unix)]
fn ensure_private_dir(dir: &Path, enforce_0700: bool) -> Res<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(Error::new(
                    1,
                    format!(
                        "refusing to use non-directory or symlink path {}",
                        dir.display()
                    ),
                ));
            }
            if enforce_0700 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            if enforce_0700 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_dir(dir: &Path, _enforce_0700: bool) -> Res<()> {
    fs::create_dir_all(dir)?;
    Ok(())
}

#[cfg(unix)]
fn open_append_nofollow(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true).mode(0o600);
    if O_NOFOLLOW != 0 {
        opts.custom_flags(O_NOFOLLOW);
    }
    opts.open(path)
}

#[cfg(not(unix))]
fn open_append_nofollow(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(unix)]
fn read_nofollow(path: &Path) -> std::io::Result<String> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = OpenOptions::new();
    opts.read(true);
    if O_NOFOLLOW != 0 {
        opts.custom_flags(O_NOFOLLOW);
    }
    let mut file = opts.open(path)?;
    let mut buf = String::new();
    file.read_to_string(&mut buf)?;
    Ok(buf)
}

#[cfg(not(unix))]
fn read_nofollow(path: &Path) -> std::io::Result<String> {
    fs::read_to_string(path)
}

/// Queue file for AGY PostToolUse hook feedback, drained on PostInvocation.
pub fn post_feedback_path(raw_input: &Value) -> PathBuf {
    let conv: String = raw_input["conversationId"]
        .as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let conv = if conv.is_empty() {
        "default".to_string()
    } else {
        conv
    };
    if let Some(artifact_dir) = raw_input["artifactDirectoryPath"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        Path::new(artifact_dir)
            .join("scratch")
            .join(format!(".baton_post_feedback_{conv}.jsonl"))
    } else {
        post_feedback_fallback_dir().join(format!("{conv}.jsonl"))
    }
}

/// Append one PostToolUse feedback line for later PostInvocation delivery.
pub fn queue_post_feedback(raw_input: &Value, feedback: &str) -> Res<()> {
    let path = post_feedback_path(raw_input);
    let is_fallback = raw_input["artifactDirectoryPath"]
        .as_str()
        .is_none_or(str::is_empty);
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent, is_fallback)?;
    }
    let mut file = open_append_nofollow(&path)?;
    writeln!(file, "{}", serde_json::to_string(&json!({"feedback": feedback}))?)?;
    Ok(())
}

/// `baton agy-post-drain`: global PostInvocation hook draining queued PostToolUse feedback.
pub fn post_drain() -> Res<i32> {
    let mut text = String::new();
    let raw_input = match std::io::stdin()
        .read_to_string(&mut text)
        .ok()
        .and_then(|_| serde_json::from_str::<Value>(&text).ok())
    {
        Some(v) if v.is_object() => v,
        _ => {
            println!("{{}}");
            return Ok(0);
        }
    };
    let path = post_feedback_path(&raw_input);
    if let Some(parent) = path.parent() {
        if !fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_dir()) {
            println!("{{}}");
            return Ok(0);
        }
    }
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
        println!("{{}}");
        return Ok(0);
    }
    let draining = path.with_extension(format!("draining.{}", std::process::id()));
    if fs::rename(&path, &draining).is_err() {
        println!("{{}}");
        return Ok(0);
    }
    let content = read_nofollow(&draining).unwrap_or_default();
    let _ = fs::remove_file(&draining);
    let mut messages = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if let Some(msg) = val["feedback"].as_str().filter(|s| !s.is_empty()) {
                messages.push(msg.to_string());
            }
        }
    }
    if messages.is_empty() {
        println!("{{}}");
    } else {
        let combined = messages.join("\n\n");
        println!(
            "{}",
            json!({"injectSteps": [{"systemMessage": {"systemMessage": combined}}]})
        );
    }
    Ok(0)
}

pub fn install_global_hooks() -> Res<()> {
    let home = usage::user_home();
    if home.as_os_str().is_empty() {
        return Err(Error::usage("HOME must be set for agy runs"));
    }
    let path = home.join(".gemini/config/hooks.json");
    let mut hooks = match fs::read_to_string(&path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str::<Value>(&text)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| Error::new(1, format!("{} is not a JSON object; baton will not overwrite it", path.display())))?,
        _ => json!({}),
    };
    let baton = std::env::current_exe()?;
    let gate_entry = json!({
        "PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": gate_command(&baton), "timeout": 10}]}]
    });
    let drain_entry = json!({
        "PostInvocation": [{"type": "command", "command": drain_command(&baton), "timeout": 5}]
    });
    if hooks["baton-gate"] == gate_entry && hooks["baton-post-feedback"] == drain_entry {
        return Ok(());
    }
    hooks["baton-gate"] = gate_entry;
    hooks["baton-post-feedback"] = drain_entry;
    fs::create_dir_all(path.parent().unwrap())?;
    // Rename so a concurrent agy never reads a half-written file.
    let temp = path.with_file_name(format!(".hooks.json.baton.{}.tmp", std::process::id()));
    fs::write(&temp, serde_json::to_string_pretty(&hooks)?)?;
    fs::rename(&temp, &path)?;
    Ok(())
}

/// `baton agy-gate`: agy's PreToolUse hook for worker runs. Fails closed.
pub fn gate() -> Res<i32> {
    let allowed = std::env::var(GATE_ENV).unwrap_or_default();
    let mut text = String::new();
    let name = std::io::stdin()
        .read_to_string(&mut text)
        .ok()
        .and_then(|_| serde_json::from_str::<Value>(&text).ok())
        .and_then(|input| input["toolCall"]["name"].as_str().map(String::from));
    let decision = match name {
        _ if allowed.is_empty() => json!({"decision": "allow"}),
        Some(name) if allowed.split(',').any(|tool| tool == name) => json!({"decision": "allow"}),
        Some(name) => json!({"decision": "deny", "reason": format!("baton: {name} is not available in this run; use only {allowed}")}),
        None => json!({"decision": "deny", "reason": "baton: unreadable tool call"}),
    };
    println!("{decision}");
    Ok(0)
}

impl Agy {
    pub fn new(dir: &Path, meta: &Meta, files: &[String]) -> Res<Self> {
        install_global_hooks()?;
        fs::write(dir.join("schema.json"), codex::SCHEMA)?;
        let binary = std::env::var_os("BATON_AGY").unwrap_or_else(|| "agy".into());
        let binary =
            if Path::new(&binary).is_relative() && Path::new(&binary).components().count() > 1 {
                std::env::current_dir()?.join(binary).into_os_string()
            } else {
                binary
            };
        let mut command = Command::new(binary);
        command.args([
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--settings",
            DENY,
            "--model",
            &meta.model,
        ]);
        if !meta.effort.is_empty() {
            command.args(["--effort", &meta.effort]);
        }
        command
            .args(["--mode", "accept-edits", "--json-schema"])
            .arg(dir.join("schema.json"))
            .arg("--print-timeout")
            .arg(format!("{}s", meta.timeout));
        // Reads under the root are then auto-allowed even when it is not a trusted workspace.
        if meta.mode == "read" {
            command.arg("--add-dir").arg(&meta.worktree);
        }
        codex::scrub(&mut command, &meta.task);
        command.env("BATON_WORKER", "agy");
        command.env(GATE_ENV, tools(meta).join(","));
        if let Some(value) = std::env::var_os("XDG_CONFIG_HOME") {
            command.env("XDG_CONFIG_HOME", value);
        }
        let mut child = WorkerProcess(
            command
                .current_dir(&meta.worktree)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .map_err(|e| Error::new(1, format!("cannot start agy: {e}")))?,
        );
        let input = child.stdin.take();
        let (tx, events) = mpsc::channel();
        fn reader(stream: impl Read + Send + 'static, tx: mpsc::Sender<Event>, stderr: bool) {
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
        if let Some(out) = child.stdout.take() {
            reader(out, tx.clone(), false);
        }
        if let Some(err) = child.stderr.take() {
            reader(err, tx.clone(), true);
        }
        drop(tx);
        Ok(Self {
            child: Some(child),
            input,
            events,
            dir: dir.into(),
            timeout: meta.timeout,
            denied: None,
            counted: BTreeSet::new(),
            usage: BTreeSet::new(),
            tokens: Tokens::default(),
            preamble: Some(preamble(meta, files)),
        })
    }

    fn event(
        &mut self,
        event: Event,
        meta: Option<&mut Meta>,
        progress: &mut Progress,
    ) -> Res<Option<(Outcome, Report)>> {
        let line = match event {
            Event::Err(line) => {
                progress.log(&line)?;
                if codex::quota_error("agy", &line) {
                    return Ok(Some(exhausted(&line)));
                }
                if line.contains("jetski: no output produced") {
                    self.denied = Some(line);
                }
                return Ok(None);
            }
            Event::ReadError(e) => return Err(Error::new(1, e)),
            Event::Out(line) => line,
        };
        writeln!(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.dir.join("events.jsonl"))?,
            "{line}"
        )?;
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            if codex::quota_error("agy", &line) {
                return Ok(Some(exhausted(&line)));
            }
            return Ok(None);
        };
        let kind = event["event"]
            .as_str()
            .or(event["type"].as_str())
            .unwrap_or("");
        if ["error", "AGY_ERROR", "result"].contains(&kind) || event.get("error").is_some() {
            if let Some(message) = quota_message(&event) {
                return Ok(Some(exhausted(message)));
            }
        }
        match event["event"].as_str().unwrap_or("") {
            "init" => {
                if let (Some(meta), Some(id)) = (meta, event["conversation_id"].as_str()) {
                    meta.thread_id = Some(id.into());
                    paths::write_json(&self.dir.join("meta.json"), meta)?;
                }
            }
            "step_update" => {
                let step = &event["step_update"];
                let key = (
                    step["conversation_id"].as_str().unwrap_or("").to_string(),
                    step["step_index"].as_u64().unwrap_or(0),
                );
                if step["step_type"] == "tool" {
                    if self.counted.insert(key.clone()) {
                        progress.status.commands += 1;
                    }
                    progress.status.last = step["tool_name"]
                        .as_str()
                        .or(step["tool_info"]["name"].as_str())
                        .unwrap_or("tool")
                        .into();
                }
                if step["state"] == "ERROR" {
                    if let Some(message) = step["tool_info"]["error"]["message"].as_str() {
                        if message.to_lowercase().contains("permission check failed") {
                            self.denied = Some(message.into());
                        }
                    }
                }
                if step["usage"].is_object() && self.usage.insert(key) {
                    let tokens = tokens(&step["usage"]);
                    self.tokens.input += tokens.input;
                    self.tokens.cached += tokens.cached;
                    self.tokens.output += tokens.output;
                    progress.status.tokens = self.tokens.clone();
                }
            }
            "result" => {
                let result = &event["result"];
                // Result usage is cumulative for the session; never add it to step usage.
                if result["usage"].is_object() {
                    self.tokens = tokens(&result["usage"]);
                }
                progress.status.tokens = self.tokens.clone();
                if result["denied_actions"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty())
                {
                    self.denied = Some(format!("denied_actions: {}", result["denied_actions"]));
                }
                let timed_out = result["status"].as_str().is_some_and(|s| {
                    s.to_uppercase().contains("TIMEOUT") || s.to_uppercase().contains("TIMED_OUT")
                });
                let success = result["status"] == "SUCCESS";
                let error = if timed_out {
                    "worker timed out".into()
                } else if !success {
                    result["error"]["message"]
                        .as_str()
                        .unwrap_or("agy turn failed")
                        .to_string()
                } else {
                    String::new()
                };
                let report = if let Some(message) = &self.denied {
                    Report {
                        status: "blocked".into(),
                        notes: message.clone(),
                        questions: Vec::new(),
                    }
                } else if !result["structured_output"].is_object() {
                    worker::failed("no structured_output")
                } else {
                    worker::parse_report(&result["structured_output"].to_string())
                };
                fs::write(
                    self.dir.join("last.json"),
                    result["structured_output"].to_string(),
                )?;
                return Ok(Some((
                    Outcome {
                        success,
                        timed_out,
                        exhausted: false,
                        error,
                    },
                    report,
                )));
            }
            _ => {}
        }
        Ok(None)
    }

    fn terminate(&mut self, progress: &mut Progress) -> Res<()> {
        self.input.take();
        if let Some(child) = self.child.as_mut() {
            let _ = Command::new("/bin/kill")
                .args(["-TERM", "--", &format!("-{}", child.id())])
                .status();
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            match self.events.recv_timeout(Duration::from_millis(50)) {
                Ok(event) => {
                    self.event(event, None, progress)?;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            progress.update()?;
            // Wait the grace period even if the group leader exits: descendants may ignore TERM.
        }
        if let Some(child) = self.child.as_mut() {
            codex::kill_group(child);
        }
        self.child.take();
        Ok(())
    }
}

impl Worker for Agy {
    fn turn(
        &mut self,
        _dir: &Path,
        meta: &mut Meta,
        input: &str,
        _resume: bool,
        progress: &mut Progress,
    ) -> Res<(Outcome, Report)> {
        progress.status.phase = "working".into();
        progress.log("worker turn started")?;
        let mut stdin = self
            .input
            .take()
            .ok_or_else(|| Error::new(1, "agy session closed"))?;
        let input = format!("{}{input}", self.preamble.take().unwrap_or_default());
        let line = json!({"event":"user", "message":{"content":input}}).to_string();
        // A worker that stops reading must not block the supervisor's timeout loop.
        let (written, writing) = mpsc::channel();
        std::thread::spawn(move || {
            let outcome = writeln!(stdin, "{line}")
                .and_then(|_| stdin.flush())
                .map(|()| stdin);
            let _ = written.send(outcome);
        });
        let mut result = None;
        let start = Instant::now();
        loop {
            if self.input.is_none() {
                match writing.try_recv() {
                    Ok(stdin) => self.input = Some(stdin?),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        return Err(Error::new(1, "agy input writer stopped"))
                    }
                }
            }
            if self.input.is_some() {
                if let Some(result) = result.take() {
                    return Ok(result);
                }
            }
            if start.elapsed() >= Duration::from_secs(meta.timeout) {
                self.terminate(progress)?;
                return Ok((
                    Outcome {
                        timed_out: true,
                        exhausted: false,
                        success: false,
                        error: "worker timed out".into(),
                    },
                    worker::failed("worker timed out"),
                ));
            }
            match self.events.recv_timeout(Duration::from_millis(50)) {
                Ok(event) => {
                    if let Some(turn) = self.event(event, Some(meta), progress)? {
                        if turn.0.exhausted {
                            self.input.take();
                            self.child.take();
                            return Ok(turn);
                        }
                        if turn.0.timed_out {
                            self.terminate(progress)?;
                            return Ok(turn);
                        }
                        result = Some(turn);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if result.is_none() {
                        return Err(Error::new(1, "agy exited without a result"));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            progress.update()?;
        }
    }

    fn finish(&mut self, progress: &mut Progress) -> Res<Option<String>> {
        self.input.take();
        let start = Instant::now();
        let mut disconnected = false;
        while self.child.is_some() {
            match self.events.recv_timeout(Duration::from_millis(50)) {
                Ok(event) => {
                    if let Some((outcome, _)) = self.event(event, None, progress)? {
                        if outcome.exhausted {
                            self.child.take();
                            return Err(Error::new(4, outcome.error));
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    disconnected = true;
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            progress.update()?;
            if let Some(status) = self.child.as_mut().unwrap().try_wait()? {
                if disconnected {
                    self.child.take();
                    if !status.success() && self.denied.is_none() {
                        return Err(Error::new(1, "agy process failed"));
                    }
                }
            }
            if start.elapsed() >= Duration::from_secs(self.timeout) {
                self.terminate(progress)?;
                return Err(Error::new(5, "worker timed out closing agy session"));
            }
        }
        Ok(self.denied.clone())
    }
}

fn tokens(usage: &Value) -> Tokens {
    let input = usage["input_tokens"].as_u64().unwrap_or(0);
    // agy 1.5.7 counts thinking inside output_tokens (total = input + output, 2026-11-13), so
    // output + thinking counted it twice; total - input holds under either convention.
    let output = match usage["total_tokens"].as_u64() {
        Some(total) if total >= input => total - input,
        _ => {
            usage["output_tokens"].as_u64().unwrap_or(0)
                + usage["thinking_tokens"].as_u64().unwrap_or(0)
        }
    };
    Tokens {
        premium_requests: None,
        // input: usage["input_tokens"].as_u64().unwrap_or(0),
        input,
        cached: usage["cache_read_tokens"].as_u64().unwrap_or(0),
        // output: usage["output_tokens"].as_u64().unwrap_or(0)
        //     + usage["thinking_tokens"].as_u64().unwrap_or(0),
        output,
    }
}

fn quota_message(value: &Value) -> Option<&str> {
    match value {
        Value::String(message) if codex::quota_error("agy", message) => Some(message),
        Value::Object(fields) => {
            let matched = fields.values().find_map(quota_message)?;
            Some(
                fields
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or(matched),
            )
        }
        Value::Array(values) => values.iter().find_map(quota_message),
        _ => None,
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

#[cfg(test)]
mod tests {
    use super::*;
    // Until 2026-11-13 the list was Claude Opus 4.6, Claude Sonnet 4.6, Gemini 3.8 Flash:
    // #[test]
    // fn strongest_listed_model_and_its_highest_effort() {
    //     let list = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
    //     // `agy models` on 2026-10-29.
    //     let today = list("gemini-3.8-flash-high gemini-3.8-flash-medium gemini-3.8-flash-low claude-sonnet-4-6 claude-opus-4-6-thinking gpt-oss-120b-medium");
    //     let after = list("gemini-3.8-flash-high gemini-3.8-flash-medium gemini-3.8-flash-low");
    //     let opus = MODELS[0].to_string();
    //     let gemini = (GEMINI.to_string(), Some("high".to_string()));
    //     assert_eq!(pick(MODELS[0], None, &today), (opus.clone(), None));
    //     // agy refuses --effort for a model listed bare.
    //     assert_eq!(pick(MODELS[0], Some("low".into()), &today), (opus, None));
    //     assert_eq!(pick(MODELS[0], None, &after), gemini);
    //     assert_eq!(pick(GEMINI, None, &today), gemini);
    //     assert_eq!(
    //         pick(GEMINI, Some("low".into()), &after),
    //         (GEMINI.into(), Some("low".into()))
    //     );
    //     // A model outside baton's list is kept; an empty list changes nothing.
    //     assert_eq!(pick("custom", None, &today), ("custom".into(), None));
    //     assert_eq!(pick(MODELS[0], None, &[]), (MODELS[0].into(), None));
    // }

    fn list(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }
    // `agy models` on 2026-11-13 (Pro plan).
    const PRO: &str = "gemini-4-argon-medium gemini-4-argon-high gemini-4-argon-low gemini-4-hydrogen-high gemini-4-hydrogen-xhigh gemini-4-hydrogen-medium gemini-4-hydrogen-low gemini-pro-orchestrator-g1-pro gemini-3.8-flash-high gemini-3.8-flash-medium gemini-3.8-flash-low claude-opus-5-5-low claude-opus-5-5-medium claude-opus-5-5-high claude-sonnet-5-5-low claude-sonnet-5-5-medium claude-sonnet-5-5-high gpt-oss-120b-medium";
    // `agy models` on 2026-11-18 (Pro plan): Neon added.
    const PRO_NEON: &str = "gemini-4-neon-high gemini-4-neon-xhigh gemini-4-neon-medium gemini-4-neon-low gemini-4-argon-medium gemini-4-argon-high gemini-4-argon-low gemini-4-hydrogen-high gemini-4-hydrogen-xhigh gemini-4-hydrogen-medium gemini-4-hydrogen-low gemini-pro-orchestrator-neon gemini-pro-orchestrator-g1-pro gemini-3.8-flash-high gemini-3.8-flash-medium gemini-3.8-flash-low claude-opus-5-5-low claude-opus-5-5-medium claude-opus-5-5-high claude-sonnet-5-5-low claude-sonnet-5-5-medium claude-sonnet-5-5-high gpt-oss-120b-medium";
    // `agy models` on 2026-11-24 (agy 1.5.16): Carbon added, its highest effort high.
    const PRO_CARBON: &str = "gemini-4-neon-high gemini-4-neon-xhigh gemini-4-neon-medium gemini-4-neon-low gemini-4-carbon-medium gemini-4-carbon-high gemini-4-carbon-low gemini-4-argon-medium gemini-4-argon-high gemini-4-argon-low gemini-4-hydrogen-high gemini-4-hydrogen-xhigh gemini-4-hydrogen-medium gemini-4-hydrogen-low gemini-pro-orchestrator-neon gemini-pro-orchestrator gemini-pro-orchestrator-argon gemini-3.8-flash-high gemini-3.8-flash-medium gemini-3.8-flash-low claude-opus-5-5-low claude-opus-5-5-medium claude-opus-5-5-high claude-sonnet-5-5-low claude-sonnet-5-5-medium claude-sonnet-5-5-high gpt-oss-120b-medium";
    // `agy models` on 2026-12-01 (agy 1.5.21, Google AI Pro; 0.1.15 called it Ultra): no Argon, no
    // Flash, no GPT-OSS. Unchanged on 2026-12-05.
    const PRO_1521: &str = "gemini-4-neon-high gemini-4-neon-xhigh gemini-4-neon-medium gemini-4-neon-low gemini-4-carbon-medium gemini-4-carbon-high gemini-4-carbon-low gemini-4-hydrogen-high gemini-4-hydrogen-xhigh gemini-4-hydrogen-medium gemini-4-hydrogen-low gemini-pro-orchestrator-neon gemini-pro-orchestrator gemini-pro-orchestrator-argon claude-opus-5-5-low claude-opus-5-5-medium claude-opus-5-5-high claude-sonnet-5-5-low claude-sonnet-5-5-medium claude-sonnet-5-5-high";

    #[test]
    fn explicit_model_falls_back_at_its_highest_listed_effort() {
        let pro = list(PRO);
        let hydrogen = list("gemini-4-hydrogen-high gemini-4-hydrogen-xhigh");
        let some = |m: &str, e: &str| (m.to_string(), Some(e.to_string()));
        assert_eq!(pick(ARGON, None, &pro), some(ARGON, "high"));
        assert_eq!(pick(HYDROGEN, None, &pro), some(HYDROGEN, "xhigh"));
        assert_eq!(pick(NEON, None, &list(PRO_NEON)), some(NEON, "xhigh"));
        assert_eq!(pick(CARBON, None, &list(PRO_CARBON)), some(CARBON, "high"));
        // Carbon not listed (before 2026-11-24): Neon, the next of MODELS.
        assert_eq!(pick(CARBON, None, &list(PRO_NEON)), some(NEON, "xhigh"));
        // 2026-12-01 (agy 1.5.21): Carbon at high, Neon at xhigh; Argon is no longer listed and gets no effort.
        assert_eq!(pick(CARBON, None, &list(PRO_1521)), some(CARBON, "high"));
        assert_eq!(pick(NEON, None, &list(PRO_1521)), some(NEON, "xhigh"));
        assert_eq!(pick(ARGON, None, &list(PRO_1521)), (ARGON.into(), None));
        // Neon not listed (2026-11-13): Hydrogen, the next of MODELS.
        assert_eq!(pick(NEON, None, &pro), some(HYDROGEN, "xhigh"));
        // An argon-xhigh listed later is picked up; the caller's effort wins.
        let later = list(&format!("{PRO} gemini-4-argon-xhigh"));
        assert_eq!(pick(ARGON, None, &later), some(ARGON, "xhigh"));
        assert_eq!(pick(HYDROGEN, Some("medium".into()), &pro), some(HYDROGEN, "medium"));
        assert_eq!(pick("claude-opus-5-5", None, &pro), some("claude-opus-5-5", "high"));
        // A model agy no longer lists falls back along MODELS, keeping the caller's effort.
        assert_eq!(pick(CARBON, None, &hydrogen), some(HYDROGEN, "xhigh"));
        assert_eq!(pick(CARBON, Some("low".into()), &hydrogen), some(HYDROGEN, "low"));
        // A model outside baton's list is kept; a bare one gets no effort; an empty list changes nothing.
        assert_eq!(pick("custom", None, &pro), ("custom".into(), None));
        assert_eq!(pick("gpt-oss-120b-medium", Some("low".into()), &pro), ("gpt-oss-120b-medium".into(), None));
        assert_eq!(pick(ARGON, None, &[]), (ARGON.into(), None));
    }

    #[test]
    fn thinking_is_counted_once() {
        // A result usage of agy 1.5.7 (Argon, 2026-11-13).
        let t = tokens(&json!({"input_tokens":25108,"output_tokens":3273,"thinking_tokens":2434,"cache_read_tokens":10205,"total_tokens":28381}));
        assert_eq!((t.input, t.cached, t.output), (25108, 10205, 3273));
        // Without a total, thinking is added as before.
        let t = tokens(&json!({"input_tokens":100,"output_tokens":10,"thinking_tokens":3}));
        assert_eq!(t.output, 13);
    }

    // Until 2026-12-05 one chain for every task:
    // for (kind, d) in [("implement", 2), ("review", 1), ("mechanical", 1), ("docs", 1), ("research", 2), ("bugfix", 1)] {
    //     assert_eq!(first(&tiers(kind, d), all, &ultra), some(CARBON, "high"), "{kind}");
    // }
    #[test]
    fn policy_tiers_quota_and_last_fallback() {
        // 2026-12-12 (user): every task type runs Neon at xhigh, then Opus at its highest listed effort.
        let listed = list(PRO_1521);
        let some = |m: &str, e: &str| (m.to_string(), Some(e.to_string()));
        let all = |_: &str| true;
        let none = |_: &str| false;
        for kind in ["implement", "bugfix", "refactor", "review", "research", "docs", "mechanical", "test", "other"] {
            assert_eq!(first(&chain(kind), all, all, &listed), some(NEON, "xhigh"), "{kind}");
            assert_eq!(tiers(kind, 2), [NEON, OPUS], "{kind}");
        }
        for kind in crate::route::TYPES {
            assert!(chain(kind).iter().all(|t| !efforts(&listed, t.model).is_empty()), "{kind}");
        }
        let c = chain("implement");
        // Neon's quota spent: Opus at its highest listed effort (high today, xhigh once listed).
        assert_eq!(first(&c, |m: &str| m != NEON, all, &listed), some(OPUS, "high"));
        let later = list(&format!("{PRO_1521} claude-opus-5-5-xhigh"));
        assert_eq!(first(&c, |m: &str| m != NEON, all, &later), some(OPUS, "xhigh"));
        // No balancing: Neon keeps the work while its quota allows, even with little left.
        let claude = |m: &str| m.starts_with("claude-");
        assert_eq!(first(&c, all, claude, &listed), some(OPUS, "high")); // balance closure alone still reorders
        assert_eq!(BALANCE, 0.0);
        // Neon listed without xhigh: its highest listed.
        assert_eq!(first(&c, all, all, &list("gemini-4-neon-high gemini-4-neon-low")), some(NEON, "high"));
        // No quota for any: the chain's last, which agy refuses with its own message.
        assert_eq!(first(&c, none, all, &listed), some(OPUS, "high"));
        // agy models failed: the quota alone decides.
        assert_eq!(first(&c, all, all, &[]).0, NEON.to_string());
    }

    #[test]
    fn listed_files_are_capped_and_stay_under_the_root() {
        let root = std::env::temp_dir().join(format!("baton-listed-{}", std::process::id()));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join("node_modules/src")).unwrap();
        for i in 0..205 {
            fs::write(root.join(format!("src/{i:03}.rs")), "").unwrap();
        }
        fs::write(root.join("docs/a.md"), "").unwrap();
        let (paths, more) = listed(&root, &["src/**".into()]);
        assert_eq!((paths.len(), more), (LISTED, true));
        assert_eq!(paths[0], "src/000.rs");
        let absolute = format!("{}/docs/", root.display());
        let (paths, more) = listed(
            &root,
            &[
                "docs/a.md` the notes".into(),
                absolute,
                "/etc/passwd".into(),
            ],
        );
        assert_eq!((paths, more), (vec!["docs/a.md".to_string()], false));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn walk_starts_at_the_literal_directory_and_flags_truncation() {
        let root = std::env::temp_dir().join(format!("baton-walk-{}", std::process::id()));
        // A decoy larger than the walk budget sorts before src/.
        for dir in ["aaa", "src/a", "src/b/deep"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for i in 0..WALK + 10 {
            fs::write(root.join(format!("aaa/{i:04}.txt")), "").unwrap();
            fs::write(root.join(format!("src/b/deep/{i:04}.rs")), "").unwrap();
        }
        fs::write(root.join("src/a/mod.rs"), "").unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
        let (paths, more) = listed(&root, &["src/*.rs".into(), "src/*/mod.rs".into()]);
        assert_eq!(
            (paths, more),
            (
                vec!["src/a/mod.rs".to_string(), "src/lib.rs".to_string()],
                false
            )
        );
        // A root-level wildcard walks from the root and reports the exhausted budget.
        let (paths, more) = listed(&root, &["**/*.rs".into()]);
        assert!(paths.is_empty() && more);
        let (_, more) = listed(&root, &["../**".into()]);
        assert!(!more);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn post_feedback_fallback_uses_private_dir_and_refuses_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = std::env::temp_dir().join(format!("baton-fb-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Fallback path never lands under shared /tmp/baton-post-feedback
        let fallback = post_feedback_path(&json!({"conversationId": "conv1"}));
        assert!(!fallback.starts_with("/tmp/baton-post-feedback"), "{fallback:?}");

        // Artifact path: symlink target must NOT be followed by queue_post_feedback
        let art = root.join("art");
        let scratch = art.join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        let victim = root.join("victim.txt");
        fs::write(&victim, "original").unwrap();
        let link = scratch.join(".baton_post_feedback_c_sym.jsonl");
        symlink(&victim, &link).unwrap();

        let err = queue_post_feedback(
            &json!({"conversationId": "c_sym", "artifactDirectoryPath": art}),
            "injected",
        );
        assert!(err.is_err(), "expected O_NOFOLLOW to reject symlink");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "original");

        // Normal queue write creates 0o600 file and ensures 0o700 private dir
        let priv_dir = root.join("private_dir");
        ensure_private_dir(&priv_dir, true).unwrap();
        assert_eq!(fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o777, 0o700);
        let ok_input = json!({"conversationId": "c_ok", "artifactDirectoryPath": art});
        queue_post_feedback(&ok_input, "hello").unwrap();
        let ok_path = post_feedback_path(&ok_input);
        assert_eq!(fs::metadata(&ok_path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(read_nofollow(&ok_path).unwrap().contains("hello"));

        fs::remove_dir_all(&root).unwrap();
    }
}
