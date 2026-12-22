#![forbid(unsafe_code)]

// Shadow std's print macros in every module below: those panic when the reader has gone (`| head`).
macro_rules! print {
    ($($arg:tt)*) => {
        match std::io::Write::write_fmt(&mut std::io::stdout(), format_args!($($arg)*)) {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => panic!("stdout: {e}"),
            _ => {}
        }
    };
}
macro_rules! println {
    ($($arg:tt)*) => { print!("{}\n", format_args!($($arg)*)) };
}

mod acp;
mod agy;
mod brief;
mod claude;
mod cli;
mod codex;
mod copilot;
mod doctor;
mod gc;
mod git;
mod hook_adapt;
mod ledger;
mod paths;
mod pi;
mod process;
mod quota;
mod result;
mod route;
mod scorecard;
mod setup;
mod status;
mod statusline;
mod sync;
mod usage;
mod verify;
mod worker;
mod worktree_env;

use crate::{brief::Brief, cli::Cli, result::Meta, status::Progress};
use std::{
    fmt, fs,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Debug)]
pub struct Error {
    code: i32,
    message: String,
}
impl Error {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    fn usage(message: impl Into<String>) -> Self {
        Self::new(2, message)
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(f)
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::new(1, e.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::new(1, e.to_string())
    }
}
type Res<T> = std::result::Result<T, Error>;

// Atomic create prevents two operations from editing the same task concurrently.
struct Lock(PathBuf);
impl Lock {
    fn acquire(dir: &Path) -> Res<Self> {
        let path = dir.join("active.lock");
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(|e| {
                Error::usage(format!(
                    "cannot lock task (another operation may be active; after a crash or a kill, run 'baton gc'): {e}"
                ))
            })?;
        use std::io::Write;
        if let Err(e) = file.write_all(gc::lock_text(std::process::id()).as_bytes()) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(e.into());
        }
        Ok(Self(path))
    }
    fn adopt(dir: &Path) -> Res<Self> {
        let path = dir.join("active.lock");
        if !path.exists() {
            return Err(Error::usage("supervisor requires a prepared task lock"));
        }
        let lock = Self(path);
        fs::write(&lock.0, gc::lock_text(std::process::id()))?;
        Ok(lock)
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn main() {
    // Parse first: help and usage errors never touch state or invoke other programs.
    let outcome = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| Error::usage("arguments must be valid UTF-8"))
        })
        .collect::<Res<Vec<_>>>()
        .and_then(|args| cli::parse(args.into_iter()))
        .and_then(dispatch);
    let code = match outcome {
        Ok(code) => code,
        Err(e) => {
            eprintln!("baton: {e}");
            e.code
        }
    };
    std::process::exit(code);
}

fn dispatch(cli: Cli) -> Res<i32> {
    if let Cli::HookAdapt(options) = &cli {
        return hook_adapt::run(options);
    }
    if let Cli::AgyGate = cli {
        return agy::gate();
    }
    if let Cli::AgyPostDrain = cli {
        return agy::post_drain();
    }
    // Hooks are best effort, including when HOME or the state directory is unavailable.
    if let Cli::Statusline(mode) = &cli {
        if let Ok(home) = paths::home() {
            statusline::run(&home, mode);
        }
        return Ok(0);
    }
    if let Cli::Doctor { quick: true, .. } = cli {
        doctor::quick();
        return Ok(0);
    }
    if let Cli::Version = cli {
        println!("baton {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if let Cli::Help = cli {
        println!("baton run <pi|agy|claude|codex|copilot|acp|auto> --brief FILE [--caller claude|agy|codex|pi|none] [--type T] [--difficulty N] [--mode edit|read] [--effort low|medium|high|xhigh] [--model SLUG] [--acp] [--acp-cmd CMD] [--task ID] [--base REF] [--timeout SECS] [--no-worktree] [--json] [--auto-fix N] [--detach]\nbaton route --brief FILE [--caller claude|agy|codex|pi|none] [--mode edit|read] [--type T] [--difficulty N] [--json]\nbaton scorecard [--since DAYS] [--json]\nbaton review <task> [--by <codex|agy|claude>] [--caller claude|agy|codex|pi|none]\nbaton wait <task> [--max SECS]\nbaton fix <task> --notes FILE\nbaton ps [--json]\nbaton show <task> [--diff|--log|--brief]\nbaton accept <task> [--squash] [--rebase-verify]\nbaton drop <task>\nbaton gc [--dry-run] [--json]\nbaton usage [--json] [--refresh]\nbaton statusline <line|hint|subagent>\nbaton doctor [--quick | --scan --out DIR]\nbaton setup [--plan [--json] | --apply ID[,ID...] [--yes]]\nbaton sync [--dry-run] [--to codex,agy,copilot,opencode] [--only NAME[,NAME]] [--include-trading] [--all] [--prune]\nbaton hook-adapt --from <agy|codex> --event <ClaudeEvent> [--mcp-matcher <REGEX>] [--timeout SECS] -- CMD [ARGS...]\nbaton --version");
        return Ok(0);
    }
    let home = paths::home()?;
    match cli {
        Cli::Sync(options) => sync::run(&home, &options),
        Cli::HookAdapt(_) | Cli::AgyGate | Cli::AgyPostDrain => unreachable!(),
        Cli::Setup(options) => setup::run(&home, options),
        Cli::Run(run) => start(&home, run),
        Cli::Route(options) => {
            let brief = Brief::parse_for_route(fs::read_to_string(&options.brief)?)?;
            let class = route::classify(&brief, options.task_type.as_deref(), options.difficulty)?;
            let caller = route::resolve_caller(options.caller.as_deref());
            let routing = routing(&home, &brief, &class, &options.mode, caller.as_deref())?;
            if options.json {
                println!("{}", serde_json::to_string(&routing)?);
            } else {
                route::print(&routing.choice);
                if let Some(second) = routing.runner_up {
                    print!("runner-up: ");
                    route::print(&second);
                }
            }
            Ok(0)
        }
        Cli::Scorecard { since, json } => {
            let card = scorecard::aggregate(&ledger::read(&home)?, since, paths::now());
            if json {
                println!("{}", serde_json::to_string(&card)?);
            } else {
                scorecard::print(&card);
            }
            Ok(0)
        }
        Cli::Review { task, by, caller } => review(&home, &task, by, caller),
        Cli::Supervise(task) => {
            let dir = home.join("tasks").join(task);
            // The parent transfers its existing lock after spawning this supervisor;
            // rewrite active.lock with the supervisor PID for exact gc liveness checks.
            let _lock = Lock::adopt(&dir)?;
            let mut meta: Meta = paths::read_json(&dir.join("meta.json"))?;
            let brief = Brief::parse(fs::read_to_string(dir.join("brief.md"))?)?;
            supervise(&home, &dir, &mut meta, &brief, true)
        }
        Cli::Wait { task, max } => wait(&home.join("tasks").join(task), max),
        Cli::Fix { task, notes, json } => {
            let text = fs::read_to_string(&notes)
                .map_err(|e| Error::usage(format!("{}: {e}", notes.display())))?;
            brief::lint(&text)?;
            let dir = home.join("tasks").join(&task);
            let _lock = Lock::acquire(&dir)?;
            let mut meta: Meta = paths::read_json(&dir.join("meta.json"))?;
            // if meta.closed || (meta.agent == "codex" && meta.thread_id.is_none()) {
            if meta.closed
                || (!meta.acp
                    && ["codex", "opencode", "pi"].contains(&meta.agent.as_str())
                    && meta.thread_id.is_none())
            {
                return Err(Error::usage(
                    "fix requires an open task (Codex, opencode and pi need a stored session)",
                ));
            }
            if meta.rounds >= 2 {
                return Err(Error::usage(
                    "two fix rounds already used; take over this task",
                ));
            }
            let brief = Brief::parse(fs::read_to_string(dir.join("brief.md"))?)?;
            classify_meta(&mut meta, &brief)?;
            meta.rounds += 1;
            // An explicit (non-ACP) agy or claude fix starts a fresh session with the brief and
            // current diff. ACP tasks pass fix notes directly so Acp can attempt session/load.
            let text = if !(meta.acp || meta.agent == "acp")
                && (meta.agent == "agy" || meta.agent == "claude")
            {
                let diff = if !meta.base_commit.is_empty() {
                    git::run(
                        Path::new(&meta.worktree),
                        &["diff", &meta.base_commit, "--"],
                    )?
                } else {
                    String::new()
                };
                format!(
                    "{}\n\nFix notes:\n{text}\n\nCurrent diff:\n{diff}",
                    brief.text
                )
            } else {
                text
            };
            execute(&home, &dir, &mut meta, &brief, &text, true, json)
        }
        Cli::Ps { json } => {
            let mut rows = Vec::new();
            let tasks = home.join("tasks");
            if tasks.exists() {
                let mut entries = fs::read_dir(tasks)?.collect::<std::io::Result<Vec<_>>>()?;
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    let file = entry.path().join("status.json");
                    if file.exists() {
                        rows.push(paths::read_json::<serde_json::Value>(&file)?);
                    }
                }
            }
            if json {
                println!("{}", serde_json::to_string(&rows)?);
            } else {
                for row in rows {
                    println!(
                        "{}  {}  {}  {}",
                        row["task"].as_str().unwrap_or("?"),
                        row["phase"].as_str().unwrap_or("?"),
                        row["last"].as_str().unwrap_or(""),
                        row["tests"].as_str().unwrap_or("")
                    );
                }
            }
            Ok(0)
        }
        Cli::Show { task, view } => {
            let dir = home.join("tasks").join(task);
            match view.as_str() {
                "--diff" => {
                    let meta: Meta = paths::read_json(&dir.join("meta.json"))?;
                    if meta.base_commit.is_empty() {
                        return Err(Error::usage(
                            "cannot show diff: task was run outside a git repository",
                        ));
                    }
                    let (cwd, target) = if !meta.closed {
                        (meta.worktree.as_str(), "")
                    } else {
                        (meta.repo_root.as_str(), meta.branch.as_str())
                    };
                    if target.is_empty() {
                        print!(
                            "{}",
                            git::run(Path::new(cwd), &["diff", &meta.base_commit, "--"])?
                        );
                    } else {
                        print!(
                            "{}",
                            git::run(Path::new(cwd), &["diff", &meta.base_commit, target, "--"])?
                        );
                    }
                }
                _ => {
                    let file = match view.as_str() {
                        "--log" => "log.txt",
                        "--brief" => "brief.md",
                        _ => "result.json",
                    };
                    println!(
                        "{}",
                        fs::read_to_string(dir.join(file))
                            .map_err(|e| Error::usage(format!("task data unavailable: {e}")))?
                            .trim_end()
                    );
                }
            }
            Ok(0)
        }
        Cli::Accept {
            task,
            squash,
            rebase_verify,
        } => manage(&home, &task, Some((squash, rebase_verify))),
        Cli::Drop(task) => manage(&home, &task, None),
        Cli::Gc { dry_run, json } => gc::run_gc(&home, &agy_wt_root(), dry_run, json),
        Cli::Usage { json, refresh } => {
            let snapshot = usage::read(&home, refresh)?;
            if json {
                println!("{}", serde_json::to_string(&snapshot)?);
            } else {
                print!("{}", usage::table(&snapshot));
            }
            Ok(0)
        }
        Cli::Doctor { out, .. } => doctor::run(&home, out.as_deref()),
        Cli::Statusline(_) => Ok(0),
        Cli::Version | Cli::Help => Ok(0),
    }
}

fn routing(
    home: &Path,
    brief: &Brief,
    class: &route::Classification,
    mode: &str,
    caller: Option<&str>,
) -> Res<route::Routing> {
    // Hard rules do not depend on availability or the ledger being readable.
    let history = if route::hard_rule(class, brief).is_none() {
        fresh_usage(home);
        ledger::read(home)?
    } else {
        Vec::new()
    };
    Ok(route::recommend_for(
        class,
        brief,
        &history,
        &quota::Usage::cached(home),
        paths::now(),
        mode,
        pi::PI_ROUTED && pi::here(),
        caller,
    ))
}

/// Routing weighs remaining quota, so a `baton usage` cache older than 30 minutes, or one taken
/// before a window reset, is refreshed first (free calls, a few seconds). A cache with a failed
/// read, or without this Claude account, goes to usage::read, which rereads it after 5 minutes.
/// Caches in other layouts are left alone, and `BATON_NO_USAGE_REFRESH` turns this off (tests).
fn fresh_usage(home: &Path) {
    if std::env::var_os("BATON_NO_USAGE_REFRESH").is_some() {
        return;
    }
    let Some(snapshot) = usage::cache(home) else {
        return;
    };
    let now = paths::now();
    let reset = snapshot
        .agents
        .iter()
        .flat_map(|a| a.windows.iter())
        .any(|w| w.resets_at > 0 && w.resets_at <= now);
    let retry = snapshot.agents.iter().any(|a| a.error.is_some() || a.stale)
        || !snapshot.agents.iter().any(|a| a.agent == "claude");
    if reset || retry || now.saturating_sub(snapshot.fetched_at) > 1800 {
        let _ = usage::read(home, false);
    }
}

fn classify_meta(meta: &mut Meta, brief: &Brief) -> Res<()> {
    if meta.task_type.is_empty() || meta.difficulty == 0 {
        let class = route::classify(brief, None, None)?;
        meta.task_type = class.task_type;
        meta.difficulty = class.difficulty;
    }
    Ok(())
}

fn start(home: &Path, mut run: cli::Run) -> Res<i32> {
    claude::guard_depth()?;
    let text = fs::read_to_string(&run.brief)
        .map_err(|e| Error::usage(format!("{}: {e}", run.brief.display())))?;
    let brief = Brief::parse_for_route(text)?;
    let class = route::classify(&brief, run.task_type.as_deref(), run.difficulty)?;
    if run.agent == "auto" {
        let caller = route::resolve_caller(run.caller.as_deref());
        let lead = caller.as_deref().unwrap_or("claude");
        let choice = routing(home, &brief, &class, &run.mode, caller.as_deref())?.choice;
        if choice.agent == lead {
            println!(
                "{}",
                serde_json::json!({"status":"needs_decision", "agent":choice.agent,
                "notes":choice.reason, "choice":choice, "questions":["The lead should handle this brief."]})
            );
            return Ok(6);
        }
        run.agent = choice.agent;
        // agy's model and effort come from its policy at run time (below), which checks the tier's
        // effort against `agy models`; passing the route's model would make it an explicit --model.
        // (`auto` starts with Codex's defaults, so both are cleared, as the route's effort replaced
        // them before.)
        if run.agent == "agy" {
            run.model = String::new();
            run.effort = None;
        } else {
            run.model = choice.model.unwrap_or_default();
            run.effort = choice.effort;
        }
    }
    if run.agent == "copilot" && run.mode != "read" {
        return Err(Error::usage("copilot runs read briefs only"));
    }
    brief::lint(&brief.text)?;
    let uses_default_agy_acp = run.agent == "acp"
        && run.acp_cmd.is_none()
        && std::env::var("BATON_ACP_CMD")
            .ok()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true);
    if run.agent == "agy" || uses_default_agy_acp {
        // (run.model, run.effort) = agy::choose(&run.model, run.effort);
        (run.model, run.effort) = if run.model.is_empty() {
            // No --model: the policy's model for this task, gated by the cached quota; --effort wins.
            fresh_usage(home);
            let usage = quota::Usage::cached(home);
            let (model, effort) =
                agy::policy(
                    &agy::chain(&class.task_type),
                    |model| route::agy_allowed(&usage, model, class.difficulty),
                    |model| route::agy_balanced(&usage, model),
                );
            (model, run.effort.or(effort))
        } else {
            agy::choose(&run.model, run.effort)
        };
    }
    if run.agent == "codex" && run.model.is_empty() {
        // No --model: the strongest model the account lists, at its highest effort; --effort wins.
        fresh_usage(home);
        let (model, effort) = quota::Usage::cached(home).codex_model();
        run.model = model;
        run.effort = run.effort.or(Some(effort));
    }
    // Copilot reads the same folder as Codex in read mode: the git root, else the current folder.
    let read_folder: Option<PathBuf> = None;
    let detected_root = if let Some(folder) = &read_folder {
        git::run(folder, &["rev-parse", "--show-toplevel"]).map(|root| PathBuf::from(root.trim()))
    } else {
        git::root()
    };
    let (root, has_git) = match detected_root {
        Ok(root) => (root, true),
        Err(_) if run.mode == "read" => (
            read_folder.clone().unwrap_or(std::env::current_dir()?),
            false,
        ),
        Err(e) => return Err(e),
    };
    if run.mode == "edit" {
        let known = git::run(&root, &["ls-files", "-co", "--exclude-standard", "-z"])?;
        let exists = |path: &str| known.split('\0').any(|p| brief::glob(path, p));
        let two_files =
            |line: &str| line.contains(char::is_whitespace) && line.split_whitespace().all(exists);
        if let Some(line) = brief
            .files
            .iter()
            .find(|line| (brief::misread(line) || two_files(line)) && !exists(line))
        {
            return Err(Error::usage(format!(
                "## Files takes one path or glob per line, without remarks. This line matches no file: {line} (write ? for a space or comma in a file name)"
            )));
        }
    }
    // pi's data-safety guard: never a path pi::guard refuses.
    if run.agent == "pi" {
        let cwd = std::env::current_dir()?;
        pi::guard(&[&root, &cwd]).map_err(Error::usage)?;
        pi::config()?;
    }
    let (base_commit, base_branch) = if has_git {
        let base_commit = git::run(
            &root,
            &["rev-parse", "--verify", &format!("{}^{{commit}}", run.base)],
        )
        .map_err(|e| Error::usage(format!("invalid base ref '{}': {e}", run.base)))?
        .trim()
        .to_string();
        let mut base_branch = git::run(&root, &["rev-parse", "--symbolic-full-name", &run.base])?
            .trim()
            .strip_prefix("refs/heads/")
            .map(String::from)
            .unwrap_or_default();
        if base_branch.is_empty() {
            base_branch = git::run(&root, &["branch", "--show-current"])?
                .trim()
                .to_string();
        }
        (base_commit, base_branch)
    } else {
        (String::new(), String::new())
    };
    let task = run.task.unwrap_or_else(paths::id);
    cli::task_id(&task)?;
    let dir = home.join("tasks").join(&task);
    fs::create_dir_all(home.join("tasks"))?;
    fs::create_dir(&dir).map_err(|e| {
        Error::usage(format!(
            "cannot create task '{task}' (IDs must be unique): {e}"
        ))
    })?;
    let _lock = Lock::acquire(&dir)?;
    fs::write(dir.join("brief.md"), &brief.text)?;
    let managed = run.mode == "edit" && !run.no_worktree;
    let branch = if managed {
        format!("baton/{task}")
    } else {
        String::new()
    };
    let worktree = if managed {
        if run.agent == "agy" || uses_default_agy_acp {
            agy_wt_root().join(&task)
        } else {
            home.join("wt").join(&task)
        }
    } else if let Some(folder) = read_folder {
        folder
    } else {
        root.clone()
    };
    let worktree = if worktree.is_absolute() {
        worktree
    } else {
        root.join(worktree)
    };
    let acp = run.acp || run.agent == "acp";
    let mut meta = Meta {
        task,
        agent: run.agent,
        model: run.model,
        effort: run.effort.unwrap_or_default(),
        mode: run.mode.clone(),
        task_type: class.task_type,
        difficulty: class.difficulty,
        base: run.base,
        base_commit,
        base_branch,
        repo_root: root.to_string_lossy().into_owned(),
        worktree: worktree.to_string_lossy().into_owned(),
        branch,
        thread_id: None,
        timeout: run.timeout,
        rounds: 0,
        auto_fix: if run.mode == "read" { 0 } else { run.auto_fix },
        closed: false,
        acp,
        acp_cmd: run.acp_cmd,
    };
    paths::write_json(&dir.join("meta.json"), &meta)?;
    Progress::new(&dir, &meta, true)?;
    if run.detach {
        // Keep the task locked across the re-exec handoff.
        let stdout = fs::File::create(dir.join("supervisor.stdout"))?;
        let stderr = fs::File::create(dir.join("supervisor.stderr"))?;
        let stdin = fs::File::create(dir.join("supervisor.stdin"))?;
        let stdin = {
            drop(stdin);
            fs::File::open(dir.join("supervisor.stdin"))?
        };
        let child = Command::new(std::env::current_exe()?)
            .args(["__supervise", &meta.task])
            .env("BATON_HOME", home)
            .stdin(Stdio::from(stdin))
            .stdout(stdout)
            .stderr(stderr)
            .process_group(0)
            .spawn()?;
        if let Ok(mut f) = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&_lock.0)
        {
            use std::io::Write;
            let _ = f.write_all(gc::lock_text(child.id()).as_bytes());
        }
        std::mem::forget(_lock); // The supervisor now owns cleanup of active.lock.
        println!("{}", meta.task);
        Ok(0)
    } else {
        supervise(home, &dir, &mut meta, &brief, run.json)
    }
}

fn supervise(home: &Path, dir: &Path, meta: &mut Meta, brief: &Brief, json: bool) -> Res<i32> {
    classify_meta(meta, brief)?;
    let outcome = (|| {
        if !meta.branch.is_empty() {
            if let Some(parent) = Path::new(&meta.worktree).parent() {
                fs::create_dir_all(parent)?;
            }
            git::run(
                Path::new(&meta.repo_root),
                &[
                    "worktree",
                    "add",
                    "-b",
                    &meta.branch,
                    &meta.worktree,
                    &meta.base_commit,
                ],
            )?;
            worktree_env::prepare(
                home,
                dir,
                Path::new(&meta.repo_root),
                Path::new(&meta.worktree),
                &meta.task,
            )?;
        }
        execute(home, dir, meta, brief, &brief.text, false, json)
    })();
    if let Err(e) = &outcome {
        // wait must also terminate when setup fails before a worker is started.
        let mut progress = Progress::new(dir, meta, true)?;
        progress.status.phase = "failed".into();
        progress.log(&e.to_string())?;
        let result = result::Result {
            task: meta.task.clone(),
            agent: meta.agent.clone(),
            model: meta.model.clone(),
            effort: meta.effort.clone(),
            status: "failed".into(),
            verified: false,
            files_changed: Vec::new(),
            diffstat: "+0 -0 in 0 files".into(),
            out_of_scope: Vec::new(),
            acceptance: Vec::new(),
            notes: e.to_string(),
            questions: Vec::new(),
            tokens: result::Tokens::default(),
            seconds: 0,
            rounds: meta.rounds,
            worktree: meta.worktree.clone(),
            branch: meta.branch.clone(),
        };
        publish(home, dir, meta, &result, e.code, &mut progress)?;
    }
    outcome
}

fn wait(dir: &Path, max: u64) -> Res<i32> {
    let start = Instant::now();
    loop {
        let status: status::Status = paths::read_json(&dir.join("status.json"))?;
        // Checked before exit.json, which a run writes before it releases its lock.
        let alive =
            dir.join("active.lock").exists() && gc::task_process_alive(dir, &status.task);
        if dir.join("exit.json").exists() {
            let code = paths::read_json(&dir.join("exit.json"))?;
            if dir.join("result.json").exists() {
                println!(
                    "{}",
                    fs::read_to_string(dir.join("result.json"))?.trim_end()
                );
            } else {
                return Err(Error::new(code, "task setup failed; see task log"));
            }
            return Ok(code);
        }
        if !alive {
            return Err(Error::new(
                1,
                format!(
                    "task {0} was interrupted: its baton process is gone, but its worker may still run. Run 'baton gc', then 'baton fix {0}' or 'baton drop {0}'",
                    status.task
                ),
            ));
        }
        if start.elapsed() >= Duration::from_secs(max) {
            println!("{}", status.line());
            return Ok(7);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn execute(
    home: &Path,
    dir: &Path,
    meta: &mut Meta,
    brief: &Brief,
    input: &str,
    resume: bool,
    json: bool,
) -> Res<i32> {
    let _ = fs::remove_file(dir.join("exit.json"));
    let _ = fs::remove_file(dir.join("result.json"));
    paths::write_json(&dir.join("meta.json"), meta)?;
    let mut progress = Progress::new(dir, meta, json)?;
    let start = Instant::now();
    if resume && !meta.branch.is_empty() {
        worktree_env::restore_injected_symlinks(
            dir,
            Path::new(&meta.repo_root),
            Path::new(&meta.worktree),
        )?;
    }
    let worktree_envs = worktree_env::load_prepared(dir)
        .map(|p| p.envs)
        .unwrap_or_default();
    let mut driver: Box<dyn worker::Worker> = if meta.acp || meta.agent == "acp" {
        match acp::Acp::new(
            dir,
            meta,
            &brief.files,
            meta.acp_cmd.as_deref(),
            &worktree_envs,
        ) {
            Ok(driver) => Box::new(driver),
            Err(e) => Box::new(FailedWorker(Some(e))),
        }
    } else if meta.agent == "agy" {
        match agy::Agy::new(dir, meta, &brief.files) {
            Ok(driver) => Box::new(driver),
            Err(e) => Box::new(FailedWorker(Some(e))),
        }
    } else if meta.agent == "claude" {
        Box::new(claude::Claude::default())
    } else if meta.agent == "copilot" {
        Box::new(copilot::Copilot)
    } else if meta.agent == "opencode" {
        Box::new(worker::OpenCode)
    } else if meta.agent == "pi" {
        Box::new(pi::Pi)
    } else {
        Box::new(worker::Codex)
    };
    let mut prompt = input.to_string();
    let mut resume = resume;
    let mut fixes = 0;
    let (mut outcome, mut worker, mut verification) = loop {
        let (outcome, mut worker) = driver
            .turn(dir, meta, &prompt, resume, &mut progress)
            .unwrap_or_else(|e| {
                (
                    codex::Outcome {
                        timed_out: e.code == 5,
                        exhausted: e.code == 4,
                        success: false,
                        error: e.to_string(),
                    },
                    worker::failed(e.to_string()),
                )
            });
        if !outcome.success {
            worker.status = "failed".into();
            if !outcome.error.is_empty()
                && !(meta.agent == "agy" && !meta.acp && worker.notes == "no structured_output")
            {
                worker.notes = if outcome.exhausted {
                    codex::one_line(&outcome.error)
                } else {
                    result::first(&outcome.error, 300)
                };
            }
        }
        let verification = match verify::run(
            dir,
            meta,
            brief,
            &mut progress,
            outcome.timed_out || outcome.exhausted,
        ) {
            Ok(verification) => verification,
            Err(e) => {
                worker = worker::failed(format!("verification failed: {e}"));
                verify::Verification {
                    verified: false,
                    files: Vec::new(),
                    out_of_scope: Vec::new(),
                    acceptance: Vec::new(),
                    diffstat: "+0 -0 in 0 files".into(),
                }
            }
        };
        if verification.verified
            || !outcome.success
            || !["done", "partial"].contains(&worker.status.as_str())
            || meta.agent == "copilot"
            || meta.mode == "read"
            // Without a worktree these can be the user's own files: never ask to revert them.
            || (meta.branch.is_empty() && !verification.out_of_scope.is_empty())
            || fixes >= meta.auto_fix
        {
            break (outcome, worker, verification);
        }
        prompt = fix_prompt(&verification);
        fixes += 1;
        meta.rounds += 1;
        // Persist the human-readable prompt as well as the round before resuming.
        fs::write(dir.join(format!("fix-{}.md", meta.rounds)), &prompt)?;
        paths::write_json(&dir.join("meta.json"), meta)?;
        resume = true;
    };
    match driver.finish(&mut progress) {
        Ok(Some(message)) => {
            worker.status = "blocked".into();
            worker.notes = message;
        }
        Ok(None) => {}
        Err(e) => {
            outcome.success = false;
            outcome.exhausted |= e.code == 4;
            outcome.timed_out |= e.code == 5;
            if outcome.error.is_empty() || e.code == 4 {
                outcome.error = e.to_string();
            }
            if worker.notes != "no structured_output" || outcome.timed_out {
                worker = worker::failed(outcome.error.clone());
            }
        }
    }
    if !meta.branch.is_empty() {
        if let Err(e) = worktree_env::strip_injected_symlinks(dir, Path::new(&meta.worktree), None)
            .and_then(|()| commit_task(meta, brief))
        {
            worker.status = "failed".into();
            worker.notes = format!("cannot commit task changes: {e}");
            verification.verified = false;
        }
    }
    if outcome.exhausted {
        worker = worker::failed(codex::one_line(&outcome.error));
        // Copilot refuses at a reserve floor before making a request. Keep its numeric
        // balance usable for routing and a subsequent explicit floor override.
        // A limit on one Claude model leaves the others usable, but routing always starts MODEL.
        if meta.agent != "copilot"
            && !(meta.agent == "claude"
                && claude::one_model_limit(&worker.notes, &meta.model)
                && !meta.model.to_lowercase().contains(claude::MODEL))
        {
            usage::mark_exhausted(home, &meta.agent, &worker.notes)?;
        }
    }
    let result = result::Result {
        task: meta.task.clone(),
        agent: meta.agent.clone(),
        model: meta.model.clone(),
        effort: meta.effort.clone(),
        status: worker.status,
        verified: verification.verified,
        files_changed: if meta.agent == "copilot" {
            Vec::new()
        } else {
            verification.files
        },
        diffstat: verification.diffstat,
        out_of_scope: verification.out_of_scope,
        acceptance: verification.acceptance,
        notes: worker.notes,
        questions: worker.questions,
        tokens: progress.status.tokens.clone(),
        seconds: start.elapsed().as_secs(),
        rounds: meta.rounds,
        worktree: meta.worktree.clone(),
        branch: meta.branch.clone(),
    };
    let code = if outcome.exhausted {
        4
    } else if outcome.timed_out {
        5
    } else if result.status == "needs_decision" {
        6
    } else if result.status == "done" && !result.verified {
        3
    } else if result.status == "failed" {
        1
    } else {
        0
    };
    progress.status.phase = if code == 0 || code == 6 {
        "done"
    } else {
        "failed"
    }
    .into();
    publish(home, dir, meta, &result, code, &mut progress)?;
    Ok(code)
}

fn publish(
    home: &Path,
    dir: &Path,
    meta: &Meta,
    result: &result::Result,
    code: i32,
    progress: &mut Progress,
) -> Res<()> {
    paths::write_json(&dir.join("meta.json"), meta)?;
    paths::write_json(&dir.join("result.json"), result)?;
    ledger::append(home, result, meta)?;
    progress.finish()?;
    // Publish the exit code last so wait never observes an unfinished result.
    paths::write_json(&dir.join("exit.json"), &code)?;
    println!("{}", serde_json::to_string(result)?);
    Ok(())
}

struct FailedWorker(Option<Error>);
impl worker::Worker for FailedWorker {
    fn turn(
        &mut self,
        _: &Path,
        _: &mut Meta,
        _: &str,
        _: bool,
        _: &mut Progress,
    ) -> Res<(codex::Outcome, result::Worker)> {
        Err(self.0.take().unwrap())
    }
}

fn fix_prompt(verification: &verify::Verification) -> String {
    let mut prompt = String::from(
        "Verification failed. Fix the following issues inside the brief's allowed files.\n",
    );
    if verification.files.is_empty() {
        prompt.push_str("The edit task has an empty diff.\n");
    }
    for acceptance in &verification.acceptance {
        if !acceptance.passed {
            prompt.push_str(&format!(
                "\nFailing acceptance command: {}\nOutput tail:\n{}\n",
                acceptance.command, acceptance.tail
            ));
        }
    }
    if !verification.out_of_scope.is_empty() {
        prompt.push_str(&format!(
            "\nout_of_scope paths (revert these changes):\n{}\n",
            verification.out_of_scope.join("\n")
        ));
    }
    prompt
}

fn commit_task(meta: &Meta, brief: &Brief) -> Res<()> {
    let cwd = Path::new(&meta.worktree);
    let current = git::run(cwd, &["branch", "--show-current"])?;
    if current.trim() != meta.branch {
        return Err(Error::new(
            1,
            "worker switched branches; refusing to commit",
        ));
    }
    git::commit(cwd, &brief.subject(&meta.task))
}

fn review(home: &Path, task: &str, by: Option<String>, caller: Option<String>) -> Res<i32> {
    claude::guard_depth()?;
    let source = home.join("tasks").join(task);
    let _source_lock = Lock::acquire(&source)?;
    let mut meta: Meta = paths::read_json(&source.join("meta.json"))?;
    if meta.closed || meta.branch.is_empty() {
        return Err(Error::usage(
            "review requires an open task with a managed worktree",
        ));
    }
    let original = Brief::parse(fs::read_to_string(source.join("brief.md"))?)?;
    classify_meta(&mut meta, &original)?;
    let by = match by {
        Some(reviewer) => reviewer,
        None => {
            // Without any quota read nothing shows that Codex is not installed.
            if !home.join("usage.json").exists()
                && std::env::var_os("BATON_NO_USAGE_REFRESH").is_none()
            {
                let _ = usage::read(home, false);
            }
            fresh_usage(home);
            let resolved = route::resolve_caller(caller.as_deref());
            let usage = quota::Usage::cached(home);
            route::default_reviewer(
                &meta.agent,
                resolved.as_deref(),
                &usage,
                meta.difficulty.clamp(1, 4),
            )?
        }
    };
    let cwd = Path::new(&meta.worktree);
    // As in accept: a killed operation leaves baton's own links here.
    worktree_env::strip_injected_symlinks(&source, cwd, Some(Path::new(&meta.repo_root)))?;
    if !git::run(cwd, &["status", "--porcelain"])?.trim().is_empty() {
        return Err(Error::usage("commit or fix task changes before reviewing"));
    }
    let diff = git::run(cwd, &["diff", &meta.base_commit, "--"])?;
    brief::lint(&diff)?;
    // Give the reviewer its own result, logs and thread. Compare against the
    // current commit with no allowed files so any reviewer edits fail verification.
    meta.base_commit = git::run(cwd, &["rev-parse", "HEAD"])?.trim().into();
    meta.task = format!("review-{}", paths::id());
    cli::task_id(&meta.task)?;
    meta.agent = by;
    // The reviewer's strongest model and highest effort, whatever the task's difficulty.
    let (model, effort) = if meta.agent == "agy" {
        let usage = quota::Usage::cached(home);
        let d = meta.difficulty.clamp(1, 4);
        agy::policy(
            &agy::chain("review"),
            |model| route::agy_allowed(&usage, model, d),
            |model| route::agy_balanced(&usage, model),
        )
    } else if meta.agent == "claude" {
        (claude::MODEL.into(), Some(claude::EFFORT.into()))
    } else {
        let (model, effort) = quota::Usage::cached(home).codex_model();
        (model, Some(effort))
    };
    meta.model = model;
    meta.effort = effort.unwrap_or_default();
    meta.mode = "read".into();
    meta.task_type = "review".into();
    meta.branch.clear();
    meta.thread_id = None;
    meta.rounds = 0;
    meta.auto_fix = 0;
    meta.closed = true;
    meta.acp = false;
    meta.acp_cmd = None;
    let brief = Brief::parse(format!("## Goal\nReview task {task} for bugs, regressions and missing tests. Report findings with file and line references. Do not edit any files.\n## Files\nnone\n## Forbidden\nAll edits.\n## Acceptance\n\n## Context\nOriginal brief and diff are supplied in the review prompt.\n"))?;
    let input = format!(
        "{}\nOriginal brief (reference only):\n{}\n\nDiff to review:\n{diff}",
        brief.text, original.text
    );
    let dir = home.join("tasks").join(&meta.task);
    fs::create_dir(&dir)?;
    let _lock = Lock::acquire(&dir)?;
    fs::write(dir.join("brief.md"), &brief.text)?;
    fs::write(dir.join("review-prompt.md"), &input)?;
    execute(home, &dir, &mut meta, &brief, &input, false, true)
}

fn manage(home: &Path, task: &str, accept: Option<(bool, bool)>) -> Res<i32> {
    let dir = home.join("tasks").join(task);
    let _lock = Lock::acquire(&dir)?;
    let mut meta: Meta = paths::read_json(&dir.join("meta.json"))?;
    if meta.closed {
        return Err(Error::usage("task is already closed"));
    }
    if meta.branch.is_empty() {
        return Err(Error::usage("task has no managed worktree or branch"));
    }
    let root = PathBuf::from(&meta.repo_root);
    let _merge_lock = if accept.is_some() {
        Some(gc::acquire_repo_merge_lock(
            home,
            &root,
            Duration::from_secs(120),
        )?)
    } else {
        None
    };
    if let Some((squash, rebase_verify)) = accept {
        let brief = Brief::parse(fs::read_to_string(dir.join("brief.md"))?)?;
        let subject = brief.subject(task);
        // The branch is what gets merged; commits on a detached HEAD would be lost.
        if git::run(Path::new(&meta.worktree), &["branch", "--show-current"])?.trim() != meta.branch
        {
            return Err(Error::usage(format!(
                "task worktree is not on its branch '{}'; finish or abort any rebase there and check the branch out before accepting",
                meta.branch
            )));
        }
        // A killed operation or a failed setup hook leaves baton's links here. Committed and merged,
        // such a link would replace the real folder in the base checkout.
        worktree_env::strip_injected_symlinks(&dir, Path::new(&meta.worktree), Some(&root))?;
        if !git::run(
            Path::new(&meta.worktree),
            &["status", "--porcelain", "--untracked-files=normal"],
        )?
        .trim()
        .is_empty()
        {
            return Err(Error::usage(
                "task worktree has uncommitted changes; commit or fix them before accepting",
            ));
        }
        let base_ready = |meta: &Meta| -> Res<()> {
            let current = git::run(&root, &["branch", "--show-current"])?;
            if meta.base_branch.is_empty() || current.trim() != meta.base_branch {
                return Err(Error::usage(format!(
                    "check out the base branch '{}' in {} before accepting",
                    meta.base_branch,
                    root.display()
                )));
            }
            if !git::run(&root, &["status", "--porcelain"])?
                .trim()
                .is_empty()
            {
                return Err(Error::usage("base checkout must be clean before accepting"));
            }
            // A merge resolved to this side looks clean, but a failed accept would discard it.
            if ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"]
                .iter()
                .any(|head| git::run(&root, &["rev-parse", "-q", "--verify", head]).is_ok())
            {
                return Err(Error::usage(
                    "finish the merge, cherry-pick or revert in the base checkout before accepting",
                ));
            }
            Ok(())
        };
        base_ready(&meta)?;
        if rebase_verify {
            let backup = gc::rebase_task_onto_base(&mut meta)?;
            // Written now, so that a kill during the checks leaves the base that the branch has.
            paths::write_json(&dir.join("meta.json"), &meta)?;
            let checked = git::run(Path::new(&meta.worktree), &["rev-parse", "HEAD"])?;
            let status_path = dir.join("status.json");
            let prev_status = fs::read(&status_path).ok();
            let verify_outcome = (|| -> Res<verify::Verification> {
                worktree_env::restore_injected_symlinks(&dir, &root, Path::new(&meta.worktree))?;
                let mut progress = Progress::new(&dir, &meta, true)?;
                verify::run(&dir, &meta, &brief, &mut progress, false)
            })();
            if let Some(bytes) = prev_status {
                let _ = fs::write(&status_path, bytes);
            }
            let strip_outcome =
                worktree_env::strip_injected_symlinks(&dir, Path::new(&meta.worktree), None);
            let verification = match (verify_outcome, strip_outcome) {
                (Ok(v), Ok(())) => v,
                (Err(e), _) | (Ok(_), Err(e)) => {
                    if let Err(rollback) = gc::rollback_rebase(&mut meta, &backup)
                        .and_then(|()| paths::write_json(&dir.join("meta.json"), &meta))
                    {
                        eprintln!(
                            "baton: the rebase was not rolled back in {}: {rollback}",
                            meta.worktree
                        );
                    }
                    return Err(e);
                }
            };
            if !verification.verified {
                gc::rollback_rebase(&mut meta, &backup)?;
                paths::write_json(&dir.join("meta.json"), &meta)?;
                eprintln!("baton: rebase-verify failed for {task}; rebase rolled back");
                if verification.files.is_empty() {
                    eprintln!("  rebased diff is empty");
                }
                if !verification.out_of_scope.is_empty() {
                    eprintln!(
                        "  out_of_scope: {}",
                        verification.out_of_scope.join(", ")
                    );
                }
                for acc in &verification.acceptance {
                    if !acc.passed {
                        eprintln!("  acceptance failed: {}", acc.command);
                        if !acc.tail.trim().is_empty() {
                            eprintln!("    {}", acc.tail.trim());
                        }
                    }
                }
                return Ok(3);
            }
            // The checks above can take minutes, enough for new work in the base checkout.
            base_ready(&meta)?;
            if git::run(&root, &["rev-parse", "HEAD"])?.trim() != meta.base_commit {
                return Err(Error::new(
                    3,
                    "the base branch moved during the checks; nothing was merged, run accept again",
                ));
            }
            let branch = format!("refs/heads/{}", meta.branch);
            if git::run(&root, &["rev-parse", "--verify", &branch])? != checked {
                return Err(Error::new(
                    3,
                    "the task branch moved during the checks; nothing was merged, run accept again",
                ));
            }
        }
        // git merge replaces ignored files and folders of the checkout without asking.
        let range = format!("HEAD...{}", meta.branch);
        let added = git::run(
            &root,
            &["diff", "--name-only", "--diff-filter=A", "--no-renames", "-z", &range],
        )?;
        if let Some(path) = added.split('\0').find(|path| {
            // icase: a rename that changes only the case finds its own old file on macOS.
            let tracked = format!(":(icase,literal){path}");
            !path.is_empty()
                && fs::symlink_metadata(root.join(path)).is_ok()
                && git::run(&root, &["ls-files", "--error-unmatch", "--", &tracked]).is_err()
        }) {
            return Err(Error::usage(format!(
                "the task adds '{path}', but the base checkout has an untracked file or folder there, which the merge would delete; move it away, or take '{path}' out of the task branch"
            )));
        }
        let merged = if squash {
            git::run(&root, &["merge", "--squash", &meta.branch])
                .and_then(|_| git::commit_staged(&root, &subject))
        } else {
            git::run(
                &root,
                &[
                    "-c",
                    "user.name=baton",
                    "-c",
                    "user.email=baton@localhost",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "merge",
                    "--no-edit",
                    "-m",
                    &subject,
                    &meta.branch,
                ],
            )
            .map(|_| ())
        };
        if let Err(e) = merged {
            // The checkout was clean, so this undoes only the merge. `git merge --abort` cannot
            // undo --squash.
            let base = match git::run(&root, &["reset", "--merge"]) {
                Ok(_) => "base checkout restored".to_string(),
                Err(reset) => format!("base checkout not restored: {reset}"),
            };
            return Err(Error::new(3, format!("merge failed ({base}): {e}")));
        }
        // --rebase-verify has just checked the task again.
        if !rebase_verify {
            if let Ok(result) = paths::read_json::<result::Result>(&dir.join("result.json")) {
                if !result.verified {
                    let failed: Vec<_> = result
                        .acceptance
                        .iter()
                        .filter(|a| !a.passed)
                        .map(|a| a.command.as_str())
                        .collect();
                    eprintln!(
                        "baton: merged {task} although its verification failed (status: {}; failed acceptance: [{}]; out of scope: [{}])",
                        result.status,
                        failed.join("; "),
                        result.out_of_scope.join(", ")
                    );
                }
            }
        }
        let left = worktree_env::unmerged_files(&dir, &root, Path::new(&meta.worktree))?;
        if !left.is_empty() {
            println!("accepted {task}");
            eprintln!(
                "baton: kept the worktree {}: these files were not merged: {}. Copy what you need, then remove it with 'baton drop {task}'",
                meta.worktree,
                left.join(", ")
            );
            // The task stays open, because gc removes the worktrees of closed tasks.
            return Ok(0);
        }
    }
    worktree_env::teardown(home, &dir, &root, Path::new(&meta.worktree), task);
    git::run(&root, &["worktree", "remove", "--force", &meta.worktree])?;
    if accept.is_none() {
        git::run(&root, &["branch", "-D", &meta.branch])?;
    }
    meta.closed = true;
    paths::write_json(&dir.join("meta.json"), &meta)?;
    println!(
        "{} {task}",
        if accept.is_some() {
            "accepted"
        } else {
            "dropped"
        }
    );
    Ok(0)
}

/// Root for agy worktrees: outside the home directory (agy resolves its workspace to a trusted
/// ancestor such as `~`) and fixed, so `baton setup` can grant agy read/write on exactly this path.
/// `/tmp` resolves to `/private/tmp` on macOS.
pub fn agy_wt_root() -> PathBuf {
    let root = setup::agy_root().unwrap_or_else(|_| PathBuf::from("/tmp/baton-wt"));
    let _ = std::fs::create_dir_all(&root);
    std::fs::canonicalize(&root).unwrap_or(root)
}
