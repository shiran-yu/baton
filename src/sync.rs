use crate::{hook_adapt, paths, Error, Res};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

pub struct Options {
    pub dry_run: bool,
    pub hosts: Vec<String>,
    pub only: Vec<String>,
    pub include_trading: bool,
    pub all: bool,
    pub prune: bool,
}
impl Default for Options {
    fn default() -> Self {
        let mut hosts = vec!["codex".into(), "agy".into()];
        // Copilot is a default host only where its CLI is installed.
        if crate::setup::installed("copilot") {
            hosts.push("copilot".into());
        }
        // So is opencode (user 2026-11-22: plugin updates reach every CLI).
        if crate::worker::OPENCODE_ROUTED && crate::setup::installed("opencode") {
            hosts.push("opencode".into());
        }
        Self {
            dry_run: false,
            hosts,
            only: Vec::new(),
            include_trading: false,
            all: false,
            prune: false,
        }
    }
}
#[derive(Deserialize)]
struct Config {
    #[serde(default = "own_marketplaces")]
    own_marketplaces: Vec<String>,
    #[serde(default = "default_exclude")]
    exclude: Vec<String>,
}
/// OpenAI's codex plugin drives Codex from Claude Code; mirroring it into Codex or agy is pointless.
fn default_exclude() -> Vec<String> {
    vec!["codex".into()]
}
fn own_marketplaces() -> Vec<String> {
    [
        "my-develop-plugins",
        "yushiran-research",
        "yushiran-hackathon",
        "trading-plugins",
        "baton",
    ]
    .map(String::from)
    .into()
}
#[derive(Deserialize)]
struct Inventory {
    plugins: BTreeMap<String, Vec<Installation>>,
}
#[derive(Deserialize, Clone)]
struct Installation {
    #[serde(rename = "installPath")]
    path: PathBuf,
    // Claude Code writes no version for a plugin that declares none (it caches it by commit); filled from the
    // install folder's name below
    #[serde(default)]
    version: String,
    #[serde(default)]
    scope: String,
}
#[derive(Deserialize)]
struct Marketplace {
    // missing for marketplaces Claude Code has not cloned yet; those are dropped after loading
    #[serde(default, rename = "installLocation")]
    location: PathBuf,
    // source is intentionally not fetched: synchronization uses the local checkout.
    #[serde(default, rename = "source")]
    _source: Value,
}

pub fn run(home: &Path, options: &Options) -> Res<i32> {
    let plugins = match std::env::var_os("BATON_CLAUDE_PLUGINS") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(
            std::env::var_os("HOME")
                .ok_or_else(|| Error::usage("HOME or BATON_CLAUDE_PLUGINS must be set"))?,
        )
        .join(".claude/plugins"),
    };
    let mut inventory: Inventory = paths::read_json(&plugins.join("installed_plugins.json"))?;
    for entry in inventory.plugins.values_mut().flatten() {
        if entry.version.is_empty() {
            entry.version = entry.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        }
    }
    let mut marketplaces: BTreeMap<String, Marketplace> =
        paths::read_json(&plugins.join("known_marketplaces.json"))?;
    // an empty location would resolve catalog paths against the current directory
    marketplaces.retain(|_, m| m.location.is_absolute());
    let config: Config = if home.join("sync.json").exists() {
        paths::read_json(&home.join("sync.json"))?
    } else {
        Config {
            own_marketplaces: own_marketplaces(),
            exclude: default_exclude(),
        }
    };
    let mut codex = Codex::default();
    let mut copilot = Copilot::default();
    if options.hosts.iter().any(|host| host == "codex") {
        for (name, marketplace) in &marketplaces {
            if config.own_marketplaces.contains(name)
                && marketplace
                    .location
                    .join(".agents/plugins/marketplace.json")
                    .is_file()
            {
                codex.ensure_marketplace(marketplace, options.dry_run)?;
            }
        }
    }
    if options.hosts.iter().any(|host| host == "agy")
        && !options.dry_run
        && !crate::usage::user_home().as_os_str().is_empty()
    {
        crate::agy::install_global_hooks()?;
    }
    let enabled_plugins = read_enabled_plugins(&plugins);
    let mut failed = false;
    let mut opencode_changed = false;

    let mut candidates = Vec::new();
    for (id, entries) in inventory.plugins {
        let (name, market) = id
            .rsplit_once('@')
            .ok_or_else(|| Error::usage(format!("invalid plugin ID: {id}")))?;
        if !options.only.is_empty() && !options.only.iter().any(|n| n == name || n == &id) {
            continue;
        }
        let skip = if !config.own_marketplaces.iter().any(|m| m == market) {
            Some("not an own marketplace".into())
        } else if config.exclude.iter().any(|n| n == name || n == &id) {
            Some("excluded".into())
        } else if !options.all && enabled_plugins.get(&id) == Some(&false) {
            Some("disabled in Claude settings; use --all".into())
        } else {
            None
        };
        let entry = best_installation(&entries).cloned();
        candidates.push(Candidate {
            name: name.into(),
            market: market.into(),
            id,
            entry,
            skip,
        });
    }

    // Deduplicate eligible plugins that appear in multiple own marketplaces (e.g. develop@yushiran-research
    // vs develop@my-develop-plugins): prefer enabled=true, scope=="user", highest semver, then market order.
    let mut winners: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, cand) in candidates.iter().enumerate() {
        if cand.skip.is_some() {
            continue;
        }
        match winners.get(&cand.name).copied() {
            None => {
                winners.insert(cand.name.clone(), idx);
            }
            Some(prev_idx) => {
                let prev = &candidates[prev_idx];
                if candidate_better(cand, prev, &enabled_plugins, &config.own_marketplaces) {
                    winners.insert(cand.name.clone(), idx);
                }
            }
        }
    }
    let winner_ids: BTreeMap<String, String> = winners
        .iter()
        .map(|(name, &idx)| (name.clone(), candidates[idx].id.clone()))
        .collect();
    for (idx, cand) in candidates.iter_mut().enumerate() {
        if cand.skip.is_none() && winners.get(&cand.name).copied() != Some(idx) {
            if let Some(winner_id) = winner_ids.get(&cand.name) {
                cand.skip = Some(format!("duplicate of {winner_id}"));
            }
        }
    }

    let mut kept_agy: BTreeSet<String> = BTreeSet::new();
    for cand in &candidates {
        let name = cand.name.as_str();
        let market = cand.market.as_str();
        for host in &options.hosts {
            let skip = if let Some(reason) = &cand.skip {
                Some(reason.as_str())
            } else if host == "agy" && market == "trading-plugins" && !options.include_trading {
                Some("trading guards not proven for agy; use --include-trading")
            } else if host == "copilot" && market == "trading-plugins" && !options.include_trading {
                Some("trading guards not proven for copilot; use --include-trading")
            } else if host == "opencode" && market == "trading-plugins" && !options.include_trading {
                Some("opencode runs no Claude hooks, so no trading guards; use --include-trading")
            } else {
                None
            };
            let outcome = if let Some(reason) = skip {
                Ok(format!("skipped ({reason})"))
            } else if let Some(entry) = &cand.entry {
                if host == "codex" {
                    codex.sync(name, market, &marketplaces, &entry.path, options.dry_run)
                } else if host == "copilot" {
                    copilot.sync(name, market, &marketplaces, options.dry_run)
                } else if host == "opencode" {
                    let skills = skill_paths(&marketplaces, market, name, &entry.path);
                    opencode(home, name, entry, &skills, options.dry_run)
                } else {
                    // When syncing baton itself, prefer a newer local source checkout under
                    // `$BATON_HOME/src/plugins/baton` without mutating Claude Code's plugin cache.
                    let local_baton = (name == "baton").then(|| home.join("src/plugins/baton"));
                    let local_override = local_baton.and_then(|dir| {
                        let ver = manifest_version(&dir)?;
                        newer(&ver, &entry.version).then_some(Installation {
                            path: dir,
                            version: ver,
                            scope: entry.scope.clone(),
                        })
                    });
                    let active = local_override.as_ref().unwrap_or(entry);
                    let skills = skill_paths(&marketplaces, market, name, &active.path);
                    if is_claude_only_lsp(&active.path, &skills) {
                        Ok("skipped (Claude-only lspServers plugin)".into())
                    } else if is_empty_for_agy(&active.path, &skills) {
                        Ok("skipped (no AGY-usable components)".into())
                    } else {
                        kept_agy.insert(name.into());
                        agy(home, name, active, &skills, options.dry_run)
                    }
                }
            } else {
                Err(Error::new(1, "no installation entry"))
            };
            if host == "opencode" && outcome.as_ref().is_ok_and(|s| s.starts_with("installed")) {
                opencode_changed = true;
            }
            match outcome {
                Ok(status) => println!("{name} {host}: {status}"),
                Err(error) => {
                    failed = true;
                    println!("{name} {host}: error ({error})");
                }
            }
        }
    }
    if options.prune && options.hosts.iter().any(|host| host == "agy") {
        prune_agy(home, &kept_agy, &options.only, options.dry_run, &mut failed)?;
    }
    // opencode's background service caches skills until it reloads; a stopped service has nothing to reload.
    if opencode_changed {
        let _ = invoke("opencode", &["reload"]);
    }
    Ok(i32::from(failed))
}

struct Candidate {
    id: String,
    name: String,
    market: String,
    entry: Option<Installation>,
    skip: Option<String>,
}

fn read_enabled_plugins(plugins_dir: &Path) -> BTreeMap<String, bool> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("BATON_CLAUDE_SETTINGS") {
        candidates.push(PathBuf::from(path));
    }
    if plugins_dir.file_name().and_then(|n| n.to_str()) == Some("plugins") {
        if let Some(parent) = plugins_dir.parent() {
            candidates.push(parent.join("settings.json"));
        }
    }
    candidates.push(plugins_dir.join("settings.json"));
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".claude/settings.json"));
    }
    for path in candidates {
        if let Ok(value) = paths::read_json::<Value>(&path) {
            if let Some(map) = value["enabledPlugins"].as_object() {
                return map
                    .iter()
                    .filter_map(|(k, v)| v.as_bool().map(|b| (k.clone(), b)))
                    .collect();
            }
            return BTreeMap::new();
        }
    }
    BTreeMap::new()
}

fn scope_rank(scope: &str) -> u8 {
    match scope {
        "user" => 2,
        "" => 1,
        _ => 0,
    }
}

fn parse_semver(v: &str) -> Option<Vec<u64>> {
    v.split('.').map(|p| p.parse::<u64>().ok()).collect()
}

fn cmp_semver(a: &str, b: &str) -> std::cmp::Ordering {
    match (parse_semver(a), parse_semver(b)) {
        (Some(va), Some(vb)) => va.cmp(&vb),
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn best_installation(entries: &[Installation]) -> Option<&Installation> {
    let mut best = entries.first()?;
    for entry in entries.iter().skip(1) {
        let ord = scope_rank(&entry.scope)
            .cmp(&scope_rank(&best.scope))
            .then_with(|| cmp_semver(&entry.version, &best.version));
        if ord.is_gt() {
            best = entry;
        }
    }
    Some(best)
}

fn candidate_better<T: AsRef<str>>(
    a: &Candidate,
    b: &Candidate,
    enabled: &BTreeMap<String, bool>,
    own_marketplaces: &[T],
) -> bool {
    let en = |id: &str| u8::from(enabled.get(id) == Some(&true));
    let market_rank = |m: &str| {
        own_marketplaces
            .iter()
            .position(|x| x.as_ref() == m)
            .unwrap_or(usize::MAX)
    };
    let scope_a = a.entry.as_ref().map_or("", |e| e.scope.as_str());
    let scope_b = b.entry.as_ref().map_or("", |e| e.scope.as_str());
    let ver_a = a.entry.as_ref().map_or("", |e| e.version.as_str());
    let ver_b = b.entry.as_ref().map_or("", |e| e.version.as_str());
    let ord = en(&a.id)
        .cmp(&en(&b.id))
        .then_with(|| scope_rank(scope_a).cmp(&scope_rank(scope_b)))
        .then_with(|| cmp_semver(ver_a, ver_b))
        // Earlier marketplace in own_marketplaces wins ties.
        .then_with(|| market_rank(&b.market).cmp(&market_rank(&a.market)));
    ord.is_gt()
}

fn has_agy_components(source: &Path, skills: &[String]) -> bool {
    let has_skills = !skills.is_empty()
        || source.join("SKILL.md").is_file()
        || fs::read_dir(source.join("skills"))
            .map(|e| e.flatten().any(|d| d.path().join("SKILL.md").is_file()))
            .unwrap_or(false);
    let has_commands = !markdown_files(&source.join("commands"))
        .unwrap_or_default()
        .is_empty();
    let has_agents = !markdown_files(&source.join("agents"))
        .unwrap_or_default()
        .is_empty()
        || !markdown_files(&source.join("agy/agents"))
            .unwrap_or_default()
            .is_empty();
    let has_native_hooks = [
        source.join("agy/hooks.json"),
        source.join("hooks.json"),
        source.join(".antigravity-plugin/hooks.json"),
    ]
    .iter()
    .any(|p| {
        p.is_file()
            && paths::read_json::<Value>(p)
                .ok()
                .is_some_and(|v| has_non_empty_native_hooks(&v))
    });
    let has_claude_hooks = source.join("hooks/hooks.json").is_file()
        && paths::read_json::<Value>(&source.join("hooks/hooks.json"))
            .ok()
            .is_some_and(|v| {
                ["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop"]
                    .iter()
                    .any(|ev| v["hooks"][ev].as_array().is_some_and(|a| !a.is_empty()))
            });
    let manifest = paths::read_json::<Value>(&source.join(".claude-plugin/plugin.json"))
        .unwrap_or_else(|_| json!({}));
    let has_mcp = load_mcp_raw(source, &manifest)
        .ok()
        .flatten()
        .and_then(|v| extract_mcp_servers(&v).map(|m| !m.is_empty()))
        .unwrap_or(false);
    let has_rules = source.join("AGENTS.md").is_file()
        || !markdown_files(&source.join("rules"))
            .unwrap_or_default()
            .is_empty();
    let has_bin = fs::read_dir(source.join("bin"))
        .map(|mut e| e.next().is_some())
        .unwrap_or(false);
    let has_sidecars = fs::read_dir(source.join("sidecars"))
        .map(|mut e| e.next().is_some())
        .unwrap_or(false)
        || fs::read_dir(source.join("agy/sidecars"))
            .map(|mut e| e.next().is_some())
            .unwrap_or(false);
    has_skills
        || has_commands
        || has_agents
        || has_native_hooks
        || has_claude_hooks
        || has_mcp
        || has_rules
        || has_bin
        || has_sidecars
}

fn is_claude_only_lsp(source: &Path, skills: &[String]) -> bool {
    let manifest_path = source.join(".claude-plugin/plugin.json");
    let Ok(manifest) = paths::read_json::<Value>(&manifest_path) else {
        return false;
    };
    if !manifest["lspServers"]
        .as_object()
        .is_some_and(|m| !m.is_empty())
    {
        return false;
    }
    !has_agy_components(source, skills)
}

fn is_empty_for_agy(source: &Path, skills: &[String]) -> bool {
    !has_agy_components(source, skills)
}

fn prune_agy(
    home: &Path,
    kept: &BTreeSet<String>,
    only: &[String],
    dry_run: bool,
    failed: &mut bool,
) -> Res<()> {
    let staged_root = home.join("agy-plugins");
    if !staged_root.is_dir() {
        return Ok(());
    }
    let mut dirs: Vec<(String, PathBuf)> = fs::read_dir(&staged_root)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if name.starts_with('.') {
                return None;
            }
            Some((name, e.path()))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, dir) in dirs {
        if kept.contains(&name) {
            continue;
        }
        if !only.is_empty() && !only.iter().any(|n| n == &name) {
            continue;
        }
        if dry_run {
            planned("agy", &["plugin", "uninstall", &name]);
            println!("{name} agy: skipped (dry-run; would prune)");
            continue;
        }
        match invoke("agy", &["plugin", "uninstall", &name]) {
            Ok(_) => {
                if dir.symlink_metadata().is_ok() {
                    if dir.symlink_metadata()?.file_type().is_symlink() {
                        let _ = fs::remove_file(&dir);
                    } else {
                        let _ = fs::remove_dir_all(&dir);
                    }
                }
                println!("{name} agy: pruned");
            }
            Err(error) => {
                *failed = true;
                println!("{name} agy: error (prune: {error})");
            }
        }
    }
    Ok(())
}

pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
fn binary(host: &str) -> std::ffi::OsString {
    std::env::var_os(format!("BATON_{}", host.to_uppercase())).unwrap_or_else(|| host.into())
}
fn invoke(host: &str, args: &[&str]) -> Res<String> {
    let mut command = Command::new(binary(host));
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // A first-run update prompt must not stall the sync.
    if host == "copilot" {
        command.env("COPILOT_AUTO_UPDATE", "false");
    }
    let mut child = command.spawn()?;
    let (tx, rx) = mpsc::channel();
    for (index, stream) in [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .enumerate()
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut stream) = stream {
                let _ = stream.read_to_end(&mut text);
            }
            let _ = tx.send((index, text));
        });
    }
    // BATON_SYNC_TIMEOUT (seconds) exists for tests.
    let timeout = std::env::var("BATON_SYNC_TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let timed_out = |child: &mut std::process::Child| {
        // Kill the whole group, so a child holding the pipes cannot outlive the sync.
        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
        let _ = child.wait();
        Error::new(
            5,
            format!("{host} {}: timed out after {timeout}s", args.join(" ")),
        )
    };
    let mut output = [Vec::new(), Vec::new()];
    for _ in 0..2 {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((index, text)) => output[index] = text,
            Err(_) => return Err(timed_out(&mut child)),
        }
    }
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(timed_out(&mut child));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let [stdout, stderr] = output;
    if !status.success() {
        return Err(Error::new(
            1,
            format!(
                "{host} {}: {}{}",
                args.join(" "),
                String::from_utf8_lossy(&stdout).trim(),
                String::from_utf8_lossy(&stderr).trim()
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}
fn planned(host: &str, args: &[&str]) {
    println!(
        "dry-run: {} {}",
        quote(&binary(host).to_string_lossy()),
        args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
    );
}

#[derive(Default)]
struct Codex {
    marketplaces: Option<String>,
    plugins: Option<Value>,
    registered: BTreeSet<String>,
    added: BTreeSet<String>,
}
impl Codex {
    fn ensure_marketplace(&mut self, market: &Marketplace, dry: bool) -> Res<Value> {
        let catalog: Value =
            paths::read_json(&market.location.join(".agents/plugins/marketplace.json"))?;
        let market_name = catalog["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::new(1, "Codex catalog has no name"))?;
        if self.marketplaces.is_none() {
            self.marketplaces = Some(invoke("codex", &["plugin", "marketplace", "list"])?);
        }
        let location = market.location.to_string_lossy();
        if !self.registered.contains(market_name) {
            if !marketplace_present(
                self.marketplaces.as_deref().unwrap_or(""),
                market_name,
                &location,
            ) {
                let args = ["plugin", "marketplace", "add", &location];
                if dry {
                    planned("codex", &args);
                } else {
                    invoke("codex", &args)?;
                }
            }
            self.registered.insert(market_name.into());
        }
        Ok(catalog)
    }

    fn sync(
        &mut self,
        name: &str,
        market: &str,
        markets: &BTreeMap<String, Marketplace>,
        // Claude's installed copy: its manifest version is the one Codex should run.
        claude_copy: &Path,
        dry: bool,
    ) -> Res<String> {
        let Some(market) = markets.get(market) else {
            return Ok("skipped (no codex manifest)".into());
        };
        let catalog_path = market.location.join(".agents/plugins/marketplace.json");
        if !catalog_path.is_file() {
            return Ok("skipped (no codex manifest)".into());
        }
        let catalog = self.ensure_marketplace(market, dry)?;
        let market_name = catalog["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::new(1, "Codex catalog has no name"))?;
        if !catalog["plugins"]
            .as_array()
            .is_some_and(|plugins| plugins.iter().any(|p| p["name"] == name))
        {
            return Ok("skipped (no codex manifest)".into());
        }
        if self.plugins.is_none() {
            self.plugins = Some(serde_json::from_str(&invoke(
                "codex",
                &["plugin", "list", "--json"],
            )?)?);
        }
        let id = format!("{name}@{market_name}");
        // if self.added.contains(&id) || installed(self.plugins.as_ref().unwrap(), name, market_name)
        // {
        //     return Ok("up to date".into());
        // }
        if self.added.contains(&id) {
            return Ok("up to date".into());
        }
        if installed(self.plugins.as_ref().unwrap(), name, market_name) {
            // An older copy is replaced: Codex has no in-place plugin upgrade.
            let have = codex_version(self.plugins.as_ref().unwrap(), &id);
            let want = manifest_version(claude_copy);
            let (Some(have), Some(want)) = (have, want) else {
                return Ok("up to date".into());
            };
            if have == "local" || !newer(&want, &have) {
                return Ok("up to date".into());
            }
            let remove = ["plugin", "remove", &id];
            let add = ["plugin", "add", &id];
            if dry {
                planned("codex", &remove);
                planned("codex", &add);
            } else {
                invoke("codex", &remove)?;
                invoke("codex", &add)?;
            }
            self.added.insert(id);
            return Ok(if dry {
                format!("skipped (dry-run; would update {have} -> {want})")
            } else {
                format!("updated {have} -> {want}")
            });
        }
        let args = ["plugin", "add", &id];
        if dry {
            planned("codex", &args);
        } else {
            invoke("codex", &args)?;
        }
        self.added.insert(id);
        Ok(if dry {
            "skipped (dry-run; would install)"
        } else {
            "installed"
        }
        .into())
    }
}
fn marketplace_present(text: &str, name: &str, location: &str) -> bool {
    fn contains(value: &Value, name: &str, location: &str) -> bool {
        match value {
            Value::String(s) => s == name || s == location,
            Value::Array(values) => values.iter().any(|v| contains(v, name, location)),
            Value::Object(values) => {
                values.contains_key(name) || values.values().any(|v| contains(v, name, location))
            }
            _ => false,
        }
    }
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return contains(&value, name, location);
    }
    text.lines().any(|line| {
        line.trim() == location
            || line
                .split(|c: char| c.is_whitespace() || ":()[]\"'│,".contains(c))
                .any(|part| part == name || part == location)
    })
}
/// The version `codex plugin list --json` reports for an installed plugin id.
fn codex_version(list: &Value, id: &str) -> Option<String> {
    list["installed"]
        .as_array()?
        .iter()
        .find(|p| p["pluginId"] == id)?["version"]
        .as_str()
        .map(String::from)
}
/// Whether version `a` is newer than `b`: dotted numbers compare numerically, other forms when different.
fn newer(a: &str, b: &str) -> bool {
    let parse = |v: &str| {
        v.split('.')
            .map(|p| p.parse::<u64>().ok())
            .collect::<Option<Vec<_>>>()
    };
    match (parse(a), parse(b)) {
        (Some(a), Some(b)) => a > b,
        _ => a != b,
    }
}
/// A plugin copy's version: its Codex manifest, else its Claude manifest.
fn manifest_version(copy: &Path) -> Option<String> {
    [".codex-plugin/plugin.json", ".claude-plugin/plugin.json"]
        .iter()
        .find_map(|file| {
            paths::read_json::<Value>(&copy.join(file)).ok()?["version"]
                .as_str()
                .filter(|v| !v.is_empty())
                .map(String::from)
        })
}
fn installed(value: &Value, name: &str, market: &str) -> bool {
    match value {
        Value::Array(values) => values.iter().any(|v| installed(v, name, market)),
        Value::Object(values) => {
            if values.get("installed") == Some(&Value::Bool(false))
                || values.get("isInstalled") == Some(&Value::Bool(false))
            {
                return false;
            }
            let id = format!("{name}@{market}");
            if values.get("id").and_then(Value::as_str) == Some(&id)
                || values.get("name").and_then(Value::as_str) == Some(&id)
            {
                return true;
            }
            if values.get("name").and_then(Value::as_str) == Some(name) {
                let origin = values
                    .get("marketplaceName")
                    .or_else(|| values.get("marketplace"));
                return origin.is_none_or(|v| v == market || v["name"] == market);
            }
            values
                .iter()
                .any(|(key, v)| (key == &id && v != false) || installed(v, name, market))
        }
        Value::String(s) => s == &format!("{name}@{market}"),
        _ => false,
    }
}

// Copilot CLI reads Claude's .claude-plugin/marketplace.json natively, so no conversion is needed.
#[derive(Default)]
struct Copilot {
    marketplaces: Option<String>,
    plugins: Option<String>,
    registered: BTreeSet<String>,
    added: BTreeSet<String>,
}
impl Copilot {
    fn sync(
        &mut self,
        name: &str,
        market: &str,
        markets: &BTreeMap<String, Marketplace>,
        dry: bool,
    ) -> Res<String> {
        let Some(market) = markets.get(market) else {
            return Ok("skipped (no marketplace checkout)".into());
        };
        let catalog_path = market.location.join(".claude-plugin/marketplace.json");
        if !catalog_path.is_file() {
            return Ok("skipped (no marketplace manifest)".into());
        }
        let catalog: Value = paths::read_json(&catalog_path)?;
        // Copilot registers a marketplace under the name in its manifest.
        let market_name = catalog["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::new(1, "marketplace manifest has no name"))?;
        if !catalog["plugins"]
            .as_array()
            .is_some_and(|plugins| plugins.iter().any(|p| p["name"] == name))
        {
            return Ok("skipped (not in marketplace manifest)".into());
        }
        if self.marketplaces.is_none() {
            self.marketplaces = Some(invoke("copilot", &["plugin", "marketplace", "list"])?);
        }
        let location = market.location.to_string_lossy();
        if !self.registered.contains(market_name) {
            if !marketplace_present(
                self.marketplaces.as_deref().unwrap_or(""),
                market_name,
                &location,
            ) {
                let args = ["plugin", "marketplace", "add", &location];
                if dry {
                    planned("copilot", &args);
                } else {
                    invoke("copilot", &args)?;
                }
            }
            self.registered.insert(market_name.into());
        }
        if self.plugins.is_none() {
            // Older CLIs have no --json; fall back to the plain list.
            self.plugins = Some(
                invoke("copilot", &["plugin", "list", "--json"])
                    .or_else(|_| invoke("copilot", &["plugin", "list"]))?,
            );
        }
        let id = format!("{name}@{market_name}");
        let list = self.plugins.as_deref().unwrap_or("");
        let present = match serde_json::from_str::<Value>(list) {
            Ok(value) => installed(&value, name, market_name),
            Err(_) => list.lines().any(|line| {
                line.split(|c: char| c.is_whitespace() || "()[]\"'│,".contains(c))
                    .any(|part| part == id || part == name)
            }),
        };
        if self.added.contains(&id) || present {
            return Ok("up to date".into());
        }
        let args = ["plugin", "install", &id];
        if dry {
            planned("copilot", &args);
        } else {
            invoke("copilot", &args)?;
        }
        self.added.insert(id);
        Ok(if dry {
            "skipped (dry-run; would install)"
        } else {
            "installed"
        }
        .into())
    }
}

// Bump when the staged layout changes: every plugin is then re-staged on the next sync.
const CONVERTER: u64 = 6;
// opencode's staging; bumped when its output changes (3: the plugin-root note), so copies are restaged.
const OPENCODE_CONVERTER: u64 = 3;
// A referenced plugin-root entry larger than this stays behind (mo-academic-taste's corpus).
const RESOURCE_CAP: u64 = 2 << 20;
// agy's limit on a SKILL.md body.
const SKILL_LIMIT: u64 = 24 * 1024;

/// The skill folders a Claude marketplace entry or plugin manifest names, relative to the plugin.
fn skill_paths(
    markets: &BTreeMap<String, Marketplace>,
    market: &str,
    name: &str,
    source: &Path,
) -> Vec<String> {
    let mut found = Vec::new();
    let mut add = |value: &Value| match value {
        Value::String(path) => found.push(path.clone()),
        Value::Array(list) => {
            found.extend(list.iter().filter_map(Value::as_str).map(String::from))
        }
        _ => {}
    };
    if let Some(m) = markets.get(market) {
        let catalog = paths::read_json::<Value>(&m.location.join(".claude-plugin/marketplace.json"));
        if let Some(entry) = catalog.ok().and_then(|c| {
            c["plugins"]
                .as_array()
                .and_then(|list| list.iter().find(|p| p["name"] == name).cloned())
        }) {
            add(&entry["skills"]);
        }
    }
    if let Ok(manifest) = paths::read_json::<Value>(&source.join(".claude-plugin/plugin.json")) {
        add(&manifest["skills"]);
    }
    found
}

// fn agy(home: &Path, name: &str, entry: &Installation, dry: bool) -> Res<String> {
fn agy(
    home: &Path,
    name: &str,
    entry: &Installation,
    skills: &[String],
    dry: bool,
) -> Res<String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(Error::new(1, "invalid agy plugin name"));
    }
    let source = fs::canonicalize(&entry.path)?;
    let dest = home.join("agy-plugins").join(name);
    let marker = dest.join(".baton-sync.json");
    if marker.is_file() {
        let previous: Value = paths::read_json(&marker)?;
        if previous["version"] == entry.version
            && previous["source"] == source.to_string_lossy().as_ref()
            && previous["installed"] == true
            && previous["converter"] == CONVERTER
        {
            return Ok("up to date".into());
        }
    }
    let dir = dest.to_string_lossy();
    // Dry run: only report the plan; no files are generated and agy is never invoked.
    if dry {
        planned("agy", &["plugin", "validate", "--json", &dir]);
        planned("agy", &["plugin", "install", &dir]);
        return Ok("skipped (dry-run; would install)".into());
    }
    if dest.symlink_metadata().is_ok() {
        // Never follow a destination symlink when materializing generated files.
        if dest.symlink_metadata()?.file_type().is_symlink() {
            fs::remove_file(&dest)?;
        } else {
            fs::remove_dir_all(&dest)?;
        }
    }
    fs::create_dir_all(&dest)?;
    // build_agy(name, &entry.version, &source, &dest)?;
    let notes = build_agy(name, &entry.version, &source, &dest, skills)?;
    let validation = invoke("agy", &["plugin", "validate", "--json", &dir])?;
    if let Ok(value) = serde_json::from_str::<Value>(&validation) {
        if value["valid"] == false
            || value["success"] == false
            || value["errors"].as_array().is_some_and(|v| !v.is_empty())
        {
            return Err(Error::new(1, format!("agy validation: {validation}")));
        }
        if value["warnings"].as_array().is_some_and(|v| !v.is_empty()) {
            eprintln!("{name} agy validation: {validation}");
        }
    }
    invoke("agy", &["plugin", "install", &dir])?;
    paths::write_json(
        &marker,
        // &json!({"version":entry.version, "source":source, "installed":true}),
        &json!({"version":entry.version, "source":source, "installed":true, "converter":CONVERTER}),
    )?;
    // Ok("installed".into())
    Ok(if notes.is_empty() {
        "installed".into()
    } else {
        format!("installed ({})", notes.join("; "))
    })
}

/// opencode (user 2026-11-22): each skill Claude Code loads, staged as for agy into
/// $BATON_HOME/opencode-plugins/<name>/ and linked into ~/.config/opencode/skills/. opencode imports
/// no Claude hooks, agents or MCP servers, so those are not converted: hook guards do not run there.
fn opencode(
    home: &Path,
    name: &str,
    entry: &Installation,
    skills: &[String],
    dry: bool,
) -> Res<String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(Error::new(1, "invalid opencode plugin name"));
    }
    let source = fs::canonicalize(&entry.path)?;
    let staged = home.join("opencode-plugins");
    let dest = staged.join(name);
    let marker = dest.join(".baton-sync.json");
    if marker.is_file() {
        let previous: Value = paths::read_json(&marker)?;
        if previous["version"] == entry.version
            && previous["source"] == source.to_string_lossy().as_ref()
            && previous["converter"] == OPENCODE_CONVERTER
        {
            return Ok("up to date".into());
        }
    }
    if dry {
        return Ok("skipped (dry-run; would install)".into());
    }
    if dest.symlink_metadata().is_ok() {
        // Never follow a destination symlink when materializing generated files.
        if dest.symlink_metadata()?.file_type().is_symlink() {
            fs::remove_file(&dest)?;
        } else {
            fs::remove_dir_all(&dest)?;
        }
    }
    fs::create_dir_all(&dest)?;
    let mut notes = stage_skills(name, &source, &dest, skills, &dest)?;
    let links = crate::usage::user_home().join(".config/opencode/skills");
    fs::create_dir_all(&links)?;
    // Links left by this plugin's earlier version to skills it no longer has.
    for link in fs::read_dir(&links)?.flatten() {
        if let Ok(target) = fs::read_link(link.path()) {
            if target.starts_with(&dest) && !target.exists() {
                fs::remove_file(link.path())?;
            }
        }
    }
    let mut folders: Vec<PathBuf> = fs::read_dir(dest.join("skills"))
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    folders.sort();
    let mut linked = 0;
    for folder in folders {
        let main = folder.join("SKILL.md");
        // A plugin-root path written as ../../ must resolve however opencode reads the link.
        // if let Ok(text) = fs::read_to_string(&main) {
        //     if text.contains("../../") {
        //         fs::write(&main, text.replace("../../", &format!("{}/", dest.display())))?;
        //     }
        // }
        // opencode reports the link's path, so "two directories above this SKILL.md" would miss:
        // the plugin root is named once, right after the frontmatter.
        if let Ok(text) = fs::read_to_string(&main) {
            let text = text.replace("../../", &format!("{}/", dest.display()));
            fs::write(&main, with_root_note(&text, &dest))?;
        }
        let Some(skill) = folder.file_name() else {
            continue;
        };
        let link = links.join(skill);
        match fs::read_link(&link) {
            Ok(target) if target == folder => linked += 1,
            // Another plugin's skill of the same name, or the user's own folder: left alone.
            Ok(target) if !target.starts_with(&staged) || target.exists() => notes.push(format!(
                "{}: name taken in ~/.config/opencode/skills",
                skill.to_string_lossy()
            )),
            Ok(_) => {
                fs::remove_file(&link)?;
                std::os::unix::fs::symlink(&folder, &link)?;
                linked += 1;
            }
            Err(_) if link.symlink_metadata().is_ok() => notes.push(format!(
                "{}: name taken in ~/.config/opencode/skills",
                skill.to_string_lossy()
            )),
            Err(_) => {
                std::os::unix::fs::symlink(&folder, &link)?;
                linked += 1;
            }
        }
    }
    paths::write_json(
        &marker,
        &json!({"version":entry.version, "source":source, "converter":OPENCODE_CONVERTER}),
    )?;
    notes.insert(0, format!("{linked} skills"));
    Ok(format!("installed ({})", notes.join("; ")))
}

/// A SKILL.md with one line after its frontmatter naming the plugin root, for opencode.
fn with_root_note(text: &str, root: &Path) -> String {
    let note = format!(
        "\nPlugin root: `{}` (what `CLAUDE_PLUGIN_ROOT` or \"two directories above this SKILL.md\" means here).\n",
        root.display()
    );
    let end = text
        .strip_prefix("---")
        .and_then(|rest| rest.find("\n---").map(|i| i + 3 + "\n---".len()))
        .and_then(|i| text[i..].find('\n').map(|j| i + j + 1));
    match end {
        Some(i) => format!("{}{note}{}", &text[..i], &text[i..]),
        None => format!("{}{text}", note.trim_start()),
    }
}

fn copy_tree(source: &Path, dest: &Path) -> Res<()> {
    if !source.exists() {
        return Ok(());
    }
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if SKIPPED.iter().any(|s| entry.file_name() == *s) {
            continue;
        }
        let target = dest.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, target)?;
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn copy_tree_missing(source: &Path, dest: &Path) -> Res<()> {
    if !source.exists() {
        return Ok(());
    }
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if SKIPPED.iter().any(|s| entry.file_name() == *s) {
            continue;
        }
        let target = dest.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree_missing(&entry.path(), &target)?;
        } else if target.symlink_metadata().is_err() {
            if kind.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(entry.path())?, target)?;
            } else if kind.is_file() {
                fs::copy(entry.path(), target)?;
            }
        }
    }
    Ok(())
}

fn copy_dir_without_skill_md(source: &Path, dest: &Path) -> Res<()> {
    if !source.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let fname = entry.file_name();
        if fname == "SKILL.md" || SKIPPED.iter().any(|s| fname == *s) {
            continue;
        }
        let target = dest.join(&fname);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree_missing(&entry.path(), &target)?;
        } else if target.symlink_metadata().is_err() {
            if kind.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(entry.path())?, target)?;
            } else if kind.is_file() {
                fs::copy(entry.path(), target)?;
            }
        }
    }
    Ok(())
}

fn remove_nested_claude_hooks(dest: &Path) {
    let nested_hooks = dest.join("hooks/hooks.json");
    if nested_hooks.symlink_metadata().is_ok() {
        let _ = fs::remove_file(&nested_hooks);
        if dest
            .join("hooks")
            .read_dir()
            .is_ok_and(|mut d| d.next().is_none())
        {
            let _ = fs::remove_dir(dest.join("hooks"));
        }
    }
}

fn collect_text_dir(dir: &Path, depth: usize, out: &mut String) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if SKIPPED.contains(&fname) || fname == "hooks.json" {
            continue;
        }
        if path.is_dir() && depth > 0 {
            collect_text_dir(&path, depth - 1, out);
        } else if path.is_file() && fs::metadata(&path).is_ok_and(|m| m.len() <= 512 * 1024) {
            if let Ok(content) = fs::read_to_string(&path) {
                out.push_str(&content);
                out.push('\n');
            }
        }
    }
}

fn collect_hook_text(source: &Path, command_text: &str) -> String {
    let mut text = String::from(command_text);
    text.push('\n');
    collect_text_dir(&source.join("hooks"), 1, &mut text);
    collect_text_dir(&source.join("agy"), 2, &mut text);
    text
}

fn copy_agy_overlay_support(source: &Path, dest: &Path) -> Res<()> {
    let agy_src = source.join("agy");
    if !agy_src.is_dir() {
        return Ok(());
    }
    let root_only = ["hooks.json", "plugin.json", "mcp_config.json", "agents", "sidecars"];
    let mut entries: Vec<_> = fs::read_dir(&agy_src)?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let mut created = false;
    for entry in entries {
        let fname = entry.file_name();
        if fname
            .to_str()
            .is_some_and(|s| root_only.contains(&s) || SKIPPED.contains(&s))
        {
            continue;
        }
        if !created {
            fs::create_dir_all(dest.join("agy"))?;
            created = true;
        }
        let target = dest.join("agy").join(&fname);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree_missing(&entry.path(), &target)?;
        } else if target.symlink_metadata().is_err() {
            if kind.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(entry.path())?, target)?;
            } else if kind.is_file() {
                fs::copy(entry.path(), target)?;
            }
        }
    }
    Ok(())
}

fn has_non_empty_native_hooks(value: &Value) -> bool {
    value.as_object().is_some_and(|map| {
        map.values()
            .any(|group| group.as_object().is_some_and(|events| !events.is_empty()))
    })
}

fn stage_hook_support(name: &str, source: &Path, dest: &Path, command_text: &str) -> Res<bool> {
    if source.join("hooks").is_dir() {
        copy_tree_missing(&source.join("hooks"), &dest.join("hooks"))?;
    }
    copy_agy_overlay_support(source, dest)?;
    remove_nested_claude_hooks(dest);

    for common_dir in ["scripts", "lib", "codex", "tools"] {
        let src_dir = source.join(common_dir);
        let dst_dir = dest.join(common_dir);
        if src_dir.is_dir() && dst_dir.symlink_metadata().is_err() {
            let measured = fs::canonicalize(&src_dir).unwrap_or_else(|_| src_dir.clone());
            if size(&measured) <= RESOURCE_CAP {
                copy_tree_missing(&src_dir, &dst_dir)?;
            }
        }
    }

    let hook_text = collect_hook_text(source, command_text);
    let reserved = [
        "skills",
        "SKILL.md",
        "plugin.json",
        "hooks.json",
        "mcp_config.json",
        "commands",
        "hooks",
        "agy",
    ];
    if let Ok(entries) = fs::read_dir(source) {
        let mut names: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let entry_name = e.file_name().into_string().ok()?;
                if entry_name.starts_with('.')
                    || reserved.contains(&entry_name.as_str())
                    || SKIPPED.contains(&entry_name.as_str())
                {
                    return None;
                }
                Some((entry_name, e.path()))
            })
            .collect();
        names.sort_by(|a, b| a.0.cmp(&b.0));
        for (entry_name, src_entry) in names {
            let dst_entry = dest.join(&entry_name);
            if dst_entry.symlink_metadata().is_ok() {
                continue;
            }
            let referenced = hook_text.contains(&format!("{entry_name}/"))
                || hook_text.contains(&format!("'{entry_name}'"))
                || hook_text.contains(&format!("\"{entry_name}\""))
                || hook_text.contains(&format!("/{entry_name}"));
            if !referenced {
                continue;
            }
            let measured = fs::canonicalize(&src_entry).unwrap_or_else(|_| src_entry.clone());
            if size(&measured) > RESOURCE_CAP {
                continue;
            }
            if src_entry.is_dir() {
                if src_entry.join("SKILL.md").is_file() {
                    copy_dir_without_skill_md(&src_entry, &dst_entry)?;
                } else {
                    copy_tree_missing(&src_entry, &dst_entry)?;
                }
            } else if src_entry.is_file() {
                fs::copy(&src_entry, &dst_entry)?;
            }
        }
    }

    let codex_manifest = source.join(".codex-plugin/plugin.json");
    if codex_manifest.is_file()
        && (name == "lean4" || hook_text.contains(".codex-plugin/plugin.json"))
    {
        let dst_manifest = dest.join(".codex-plugin/plugin.json");
        if dst_manifest.symlink_metadata().is_err() {
            fs::create_dir_all(dest.join(".codex-plugin"))?;
            fs::copy(&codex_manifest, &dst_manifest)?;
        }
    }

    // Confirm every ${CLAUDE_PLUGIN_ROOT}/<entry> or ${PLUGIN_ROOT}/<entry> referenced by hook commands exists in dest.
    for prefix in [
        "${CLAUDE_PLUGIN_ROOT}/",
        "$CLAUDE_PLUGIN_ROOT/",
        "${PLUGIN_ROOT}/",
        "$PLUGIN_ROOT/",
    ] {
        for (idx, _) in command_text.match_indices(prefix) {
            let rest = &command_text[idx + prefix.len()..];
            let top: String = rest
                .chars()
                .take_while(|c| !matches!(c, '/' | '"' | '\'' | '\\' | ' ' | '\t' | '\n' | ';'))
                .collect();
            if !top.is_empty()
                && source.join(&top).exists()
                && dest.join(&top).symlink_metadata().is_err()
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}
fn markdown_files(dir: &Path) -> Res<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "md") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}
// Never copied into a staged plugin.
const SKIPPED: [&str; 3] = [".git", "node_modules", "__pycache__"];

const AGY_MCP_KEYS: &[&str] = &[
    "command",
    "args",
    "env",
    "cwd",
    "url",
    "serverUrl",
    "headers",
    "oauth",
    "disabled",
    "enabledTools",
    "disabledTools",
    "tools",
    "timeoutSeconds",
    "variables",
    "authProviderType",
];

fn load_mcp_raw(source: &Path, manifest: &Value) -> Res<Option<Value>> {
    for rel in ["agy/mcp_config.json", "mcp_config.json", ".mcp.json"] {
        let path = source.join(rel);
        if path.is_file() {
            return Ok(Some(paths::read_json(&path)?));
        }
    }
    match &manifest["mcpServers"] {
        Value::String(rel) => {
            let clean = rel.trim_start_matches("./");
            if !clean.is_empty() && !clean.split('/').any(|p| p == "..") {
                let path = source.join(clean);
                if path.is_file() {
                    return Ok(Some(paths::read_json(&path)?));
                }
            }
        }
        Value::Object(map) if !map.is_empty() => {
            return Ok(Some(json!({"mcpServers": map})));
        }
        _ => {}
    }
    Ok(None)
}

fn extract_mcp_servers(raw: &Value) -> Option<&serde_json::Map<String, Value>> {
    if let Some(servers) = raw.get("mcpServers").and_then(Value::as_object) {
        return Some(servers);
    }
    let obj = raw.as_object()?;
    if obj.values().any(|v| {
        v.as_object().is_some_and(|m| {
            m.contains_key("command") || m.contains_key("url") || m.contains_key("serverUrl")
        })
    }) {
        return Some(obj);
    }
    None
}

fn strip_claude_client_param(url: &str) -> String {
    let (without_frag, frag) = match url.find('#') {
        Some(i) => (&url[..i], &url[i..]),
        None => (url, ""),
    };
    let Some((base, query)) = without_frag.split_once('?') else {
        return url.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && *pair != "client=claude-code-plugin")
        .collect();
    if kept.is_empty() {
        format!("{base}{frag}")
    } else {
        format!("{base}?{}{frag}", kept.join("&"))
    }
}

fn replace_mcp_vars(value: &mut Value) {
    match value {
        Value::String(s) => {
            *s = s
                .replace("${CLAUDE_PLUGIN_ROOT}", "${PLUGIN_ROOT}")
                .replace("$CLAUDE_PLUGIN_ROOT", "${PLUGIN_ROOT}")
                .replace("${CLAUDE_PLUGIN_DATA}", "${PLUGIN_DATA}")
                .replace("$CLAUDE_PLUGIN_DATA", "${PLUGIN_DATA}");
        }
        Value::Array(values) => {
            for v in values {
                replace_mcp_vars(v);
            }
        }
        Value::Object(values) => {
            for v in values.values_mut() {
                replace_mcp_vars(v);
            }
        }
        _ => {}
    }
}

fn stage_mcp_referenced_entries(source: &Path, dest: &Path, text: &str) -> Res<()> {
    let reserved = [
        "skills",
        "SKILL.md",
        "plugin.json",
        "hooks.json",
        "mcp_config.json",
        "commands",
    ];
    for prefix in [
        "${CLAUDE_PLUGIN_ROOT}/",
        "$CLAUDE_PLUGIN_ROOT/",
        "${PLUGIN_ROOT}/",
        "$PLUGIN_ROOT/",
    ] {
        for (idx, _) in text.match_indices(prefix) {
            let rest = &text[idx + prefix.len()..];
            let top: String = rest
                .chars()
                .take_while(|c| !matches!(c, '/' | '"' | '\'' | '\\' | ' ' | '\t' | '\n' | ','))
                .collect();
            if top.is_empty()
                || top.starts_with('.')
                || reserved.contains(&top.as_str())
                || SKIPPED.contains(&top.as_str())
            {
                continue;
            }
            let src_entry = source.join(&top);
            let dst_entry = dest.join(&top);
            if !src_entry.exists() || dst_entry.symlink_metadata().is_ok() {
                continue;
            }
            let measured = fs::canonicalize(&src_entry).unwrap_or_else(|_| src_entry.clone());
            if size(&measured) > RESOURCE_CAP {
                continue;
            }
            if src_entry.is_dir() {
                copy_tree_missing(&src_entry, &dst_entry)?;
            } else if src_entry.is_file() {
                fs::copy(&src_entry, &dst_entry)?;
            }
        }
    }
    Ok(())
}

fn rewrite_command_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find("](../") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + "](../".len()..];
        if after.starts_with("../") || after.starts_with("..)") {
            out.push_str("](../");
        } else {
            out.push_str("](../../");
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn replace_slash_command_ref(text: &str, plugin: &str, cmd: &str, skill: &str) -> String {
    let needle = format!("/{plugin}:{cmd}");
    let replacement = format!("/{plugin}:{skill}");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find(&needle) {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + needle.len()..];
        let boundary = !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if boundary {
            out.push_str(&replacement);
        } else {
            out.push_str(&needle);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(3);
    let mut cut: String = collapsed.chars().take(keep).collect();
    if let Some(pos) = cut.rfind(' ') {
        if pos >= keep / 2 {
            cut.truncate(pos);
        }
    }
    format!("{}...", cut.trim_end_matches(|c: char| c.is_whitespace() || ",;:.".contains(c)))
}

fn extract_frontmatter_description(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.first() != Some(&"---") {
        return None;
    }
    let end = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, l)| **l == "---")
        .map(|(i, _)| i)?;
    let mut i = 1;
    while i < end {
        let line = lines[i];
        if !line.starts_with(char::is_whitespace) {
            if let Some((key, val)) = line.split_once(':') {
                if key.trim() == "description" {
                    let trimmed = val.trim();
                    let mut parts = Vec::new();
                    if !matches!(trimmed, "" | ">" | ">-" | "|" | "|-") {
                        parts.push(trimmed.trim_matches(['"', '\'']).to_string());
                    }
                    let mut j = i + 1;
                    while j < end
                        && (lines[j].starts_with(char::is_whitespace) || lines[j].trim().is_empty())
                    {
                        let t = lines[j].trim();
                        if !t.is_empty() {
                            parts.push(t.to_string());
                        }
                        j += 1;
                    }
                    let joined = parts.join(" ");
                    if !joined.is_empty() {
                        return Some(joined);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn primary_skill_description(name: &str, dest: &Path) -> Option<String> {
    let primary = dest.join("skills").join(name).join("SKILL.md");
    if let Ok(text) = fs::read_to_string(&primary) {
        if let Some(desc) = extract_frontmatter_description(&text) {
            return Some(truncate_chars(&desc, 160));
        }
    }
    let mut dirs: Vec<PathBuf> = fs::read_dir(dest.join("skills"))
        .map(|e| e.flatten().map(|d| d.path()).collect())
        .unwrap_or_default();
    dirs.sort();
    for dir in dirs {
        if let Ok(text) = fs::read_to_string(dir.join("SKILL.md")) {
            if let Some(desc) = extract_frontmatter_description(&text) {
                return Some(truncate_chars(&desc, 160));
            }
        }
    }
    None
}

fn valid_https_url(val: &Value) -> Option<String> {
    val.as_str()
        .map(str::trim)
        .filter(|s| s.starts_with("https://"))
        .map(String::from)
}

fn sanitize_author(val: &Value) -> Option<Value> {
    match val {
        Value::String(s) if !s.trim().is_empty() => Some(json!(s.trim())),
        Value::Object(map) => {
            let name = map.get("name").and_then(Value::as_str)?.trim();
            if name.is_empty() {
                return None;
            }
            let mut out = serde_json::Map::new();
            out.insert("name".into(), json!(name));
            if let Some(email) = map
                .get("email")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.insert("email".into(), json!(email));
            }
            if let Some(url) = map.get("url").and_then(valid_https_url) {
                out.insert("url".into(), json!(url));
            }
            Some(Value::Object(out))
        }
        _ => None,
    }
}

fn sanitize_repository(val: &Value) -> Option<Value> {
    match val {
        Value::String(_) => valid_https_url(val).map(Value::String),
        Value::Object(map) => {
            let url = map.get("url").and_then(valid_https_url)?;
            let mut out = serde_json::Map::new();
            if let Some(kind) = map
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.insert("type".into(), json!(kind));
            }
            out.insert("url".into(), json!(url));
            Some(Value::Object(out))
        }
        _ => None,
    }
}

fn write_agy_manifest(name: &str, version: &str, source: &Path, dest: &Path) -> Res<()> {
    // Merge lowest-to-highest precedence: codex < claude < .antigravity-plugin < agy/plugin.json
    let mut merged = serde_json::Map::new();
    for rel in [
        ".codex-plugin/plugin.json",
        ".claude-plugin/plugin.json",
        ".antigravity-plugin/plugin.json",
        "agy/plugin.json",
    ] {
        let path = source.join(rel);
        if path.is_file() {
            if let Ok(Value::Object(map)) = paths::read_json::<Value>(&path) {
                for (k, v) in map {
                    merged.insert(k, v);
                }
            }
        }
    }
    let mut out = serde_json::Map::new();
    out.insert(
        "$schema".into(),
        json!("https://antigravity.google/schemas/v1/plugin.json"),
    );
    out.insert("name".into(), json!(name));
    if let Some(display) = merged
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("displayName".into(), json!(display));
    }
    let desc = merged
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| primary_skill_description(name, dest))
        .unwrap_or_default();
    out.insert("description".into(), json!(desc));
    out.insert("version".into(), json!(version));
    if let Some(author) = merged.get("author").and_then(sanitize_author) {
        out.insert("author".into(), author);
    }
    if let Some(homepage) = merged.get("homepage").and_then(valid_https_url) {
        out.insert("homepage".into(), json!(homepage));
    }
    if let Some(repo) = merged.get("repository").and_then(sanitize_repository) {
        out.insert("repository".into(), repo);
    }
    if let Some(license) = merged
        .get("license")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("license".into(), json!(license));
    }
    if let Some(keywords) = merged.get("keywords").and_then(Value::as_array) {
        let clean: Vec<Value> = keywords
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| json!(s))
            .collect();
        if !clean.is_empty() {
            out.insert("keywords".into(), Value::Array(clean));
        }
    }
    if let Some(logo) = merged
        .get("logo")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s.starts_with('/')
                && !s.contains("://")
                && !s.split('/').any(|p| p == "..")
                && [".svg", ".png", ".jpg", ".jpeg", ".webp"]
                    .iter()
                    .any(|ext| s.to_ascii_lowercase().ends_with(ext))
        })
    {
        let logo_clean = logo.trim_start_matches("./");
        let src_logo = source.join(logo_clean);
        if src_logo.is_file() {
            let dst_logo = dest.join(logo_clean);
            if dst_logo.symlink_metadata().is_err() {
                if let Some(parent) = dst_logo.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&src_logo, &dst_logo)?;
            }
            out.insert("logo".into(), json!(logo_clean));
        }
    }
    if let Some(prompts) = merged.get("suggestedPrompts").and_then(Value::as_array) {
        let clean: Vec<Value> = prompts
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(3)
            .map(|s| json!(s))
            .collect();
        if !clean.is_empty() {
            out.insert("suggestedPrompts".into(), Value::Array(clean));
        }
    }
    if merged.get("disabled") == Some(&Value::Bool(true)) {
        out.insert("disabled".into(), json!(true));
    }
    paths::write_json(&dest.join("plugin.json"), &Value::Object(out))
}

fn materialize_top_level_symlinks(source: &Path, dest: &Path) -> Res<()> {
    let reserved = [
        "skills",
        "SKILL.md",
        "plugin.json",
        "hooks.json",
        "mcp_config.json",
        "commands",
        "agents",
        "rules",
        "agy",
    ];
    let Ok(entries) = fs::read_dir(source) else {
        return Ok(());
    };
    let mut items: Vec<_> = entries.flatten().collect();
    items.sort_by_key(|e| e.file_name());
    for entry in items {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_symlink() {
            continue;
        }
        let Ok(entry_name) = entry.file_name().into_string() else {
            continue;
        };
        if entry_name.starts_with('.')
            || reserved.contains(&entry_name.as_str())
            || SKIPPED.contains(&entry_name.as_str())
        {
            continue;
        }
        let dst_entry = dest.join(&entry_name);
        if dst_entry.symlink_metadata().is_ok() {
            continue;
        }
        let Ok(canon) = fs::canonicalize(entry.path()) else {
            continue;
        };
        if !canon.starts_with(source) || !canon.is_dir() || size(&canon) > RESOURCE_CAP {
            continue;
        }
        let rel_target = canon.strip_prefix(source).ok();
        let target_top = rel_target
            .and_then(|p| p.components().next())
            .and_then(|c| c.as_os_str().to_str());
        if target_top.is_some_and(|top| dest.join(top).exists()) {
            copy_tree_missing(&entry.path(), &dst_entry)?;
        }
    }
    Ok(())
}

// fn build_agy(name: &str, version: &str, source: &Path, dest: &Path) -> Res<()> {
fn build_agy(
    name: &str,
    version: &str,
    source: &Path,
    dest: &Path,
    skills: &[String],
) -> Res<Vec<String>> {
    let manifest_path = source.join(".claude-plugin/plugin.json");
    let manifest: Value = if manifest_path.is_file() {
        paths::read_json(&manifest_path)?
    } else {
        json!({})
    };
    let installed = crate::usage::user_home()
        .join(".gemini/config/plugins")
        .join(name);
    let mut notes = stage_skills(name, source, dest, skills, &installed)?;
    // Strip any unconverted Claude hooks/hooks.json copied inside a root-skill folder (e.g. yu-writing-taste).
    if let Ok(skill_dirs) = fs::read_dir(dest.join("skills")) {
        for entry in skill_dirs.flatten() {
            remove_nested_claude_hooks(&entry.path());
        }
    }
    copy_tree(&source.join("bin"), &dest.join("bin"))?;
    if source.join("keyfob.json").is_file() && dest.join("keyfob.json").symlink_metadata().is_err() {
        fs::copy(source.join("keyfob.json"), dest.join("keyfob.json"))?;
    }
    if source.join("sidecars").is_dir() {
        copy_tree_missing(&source.join("sidecars"), &dest.join("sidecars"))?;
    }
    if source.join("agy/sidecars").is_dir() {
        copy_tree_missing(&source.join("agy/sidecars"), &dest.join("sidecars"))?;
    }
    if source.join("rules").is_dir() {
        copy_tree(&source.join("rules"), &dest.join("rules"))?;
    }
    if source.join("AGENTS.md").is_file() {
        // AGY only loads plugin rules from rules/; a root AGENTS.md triggers strict validation warnings.
        let root_agents = dest.join("AGENTS.md");
        if root_agents.symlink_metadata().is_ok() {
            let _ = fs::remove_file(&root_agents);
        }
        fs::create_dir_all(dest.join("rules"))?;
        fs::copy(source.join("AGENTS.md"), dest.join("rules/AGENTS.md"))?;
    }
    let mut converted_cmds: Vec<(String, String)> = Vec::new();
    let mut extra_md_text = String::new();
    for path in markdown_files(&source.join("commands"))? {
        let cmd = path.file_stem().unwrap().to_string_lossy().into_owned();
        // Prefer bare `<cmd>` when non-colliding so AGY exposes `/<plugin>:<cmd>` and `/<cmd>`.
        let skill = if dest.join("skills").join(&cmd).symlink_metadata().is_err() {
            cmd.clone()
        } else {
            format!("{name}-{cmd}")
        };
        let dir = dest.join("skills").join(&skill);
        // A copied skill may be a symlink; do not overwrite it through the link.
        if dir.symlink_metadata().is_ok() {
            return Err(Error::new(
                1,
                format!("command skill collides with existing skill: {skill}"),
            ));
        }
        fs::create_dir_all(&dir)?;
        let content = rewrite_command_links(&fs::read_to_string(&path)?);
        let staged_text = skill_frontmatter(&content, &skill);
        extra_md_text.push_str(&staged_text);
        extra_md_text.push('\n');
        fs::write(dir.join("SKILL.md"), staged_text)?;
        converted_cmds.push((cmd, skill));
    }
    for path in markdown_files(&source.join("agents"))? {
        let dir = dest.join("agents");
        fs::create_dir_all(&dir)?;
        let stem = path.file_stem().unwrap().to_string_lossy();
        let staged_text = agent_frontmatter(&fs::read_to_string(&path)?, &stem);
        extra_md_text.push_str(&staged_text);
        extra_md_text.push('\n');
        fs::write(dir.join(path.file_name().unwrap()), staged_text)?;
    }
    for path in markdown_files(&source.join("agy/agents"))? {
        let dir = dest.join("agents");
        fs::create_dir_all(&dir)?;
        let stem = path.file_stem().unwrap().to_string_lossy();
        let staged_text = agent_frontmatter(&fs::read_to_string(&path)?, &stem);
        extra_md_text.push_str(&staged_text);
        extra_md_text.push('\n');
        fs::write(dir.join(path.file_name().unwrap()), staged_text)?;
    }
    for file in markdown_under(&dest.join("rules")) {
        if let Ok(t) = fs::read_to_string(&file) {
            extra_md_text.push_str(&t);
            extra_md_text.push('\n');
        }
    }
    if !extra_md_text.is_empty() {
        let (copy, _) = referenced(source, &extra_md_text, false, &BTreeSet::new())?;
        for entry in copy {
            let src_entry = source.join(&entry);
            let target = dest.join(&entry);
            if target.symlink_metadata().is_err() {
                if src_entry.is_dir() {
                    copy_tree(&src_entry, &target)?;
                } else {
                    fs::copy(&src_entry, &target)?;
                }
            }
        }
    }
    if source.join("AGENTS.md").is_file() || !converted_cmds.is_empty() {
        let has_root_agents = source.join("AGENTS.md").is_file();
        for sub in ["skills", "agents"] {
            for file in markdown_under(&dest.join(sub)) {
                if let Ok(mut text) = fs::read_to_string(&file) {
                    let orig = text.clone();
                    if has_root_agents && text.contains("../../AGENTS.md") {
                        text = text.replace("../../AGENTS.md", "../../rules/AGENTS.md");
                    }
                    for (cmd, skill) in &converted_cmds {
                        let from3 = format!("../../../commands/{cmd}.md");
                        let to3 = format!("../../../skills/{skill}/SKILL.md");
                        if text.contains(&from3) {
                            text = text.replace(&from3, &to3);
                        }
                        let from2 = format!("../../commands/{cmd}.md");
                        let to2 = format!("../../skills/{skill}/SKILL.md");
                        if text.contains(&from2) {
                            text = text.replace(&from2, &to2);
                        }
                        if skill != cmd {
                            text = replace_slash_command_ref(&text, name, cmd, skill);
                        }
                    }
                    if text != orig {
                        fs::write(&file, text)?;
                    }
                }
            }
        }
    }
    if let Some(raw_mcp) = load_mcp_raw(source, &manifest)? {
        if let Some(servers) = extract_mcp_servers(&raw_mcp) {
            let raw_text = raw_mcp.to_string();
            stage_mcp_referenced_entries(source, dest, &raw_text)?;
            let installed_str = installed.to_string_lossy();
            let mut out_servers = serde_json::Map::new();
            for (srv_name, srv_val) in servers {
                let Some(srv) = srv_val.as_object() else {
                    continue;
                };
                let raw_url = srv
                    .get("serverUrl")
                    .or_else(|| srv.get("url"))
                    .and_then(Value::as_str);
                let is_sse = srv.get("type").and_then(Value::as_str) == Some("sse")
                    || raw_url.is_some_and(|u| {
                        u.split(['?', '#'])
                            .next()
                            .is_some_and(|p| p.ends_with("/sse"))
                    });
                if is_sse {
                    notes.push(format!(
                        "mcp {srv_name}: legacy SSE transport is unsupported by agy; bridge with mcp-remote"
                    ));
                }
                let mut clean = serde_json::Map::new();
                for (k, v) in srv {
                    if !AGY_MCP_KEYS.contains(&k.as_str()) {
                        continue;
                    }
                    let key = if k == "url" && !srv.contains_key("serverUrl") {
                        "serverUrl".to_string()
                    } else {
                        k.clone()
                    };
                    let mut val = v.clone();
                    if key == "command" {
                        // AGY does not expand ${PLUGIN_ROOT} inside "command", only in args/env/cwd.
                        replace_root_native(&mut val, &installed_str);
                    } else {
                        replace_mcp_vars(&mut val);
                    }
                    if matches!(key.as_str(), "serverUrl" | "url") {
                        if let Value::String(u) = &mut val {
                            *u = strip_claude_client_param(u);
                        }
                    }
                    clean.insert(key, val);
                }
                if !clean.is_empty() {
                    out_servers.insert(srv_name.clone(), Value::Object(clean));
                }
            }
            if !out_servers.is_empty() {
                paths::write_json(
                    &dest.join("mcp_config.json"),
                    &json!({"mcpServers": out_servers}),
                )?;
            }
        }
    }
    let native_hooks = [
        source.join("agy/hooks.json"),
        source.join("hooks.json"),
        source.join(".antigravity-plugin/hooks.json"),
    ]
    .into_iter()
    .find(|p| p.is_file());
    let claude_hooks = source.join("hooks/hooks.json");
    if let Some(native_path) = native_hooks {
        let mut value: Value = paths::read_json(&native_path)?;
        if has_non_empty_native_hooks(&value) {
            let self_contained = stage_hook_support(name, source, dest, &value.to_string())?;
            let hook_root = if self_contained {
                installed.as_path()
            } else {
                source
            };
            replace_root_native(&mut value, &hook_root.to_string_lossy());
            paths::write_json(&dest.join("hooks.json"), &value)?;
        } else {
            let _ = fs::remove_file(dest.join("hooks.json"));
            remove_nested_claude_hooks(dest);
        }
    } else if claude_hooks.is_file() {
        let value: Value = paths::read_json(&claude_hooks)?;
        if let Some(converted_installed) = convert_hooks(name, &value, &installed)? {
            let self_contained = stage_hook_support(name, source, dest, &value.to_string())?;
            let final_hooks = if self_contained {
                converted_installed
            } else {
                convert_hooks(name, &value, source)?.unwrap()
            };
            paths::write_json(&dest.join("hooks.json"), &final_hooks)?;
        } else {
            // Never emit an empty `{"<name>":{}}` hooks.json when zero events convert.
            let _ = fs::remove_file(dest.join("hooks.json"));
            remove_nested_claude_hooks(dest);
        }
    } else {
        remove_nested_claude_hooks(dest);
    }
    materialize_top_level_symlinks(source, dest)?;
    // G1: Expand any remaining ${CLAUDE_PLUGIN_ROOT} / $CLAUDE_PLUGIN_ROOT across skills, agents, and rules.
    let installed_str = installed.to_string_lossy();
    for sub in ["skills", "agents", "rules"] {
        for file in markdown_under(&dest.join(sub)) {
            if let Ok(text) = fs::read_to_string(&file) {
                if text.contains("${CLAUDE_PLUGIN_ROOT}") || text.contains("$CLAUDE_PLUGIN_ROOT") {
                    fs::write(
                        &file,
                        text.replace("${CLAUDE_PLUGIN_ROOT}", &installed_str)
                            .replace("$CLAUDE_PLUGIN_ROOT", &installed_str),
                    )?;
                }
            }
        }
    }
    write_agy_manifest(name, version, source, dest)?;
    Ok(notes)
}

// Stage each skill Claude Code loads from the plugin, as its Claude-native SKILL.md with every
// plugin file it refers to copied beside it. agy reads only inside the installed plugin
// (~/.gemini/config/plugins/<name>/): a read of the Claude install path is soft-denied in
// headless runs, and `agy plugin install` refuses a symlink leaving the plugin (agy 1.5.7).
// - skills/<s>/SKILL.md, or the SKILL.md its adapter shim points at (`../../SKILL.md`);
// - the folders the marketplace entry or plugin manifest lists under `skills`;
// - else a root SKILL.md, as skill <name>.
// A root SKILL.md's plugin files go beside it in skills/<s>/; a skill folder's `../../X` and
// `${CLAUDE_PLUGIN_ROOT}/X` go to the staged plugin root, and the variable becomes its install path.
// fn stage_skills(name: &str, source: &Path, dest: &Path, extra: &[String]) -> Res<Vec<String>> {
// installed: where the host reads the staged plugin (agy: its plugin folder; opencode: dest itself).
fn stage_skills(
    name: &str,
    source: &Path,
    dest: &Path,
    extra: &[String],
    installed: &Path,
) -> Res<Vec<String>> {
    let mut skills: Vec<(String, PathBuf)> = Vec::new();
    let mut dirs: Vec<PathBuf> = fs::read_dir(source.join("skills"))
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    dirs.sort();
    for dir in dirs {
        let (Ok(text), Some(skill)) = (
            fs::read_to_string(dir.join("SKILL.md")),
            dir.file_name().and_then(|n| n.to_str()).map(String::from),
        ) else {
            continue;
        };
        let target = shim_target(&text, source).unwrap_or(dir);
        skills.push((skill, target));
    }
    for path in extra {
        let path = path.trim_start_matches("./").trim_end_matches('/');
        if path.split('/').any(|part| part == "..") {
            continue;
        }
        let dir = source.join(path);
        let skill = match dir.file_name().and_then(|n| n.to_str()) {
            Some(skill) if !path.is_empty() => skill.to_string(),
            _ => name.to_string(),
        };
        if dir.join("SKILL.md").is_file() {
            skills.push((skill, dir));
        }
    }
    if skills.is_empty() && source.join("SKILL.md").is_file() {
        skills.push((name.into(), source.into()));
    }
    let installed = installed.to_path_buf();
    let mut planned: Vec<(String, PathBuf)> = Vec::new();
    for (skill, dir) in skills {
        if planned.iter().any(|(s, d)| *s == skill || *d == dir)
            || !skill
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || skill.starts_with('.')
        {
            continue;
        }
        planned.push((skill, dir));
    }
    let has_non_root = planned.iter().any(|(_, dir)| dir != source);
    let mut notes = Vec::new();
    for (skill, dir) in planned {
        let out = dest.join("skills").join(&skill);
        let root = dir == source;
        if root {
            fs::create_dir_all(&out)?;
            let text = fs::read_to_string(dir.join("SKILL.md"))?;
            // agy wants the skill's name to match its folder and clean frontmatter.
            fs::write(out.join("SKILL.md"), skill_frontmatter(&text, &skill))?;
        } else {
            copy_tree(&dir, &out)?;
            // G7: Normalize non-root SKILL.md frontmatter too (folder/name match, strip Claude-only keys).
            let skill_md = out.join("SKILL.md");
            if let Ok(text) = fs::read_to_string(&skill_md) {
                if skill_md
                    .symlink_metadata()
                    .is_ok_and(|m| m.file_type().is_symlink())
                {
                    let _ = fs::remove_file(&skill_md);
                }
                fs::write(&skill_md, skill_frontmatter(&text, &skill))?;
            }
        }
        let local_entries: BTreeSet<String> = if root {
            BTreeSet::new()
        } else {
            fs::read_dir(&out)
                .map(|entries| {
                    entries
                        .flatten()
                        .filter_map(|e| e.file_name().into_string().ok())
                        .collect()
                })
                .unwrap_or_default()
        };
        // Where the plugin root's files go, and where agy will find them once installed.
        let (image, image_installed) = if root {
            (out.clone(), installed.join("skills").join(&skill))
        } else {
            (dest.to_path_buf(), installed.clone())
        };
        let mut text = String::new();
        for file in markdown_under(&out) {
            text.push_str(&fs::read_to_string(file).unwrap_or_default());
            text.push('\n');
        }
        let (copy, left) = referenced(source, &text, root, &local_entries)?;
        let mut rewritten = vec![(out.clone(), image_installed.clone())];
        for entry in copy {
            let src_entry = source.join(&entry);
            let target = image.join(&entry);
            if target.symlink_metadata().is_err() {
                if src_entry.is_dir() {
                    copy_tree(&src_entry, &target)?;
                } else {
                    fs::copy(&src_entry, &target)?;
                }
                rewritten.push((target, image_installed.clone()));
            }
            // Multi-skill plugins with both a root skill and sibling skills/<other>/ need shared
            // root directories reachable at plugin root dest/ as well as inside the root skill.
            if root && has_non_root && src_entry.is_dir() {
                let root_target = dest.join(&entry);
                if root_target.symlink_metadata().is_err() {
                    copy_tree(&src_entry, &root_target)?;
                    rewritten.push((root_target, installed.clone()));
                }
            }
        }
        for (entry, size) in left {
            notes.push(format!(
                "{skill}: left out {entry}, {:.1} MB",
                size as f64 / 1_048_576.0
            ));
        }
        for (folder, rewrite_root) in rewritten {
            for file in markdown_under(&folder) {
                let text = fs::read_to_string(&file)?;
                if text.contains("CLAUDE_PLUGIN_ROOT") {
                    let path = rewrite_root.to_string_lossy();
                    fs::write(
                        &file,
                        text.replace("${CLAUDE_PLUGIN_ROOT}", &path)
                            .replace("$CLAUDE_PLUGIN_ROOT", &path),
                    )?;
                }
            }
        }
        let bytes = fs::metadata(out.join("SKILL.md")).map_or(0, |m| m.len());
        if bytes > SKILL_LIMIT {
            notes.push(format!("{skill}: SKILL.md is {bytes} bytes, over agy's 24 KB"));
        }
    }
    Ok(notes)
}

// An adapter shim (skills/<s>/SKILL.md deferring to `../../SKILL.md` or `../../<dir>/SKILL.md`)
// gives the folder of the Claude-native SKILL.md it points at.
fn shim_target(text: &str, source: &Path) -> Option<PathBuf> {
    text.match_indices("../../").find_map(|(i, _)| {
        let rest = &text[i + "../../".len()..];
        let middle = &rest[..rest.find("SKILL.md")?];
        let folder = middle.strip_suffix('/').unwrap_or(middle);
        let plain = folder.is_empty()
            || (middle.ends_with('/')
                && !folder.starts_with('.')
                && folder
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)));
        let dir = source.join(folder);
        (plain && dir.join("SKILL.md").is_file()).then_some(dir)
    })
}

// Whether text names the plugin-root entry as a path: after `../../`, `${CLAUDE_PLUGIN_ROOT}/`,
// `$PLUGIN_ROOT/`, or `<plugin-root>/`, or standing on its own (`bare` for a root SKILL.md,
// or `bare_dir` for a plugin-root directory not shadowed by a skill-local directory).
fn names(text: &str, entry: &str, dir: bool, bare: bool, bare_dir: bool) -> bool {
    let path = |c: char| c.is_alphanumeric() || "_-./".contains(c);
    let needle = if dir {
        format!("{entry}/")
    } else {
        entry.to_string()
    };
    let allow_bare = bare || (dir && bare_dir);
    text.match_indices(&needle).any(|(i, _)| {
        let (before, after) = (&text[..i], &text[i + needle.len()..]);
        (dir || !after.starts_with(|c: char| c.is_alphanumeric() || "_-".contains(c)))
            && ([
                "../../",
                "CLAUDE_PLUGIN_ROOT}/",
                "CLAUDE_PLUGIN_ROOT/",
                "PLUGIN_ROOT}/",
                "PLUGIN_ROOT/",
                "<plugin-root>/",
            ]
            .iter()
            .any(|p| before.ends_with(p))
                || allow_bare && !before.strip_suffix("./").unwrap_or(before).ends_with(path))
    })
}

// The plugin-root entries a skill's Markdown refers to, followed through the Markdown they hold;
// an entry over RESOURCE_CAP is returned apart with its size and not followed.
type Referenced = (Vec<String>, Vec<(String, u64)>);
fn referenced(
    source: &Path,
    text: &str,
    bare: bool,
    local_entries: &BTreeSet<String>,
) -> Res<Referenced> {
    let mut entries: Vec<(String, bool)> = fs::read_dir(source)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let path = e.path();
            if !path.exists() {
                return None;
            }
            let reserved = [
                "skills",
                "SKILL.md",
                "plugin.json",
                "hooks.json",
                "mcp_config.json",
                "commands",
            ];
            (!name.starts_with('.')
                && !reserved.contains(&name.as_str())
                && !SKIPPED.contains(&name.as_str()))
            .then(|| (name, path.is_dir()))
        })
        .collect();
    entries.sort();
    let (mut copy, mut left): Referenced = (Vec::new(), Vec::new());
    let mut texts = vec![text.to_string()];
    while let Some(text) = texts.pop() {
        for (entry, dir) in &entries {
            let bare_dir = !local_entries.contains(entry);
            if copy.contains(entry)
                || left.iter().any(|(e, _)| e == entry)
                || !names(&text, entry, *dir, bare, bare_dir)
            {
                continue;
            }
            let entry_path = source.join(entry);
            let measured = fs::canonicalize(&entry_path).unwrap_or(entry_path);
            let size = size(&measured);
            if size > RESOURCE_CAP {
                left.push((entry.clone(), size));
                continue;
            }
            copy.push(entry.clone());
            for file in markdown_under(&measured) {
                texts.push(fs::read_to_string(file).unwrap_or_default());
            }
        }
    }
    copy.sort();
    Ok((copy, left))
}
fn size(path: &Path) -> u64 {
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| !SKIPPED.iter().any(|s| e.file_name() == *s))
                .map(|e| size(&e.path()))
                .sum()
        })
        .unwrap_or(0)
}
// Markdown files at or under path (a file counts if it is Markdown), skipping SKIPPED folders.
fn markdown_under(path: &Path) -> Vec<PathBuf> {
    let Ok(meta) = path.symlink_metadata() else {
        return Vec::new();
    };
    if !meta.is_dir() {
        return if path.extension().is_some_and(|e| e == "md") {
            vec![path.into()]
        } else {
            Vec::new()
        };
    }
    let mut files: Vec<PathBuf> = fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| !SKIPPED.iter().any(|s| e.file_name() == *s))
                .flat_map(|e| markdown_under(&e.path()))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

fn replace_root_native(value: &mut Value, root: &str) {
    match value {
        Value::String(s) => {
            *s = s
                .replace("${CLAUDE_PLUGIN_ROOT}", root)
                .replace("$CLAUDE_PLUGIN_ROOT", root)
                .replace("${PLUGIN_ROOT}", root)
                .replace("$PLUGIN_ROOT", root)
        }
        Value::Array(values) => {
            for v in values {
                replace_root_native(v, root);
            }
        }
        Value::Object(values) => {
            for v in values.values_mut() {
                replace_root_native(v, root);
            }
        }
        _ => {}
    }
}

fn split_frontmatter<'a>(text: &'a str) -> (Vec<Vec<&'a str>>, &'a str) {
    let lines: Vec<&str> = text.lines().collect();
    let end = if lines.first() == Some(&"---") {
        lines
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, l)| **l == "---")
            .map(|(i, _)| i)
    } else {
        None
    };
    let Some(end) = end else {
        return (Vec::new(), text);
    };
    let mut fields: Vec<Vec<&str>> = Vec::new();
    for line in &lines[1..end] {
        if !line.starts_with(char::is_whitespace) && line.contains(':') {
            fields.push(vec![line]);
        } else if let Some(field) = fields.last_mut() {
            field.push(line);
        }
    }
    // Find byte slice of body after the closing `---` line without losing trailing newline.
    let mut offset = 0usize;
    for (idx, line) in text.split_inclusive('\n').enumerate() {
        offset += line.len();
        if idx == end {
            return (fields, &text[offset..]);
        }
    }
    (fields, "")
}

fn parse_yaml_list(field: &[&str]) -> Vec<String> {
    let mut items = Vec::new();
    let first_val = field[0].split_once(':').map(|(_, v)| v).unwrap_or("");
    let push_tokens = |raw: &str, out: &mut Vec<String>| {
        for part in raw.split(',') {
            let item = part
                .trim()
                .trim_matches(|c| "[]\"'".contains(c))
                .trim()
                .trim_start_matches('-')
                .trim()
                .trim_matches(|c| "\"'".contains(c))
                .trim();
            if !item.is_empty() {
                out.push(item.to_string());
            }
        }
    };
    push_tokens(first_val, &mut items);
    for line in field.iter().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        push_tokens(trimmed, &mut items);
    }
    items
}

fn field_has_value(field: &[&str]) -> bool {
    let val = field[0].split_once(':').map(|(_, v)| v.trim()).unwrap_or("");
    if !val.is_empty() && !matches!(val, ">" | ">-" | "|" | "|-" | "\"\"" | "''") {
        return true;
    }
    field.iter().skip(1).any(|l| !l.trim().is_empty())
}

fn fallback_description(body: &str, fallback_name: &str) -> String {
    let candidate = body
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && !line.starts_with("```")
                && !line.starts_with("---")
                && !line.starts_with("<!--")
        })
        .map(|line| {
            line.trim_start_matches(|c: char| "#>-* \t".contains(c))
                .trim()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_name);
    let truncated = truncate_chars(candidate, 160);
    serde_json::to_string(&truncated).unwrap_or_else(|_| format!("\"{fallback_name}\""))
}

fn map_agy_model(raw: &str) -> &'static str {
    let lower = raw.trim().trim_matches(['\'', '"']).to_ascii_lowercase();
    if lower == "haiku" || lower.starts_with("claude-haiku") || lower == "flash_lite" {
        "flash_lite"
    } else if lower == "sonnet" || lower.starts_with("claude-sonnet") || lower == "flash" {
        "flash"
    } else if lower == "opus" || lower.starts_with("claude-opus") || lower == "pro" {
        "pro"
    } else {
        "inherit"
    }
}

/// Normalize skill/command frontmatter for AGY (G7):
/// - enforce `name: <skill>` matching the folder
/// - strip Claude-only keys (`allowed-tools`, `argument-hint`, `user_invocable`, `version`, `author`, `tags`, `dependencies`)
/// - translate `user_invocable: false` -> `disable-slash-command: true`
/// - synthesize `description` from opening body line if omitted
fn skill_frontmatter(text: &str, skill: &str) -> String {
    let (fields, body) = split_frontmatter(text);
    let mut has_description = false;
    let mut has_disable_slash = false;
    let mut user_invocable_false = false;
    let mut kept: Vec<Vec<&str>> = Vec::new();
    for field in fields {
        let (key, value) = field[0].split_once(':').unwrap();
        let key = key.trim();
        if key == "name" {
            continue;
        }
        if matches!(key, "user_invocable" | "user-invocable") {
            if value
                .trim()
                .trim_matches(['\'', '"'])
                .eq_ignore_ascii_case("false")
            {
                user_invocable_false = true;
            }
            continue;
        }
        if [
            "allowed-tools",
            "argument-hint",
            "version",
            "author",
            "tags",
            "dependencies",
        ]
        .contains(&key)
        {
            continue;
        }
        if key == "disable-slash-command" {
            has_disable_slash = true;
        }
        if key == "description" && field_has_value(&field) {
            has_description = true;
        }
        kept.push(field);
    }
    let mut result = String::from("---\n");
    result.push_str(&format!("name: {skill}\n"));
    for field in kept {
        for line in field {
            result.push_str(line);
            result.push('\n');
        }
    }
    if user_invocable_false && !has_disable_slash {
        result.push_str("disable-slash-command: true\n");
    }
    if !has_description {
        result.push_str(&format!(
            "description: {}\n",
            fallback_description(body, skill)
        ));
    }
    result.push_str("---\n");
    result.push_str(body);
    result
}

/// Convert Claude subagent frontmatter to AGY 1.5.30 native subagent frontmatter (G4):
/// - map `Grep`/`Glob`/`LS` -> `read_file`, `Bash` -> `[run_command, manage_task]`, `mcp__*` -> `call_mcp_tool`
/// - emit explicit full AGY tool allowlist when Claude omits `tools:` (minus `disallowedTools`)
/// - set `subagent: true` and `mainAgent: false` unless explicitly specified
/// - map `haiku` -> `flash_lite`, `sonnet` -> `flash`, `opus` -> `pro`, `inherit` -> `inherit`
/// - strip Claude-only keys and prepend a workspace-isolation note for `isolation: worktree`
fn agent_frontmatter(text: &str, stem: &str) -> String {
    let (fields, body) = split_frontmatter(text);
    let mut has_name = false;
    let mut has_description = false;
    let mut has_subagent = false;
    let mut has_main_agent = false;
    let mut has_tools = false;
    let mut is_worktree = false;
    let mut disallowed: Vec<String> = Vec::new();
    for field in &fields {
        let (key, value) = field[0].split_once(':').unwrap();
        match key.trim() {
            "name" if field_has_value(field) => has_name = true,
            "description" if field_has_value(field) => has_description = true,
            "subagent" => has_subagent = true,
            "mainAgent" => has_main_agent = true,
            "tools" => has_tools = true,
            "isolation"
                if value
                    .trim()
                    .trim_matches(['\'', '"'])
                    .eq_ignore_ascii_case("worktree") =>
            {
                is_worktree = true;
            }
            "disallowedTools" => {
                disallowed.extend(parse_yaml_list(field));
            }
            _ => {}
        }
    }
    let mut result = String::from("---\n");
    if !has_name {
        result.push_str(&format!("name: {stem}\n"));
    }
    for field in fields {
        let (key, value) = field[0].split_once(':').unwrap();
        let key = key.trim();
        if [
            "maxTurns",
            "color",
            "effort",
            "isolation",
            "background",
            "disallowedTools",
        ]
        .contains(&key)
        {
            continue;
        }
        if key == "tools" {
            let mut mapped: Vec<&str> = Vec::new();
            for tool in parse_yaml_list(&field) {
                if disallowed.iter().any(|d| d == &tool) {
                    continue;
                }
                for mapped_tool in hook_adapt::agent_tools(&tool) {
                    if !mapped.contains(mapped_tool) {
                        mapped.push(*mapped_tool);
                    }
                }
            }
            if mapped.is_empty() {
                result.push_str("tools: []\n");
            } else {
                result.push_str("tools:\n");
                for tool in mapped {
                    result.push_str(&format!("  - {tool}\n"));
                }
            }
        } else if key == "model" {
            result.push_str(&format!("model: {}\n", map_agy_model(value)));
        } else {
            for line in field {
                result.push_str(line);
                result.push('\n');
            }
        }
    }
    if !has_description {
        result.push_str(&format!(
            "description: {}\n",
            fallback_description(body, stem)
        ));
    }
    if !has_subagent {
        result.push_str("subagent: true\n");
    }
    if !has_main_agent {
        result.push_str("mainAgent: false\n");
    }
    if !has_tools {
        let mut allowed: Vec<&str> = hook_adapt::DEFAULT_AGENT_TOOLS.to_vec();
        for d in &disallowed {
            for drop_tool in hook_adapt::disallowed_agy_tools(d) {
                allowed.retain(|t| t != drop_tool);
            }
        }
        if allowed.is_empty() {
            result.push_str("tools: []\n");
        } else {
            result.push_str("tools:\n");
            for tool in allowed {
                result.push_str(&format!("  - {tool}\n"));
            }
        }
    }
    result.push_str("---\n");
    if is_worktree {
        result.push_str(
            "> Note: This agent expects an isolated workspace (pass `Workspace=\"branch\"` when invoking).\n\n",
        );
    }
    result.push_str(body);
    result
}

fn split_matcher_alternatives(matcher: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut in_bracket = false;
    let mut escaped = false;
    for (idx, c) in matcher.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '[' if !in_bracket => in_bracket = true,
            ']' if in_bracket => in_bracket = false,
            '(' if !in_bracket => depth += 1,
            ')' if !in_bracket => depth = depth.saturating_sub(1),
            '|' if !in_bracket && depth == 0 => {
                parts.push(&matcher[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&matcher[start..]);
    parts
}

fn wrap_hook_handlers(
    name: &str,
    hooks: &[Value],
    claude_event: &str,
    hook_root: &Path,
    mcp_matcher: Option<&str>,
) -> Res<Vec<Value>> {
    let exe = quote(&std::env::current_exe()?.to_string_lossy());
    let mut handlers = Vec::new();
    for handler in hooks {
        let command = handler["command"]
            .as_str()
            .ok_or_else(|| Error::new(1, "cannot adapt a non-command hook"))?;
        let mut handler = handler.clone();
        let mut command = command
            .replace("${CLAUDE_PLUGIN_ROOT}", &hook_root.to_string_lossy())
            .replace("$CLAUDE_PLUGIN_ROOT", &hook_root.to_string_lossy());
        if name == "lean4"
            && claude_event == "SessionStart"
            && command.contains("bootstrap.sh")
            && !command.contains("--host")
        {
            command.push_str(" --host codex");
        }
        let mcp_flag = match mcp_matcher {
            Some(pattern) => format!(" --mcp-matcher {}", quote(pattern)),
            None => String::new(),
        };
        let timeout_flag = handler["timeout"]
            .as_u64()
            .filter(|&t| t > 0)
            .map(|t| format!(" --timeout {}", t.saturating_sub(2).max(1)))
            .unwrap_or_default();
        handler["command"] = json!(format!(
            "{exe} hook-adapt --from agy --event {claude_event}{mcp_flag}{timeout_flag} -- /bin/sh -c {}",
            quote(&command)
        ));
        handlers.push(handler);
    }
    Ok(handlers)
}

fn order_agy_tools(mapped: &mut Vec<&str>) {
    mapped.sort_unstable();
    mapped.dedup();
    // Keep file write/edit operations together in modern-first AGY order.
    let priority = [
        "write_file",
        "write_to_file",
        "edit_file",
        "replace_file_content",
        "multi_replace_file_content",
    ];
    let mut ordered = Vec::with_capacity(mapped.len());
    for p in priority {
        if mapped.contains(&p) {
            ordered.push(p);
        }
    }
    for t in mapped.iter().copied() {
        if !priority.contains(&t) {
            ordered.push(t);
        }
    }
    *mapped = ordered;
}

fn convert_hooks(name: &str, input: &Value, hook_root: &Path) -> Res<Option<Value>> {
    let mut events = serde_json::Map::new();
    for (claude, agy) in [
        ("SessionStart", "SessionStart"),
        ("UserPromptSubmit", "PreInvocation"),
        ("PreToolUse", "PreToolUse"),
        ("PostToolUse", "PostToolUse"),
        ("Stop", "Stop"),
    ] {
        let Some(groups) = input["hooks"][claude].as_array() else {
            continue;
        };
        let tool_event = matches!(claude, "PreToolUse" | "PostToolUse");
        let mut output = Vec::new();
        for group in groups {
            let hooks = group["hooks"]
                .as_array()
                .ok_or_else(|| Error::new(1, "Claude hook group has no hooks list"))?;
            if tool_event {
                let matcher = group["matcher"].as_str().unwrap_or("");
                if matcher.is_empty() || matcher == "*" {
                    let handlers = wrap_hook_handlers(name, hooks, claude, hook_root, None)?;
                    output.push(json!({"matcher": matcher, "hooks": handlers}));
                } else {
                    let mut regular: Vec<&str> = Vec::new();
                    let mut mcp_tokens: Vec<&str> = Vec::new();
                    for raw_token in split_matcher_alternatives(matcher) {
                        let token = raw_token.trim();
                        if token.is_empty() {
                            continue;
                        }
                        if token.contains("mcp__") {
                            mcp_tokens.push(token);
                        } else {
                            let bare = token.trim_start_matches('^').trim_end_matches('$');
                            regular.extend(hook_adapt::tools(bare).iter().copied());
                        }
                    }
                    order_agy_tools(&mut regular);
                    if !regular.is_empty() {
                        let handlers = wrap_hook_handlers(name, hooks, claude, hook_root, None)?;
                        output.push(json!({"matcher": regular.join("|"), "hooks": handlers}));
                    }
                    if !mcp_tokens.is_empty() {
                        let mcp_regex = mcp_tokens.join("|");
                        let handlers =
                            wrap_hook_handlers(name, hooks, claude, hook_root, Some(&mcp_regex))?;
                        output.push(json!({"matcher": "call_mcp_tool|mcp_.*", "hooks": handlers}));
                    }
                }
            } else {
                let handlers = wrap_hook_handlers(name, hooks, claude, hook_root, None)?;
                output.extend(handlers);
            }
        }
        if !output.is_empty() {
            events.insert(agy.into(), json!(output));
        }
    }
    if events.is_empty() {
        Ok(None)
    } else {
        Ok(Some(json!({name: events})))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_claude_client_param_preserves_other_query_and_fragment() {
        assert_eq!(
            strip_claude_client_param("https://mcp.context7.com/mcp?client=claude-code-plugin"),
            "https://mcp.context7.com/mcp"
        );
        assert_eq!(
            strip_claude_client_param(
                "https://mcp.context7.com/mcp?client=claude-code-plugin&v=2#sec"
            ),
            "https://mcp.context7.com/mcp?v=2#sec"
        );
        assert_eq!(
            strip_claude_client_param(
                "https://mcp.context7.com/mcp?a=1&client=claude-code-plugin&b=2"
            ),
            "https://mcp.context7.com/mcp?a=1&b=2"
        );
        assert_eq!(
            strip_claude_client_param("https://mcp.figma.com/mcp"),
            "https://mcp.figma.com/mcp"
        );
    }

    #[test]
    fn rewrite_command_links_adjusts_root_relative_only() {
        let src = "[s](../skills/lean4/ref.md) [l](../lib/data/m.toml) [r](../README.md) [e](../../../INSTALLATION.md)";
        let got = rewrite_command_links(src);
        assert_eq!(
            got,
            "[s](../../skills/lean4/ref.md) [l](../../lib/data/m.toml) [r](../../README.md) [e](../../../INSTALLATION.md)"
        );
    }

    #[test]
    fn replace_slash_command_ref_respects_word_boundaries() {
        assert_eq!(
            replace_slash_command_ref("Run /p:run and /p:runner and `/p:run`.", "p", "run", "p-run"),
            "Run /p:p-run and /p:runner and `/p:p-run`."
        );
    }

    #[test]
    fn skill_frontmatter_normalizes_name_strips_claude_keys_and_synthesizes_desc() {
        let raw = "---\nname: wrong\nallowed-tools: Bash\nargument-hint: <file>\nuser_invocable: false\nversion: 1.0.0\nauthor: x\ntags: [a]\ndependencies: [b]\n---\n# My Skill\nBody.\n";
        let out = skill_frontmatter(raw, "right");
        assert!(out.starts_with("---\nname: right\ndisable-slash-command: true\ndescription: \"My Skill\"\n---\n"), "{out}");
        for banned in ["wrong", "allowed-tools", "argument-hint", "user_invocable", "version:", "author:", "tags:", "dependencies:"] {
            assert!(!out.contains(banned), "{banned} in {out}");
        }
    }

    #[test]
    fn agent_frontmatter_maps_models_tools_defaults_and_worktree() {
        let omitted = "---\nname: builder\ndescription: Builds things\nisolation: worktree\n---\nBuild it.\n";
        let out = agent_frontmatter(omitted, "builder");
        assert!(out.contains("subagent: true\n"), "{out}");
        assert!(out.contains("mainAgent: false\n"), "{out}");
        for t in hook_adapt::DEFAULT_AGENT_TOOLS {
            assert!(out.contains(&format!("  - {t}\n")), "{t} in {out}");
        }
        assert!(out.contains("Workspace=\"branch\""), "{out}");
        assert!(out.ends_with("Build it.\n"), "{out}");

        let dis = "---\nname: auditor\ndescription: Read only\ndisallowedTools:\n  - Write\n  - Edit\nmodel: opus\n---\nAudit.\n";
        let out = agent_frontmatter(dis, "auditor");
        assert!(out.contains("model: pro\n"), "{out}");
        assert!(out.contains("  - read_file\n"), "{out}");
        assert!(!out.contains("  - write_file\n"), "{out}");
        assert!(!out.contains("  - edit_file\n"), "{out}");

        let haiku = "---\nname: relay\ndescription: Fast relay\nmodel: haiku\ntools: Read, Grep, Glob, Bash\n---\nGo.\n";
        let out = agent_frontmatter(haiku, "relay");
        assert!(out.contains("model: flash_lite\n"), "{out}");
        assert_eq!(out.matches("  - read_file\n").count(), 1, "{out}");
        assert!(out.contains("  - run_command\n"), "{out}");
        assert!(out.contains("  - manage_task\n"), "{out}");
        assert!(!out.contains("grep_search") && !out.contains("find_by_name"), "{out}");
    }

    #[test]
    fn extract_frontmatter_description_handles_multiline_and_truncates() {
        let md = "---\nname: s\ndescription: >-\n  First sentence here.\n  Second sentence here.\n---\nBody\n";
        assert_eq!(
            extract_frontmatter_description(md).as_deref(),
            Some("First sentence here. Second sentence here.")
        );
        let long = "word ".repeat(60);
        let t = truncate_chars(&long, 160);
        assert!(t.chars().count() <= 160 && t.ends_with("..."), "{t}");
    }
}
