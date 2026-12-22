//! Paseo-inspired worktree environment hot-mount, lifecycle hooks, and collision-free port isolation.
use crate::{git, paths, process, Error, Res};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fmt, fs,
    io::{self, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const DEFAULT_PORT_BASE: u16 = 41000;
const PORT_MIN: u16 = 10240;
const PORT_MAX_BASE: u16 = 49000;
const PORT_MAX: u16 = 49999;
const PORT_PROBE_LIMIT: u64 = 256;
const SETUP_TIMEOUT: Duration = Duration::from_secs(120);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const ENV_FILE: &str = "worktree_env.json";
// Ignored names that a build or test run recreates. Not build/ or dist/: those can hold results.
const BUILD_OUTPUT: [&str; 13] = [
    "target",
    "node_modules",
    ".venv",
    "venv",
    ".lake",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".ipynb_checkpoints",
    ".hypothesis",
    ".coverage",
    ".DS_Store",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeConfig {
    #[serde(default)]
    pub symlinks: Vec<String>,
    #[serde(default)]
    pub copy_files: Vec<String>,
    // Off by default: with a shared target/ the base repository runs the worker's binaries.
    #[serde(default)]
    pub share_cargo_target: bool,
    #[serde(default)]
    pub setup: Vec<String>,
    #[serde(default)]
    pub teardown: Vec<String>,
    #[serde(default)]
    pub port_base: Option<u16>,
    #[serde(skip)]
    pub explicit_config: bool,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            symlinks: vec![".venv".into(), "node_modules".into()],
            copy_files: Vec::new(),
            share_cargo_target: false,
            setup: Vec::new(),
            teardown: Vec::new(),
            port_base: None,
            explicit_config: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedEnv {
    pub port: u16,
    #[serde(default)]
    pub envs: Vec<(String, String)>,
    #[serde(default)]
    pub created_symlinks: Vec<String>,
    #[serde(default)]
    pub copied_files: Vec<String>,
}

pub fn load_config(repo_root: &Path) -> Res<WorktreeConfig> {
    let baton_dir = repo_root.join(".baton");
    let json_path = baton_dir.join("worktree.json");
    if json_path.is_file() {
        let raw = fs::read_to_string(&json_path)
            .map_err(|e| Error::usage(format!("{}: {e}", json_path.display())))?;
        let mut cfg: WorktreeConfig = serde_json::from_str(&raw)
            .map_err(|e| Error::usage(format!("{}: {e}", json_path.display())))?;
        cfg.explicit_config = true;
        return Ok(cfg);
    }

    let toml_path = baton_dir.join("worktree.toml");
    if toml_path.is_file() {
        let raw = fs::read_to_string(&toml_path)
            .map_err(|e| Error::usage(format!("{}: {e}", toml_path.display())))?;
        return parse_toml(&raw).map_err(|e| Error::usage(format!("{}: {e}", toml_path.display())));
    }

    Ok(WorktreeConfig::default())
}

pub fn validate_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\0') || rel.starts_with('/') || rel.starts_with('\\') {
        return false;
    }
    let trimmed = rel.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." || seg == ".git" {
            return false;
        }
    }
    true
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x00000100000001b3);
    }
    hash
}

pub fn allocate_port(baton_home: &Path, task_id: &str, port_base: Option<u16>) -> Res<u16> {
    let base = port_base
        .unwrap_or(DEFAULT_PORT_BASE)
        .clamp(PORT_MIN, PORT_MAX_BASE);
    let span = u64::from(PORT_MAX - base) + 1;
    let start = fnv1a_64(task_id.as_bytes()) % span;
    let ports_dir = baton_home.join("ports");
    fs::create_dir_all(&ports_dir)?;
    let pid = std::process::id();

    for step in 0..PORT_PROBE_LIMIT {
        let port = base + ((start + step) % span) as u16;
        let lock_path = ports_dir.join(format!("{port}.lock"));
        let mut file = match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };

        if let Err(e) = write!(file, "{task_id}\n{pid}\n") {
            drop(file);
            let _ = fs::remove_file(&lock_path);
            return Err(e.into());
        }
        drop(file);

        // Confirm no external process is currently listening on 127.0.0.1:port.
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => {
                drop(listener);
                return Ok(port);
            }
            Err(_) => {
                let _ = fs::remove_file(&lock_path);
            }
        }
    }

    Err(Error::new(
        1,
        format!("no free port available in [{base}, {PORT_MAX}] after {PORT_PROBE_LIMIT} probes"),
    ))
}

pub fn release_port(baton_home: &Path, task_id: &str, port: Option<u16>) -> Vec<u16> {
    let ports_dir = baton_home.join("ports");
    let mut freed = Vec::new();

    if let Some(p) = port {
        let lock_path = ports_dir.join(format!("{p}.lock"));
        if let Ok(content) = fs::read_to_string(&lock_path) {
            let owner = content.lines().next().unwrap_or("").trim();
            if (owner.is_empty() || owner == task_id) && fs::remove_file(&lock_path).is_ok() {
                freed.push(p);
            }
        }
        return freed;
    }

    if task_id.is_empty() {
        return freed;
    }

    let Ok(entries) = fs::read_dir(&ports_dir) else {
        return freed;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".lock") else {
            continue;
        };
        let Ok(p) = stem.parse::<u16>() else {
            continue;
        };
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let owner = content.lines().next().unwrap_or("").trim();
        if owner == task_id && fs::remove_file(&path).is_ok() {
            freed.push(p);
        }
    }
    freed.sort_unstable();
    freed
}

pub fn prepare(
    baton_home: &Path,
    task_dir: &Path,
    repo_root: &Path,
    worktree: &Path,
    task_id: &str,
) -> Res<PreparedEnv> {
    let cfg = load_config(repo_root)?;
    let port = allocate_port(baton_home, task_id, cfg.port_base)?;
    match prepare_with_port(&cfg, task_dir, repo_root, worktree, task_id, port) {
        Ok(prepared) => Ok(prepared),
        Err(err) => {
            release_port(baton_home, task_id, Some(port));
            Err(err)
        }
    }
}

fn prepare_with_port(
    cfg: &WorktreeConfig,
    task_dir: &Path,
    repo_root: &Path,
    worktree: &Path,
    task_id: &str,
    port: u16,
) -> Res<PreparedEnv> {
    let abs_repo_root = absolute_path(repo_root)?;
    let mut created_symlinks = Vec::new();
    let mut copied_files = Vec::new();

    for raw in &cfg.symlinks {
        if !validate_rel_path(raw) {
            continue;
        }
        let rel = raw.trim_end_matches('/');
        let src = abs_repo_root.join(rel);
        let dst = worktree.join(rel);
        if !src.exists() && fs::symlink_metadata(&src).is_err() {
            continue;
        }
        if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
            continue;
        }
        if !cfg.explicit_config && !git_is_ignored(repo_root, rel) {
            continue;
        }
        if !cfg.explicit_config && rel == ".venv" && venv_imports_repo(&src, &abs_repo_root) {
            eprintln!(
                "baton: .venv is not linked into the worktree: it has an editable install of this repository, so tests would import the base code. Set `setup` or `symlinks` in .baton/worktree.toml."
            );
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(&src, &dst)?;
        created_symlinks.push(rel.to_string());
    }

    for raw in &cfg.copy_files {
        if !validate_rel_path(raw) {
            continue;
        }
        let rel = raw.trim_end_matches('/');
        let src = abs_repo_root.join(rel);
        let dst = worktree.join(rel);
        if !src.is_file() {
            continue;
        }
        if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&src, &dst)?;
        copied_files.push(rel.to_string());
    }

    let mut envs = vec![
        ("BATON_PORT".to_string(), port.to_string()),
        ("BATON_URL".to_string(), format!("http://127.0.0.1:{port}")),
        ("BATON_WORKTREE".to_string(), worktree.display().to_string()),
        (
            "BATON_REPO_ROOT".to_string(),
            repo_root.display().to_string(),
        ),
        ("BATON_TASK".to_string(), task_id.to_string()),
    ];
    if cfg.share_cargo_target
        && repo_root.join("Cargo.toml").is_file()
        && repo_root.join("target").is_dir()
    {
        envs.push((
            "CARGO_TARGET_DIR".to_string(),
            abs_repo_root.join("target").display().to_string(),
        ));
    }

    let prepared = PreparedEnv {
        port,
        envs,
        created_symlinks,
        copied_files,
    };

    fs::create_dir_all(task_dir)?;
    paths::write_json(&task_dir.join(ENV_FILE), &prepared)?;

    for cmd in &cfg.setup {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", cmd]).current_dir(worktree);
        for (k, v) in &prepared.envs {
            command.env(k, v);
        }
        process::capture(&mut command, SETUP_TIMEOUT)
            .map_err(|e| Error::new(e.code, format!("worktree setup hook '{cmd}' failed: {e}")))?;
    }

    Ok(prepared)
}

pub fn load_prepared(task_dir: &Path) -> Option<PreparedEnv> {
    paths::read_json(&task_dir.join(ENV_FILE)).ok()
}

pub fn injected_paths(task_dir: &Path) -> BTreeSet<String> {
    let Some(prepared) = load_prepared(task_dir) else {
        return BTreeSet::new();
    };
    prepared
        .created_symlinks
        .into_iter()
        .chain(prepared.copied_files)
        .map(|p| p.trim_end_matches('/').to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// With `repo_root`, a copied file that differs from the one there stays: somebody edited it.
pub fn strip_injected_symlinks(
    task_dir: &Path,
    worktree: &Path,
    repo_root: Option<&Path>,
) -> Res<()> {
    let Some(prepared) = load_prepared(task_dir) else {
        return Ok(());
    };

    for raw in &prepared.created_symlinks {
        if !validate_rel_path(raw) {
            continue;
        }
        let rel = raw.trim_end_matches('/');
        let path = worktree.join(rel);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                fs::remove_file(&path)?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }

    for raw in &prepared.copied_files {
        if !validate_rel_path(raw) {
            continue;
        }
        let rel = raw.trim_end_matches('/');
        let path = worktree.join(rel);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => {
                if repo_root.is_none_or(|root| is_unchanged_copy(root, worktree, rel))
                    && !git_is_tracked(worktree, rel)
                    && !git_is_ignored(worktree, rel)
                {
                    fs::remove_file(&path)?;
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }

    Ok(())
}

pub fn restore_injected_symlinks(task_dir: &Path, repo_root: &Path, worktree: &Path) -> Res<()> {
    let Some(prepared) = load_prepared(task_dir) else {
        return Ok(());
    };
    let abs_repo_root = absolute_path(repo_root)?;

    for raw in &prepared.created_symlinks {
        if !validate_rel_path(raw) {
            continue;
        }
        let rel = raw.trim_end_matches('/');
        let src = abs_repo_root.join(rel);
        let dst = worktree.join(rel);
        if (!src.exists() && fs::symlink_metadata(&src).is_err())
            || dst.exists()
            || fs::symlink_metadata(&dst).is_ok()
        {
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(&src, &dst)?;
    }

    for raw in &prepared.copied_files {
        if !validate_rel_path(raw) {
            continue;
        }
        let rel = raw.trim_end_matches('/');
        let src = abs_repo_root.join(rel);
        let dst = worktree.join(rel);
        if !src.is_file() || dst.exists() || fs::symlink_metadata(&dst).is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&src, &dst)?;
    }

    Ok(())
}

pub fn teardown(
    baton_home: &Path,
    task_dir: &Path,
    repo_root: &Path,
    worktree: &Path,
    task_id: &str,
) -> Vec<u16> {
    let prepared = load_prepared(task_dir);

    if let Ok(cfg) = load_config(repo_root) {
        if !cfg.teardown.is_empty() && worktree.is_dir() {
            let fallback_envs;
            let envs: &[(String, String)] = match &prepared {
                Some(prep) => &prep.envs,
                None => {
                    fallback_envs = vec![
                        ("BATON_WORKTREE".to_string(), worktree.display().to_string()),
                        (
                            "BATON_REPO_ROOT".to_string(),
                            repo_root.display().to_string(),
                        ),
                        ("BATON_TASK".to_string(), task_id.to_string()),
                    ];
                    &fallback_envs
                }
            };
            for cmd in &cfg.teardown {
                let mut command = Command::new("/bin/sh");
                command.args(["-c", cmd]).current_dir(worktree);
                for (k, v) in envs {
                    command.env(k, v);
                }
                let _ = process::capture(&mut command, TEARDOWN_TIMEOUT);
            }
        }
    }

    let port = prepared.as_ref().map(|p| p.port).filter(|&p| p != 0);
    let freed = release_port(baton_home, task_id, port);
    if !freed.is_empty() || port.is_none() {
        freed
    } else {
        release_port(baton_home, task_id, None)
    }
}

fn absolute_path(path: &Path) -> Res<PathBuf> {
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    })
}

/// True when a package in `venv` is an editable install from inside `repo_root` (PEP 610).
fn venv_imports_repo(venv: &Path, repo_root: &Path) -> bool {
    let entries = |dir: PathBuf| fs::read_dir(dir).into_iter().flatten().flatten();
    let root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    entries(venv.join("lib"))
        .flat_map(|python| entries(python.path().join("site-packages")))
        .filter_map(|package| fs::read(package.path().join("direct_url.json")).ok())
        .filter_map(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .filter(|origin| origin["dir_info"]["editable"] == true)
        .any(|origin| {
            let url = origin["url"].as_str().unwrap_or_default();
            // A path that cannot be resolved counts as inside: a missing link fails loudly.
            fs::canonicalize(url.trim_start_matches("file://"))
                .map_or(true, |source| source.starts_with(&root))
        })
}

fn is_unchanged_copy(repo_root: &Path, worktree: &Path, rel: &str) -> bool {
    fs::read(worktree.join(rel))
        .is_ok_and(|copy| fs::read(repo_root.join(rel)).is_ok_and(|source| copy == source))
}

/// Files left in the worktree after a merge, without build output and unchanged copied files.
pub fn unmerged_files(task_dir: &Path, repo_root: &Path, worktree: &Path) -> Res<Vec<String>> {
    let mut injected = injected_paths(task_dir);
    // A copy that changed, or a folder in place of a link, is the worker's.
    injected.retain(|path| is_unchanged_copy(repo_root, worktree, path));
    // Of a repository made inside the worktree, only the commit id is merged.
    let tracked = git::run(worktree, &["ls-files", "--stage", "-z"])?;
    let nested = tracked
        .split('\0')
        .filter(|entry| entry.starts_with("160000 "))
        .filter_map(|entry| Some(entry.split_once('\t')?.1))
        .filter(|path| worktree.join(path).join(".git").is_dir());
    // With status.showUntrackedFiles=no git would list no ignored files either.
    let status = git::run(
        worktree,
        &["status", "--porcelain", "--ignored", "--untracked-files=normal", "--no-renames", "-z"],
    )?;
    // git names an ignored folder instead of the copied files in it.
    let only_copies = |folder: &str| {
        injected.iter().any(|copy| copy.starts_with(folder))
            && git::run(worktree, &["ls-files", "--others", "-z", "--", folder])
                .is_ok_and(|files| files.split('\0').all(|f| f.is_empty() || injected.contains(f)))
    };
    Ok(status
        .split('\0')
        .filter_map(|entry| entry.get(3..))
        .filter(|path| !path.ends_with('/') || !only_copies(path))
        .filter(|path| {
            let path = path.trim_end_matches('/');
            let name = path.rsplit('/').next().unwrap_or(path);
            !injected.contains(path)
                && !BUILD_OUTPUT.contains(&name)
                && ![".pyc", ".o", ".so", ".egg-info"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        })
        .chain(nested)
        .map(String::from)
        .collect())
}

fn git_is_ignored(cwd: &Path, rel: &str) -> bool {
    Command::new("git")
        .current_dir(cwd)
        .args(["check-ignore", "-q", "--", rel])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn git_is_tracked(cwd: &Path, rel: &str) -> bool {
    Command::new("git")
        .current_dir(cwd)
        .args(["ls-files", "--error-unmatch", "--", rel])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn parse_toml(src: &str) -> Res<WorktreeConfig> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    TomlParser { src, pos: 0 }.parse()
}

struct TomlParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> TomlParser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn line_num(&self) -> usize {
        self.src[..self.pos].bytes().filter(|&b| b == b'\n').count() + 1
    }

    fn err(&self, msg: impl fmt::Display) -> Error {
        Error::usage(format!("line {}: {msg}", self.line_num()))
    }

    fn skip_hspace(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
    }

    fn skip_comment(&mut self) {
        if self.peek() == Some('#') {
            while let Some(ch) = self.peek() {
                if ch == '\n' {
                    break;
                }
                self.bump();
            }
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while matches!(self.peek(), Some(' ' | '\t' | '\r' | '\n')) {
                self.bump();
            }
            if self.peek() == Some('#') {
                self.skip_comment();
            } else {
                break;
            }
        }
    }

    fn expect_line_end(&mut self) -> Res<()> {
        self.skip_hspace();
        self.skip_comment();
        match self.peek() {
            None => Ok(()),
            Some('\n') => {
                self.bump();
                Ok(())
            }
            Some('\r') => {
                self.bump();
                if self.peek() == Some('\n') {
                    self.bump();
                }
                Ok(())
            }
            Some(ch) => Err(self.err(format!("unexpected trailing character '{ch}'"))),
        }
    }

    fn parse(&mut self) -> Res<WorktreeConfig> {
        let mut cfg = WorktreeConfig {
            symlinks: Vec::new(),
            copy_files: Vec::new(),
            share_cargo_target: false,
            setup: Vec::new(),
            teardown: Vec::new(),
            port_base: None,
            explicit_config: true,
        };

        loop {
            self.skip_ws_and_comments();
            let Some(ch) = self.peek() else {
                break;
            };
            if ch == '[' {
                self.parse_table_header()?;
                continue;
            }
            let key = self.parse_key()?;
            self.skip_hspace();
            if self.peek() != Some('=') {
                return Err(self.err(format!("expected '=' after key '{key}'")));
            }
            self.bump();
            self.skip_hspace();
            match key {
                "symlinks" => cfg.symlinks = self.parse_string_array()?,
                "copy_files" => cfg.copy_files = self.parse_string_array()?,
                "setup" => cfg.setup = self.parse_string_array()?,
                "teardown" => cfg.teardown = self.parse_string_array()?,
                "share_cargo_target" => cfg.share_cargo_target = self.parse_bool()?,
                "port_base" => cfg.port_base = Some(self.parse_u16()?),
                other => return Err(self.err(format!("unknown key '{other}'"))),
            }
            self.expect_line_end()?;
        }

        Ok(cfg)
    }

    fn parse_table_header(&mut self) -> Res<()> {
        self.bump(); // '['
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch == ']' || ch == '\n' || ch == '\r' {
                break;
            }
            self.bump();
        }
        let header = self.src[start..self.pos].trim();
        if self.peek() != Some(']') {
            return Err(self.err("unterminated table header"));
        }
        self.bump(); // ']'
        if header != "worktree" {
            return Err(self.err(format!("unsupported table header '[{header}]'")));
        }
        self.expect_line_end()
    }

    fn parse_key(&mut self) -> Res<&'a str> {
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                self.bump();
            } else {
                break;
            }
        }
        let key = &self.src[start..self.pos];
        if key.is_empty() {
            let found = self
                .peek()
                .map(|c| format!("'{c}'"))
                .unwrap_or_else(|| "EOF".into());
            return Err(self.err(format!("expected key, found {found}")));
        }
        Ok(key)
    }

    fn parse_string(&mut self) -> Res<String> {
        match self.peek() {
            Some('"') => self.parse_double_quoted(),
            Some('\'') => self.parse_single_quoted(),
            Some(ch) => Err(self.err(format!("expected string, found '{ch}'"))),
            None => Err(self.err("expected string, found EOF")),
        }
    }

    fn parse_double_quoted(&mut self) -> Res<String> {
        self.bump(); // '"'
        let mut out = String::new();
        loop {
            match self.bump() {
                None | Some('\n') | Some('\r') => {
                    return Err(self.err("unterminated double-quoted string"));
                }
                Some('"') => return Ok(out),
                Some('\\') => match self.bump() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('b') => out.push('\u{0008}'),
                    Some('f') => out.push('\u{000c}'),
                    Some(esc) => return Err(self.err(format!("unsupported escape '\\{esc}'"))),
                    None => return Err(self.err("unterminated escape sequence")),
                },
                Some(ch) => out.push(ch),
            }
        }
    }

    fn parse_single_quoted(&mut self) -> Res<String> {
        self.bump(); // '\''
        let mut out = String::new();
        loop {
            match self.bump() {
                None | Some('\n') | Some('\r') => {
                    return Err(self.err("unterminated literal string"));
                }
                Some('\'') => return Ok(out),
                Some(ch) => out.push(ch),
            }
        }
    }

    fn parse_string_array(&mut self) -> Res<Vec<String>> {
        if self.peek() != Some('[') {
            return Err(self.err("expected '[' for array value"));
        }
        self.bump(); // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek() == Some(']') {
                self.bump();
                return Ok(items);
            }
            items.push(self.parse_string()?);
            self.skip_ws_and_comments();
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some(']') => {
                    self.bump();
                    return Ok(items);
                }
                Some(ch) => {
                    return Err(self.err(format!("expected ',' or ']' in array, found '{ch}'")));
                }
                None => return Err(self.err("unterminated array")),
            }
        }
    }

    fn parse_bool(&mut self) -> Res<bool> {
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                self.bump();
            } else {
                break;
            }
        }
        match &self.src[start..self.pos] {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err(self.err(format!("expected boolean (true|false), found '{other}'"))),
        }
    }

    fn parse_u16(&mut self) -> Res<u16> {
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() || ch == '#' {
                break;
            }
            self.bump();
        }
        let raw = &self.src[start..self.pos];
        if raw.is_empty()
            || raw.starts_with('_')
            || raw.ends_with('_')
            || raw.contains("__")
            || !raw.bytes().all(|b| b.is_ascii_digit() || b == b'_')
        {
            return Err(self.err(format!("invalid u16 integer '{raw}'")));
        }
        let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
        cleaned
            .parse::<u16>()
            .map_err(|e| self.err(format!("invalid port_base '{raw}': {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "baton-wt-env-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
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

    fn init_git_repo(repo: &Path, gitignore: Option<&str>) {
        fs::create_dir_all(repo).expect("create repo dir");
        git::run(repo, &["init"]).expect("git init");
        fs::write(repo.join("README.md"), "hello\n").expect("write README");
        if let Some(ignore) = gitignore {
            fs::write(repo.join(".gitignore"), ignore).expect("write .gitignore");
        }
        git::commit(repo, "initial").expect("initial commit");
    }

    fn add_worktree(repo: &Path, wt: &Path, branch: &str) {
        let wt_str = wt.to_string_lossy().into_owned();
        git::run(repo, &["worktree", "add", "-b", branch, &wt_str, "HEAD"]).expect("worktree add");
    }

    #[test]
    fn load_config_defaults_when_missing() {
        let tmp = TempDir::new("defaults");
        let cfg = load_config(tmp.path()).expect("default config");
        assert_eq!(cfg.symlinks, vec![".venv", "node_modules"]);
        assert!(cfg.copy_files.is_empty());
        assert!(!cfg.share_cargo_target);
        assert!(cfg.setup.is_empty());
        assert!(cfg.teardown.is_empty());
        assert_eq!(cfg.port_base, None);
        assert!(!cfg.explicit_config);
    }

    #[test]
    fn load_config_toml_full_and_multiline() {
        let tmp = TempDir::new("toml-full");
        fs::create_dir_all(tmp.path().join(".baton")).unwrap();
        fs::write(
            tmp.path().join(".baton/worktree.toml"),
            r#"# Baton worktree config
[worktree] # optional header

symlinks = [
  ".venv", # inline comment
  'node_modules',
  "packages/web/node_modules", # trailing comma
]
copy_files = [".env.test", 'config/local.json']
share_cargo_target = false # disable cargo target sharing
port_base = 42_500 # numeric underscore separator

setup = [
  "echo \"hello # world\" && printf 'a\\b'",
  'echo "literal # \\ path"',
]
teardown = [
  "rm -f .tmp",
]
"#,
        )
        .unwrap();

        let cfg = load_config(tmp.path()).expect("parse worktree.toml");
        assert!(cfg.explicit_config);
        assert_eq!(
            cfg.symlinks,
            vec![".venv", "node_modules", "packages/web/node_modules"]
        );
        assert_eq!(cfg.copy_files, vec![".env.test", "config/local.json"]);
        assert!(!cfg.share_cargo_target);
        assert_eq!(cfg.port_base, Some(42500));
        assert_eq!(
            cfg.setup,
            vec![
                "echo \"hello # world\" && printf 'a\\b'",
                "echo \"literal # \\\\ path\"",
            ]
        );
        assert_eq!(cfg.teardown, vec!["rm -f .tmp"]);
    }

    #[test]
    fn load_config_toml_without_header_and_crlf() {
        let tmp = TempDir::new("toml-no-header");
        fs::create_dir_all(tmp.path().join(".baton")).unwrap();
        fs::write(
            tmp.path().join(".baton/worktree.toml"),
            "symlinks = []\r\nsetup = [\"echo ok\"]\r\n",
        )
        .unwrap();

        let cfg = load_config(tmp.path()).expect("parse crlf toml");
        assert!(cfg.explicit_config);
        assert!(cfg.symlinks.is_empty());
        assert!(!cfg.share_cargo_target);
        assert_eq!(cfg.setup, vec!["echo ok"]);
        assert_eq!(cfg.port_base, None);
    }

    #[test]
    fn load_config_toml_rejects_invalid_syntax() {
        for bad in [
            "[other]\nsymlinks = []\n",
            "unknown_key = true\n",
            "share_cargo_target = yes\n",
            "port_base = 70000\n",
            "port_base = -5\n",
            "symlinks = [\"unterminated\n",
            "symlinks = [\"a\" \"b\"]\n",
            "symlinks = [\"a\", \"b\"\n",
            "port_base = 42000 trailing\n",
            "[worktree\n",
        ] {
            assert!(parse_toml(bad).is_err(), "expected error for: {bad:?}");
        }
    }

    #[test]
    fn load_config_json_precedence_and_defaults() {
        let tmp = TempDir::new("json-precedence");
        fs::create_dir_all(tmp.path().join(".baton")).unwrap();
        fs::write(
            tmp.path().join(".baton/worktree.toml"),
            "symlinks = [\"from-toml\"]\nport_base = 43000\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(".baton/worktree.json"),
            r#"{"symlinks": ["from-json"], "copy_files": [".env"], "port_base": 44000}"#,
        )
        .unwrap();

        let cfg = load_config(tmp.path()).expect("parse json over toml");
        assert!(cfg.explicit_config);
        assert_eq!(cfg.symlinks, vec!["from-json"]);
        assert_eq!(cfg.copy_files, vec![".env"]);
        assert!(!cfg.share_cargo_target);
        assert_eq!(cfg.port_base, Some(44000));
    }

    #[test]
    fn validate_rel_path_checks() {
        for bad in [
            "",
            "/",
            "\\",
            "/etc/passwd",
            "\\etc\\passwd",
            ".",
            "./",
            "./.venv",
            "a/./b",
            "..",
            "../secret",
            "a/../b",
            "a\\..\\b",
            ".git",
            ".git/",
            ".git/config",
            "sub/.git/HEAD",
            "a//b",
            "foo\0bar",
        ] {
            assert!(!validate_rel_path(bad), "expected reject for {bad:?}");
        }

        for good in [
            ".venv",
            ".venv/",
            "node_modules",
            "packages/web/node_modules",
            ".env.test",
            ".gitignore",
            ".github/workflows",
        ] {
            assert!(validate_rel_path(good), "expected accept for {good:?}");
        }
    }

    #[test]
    fn port_allocation_collision_and_release() {
        let tmp = TempDir::new("ports");
        let home = tmp.path();

        // First allocation is deterministic and creates a lock file with task_id + pid.
        let p1 = allocate_port(home, "task-alpha", Some(42000)).expect("alloc p1");
        assert!((42000..=49999).contains(&p1));
        let lock_content = fs::read_to_string(home.join(format!("ports/{p1}.lock"))).unwrap();
        let mut lines = lock_content.lines();
        assert_eq!(lines.next(), Some("task-alpha"));
        assert_eq!(
            lines.next().and_then(|s| s.parse::<u32>().ok()),
            Some(std::process::id())
        );

        // Lock collision for same hash probes to a different free slot.
        let p2 = allocate_port(home, "task-alpha", Some(42000)).expect("alloc p2");
        assert_ne!(p1, p2);
        assert!((42000..=49999).contains(&p2));

        // Wrong owner cannot release p1 via explicit port.
        assert!(release_port(home, "other-task", Some(p1)).is_empty());
        assert!(home.join(format!("ports/{p1}.lock")).exists());

        // Correct owner releases p1.
        assert_eq!(release_port(home, "task-alpha", Some(p1)), vec![p1]);
        assert!(!home.join(format!("ports/{p1}.lock")).exists());

        // OS TCP bind collision: hold p1 via TcpListener, allocator skips p1 and leaves no stale lock.
        // Retry: a child just forked by a parallel test holds the allocator's probe socket until exec.
        let _listener = (0..100)
            .find_map(|_| {
                let listener = TcpListener::bind(("127.0.0.1", p1)).ok();
                if listener.is_none() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                listener
            })
            .expect("bind p1");
        let p3 = allocate_port(home, "task-alpha", Some(42000)).expect("alloc p3");
        assert_ne!(p3, p1);
        assert_ne!(p3, p2);
        assert!(!home.join(format!("ports/{p1}.lock")).exists());

        // Scan release frees both p2 and p3 for task-alpha while keeping task-beta's lock.
        let p_beta = allocate_port(home, "task-beta", Some(42000)).expect("alloc beta");
        let mut expected = vec![p2, p3];
        expected.sort_unstable();
        assert_eq!(release_port(home, "task-alpha", None), expected);
        assert!(home.join(format!("ports/{p_beta}.lock")).exists());

        // Port base clamping.
        let low = allocate_port(home, "task-low", Some(80)).expect("alloc clamped low");
        assert!((10240..=49999).contains(&low));
        let high = allocate_port(home, "task-high", Some(65000)).expect("alloc clamped high");
        assert!((49000..=49999).contains(&high));
    }

    #[test]
    fn prepare_zero_config_respects_gitignore_and_keeps_cargo_target_apart() {
        let tmp = TempDir::new("zero-config");
        let home = tmp.path().join("home");
        let task_dir = home.join("tasks/t-zero");
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");

        init_git_repo(&repo, Some(".venv/\ntarget/\n"));
        fs::create_dir_all(repo.join(".venv/bin")).unwrap();
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::create_dir_all(repo.join("target")).unwrap();
        add_worktree(&repo, &wt, "baton/t-zero");

        let prepared = prepare(&home, &task_dir, &repo, &wt, "t-zero").expect("prepare zero");
        assert_eq!(prepared.created_symlinks, vec![".venv"]);
        assert!(prepared.copied_files.is_empty());
        assert!(fs::symlink_metadata(wt.join(".venv"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(wt.join("node_modules")).is_err());

        let env_map: std::collections::BTreeMap<_, _> = prepared.envs.iter().cloned().collect();
        assert_eq!(env_map["BATON_PORT"], prepared.port.to_string());
        assert_eq!(
            env_map["BATON_URL"],
            format!("http://127.0.0.1:{}", prepared.port)
        );
        assert_eq!(env_map["BATON_TASK"], "t-zero");
        assert_eq!(env_map.get("CARGO_TARGET_DIR"), None);

        let loaded = load_prepared(&task_dir).expect("load prepared");
        assert_eq!(loaded, prepared);
        assert_eq!(
            injected_paths(&task_dir),
            BTreeSet::from([".venv".to_string()])
        );

        let freed = teardown(&home, &task_dir, &repo, &wt, "t-zero");
        assert_eq!(freed, vec![prepared.port]);
    }

    #[test]
    fn prepare_skips_a_venv_with_an_editable_install_of_the_repo() {
        let tmp = TempDir::new("editable");
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        init_git_repo(&repo, Some(".venv/\n"));
        let info = repo.join(".venv/lib/python3.12/site-packages/demo-1.0.dist-info");
        fs::create_dir_all(&info).unwrap();

        for (id, source, linked) in [
            ("other", tmp.path().to_path_buf(), true),
            ("own", repo.clone(), false),
            ("sub", repo.join("packages/demo"), false),
        ] {
            fs::create_dir_all(&source).unwrap();
            fs::write(
                info.join("direct_url.json"),
                format!(
                    r#"{{"url":"file://{}","dir_info":{{"editable":true}}}}"#,
                    source.display()
                ),
            )
            .unwrap();
            let wt = tmp.path().join(format!("wt-{id}"));
            add_worktree(&repo, &wt, &format!("baton/{id}"));
            let task_dir = home.join("tasks").join(id);
            let prepared = prepare(&home, &task_dir, &repo, &wt, id).expect("prepare");
            assert_eq!(!prepared.created_symlinks.is_empty(), linked, "{id}");
        }
    }

    #[test]
    fn prepare_explicit_strip_restore_and_hooks() {
        let tmp = TempDir::new("explicit-lifecycle");
        let home = tmp.path().join("home");
        let task_dir = home.join("tasks/t-exp");
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");

        init_git_repo(&repo, Some(".env.ignored\n"));
        fs::create_dir_all(repo.join(".baton")).unwrap();
        fs::create_dir_all(repo.join(".venv")).unwrap();
        fs::write(repo.join(".venv/marker"), "venv-ok").unwrap();
        fs::write(repo.join(".env.ignored"), "SECRET=1\n").unwrap();
        fs::write(repo.join(".env.unignored"), "LOCAL=1\n").unwrap();
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::create_dir_all(repo.join("target")).unwrap();

        fs::write(
            repo.join(".baton/worktree.toml"),
            r#"[worktree]
symlinks = [".venv", "../escape", ".git/config"]
copy_files = [".env.ignored", ".env.unignored", "/etc/passwd"]
share_cargo_target = false
port_base = 43000
setup = [
  "printf '%s|%s|%s' \"$BATON_PORT\" \"$BATON_TASK\" \"$BATON_URL\" > .setup_marker",
]
teardown = [
  "printf '%s' \"$BATON_PORT\" > \"$BATON_REPO_ROOT/.teardown_marker\"",
]
"#,
        )
        .unwrap();

        add_worktree(&repo, &wt, "baton/t-exp");

        let prepared = prepare(&home, &task_dir, &repo, &wt, "t-exp").expect("prepare explicit");
        assert_eq!(prepared.created_symlinks, vec![".venv"]);
        assert_eq!(
            prepared.copied_files,
            vec![".env.ignored", ".env.unignored"]
        );
        assert!((43000..=49999).contains(&prepared.port));
        assert!(!prepared.envs.iter().any(|(k, _)| k == "CARGO_TARGET_DIR"));

        // Verify setup hook ran with BATON_* env vars.
        let setup_out = fs::read_to_string(wt.join(".setup_marker")).expect("setup marker");
        assert_eq!(
            setup_out,
            format!("{}|t-exp|http://127.0.0.1:{}", prepared.port, prepared.port)
        );
        fs::remove_file(wt.join(".setup_marker")).unwrap();

        // injected_paths includes both symlinks and copied files.
        assert_eq!(
            injected_paths(&task_dir),
            BTreeSet::from([
                ".venv".to_string(),
                ".env.ignored".to_string(),
                ".env.unignored".to_string(),
            ])
        );

        // strip removes symlink and unignored copy, but preserves gitignored copy.
        strip_injected_symlinks(&task_dir, &wt, None).expect("strip");
        assert!(fs::symlink_metadata(wt.join(".venv")).is_err());
        assert!(!wt.join(".env.unignored").exists());
        assert!(wt.join(".env.ignored").is_file());
        // Worktree should now be completely clean for git commit.
        assert!(git::run(&wt, &["status", "--porcelain"])
            .unwrap()
            .trim()
            .is_empty());

        // restore recreates the missing symlink and unignored copy.
        restore_injected_symlinks(&task_dir, &repo, &wt).expect("restore");
        assert!(fs::symlink_metadata(wt.join(".venv"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(wt.join(".venv/marker")).unwrap(),
            "venv-ok"
        );
        assert_eq!(
            fs::read_to_string(wt.join(".env.unignored")).unwrap(),
            "LOCAL=1\n"
        );

        // Safety check: if a symlink path is replaced with a regular file, strip must NOT delete it.
        fs::remove_file(wt.join(".venv")).unwrap();
        fs::write(wt.join(".venv"), "real file").unwrap();
        strip_injected_symlinks(&task_dir, &wt, None).expect("strip preserves regular file");
        assert_eq!(fs::read_to_string(wt.join(".venv")).unwrap(), "real file");

        // Teardown runs teardown hook with prepared envs and frees port lock.
        let freed = teardown(&home, &task_dir, &repo, &wt, "t-exp");
        assert_eq!(freed, vec![prepared.port]);
        assert!(!home.join(format!("ports/{}.lock", prepared.port)).exists());
        assert_eq!(
            fs::read_to_string(repo.join(".teardown_marker")).expect("teardown marker"),
            prepared.port.to_string()
        );
    }

    #[test]
    fn prepare_releases_port_when_setup_hook_fails() {
        let tmp = TempDir::new("setup-fail");
        let home = tmp.path().join("home");
        let task_dir = home.join("tasks/t-fail");
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");

        init_git_repo(&repo, None);
        fs::create_dir_all(repo.join(".baton")).unwrap();
        fs::write(repo.join(".baton/worktree.toml"), "setup = [\"exit 1\"]\n").unwrap();
        add_worktree(&repo, &wt, "baton/t-fail");

        let err = prepare(&home, &task_dir, &repo, &wt, "t-fail").unwrap_err();
        assert!(err.to_string().contains("setup hook"));
        // Port lock must not be leaked on setup failure.
        let remaining: Vec<_> = fs::read_dir(home.join("ports"))
            .unwrap()
            .flatten()
            .collect();
        assert!(remaining.is_empty(), "expected no leaked port locks");
    }

    #[test]
    fn nested_symlink_and_teardown_after_missing_worktree() {
        let tmp = TempDir::new("nested-and-missing-wt");
        let home = tmp.path().join("home");
        let task_dir = home.join("tasks/t-nested");
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");

        init_git_repo(&repo, None);
        fs::create_dir_all(repo.join(".baton")).unwrap();
        fs::create_dir_all(repo.join("packages/web/node_modules/dep")).unwrap();
        fs::write(
            repo.join(".baton/worktree.toml"),
            "symlinks = [\"packages/web/node_modules\"]\nteardown = [\"exit 1\"]\n",
        )
        .unwrap();
        add_worktree(&repo, &wt, "baton/t-nested");

        let prepared = prepare(&home, &task_dir, &repo, &wt, "t-nested").expect("prepare nested");
        assert_eq!(prepared.created_symlinks, vec!["packages/web/node_modules"]);
        assert!(wt.join("packages/web/node_modules/dep").is_dir());

        // Remove worktree directory before teardown: teardown must still free the port cleanly.
        fs::remove_dir_all(&wt).unwrap();
        let freed = teardown(&home, &task_dir, &repo, &wt, "t-nested");
        assert_eq!(freed, vec![prepared.port]);
        assert!(!home.join(format!("ports/{}.lock", prepared.port)).exists());
    }
}
