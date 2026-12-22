//! Crash self-healing, worktree/port garbage collection, and merge-queue rebase helpers.

use crate::{
    git, paths,
    result::{Meta, Result as TaskResult},
    status::Status,
    Error, Res,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const RECOVERY_NOTES: &str =
    "interrupted by host crash or reboot; recover with baton fix or clean up with baton drop";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GcReport {
    pub dry_run: bool,
    pub interrupted_tasks: Vec<String>,
    /// Finished tasks whose lock was left by a killed accept, drop, fix or review.
    #[serde(default)]
    pub unlocked_tasks: Vec<String>,
    pub removed_worktrees: Vec<String>,
    pub pruned_repos: Vec<String>,
    pub freed_ports: Vec<u16>,
    pub warnings: Vec<String>,
}

/// Returns true when `pid` refers to a live, non-zombie process.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    if Path::new("/proc/self").exists() {
        return proc_pid_alive(pid);
    }
    kill_pid_alive(pid)
}

#[cfg(target_os = "linux")]
fn proc_pid_alive(pid: u32) -> bool {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    if !proc_dir.exists() {
        return false;
    }
    match fs::read_to_string(proc_dir.join("stat")) {
        Ok(stat) => {
            let state = stat
                .rfind(')')
                .and_then(|idx| stat[idx + 1..].trim_start().chars().next());
            !matches!(state, Some('Z' | 'X' | 'x'))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => false,
        Err(_) => proc_dir.exists(),
    }
}

fn kill_pid_alive(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        // A process that we may not signal is alive too.
        .map(|out| {
            out.status.success() || String::from_utf8_lossy(&out.stderr).contains("not permitted")
        })
        .unwrap_or(false)
}

fn contains_task_token(haystack: &str, task_id: &str) -> bool {
    if task_id.is_empty() {
        return false;
    }
    let is_token_char = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let bytes = haystack.as_bytes();
    let needle_len = task_id.len();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(task_id) {
        let idx = start + rel;
        let left_ok = idx == 0 || !is_token_char(bytes[idx - 1]);
        let right = idx + needle_len;
        let right_ok = right == bytes.len() || !is_token_char(bytes[right]);
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

#[cfg(target_os = "linux")]
fn proc_cmdline_alive(task_id: &str, self_pid: u32) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == 0 || pid == self_pid {
            continue;
        }
        let Ok(raw) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let cmdline = String::from_utf8_lossy(&raw).replace('\0', " ");
        // A shell that runs `baton wait` or `baton gc` is not the task.
        if cmdline.contains("baton")
            && !cmdline.contains("baton wait")
            && !cmdline.contains("baton gc")
            && contains_task_token(&cmdline, task_id)
            && proc_pid_alive(pid)
        {
            return true;
        }
    }
    false
}

fn ps_cmdline_alive(task_id: &str, self_pid: u32) -> bool {
    let Ok(out) = Command::new("ps")
        .args(["-axo", "pid=,command="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        let Some((pid_str, cmd)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == 0 || pid == self_pid {
            continue;
        }
        if cmd.contains("baton")
            && !cmd.contains("baton wait")
            && !cmd.contains("baton gc")
            && contains_task_token(cmd, task_id)
            && pid_alive(pid)
        {
            return true;
        }
    }
    false
}

/// After a crash another program can get the recorded PID, so the live process must also be baton.
fn pid_is_baton(pid: u32) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) {
        return String::from_utf8_lossy(&raw).contains("baton");
    }
    Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .map_or(true, |out| {
            String::from_utf8_lossy(&out.stdout).contains("baton")
        })
}

/// Where a PID names the same process as here: this host and PID namespace. None without /proc.
fn pid_scope() -> Option<String> {
    let host = fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let namespace = fs::read_link("/proc/self/ns/pid").ok()?;
    Some(format!("{} {}", host.trim(), namespace.display()))
}

/// The text of `active.lock`: the owner's PID, then the scope in which it is valid.
pub fn lock_text(pid: u32) -> String {
    format!("{pid}\n{}\n", pid_scope().unwrap_or_default())
}

/// Longer than any step that leaves the task's files alone; a setup hook may take 120 s.
const SILENCE_LIMIT: Duration = Duration::from_secs(300);

fn recently_written(task_dir: &Path) -> bool {
    let mut limit = SILENCE_LIMIT;
    // A review holds the lock of a finished task and writes only to its own folder.
    if task_dir.join("exit.json").exists() {
        if let Ok(meta) = paths::read_json::<Meta>(&task_dir.join("meta.json")) {
            limit = limit.saturating_add(Duration::from_secs(meta.timeout));
        }
    }
    ["status.json", "active.lock"].iter().any(|name| {
        fs::metadata(task_dir.join(name))
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().map_or(true, |age| age < limit))
    })
}

pub fn task_process_alive(task_dir: &Path, task_id: &str) -> bool {
    let lock_path = task_dir.join("active.lock");
    if let Ok(content) = fs::read_to_string(&lock_path) {
        let mut lines = content.lines();
        if let Some(pid) = lines
            .next()
            .and_then(|line| line.trim().parse::<u32>().ok())
        {
            // The PID of another sandbox or host cannot be looked up here.
            let scope = lines.next().filter(|line| !line.is_empty());
            if scope.is_some() && scope != pid_scope().as_deref() {
                return recently_written(task_dir);
            }
            return pid_is_baton(pid);
        }
    }
    if task_id.is_empty() {
        return false;
    }
    let self_pid = std::process::id();
    #[cfg(target_os = "linux")]
    if Path::new("/proc/self").exists() {
        return proc_cmdline_alive(task_id, self_pid);
    }
    ps_cmdline_alive(task_id, self_pid)
}

fn sorted_dir_entries(dir: &Path) -> Res<Vec<fs::DirEntry>> {
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

fn discover_repo_from_worktree(wt_path: &Path) -> Option<PathBuf> {
    let dot_git = wt_path.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let text = fs::read_to_string(&dot_git).ok()?;
    let raw = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let joined = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        wt_path.join(raw)
    };
    let gitdir = fs::canonicalize(&joined).unwrap_or(joined);
    let worktrees_dir = gitdir.parent()?;
    if worktrees_dir.file_name().and_then(|s| s.to_str()) != Some("worktrees") {
        return None;
    }
    let dot_git_dir = worktrees_dir.parent()?;
    if dot_git_dir.file_name().and_then(|s| s.to_str()) != Some(".git") {
        return None;
    }
    Some(dot_git_dir.parent()?.to_path_buf())
}

fn record_repo(known_repos: &mut BTreeMap<PathBuf, PathBuf>, repo_root: PathBuf) {
    if repo_root.as_os_str().is_empty() {
        return;
    }
    let canon = fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
    known_repos.entry(canon).or_insert(repo_root);
}

fn parse_port_lock_name(entry: &fs::DirEntry) -> Option<u16> {
    let name = entry.file_name();
    let s = name.to_str()?;
    s.strip_suffix(".lock")?.parse::<u16>().ok()
}

fn release_ports_for_task(
    home: &Path,
    task_id: &str,
    freed_ports: &mut BTreeSet<u16>,
    warnings: &mut Vec<String>,
) {
    let ports_dir = home.join("ports");
    if !ports_dir.is_dir() {
        return;
    }
    let entries = match sorted_dir_entries(&ports_dir) {
        Ok(entries) => entries,
        Err(e) => {
            warnings.push(format!("failed to scan {}: {e}", ports_dir.display()));
            return;
        }
    };
    for entry in entries {
        let Some(port) = parse_port_lock_name(&entry) else {
            continue;
        };
        let path = entry.path();
        let owner = fs::read_to_string(&path)
            .ok()
            .and_then(|c| c.lines().next().map(|l| l.trim().to_string()))
            .unwrap_or_default();
        if owner == task_id {
            match fs::remove_file(&path) {
                Ok(()) => {
                    freed_ports.insert(port);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    warnings.push(format!(
                        "failed to remove port lock {}: {e}",
                        path.display()
                    ));
                }
            }
        }
    }
}

/// Runs all 4 garbage-collection phases (crash self-healing, closed/orphan worktree reclamation,
/// stale port lock sweep, and `git worktree prune`) and returns a structured report.
pub fn collect(home: &Path, agy_wt_root: &Path, dry_run: bool) -> Res<GcReport> {
    let mut report = GcReport {
        dry_run,
        ..GcReport::default()
    };
    let mut known_repos: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let mut interrupted_set: BTreeSet<String> = BTreeSet::new();
    let mut freed_ports_set: BTreeSet<u16> = BTreeSet::new();

    // Phase A — Crash Self-Healing ($BATON_HOME/tasks/*)
    let tasks_dir = home.join("tasks");
    if tasks_dir.is_dir() {
        for entry in sorted_dir_entries(&tasks_dir)? {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let task_dir = entry.path();
            let task_id = entry.file_name().to_string_lossy().into_owned();

            let meta_path = task_dir.join("meta.json");
            let meta = if meta_path.exists() {
                match paths::read_json::<Meta>(&meta_path) {
                    Ok(meta) => {
                        if !meta.repo_root.is_empty() {
                            record_repo(&mut known_repos, PathBuf::from(&meta.repo_root));
                        }
                        Some(meta)
                    }
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("unreadable meta.json for task {task_id}: {e}"));
                        None
                    }
                }
            } else {
                None
            };

            let status_path = task_dir.join("status.json");
            if !status_path.exists() {
                continue;
            }
            let mut status = match paths::read_json::<Status>(&status_path) {
                Ok(status) => status,
                Err(e) => {
                    report
                        .warnings
                        .push(format!("unreadable status.json for task {task_id}: {e}"));
                    continue;
                }
            };
            let lock_path = task_dir.join("active.lock");
            let exit_path = task_dir.join("exit.json");
            if lock_path.exists() && exit_path.exists() && !task_process_alive(&task_dir, &task_id)
            {
                report.unlocked_tasks.push(task_id.clone());
                if !dry_run {
                    // accept --rebase-verify shows its own progress in status.json.
                    if matches!(status.phase.as_str(), "starting" | "verifying") {
                        let done = matches!(paths::read_json(&exit_path), Ok(0 | 6));
                        status.phase = if done { "done" } else { "failed" }.into();
                        if let Err(e) = paths::write_json(&status_path, &status) {
                            report.warnings.push(format!(
                                "failed to update status.json for task {task_id}: {e}"
                            ));
                        }
                    }
                    if let Err(e) = fs::remove_file(&lock_path) {
                        report.warnings.push(format!(
                            "failed to remove stale active.lock for task {task_id}: {e}"
                        ));
                    }
                }
            }
            if status.phase == "interrupted" {
                interrupted_set.insert(task_id.clone());
                continue;
            }
            if matches!(status.phase.as_str(), "starting" | "working" | "verifying")
                && !exit_path.exists()
                && !task_process_alive(&task_dir, &task_id)
            {
                report.interrupted_tasks.push(task_id.clone());
                interrupted_set.insert(task_id.clone());

                if !dry_run {
                    status.phase = "interrupted".into();
                    status.updated = paths::now();
                    if let Err(e) = paths::write_json(&status_path, &status) {
                        report.warnings.push(format!(
                            "failed to update status.json for task {task_id}: {e}"
                        ));
                    }

                    if lock_path.exists() {
                        if let Err(e) = fs::remove_file(&lock_path) {
                            if e.kind() != io::ErrorKind::NotFound {
                                report.warnings.push(format!(
                                    "failed to remove stale active.lock for task {task_id}: {e}"
                                ));
                            }
                        }
                    }

                    let result_path = task_dir.join("result.json");
                    if !result_path.exists() {
                        let recovered = TaskResult {
                            task: task_id.clone(),
                            agent: meta
                                .as_ref()
                                .map(|m| m.agent.clone())
                                .unwrap_or_else(|| status.agent.clone()),
                            model: meta
                                .as_ref()
                                .map(|m| m.model.clone())
                                .unwrap_or_else(|| status.model.clone()),
                            effort: meta
                                .as_ref()
                                .map(|m| m.effort.clone())
                                .unwrap_or_else(|| status.effort.clone()),
                            status: "failed".into(),
                            verified: false,
                            files_changed: Vec::new(),
                            diffstat: "+0 -0 in 0 files".into(),
                            out_of_scope: Vec::new(),
                            acceptance: Vec::new(),
                            notes: RECOVERY_NOTES.into(),
                            questions: Vec::new(),
                            tokens: status.tokens.clone(),
                            seconds: status.updated.saturating_sub(status.started),
                            rounds: meta.as_ref().map(|m| m.rounds).unwrap_or(0),
                            worktree: meta
                                .as_ref()
                                .map(|m| m.worktree.clone())
                                .unwrap_or_default(),
                            branch: meta.as_ref().map(|m| m.branch.clone()).unwrap_or_default(),
                        };
                        if let Err(e) = paths::write_json(&result_path, &recovered) {
                            report.warnings.push(format!(
                                "failed to write recovery result.json for task {task_id}: {e}"
                            ));
                        }
                    }

                    if let Err(e) = paths::write_json(&exit_path, &1_i32) {
                        report.warnings.push(format!(
                            "failed to write recovery exit.json for task {task_id}: {e}"
                        ));
                    }
                }
            }
        }
    }

    // Phase B — Closed & Orphan Worktree Reclamation ($BATON_HOME/wt/* and agy_wt_root/*)
    let mut seen_wt_bases: BTreeSet<PathBuf> = BTreeSet::new();
    for base in [home.join("wt"), agy_wt_root.to_path_buf()] {
        if !base.is_dir() {
            continue;
        }
        let canon_base = fs::canonicalize(&base).unwrap_or_else(|_| base.clone());
        if !seen_wt_bases.insert(canon_base) {
            continue;
        }
        let entries = match sorted_dir_entries(&base) {
            Ok(entries) => entries,
            Err(e) => {
                report.warnings.push(format!(
                    "failed to scan worktree root {}: {e}",
                    base.display()
                ));
                continue;
            }
        };
        for entry in entries {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let wt_path = entry.path();
            let wt_name = entry.file_name().to_string_lossy().into_owned();
            let task_dir = tasks_dir.join(&wt_name);
            let meta_path = task_dir.join("meta.json");

            let (reclaim, repo_root) = if meta_path.exists() {
                match paths::read_json::<Meta>(&meta_path) {
                    Ok(meta) => {
                        if meta.closed && !task_process_alive(&task_dir, &wt_name) {
                            let repo = if !meta.repo_root.is_empty() {
                                Some(PathBuf::from(&meta.repo_root))
                            } else {
                                discover_repo_from_worktree(&wt_path)
                            };
                            (true, repo)
                        } else {
                            // Open, active, or interrupted task: preserve worktree.
                            (false, None)
                        }
                    }
                    Err(e) => {
                        report.warnings.push(format!(
                            "skipping worktree {}: unreadable meta.json: {e}",
                            wt_path.display()
                        ));
                        (false, None)
                    }
                }
            } else if !task_process_alive(&task_dir, &wt_name) {
                let repo = discover_repo_from_worktree(&wt_path);
                if let Some(ref r) = repo {
                    record_repo(&mut known_repos, r.clone());
                }
                (true, repo)
            } else {
                (false, None)
            };

            if !reclaim {
                continue;
            }

            if let Some(ref repo) = repo_root {
                let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.clone());
                let wt_canon = fs::canonicalize(&wt_path).unwrap_or_else(|_| wt_path.clone());
                if repo_canon == wt_canon {
                    report.warnings.push(format!(
                        "refusing to remove worktree matching repo root: {}",
                        wt_path.display()
                    ));
                    continue;
                }
            }

            report.removed_worktrees.push(wt_path.display().to_string());

            if !dry_run {
                if let Some(ref repo) = repo_root {
                    if repo.is_dir() {
                        let _ = git::run(
                            repo,
                            &["worktree", "remove", "--force", &wt_path.to_string_lossy()],
                        );
                    }
                }
                if fs::symlink_metadata(&wt_path).is_ok() {
                    if let Err(e) = fs::remove_dir_all(&wt_path) {
                        report.warnings.push(format!(
                            "failed to remove worktree {}: {e}",
                            wt_path.display()
                        ));
                    }
                }
                release_ports_for_task(home, &wt_name, &mut freed_ports_set, &mut report.warnings);
            }
        }
    }

    // Phase C — Stale Port Lock Sweep ($BATON_HOME/ports/*.lock)
    let ports_dir = home.join("ports");
    if ports_dir.is_dir() {
        match sorted_dir_entries(&ports_dir) {
            Ok(entries) => {
                for entry in entries {
                    let Some(port) = parse_port_lock_name(&entry) else {
                        continue;
                    };
                    let lock_path = entry.path();
                    let owner = fs::read_to_string(&lock_path)
                        .ok()
                        .and_then(|c| c.lines().next().map(|l| l.trim().to_string()))
                        .unwrap_or_default();

                    let stale = if owner.is_empty() {
                        true
                    } else {
                        let task_dir = tasks_dir.join(&owner);
                        let meta_path = task_dir.join("meta.json");
                        let owner_reclaimable = if !meta_path.exists() {
                            true
                        } else {
                            match paths::read_json::<Meta>(&meta_path) {
                                Ok(meta) => {
                                    if meta.closed || interrupted_set.contains(&owner) {
                                        true
                                    } else {
                                        paths::read_json::<Status>(&task_dir.join("status.json"))
                                            .map(|s| s.phase == "interrupted")
                                            .unwrap_or(false)
                                    }
                                }
                                Err(e) => {
                                    report.warnings.push(format!(
                                        "skipping port lock {}: unreadable meta.json for {}: {e}",
                                        lock_path.display(),
                                        owner
                                    ));
                                    false
                                }
                            }
                        };
                        owner_reclaimable && !task_process_alive(&task_dir, &owner)
                    };

                    if stale {
                        freed_ports_set.insert(port);
                        if !dry_run {
                            if let Err(e) = fs::remove_file(&lock_path) {
                                if e.kind() != io::ErrorKind::NotFound {
                                    report.warnings.push(format!(
                                        "failed to remove port lock {}: {e}",
                                        lock_path.display()
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                report
                    .warnings
                    .push(format!("failed to scan {}: {e}", ports_dir.display()));
            }
        }
    }

    report.freed_ports = freed_ports_set.into_iter().collect();

    // Phase D — git worktree prune on all known repos
    for repo_root in known_repos.values() {
        if !repo_root.join(".git").exists() {
            continue;
        }
        report.pruned_repos.push(repo_root.display().to_string());
        if !dry_run {
            if let Err(e) = git::run(repo_root, &["worktree", "prune"]) {
                report.warnings.push(format!(
                    "git worktree prune failed for {}: {e}",
                    repo_root.display()
                ));
            }
        }
    }

    Ok(report)
}

/// CLI entrypoint for `baton gc [--dry-run] [--json]`.
pub fn run_gc(home: &Path, agy_wt_root: &Path, dry_run: bool, json: bool) -> Res<i32> {
    let report = collect(home, agy_wt_root, dry_run)?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        let prefix = if report.dry_run { "[dry-run] " } else { "" };
        println!(
            "{prefix}gc: {} interrupted, {} worktrees removed, {} ports freed, {} repos pruned",
            report.interrupted_tasks.len(),
            report.removed_worktrees.len(),
            report.freed_ports.len(),
            report.pruned_repos.len(),
        );
        for task in &report.interrupted_tasks {
            println!("{prefix}  interrupted: {task}");
        }
        for task in &report.unlocked_tasks {
            println!("{prefix}  unlocked: {task}");
        }
        for wt in &report.removed_worktrees {
            println!("{prefix}  removed worktree: {wt}");
        }
        for port in &report.freed_ports {
            println!("{prefix}  freed port: {port}");
        }
        for repo in &report.pruned_repos {
            println!("{prefix}  pruned repo: {repo}");
        }
        for warn in &report.warnings {
            eprintln!("{prefix}baton gc warning: {warn}");
        }
    }
    Ok(0)
}

/// Advisory per-repository merge lock: a system file lock on
/// `$BATON_HOME/merge-locks/<fnv1a-64>.lock`, released when the file closes or the process dies.
/// The file stays: deleting it would let two processes lock two different files.
#[derive(Debug)]
pub struct RepoMergeLock {
    _file: fs::File,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Acquires an exclusive merge-queue lock for `repo_root`.
pub fn acquire_repo_merge_lock(
    home: &Path,
    repo_root: &Path,
    timeout: Duration,
) -> Res<RepoMergeLock> {
    let canon = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let hash = fnv1a_64(canon.as_os_str().as_encoded_bytes());
    let locks_dir = home.join("merge-locks");
    fs::create_dir_all(&locks_dir)?;
    let lock_path = locks_dir.join(format!("{hash:016x}.lock"));

    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(Error::new(5, "timed out waiting for repository merge lock"));
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(Duration::from_millis(100)));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    // baton 0.2.7 and older read the PID to see whether the lock is stale.
    file.set_len(0)?;
    file.write_all(format!("{}\n{}\n", std::process::id(), repo_root.display()).as_bytes())?;
    Ok(RepoMergeLock { _file: file })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebaseBackup {
    pub old_head: String,
    pub old_base_commit: String,
}

/// Rebases a task's managed worktree onto the latest commit of `meta.base_branch`.
/// On conflict or error, aborts the rebase cleanly and returns exit code 3.
pub fn rebase_task_onto_base(meta: &mut Meta) -> Res<RebaseBackup> {
    if meta.base_branch.is_empty() {
        return Err(Error::usage("cannot rebase: task has no base_branch"));
    }
    let worktree = Path::new(&meta.worktree);
    if !git::run(worktree, &["status", "--porcelain"])?
        .trim()
        .is_empty()
    {
        return Err(Error::usage(
            "task worktree has uncommitted changes; commit or fix them before rebasing",
        ));
    }

    let new_base = git::run(
        Path::new(&meta.repo_root),
        &[
            "rev-parse",
            "--verify",
            &format!("refs/heads/{}", meta.base_branch),
        ],
    )?
    .trim()
    .to_string();
    let old_head = git::run(worktree, &["rev-parse", "HEAD"])?
        .trim()
        .to_string();
    let old_base_commit = meta.base_commit.clone();

    let contains = |tip: &str, commit: &str| {
        git::run(worktree, &["merge-base", "--is-ancestor", commit, tip]).is_ok()
    };
    // A kill during the rollback leaves the new base in meta.json and the old one in the branch.
    if new_base != meta.base_commit || !contains("HEAD", &new_base) {
        // The last commit that the task has from the base branch, found in its reflog. If it was
        // amended or reset away there since, the rebase must not bring it back.
        let base_ref = format!("refs/heads/{}", meta.base_branch);
        let fork = git::run(
            worktree,
            &["merge-base", "--fork-point", &base_ref, &old_base_commit],
        )
        .unwrap_or_default();
        let fork = fork.trim();
        let removed = contains("HEAD", fork) && !contains(&new_base, fork);
        let upstream = if removed { fork } else { &new_base };
        if let Err(err) = git::run(
            worktree,
            &[
                "-c",
                "user.name=baton",
                "-c",
                "user.email=baton@localhost",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "rebase",
                "--onto",
                &new_base,
                upstream,
            ],
        ) {
            let undone = match git::run(worktree, &["rebase", "--abort"]) {
                Ok(_) => "aborted cleanly".to_string(),
                Err(abort) => format!("abort failed: {abort}"),
            };
            return Err(Error::new(
                3,
                format!(
                    "rebase onto {} failed ({undone}): {}",
                    meta.base_branch, err
                ),
            ));
        }
        meta.base_commit = new_base;
    }

    Ok(RebaseBackup {
        old_head,
        old_base_commit,
    })
}

/// Restores a task worktree and `meta.base_commit` to their pre-rebase state.
pub fn rollback_rebase(meta: &mut Meta, backup: &RebaseBackup) -> Res<()> {
    git::run(
        Path::new(&meta.worktree),
        &["reset", "--hard", &backup.old_head],
    )?;
    meta.base_commit = backup.old_base_commit.clone();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::Tokens;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "baton-gc-test-{}-{}-{n}",
                label,
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn dead_pid() -> u32 {
        let mut child = Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let _ = child.wait();
        pid
    }

    fn make_meta(
        task: &str,
        repo_root: &Path,
        worktree: &Path,
        branch: &str,
        base_branch: &str,
        base_commit: &str,
        closed: bool,
    ) -> Meta {
        serde_json::from_value(serde_json::json!({
            "task": task,
            "agent": "codex",
            "model": "gpt-5",
            "effort": "high",
            "mode": "edit",
            "type": "implement",
            "difficulty": 2,
            "base": base_branch,
            "base_commit": base_commit,
            "base_branch": base_branch,
            "repo_root": repo_root.to_string_lossy(),
            "worktree": worktree.to_string_lossy(),
            "branch": branch,
            "thread_id": null,
            "timeout": 60,
            "rounds": 0,
            "auto_fix": 1,
            "closed": closed
        }))
        .unwrap()
    }

    fn make_status(task: &str, phase: &str) -> Status {
        let now = paths::now();
        Status {
            task: task.into(),
            agent: "codex".into(),
            model: "gpt-5".into(),
            effort: "high".into(),
            phase: phase.into(),
            commands: 2,
            last: "cargo test".into(),
            files: 1,
            tests: "0/1".into(),
            tokens: Tokens {
                input: 100,
                cached: 20,
                output: 50,
                premium_requests: None,
            },
            quota: String::new(),
            started: now.saturating_sub(15),
            updated: now.saturating_sub(5),
        }
    }

    fn init_git_repo(dir: &Path) -> (String, String) {
        fs::create_dir_all(dir).unwrap();
        git::run(dir, &["init", "-b", "main"]).unwrap();
        fs::write(dir.join("shared.txt"), "line1\nline2\n").unwrap();
        fs::write(dir.join("file_a.txt"), "initial a\n").unwrap();
        fs::write(dir.join("file_b.txt"), "initial b\n").unwrap();
        git::commit(dir, "initial commit").unwrap();
        let head = git::run(dir, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        ("main".into(), head)
    }

    #[test]
    fn pid_liveness_checks_live_dead_zombie_and_legacy_cmdline() {
        assert!(!pid_alive(0));
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(dead_pid()));
        // Signalling init is not permitted, as it is for the task inside the macOS Codex sandbox.
        assert!(kill_pid_alive(1));
        assert!(!kill_pid_alive(dead_pid()));

        // On Linux, an unreaped exited child (zombie 'Z') must not be treated as alive.
        #[cfg(target_os = "linux")]
        if Path::new("/proc/self").exists() {
            let mut zombie = Command::new("/bin/true")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let zpid = zombie.id();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Ok(stat) = fs::read_to_string(format!("/proc/{zpid}/stat")) {
                    if stat
                        .rfind(')')
                        .and_then(|i| stat[i + 1..].trim_start().chars().next())
                        == Some('Z')
                    {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!pid_alive(zpid), "zombie process must report not alive");
            let _ = zombie.wait();
        }

        // Legacy fallback: empty active.lock falls back to cmdline matching ("baton" + task_id)
        // with token boundaries so prefix IDs do not false-match.
        let tmp = TempDir::new("legacy-cmdline");
        let task_dir = tmp.path().join("legacy-live-9876");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("active.lock"), "").unwrap();

        // Two commands: a shell such as macOS's bash would exec a single one and lose this cmdline.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30; : baton legacy-live-9876"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Give child a moment to exec /bin/sh with its cmdline visible.
        std::thread::sleep(Duration::from_millis(20));
        let alive_exact = task_process_alive(&task_dir, "legacy-live-9876");
        let alive_prefix = task_process_alive(&task_dir, "legacy-live-987");
        let _ = child.kill();
        let _ = child.wait();

        assert!(
            alive_exact,
            "legacy cmdline fallback should detect live task"
        );
        assert!(
            !alive_prefix,
            "prefix task ID must not falsely match longer task ID"
        );
        assert!(
            !task_process_alive(&task_dir, "legacy-live-9876"),
            "killed task should no longer appear alive"
        );
    }

    #[test]
    fn stale_running_task_self_heals_and_respects_dry_run() {
        let tmp = TempDir::new("heal");
        let home = tmp.path().join("home");
        let agy_wt = tmp.path().join("agy-wt");
        let repo = tmp.path().join("repo");
        let (base_branch, base_commit) = init_git_repo(&repo);

        // Stale crashed task (dead PID in active.lock, phase="working", no exit.json)
        let stale_id = "task-crashed-1";
        let stale_dir = home.join("tasks").join(stale_id);
        let stale_wt = home.join("wt").join(stale_id);
        fs::create_dir_all(&stale_dir).unwrap();
        fs::create_dir_all(&stale_wt).unwrap();
        let meta = make_meta(
            stale_id,
            &repo,
            &stale_wt,
            "baton/task-crashed-1",
            &base_branch,
            &base_commit,
            false,
        );
        paths::write_json(&stale_dir.join("meta.json"), &meta).unwrap();
        paths::write_json(
            &stale_dir.join("status.json"),
            &make_status(stale_id, "working"),
        )
        .unwrap();
        fs::write(stale_dir.join("active.lock"), format!("{}\n", dead_pid())).unwrap();

        // Live running task (current process PID in active.lock) must NOT be healed.
        let live_id = "task-live-1";
        let live_dir = home.join("tasks").join(live_id);
        fs::create_dir_all(&live_dir).unwrap();
        let live_meta = make_meta(
            live_id,
            &repo,
            &home.join("wt").join(live_id),
            "baton/task-live-1",
            &base_branch,
            &base_commit,
            false,
        );
        paths::write_json(&live_dir.join("meta.json"), &live_meta).unwrap();
        paths::write_json(
            &live_dir.join("status.json"),
            &make_status(live_id, "verifying"),
        )
        .unwrap();
        fs::write(
            live_dir.join("active.lock"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();

        // Port locks for both tasks.
        let ports_dir = home.join("ports");
        fs::create_dir_all(&ports_dir).unwrap();
        fs::write(
            ports_dir.join("41101.lock"),
            format!("{stale_id}\n999999\n"),
        )
        .unwrap();
        fs::write(
            ports_dir.join("41102.lock"),
            format!("{live_id}\n{}\n", std::process::id()),
        )
        .unwrap();

        // Dry run reports stale task + port but mutates nothing.
        let dry = collect(&home, &agy_wt, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.interrupted_tasks, vec![stale_id.to_string()]);
        assert_eq!(dry.freed_ports, vec![41101]);
        assert!(dry.removed_worktrees.is_empty());
        assert_eq!(
            paths::read_json::<Status>(&stale_dir.join("status.json"))
                .unwrap()
                .phase,
            "working"
        );
        assert!(stale_dir.join("active.lock").exists());
        assert!(!stale_dir.join("exit.json").exists());
        assert!(!stale_dir.join("result.json").exists());
        assert!(ports_dir.join("41101.lock").exists());

        // Real run heals stale task, preserves its worktree, frees its port, and leaves live task intact.
        let real = collect(&home, &agy_wt, false).unwrap();
        assert!(!real.dry_run);
        assert_eq!(real.interrupted_tasks, vec![stale_id.to_string()]);
        assert_eq!(real.freed_ports, vec![41101]);
        assert!(real.removed_worktrees.is_empty());

        let healed_status: Status = paths::read_json(&stale_dir.join("status.json")).unwrap();
        assert_eq!(healed_status.phase, "interrupted");
        assert!(!stale_dir.join("active.lock").exists());
        assert_eq!(
            paths::read_json::<i32>(&stale_dir.join("exit.json")).unwrap(),
            1
        );
        let healed_result: TaskResult = paths::read_json(&stale_dir.join("result.json")).unwrap();
        assert_eq!(healed_result.status, "failed");
        assert!(!healed_result.verified);
        assert!(healed_result.notes.contains("interrupted"));
        assert!(
            stale_wt.is_dir(),
            "interrupted task worktree must be preserved"
        );

        assert!(!ports_dir.join("41101.lock").exists());
        assert!(ports_dir.join("41102.lock").exists());
        assert_eq!(
            paths::read_json::<Status>(&live_dir.join("status.json"))
                .unwrap()
                .phase,
            "verifying"
        );
        assert!(live_dir.join("active.lock").exists());

        // Idempotent second run finds nothing new to heal.
        let again = collect(&home, &agy_wt, false).unwrap();
        assert!(again.interrupted_tasks.is_empty());
        assert!(again.freed_ports.is_empty());
    }

    #[test]
    fn reclaims_closed_and_orphan_worktrees_preserves_open_and_prunes_repo() {
        let tmp = TempDir::new("worktrees");
        let home = tmp.path().join("home");
        let agy_wt = tmp.path().join("agy-wt");
        let repo = tmp.path().join("repo");
        let (base_branch, base_commit) = init_git_repo(&repo);

        fs::create_dir_all(home.join("wt")).unwrap();
        fs::create_dir_all(&agy_wt).unwrap();
        fs::create_dir_all(home.join("tasks")).unwrap();
        fs::create_dir_all(home.join("ports")).unwrap();

        // 1. Closed task with leftover worktree under $BATON_HOME/wt
        let closed_id = "task-closed-wt";
        let closed_wt = home.join("wt").join(closed_id);
        git::run(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "baton/task-closed-wt",
                &closed_wt.to_string_lossy(),
                &base_commit,
            ],
        )
        .unwrap();
        let closed_dir = home.join("tasks").join(closed_id);
        fs::create_dir_all(&closed_dir).unwrap();
        paths::write_json(
            &closed_dir.join("meta.json"),
            &make_meta(
                closed_id,
                &repo,
                &closed_wt,
                "baton/task-closed-wt",
                &base_branch,
                &base_commit,
                true,
            ),
        )
        .unwrap();
        fs::write(
            home.join("ports").join("41201.lock"),
            format!("{closed_id}\n{}\n", dead_pid()),
        )
        .unwrap();

        // 2. Orphan worktree under agy_wt_root (no meta.json at all)
        let orphan_id = "task-orphan-wt";
        let orphan_wt = agy_wt.join(orphan_id);
        git::run(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "baton/task-orphan-wt",
                &orphan_wt.to_string_lossy(),
                &base_commit,
            ],
        )
        .unwrap();
        fs::write(
            home.join("ports").join("41202.lock"),
            format!("{orphan_id}\n{}\n", dead_pid()),
        )
        .unwrap();

        // 3. Open (unaccepted) task worktree — MUST BE PRESERVED
        let open_id = "task-open-wt";
        let open_wt = home.join("wt").join(open_id);
        git::run(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "baton/task-open-wt",
                &open_wt.to_string_lossy(),
                &base_commit,
            ],
        )
        .unwrap();
        let open_dir = home.join("tasks").join(open_id);
        fs::create_dir_all(&open_dir).unwrap();
        paths::write_json(
            &open_dir.join("meta.json"),
            &make_meta(
                open_id,
                &repo,
                &open_wt,
                "baton/task-open-wt",
                &base_branch,
                &base_commit,
                false,
            ),
        )
        .unwrap();
        paths::write_json(&open_dir.join("status.json"), &make_status(open_id, "done")).unwrap();
        paths::write_json(&open_dir.join("exit.json"), &0_i32).unwrap();
        fs::write(
            home.join("ports").join("41203.lock"),
            format!("{open_id}\n{}\n", dead_pid()),
        )
        .unwrap();

        // 4. Interrupted task worktree — MUST BE PRESERVED
        let intr_id = "task-interrupted-wt";
        let intr_wt = agy_wt.join(intr_id);
        git::run(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "baton/task-interrupted-wt",
                &intr_wt.to_string_lossy(),
                &base_commit,
            ],
        )
        .unwrap();
        let intr_dir = home.join("tasks").join(intr_id);
        fs::create_dir_all(&intr_dir).unwrap();
        paths::write_json(
            &intr_dir.join("meta.json"),
            &make_meta(
                intr_id,
                &repo,
                &intr_wt,
                "baton/task-interrupted-wt",
                &base_branch,
                &base_commit,
                false,
            ),
        )
        .unwrap();
        paths::write_json(
            &intr_dir.join("status.json"),
            &make_status(intr_id, "interrupted"),
        )
        .unwrap();

        // 5. Manually deleted worktree so `git worktree prune` has stale metadata to clean.
        let ghost_wt = tmp.path().join("ghost-wt");
        git::run(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "baton/ghost-wt",
                &ghost_wt.to_string_lossy(),
                &base_commit,
            ],
        )
        .unwrap();
        fs::remove_dir_all(&ghost_wt).unwrap();
        assert!(repo.join(".git/worktrees/ghost-wt").is_dir());

        // Dry run predicts the exact same worktrees, ports, and repos without mutating anything.
        let dry = collect(&home, &agy_wt, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.removed_worktrees.len(), 2);
        assert_eq!(dry.freed_ports, vec![41201, 41202]);
        assert_eq!(dry.pruned_repos, vec![repo.display().to_string()]);
        assert!(closed_wt.is_dir());
        assert!(orphan_wt.is_dir());
        assert!(home.join("ports/41201.lock").exists());
        assert!(home.join("ports/41202.lock").exists());
        assert!(repo.join(".git/worktrees/ghost-wt").is_dir());

        let report = collect(&home, &agy_wt, false).unwrap();
        assert_eq!(report.removed_worktrees, dry.removed_worktrees);
        assert!(report
            .removed_worktrees
            .contains(&closed_wt.display().to_string()));
        assert!(report
            .removed_worktrees
            .contains(&orphan_wt.display().to_string()));
        assert!(!closed_wt.exists());
        assert!(!orphan_wt.exists());
        assert!(open_wt.is_dir());
        assert!(intr_wt.is_dir());

        assert_eq!(report.freed_ports, vec![41201, 41202]);
        assert!(!home.join("ports/41201.lock").exists());
        assert!(!home.join("ports/41202.lock").exists());
        assert!(home.join("ports/41203.lock").exists());

        assert_eq!(report.pruned_repos, vec![repo.display().to_string()]);
        assert!(!repo.join(".git/worktrees/ghost-wt").exists());
        assert!(
            report.warnings.is_empty(),
            "warnings: {:?}",
            report.warnings
        );

        // Smoke-test run_gc formatting and JSON mode.
        assert_eq!(run_gc(&home, &agy_wt, true, true).unwrap(), 0);
        assert_eq!(run_gc(&home, &agy_wt, true, false).unwrap(), 0);
    }

    #[test]
    fn repo_merge_lock_mutual_exclusion_and_stale_reclaim() {
        let tmp = TempDir::new("merge-lock");
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        // First acquire succeeds; second concurrent acquire via non-canonical alias times out (code 5).
        let lock1 = acquire_repo_merge_lock(&home, &repo, Duration::from_secs(1)).unwrap();
        let canon = fs::canonicalize(&repo).unwrap();
        let hash = fnv1a_64(canon.as_os_str().as_encoded_bytes());
        let lock_path = home.join(format!("merge-locks/{hash:016x}.lock"));
        assert!(lock_path.is_file());

        let repo_alias = repo.join(".");
        let err = acquire_repo_merge_lock(&home, &repo_alias, Duration::from_millis(120))
            .expect_err("second acquire while held must time out");
        assert_eq!(err.code, 5);
        assert!(err.message.contains("merge lock"));

        // Dropping lock1 from another thread unblocks a waiting acquirer cleanly.
        let home_clone = home.clone();
        let repo_clone = repo.clone();
        let waiter = std::thread::spawn(move || {
            acquire_repo_merge_lock(&home_clone, &repo_clone, Duration::from_secs(2))
        });
        std::thread::sleep(Duration::from_millis(120));
        drop(lock1);
        let handoff_lock = waiter.join().unwrap().unwrap();
        assert!(acquire_repo_merge_lock(&home, &repo, Duration::ZERO).is_err());
        drop(handoff_lock);

        // A file left by a dead process does not block, whatever it says.
        let stale_pid = dead_pid();
        fs::write(&lock_path, format!("{stale_pid}\n{}\n", repo.display())).unwrap();

        // Not ZERO: a child forked by another test holds the open file until it execs.
        let lock2 = acquire_repo_merge_lock(&home, &repo, Duration::from_secs(1)).unwrap();
        let contents = fs::read_to_string(&lock_path).unwrap();
        assert_eq!(
            contents,
            format!("{}\n{}\n", std::process::id(), repo.display())
        );
        drop(lock2);
        drop(acquire_repo_merge_lock(&home, &repo, Duration::from_secs(1)).unwrap());
    }

    #[test]
    fn repo_merge_lock_has_one_holder_after_a_crash() {
        let tmp = TempDir::new("merge-lock-race");
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        drop(acquire_repo_merge_lock(&home, &repo, Duration::ZERO).unwrap());
        let canon = fs::canonicalize(&repo).unwrap();
        let hash = fnv1a_64(canon.as_os_str().as_encoded_bytes());
        let lock_path = home.join(format!("merge-locks/{hash:016x}.lock"));
        let stale = format!("{}\n{}\n", dead_pid(), repo.display());

        for round in 0..500 {
            fs::write(&lock_path, &stale).unwrap();
            let start = std::sync::Barrier::new(4);
            let held: Vec<_> = std::thread::scope(|scope| {
                let waiters: Vec<_> = (0..4)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            acquire_repo_merge_lock(&home, &repo, Duration::ZERO).ok()
                        })
                    })
                    .collect();
                waiters
                    .into_iter()
                    .filter_map(|w| w.join().unwrap())
                    .collect()
            });
            assert!(held.len() < 2, "{} holders in round {round}", held.len());
        }
    }

    #[test]
    fn rebase_task_onto_base_clean_conflict_abort_and_rollback() {
        let tmp = TempDir::new("rebase");
        let repo = tmp.path().join("repo");
        let (base_branch, initial_commit) = init_git_repo(&repo);

        // Two parallel worktrees branched from initial_commit:
        // - wt1 edits file_a.txt AND shared.txt, then gets merged onto main.
        // - wt2_clean edits file_b.txt (disjoint -> clean rebase + rollback test).
        // - wt3_conflict edits shared.txt on the same lines (conflict -> clean --abort test).
        let wt1 = tmp.path().join("wt1");
        let wt2 = tmp.path().join("wt2-clean");
        let wt3 = tmp.path().join("wt3-conflict");

        for (branch, wt) in [("baton/t1", &wt1), ("baton/t2", &wt2), ("baton/t3", &wt3)] {
            git::run(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-b",
                    branch,
                    &wt.to_string_lossy(),
                    &initial_commit,
                ],
            )
            .unwrap();
        }

        // Worktree 1 commits changes and merges into main, advancing refs/heads/main.
        fs::write(wt1.join("file_a.txt"), "updated by task 1\n").unwrap();
        fs::write(wt1.join("shared.txt"), "task 1 line1\ntask 1 line2\n").unwrap();
        git::commit(&wt1, "task 1 changes").unwrap();
        git::run(&repo, &["merge", "--ff-only", "baton/t1"]).unwrap();
        let new_main = git::run(&repo, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        assert_ne!(new_main, initial_commit);

        // Worktree 2 edits disjoint file_b.txt -> clean rebase onto new_main.
        fs::write(wt2.join("file_b.txt"), "updated by task 2\n").unwrap();
        git::commit(&wt2, "task 2 disjoint change").unwrap();
        let wt2_old_head = git::run(&wt2, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();

        let mut meta2 = make_meta(
            "t2",
            &repo,
            &wt2,
            "baton/t2",
            &base_branch,
            &initial_commit,
            false,
        );
        // Dirty worktree is rejected before attempting rebase.
        fs::write(wt2.join("untracked.tmp"), "dirty\n").unwrap();
        let dirty_err =
            rebase_task_onto_base(&mut meta2).expect_err("dirty worktree must be rejected");
        assert_eq!(dirty_err.code, 2);
        fs::remove_file(wt2.join("untracked.tmp")).unwrap();

        let backup = rebase_task_onto_base(&mut meta2).unwrap();
        assert_eq!(backup.old_head, wt2_old_head);
        assert_eq!(backup.old_base_commit, initial_commit);
        assert_eq!(meta2.base_commit, new_main);

        // Second rebase when base_commit == refs/heads/main is a clean no-op.
        let head_after_rebase = git::run(&wt2, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let noop_backup = rebase_task_onto_base(&mut meta2).unwrap();
        assert_eq!(noop_backup.old_head, head_after_rebase);
        assert_eq!(noop_backup.old_base_commit, new_main);
        assert_eq!(
            git::run(&wt2, &["rev-parse", "HEAD"]).unwrap().trim(),
            head_after_rebase
        );

        let wt2_rebased_head = git::run(&wt2, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        assert_ne!(wt2_rebased_head, wt2_old_head);
        let wt2_parent = git::run(&wt2, &["rev-parse", "HEAD^"])
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(wt2_parent, new_main);
        assert_eq!(
            fs::read_to_string(wt2.join("file_a.txt")).unwrap(),
            "updated by task 1\n"
        );
        assert_eq!(
            fs::read_to_string(wt2.join("file_b.txt")).unwrap(),
            "updated by task 2\n"
        );

        // Rollback restores exact pre-rebase HEAD, working tree, and base_commit.
        rollback_rebase(&mut meta2, &backup).unwrap();
        assert_eq!(
            git::run(&wt2, &["rev-parse", "HEAD"]).unwrap().trim(),
            wt2_old_head
        );
        assert_eq!(meta2.base_commit, initial_commit);
        assert_eq!(
            fs::read_to_string(wt2.join("file_a.txt")).unwrap(),
            "initial a\n"
        );

        // A kill during the rollback leaves the new base recorded: the task is rebased again.
        meta2.base_commit = new_main.clone();
        rebase_task_onto_base(&mut meta2).unwrap();
        assert_eq!(
            git::run(&wt2, &["rev-parse", "HEAD^"]).unwrap().trim(),
            new_main
        );

        // Worktree 3 edits shared.txt conflictingly -> rebase fails with code 3 and aborts cleanly.
        fs::write(wt3.join("shared.txt"), "task 3 conflict line1\nline2\n").unwrap();
        git::commit(&wt3, "task 3 conflicting change").unwrap();
        let wt3_old_head = git::run(&wt3, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();

        let mut meta3 = make_meta(
            "t3",
            &repo,
            &wt3,
            "baton/t3",
            &base_branch,
            &initial_commit,
            false,
        );
        let conflict_err =
            rebase_task_onto_base(&mut meta3).expect_err("conflicting rebase must fail");
        assert_eq!(conflict_err.code, 3);
        assert!(conflict_err.message.contains("aborted cleanly"));
        assert_eq!(meta3.base_commit, initial_commit);
        assert_eq!(
            git::run(&wt3, &["rev-parse", "HEAD"]).unwrap().trim(),
            wt3_old_head
        );
        assert!(
            git::run(&wt3, &["status", "--porcelain"])
                .unwrap()
                .trim()
                .is_empty(),
            "worktree must be completely clean after rebase --abort"
        );
        let rebase_merge = git::run(&wt3, &["rev-parse", "--git-path", "rebase-merge"])
            .unwrap()
            .trim()
            .to_string();
        let rebase_merge_path = if Path::new(&rebase_merge).is_absolute() {
            PathBuf::from(&rebase_merge)
        } else {
            wt3.join(&rebase_merge)
        };
        assert!(
            !rebase_merge_path.exists(),
            "no leftover rebase-merge state should remain after abort"
        );
    }
}
