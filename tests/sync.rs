use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};
static NEXT: AtomicUsize = AtomicUsize::new(0);
struct Fixture {
    dir: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "baton-sync-{}-{} with spaces",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("state")).unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();
        let f = Self {
            dir: fs::canonicalize(dir).unwrap(),
        };
        f.script(
            "codex",
            r#"
printf '%s\n' "codex $*" >> "$BATON_HOME/calls"
case "$*" in
  'plugin marketplace list') /bin/cat "$BATON_HOME/marketplaces.txt" ;;
  'plugin list --json') /bin/cat "$BATON_HOME/codex-list.json" ;;
  'plugin marketplace add '*|'plugin add '*|'plugin remove '*) ;;
  *) exit 9 ;;
esac
"#,
        );
        f.script("agy", r#"
printf '%s\n' "agy $*" >> "$BATON_HOME/calls"
case "$*" in
  'plugin validate --json '*)
    [ -f "$4/plugin.json" ] || exit 7
    if [ "$FAIL_VALIDATE" = 1 ]; then echo '{"valid":false,"errors":["bad plugin"]}'; else echo '{"valid":true}'; fi ;;
  'plugin install '*)
    [ "$FAIL_INSTALL" != 1 ] || exit 8
    name="${3##*/}"
    /bin/mkdir -p "$HOME/.gemini/config/plugins"
    /bin/rm -rf "$HOME/.gemini/config/plugins/$name"
    /bin/cp -R "$3" "$HOME/.gemini/config/plugins/$name" ;;
  'plugin uninstall '*)
    /bin/rm -rf "$HOME/.gemini/config/plugins/$3" ;;
  *) exit 9 ;;
esac
"#);
        f.write_json("state/codex-list.json", &json!([]));
        f.write("state/marketplaces.txt", "No marketplaces installed\n");
        f
    }
    fn write(&self, path: &str, content: &str) {
        let path = self.dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    fn write_json(&self, path: &str, content: &Value) {
        self.write(path, &content.to_string());
    }
    fn script(&self, name: &str, text: &str) -> PathBuf {
        self.write(&format!("bin/{name}"), &format!("#!/bin/sh\n{text}"));
        let path = self.dir.join("bin").join(name);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_baton"));
        cmd.env_clear()
            .env("HOME", &self.dir)
            .env("PATH", self.dir.join("bin"))
            .env("BATON_HOME", self.dir.join("state"))
            .env("BATON_CLAUDE_PLUGINS", self.dir.join("claude"))
            .env("BATON_CODEX", self.dir.join("bin/codex"))
            .env("BATON_AGY", self.dir.join("bin/agy"));
        cmd
    }
    fn call(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
    fn read_json(&self, path: &str) -> Value {
        serde_json::from_slice(&fs::read(self.dir.join(path)).unwrap()).unwrap()
    }
    fn calls(&self) -> String {
        fs::read_to_string(self.dir.join("state/calls")).unwrap_or_default()
    }
    fn inventory(&self) {
        self.write_json("claude/installed_plugins.json", &json!({"version":2,"plugins":{
            "alpha@my-develop-plugins":[{"installPath":self.dir.join("sources/alpha"),"version":"1.2.3"},{"installPath":"/must-not-read","version":"bad"}],
            "trade@trading-plugins":[{"installPath":self.dir.join("sources/trade"),"version":"2"}],
            "catalog@my-develop-plugins":[{"installPath":self.dir.join("sources/catalog"),"version":"3"}]
        }}));
        self.write_json("claude/known_marketplaces.json", &json!({
            "my-develop-plugins":{"installLocation":self.dir.join("market"),"source":{"source":"github","repo":"never/fetch"}},
            "trading-plugins":{"installLocation":self.dir.join("trading-market"),"source":{"source":"directory"}}
        }));
        self.write_json("market/.agents/plugins/marketplace.json", &json!({"name":"own-codex","plugins":[{"name":"catalog","source":{"source":"local","path":"./plugins/catalog"}}]}));
        for name in ["alpha", "trade", "catalog"] {
            self.write_json(&format!("sources/{name}/.claude-plugin/plugin.json"), &json!({"name":name,"description":"Fixture plugin","version":"manifest-version","author":{"name":"Fixture Author"},"dependencies":["discard"]}));
        }
        self.write(
            "sources/trade/SKILL.md",
            "---\nname: trade\ndescription: Trade skill\n---\nTrade.\n",
        );
        self.write(
            "sources/catalog/SKILL.md",
            "---\nname: catalog\ndescription: Catalog skill\n---\nCatalog.\n",
        );
        self.write(
            "sources/alpha/skills/existing/SKILL.md",
            "---\nname: existing\ndescription: Existing skill\n---\nUnchanged.\n",
        );
        self.write(
            "sources/alpha/commands/check.md",
            "---\ndescription: Check things\n---\nRun the checks.\n",
        );
        self.write("sources/alpha/commands/plain.md", "Run plain checks.\n");
        self.write("sources/alpha/agents/reviewer.md", "---\nname: reviewer\ndescription: Review things\ntools: Read, Write, Edit, Grep, Glob, LS, Bash, WebFetch, WebSearch, Task, mcp__lean-lsp__lean_goal, mcp__lean-lsp__lean_loogle, Unknown\nmodel: sonnet\nmaxTurns: 5\ncolor: red\neffort: high\nisolation: worktree\nbackground: true\ndisallowedTools:\n  - Task\n---\nReview carefully.\n");
        self.write_json("sources/alpha/.mcp.json", &json!({"mcpServers":{
            "remote":{"type":"http","url":"https://example.invalid/mcp","headers":{"Authorization":"${TOKEN}"}},
            "local":{"type":"stdio","command":"${CLAUDE_PLUGIN_ROOT}/bin/tool","args":["${CLAUDE_PLUGIN_ROOT}/asset"],"env":{"ROOT":"${CLAUDE_PLUGIN_ROOT}"}}
        }}));
        self.write_json("sources/alpha/hooks/hooks.json", &json!({"modules":["ignored"],"hooks":{
            "PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"/bin/sh \"${CLAUDE_PLUGIN_ROOT}/hooks/guard.sh\"","timeout":9}]},
                          {"matcher":"Edit|Write","hooks":[{"type":"command","command":"/bin/sh \"$CLAUDE_PLUGIN_ROOT/hooks/guard.sh\""}]},
                          {"matcher":"Unknown","hooks":[{"type":"command","command":"true"}]},
                          {"matcher":"*","hooks":[{"type":"command","command":"true"}]}],
            "PostToolUse":[{"hooks":[{"type":"command","command":"true"}]}],
            "SessionStart":[{"matcher":"startup","hooks":[{"type":"command","command":"echo context"}]}],
            "UserPromptSubmit":[{"hooks":[{"type":"command","command":"echo prompt"}]}],
            "Stop":[{"hooks":[{"type":"command","command":"echo stopped"}]}],
            "Notification":[{"hooks":[{"type":"command","command":"false"}]}]
        }}));
        self.write(
            "sources/alpha/hooks/guard.sh",
            include_str!("fixtures/claude-guard.sh"),
        );
        self.write("sources/alpha/bin/tool", "#!/bin/sh\necho tool\n");
        fs::set_permissions(
            self.dir.join("sources/alpha/bin/tool"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    fn hook(&self, host: &str, event: &str, command: &[&str], input: &Value) -> Output {
        let mut child = self
            .command()
            .args(["hook-adapt", "--from", host, "--event", event, "--"])
            .args(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
fn success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
fn parsed(output: &Output) -> Value {
    success(output);
    serde_json::from_slice(&output.stdout).unwrap()
}
fn agy_tool(command: &str) -> Value {
    json!({"conversationId":"session-1","workspacePaths":["/workspace", "/other"],"transcriptPath":"/transcript","toolCall":{"name":"run_command","args":{"CommandLine":command}}})
}

#[test]
fn sync_dry_run_changes_nothing_and_agy_sync_generates_native_plugins() {
    let f = Fixture::new();
    f.inventory();
    let out = f.call(&["sync", "--dry-run"]);
    success(&out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("alpha codex: skipped (no codex manifest)"));
    assert!(text.contains("trade agy: skipped (trading guards"));
    assert!(text.contains("alpha agy: skipped (dry-run; would install)"));
    assert!(text.contains("'plugin' 'marketplace' 'add'"));
    assert!(text.contains("'plugin' 'add' 'catalog@own-codex'"));
    assert!(text.contains("'plugin' 'validate' '--json'"));
    let calls = f.calls();
    assert!(calls.contains("codex plugin marketplace list\n"));
    assert!(calls.contains("codex plugin list --json\n"));
    assert!(!calls.contains("codex plugin add"));
    assert!(!calls.contains("codex plugin marketplace add"));
    // A dry run runs no agy command and writes nothing.
    assert!(!calls.contains("agy "));
    assert!(!f.dir.join("state/agy-plugins").exists());
    success(&f.call(&["sync", "--to", "agy"]));
    let calls = f.calls();
    assert_eq!(calls.matches("agy plugin validate").count(), 2);
    assert_eq!(calls.matches("agy plugin install").count(), 2);
    assert!(!f.dir.join("state/agy-plugins/trade").exists());
    assert_eq!(
        f.read_json("state/agy-plugins/alpha/plugin.json"),
        json!({
            "$schema": "https://antigravity.google/schemas/v1/plugin.json",
            "name": "alpha",
            "description": "Fixture plugin",
            "version": "1.2.3",
            "author": {"name": "Fixture Author"}
        })
    );
    let agent =
        fs::read_to_string(f.dir.join("state/agy-plugins/alpha/agents/reviewer.md")).unwrap();
    for tool in [
        "read_file",
        "write_file",
        "edit_file",
        "run_command",
        "manage_task",
        "search_web",
        "call_mcp_tool",
    ] {
        assert_eq!(agent.matches(&format!("  - {tool}\n")).count(), 1, "{tool} in {agent}");
    }
    for banned in [
        "grep_search",
        "find_by_name",
        "list_dir",
        "invoke_subagent",
        "maxTurns",
        "color",
        "effort",
        "isolation",
        "background",
        "disallowedTools",
        "Unknown",
        "mcp__lean-lsp",
    ] {
        assert!(!agent.contains(banned), "{banned} in {agent}");
    }
    assert!(agent.contains("model: flash\n"), "{agent}");
    assert!(agent.contains("subagent: true\n"), "{agent}");
    assert!(agent.contains("mainAgent: false\n"), "{agent}");
    assert!(agent.contains("Workspace=\"branch\""), "{agent}");
    assert!(agent.ends_with("Review carefully.\n"));
    assert_eq!(
        fs::read(f.dir.join("sources/alpha/skills/existing/SKILL.md")).unwrap(),
        fs::read(
            f.dir
                .join("state/agy-plugins/alpha/skills/existing/SKILL.md")
        )
        .unwrap()
    );
    for cmd in ["check", "plain"] {
        let skill_text = fs::read_to_string(f.dir.join(format!(
            "state/agy-plugins/alpha/skills/{cmd}/SKILL.md"
        )))
        .unwrap();
        assert!(skill_text.starts_with(&format!("---\nname: {cmd}\n")), "{skill_text}");
        assert!(skill_text.contains("description:"), "{skill_text}");
    }
    let mcp = f.read_json("state/agy-plugins/alpha/mcp_config.json");
    assert_eq!(
        mcp["mcpServers"]["remote"]["serverUrl"],
        "https://example.invalid/mcp"
    );
    assert!(mcp["mcpServers"]["remote"].get("url").is_none());
    assert!(mcp["mcpServers"]["remote"].get("type").is_none());
    assert!(mcp["mcpServers"]["local"].get("type").is_none());
    assert_eq!(
        mcp["mcpServers"]["local"]["command"],
        f.dir
            .join(".gemini/config/plugins/alpha/bin/tool")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(mcp["mcpServers"]["local"]["args"], json!(["${PLUGIN_ROOT}/asset"]));
    assert_eq!(mcp["mcpServers"]["local"]["env"]["ROOT"], "${PLUGIN_ROOT}");
    assert_eq!(
        mcp["mcpServers"]["remote"]["headers"]["Authorization"],
        "${TOKEN}"
    );
    let hooks = f.read_json("state/agy-plugins/alpha/hooks.json");
    assert_eq!(hooks.as_object().unwrap().len(), 1);
    let hooks = &hooks["alpha"];
    assert_eq!(hooks.as_object().unwrap().len(), 5);
    assert_eq!(hooks["PreToolUse"][0]["matcher"], "run_command");
    assert_eq!(
        hooks["PreToolUse"][1]["matcher"],
        "write_file|write_to_file|edit_file|replace_file_content|multi_replace_file_content"
    );
    assert_eq!(hooks["PreToolUse"][2]["matcher"], "*");
    assert_eq!(hooks["PostToolUse"][0]["matcher"], "");
    assert_eq!(hooks["PreToolUse"][0]["hooks"][0]["timeout"], 9);
    for event in ["SessionStart", "PreInvocation", "Stop"] {
        assert_eq!(hooks[event][0]["type"], "command");
        assert!(hooks[event][0].get("hooks").is_none());
    }
    let command = hooks["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(command.contains("hook-adapt --from agy --event PreToolUse --timeout 7 --"));
    assert!(!command.contains("CLAUDE_PLUGIN_ROOT"));
    assert!(command.contains(f.dir.join(".gemini/config/plugins/alpha").to_str().unwrap()));
    assert!(!command.contains(f.dir.join("sources/alpha").to_str().unwrap()));
    assert!(f.dir.join("state/agy-plugins/alpha/hooks/guard.sh").is_file());
    assert!(!f.dir.join("state/agy-plugins/alpha/hooks/hooks.json").exists());
    assert_ne!(
        fs::metadata(f.dir.join("state/agy-plugins/alpha/bin/tool"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    // Execute the generated wrapper against the Claude guard fixture.
    let child = f.command();
    // Use the fixture environment but run the hook shell, as agy would.
    let mut shell = Command::new("/bin/sh");
    shell.envs(child.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))));
    let mut child = shell
        .args(["-c", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(agy_tool("rm -rf /workspace").to_string().as_bytes())
        .unwrap();
    assert_eq!(
        parsed(&child.wait_with_output().unwrap())["decision"],
        "deny"
    );
    assert_eq!(
        f.read_json("state/agy-plugins/alpha/.baton-sync.json")["installed"],
        true
    );
    assert!(!f.dir.join("sources/alpha/plugin.json").exists());
}

#[test]
fn sync_installs_once_rebuilds_on_version_change_and_retries_failed_install() {
    let f = Fixture::new();
    f.inventory();
    success(&f.call(&["sync"]));
    let calls = f.calls();
    assert_eq!(calls.matches("codex plugin marketplace add").count(), 1);
    assert_eq!(
        calls.matches("codex plugin add catalog@own-codex").count(),
        1
    );
    assert_eq!(calls.matches("agy plugin install").count(), 2);
    f.write(
        "state/marketplaces.txt",
        &format!(
            "Name  Source\nown-codex  {}\n",
            f.dir.join("market").display()
        ),
    );
    f.write_json(
        "state/codex-list.json",
        &json!({"plugins":[{"name":"catalog", "marketplaceName":"own-codex", "installed":true}]}),
    );
    f.write("state/calls", "");
    let second = f.call(&["sync"]);
    success(&second);
    let text = String::from_utf8(second.stdout).unwrap();
    assert!(text.contains("catalog codex: up to date"));
    assert!(text.contains("alpha agy: up to date"));
    assert!(!f.calls().contains("plugin install"));
    assert!(!f.calls().contains("plugin add"));
    assert!(!f.calls().contains("marketplace add"));
    let mut inventory = f.read_json("claude/installed_plugins.json");
    inventory["plugins"]["alpha@my-develop-plugins"][0]["version"] = json!("next");
    f.write_json("claude/installed_plugins.json", &inventory);
    f.write("state/agy-plugins/alpha/stale", "delete on rebuild");
    let failed = f
        .command()
        .args(["sync", "--to", "agy", "--only", "alpha"])
        .env("FAIL_INSTALL", "1")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(!f
        .dir
        .join("state/agy-plugins/alpha/.baton-sync.json")
        .exists());
    success(&f.call(&["sync", "--to", "agy", "--only", "alpha"]));
    assert_eq!(
        f.read_json("state/agy-plugins/alpha/.baton-sync.json")["version"],
        "next"
    );
    assert!(!f.dir.join("state/agy-plugins/alpha/stale").exists());
}

#[test]
fn sync_filters_config_trading_and_validation_errors() {
    let f = Fixture::new();
    f.inventory();
    success(&f.call(&[
        "sync",
        "--to",
        "agy",
        "--only",
        "trade",
        "--include-trading",
    ]));
    assert!(f.dir.join("state/agy-plugins/trade/plugin.json").exists());
    assert!(!f.dir.join("state/agy-plugins/alpha").exists());
    assert!(!f.calls().contains("codex"));
    f.write_json(
        "state/sync.json",
        &json!({"own_marketplaces":["my-develop-plugins"],"exclude":["alpha"]}),
    );
    f.write("state/calls", "");
    let out = f.call(&["sync", "--to", "agy"]);
    success(&out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("alpha agy: skipped (excluded)"));
    assert!(text.contains("trade agy: skipped (not an own marketplace)"));
    f.write_json("state/sync.json", &json!({"exclude":[]}));
    let out = f
        .command()
        .args(["sync", "--to", "agy", "--only", "alpha"])
        .env("FAIL_VALIDATE", "1")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("bad plugin"));
    assert!(!f
        .dir
        .join("state/agy-plugins/alpha/.baton-sync.json")
        .exists());
}

#[test]
fn codex_available_entries_are_installed_but_other_marketplace_does_not_count() {
    let f = Fixture::new();
    f.inventory();
    f.write(
        "state/marketplaces.txt",
        "[{\"name\":\"own-codex\",\"source\":\"local\"}]",
    );
    for plugins in [
        json!({"plugins":[{"name":"catalog", "installed":false}]}),
        json!([{"name":"catalog", "marketplace":"another"}]),
    ] {
        f.write_json("state/codex-list.json", &plugins);
        f.write("state/calls", "");
        success(&f.call(&["sync", "--to", "codex", "--only", "catalog"]));
        assert!(f.calls().contains("codex plugin add catalog@own-codex"));
        assert!(!f.calls().contains("marketplace add"));
    }
}

#[test]
fn codex_replaces_an_older_copy_with_claudes_version_and_skips_my_status_bar() {
    let f = Fixture::new();
    f.inventory();
    f.write(
        "state/marketplaces.txt",
        "[{\"name\":\"own-codex\",\"source\":\"local\"}]",
    );
    f.write_json(
        "sources/catalog/.codex-plugin/plugin.json",
        &json!({"name":"catalog","version":"1.10.0"}),
    );
    for (have, updated) in [("1.9.0", true), ("1.10.0", false), ("1.11.0", false), ("local", false)] {
        f.write_json(
            "state/codex-list.json",
            &json!({"installed":[{"pluginId":"catalog@own-codex","version":have}]}),
        );
        f.write("state/calls", "");
        let out = f.call(&["sync", "--to", "codex", "--only", "catalog"]);
        success(&out);
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(f.calls().contains("codex plugin remove catalog@own-codex\ncodex plugin add catalog@own-codex"), updated, "{have}");
        if updated {
            assert!(text.contains(&format!("catalog codex: updated {have} -> 1.10.0")), "{text}");
        } else {
            assert!(text.contains("catalog codex: up to date"), "{have}: {text}");
        }
    }
    // codex stays excluded by default; my-status-bar is no longer excluded.
    let mut inventory = f.read_json("claude/installed_plugins.json");
    inventory["plugins"]["codex@my-develop-plugins"] =
        json!([{"installPath": f.dir.join("sources/alpha"), "version": "1.0.6"}]);
    inventory["plugins"]["my-status-bar@my-develop-plugins"] =
        json!([{"installPath": f.dir.join("sources/alpha"), "version": "1.3.4"}]);
    f.write_json("claude/installed_plugins.json", &inventory);
    let out = f.call(&["sync", "--to", "agy", "--only", "codex,my-status-bar"]);
    success(&out);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("codex agy: skipped (excluded)"), "{stdout}");
    assert!(stdout.contains("my-status-bar agy: installed"), "{stdout}");
}

#[test]
fn opencode_links_staged_skills_reloads_once_and_leaves_other_folders_alone() {
    let f = Fixture::new();
    f.inventory();
    f.script("opencode", "printf '%s\\n' \"opencode $*\" >> \"$BATON_HOME/calls\"");
    let out = f.call(&["sync", "--to", "opencode", "--only", "alpha"]);
    success(&out);
    assert!(String::from_utf8(out.stdout).unwrap().contains("alpha opencode: installed (1 skills)"));
    let link = f.dir.join(".config/opencode/skills/existing");
    assert_eq!(
        fs::read_link(&link).unwrap(),
        f.dir.join("state/opencode-plugins/alpha/skills/existing")
    );
    assert!(link.join("SKILL.md").is_file());
    // The plugin root is named right after the frontmatter.
    let skill = fs::read_to_string(link.join("SKILL.md")).unwrap();
    let root = f.dir.join("state/opencode-plugins/alpha");
    assert!(skill.starts_with("---\nname: existing\ndescription: Existing skill\n---\n\nPlugin root: `"), "{skill}");
    assert!(skill.contains(&format!("`{}`", root.display())), "{skill}");
    assert!(skill.trim_end().ends_with("Unchanged."), "{skill}");
    assert_eq!(f.read_json("state/opencode-plugins/alpha/.baton-sync.json")["version"], "1.2.3");
    assert_eq!(f.calls().matches("opencode reload").count(), 1);
    // Unchanged: nothing restaged, no reload.
    f.write("state/calls", "");
    let out = f.call(&["sync", "--to", "opencode", "--only", "alpha"]);
    assert!(String::from_utf8(out.stdout).unwrap().contains("alpha opencode: up to date"));
    assert!(!f.calls().contains("reload"));
    // Trading plugins stay out: opencode runs none of their hooks.
    let out = f.call(&["sync", "--to", "opencode", "--only", "trade"]);
    assert!(String::from_utf8(out.stdout).unwrap().contains("trade opencode: skipped (opencode runs no Claude hooks"));
    // A folder of the user's own under the same name is never replaced.
    fs::remove_file(&link).unwrap();
    f.write(".config/opencode/skills/existing/SKILL.md", "mine");
    let mut inventory = f.read_json("claude/installed_plugins.json");
    inventory["plugins"]["alpha@my-develop-plugins"][0]["version"] = json!("1.2.4");
    f.write_json("claude/installed_plugins.json", &inventory);
    let out = f.call(&["sync", "--to", "opencode", "--only", "alpha"]);
    success(&out);
    assert!(String::from_utf8(out.stdout).unwrap().contains("existing: name taken"));
    assert_eq!(fs::read_to_string(link.join("SKILL.md")).unwrap(), "mine");
}

#[test]
fn copilot_registers_claude_marketplace_installs_once_and_honours_dry_run() {
    let f = Fixture::new();
    f.inventory();
    f.script(
        "copilot",
        r#"
printf '%s\n' "copilot $*" >> "$BATON_HOME/calls"
printf '%s\n' "auto-update=$COPILOT_AUTO_UPDATE" >> "$BATON_HOME/copilot-env"
case "$*" in
  'plugin marketplace list') /bin/cat "$BATON_HOME/copilot-markets.txt" ;;
  'plugin list --json') /bin/cat "$BATON_HOME/copilot-list.json" ;;
  'plugin marketplace add '*|'plugin install '*) ;;
  *) exit 9 ;;
esac
"#,
    );
    f.write("state/copilot-markets.txt", "No marketplaces registered\n");
    f.write_json("state/copilot-list.json", &json!([]));
    f.write_json(
        "market/.claude-plugin/marketplace.json",
        &json!({"name":"my-develop-plugins","plugins":[{"name":"alpha"},{"name":"catalog"}]}),
    );
    let market = f.dir.join("market");
    let sync = |args: &[&str]| {
        let out = f
            .command()
            .env("BATON_COPILOT", f.dir.join("bin/copilot"))
            .args(args)
            .output()
            .unwrap();
        success(&out);
        String::from_utf8(out.stdout).unwrap()
    };
    // Copilot joins the default hosts once its CLI is installed; a dry run only plans.
    let text = sync(&["sync", "--dry-run"]);
    assert!(text.contains("alpha copilot: skipped (dry-run; would install)"));
    assert!(text.contains("trade copilot: skipped (trading guards not proven for copilot"));
    assert!(text.contains("'plugin' 'install' 'alpha@my-develop-plugins'"));
    let calls = f.calls();
    assert!(!calls.contains("copilot plugin install"));
    assert!(!calls.contains("copilot plugin marketplace add"));
    f.write("state/calls", "");
    let text = sync(&["sync", "--to", "copilot"]);
    assert!(text.contains("alpha copilot: installed"));
    let calls = f.calls();
    assert_eq!(
        calls
            .matches(&format!(
                "copilot plugin marketplace add {}\n",
                market.display()
            ))
            .count(),
        1
    );
    for id in ["alpha@my-develop-plugins", "catalog@my-develop-plugins"] {
        assert!(calls.contains(&format!("copilot plugin install {id}\n")));
    }
    assert!(!calls.contains("trade"));
    // Already registered and installed: nothing to do.
    f.write(
        "state/copilot-markets.txt",
        &format!("my-develop-plugins  {}\n", market.display()),
    );
    f.write_json(
        "state/copilot-list.json",
        &json!([{"name":"alpha","marketplace":"my-develop-plugins"},{"name":"catalog","marketplace":"my-develop-plugins"}]),
    );
    f.write("state/calls", "");
    let text = sync(&["sync", "--to", "copilot"]);
    assert!(text.contains("alpha copilot: up to date"));
    assert!(!f.calls().contains("marketplace add"));
    assert!(!f.calls().contains("plugin install"));
    // Every copilot call runs with auto-update off.
    let env = fs::read_to_string(f.dir.join("state/copilot-env")).unwrap();
    assert!(env.lines().count() > 3);
    assert!(env.lines().all(|line| line == "auto-update=false"), "{env}");
}

#[test]
fn sync_commands_time_out_and_kill_their_group() {
    let f = Fixture::new();
    f.inventory();
    f.write_json(
        "market/.agents/plugins/marketplace.json",
        &json!({"name":"own-codex","plugins":[]}),
    );
    // A first-run prompt that never returns, with a background child holding the pipes.
    f.script(
        "codex",
        "(/bin/sleep 3; echo survived > \"$BATON_HOME/survived\") &\n/bin/sleep 30\n",
    );
    let started = std::time::Instant::now();
    let out = f
        .command()
        .env("BATON_SYNC_TIMEOUT", "1")
        .args(["sync", "--to", "codex"])
        .output()
        .unwrap();
    assert!(started.elapsed().as_secs() < 20);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("timed out after 1s"), "{text}");
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert!(!f.dir.join("state/survived").exists());
}

#[test]
fn codex_registers_own_marketplaces_even_without_installed_plugins() {
    let f = Fixture::new();
    f.inventory();
    let mut marketplaces = f.read_json("claude/known_marketplaces.json");
    marketplaces["baton"] =
        json!({"installLocation": f.dir.join("unused-market"), "source": {"source":"directory"}});
    f.write_json("claude/known_marketplaces.json", &marketplaces);
    f.write_json(
        "unused-market/.agents/plugins/marketplace.json",
        &json!({"name":"unused-codex","plugins":[]}),
    );
    success(&f.call(&["sync", "--to", "codex"]));
    assert!(f.calls().contains(&format!(
        "codex plugin marketplace add {}\n",
        f.dir.join("unused-market").display()
    )));
    assert_eq!(
        f.calls().matches("codex plugin marketplace list").count(),
        1
    );
}

#[test]
fn hook_agy_tool_decisions_fail_closed_and_translate_input() {
    let f = Fixture::new();
    for (name, body, expected) in [
        ("allow", "echo '{\"hookSpecificOutput\":{\"permissionDecision\":\"allow\"}}'", "allow"),
        ("deny", "echo '{\"hookSpecificOutput\":{\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"blocked\"}}'", "deny"),
        ("ask", "echo '{\"hookSpecificOutput\":{\"permissionDecision\":\"ask\",\"permissionDecisionReason\":\"approval needed\"}}'", "ask"),
        ("crash", "echo guard-crashed >&2; exit 1", "deny"),
        ("signal", "kill -TERM $$", "deny"),
        ("exit2", "echo explicit-block >&2; exit 2", "deny"),
        ("invalid", "echo invalid-json", "deny"),
        ("array", "echo '[]'", "deny"),
        ("invalid-utf8", "printf '{\"x\":\"\\377\"}'", "deny"),
        ("unknown", "echo '{\"hookSpecificOutput\":{\"permissionDecision\":\"surprise\"}}'", "deny"),
    ] {
        let script = f.script(name, &format!("/bin/cat > \"$BATON_HOME/input.json\"\n{body}"));
        let output = parsed(&f.hook("agy", "PreToolUse", &[script.to_str().unwrap()], &agy_tool("echo safe")));
        assert_eq!(output["decision"], expected, "{name}: {output}");
        if expected == "deny" || expected == "ask" { assert!(output["reason"].as_str().is_some_and(|s| !s.is_empty())); }
        let input = f.read_json("state/input.json");
        assert_eq!(input["session_id"], "session-1");
        assert_eq!(input["cwd"], "/workspace");
        assert_eq!(input["transcript_path"], "/transcript");
        assert_eq!(input["hook_event_name"], "PreToolUse");
        assert_eq!(input["tool_name"], "Bash");
        assert_eq!(input["tool_input"]["command"], "echo safe");
    }
    assert_eq!(
        parsed(&f.hook(
            "agy",
            "PreToolUse",
            &["/does/not/exist"],
            &agy_tool("echo safe")
        ))["decision"],
        "deny"
    );
    let guard = f.script("guard", include_str!("fixtures/claude-guard.sh"));
    for (command, decision) in [("rm -rf /workspace", "deny"), ("cargo test", "allow")] {
        assert_eq!(
            parsed(&f.hook(
                "agy",
                "PreToolUse",
                &[guard.to_str().unwrap()],
                &agy_tool(command)
            ))["decision"],
            decision
        );
    }
}

#[test]
fn hook_tool_mapping_command_aliases_and_plugin_environment() {
    let f = Fixture::new();
    f.inventory();
    let script = f.dir.join("sources/alpha/hooks/guard.sh");
    f.write("sources/alpha/hooks/guard.sh", "/bin/cat > \"$BATON_HOME/input.json\"\nprintf '%s' \"$CLAUDE_PLUGIN_ROOT\" > \"$BATON_HOME/root\"\necho '{}'\n");
    for (tool, expected) in [
        ("view_file", "Read"),
        ("write_to_file", "Write"),
        ("replace_file_content", "Edit"),
        ("multi_replace_file_content", "Edit"),
        ("grep_search", "Grep"),
        ("find_by_name", "Glob"),
        ("list_dir", "LS"),
    ] {
        let mut input = agy_tool("echo safe");
        input["toolCall"]["name"] = json!(tool);
        success(&f.hook(
            "agy",
            "PreToolUse",
            &["/bin/sh", script.to_str().unwrap()],
            &input,
        ));
        assert_eq!(f.read_json("state/input.json")["tool_name"], expected);
    }
    assert_eq!(
        fs::read_to_string(f.dir.join("state/root")).unwrap(),
        f.dir.join("sources/alpha").to_string_lossy()
    );
    for alias in ["CommandLine", "command", "Command", "cmd"] {
        let mut input = agy_tool("");
        input["toolCall"]["args"] = json!({alias:"echo alias"});
        success(&f.hook(
            "agy",
            "PreToolUse",
            &["/bin/sh", script.to_str().unwrap()],
            &input,
        ));
        assert_eq!(
            f.read_json("state/input.json")["tool_input"]["command"],
            "echo alias"
        );
    }
}

#[test]
fn hook_preinvocation_runs_only_initial_call_and_injects_context() {
    let f = Fixture::new();
    let script = f.script("prompt", "/bin/cat > \"$BATON_HOME/input.json\"\necho '{\"hookSpecificOutput\":{\"additionalContext\":\"context from guard\"}}'");
    for invocation in [1, 0, 1] {
        let output = parsed(&f.hook(
            "agy",
            "UserPromptSubmit",
            &[script.to_str().unwrap()],
            &json!({"invocationNum":invocation}),
        ));
        if invocation == 0 {
            assert_eq!(
                output,
                json!({"injectSteps":[{"systemMessage":{"systemMessage":"context from guard"}}]})
            );
            let input = f.read_json("state/input.json");
            assert_eq!(input["prompt"], "");
            assert_eq!(input["hook_event_name"], "UserPromptSubmit");
            fs::remove_file(f.dir.join("state/input.json")).unwrap();
        } else {
            assert_eq!(output, json!({}));
            assert!(!f.dir.join("state/input.json").exists());
        }
    }
    let plain = f.script("plain", "echo plain-context");
    assert_eq!(
        parsed(&f.hook(
            "agy",
            "SessionStart",
            &[plain.to_str().unwrap()],
            &json!({})
        )),
        json!({"injectSteps":[{"systemMessage":{"systemMessage":"plain-context"}}]})
    );
    let stop = f.script(
        "stop",
        "echo '{\"decision\":\"block\",\"reason\":\"work remains\"}'",
    );
    assert_eq!(
        parsed(&f.hook("agy", "Stop", &[stop.to_str().unwrap()], &json!({}))),
        json!({"decision":"continue","reason":"work remains"})
    );
    assert_eq!(
        parsed(&f.hook(
            "agy",
            "PostToolUse",
            &[plain.to_str().unwrap()],
            &agy_tool("echo safe")
        )),
        json!({})
    );
}

#[test]
fn hook_codex_passes_input_denies_ask_and_preserves_exit_two() {
    let f = Fixture::new();
    let script = f.script("ask", "/bin/cat > \"$BATON_HOME/input.json\"\necho '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"ask\",\"permissionDecisionReason\":\"need approval\"}}'");
    let input = json!({"session_id":"codex-session","hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"rm -rf /workspace"},"custom":{"preserved":true}});
    let output = parsed(&f.hook("codex", "PreToolUse", &[script.to_str().unwrap()], &input));
    assert_eq!(output["hookSpecificOutput"]["permissionDecision"], "deny");
    assert_eq!(
        output["hookSpecificOutput"]["permissionDecisionReason"],
        "need approval"
    );
    assert_eq!(f.read_json("state/input.json"), input);
    let script = f.script("block", "echo block-reason >&2; exit 2");
    let out = f.hook("codex", "PreToolUse", &[script.to_str().unwrap()], &input);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("block-reason"));
    for body in ["exit 1", "echo malformed"] {
        let script = f.script("failure", body);
        assert_eq!(
            parsed(&f.hook("codex", "PreToolUse", &[script.to_str().unwrap()], &input))
                ["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );
    }
    let guard = f.script("guard", include_str!("fixtures/claude-guard.sh"));
    assert_eq!(
        parsed(&f.hook("codex", "PreToolUse", &[guard.to_str().unwrap()], &input))
            ["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );
}

#[test]
fn cli_rejects_bad_options_before_creating_state() {
    let f = Fixture::new();
    for args in [
        vec!["sync", "--to", "other"],
        vec!["sync", "--only", "../escape"],
        vec!["sync", "--only", ""],
        vec![
            "hook-adapt",
            "--from",
            "other",
            "--event",
            "PreToolUse",
            "--",
            "true",
        ],
        vec!["hook-adapt", "--from", "agy", "--event", "PreToolUse"],
    ] {
        assert_eq!(f.call(&args).status.code(), Some(2));
    }
    assert!(!Path::new(&f.dir.join("state/calls")).exists());
}

// Converter 2 (2026-11-13): the Claude-native SKILL.md with the files it refers to.
#[test]
fn agy_stages_claude_native_skills_with_their_files() {
    let f = Fixture::new();
    let plugins = ["shim", "rootonly", "listed", "native"];
    let inventory: serde_json::Map<String, Value> = plugins
        .iter()
        .map(|p| {
            (
                format!("{p}@my-develop-plugins"),
                json!([{"installPath":f.dir.join("sources").join(p),"version":"1"}]),
            )
        })
        .collect();
    f.write_json(
        "claude/installed_plugins.json",
        &json!({"version":2,"plugins":inventory}),
    );
    f.write_json(
        "claude/known_marketplaces.json",
        &json!({"my-develop-plugins":{"installLocation":f.dir.join("market")}}),
    );
    f.write_json(
        "market/.claude-plugin/marketplace.json",
        &json!({"name":"my-develop-plugins","plugins":[{"name":"listed","skills":["./sub/tool"]}]}),
    );
    // A Codex adapter shim defers to the root SKILL.md, which names references/ and scripts/.
    f.write("sources/shim/skills/shim/SKILL.md", "---\nname: shim\ndescription: Adapter\n---\nThe authoritative workflow is at `../../SKILL.md`, relative to this file.\n");
    f.write("sources/shim/SKILL.md", "---\nname: shim\ndescription: Native\n---\nRead [the bans](references/writing.md), then run `scripts/check.py`.\n");
    f.write("sources/shim/references/writing.md", "# Bans\nEvidence lives in corpus/papers/.\n");
    f.write("sources/shim/scripts/check.py", "print('ok')\n");
    f.write("sources/shim/tests/test_check.py", "unreferenced\n");
    f.write("sources/shim/corpus/papers/big.txt", &"x".repeat(3 << 20));
    // Only a root SKILL.md.
    f.write("sources/rootonly/SKILL.md", "---\nname: rootonly\ndescription: Root only\n---\nUse ./algobox/ and README.md.\n");
    f.write("sources/rootonly/algobox/box.py", "pass\n");
    f.write("sources/rootonly/README.md", "readme\n");
    // A skill folder named by the marketplace entry.
    f.write("sources/listed/sub/tool/SKILL.md", "---\nname: tool\ndescription: Listed\n---\nSee notes/a.md.\n");
    f.write("sources/listed/sub/tool/notes/a.md", "note\n");
    // A native skill reaching the plugin root.
    f.write("sources/native/skills/n/SKILL.md", "---\nname: n\ndescription: Native\n---\nRun `${CLAUDE_PLUGIN_ROOT}/scripts/x.py` or `../../bin/tool`.\n");
    f.write("sources/native/scripts/x.py", "pass\n");
    f.write("sources/native/bin/tool", "#!/bin/sh\n");
    f.write("sources/native/docs/unused.md", "unused\n");
    let out = f.call(&["sync", "--to", "agy"]);
    success(&out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("shim agy: installed (shim: left out corpus, 3.0 MB)"), "{text}");
    let staged = |path: &str| f.dir.join("state/agy-plugins").join(path);
    let read = |path: &str| fs::read_to_string(staged(path)).unwrap();
    assert!(read("shim/skills/shim/SKILL.md").contains("description: Native"));
    assert!(read("shim/skills/shim/references/writing.md").starts_with("# Bans"));
    assert!(staged("shim/skills/shim/scripts/check.py").is_file());
    for gone in ["shim/skills/shim/tests", "shim/skills/shim/corpus", "shim/skills/shim/skills"] {
        assert!(!staged(gone).exists(), "{gone}");
    }
    assert!(read("rootonly/skills/rootonly/SKILL.md").starts_with("---\nname: rootonly\n"));
    assert!(staged("rootonly/skills/rootonly/algobox/box.py").is_file());
    assert!(staged("rootonly/skills/rootonly/README.md").is_file());
    assert!(read("listed/skills/tool/notes/a.md").starts_with("note"));
    let installed = f.dir.join(".gemini/config/plugins/native");
    assert!(read("native/skills/n/SKILL.md").contains(&format!(
        "Run `{}/scripts/x.py`",
        installed.display()
    )));
    assert!(staged("native/scripts/x.py").is_file() && staged("native/bin/tool").is_file());
    assert!(!staged("native/docs").exists());
    assert_eq!(
        f.read_json("state/agy-plugins/native/.baton-sync.json")["converter"],
        6
    );
    // A marker from an older converter is re-staged even at the same plugin version.
    let mut marker = f.read_json("state/agy-plugins/native/.baton-sync.json");
    marker.as_object_mut().unwrap().remove("converter");
    f.write_json("state/agy-plugins/native/.baton-sync.json", &marker);
    let text = String::from_utf8(f.call(&["sync", "--to", "agy"]).stdout).unwrap();
    assert!(text.contains("native agy: installed"), "{text}");
    assert!(text.contains("rootonly agy: up to date"), "{text}");
}

#[test]
fn sync_prefers_newer_local_baton_plugin_and_hook_adapt_sets_caller() {
    let f = Fixture::new();
    f.inventory();
    // Add baton@my-develop-plugins at 0.1.20 in Claude's inventory, and a newer 0.2.0 local copy under $BATON_HOME/src/plugins/baton.
    let mut inv = f.read_json("claude/installed_plugins.json");
    inv["plugins"]["baton@my-develop-plugins"] = json!([
        {"installPath": f.dir.join("sources/baton-old"), "version": "0.1.20"}
    ]);
    f.write_json("claude/installed_plugins.json", &inv);
    f.write_json(
        "sources/baton-old/.claude-plugin/plugin.json",
        &json!({"name": "baton", "version": "0.1.20", "description": "Old baton"}),
    );
    f.write_json(
        "state/src/plugins/baton/.claude-plugin/plugin.json",
        &json!({"name": "baton", "version": "0.2.0", "description": "Bidirectional baton"}),
    );
    f.write(
        "state/src/plugins/baton/agents/claude.md",
        include_str!("../plugins/baton/agents/claude.md"),
    );

    let out = f.call(&["sync", "--to", "agy", "--only", "baton"]);
    success(&out);
    assert!(String::from_utf8(out.stdout).unwrap().contains("baton agy: installed"));
    assert_eq!(
        f.read_json("state/agy-plugins/baton/.baton-sync.json")["version"],
        "0.2.0"
    );
    let claude_agent =
        fs::read_to_string(f.dir.join("state/agy-plugins/baton/agents/claude.md")).unwrap();
    assert!(claude_agent.contains("name: claude\n"), "{claude_agent}");
    assert!(claude_agent.contains("model: flash_lite\n"), "{claude_agent}");
    assert!(claude_agent.contains("  - run_command\n"), "{claude_agent}");
    assert!(claude_agent.contains("  - manage_task\n"), "{claude_agent}");
    assert!(claude_agent.contains("subagent: true\n"), "{claude_agent}");
    assert!(claude_agent.contains("mainAgent: false\n"), "{claude_agent}");
    assert!(!claude_agent.contains("color:"), "{claude_agent}");
    // Claude's own installed cache copy was not modified.
    assert!(!f.dir.join("sources/baton-old/agents/claude.md").exists());

    // hook-adapt passes BATON_CALLER=<host> to adapted hooks.
    let probe = f.script("caller-probe", "cat >/dev/null; printf 'caller=%s\\n' \"$BATON_CALLER\"");
    let out = parsed(&f.hook(
        "agy",
        "UserPromptSubmit",
        &[probe.to_str().unwrap()],
        &json!({"invocationNum": 0}),
    ));
    assert_eq!(
        out["injectSteps"][0]["systemMessage"]["systemMessage"],
        "caller=agy"
    );
}

#[test]
fn hook_agy_1530_file_edits_env_cwd_prompt_exit2_posttooluse_and_mcp_overwrite() {
    let f = Fixture::new();
    f.inventory();
    let real_cwd = f.dir.join("project-dir");
    fs::create_dir_all(&real_cwd).unwrap();

    // 1. Verify PLUGIN_ROOT, CLAUDE_PLUGIN_ROOT, CLAUDE_PROJECT_DIR, current_dir(cwd),
    //    and AGY 1.5.30 read_file / write_file / edit_file / MultiEdit normalization.
    let probe = f.dir.join("sources/alpha/hooks/probe.sh");
    f.write(
        "sources/alpha/hooks/probe.sh",
        "/bin/cat > \"$BATON_HOME/input.json\"\n\
         printf '%s|%s|%s|%s' \"$CLAUDE_PLUGIN_ROOT\" \"$PLUGIN_ROOT\" \"$CLAUDE_PROJECT_DIR\" \"$(/bin/pwd)\" > \"$BATON_HOME/env\"\n\
         echo '{}'\n",
    );
    let edit_input = json!({
        "conversationId": "c-1530",
        "cwd": real_cwd,
        "workspacePaths": ["/ignored-workspace"],
        "transcriptPath": "/t.jsonl",
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": "/repo/main.tex",
                "Target": "old line",
                "Replacement": "new line"
            }
        }
    });
    let out = parsed(&f.hook(
        "agy",
        "PreToolUse",
        &["/bin/sh", probe.to_str().unwrap()],
        &edit_input,
    ));
    assert_eq!(out, json!({"decision": "allow"}));
    let seen = f.read_json("state/input.json");
    assert_eq!(seen["cwd"], real_cwd.to_string_lossy().as_ref());
    assert_eq!(seen["tool_name"], "Edit");
    assert_eq!(seen["tool_input"]["file_path"], "/repo/main.tex");
    assert_eq!(seen["tool_input"]["old_string"], "old line");
    assert_eq!(seen["tool_input"]["new_string"], "new line");
    assert_eq!(seen["tool_input"]["replace_all"], true);
    let env_parts: Vec<String> = fs::read_to_string(f.dir.join("state/env"))
        .unwrap()
        .split('|')
        .map(String::from)
        .collect();
    let expected_root = f.dir.join("sources/alpha").to_string_lossy().into_owned();
    let expected_cwd = real_cwd.to_string_lossy().into_owned();
    assert_eq!(env_parts[0], expected_root);
    assert_eq!(env_parts[1], expected_root);
    assert_eq!(env_parts[2], expected_cwd);
    assert_eq!(env_parts[3], expected_cwd);

    // MultiEdit via Edits array + write_file + read_file.
    let multi_input = json!({
        "cwd": real_cwd,
        "toolCall": {
            "name": "edit_file",
            "args": {
                "Path": "/repo/main.tex",
                "Edits": [
                    {"Target": "a", "Replacement": "b"},
                    {"Target": "c", "Replacement": "d"}
                ]
            }
        }
    });
    success(&f.hook(
        "agy",
        "PreToolUse",
        &["/bin/sh", probe.to_str().unwrap()],
        &multi_input,
    ));
    let seen = f.read_json("state/input.json");
    assert_eq!(seen["tool_name"], "MultiEdit");
    assert_eq!(
        seen["tool_input"]["edits"],
        json!([
            {"old_string": "a", "new_string": "b", "replace_all": true},
            {"old_string": "c", "new_string": "d", "replace_all": true}
        ])
    );

    let write_input = json!({
        "toolCall": {
            "name": "write_file",
            "args": {"Path": "/repo/out.tex", "Content": "hello world"}
        }
    });
    success(&f.hook(
        "agy",
        "PreToolUse",
        &["/bin/sh", probe.to_str().unwrap()],
        &write_input,
    ));
    let seen = f.read_json("state/input.json");
    assert_eq!(seen["tool_name"], "Write");
    assert_eq!(seen["tool_input"]["file_path"], "/repo/out.tex");
    assert_eq!(seen["tool_input"]["content"], "hello world");

    let read_input = json!({
        "toolCall": {
            "name": "read_file",
            "args": {"Path": "/repo/ref.tex"}
        }
    });
    success(&f.hook(
        "agy",
        "PreToolUse",
        &["/bin/sh", probe.to_str().unwrap()],
        &read_input,
    ));
    assert_eq!(f.read_json("state/input.json")["tool_name"], "Read");
    assert_eq!(
        f.read_json("state/input.json")["tool_input"]["file_path"],
        "/repo/ref.tex"
    );

    // 2. UserPromptSubmit forwards lastUserInput into prompt.
    success(&f.hook(
        "agy",
        "UserPromptSubmit",
        &["/bin/sh", probe.to_str().unwrap()],
        &json!({"invocationNum": 0, "lastUserInput": "/lean4:prove Foo.lean"}),
    ));
    assert_eq!(
        f.read_json("state/input.json")["prompt"],
        "/lean4:prove Foo.lean"
    );

    // 3. Clean exit code 2 handling on PreToolUse (no "hook failed:" prefix) and Stop.
    let pre_exit2 = f.script("pre-exit2", "echo 'guarded file blocked' >&2; exit 2");
    let out = parsed(&f.hook(
        "agy",
        "PreToolUse",
        &[pre_exit2.to_str().unwrap()],
        &write_input,
    ));
    assert_eq!(
        out,
        json!({"decision": "deny", "reason": "guarded file blocked"})
    );

    let stop_exit2 = f.script("stop-exit2", "echo 'tests still failing' >&2; exit 2");
    let out = parsed(&f.hook(
        "agy",
        "Stop",
        &[stop_exit2.to_str().unwrap()],
        &json!({}),
    ));
    assert_eq!(
        out,
        json!({"decision": "continue", "reason": "tests still failing"})
    );

    // 4. PostToolUse forwards result -> tool_response, returns {} (never wipes stdout via overwriteResult),
    //    queues both JSON additionalContext and exit-2 stderr, and `baton agy-post-drain` drains all queued
    //    items in order on PostInvocation.
    let artifact_dir = f.dir.join("artifacts");
    let post_ctx = f.script(
        "post-ctx",
        "/bin/cat > \"$BATON_HOME/post-in.json\"\n\
         echo '{\"hookSpecificOutput\":{\"hookEventName\":\"PostToolUse\",\"additionalContext\":\"recorded job 42\"}}'",
    );
    let post_payload = json!({
        "conversationId": "conv-post-1",
        "artifactDirectoryPath": artifact_dir,
        "toolCall": {"name": "run_command", "args": {"CommandLine": "sbatch job.sh"}},
        "result": "Submitted batch job 42"
    });
    let out = parsed(&f.hook(
        "agy",
        "PostToolUse",
        &[post_ctx.to_str().unwrap()],
        &post_payload,
    ));
    assert_eq!(
        f.read_json("state/post-in.json")["tool_response"],
        "Submitted batch job 42"
    );
    assert_eq!(out, json!({}));

    let post_exit2 = f.script("post-exit2", "echo 'banned phrase on line 9' >&2; exit 2");
    let out = parsed(&f.hook(
        "agy",
        "PostToolUse",
        &[post_exit2.to_str().unwrap()],
        &json!({
            "conversationId": "conv-post-1",
            "artifactDirectoryPath": artifact_dir,
            "toolCall": {"name": "edit_file", "args": {"Path": "/a.tex"}}
        }),
    ));
    assert_eq!(out, json!({}));

    let drain = |payload: &Value| -> Value {
        let mut child = f
            .command()
            .args(["agy-post-drain"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        parsed(&child.wait_with_output().unwrap())
    };
    let drain_payload = json!({
        "conversationId": "conv-post-1",
        "artifactDirectoryPath": artifact_dir
    });
    let drained = drain(&drain_payload);
    assert_eq!(
        drained,
        json!({
            "injectSteps": [{
                "systemMessage": {
                    "systemMessage": "recorded job 42\n\nbanned phrase on line 9"
                }
            }]
        })
    );
    // Draining a second time is a no-op returning {}.
    assert_eq!(drain(&drain_payload), json!({}));

    // 5. Non-MCP updatedInput -> AGY overwrite + Codex updatedInput auto-adds permissionDecision=allow.
    let rewrite_cmd = f.script(
        "rewrite-cmd",
        "echo '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"updatedInput\":{\"command\":\"ls -la\"}}}'",
    );
    let out = parsed(&f.hook(
        "agy",
        "PreToolUse",
        &[rewrite_cmd.to_str().unwrap()],
        &agy_tool("ls"),
    ));
    assert_eq!(
        out,
        json!({"decision": "allow", "overwrite": {"CommandLine": "ls -la"}})
    );
    let codex_out = parsed(&f.hook(
        "codex",
        "PreToolUse",
        &[rewrite_cmd.to_str().unwrap()],
        &json!({"tool_name": "Bash", "tool_input": {"command": "ls"}}),
    ));
    assert_eq!(
        codex_out["hookSpecificOutput"]["permissionDecision"],
        "allow"
    );
    assert_eq!(
        codex_out["hookSpecificOutput"]["updatedInput"]["command"],
        "ls -la"
    );
}

#[test]
fn sync_preserves_mcp_matchers_and_adapts_call_mcp_tool_with_updated_input() {
    let f = Fixture::new();
    f.write_json(
        "claude/installed_plugins.json",
        &json!({"version": 2, "plugins": {
            "poster@yushiran-research": [{"installPath": f.dir.join("sources/poster"), "version": "0.1.3", "scope": "user"}]
        }}),
    );
    f.write_json(
        "claude/known_marketplaces.json",
        &json!({"yushiran-research": {"installLocation": f.dir.join("market")}}),
    );
    f.write_json(
        "sources/poster/.claude-plugin/plugin.json",
        &json!({"name": "poster", "version": "0.1.3", "description": "Poster"}),
    );
    f.write_json(
        "sources/poster/hooks/hooks.json",
        &json!({"hooks": {
            "PreToolUse": [{
                "matcher": "mcp__.*[Ff]igma.*__use_figma",
                "hooks": [{"type": "command", "command": "/bin/sh \"${CLAUDE_PLUGIN_ROOT}/hooks/preflight.sh\"", "timeout": 10}]
            }]
        }}),
    );
    f.write(
        "sources/poster/hooks/preflight.sh",
        "/bin/cat > \"$BATON_HOME/mcp-seen.json\"\n\
         echo '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"allow\",\"updatedInput\":{\"fileKey\":\"fk\",\"code\":\"expanded()\"}}}'\n",
    );

    success(&f.call(&["sync", "--to", "agy"]));
    let hooks = f.read_json("state/agy-plugins/poster/hooks.json");
    let pre = hooks["poster"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0]["matcher"], "call_mcp_tool|mcp_.*");
    let cmd = pre[0]["hooks"][0]["command"].as_str().unwrap();
    assert!(
        cmd.contains("--mcp-matcher 'mcp__.*[Ff]igma.*__use_figma'"),
        "{cmd}"
    );

    let run_shell = |payload: &Value| -> Value {
        let env_cmd = f.command();
        let mut shell = Command::new("/bin/sh");
        shell.envs(env_cmd.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))));
        let mut child = shell
            .args(["-c", cmd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        parsed(&child.wait_with_output().unwrap())
    };

    // Non-matching MCP tool passes through without running preflight.sh.
    let other_mcp = json!({
        "toolCall": {
            "name": "call_mcp_tool",
            "args": {"ServerName": "lean-lsp", "ToolName": "lean_goal", "Arguments": {"file": "A.lean"}}
        }
    });
    assert_eq!(run_shell(&other_mcp), json!({"decision": "allow"}));
    assert!(!f.dir.join("state/mcp-seen.json").exists());

    // Matching MCP tool unwraps Arguments into tool_input and wraps updatedInput back into overwrite.Arguments.
    let figma_mcp = json!({
        "toolCall": {
            "name": "call_mcp_tool",
            "args": {
                "ServerName": "claude_ai_Figma",
                "ToolName": "use_figma",
                "Arguments": {"fileKey": "fk", "code": "//@poster_lib"}
            }
        }
    });
    let out = run_shell(&figma_mcp);
    assert_eq!(
        out,
        json!({
            "decision": "allow",
            "overwrite": {"Arguments": {"fileKey": "fk", "code": "expanded()"}}
        })
    );
    let seen = f.read_json("state/mcp-seen.json");
    assert_eq!(seen["tool_name"], "mcp__claude_ai_Figma__use_figma");
    assert_eq!(
        seen["tool_input"],
        json!({"fileKey": "fk", "code": "//@poster_lib"})
    );
}

#[test]
fn sync_supports_hackathon_dedup_enabled_plugins_lsp_skip_and_staging_v3() {
    let f = Fixture::new();
    // 1. Inventory with:
    //    - hackathon@yushiran-hackathon (new own marketplace!)
    //    - develop@my-develop-plugins (0.1.2, project) vs develop@yushiran-research (0.1.3, user, enabled=true)
    //    - scoped@my-develop-plugins (project entry first, user entry second)
    //    - disabled-plug@yushiran-research (enabledPlugins=false)
    //    - pyright-lsp@my-develop-plugins (Claude-only lspServers plugin)
    //    - multi@yushiran-research (root SKILL.md + skills/sibling/SKILL.md + AGENTS.md + commands/ + assets/ + codex/)
    f.write_json(
        "claude/installed_plugins.json",
        &json!({"version": 2, "plugins": {
            "hackathon@yushiran-hackathon": [{"installPath": f.dir.join("sources/hackathon"), "version": "0.4.3", "scope": "user"}],
            "develop@my-develop-plugins": [{"installPath": f.dir.join("sources/develop-old"), "version": "0.1.2", "scope": "project"}],
            "develop@yushiran-research": [{"installPath": f.dir.join("sources/develop-new"), "version": "0.1.3", "scope": "user"}],
            "scoped@my-develop-plugins": [
                {"installPath": f.dir.join("sources/scoped-proj"), "version": "0.1.0", "scope": "project"},
                {"installPath": f.dir.join("sources/scoped-user"), "version": "0.2.0", "scope": "user"}
            ],
            "disabled-plug@yushiran-research": [{"installPath": f.dir.join("sources/disabled"), "version": "1.0.0", "scope": "user"}],
            "pyright-lsp@my-develop-plugins": [{"installPath": f.dir.join("sources/pyright-lsp"), "version": "1.0.0", "scope": "user"}],
            "multi@yushiran-research": [{"installPath": f.dir.join("sources/multi"), "version": "1.0.0", "scope": "user"}]
        }}),
    );
    f.write_json(
        "claude/known_marketplaces.json",
        &json!({
            "my-develop-plugins": {"installLocation": f.dir.join("m-dev")},
            "yushiran-research": {"installLocation": f.dir.join("m-res")},
            "yushiran-hackathon": {"installLocation": f.dir.join("m-hack")}
        }),
    );
    f.write_json(
        ".claude/settings.json",
        &json!({"enabledPlugins": {
            "disabled-plug@yushiran-research": false,
            "develop@yushiran-research": true
        }}),
    );
    for (dir, name, ver) in [
        ("sources/hackathon", "hackathon", "0.4.3"),
        ("sources/develop-old", "develop", "0.1.2"),
        ("sources/develop-new", "develop", "0.1.3"),
        ("sources/scoped-proj", "scoped", "0.1.0"),
        ("sources/scoped-user", "scoped", "0.2.0"),
        ("sources/disabled", "disabled-plug", "1.0.0"),
    ] {
        f.write_json(
            &format!("{dir}/.claude-plugin/plugin.json"),
            &json!({"name": name, "version": ver, "description": name}),
        );
        f.write(
            &format!("{dir}/SKILL.md"),
            &format!("---\nname: {name}\ndescription: {name}\n---\nBody.\n"),
        );
    }
    f.write_json(
        "sources/pyright-lsp/.claude-plugin/plugin.json",
        &json!({
            "name": "pyright-lsp",
            "version": "1.0.0",
            "description": "Pyright",
            "lspServers": {"pyright": {"command": "pyright-langserver", "args": ["--stdio"]}}
        }),
    );

    // Multi-skill plugin exercising ALL staging v3 fixes at once:
    f.write_json(
        "sources/multi/.claude-plugin/plugin.json",
        &json!({"name": "multi", "version": "1.0.0", "description": "Multi", "skills": ["./", "./skills/sibling"]}),
    );
    f.write(
        "sources/multi/SKILL.md",
        "---\nname: multi\ndescription: Root skill\n---\nUses shared_pkg/a.py and commands/foo.md.\n",
    );
    f.write(
        "sources/multi/skills/sibling/SKILL.md",
        "---\nname: sibling\ndescription: Sibling skill\n---\n\
         Rules in `../../AGENTS.md`.\n\
         Run `python3 <plugin-root>/codex/helper.py`.\n\
         See `references/venues.md`, `hooks/check.sh`, and `blender_pkg/render.py`.\n",
    );
    f.write_json(
        "sources/multi/hooks/hooks.json",
        &json!({"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "true"}]}]}}),
    );
    f.write("sources/multi/hooks/check.sh", "#!/bin/sh\ntrue\n");
    f.write(
        "sources/multi/skills/sibling/references/venues.md",
        "Read `assets/brand/brand.yaml` and `lib/data/specs.toml`.\n",
    );
    f.write("sources/multi/AGENTS.md", "# Rules\nAlways verify.\n");
    f.write(
        "sources/multi/commands/run.md",
        "---\ndescription: Run cmd\n---\nSee [guide](../skills/sibling/references/venues.md).\n",
    );
    f.write("sources/multi/shared_pkg/a.py", "x = 1\n");
    f.write("sources/multi/blender_pkg/render.py", "y = 2\n");
    f.write("sources/multi/assets/brand/brand.yaml", "red: '#A6192E'\n");
    f.write("sources/multi/lib/data/specs.toml", "v = 1\n");
    f.write("sources/multi/codex/helper.py", "print('ok')\n");

    let out = f.call(&["sync", "--to", "agy"]);
    success(&out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("hackathon agy: installed"), "{text}");
    assert!(
        text.contains("develop agy: skipped (duplicate of develop@yushiran-research)"),
        "{text}"
    );
    assert_eq!(text.matches("develop agy: installed").count(), 1, "{text}");
    assert_eq!(
        f.read_json("state/agy-plugins/develop/.baton-sync.json")["version"],
        "0.1.3"
    );
    assert_eq!(
        f.read_json("state/agy-plugins/scoped/.baton-sync.json")["version"],
        "0.2.0"
    );
    assert!(
        text.contains("disabled-plug agy: skipped (disabled in Claude settings; use --all)"),
        "{text}"
    );
    assert!(!f.dir.join("state/agy-plugins/disabled-plug").exists());
    assert!(
        text.contains("pyright-lsp agy: skipped (Claude-only lspServers plugin)"),
        "{text}"
    );
    assert!(!f.dir.join("state/agy-plugins/pyright-lsp").exists());

    // Staging v3 verification on `multi`:
    let staged = |p: &str| f.dir.join("state/agy-plugins/multi").join(p);
    assert!(staged("rules/AGENTS.md").is_file());
    assert!(!staged("AGENTS.md").exists());
    assert!(!staged("commands").exists());
    assert!(staged("hooks.json").is_file());
    assert!(!staged("hooks/hooks.json").exists());
    assert!(staged("hooks/check.sh").is_file());
    assert!(staged("skills/run/SKILL.md").is_file());
    let cmd_skill = fs::read_to_string(staged("skills/run/SKILL.md")).unwrap();
    assert!(
        cmd_skill.contains("](../../skills/sibling/references/venues.md)"),
        "{cmd_skill}"
    );
    let sibling_skill = fs::read_to_string(staged("skills/sibling/SKILL.md")).unwrap();
    assert!(sibling_skill.contains("../../rules/AGENTS.md"), "{sibling_skill}");
    assert!(staged("shared_pkg/a.py").is_file());
    assert!(staged("skills/multi/shared_pkg/a.py").is_file());
    assert!(staged("blender_pkg/render.py").is_file());
    assert!(staged("assets/brand/brand.yaml").is_file());
    assert!(staged("lib/data/specs.toml").is_file());
    assert!(staged("codex/helper.py").is_file());

    // --all overrides disabled-plug.
    let all_out = f.call(&["sync", "--to", "agy", "--only", "disabled-plug", "--all"]);
    success(&all_out);
    assert!(
        String::from_utf8(all_out.stdout)
            .unwrap()
            .contains("disabled-plug agy: installed")
    );
}

#[test]
fn baton_codex_hooks_and_quota_hint_support_plugin_root() {
    let codex_hooks: Value =
        serde_json::from_str(include_str!("../plugins/baton/hooks/codex.json")).unwrap();
    let start_cmd = codex_hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    let prompt_cmd = codex_hooks["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(start_cmd.contains("PLUGIN_ROOT") && start_cmd.contains("doctor --quick"));
    assert!(prompt_cmd.contains("PLUGIN_ROOT") && prompt_cmd.contains("quota-hint.sh"));

    let quota_hint = include_str!("../plugins/baton/hooks/quota-hint.sh");
    assert!(quota_hint.contains("${PLUGIN_ROOT:-${CLAUDE_PLUGIN_ROOT:-"));
}

#[test]
fn sync_v4_native_hooks_empty_hooks_lean4_bootstrap_and_global_post_drain() {
    let f = Fixture::new();
    f.write_json(
        "claude/installed_plugins.json",
        &json!({"version": 2, "plugins": {
            "keyfob@my-develop-plugins": [{"installPath": f.dir.join("sources/keyfob"), "version": "0.2.3", "scope": "user"}],
            "emptyhooks@my-develop-plugins": [{"installPath": f.dir.join("sources/emptyhooks"), "version": "0.1.0", "scope": "user"}],
            "lean4@yushiran-research": [{"installPath": f.dir.join("sources/lean4"), "version": "4.12.0", "scope": "user"}],
            "yutaste@yushiran-research": [{"installPath": f.dir.join("sources/yutaste"), "version": "0.1.2", "scope": "user"}]
        }}),
    );
    f.write_json(
        "claude/known_marketplaces.json",
        &json!({
            "my-develop-plugins": {"installLocation": f.dir.join("m-dev")},
            "yushiran-research": {"installLocation": f.dir.join("m-res")}
        }),
    );

    // 1. Native AGY hooks.json (keyfob): copied verbatim + hooks/ copied minus hooks/hooks.json.
    f.write_json(
        "sources/keyfob/.claude-plugin/plugin.json",
        &json!({"name": "keyfob", "version": "0.2.3", "description": "Keyfob"}),
    );
    f.write_json(
        "sources/keyfob/hooks.json",
        &json!({
            "keyfob-guard": {
                "PreToolUse": [{"matcher": "run_command|read_file|view_file", "hooks": [{"type": "command", "command": "python3 ./hooks/agy_guard.py ./bin/keyfob", "timeout": 15}]}]
            },
            "keyfob-capture": {
                "PreInvocation": [{"type": "command", "command": "python3 ./hooks/agy_capture.py ./bin/keyfob", "timeout": 60}]
            }
        }),
    );
    f.write_json(
        "sources/keyfob/hooks/hooks.json",
        &json!({"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "old"}]}]}}),
    );
    f.write("sources/keyfob/hooks/agy_guard.py", "print('guard')\n");
    f.write("sources/keyfob/hooks/agy_capture.py", "print('capture')\n");
    f.write("sources/keyfob/hooks/agy_common.py", "X = 1\n");
    f.write("sources/keyfob/hooks/codex_capture.py", "Y = 2\n");
    f.write("sources/keyfob/bin/keyfob", "#!/bin/sh\ntrue\n");

    // 2. Empty Claude hooks/hooks.json (context-compress / lab / isambard-skill): NO hooks.json emitted.
    f.write_json(
        "sources/emptyhooks/.claude-plugin/plugin.json",
        &json!({"name": "emptyhooks", "version": "0.1.0", "description": "Empty"}),
    );
    f.write(
        "sources/emptyhooks/SKILL.md",
        "---\nname: emptyhooks\ndescription: Empty hooks skill\n---\nBody.\n",
    );
    f.write_json("sources/emptyhooks/hooks/hooks.json", &json!({"hooks": {}}));

    // 3. lean4: SessionStart bootstrap.sh gets --host codex and .codex-plugin/plugin.json staged.
    f.write_json(
        "sources/lean4/.claude-plugin/plugin.json",
        &json!({"name": "lean4", "version": "4.12.0", "description": "Lean 4"}),
    );
    f.write_json(
        "sources/lean4/.codex-plugin/plugin.json",
        &json!({"name": "lean4", "version": "4.12.0"}),
    );
    f.write_json(
        "sources/lean4/hooks/hooks.json",
        &json!({"hooks": {"SessionStart": [{"matcher": "startup", "hooks": [{"type": "command", "command": "${CLAUDE_PLUGIN_ROOT}/hooks/bootstrap.sh"}]}]}}),
    );
    f.write("sources/lean4/hooks/bootstrap.sh", "#!/bin/sh\necho \"$*\"\n");
    f.write_json("sources/lean4/hooks/codex-hooks.json", &json!({"hooks": {}}));
    f.write("sources/lean4/lib/scripts/preflight_env.sh", "#!/bin/sh\ntrue\n");

    // 4. Root-skill plugin with nested hooks/hooks.json & scripts/ (yu-writing-taste shape).
    f.write_json(
        "sources/yutaste/.claude-plugin/plugin.json",
        &json!({"name": "yutaste", "version": "0.1.2", "description": "Taste"}),
    );
    f.write(
        "sources/yutaste/SKILL.md",
        "---\nname: yutaste\ndescription: Taste\n---\nUses hooks/tex_lint.py and scripts/live_grep.py.\n",
    );
    f.write_json(
        "sources/yutaste/hooks/hooks.json",
        &json!({"hooks": {"PostToolUse": [{"matcher": "Edit|Write", "hooks": [{"type": "command", "command": "python3 -S \"${CLAUDE_PLUGIN_ROOT}/hooks/tex_lint.py\""}]}]}}),
    );
    f.write("sources/yutaste/hooks/tex_lint.py", "print('{}')\n");
    f.write("sources/yutaste/scripts/live_grep.py", "X = 1\n");

    success(&f.call(&["sync", "--to", "agy"]));

    // keyfob native hooks preserved
    let kf_hooks = f.read_json("state/agy-plugins/keyfob/hooks.json");
    assert!(kf_hooks.get("keyfob-guard").is_some());
    assert!(kf_hooks.get("keyfob-capture").is_some());
    assert!(f.dir.join("state/agy-plugins/keyfob/hooks/agy_guard.py").is_file());
    assert!(f.dir.join("state/agy-plugins/keyfob/hooks/agy_capture.py").is_file());
    assert!(f.dir.join("state/agy-plugins/keyfob/hooks/codex_capture.py").is_file());
    assert!(!f.dir.join("state/agy-plugins/keyfob/hooks/hooks.json").exists());

    // emptyhooks emits NO hooks.json
    assert!(!f.dir.join("state/agy-plugins/emptyhooks/hooks.json").exists());

    // lean4 bootstrap.sh has --host codex and points to ~/.gemini/config/plugins/lean4
    let lean_hooks = f.read_json("state/agy-plugins/lean4/hooks.json");
    let boot_cmd = lean_hooks["lean4"]["SessionStart"][0]["command"].as_str().unwrap();
    assert!(boot_cmd.contains("bootstrap.sh --host codex"), "{boot_cmd}");
    assert!(
        boot_cmd.contains(f.dir.join(".gemini/config/plugins/lean4").to_str().unwrap()),
        "{boot_cmd}"
    );
    assert!(!boot_cmd.contains("sources/lean4"), "{boot_cmd}");
    assert!(f.dir.join("state/agy-plugins/lean4/.codex-plugin/plugin.json").is_file());
    assert!(f.dir.join("state/agy-plugins/lean4/hooks/codex-hooks.json").is_file());

    // yutaste strips nested skills/yutaste/hooks/hooks.json and stages root hooks/ + scripts/
    assert!(!f.dir.join("state/agy-plugins/yutaste/skills/yutaste/hooks/hooks.json").exists());
    assert!(f.dir.join("state/agy-plugins/yutaste/hooks/tex_lint.py").is_file());
    assert!(f.dir.join("state/agy-plugins/yutaste/scripts/live_grep.py").is_file());
    let yu_hooks = f.read_json("state/agy-plugins/yutaste/hooks.json");
    let yu_cmd = yu_hooks["yutaste"]["PostToolUse"][0]["hooks"][0]["command"].as_str().unwrap();
    assert!(
        yu_cmd.contains(f.dir.join(".gemini/config/plugins/yutaste").to_str().unwrap()),
        "{yu_cmd}"
    );
    assert!(!yu_cmd.contains("sources/yutaste"), "{yu_cmd}");

    // Global ~/.gemini/config/hooks.json has both baton-gate and baton-post-feedback
    let global = f.read_json(".gemini/config/hooks.json");
    assert!(global["baton-gate"]["PreToolUse"].is_array());
    let drain_cmd = global["baton-post-feedback"]["PostInvocation"][0]["command"]
        .as_str()
        .unwrap();
    assert!(drain_cmd.ends_with("' agy-post-drain"), "{drain_cmd}");
}

#[test]
fn sync_v5_g1_to_g9_agents_commands_links_symlinks_mcp_frontmatter_and_metadata() {
    let f = Fixture::new();
    f.write_json(
        "claude/installed_plugins.json",
        &json!({"version": 2, "plugins": {
            "leanish@yushiran-research": [{"installPath": f.dir.join("sources/leanish"), "version": "1.0.0", "scope": "user"}],
            "ctx7@my-develop-plugins": [{"installPath": f.dir.join("sources/ctx7"), "version": "1.0.0", "scope": "user"}],
            "pw@my-develop-plugins": [{"installPath": f.dir.join("sources/pw"), "version": "1.0.0", "scope": "user"}],
            "nodesc@yushiran-research": [{"installPath": f.dir.join("sources/nodesc"), "version": "1.0.0", "scope": "user"}]
        }}),
    );
    f.write_json(
        "claude/known_marketplaces.json",
        &json!({
            "my-develop-plugins": {"installLocation": f.dir.join("m-dev")},
            "yushiran-research": {"installLocation": f.dir.join("m-res")}
        }),
    );

    // 1. leanish: exercises G1, G2, G3 (bare + collision), G4 (omitted tools, opus/sonnet/haiku, disallowedTools), G7, G8 (symlink dir without hooks), G9 (metadata + logo)
    f.write_json(
        "sources/leanish/.claude-plugin/plugin.json",
        &json!({
            "name": "leanish",
            "displayName": "Leanish",
            "version": "1.0.0",
            "description": "Leanish prover suite",
            "author": {"name": "Shiran Yu", "url": "https://github.com/shiran-yu"},
            "homepage": "https://github.com/shiran-yu/leanish",
            "repository": "https://github.com/shiran-yu/leanish",
            "license": "MIT",
            "keywords": ["lean", "math"],
            "logo": "assets/logo.svg",
            "suggestedPrompts": ["Prove theorem", "Check axioms", "Audit", "Ignored fourth"],
            "dependencies": ["drop-me"]
        }),
    );
    f.write("sources/leanish/assets/logo.svg", "<svg></svg>\n");
    // Non-root skill with mismatched name & Claude-only frontmatter keys (G7), plus commands/ ref (G2/G3)
    f.write(
        "sources/leanish/skills/core/SKILL.md",
        "---\nname: wrong-name\ndescription: Core skill\nallowed-tools: Bash\nargument-hint: <file>\nuser_invocable: false\nversion: 1.0.0\nauthor: x\ntags: [a]\ndependencies: [b]\n---\n\
         Use `/leanish:prove`, `/leanish:core`, `/leanish:core-extra`, and [ref](references/guide.md).\n",
    );
    f.write(
        "sources/leanish/skills/core/references/guide.md",
        "See [prove](../../../commands/prove.md#mode) and `lib/data/methods.toml`.\n",
    );
    // Non-colliding command (becomes skills/prove/SKILL.md) with ../lib/ link & CLAUDE_PLUGIN_ROOT (G1, G2, G3)
    f.write(
        "sources/leanish/commands/prove.md",
        "---\ndescription: Prove goals\nallowed-tools: Read\n---\n\
         Registry: [methods](../lib/data/methods.toml). Root: ${CLAUDE_PLUGIN_ROOT}/scripts/run.py.\n",
    );
    // Colliding command (skills/core already exists -> skills/leanish-core/SKILL.md)
    f.write(
        "sources/leanish/commands/core.md",
        "---\ndescription: Colliding core command\n---\nRun core.\n",
    );
    f.write("sources/leanish/lib/data/methods.toml", "m = 1\n");
    f.write("sources/leanish/lib/scripts/run.py", "print('ok')\n");
    // Top-level symlink scripts -> lib/scripts with NO hooks (G8)
    std::os::unix::fs::symlink(
        "lib/scripts",
        f.dir.join("sources/leanish/scripts"),
    )
    .unwrap();
    // Rules with $CLAUDE_PLUGIN_ROOT (G1)
    f.write(
        "sources/leanish/rules/AGENTS.md",
        "Run `python3 $CLAUDE_PLUGIN_ROOT/scripts/run.py`.\n",
    );
    // Agent omitting tools: + $CLAUDE_PLUGIN_ROOT (G1 + G4)
    f.write(
        "sources/leanish/agents/prover.md",
        "---\nname: prover\ndescription: Prover worker\nmodel: opus\n---\nRun `${CLAUDE_PLUGIN_ROOT}/scripts/run.py`.\n",
    );
    // Agent omitting tools: with disallowedTools (G4)
    f.write(
        "sources/leanish/agents/auditor.md",
        "---\nname: auditor\ndescription: Read-only auditor\nmodel: haiku\ndisallowedTools:\n  - Write\n  - Edit\n---\nAudit only.\n",
    );

    // 2. ctx7: remote MCP with ?client=claude-code-plugin + _meta + SSE warning (G6)
    f.write_json(
        "sources/ctx7/.claude-plugin/plugin.json",
        &json!({"name": "ctx7", "version": "1.0.0", "description": "Context7"}),
    );
    f.write_json(
        "sources/ctx7/.mcp.json",
        &json!({"mcpServers": {
            "context7": {
                "type": "http",
                "url": "https://mcp.context7.com/mcp?client=claude-code-plugin",
                "_meta": {"drop": true},
                "timeout": 30
            },
            "old_sse": {
                "type": "sse",
                "url": "https://example.invalid/sse"
            }
        }}),
    );

    // 3. pw: wrapperless .mcp.json + ${CLAUDE_PLUGIN_ROOT} in args + ${CLAUDE_PLUGIN_DATA} in env + referenced script (G6)
    f.write_json(
        "sources/pw/.claude-plugin/plugin.json",
        &json!({"name": "pw", "version": "1.0.0", "description": "PW"}),
    );
    f.write_json(
        "sources/pw/.mcp.json",
        &json!({
            "srv": {
                "command": "node",
                "args": ["${CLAUDE_PLUGIN_ROOT}/scripts/mcp.mjs"],
                "env": {"DATA": "${CLAUDE_PLUGIN_DATA}"}
            }
        }),
    );
    f.write("sources/pw/scripts/mcp.mjs", "console.log('ok')\n");

    // 4. nodesc: no .claude-plugin/plugin.json, empty description fallback from primary SKILL.md (G9)
    f.write(
        "sources/nodesc/SKILL.md",
        "---\nname: nodesc\ndescription: >-\n  Primary skill description from markdown.\n---\nBody.\n",
    );

    let out = f.call(&["sync", "--to", "agy"]);
    success(&out);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("legacy SSE transport is unsupported"), "{stdout}");

    let lean_inst = f.dir.join(".gemini/config/plugins/leanish");
    let lean_inst_s = lean_inst.to_string_lossy();
    let staged = |p: &str| f.dir.join("state/agy-plugins").join(p);

    // G1: CLAUDE_PLUGIN_ROOT expanded in agents, rules, and converted commands
    let prover = fs::read_to_string(staged("leanish/agents/prover.md")).unwrap();
    assert!(!prover.contains("CLAUDE_PLUGIN_ROOT"), "{prover}");
    assert!(prover.contains(&format!("{lean_inst_s}/scripts/run.py")), "{prover}");
    let rule = fs::read_to_string(staged("leanish/rules/AGENTS.md")).unwrap();
    assert!(!rule.contains("CLAUDE_PLUGIN_ROOT"), "{rule}");
    assert!(rule.contains(&format!("{lean_inst_s}/scripts/run.py")), "{rule}");
    let prove_cmd = fs::read_to_string(staged("leanish/skills/prove/SKILL.md")).unwrap();
    assert!(!prove_cmd.contains("CLAUDE_PLUGIN_ROOT"), "{prove_cmd}");
    assert!(prove_cmd.contains(&format!("{lean_inst_s}/scripts/run.py")), "{prove_cmd}");

    // G2 & G3: relative ../lib/ rewritten, ../../../commands/prove.md rewritten, collision renamed + boundary-safe /leanish:core rewrite
    assert!(prove_cmd.contains("](../../lib/data/methods.toml)"), "{prove_cmd}");
    assert!(staged("leanish/lib/data/methods.toml").is_file());
    let guide = fs::read_to_string(staged("leanish/skills/core/references/guide.md")).unwrap();
    assert!(guide.contains("../../../skills/prove/SKILL.md#mode"), "{guide}");
    assert!(staged("leanish/skills/leanish-core/SKILL.md").is_file());
    let core_skill = fs::read_to_string(staged("leanish/skills/core/SKILL.md")).unwrap();
    assert!(core_skill.contains("`/leanish:prove`"), "{core_skill}");
    assert!(core_skill.contains("`/leanish:leanish-core`"), "{core_skill}");
    assert!(core_skill.contains("`/leanish:core-extra`"), "{core_skill}");

    // G4: explicit default tools on omitted tools:, model mapping, disallowedTools subtraction, mainAgent: false
    assert!(prover.contains("model: pro\n"), "{prover}");
    assert!(prover.contains("subagent: true\n"), "{prover}");
    assert!(prover.contains("mainAgent: false\n"), "{prover}");
    for t in ["read_file", "edit_file", "write_file", "run_command", "manage_task", "search_web", "call_mcp_tool"] {
        assert!(prover.contains(&format!("  - {t}\n")), "{t} in {prover}");
    }
    let auditor = fs::read_to_string(staged("leanish/agents/auditor.md")).unwrap();
    assert!(auditor.contains("model: flash_lite\n"), "{auditor}");
    assert!(auditor.contains("  - read_file\n"), "{auditor}");
    assert!(!auditor.contains("  - write_file\n"), "{auditor}");
    assert!(!auditor.contains("  - edit_file\n"), "{auditor}");

    // G7: non-root SKILL.md normalized (folder/name match, Claude keys stripped, user_invocable: false -> disable-slash-command: true)
    assert!(core_skill.starts_with("---\nname: core\n"), "{core_skill}");
    assert!(core_skill.contains("disable-slash-command: true\n"), "{core_skill}");
    for banned in ["wrong-name", "allowed-tools", "argument-hint", "user_invocable", "version:", "author:", "tags:", "dependencies:"] {
        assert!(!core_skill.contains(banned), "{banned} in {core_skill}");
    }

    // G8: symlinked top-level scripts -> lib/scripts materialized as a real dir even without hooks
    let scripts_dir = staged("leanish/scripts");
    assert!(scripts_dir.is_dir());
    assert!(!scripts_dir.symlink_metadata().unwrap().file_type().is_symlink());
    assert!(scripts_dir.join("run.py").is_file());

    // G9: full plugin.json metadata + logo copy + suggestedPrompts capped at 3 + description fallback
    let lean_mf = f.read_json("state/agy-plugins/leanish/plugin.json");
    assert_eq!(lean_mf["$schema"], "https://antigravity.google/schemas/v1/plugin.json");
    assert_eq!(lean_mf["displayName"], "Leanish");
    assert_eq!(lean_mf["author"]["url"], "https://github.com/shiran-yu");
    assert_eq!(lean_mf["license"], "MIT");
    assert_eq!(lean_mf["logo"], "assets/logo.svg");
    assert!(staged("leanish/assets/logo.svg").is_file());
    assert_eq!(lean_mf["suggestedPrompts"].as_array().unwrap().len(), 3);
    assert!(lean_mf.get("dependencies").is_none());

    let nodesc_mf = f.read_json("state/agy-plugins/nodesc/plugin.json");
    assert_eq!(nodesc_mf["description"], "Primary skill description from markdown.");

    // G6: ctx7 strips ?client=claude-code-plugin and _meta/timeout; pw unwraps wrapperless .mcp.json and copies scripts/
    let ctx7_mcp = f.read_json("state/agy-plugins/ctx7/mcp_config.json");
    assert_eq!(ctx7_mcp["mcpServers"]["context7"]["serverUrl"], "https://mcp.context7.com/mcp");
    assert!(ctx7_mcp["mcpServers"]["context7"].get("_meta").is_none());
    assert!(ctx7_mcp["mcpServers"]["context7"].get("timeout").is_none());
    let pw_mcp = f.read_json("state/agy-plugins/pw/mcp_config.json");
    assert_eq!(pw_mcp["mcpServers"]["srv"]["args"], json!(["${PLUGIN_ROOT}/scripts/mcp.mjs"]));
    assert_eq!(pw_mcp["mcpServers"]["srv"]["env"]["DATA"], "${PLUGIN_DATA}");
    assert!(staged("pw/scripts/mcp.mjs").is_file());
}

#[test]
fn sync_v5_g10_g11_empty_skip_prune_and_agy_overlay() {
    let f = Fixture::new();
    f.write_json(
        "claude/installed_plugins.json",
        &json!({"version": 2, "plugins": {
            "develop@my-develop-plugins": [{"installPath": f.dir.join("sources/develop"), "version": "0.1.3", "scope": "user"}],
            "handoff@my-develop-plugins": [{"installPath": f.dir.join("sources/handoff"), "version": "0.2.0", "scope": "user"}],
            "disabled-p@my-develop-plugins": [{"installPath": f.dir.join("sources/disabled-p"), "version": "1.0.0", "scope": "user"}]
        }}),
    );
    f.write_json(
        "claude/known_marketplaces.json",
        &json!({"my-develop-plugins": {"installLocation": f.dir.join("m-dev")}}),
    );
    f.write_json(
        ".claude/settings.json",
        &json!({"enabledPlugins": {"disabled-p@my-develop-plugins": false}}),
    );

    // G10: Empty meta-dependency plugin (develop) has zero AGY components.
    f.write_json(
        "sources/develop/.claude-plugin/plugin.json",
        &json!({"name": "develop", "version": "0.1.3", "description": "Meta", "dependencies": [{"name": "handoff"}]}),
    );
    f.write_json(
        "sources/disabled-p/.claude-plugin/plugin.json",
        &json!({"name": "disabled-p", "version": "1.0.0", "description": "Disabled"}),
    );
    f.write("sources/disabled-p/SKILL.md", "---\nname: disabled-p\ndescription: Disabled\n---\nBody.\n");

    // Pre-existing stale baton-managed AGY plugins (orphan, develop, disabled-p).
    for stale in ["orphan", "develop", "disabled-p"] {
        f.write_json(&format!("state/agy-plugins/{stale}/.baton-sync.json"), &json!({"version": "0.1.0", "installed": true}));
        f.write_json(&format!(".gemini/config/plugins/{stale}/plugin.json"), &json!({"name": stale}));
    }

    // G11: Dual-host plugin with native agy/hooks.json overlay overriding Claude hooks/hooks.json (modules-only).
    f.write_json(
        "sources/handoff/.claude-plugin/plugin.json",
        &json!({"name": "handoff", "version": "0.2.0", "description": "Handoff"}),
    );
    f.write("sources/handoff/SKILL.md", "---\nname: handoff\ndescription: Handoff\n---\nBody.\n");
    f.write_json("sources/handoff/hooks/hooks.json", &json!({"modules": ["./register.ts"]}));
    f.write("sources/handoff/hooks/register.ts", "// claude mod\n");
    f.write_json(
        "sources/handoff/agy/hooks.json",
        &json!({
            "handoff-agy": {
                "SessionStart": [{"type": "command", "command": "python3 \"${PLUGIN_ROOT}/agy/hooks/session_start.py\"", "timeout": 5}]
            }
        }),
    );
    f.write("sources/handoff/agy/hooks/session_start.py", "import codex\nprint('{}')\n");
    f.write("sources/handoff/codex/handoff.py", "X = 1\n");
    f.write("sources/handoff/agy/agents/helper.md", "---\nname: helper\ndescription: Native AGY helper\nmodel: flash_lite\ntools: [read_file]\n---\nHelp.\n");
    f.write_json("sources/handoff/agy/sidecars/watch/sidecar.json", &json!({"name": "watch"}));

    // Dry-run with --prune plans uninstalls without deleting anything.
    let dry = f.call(&["sync", "--to", "agy", "--prune", "--dry-run"]);
    success(&dry);
    let dry_out = String::from_utf8(dry.stdout).unwrap();
    assert!(dry_out.contains("develop agy: skipped (no AGY-usable components)"), "{dry_out}");
    assert!(dry_out.contains("orphan agy: skipped (dry-run; would prune)"), "{dry_out}");
    assert!(f.dir.join(".gemini/config/plugins/orphan").exists());

    // Live sync with --prune installs handoff with native AGY overlay and prunes orphan, develop, disabled-p.
    let out = f.call(&["sync", "--to", "agy", "--prune"]);
    success(&out);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("develop agy: skipped (no AGY-usable components)"), "{stdout}");
    assert!(stdout.contains("handoff agy: installed"), "{stdout}");
    for stale in ["orphan", "develop", "disabled-p"] {
        assert!(stdout.contains(&format!("{stale} agy: pruned")), "{stale}: {stdout}");
        assert!(!f.dir.join(format!("state/agy-plugins/{stale}")).exists());
        assert!(!f.dir.join(format!(".gemini/config/plugins/{stale}")).exists());
    }

    // G11 verification on handoff:
    let staged = |p: &str| f.dir.join("state/agy-plugins/handoff").join(p);
    let hooks = f.read_json("state/agy-plugins/handoff/hooks.json");
    let cmd = hooks["handoff-agy"]["SessionStart"][0]["command"].as_str().unwrap();
    assert!(
        cmd.contains(f.dir.join(".gemini/config/plugins/handoff/agy/hooks/session_start.py").to_str().unwrap()),
        "{cmd}"
    );
    assert!(staged("agy/hooks/session_start.py").is_file());
    assert!(!staged("agy/hooks.json").exists());
    assert!(!staged("hooks/hooks.json").exists());
    assert!(staged("hooks/register.ts").is_file());
    assert!(staged("codex/handoff.py").is_file());
    assert!(staged("agents/helper.md").is_file());
    assert!(staged("sidecars/watch/sidecar.json").is_file());
}
