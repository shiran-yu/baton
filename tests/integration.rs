use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    dir: PathBuf,
    repo: PathBuf,
    home: PathBuf,
    codex: PathBuf,
    agy: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "baton-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let repo = dir.join("repo");
        fs::create_dir(&repo).unwrap();
        let codex = dir.join("fake-codex");
        fs::write(&codex, include_str!("fixtures/codex.sh")).unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
        let agy = dir.join("fake-agy");
        fs::write(&agy, include_str!("fixtures/agy.sh")).unwrap();
        fs::set_permissions(&agy, fs::Permissions::from_mode(0o755)).unwrap();
        let fixture = Self {
            agy,
            home: dir.join("home"),
            dir,
            repo,
            codex,
        };
        fixture.git(&["init", "-b", "main"]);
        fixture.git(&["config", "user.name", "Test"]);
        fixture.git(&["config", "user.email", "test@localhost"]);
        fs::write(fixture.repo.join("README"), "initial\n").unwrap();
        fixture.git(&["add", "."]);
        fixture.git(&["commit", "-m", "initial"]);
        fixture
    }
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_baton"));
        // Clear inherited CLI host markers so tests are deterministic whether run from Claude,
        // agy, Codex, pi, or a plain shell.
        for var in [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_SESSION_ID",
            "ANTIGRAVITY_AGENT",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_SESSION_ID",
            "ANTIGRAVITY_CLI",
            "AGY_CONVERSATION_ID",
            "AGY_SESSION_ID",
            "AGY_AGENT",
            "GEMINI_CLI",
            "CODEX_THREAD_ID",
            "CODEX_SANDBOX",
            "CODEX_SESSION_ID",
            "CODEX_CLI",
            "PI_SESSION_ID",
            "PI_AGENT",
            "BATON_CALLER",
            "BATON_WORKER",
            "BATON_DEPTH",
        ] {
            cmd.env_remove(var);
        }
        // agy runs write baton's hook into ~/.gemini/config/hooks.json; keep tests off the real one.
        cmd.current_dir(&self.repo)
            .env("HOME", self.dir.join("user-home"))
            .env("BATON_HOME", &self.home)
            .env("BATON_CODEX", &self.codex)
            .env("BATON_AGY", &self.agy)
            .env("CODEX_HOME", self.dir.join("codex-home"))
            .env("TMPDIR", &self.dir)
            .env("BATON_AGY_WT_DIR", self.dir.join("agy-wt"))
            .env("BATON_NO_USAGE_REFRESH", "1")
            .env("USER", "baton-test-user")
            .env("SHELL", "/bin/sh")
            .env("LC_ALL", "C")
            .env("XDG_CONFIG_HOME", self.dir.join("xdg"))
            .env("UNRELATED_VARIABLE", "should-be-removed")
            .env("OPENAI_API_KEY", "should-be-removed")
            .env("KEYFOB_TEST", "should-be-removed")
            .env("CUSTOM_TOKEN", "should-be-removed");
        cmd
    }
    fn call(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
    fn brief(&self, name: &str, goal: &str, acceptance: &str) -> PathBuf {
        let path = self.dir.join(format!("{name}.md"));
        fs::write(&path, format!("## Goal\n{goal}\n\n## Files\n- `src/**`\n\n## Forbidden\nNo unrelated changes.\n\n## Acceptance\n```sh\n# one command per line\n\n{acceptance}\n```\n```\nfalse\n```\n")).unwrap();
        path
    }
    fn run(&self, id: &str, goal: &str, acceptance: &str) -> Output {
        let brief = self.brief(id, goal, acceptance);
        self.command()
            .args(["run", "codex", "--task", id, "--brief"])
            .arg(brief)
            .arg("--json")
            .output()
            .unwrap()
    }
    fn task(&self, task: &str) -> PathBuf {
        self.home.join("tasks").join(task)
    }
    fn read(&self, task: &str, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.task(task).join(file)).unwrap()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
fn code(out: &Output, expected: i32) {
    assert_eq!(
        out.status.code(),
        Some(expected),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn run_profile_result_resume_and_accept() {
    let f = Fixture::new();
    let out = f.run("good", "Write one file", "test -f src/output.txt");
    code(&out, 0);
    let result = json(&out);
    assert_eq!(result, f.read("good", "result.json"));
    assert_eq!(result["verified"], true);
    assert_eq!(result["status"], "done");
    assert_eq!(
        result["files_changed"],
        serde_json::json!(["src/output.txt"])
    );
    assert_eq!(result["diffstat"], "+1 -0 in 1 files");
    assert_eq!(
        result["tokens"],
        serde_json::json!({"input":190369,"cached":156288,"output":5927})
    );
    assert_eq!(result["acceptance"][0]["passed"], true);
    let wt = f.home.join("wt/good");
    assert!(wt.join(".git").is_file());
    assert_eq!(f.git(&["branch", "--list", "baton/good"]), "+ baton/good");
    let task = f.task("good");
    let args = fs::read_to_string(task.join("argv-no.txt")).unwrap();
    // The user's config loads; edit mode keeps Codex's default web search.
    let expected = vec![
        "exec".to_string(),
        "-m".into(),
        "gpt-6-astra".into(),
        "-c".into(),
        "model_reasoning_effort=\"xhigh\"".into(),
        "-c".into(),
        "model_reasoning_summary=\"none\"".into(),
        "-c".into(),
        "model_verbosity=\"low\"".into(),
        "-c".into(),
        "features.apps=false".into(),
        "-s".into(),
        "workspace-write".into(),
        "-C".into(),
        wt.display().to_string(),
        "--output-schema".into(),
        task.join("schema.json").display().to_string(),
        "-o".into(),
        task.join("last.json").display().to_string(),
        "--json".into(),
        "-".into(),
    ];
    assert_eq!(args.lines().collect::<Vec<_>>(), expected);
    let env = fs::read_to_string(task.join("environment.txt")).unwrap();
    assert!(env.contains("BATON_TASK=good"));
    assert!(!env.contains("should-be-removed"));
    assert_eq!(f.read("good", "meta.json")["thread_id"], "fake-thread-123");
    let status = f.read("good", "status.json");
    assert_eq!(status["commands"], 1);
    assert_eq!(status["last"], "cargo test");
    assert_eq!(status["phase"], "done");
    assert!(fs::read_to_string(task.join("log.txt"))
        .unwrap()
        .contains("$ cargo test  (exit 0)"));
    assert_eq!(
        fs::read_to_string(task.join("events.jsonl"))
            .unwrap()
            .lines()
            .count(),
        7 // thread, turn, command start/end, two agent messages, turn end
    );
    let ps = f.call(&["ps", "--json"]);
    code(&ps, 0);
    assert_eq!(json(&ps)[0]["task"], "good");
    for flag in ["--brief", "--log", "--diff"] {
        code(&f.call(&["show", "good", flag]), 0);
    }
    code(&f.call(&["show", "good"]), 0);
    let notes = f.dir.join("notes.md");
    fs::write(&notes, "Append the correction.").unwrap();
    let fixed = f
        .command()
        .args(["fix", "good", "--notes"])
        .arg(&notes)
        .output()
        .unwrap();
    code(&fixed, 0);
    // `codex exec resume` takes neither -s, -C nor -o (real CLI 0.163; the fake rejects them too):
    // the sandbox goes through -c and the result comes from the last agent message
    let resume_args = fs::read_to_string(task.join("argv-yes.txt")).unwrap();
    let fresh = args.strip_prefix("exec\n").unwrap();
    let common = &fresh[..fresh.find("-s\n").unwrap()];
    assert_eq!(
        resume_args,
        format!(
            "exec\nresume\nfake-thread-123\n{common}-c\nsandbox_mode=\"workspace-write\"\n--output-schema\n{}\n--json\n-\n",
            task.join("schema.json").display()
        )
    );
    assert_eq!(
        fs::read_to_string(task.join("input-yes.txt")).unwrap(),
        "Append the correction."
    );
    assert_eq!(
        f.read("good", "result.json")["diffstat"],
        "+2 -0 in 1 files"
    );
    assert_eq!(
        fs::read_to_string(f.home.join("ledger.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    code(&f.call(&["accept", "good"]), 0);
    assert!(!wt.exists());
    assert_eq!(
        fs::read_to_string(f.repo.join("src/output.txt")).unwrap(),
        "hello\nfixed\n"
    );
    assert_eq!(f.read("good", "meta.json")["closed"], true);
    code(
        &f.command()
            .args(["fix", "good", "--notes"])
            .arg(notes)
            .output()
            .unwrap(),
        2,
    );
}

#[test]
fn independent_verification_catches_scope_acceptance_and_empty_diff() {
    let f = Fixture::new();
    let outside = f.run("outside", "FAKE_OUT_OF_SCOPE", "true");
    code(&outside, 3);
    assert_eq!(json(&outside)["verified"], false);
    assert_eq!(
        json(&outside)["out_of_scope"],
        serde_json::json!(["outside.txt"])
    );
    let scope_prompt = fs::read_to_string(f.task("outside").join("fix-1.md")).unwrap();
    assert!(scope_prompt.contains("out_of_scope paths") && scope_prompt.contains("outside.txt"));
    let failed = f.run(
        "failed-test",
        "Change the file",
        "printf failed >&2; exit 7",
    );
    code(&failed, 3);
    assert_eq!(json(&failed)["acceptance"][0]["passed"], false);
    assert_eq!(json(&failed)["acceptance"][0]["tail"], "failed");
    let fix_prompt = fs::read_to_string(f.task("failed-test").join("fix-1.md")).unwrap();
    assert!(fix_prompt.contains("printf failed >&2; exit 7"));
    assert!(fix_prompt.contains("Output tail:\nfailed"));
    let empty = f.run("empty", "FAKE_NO_EDIT", "true");
    code(&empty, 3);
    assert_eq!(json(&empty)["files_changed"], serde_json::json!([]));
    code(&f.call(&["drop", "outside"]), 0);
    assert!(!f.home.join("wt/outside").exists());
    assert_eq!(f.git(&["branch", "--list", "baton/outside"]), "");
}

#[test]
fn lint_validation_and_task_paths() {
    let f = Fixture::new();
    let out = f.run("risky", "Read KEYFOB", "true");
    code(&out, 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("risk lint"));
    assert!(!f.home.exists());
    let missing = f.dir.join("missing.md");
    fs::write(&missing, "## Goal\nNo other headings\n").unwrap();
    code(
        &f.command()
            .args(["run", "codex", "--brief"])
            .arg(missing)
            .output()
            .unwrap(),
        2,
    );
    for args in [
        vec!["run", "agy"],
        vec!["show", "../escape"],
        vec!["run", "codex", "--brief", "a", "--timeout", "0"],
        vec!["ps", "--bogus"],
    ] {
        code(&f.call(&args), 2);
    }
}

#[test]
fn read_mode_outside_git_uses_current_directory_and_acceptance() {
    let f = Fixture::new();
    let research = f.dir.join("research");
    fs::create_dir(&research).unwrap();
    for (task, command, verified, exit) in [
        ("research-pass", "touch acceptance-ran", true, 0),
        ("research-fail", "false", false, 3),
    ] {
        let out = f
            .command()
            .current_dir(&research)
            .args(["run", "codex", "--task", task, "--brief"])
            .arg(f.brief(task, "FAKE_NO_EDIT", command))
            .args(["--mode", "read", "--json"])
            .output()
            .unwrap();
        code(&out, exit);
        let result = json(&out);
        assert_eq!(result, f.read(task, "result.json"));
        assert_eq!(result["status"], "done");
        assert_eq!(result["verified"], verified);
        assert_eq!(result["files_changed"], serde_json::json!([]));
        assert_eq!(result["out_of_scope"], serde_json::json!([]));
        assert_eq!(result["diffstat"], "");
        assert_eq!(result["branch"], "");
        assert_eq!(result["acceptance"][0]["passed"], verified);
        let meta = f.read(task, "meta.json");
        assert_eq!(meta["base_commit"], "");
        assert_eq!(meta["base_branch"], "");
        for key in ["repo_root", "worktree"] {
            assert_eq!(
                Path::new(meta[key].as_str().unwrap())
                    .canonicalize()
                    .unwrap(),
                research.canonicalize().unwrap()
            );
        }
        assert!(!f.home.join("wt").exists());
        assert!(!research.join(".git").exists());
    }
    assert!(research.join("acceptance-ran").exists());
    for (args, message) in [
        (
            vec!["show", "research-pass", "--diff"],
            "task was run outside a git repository",
        ),
        (
            vec!["accept", "research-pass"],
            "task has no managed worktree or branch",
        ),
        (
            vec!["drop", "research-pass"],
            "task has no managed worktree or branch",
        ),
    ] {
        let out = f.call(&args);
        code(&out, 2);
        assert!(String::from_utf8_lossy(&out.stderr).contains(message));
    }
}

#[test]
fn edit_outside_git_errors_and_agy_reads_outside_git() {
    let f = Fixture::new();
    let brief = f.brief("outside", "FAKE_NO_EDIT", "true");
    let edit = f
        .command()
        .current_dir(&f.dir)
        .args(["run", "codex", "--brief"])
        .arg(&brief)
        .output()
        .unwrap();
    code(&edit, 2);
    assert!(String::from_utf8_lossy(&edit.stderr)
        .contains("current directory must be inside a git repository"));
    assert!(!f.home.exists());
    let user = f.dir.join("user-home");
    fs::create_dir_all(f.dir.join("src/target")).unwrap();
    fs::write(f.dir.join("src/notes.txt"), "").unwrap();
    fs::write(f.dir.join("src/target/skipped.txt"), "").unwrap();
    let agy = f
        .command()
        .current_dir(&f.dir)
        .env("HOME", &user)
        .args(["run", "agy", "--task", "outside", "--brief"])
        .arg(&brief)
        .args(["--mode", "read", "--json"])
        .output()
        .unwrap();
    code(&agy, 0);
    assert_eq!(json(&agy)["status"], "done");
    // Nothing is written into the folder, and no custom agent (agy bills those at 4x).
    assert!(!f.dir.join(".agents").exists());
    assert!(!user.join(".gemini/config/agents/baton-read-worker.md").exists());
    let hooks: Value = serde_json::from_str(
        &fs::read_to_string(user.join(".gemini/config/hooks.json")).unwrap(),
    )
    .unwrap();
    let gate = hooks["baton-gate"]["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(gate.starts_with("[ -z \"$BATON_AGY_TOOLS\" ]") && gate.ends_with("' agy-gate"));
    let args = fs::read_to_string(f.task("outside").join("agy-argv.txt")).unwrap();
    assert!(!args.contains("--agent"));
    assert!(args.contains("--settings\n"));
    // Outside git the Files globs are expanded by a walk that skips target/.
    let root = fs::canonicalize(&f.dir).unwrap();
    let turns = fs::read_to_string(f.task("outside").join("agy-turns.jsonl")).unwrap();
    let content = serde_json::from_str::<Value>(turns.trim()).unwrap()["message"]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(content.contains(&format!(
        "Files in scope:\n- {}\n\n",
        root.join("src/notes.txt").display()
    )));
}

#[test]
fn read_mode_custom_options_and_generated_id() {
    let f = Fixture::new();
    let brief = f.brief("read", "FAKE_NO_EDIT", "true");
    let out = f
        .command()
        .args(["run", "codex", "--brief"])
        .arg(brief)
        .args([
            "--mode",
            "read",
            "--model",
            "custom-model",
            "--effort",
            "xhigh",
            "--json",
        ])
        .output()
        .unwrap();
    code(&out, 0);
    let result = json(&out);
    assert_eq!(result["verified"], true);
    assert_eq!(result["branch"], "");
    let task = result["task"].as_str().unwrap();
    assert_eq!(task.len(), 22);
    assert!(task.starts_with("t-"));
    let args = fs::read_to_string(f.task(task).join("argv-no.txt")).unwrap();
    assert!(args.contains("-s\nread-only\n"));
    assert!(args.contains("model_reasoning_effort=\"xhigh\""));
    assert!(args.contains("-m\ncustom-model\n"));
    // Read mode means local files only.
    assert!(args.contains("-c\nweb_search=\"disabled\"\n"));
    assert!(!args.contains("--ignore-user-config"));
    assert_eq!(
        Path::new(result["worktree"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        f.repo.canonicalize().unwrap()
    );
}

#[test]
fn timeouts_and_malformed_worker_results() {
    let f = Fixture::new();
    let brief = f.brief("timeout", "FAKE_SLEEP", "true");
    let out = f
        .command()
        .args(["run", "codex", "--task", "timeout", "--brief"])
        .arg(brief)
        .args(["--timeout", "1", "--json"])
        .output()
        .unwrap();
    code(&out, 5);
    assert_eq!(json(&out)["status"], "failed");
    assert_eq!(json(&out)["verified"], false);
    assert_eq!(f.read("timeout", "status.json")["phase"], "failed");
    let invalid = f.run("invalid", "FAKE_INVALID", "true");
    code(&invalid, 1);
    assert_eq!(json(&invalid)["notes"], "this is not JSON");
    code(&f.run("auth", "FAKE_AUTH", "true"), 4);
    let failed_event = f.run("failed-event", "FAKE_FAIL_EVENT", "true");
    code(&failed_event, 1);
    assert_eq!(json(&failed_event)["notes"], "worker turn failed");
    code(&f.run("decision", "FAKE_DECISION", "true"), 6);
    let brief = f.brief("accept-timeout", "Make a file", "sleep 30");
    let out = f
        .command()
        .args(["run", "codex", "--task", "accept-timeout", "--brief"])
        .arg(brief)
        .args(["--timeout", "1", "--json"])
        .output()
        .unwrap();
    code(&out, 3);
    assert!(json(&out)["acceptance"][0]["tail"]
        .as_str()
        .unwrap()
        .contains("timed out"));
    // The other scenarios take us beyond the grandchild's two-second delay.
    assert!(
        !f.task("timeout").join("child-survived").exists(),
        "timeout failed to kill the worker process group"
    );
}

#[test]
fn squash_accept_and_fix_round_limit() {
    let f = Fixture::new();
    code(&f.run("squash", "Write the file", "true"), 0);
    let notes = f.dir.join("notes");
    fs::write(&notes, "Fix it").unwrap();
    for _ in 0..2 {
        code(
            &f.command()
                .args(["fix", "squash", "--notes"])
                .arg(&notes)
                .output()
                .unwrap(),
            0,
        );
    }
    code(
        &f.command()
            .args(["fix", "squash", "--notes"])
            .arg(notes)
            .output()
            .unwrap(),
        2,
    );
    code(&f.call(&["accept", "squash", "--squash"]), 0);
    assert!(!f.home.join("wt/squash").exists());
    assert_eq!(
        f.git(&["log", "-1", "--format=%an <%ae>"]),
        "baton <baton@localhost>"
    );
}

#[test]
fn no_worktree_leaves_the_checkout_uncommitted() {
    let f = Fixture::new();
    let original = f.git(&["rev-parse", "HEAD"]);
    let brief = f.brief("direct", "Write a file", "true");
    let out = f
        .command()
        .args(["run", "codex", "--brief"])
        .arg(brief)
        .args(["--no-worktree", "--json"])
        .output()
        .unwrap();
    code(&out, 0);
    assert_eq!(json(&out)["verified"], true);
    assert!(f.repo.join("src/output.txt").exists());
    assert_eq!(f.git(&["rev-parse", "HEAD"]), original);
}

fn run_agy(f: &Fixture, id: &str, goal: &str, acceptance: &str, extra: &[&str]) -> Output {
    f.command()
        .args(["run", "agy", "--task", id, "--brief"])
        .arg(f.brief(id, goal, acceptance))
        .arg("--json")
        .args(extra)
        .output()
        .unwrap()
}

#[test]
fn agy_verified_worker_agent_and_exact_exclusion() {
    let f = Fixture::new();
    fs::create_dir_all(f.repo.join(".agents/plugins")).unwrap();
    fs::write(f.repo.join(".agents/plugins/tracked.md"), "tracked").unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-m", "tracked agents plugin"]);
    let out = run_agy(&f, "agy", "Write a file", "test -f src/output.txt", &[]);
    code(&out, 0);
    let result = json(&out);
    assert_eq!(result["status"], "done");
    assert_eq!(result["verified"], true);
    assert_eq!(
        result["files_changed"],
        serde_json::json!(["src/output.txt"])
    );
    assert_eq!(
        result["tokens"],
        serde_json::json!({"input":100,"cached":40,"output":13})
    );
    assert_eq!(f.read("agy", "status.json")["commands"], 1);
    assert_eq!(f.read("agy", "status.json")["last"], "write_to_file");
    let wt = fs::canonicalize(f.dir.join("agy-wt")).unwrap().join("agy");
    // No custom agent file in the worktree: workers run agy's default agent.
    assert!(!wt.join(".agents/agents").exists());
    let exclude = fs::read_to_string(f.repo.join(".git/info/exclude")).unwrap_or_default();
    assert!(!exclude.contains("baton-worker"));
    fs::write(wt.join(".agents/plugins/tracked.md"), "changed").unwrap();
    let changed = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&wt)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&changed.stdout).contains(".agents/plugins/tracked.md"));
    let task = f.task("agy");
    let args = fs::read_to_string(task.join("agy-argv.txt")).unwrap();
    // Carbon, the chain's first (user 2026-11-24, 2026-12-01), at the highest effort `agy models` lists.
    // Since 2026-12-05 code writing runs Claude Opus 5.5 at its highest listed effort (no cached usage).
    // Since 2026-12-12 every task runs Gemini 4 Neon at xhigh first, then Opus at its highest listed effort.
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        vec![
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--settings",
            r#"{"permissions":{"deny":["command(*)","mcp(*)","read_url(*)","execute_url(*)","download_url(*)"]}}"#,
            "--model",
            // "claude-opus-4-6-thinking",
            // "gemini-3.8-flash",
            // "gemini-4-carbon",
            // "claude-opus-5-5",
            "gemini-4-neon",
            "--effort",
            "xhigh",
            "--mode",
            "accept-edits",
            "--json-schema",
            task.join("schema.json").to_str().unwrap(),
            "--print-timeout",
            "1800s"
        ]
    );
    // assert_eq!(result["model"], "claude-opus-4-6-thinking");
    // assert_eq!(result["effort"], "");
    // assert_eq!(result["model"], "gemini-3.8-flash");
    // assert_eq!(result["model"], "gemini-4-carbon");
    // assert_eq!(result["model"], "claude-opus-5-5");
    assert_eq!(result["model"], "gemini-4-neon");
    assert_eq!(result["effort"], "xhigh");
    assert!(task.join("agy-closed").exists());
    assert_eq!(f.read("agy", "meta.json")["thread_id"], "fake-agy");
    let turns = fs::read_to_string(task.join("agy-turns.jsonl")).unwrap();
    let turn: Value = serde_json::from_str(turns.trim()).unwrap();
    assert_eq!(turn["event"], "user");
    // The first message names the absolute workspace root before the brief.
    let root = wt.to_str().unwrap();
    // assert_eq!(
    //     turn["message"]["content"],
    //     format!(
    //         "Workspace root: {root}\nEvery path in this brief is relative to {root}. Never list, search or read anything outside it.\n\n{}",
    //         fs::read_to_string(task.join("brief.md")).unwrap()
    //     )
    // );
    let plugins = f.dir.join("user-home/.gemini/config/plugins");
    assert_eq!(
        turn["message"]["content"],
        format!(
            "Workspace root: {root}\nEvery path in this brief is relative to {root}. Never list, search or read anything outside it, except a skill's SKILL.md and the files it links to under {}.\nStay inside the files listed in the brief. Never run commands; baton runs the acceptance commands. Call finish with the result object.\n\n{}",
            plugins.display(),
            fs::read_to_string(task.join("brief.md")).unwrap()
        )
    );
    // Restore the tracked file so accept can confirm the generated agent is ignored.
    fs::write(wt.join(".agents/plugins/tracked.md"), "tracked").unwrap();
    code(&f.call(&["accept", "agy"]), 0);
}

// Until 2026-12-05 Carbon led every task (agy_runs_carbon_first_at_its_highest_effort).
// Until 2026-12-12 each task type had its own chain (Opus / Carbon / Hydrogen).
// Since 2026-12-12 every task type runs Neon at xhigh first, then Opus at its highest listed effort.
#[test]
fn agy_runs_each_task_type_on_its_own_chain() {
    let f = Fixture::new();
    for (id, kind, model, effort) in [
        ("implement", "implement", "gemini-4-neon", "xhigh"),
        ("review", "review", "gemini-4-neon", "xhigh"),
        ("research", "research", "gemini-4-neon", "xhigh"),
        ("docs", "docs", "gemini-4-neon", "xhigh"),
    ] {
        let out = f
            .command()
            .env(
                "FAKE_AGY_MODELS",
                "gemini-4-neon-high gemini-4-neon-xhigh gemini-4-neon-medium gemini-4-neon-low gemini-4-carbon-medium gemini-4-carbon-high gemini-4-carbon-low gemini-4-argon-medium gemini-4-argon-high gemini-4-argon-low gemini-4-hydrogen-high gemini-4-hydrogen-xhigh gemini-4-hydrogen-medium gemini-4-hydrogen-low gemini-3.8-flash-high gemini-3.8-flash-medium gemini-3.8-flash-low",
            )
            .args(["run", "agy", "--task", id, "--type", kind, "--brief"])
            .arg(f.brief(id, "Write a file", "true"))
            .arg("--json")
            .output()
            .unwrap();
        code(&out, 0);
        let args = fs::read_to_string(f.task(id).join("agy-argv.txt")).unwrap();
        assert!(args.contains(&format!("--model\n{model}\n--effort\n{effort}\n")), "{id} {args}");
        assert_eq!(json(&out)["model"], model);
        assert_eq!(json(&out)["effort"], effort);
    }
}

#[test]
fn agy_falls_back_to_the_next_listed_model() {
    let f = Fixture::new();
    // Since 2026-12-12: Neon not listed -> Opus at its highest listed effort (high today).
    for (id, extra, model, effort) in [
        ("gone", vec![], "claude-opus-5-5", Some("high")),
        (
            "low",
            vec!["--effort", "low"],
            "claude-opus-5-5",
            Some("low"),
        ),
        (
            "custom",
            vec!["--model", "other-model"],
            "other-model",
            None,
        ),
    ] {
        let out = f
            .command()
            .env(
                "FAKE_AGY_MODELS",
                "claude-opus-5-5-low claude-opus-5-5-medium claude-opus-5-5-high gemini-4-hydrogen-high",
            )
            .args(["run", "agy", "--task", id, "--brief"])
            .arg(f.brief(id, "Write a file", "true"))
            .arg("--json")
            .args(extra)
            .output()
            .unwrap();
        code(&out, 0);
        let args = fs::read_to_string(f.task(id).join("agy-argv.txt")).unwrap();
        assert!(args.contains(&format!("--model\n{model}\n")), "{args}");
        match effort {
            Some(effort) => assert!(args.contains(&format!("--effort\n{effort}\n")), "{args}"),
            None => assert!(!args.contains("--effort"), "{args}"),
        }
        assert_eq!(json(&out)["model"], model);
    }
    // agy refuses --effort for a Claude model, so an explicit one is dropped there.
    // let out = run_agy(&f, "opus", "Write a file", "true", &["--effort", "low"]);
    // let out = run_agy(&f, "opus", "Write a file", "true", &["--model", "claude-opus-4-6-thinking", "--effort", "low"]); // Opus only on request since 2026-11-12
    // code(&out, 0);
    // let args = fs::read_to_string(f.task("opus").join("agy-argv.txt")).unwrap();
    // assert!(args.contains("--model\nclaude-opus-4-6-thinking\n") && !args.contains("--effort"));
    // agy refuses --effort for a model it lists bare, so an explicit one is dropped there.
    let out = run_agy(&f, "bare", "Write a file", "true", &["--model", "gemini-pro-orchestrator", "--effort", "low"]);
    code(&out, 0);
    let args = fs::read_to_string(f.task("bare").join("agy-argv.txt")).unwrap();
    assert!(args.contains("--model\ngemini-pro-orchestrator\n") && !args.contains("--effort"));
    // Pro plan (2026-11-13): tool work runs Hydrogen at its highest effort, xhigh; the caller's
    // --model and --effort win.
    // Since 2026-11-18 tool work runs the chain's first too; since 2026-12-01 Carbon, at high.
    for (id, goal, extra, model, effort) in [
        // ("tool", "Rename the widget", vec![], "gemini-4-hydrogen", "xhigh"),
        // ("tool", "Rename the widget", vec![], "gemini-4-carbon", "high"),
        // ("judge", "Write a file", vec!["--effort", "medium"], "gemini-4-carbon", "medium"),
        // Since 2026-12-05: mechanical work runs Hydrogen at low; code writing Opus.
        // Since 2026-12-12: every task runs Neon at xhigh; --model and --effort still win.
        ("tool", "Rename the widget", vec![], "gemini-4-neon", "xhigh"),
        ("judge", "Write a file", vec!["--effort", "medium"], "gemini-4-neon", "medium"),
        ("pick", "Rename the widget", vec!["--model", "claude-opus-5-5"], "claude-opus-5-5", "high"),
    ] {
        let out = run_agy(&f, id, goal, "true", &extra);
        code(&out, 0);
        let args = fs::read_to_string(f.task(id).join("agy-argv.txt")).unwrap();
        assert!(args.contains(&format!("--model\n{model}\n--effort\n{effort}\n")), "{id} {args}");
    }
    // An Argon bucket used up (Pro, 2026-11-13) no longer gates the chain: Carbon stays first.
    fs::write(
        f.home.join("usage.json"),
        serde_json::json!({"agy":{"windows":[
            {"id":"gemini-argon-wtu-weekly","used":1.0},
            {"id":"gemini-weekly","used":0.1},
            {"id":"gemini-5h","used":0.1},
            {"id":"3p-weekly","used":0.9}
        ]}})
        .to_string(),
    )
    .unwrap();
    let out = run_agy(&f, "spent", "Write a file", "true", &[]);
    code(&out, 0);
    // assert_eq!(json(&out)["model"], "gemini-4-hydrogen");
    // assert_eq!(json(&out)["model"], "gemini-4-carbon");
    // Since 2026-12-12 Neon stays first at xhigh while Gemini quota remains.
    assert_eq!(json(&out)["model"], "gemini-4-neon");
    assert_eq!(json(&out)["effort"], "xhigh");
    // Gemini bucket low (90 % used) still keeps Neon (no 25 % balancing); Gemini spent falls back to Opus high.
    fs::write(
        f.home.join("usage.json"),
        serde_json::json!({"agy":{"windows":[
            {"id":"gemini-weekly","used":0.9},
            {"id":"3p-weekly","used":0.1}
        ]}})
        .to_string(),
    )
    .unwrap();
    let out = run_agy(&f, "gemini-low", "Write a file", "true", &[]);
    code(&out, 0);
    assert_eq!(json(&out)["model"], "gemini-4-neon");
    assert_eq!(json(&out)["effort"], "xhigh");
    fs::write(
        f.home.join("usage.json"),
        serde_json::json!({"agy":{"windows":[
            {"id":"gemini-weekly","used":1.0},
            {"id":"3p-weekly","used":0.1}
        ]}})
        .to_string(),
    )
    .unwrap();
    let out = run_agy(&f, "gemini-spent", "Write a file", "true", &[]);
    code(&out, 0);
    assert_eq!(json(&out)["model"], "claude-opus-5-5");
    assert_eq!(json(&out)["effort"], "high");
}

#[test]
fn agy_denials_and_missing_structured_output() {
    let f = Fixture::new();
    for (id, goal, status, expected_code) in [
        ("denied", "FAKE_DENY", "blocked", 0),
        ("step-denied", "FAKE_STEP_DENY", "blocked", 0),
        ("stderr-denied", "FAKE_STDERR_DENY", "blocked", 0),
        ("missing", "FAKE_NO_STRUCTURED", "failed", 1),
        (
            "missing-error",
            "FAKE_NO_STRUCTURED FAKE_RESULT_ERROR",
            "failed",
            1,
        ),
        ("late-denied", "FAKE_LATE_STDERR_DENY", "blocked", 0),
    ] {
        let out = run_agy(&f, id, goal, "true", &[]);
        code(&out, expected_code);
        assert_eq!(json(&out)["status"], status);
        let notes = json(&out)["notes"].as_str().unwrap().to_string();
        assert!(
            notes.contains("permission check failed")
                || notes.contains("jetski: no output produced")
                || notes == "no structured_output"
        );
        assert_eq!(f.read(id, "meta.json")["rounds"], 0);
    }
}

#[test]
fn codex_and_agy_auto_fix_and_explicit_agy_fix() {
    let f = Fixture::new();
    for agent in ["codex", "agy"] {
        let brief = f.brief(
            agent,
            "Write then correct a file",
            "test -f src/output.txt && test \"$(wc -l < src/output.txt | tr -d ' ')\" = 2",
        );
        let out = f
            .command()
            .args(["run", agent, "--task", agent, "--brief"])
            .arg(brief)
            .arg("--json")
            .output()
            .unwrap();
        code(&out, 0);
        assert_eq!(json(&out)["verified"], true);
        assert_eq!(json(&out)["rounds"], 1);
        let prompt = fs::read_to_string(f.task(agent).join("fix-1.md")).unwrap();
        assert!(prompt.contains("Failing acceptance command:"));
        assert!(prompt.contains("Output tail:"));
        let events = fs::read_to_string(f.task(agent).join("events.jsonl")).unwrap();
        if agent == "agy" {
            assert_eq!(
                events
                    .lines()
                    .filter(|s| s.contains("\"event\":\"init\""))
                    .count(),
                1
            );
            assert_eq!(
                json(&out)["tokens"],
                serde_json::json!({"input":200,"cached":80,"output":26})
            );
            let turns = fs::read_to_string(f.task(agent).join("agy-turns.jsonl")).unwrap();
            assert_eq!(turns.lines().count(), 2);
            assert!(turns.contains("Failing acceptance command"));
        } else {
            assert_eq!(json(&out)["tokens"]["input"], 380738);
            let args = fs::read_to_string(f.task(agent).join("argv-yes.txt")).unwrap();
            assert!(args.starts_with("exec\nresume\nfake-thread-123\n-m\ngpt-6-astra\n"));
        }
    }
    let ledger = fs::read_to_string(f.home.join("ledger.jsonl")).unwrap();
    for line in ledger.lines() {
        assert_eq!(serde_json::from_str::<Value>(line).unwrap()["rounds"], 1);
    }
    let notes = f.dir.join("fix-notes.md");
    fs::write(&notes, "Make the same correction.").unwrap();
    let fixed = f
        .command()
        .args(["fix", "agy", "--notes"])
        .arg(notes)
        .output()
        .unwrap();
    code(&fixed, 0);
    let turns = fs::read_to_string(f.task("agy").join("agy-turns.jsonl")).unwrap();
    assert!(turns.lines().any(|line| line.contains("Current diff:")));
    assert!(turns
        .lines()
        .any(|line| line.contains("Make the same correction.")));
}

#[test]
fn auto_fix_zero_and_multiple_rounds() {
    let f = Fixture::new();
    for agent in ["codex", "agy"] {
        for (fixes, lines, expected) in [("0", "2", 3), ("2", "3", 0)] {
            let id = format!("{agent}-{fixes}");
            let acceptance = format!("test \"$(wc -l < src/output.txt | tr -d ' ')\" = {lines}");
            let brief = f.brief(&id, "Write a file", &acceptance);
            let out = f
                .command()
                .args(["run", agent, "--task", &id, "--brief"])
                .arg(brief)
                .args(["--auto-fix", fixes, "--json"])
                .output()
                .unwrap();
            code(&out, expected);
            assert_eq!(json(&out)["rounds"], fixes.parse::<u32>().unwrap());
        }
    }
}

#[test]
fn detached_wait_and_foreground_results_match() {
    let f = Fixture::new();
    let foreground = f.run("foreground", "Write a file", "test -f src/output.txt");
    code(&foreground, 0);
    let waited = f.call(&["wait", "foreground"]);
    code(&waited, 0);
    assert_eq!(foreground.stdout, waited.stdout);
    let brief = f.brief("detached", "Write a file", "test -f src/output.txt");
    let detached = f
        .command()
        .args(["run", "codex", "--task", "detached", "--brief"])
        .arg(brief)
        .arg("--detach")
        .output()
        .unwrap();
    code(&detached, 0);
    assert_eq!(detached.stdout, b"detached\n");
    assert!(f.task("detached").join("meta.json").exists());
    assert!(f.task("detached").join("status.json").exists());
    let waited = f.call(&["wait", "detached", "--max", "20"]);
    code(&waited, 0);
    assert_eq!(
        String::from_utf8_lossy(&waited.stdout).trim(),
        fs::read_to_string(f.task("detached").join("result.json")).unwrap()
    );
    // Compare the actual result contracts, allowing only per-task identity and duration to differ.
    let mut a = json(&foreground);
    let mut b = json(&waited);
    for key in ["task", "worktree", "branch", "seconds"] {
        a.as_object_mut().unwrap().remove(key);
        b.as_object_mut().unwrap().remove(key);
    }
    assert_eq!(a, b);
}

#[test]
fn wait_max_progress_then_worker_exit_codes() {
    let f = Fixture::new();
    let brief = f.brief("slow", "FAKE_WAIT_SLEEP", "true");
    let detached = f
        .command()
        .args(["run", "codex", "--task", "slow", "--brief"])
        .arg(brief)
        .arg("--detach")
        .output()
        .unwrap();
    code(&detached, 0);
    let waiting = f.call(&["wait", "slow", "--max", "1"]);
    code(&waiting, 7);
    let line = String::from_utf8(waiting.stdout).unwrap();
    assert_eq!(line.lines().count(), 1);
    assert!(line.starts_with("codex · xhigh · "));
    for label in [" files", " cmds", " tok", "tests"] {
        assert!(!line.contains(label), "{line}");
    }
    code(&f.call(&["wait", "slow", "--max", "20"]), 0);
    for (id, goal, acceptance, expected) in [
        ("bad-verification", "Write a file", "false", 3),
        ("bad-worker", "FAKE_INVALID", "true", 1),
        ("quota", "FAKE_AUTH", "true", 4),
        ("decision-wait", "FAKE_DECISION", "true", 6),
    ] {
        let out = f.run(id, goal, acceptance);
        code(&out, expected);
        let waited = f.call(&["wait", id, "--max", "1"]);
        code(&waited, expected);
        assert_eq!(out.stdout, waited.stdout);
    }
}

#[test]
fn worker_environment_allowlist_and_agy_read_tools() {
    let f = Fixture::new();
    code(&f.run("env-codex", "Write a file", "true"), 0);
    fs::create_dir_all(f.repo.join("src")).unwrap();
    fs::write(f.repo.join("src/lib.rs"), "").unwrap();
    let user = f.dir.join("user-home");
    let out = f
        .command()
        .env("HOME", &user)
        .args(["run", "agy", "--task", "env-agy", "--brief"])
        .arg(f.brief("env-agy", "FAKE_NO_EDIT", "true"))
        .args(["--json", "--mode", "read"])
        .output()
        .unwrap();
    code(&out, 0);
    // Read mode names the root as a workspace and lists the brief's files as absolute paths.
    let repo = fs::canonicalize(&f.repo).unwrap();
    let repo = repo.to_str().unwrap();
    let args = fs::read_to_string(f.task("env-agy").join("agy-argv.txt")).unwrap();
    assert!(args.ends_with(&format!("--add-dir\n{repo}\n")));
    let turns = fs::read_to_string(f.task("env-agy").join("agy-turns.jsonl")).unwrap();
    let turn: Value = serde_json::from_str(turns.trim()).unwrap();
    // assert!(turn["message"]["content"]
    //     .as_str()
    //     .unwrap()
    //     .starts_with(&format!("Workspace root: {repo}\nEvery path in this brief is relative to {repo}. Never list, search or read anything outside it.\nFiles in scope:\n- {repo}/src/lib.rs\n\n## Goal\n")));
    // Skill files of the installed agy plugins stay readable (2026-11-13).
    let plugins = user.join(".gemini/config/plugins");
    assert!(turn["message"]["content"]
        .as_str()
        .unwrap()
        .starts_with(&format!("Workspace root: {repo}\nEvery path in this brief is relative to {repo}. Never list, search or read anything outside it, except a skill's SKILL.md and the files it links to under {}.\nRead only: never create or edit files and never run commands. Call finish with the result object.\nFiles in scope:\n- {repo}/src/lib.rs\n\n## Goal\n", plugins.display())));
    for (task, file) in [
        ("env-codex", "environment.txt"),
        ("env-agy", "agy-environment.txt"),
    ] {
        let env = fs::read_to_string(f.task(task).join(file)).unwrap();
        for name in [
            "HOME=",
            "PATH=",
            "CODEX_HOME=",
            "TMPDIR=",
            "USER=baton-test-user",
            "SHELL=/bin/sh",
            "LC_ALL=C",
            "BATON_TASK=",
        ] {
            assert!(env.contains(name), "missing {name}: {env}");
        }
        assert!(!env.contains("should-be-removed"));
        assert_eq!(env.contains("XDG_CONFIG_HOME="), task == "env-agy");
    }
    let env = fs::read_to_string(f.task("env-agy").join("agy-environment.txt")).unwrap();
    assert!(env.contains("BATON_AGY_TOOLS=read_file,view_file,grep_search,finish"));
    // A read run inside git also writes nothing into the live repo.
    assert!(!f.repo.join(".agents").exists());
    let exclude = fs::read_to_string(f.repo.join(".git/info/exclude")).unwrap_or_default();
    assert!(!exclude.contains("baton"));
    assert!(!args.contains("--agent"));
    assert!(!user.join(".gemini/config/agents/baton-read-worker.md").exists());
}

#[test]
fn agy_timeout_terminates_then_kills_the_group() {
    let f = Fixture::new();
    let out = run_agy(
        &f,
        "agy-timeout",
        "FAKE_TIMEOUT",
        "true",
        &["--timeout", "1"],
    );
    code(&out, 5);
    assert_eq!(json(&out)["status"], "failed");
    assert_eq!(json(&out)["verified"], false);
    assert_eq!(f.read("agy-timeout", "status.json")["phase"], "failed");
    let waited = f.call(&["wait", "agy-timeout"]);
    code(&waited, 5);
    assert_eq!(waited.stdout, out.stdout);
    std::thread::sleep(std::time::Duration::from_secs(3));
    assert!(!f.task("agy-timeout").join("child-survived").exists());
}

#[test]
fn detached_setup_failure_is_a_waitable_result() {
    let f = Fixture::new();
    f.git(&["branch", "baton/conflict"]);
    let brief = f.brief("conflict", "Write a file", "true");
    let out = f
        .command()
        .args(["run", "codex", "--task", "conflict", "--brief"])
        .arg(brief)
        .arg("--detach")
        .output()
        .unwrap();
    code(&out, 0);
    assert_eq!(out.stdout, b"conflict\n");
    let waited = f.call(&["wait", "conflict", "--max", "20"]);
    code(&waited, 1);
    assert_eq!(json(&waited)["status"], "failed");
    assert!(json(&waited)["notes"]
        .as_str()
        .unwrap()
        .contains("already exists"));
}

#[test]
fn agy_custom_worktree_location_accept_and_drop_from_other_cwd() {
    let f = Fixture::new();
    for (id, operation) in [("custom-drop", "drop"), ("custom-accept", "accept")] {
        let out = f
            .command()
            .env("BATON_AGY_WT_DIR", "../custom-wt")
            .args(["run", "agy", "--task", id, "--brief"])
            .arg(f.brief(id, "Write a file", "test -f src/output.txt"))
            .arg("--json")
            .output()
            .unwrap();
        code(&out, 0);
        let result = json(&out);
        let worktree = PathBuf::from(result["worktree"].as_str().unwrap());
        assert!(worktree.is_absolute());
        assert_eq!(
            fs::canonicalize(&worktree).unwrap(),
            fs::canonicalize(f.dir.join("custom-wt").join(id)).unwrap()
        );
        assert!(!worktree.join(".agents/agents/baton-worker.md").exists());
        assert!(!f.home.join("wt").join(id).exists());
        let managed = f
            .command()
            .current_dir(&f.dir)
            .args([operation, id])
            .output()
            .unwrap();
        code(&managed, 0);
        assert!(!worktree.exists());
        assert_eq!(f.read(id, "meta.json")["closed"], true);
    }
}

// fn cache_usage(f: &Fixture, codex_used: f64) {
// agy_used: agy goes first whenever eligible (2026-11-22), so reaching Codex needs agy used up.
fn cache_usage(f: &Fixture, codex_used: f64, agy_used: f64) {
    fs::create_dir_all(&f.home).unwrap();
    fs::write(f.home.join("usage.json"), serde_json::json!({
        "codex":{"windows":[{"name":"5h","used":codex_used,"pace":0.4},{"name":"weekly","used":0.0,"pace":0.1}]},
        // "agy":{"windows":[{"id":"gemini-weekly","used":0.0,"pace":0.1}]}
        "agy":{"windows":[{"id":"gemini-weekly","used":agy_used,"pace":0.1}]}
    }).to_string()).unwrap();
}

#[test]
fn route_json_human_output_overrides_and_cached_quotas() {
    let f = Fixture::new();
    // cache_usage(&f, 0.1);
    cache_usage(&f, 0.1, 0.0);
    let brief = f.brief("route", "Build a widget", "true");
    let route = || {
        f.command()
            .args(["route", "--brief"])
            .arg(&brief)
            .args(["--difficulty", "2", "--json"])
            .output()
            .unwrap()
    };
    let out = route();
    code(&out, 0);
    let r = json(&out);
    // assert_eq!(r["choice"]["agent"], "codex");
    // assert_eq!(r["choice"]["model"], "gpt-6-astra");
    // assert_eq!(r["choice"]["effort"], "xhigh");
    // assert_eq!(r["runner_up"]["agent"], "agy");
    // assert_eq!(r["choice"]["cost"], 120_000.0);
    // agy first; opencode has no cached source here, so Codex is the runner-up.
    assert_eq!(r["choice"]["agent"], "agy");
    assert_eq!(r["runner_up"]["agent"], "codex");
    assert_eq!(r["runner_up"]["model"], "gpt-6-astra");
    assert_eq!(r["runner_up"]["effort"], "xhigh");
    assert_eq!(r["runner_up"]["cost"], 120_000.0);
    let out = f
        .command()
        .args(["route", "--brief"])
        .arg(&brief)
        .args(["--type", "mechanical", "--difficulty", "1"])
        .output()
        .unwrap();
    code(&out, 0);
    let human = String::from_utf8(out.stdout).unwrap();
    assert!(human.contains("mechanical D1"));
    assert!(human.contains("pace 0.4") || human.contains("pace 0.1"));
    assert!(human.contains("runner-up:"));
    // cache_usage(&f, 0.96);
    cache_usage(&f, 0.96, 0.0);
    assert_eq!(json(&route())["choice"]["agent"], "agy");
    fs::remove_file(f.home.join("usage.json")).unwrap();
    assert_eq!(json(&route())["choice"]["agent"], "claude");
    assert!(
        !f.home.join("tasks").exists(),
        "routing must not start workers"
    );
    for extra in [
        ["--type", "oops"],
        ["--difficulty", "0"],
        ["--difficulty", "5"],
    ] {
        let out = f
            .command()
            .args(["route", "--brief"])
            .arg(&brief)
            .args(extra)
            .output()
            .unwrap();
        code(&out, 2);
    }
}

#[test]
fn auto_runs_selected_worker_and_preserves_classification_on_fix() {
    // No 3p bucket in the cache, so agy routes to Gemini at its highest listed effort.
    // No Argon bucket in the cache, so agy routes to Hydrogen at its highest listed effort.
    // Since 2026-11-18: to Neon, the next of the chain, at xhigh.
    // Since 2026-12-01 the fake agy lists today's Ultra models, so Carbon at high.
    // for (agent, codex_used, model, effort) in [
    //     ("codex", 0.1, "gpt-6-astra", "xhigh"),
    for (agent, codex_used, agy_used, model, effort) in [
        ("codex", 0.1, 0.999, "gpt-6-astra", "xhigh"),
        // ("agy", 0.96, "gemini-3.8-flash", "high"),
        // ("agy", 0.96, "gemini-4-hydrogen", "xhigh"),
        // ("agy", 0.96, "gemini-4-neon", "xhigh"),
        // ("agy", 0.96, 0.0, "gemini-4-neon", "xhigh"),
        // ("agy", 0.96, 0.0, "gemini-4-carbon", "high"),
        // Since 2026-12-05 a refactor writes code: Opus first, but no 3p bucket is cached, so Neon at high.
        // Since 2026-12-12 every task runs Neon at xhigh first, then Opus at its highest listed effort.
        ("agy", 0.96, 0.0, "gemini-4-neon", "xhigh"),
    ] {
        let f = Fixture::new();
        // cache_usage(&f, codex_used);
        cache_usage(&f, codex_used, agy_used);
        let brief = f.brief("auto", "Build a widget", "test -f src/output.txt");
        let out = f
            .command()
            .args(["run", "auto", "--task", "auto", "--brief"])
            .arg(&brief)
            .args(["--difficulty", "2", "--type", "refactor", "--json"])
            .output()
            .unwrap();
        code(&out, 0);
        assert_eq!(json(&out)["agent"], agent);
        assert_eq!(json(&out)["model"], model);
        assert_eq!(json(&out)["effort"], effort);
        let notes = f.dir.join("fix.md");
        fs::write(&notes, "Append a correction.").unwrap();
        code(
            &f.command()
                .args(["fix", "auto", "--notes"])
                .arg(notes)
                .output()
                .unwrap(),
            0,
        );
        let ledger = fs::read_to_string(f.home.join("ledger.jsonl")).unwrap();
        let rows: Vec<Value> = ledger
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row["type"], "refactor");
            assert_eq!(row["difficulty"], 2);
            assert!(row["timestamp"].is_u64());
        }
        assert_eq!(rows[0]["rounds"], 0);
        assert_eq!(rows[1]["rounds"], 1);
        let card = f.call(&["scorecard", "--since", "1", "--json"]);
        code(&card, 0);
        assert_eq!(json(&card)["rows"][0]["first_pass_verified_rate"], 0.5);
    }
}

#[test]
fn opencode_runs_deepseek_resumes_its_session_and_marks_a_limit() {
    let f = Fixture::new();
    let fake = f.dir.join("fake-opencode");
    fs::write(
        &fake,
        r#"#!/bin/sh
printf '%s\n' "$@" > "$TMPDIR/opencode-argv"
cat > "$TMPDIR/opencode-prompt"
if [ -f "$TMPDIR/opencode-limit" ]; then
  echo '{"type":"error","sessionID":"ses_2","error":{"name":"APIError","data":{"message":"Rate limit exceeded"}}}'
  exit 1
fi
mkdir -p src && echo done >> src/output.txt
echo '{"type":"step_start","sessionID":"ses_1","part":{"type":"step-start"}}'
echo '{"type":"tool_use","sessionID":"ses_1","part":{"tool":"write","state":{"input":{"filePath":"src/output.txt"}}}}'
echo '{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"Wrote it. {\"status\":\"done\",\"notes\":\"wrote src/output.txt\",\"questions\":[]}"}}'
echo '{"type":"step_finish","sessionID":"ses_1","part":{"tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":300,"write":0}}}}'
"#,
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let opencode = |args: &[&str]| {
        f.command()
            .env("BATON_OPENCODE", &fake)
            .env("BATON_OPENCODE_NO_NS", "1")
            .env("BATON_ALLOW_OPENCODE", "1")
            .args(args)
            .output()
            .unwrap()
    };
    let brief = f.brief("oc", "Write one file", "test -f src/output.txt");
    let out = opencode(&["run", "opencode", "--task", "oc", "--json", "--brief", brief.to_str().unwrap()]);
    code(&out, 0);
    let result = json(&out);
    assert_eq!((result["model"].as_str(), result["effort"].as_str()), (Some("deepseek"), Some("max")));
    assert_eq!(result["verified"], true);
    assert_eq!(result["notes"], "wrote src/output.txt");
    assert_eq!(result["tokens"], serde_json::json!({"input": 400, "cached": 300, "output": 25}));
    let argv = fs::read_to_string(f.dir.join("opencode-argv")).unwrap();
    assert!(argv.contains("opencode/deepseek-v4.1-flash-free#max\n"));
    assert!(argv.contains("--archived") && !argv.contains("--session"));
    // The background service would run tools outside the namespace.
    assert!(argv.starts_with("run\n--standalone\n"));
    assert!(fs::read_to_string(f.dir.join("opencode-prompt")).unwrap().contains("ONE JSON object"));
    assert_eq!(f.read("oc", "meta.json")["thread_id"], "ses_1");
    // A fix round resumes the same opencode session.
    let notes = f.dir.join("fix.md");
    fs::write(&notes, "Append a line.").unwrap();
    code(&opencode(&["fix", "oc", "--notes", notes.to_str().unwrap()]), 0);
    assert!(fs::read_to_string(f.dir.join("opencode-argv")).unwrap().contains("--session\nses_1\n"));
    // A rate limit fails with code 4 and marks opencode exhausted, with the time of the mark.
    fs::write(f.dir.join("opencode-limit"), "").unwrap();
    let brief = f.brief("oc-limit", "Write one file", "test -f src/output.txt");
    let out = opencode(&["run", "opencode", "--task", "oc-limit", "--json", "--brief", brief.to_str().unwrap()]);
    code(&out, 4);
    let usage: Value = serde_json::from_slice(&fs::read(f.home.join("usage.json")).unwrap()).unwrap();
    let source = usage["agents"].as_array().unwrap().iter().find(|s| s["agent"] == "opencode").unwrap().clone();
    assert_eq!(source["exhausted"], true);
    assert!(source["fetched_at"].is_u64());
}

#[test]
fn pi_runs_step5_under_keyfob_resumes_its_session_guards_paths_and_marks_a_limit() {
    let f = Fixture::new();
    let fake = f.dir.join("fake-pi");
    fs::write(
        &fake,
        r#"#!/bin/sh
printf '%s\n' "$@" > "$TMPDIR/../pi-argv"
cat > "$TMPDIR/../pi-prompt"
if grep -q LIMIT-ME "$TMPDIR/../pi-prompt"; then
  echo '{"type":"session","id":"t-limit"}'
  echo '{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"402 {\"msg\":\"insufficient balance\"}","usage":{"input":0,"output":0}}}'
  exit 0
fi
echo 'Warning: No models match pattern "nebius/x"' >&2
mkdir -p src && echo done >> src/output.txt
echo '{"type":"session","id":"pi-task"}'
echo '{"type":"tool_execution_start","toolName":"write","args":{"path":"src/output.txt"}}'
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Wrote it. {\"status\":\"done\",\"notes\":\"wrote src/output.txt\",\"questions\":[]}"}],"stopReason":"stop","usage":{"input":100,"output":25,"cacheRead":300,"cacheWrite":0}}}'
echo '{"type":"agent_settled","aborted":false}'
"#,
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let keyfob = f.dir.join("fake-keyfob");
    fs::write(
        &keyfob,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$TMPDIR/../keyfob-argv\"\nwhile [ \"$1\" != -- ]; do shift; done; shift; exec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&keyfob, fs::Permissions::from_mode(0o755)).unwrap();
    let agent = f.dir.join("user-home/.pi/agent");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        agent.join("models.json"),
        r#"{"providers":{"nebius":{"apiKey":"$NEBIUS","models":[]},"relay":{"api":"openai-completions","apiKey":"$RELAY_API_KEY","models":[{"id":"step-5"}]}}}"#,
    )
    .unwrap();
    // The local relay config (outside the repository in real use).
    fs::create_dir_all(&f.home).unwrap();
    fs::write(
        f.home.join("pi.json"),
        r#"{"provider":"relay","model":"relay/step-5","secret":"relay-api-key","cost_cache":"~/.cache/relay-cost.json"}"#,
    )
    .unwrap();
    let pi = |dir: &Path, anywhere: bool, args: &[&str]| {
        let mut c = f.command();
        c.current_dir(dir)
            .env("BATON_PI", &fake)
            .env("BATON_KEYFOB", &keyfob)
            .env("BATON_PI_NO_NS", "1");
        if anywhere {
            c.env("BATON_PI_ANYWHERE", "1");
        }
        c.args(args).output().unwrap()
    };
    let brief = f.brief("pi-task", "Write one file", "test -f src/output.txt");
    let b = brief.to_str().unwrap();
    // qmri/FlowQmap is refused even with the override.
    let flow = f.dir.join("FlowQmap-repo");
    fs::create_dir(&flow).unwrap();
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&flow).status().unwrap().success());
    let out = pi(&flow, true, &["run", "pi", "--task", "pi-flow", "--json", "--brief", b]);
    assert_ne!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("qmri/FlowQmap"));
    // The local deny list is matched the same way; one that cannot be read refuses everything.
    let deny = f.home.join("pi-deny");
    let listed = f.dir.join("Private-Lab-2");
    fs::create_dir(&listed).unwrap();
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&listed).status().unwrap().success());
    fs::write(&deny, "# private work\n\nprivate-lab  # all of it\n").unwrap();
    let out = pi(&listed, true, &["run", "pi", "--task", "pi-listed", "--json", "--brief", b]);
    code(&out, 2);
    let message = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(message.contains("pi refuses") && message.contains("pi-deny"), "{message}");
    fs::remove_file(&deny).unwrap();
    fs::create_dir(&deny).unwrap();
    let out = pi(&f.repo, true, &["run", "pi", "--task", "pi-unread", "--json", "--brief", b]);
    code(&out, 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot read"));
    assert!(!f.home.join("tasks/pi-listed").exists() && !f.home.join("tasks/pi-unread").exists());
    fs::remove_dir(&deny).unwrap();
    // A list that names other repositories leaves this one open for the runs below.
    fs::write(&deny, "private-lab\n").unwrap();
    // Without the local relay config pi is unavailable.
    fs::rename(f.home.join("pi.json"), f.home.join("pi.json.off")).unwrap();
    let out = pi(&f.repo, true, &["run", "pi", "--task", "pi-noconf", "--json", "--brief", b]);
    assert_ne!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("pi is not configured"));
    assert!(!f.home.join("tasks/pi-noconf").exists());
    fs::rename(f.home.join("pi.json.off"), f.home.join("pi.json")).unwrap();
    // The run: step-5 at high, under keyfob, with a session named after the task.
    let out = pi(&f.repo, true, &["run", "pi", "--task", "pi-task", "--json", "--brief", b]);
    code(&out, 0);
    let result = json(&out);
    assert_eq!((result["model"].as_str(), result["effort"].as_str()), (Some("relay/step-5"), Some("max")));
    assert_eq!(result["verified"], true);
    assert_eq!(result["notes"], "wrote src/output.txt");
    assert_eq!(result["tokens"], serde_json::json!({"input": 400, "cached": 300, "output": 25}));
    let task = f.home.join("tasks/pi-task");
    assert!(fs::read_to_string(task.join("keyfob-argv")).unwrap().starts_with(&format!("run\nrelay-api-key\n--\n{}\n--agent-dir\n", fake.display())));
    let argv = fs::read_to_string(task.join("pi-argv")).unwrap();
    for part in ["--model\nrelay/step-5\n", "--thinking\nmax\n", "--mode\njson\n-na\n", "--session-id\npi-task\n"] {
        assert!(argv.contains(part), "{part}: {argv}");
    }
    assert!(argv.contains(&format!("--session-dir\n{}\n", task.join("pi-sessions").display())));
    // pi's config copy keeps only the configured provider.
    let models = fs::read_to_string(task.join("pi-agent/models.json")).unwrap();
    assert!(models.contains("relay") && !models.contains("nebius"));
    assert!(fs::read_to_string(task.join("pi-prompt")).unwrap().contains("ONE JSON object"));
    assert_eq!(f.read("pi-task", "meta.json")["thread_id"], "pi-task");
    // A fix round reopens the same session.
    let notes = f.dir.join("fix.md");
    fs::write(&notes, "Append a line.").unwrap();
    code(&pi(&f.repo, true, &["fix", "pi-task", "--notes", notes.to_str().unwrap()]), 0);
    assert!(fs::read_to_string(task.join("pi-argv")).unwrap().contains("--session-id\npi-task\n"));
    // An insufficient balance fails with code 4 and marks pi exhausted.
    let brief = f.brief("pi-limit", "Write one file LIMIT-ME", "test -f src/output.txt");
    let out = pi(&f.repo, true, &["run", "pi", "--task", "pi-limit", "--json", "--brief", brief.to_str().unwrap()]);
    code(&out, 4);
    let usage: Value = serde_json::from_slice(&fs::read(f.home.join("usage.json")).unwrap()).unwrap();
    let source = usage["agents"].as_array().unwrap().iter().find(|s| s["agent"] == "pi").unwrap().clone();
    assert_eq!(source["exhausted"], true);
}

#[test]
fn risky_no_acceptance_and_d4_auto_return_to_lead_without_task_state() {
    let f = Fixture::new();
    for (id, goal, command) in [("risk", "Read secrets", "true"), ("none", "Build it", "")] {
        let brief = f.brief(id, goal, command);
        let out = f
            .command()
            .args(["route", "--brief"])
            .arg(&brief)
            .arg("--json")
            .output()
            .unwrap();
        code(&out, 0);
        assert_eq!(json(&out)["choice"]["agent"], "claude");
        let out = f
            .command()
            .args(["run", "auto", "--brief"])
            .arg(&brief)
            .arg("--json")
            .output()
            .unwrap();
        code(&out, 6);
        assert_eq!(json(&out)["status"], "needs_decision");
        assert_eq!(json(&out)["agent"], "claude");
        assert!(!f.home.exists());
    }
    let brief = f.brief("d4", "Build it", "true");
    let out = f
        .command()
        .args(["run", "auto", "--brief"])
        .arg(brief)
        .args(["--difficulty", "4", "--json"])
        .output()
        .unwrap();
    code(&out, 6);
    assert!(!f.home.exists());
}

#[test]
fn scorecard_reads_fixture_empty_and_legacy_ledgers() {
    let f = Fixture::new();
    let out = f.call(&["scorecard", "--json"]);
    code(&out, 0);
    assert_eq!(json(&out), serde_json::json!({"rows":[],"total_tokens":{}}));
    fs::create_dir_all(&f.home).unwrap();
    fs::write(
        f.home.join("ledger.jsonl"),
        include_str!("fixtures/ledger/scorecard.jsonl"),
    )
    .unwrap();
    let out = f.call(&["scorecard", "--json"]);
    code(&out, 0);
    let card = json(&out);
    assert_eq!(card["total_tokens"]["codex"], 1490);
    assert_eq!(card["total_tokens"]["agy"], 60);
    let implement = card["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["type"] == "implement")
        .unwrap();
    assert_eq!(implement["runs"], 3);
    assert_eq!(implement["median_tokens"], 360.0);
    let out = f.call(&["scorecard", "--since", "1", "--json"]);
    code(&out, 0);
    assert_eq!(json(&out)["rows"], serde_json::json!([]));
    code(&f.call(&["scorecard", "--since", "-1"]), 2);
    let out = f.call(&["scorecard"]);
    code(&out, 0);
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("codex: 1490 total tokens"));
}

#[test]
fn review_has_separate_artifacts_and_classified_ledger_entry() {
    let f = Fixture::new();
    code(&f.run("source", "Build it", "true"), 0);
    let out = f.call(&["review", "source", "--by", "codex"]);
    code(&out, 0);
    let reviewed = json(&out);
    assert_eq!(reviewed["verified"], true);
    // Reviews run the strongest model and effort, whatever the task's difficulty.
    assert_eq!(reviewed["model"], "gpt-6-astra");
    assert_eq!(reviewed["effort"], "xhigh");
    let review_task = reviewed["task"].as_str().unwrap();
    assert_ne!(review_task, "source");
    assert!(fs::read_to_string(f.task(review_task).join("argv-no.txt"))
        .unwrap()
        .contains("read-only"));
    assert!(
        fs::read_to_string(f.task(review_task).join("review-prompt.md"))
            .unwrap()
            .contains("+hello")
    );
    assert_eq!(f.read("source", "result.json")["verified"], true);
    let entries = fs::read_to_string(f.home.join("ledger.jsonl")).unwrap();
    let entry: Value = serde_json::from_str(entries.lines().last().unwrap()).unwrap();
    assert_eq!(entry["type"], "review");
    assert_eq!(entry["difficulty"], 2); // src/** alone is an ordinary scope
    assert_eq!(entry["rounds"], 0);
}

#[test]
fn fix_and_review_json_print_only_the_result_line() {
    let f = Fixture::new();
    code(&f.run("source", "Build it", "true"), 0);
    let notes = f.dir.join("notes.md");
    fs::write(&notes, "Append the correction.").unwrap();
    for before in [false, true] {
        let mut command = f.command();
        command.args(["fix", "source"]);
        if before {
            command.arg("--json");
        }
        command.arg("--notes").arg(&notes);
        if !before {
            command.arg("--json");
        }
        let out = command.output().unwrap();
        code(&out, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
        assert_eq!(json(&out), f.read("source", "result.json"));
    }
    for flags in [["--by", "codex", "--json"], ["--json", "--by", "codex"]] {
        let out = f
            .command()
            .args(["review", "source"])
            .args(flags)
            .output()
            .unwrap();
        code(&out, 0);
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
        let result = json(&out);
        assert_eq!(result["verified"], true);
        assert_eq!(
            result,
            f.read(result["task"].as_str().unwrap(), "result.json")
        );
    }
}

#[test]
fn wait_progress_omits_zero_counts_and_keeps_nonzero_counts() {
    let f = Fixture::new();
    code(&f.run("progress", "Build it", "true"), 0);
    let mut status = f.read("progress", "status.json");
    status["phase"] = "working".into();
    // A running task has no exit code, and its lock names a live baton process.
    fs::remove_file(f.task("progress").join("exit.json")).unwrap();
    let mut running = Command::new("sh")
        .args(["-c", "read line # baton"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    fs::write(
        f.task("progress").join("active.lock"),
        format!("{}\n", running.id()),
    )
    .unwrap();
    for (files, commands, tokens, tests, expected) in [
        (0, 0, 0, "", "codex · xhigh · "),
        (0, 4, 0, "0", "codex · xhigh · 4 cmds · "),
        (2, 0, 42, "0/0", "codex · xhigh · 2 files · 42 tok · "),
        (
            2,
            4,
            1234,
            "1/2",
            "codex · xhigh · 2 files · 4 cmds · tests 1/2 · 1k tok · ",
        ),
        (0, 0, 0, "0/2", "codex · xhigh · tests 0/2 · "),
    ] {
        status["files"] = files.into();
        status["commands"] = commands.into();
        status["tokens"]["input"] = tokens.into();
        status["tokens"]["output"] = 0.into();
        status["tests"] = tests.into();
        fs::write(
            f.task("progress").join("status.json"),
            serde_json::to_vec(&status).unwrap(),
        )
        .unwrap();
        let out = f.call(&["wait", "progress", "--max", "0"]);
        code(&out, 7);
        let line = String::from_utf8(out.stdout).unwrap();
        assert_eq!(line.lines().count(), 1);
        let elapsed = line
            .strip_prefix(expected)
            .unwrap_or_else(|| panic!("{line:?} should start with {expected:?}"));
        assert!(elapsed.trim().ends_with('s') && elapsed.contains('m'));
        assert!(!elapsed.contains('·'), "unexpected counts in {line}");
    }
    drop(running.stdin.take());
    running.wait().unwrap();
}

#[test]
fn commit_subjects_use_title_or_first_sentence_on_run_and_accept() {
    for title in ["", "## Title\n**Improve** the `widget`\n"] {
        let f = Fixture::new();
        let brief = f.brief(
            "subject",
            "**Build** a [widget](src/widget.rs).\nAdd checks too.",
            "true",
        );
        let text = fs::read_to_string(&brief).unwrap();
        fs::write(&brief, format!("{title}{text}")).unwrap();
        let out = f
            .command()
            .args(["run", "codex", "--task", "subject", "--brief"])
            .arg(&brief)
            .arg("--json")
            .output()
            .unwrap();
        code(&out, 0);
        let expected = if title.is_empty() {
            "baton subject: Build a widget."
        } else {
            "baton subject: Improve the widget"
        };
        assert_eq!(
            f.git(&["log", "-1", "--format=%s", "baton/subject"]),
            expected
        );
        code(&f.call(&["accept", "subject", "--squash"]), 0);
        assert_eq!(f.git(&["log", "-1", "--format=%s"]), expected);
    }
}

#[test]
fn quota_and_auth_failures_are_terminal_and_disable_routing() {
    for (agent, marker, message) in [
        (
            "codex",
            "FAKE_QUOTA",
            "You have reached your usage limit. Try later.",
        ),
        ("codex", "FAKE_RATE_LIMIT", "rate limit reached"),
        (
            "codex",
            "FAKE_AUTH",
            "codex login expired or missing; run `codex logout`, then `codex login` (authentication required)",
        ),
        (
            "codex",
            "FAKE_LOGIN",
            "codex login expired or missing; run `codex logout`, then `codex login` (Your access token could not be refreshed. Please log out and sign in again.)",
        ),
        (
            "agy",
            "FAKE_QUOTA_LINE",
            "AGY_ERROR: RESOURCE_EXHAUSTED: exhausted",
        ),
        (
            "agy",
            "FAKE_QUOTA_EVENT",
            "Individual quota reached Try later.",
        ),
        ("agy", "FAKE_CREDITS", "credits balance is too low"),
        ("agy", "FAKE_NOT_LOGGED_IN", "not logged in"),
        ("agy", "FAKE_AUTH", "authentication required"),
    ] {
        let f = Fixture::new();
        fs::create_dir_all(&f.home).unwrap();
        fs::write(
            f.home.join("usage.json"),
            serde_json::to_vec(&serde_json::json!({
                "fetched_at": 0,
                "agents": [
                    {"agent":"codex","windows":[{"window":"5h","used":0.1,"pace":1.0}]},
                    {"agent":"agy","windows":[{"window":"gemini-weekly","used":0.1,"pace":1.0}]}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let brief = f.brief("exhausted", marker, "false");
        let out = f
            .command()
            .args(["run", agent, "--task", "exhausted", "--brief"])
            .arg(&brief)
            .args(["--json", "--auto-fix", "3"])
            .output()
            .unwrap();
        code(&out, 4);
        let result = json(&out);
        assert_eq!(result["status"], "failed", "{agent} {marker}");
        assert_eq!(result["notes"], message, "{agent} {marker}");
        assert_eq!(result["rounds"], 0);
        assert_eq!(result["acceptance"], serde_json::json!([]));
        assert_eq!(f.read("exhausted", "status.json")["phase"], "failed");
        let cache: Value =
            serde_json::from_slice(&fs::read(f.home.join("usage.json")).unwrap()).unwrap();
        let source = cache["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["agent"] == agent)
            .unwrap();
        assert_eq!(source["error"], message);
        assert_eq!(source["exhausted"], true);
        let route = f
            .command()
            .args(["route", "--brief"])
            .arg(&brief)
            .args(["--difficulty", "2", "--json"])
            .output()
            .unwrap();
        code(&route, 0);
        let route = json(&route);
        assert_ne!(route["choice"]["agent"], agent);
        assert!(route["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["agent"] == agent)
            .all(|c| c["skipped"].is_string()));
    }
}

#[test]
fn codex_rollout_updates_status_before_completion_and_final_usage_wins() {
    let f = Fixture::new();
    let brief = f.brief("live", "FAKE_LIVE", "test -f src/output.txt");
    let mut child = f
        .command()
        .args(["run", "codex", "--task", "live", "--brief"])
        .arg(brief)
        .args(["--json"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    loop {
        let status = fs::read(f.task("live").join("status.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        if let Some(status) = status {
            if status["tokens"]["input"] == 12000 {
                assert_eq!(status["tokens"]["cached"], 8000);
                assert_eq!(status["tokens"]["output"], 150);
                assert_eq!(status["quota"], "5h 34% · wk 7%");
                assert_eq!(status["phase"], "working");
                assert!(child.try_wait().unwrap().is_none());
                break;
            }
        }
        if start.elapsed().as_secs() > 10 {
            let _ = child.kill();
            panic!("live rollout usage never appeared");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // A partial append must survive a poll; unrelated events must not affect usage.
    use std::io::Write;
    let rollout = fs::read_to_string(f.task("live").join("rollout-path")).unwrap();
    let mut rollout = fs::OpenOptions::new().append(true).open(rollout).unwrap();
    writeln!(rollout, r#"{{"type":"other","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":1}}}}}}}}"#).unwrap();
    write!(rollout, r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":24000,"cached_input_tokens":16000,"output_tokens":300}}}}"#).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2200));
    assert_eq!(f.read("live", "status.json")["tokens"]["input"], 12000);
    rollout.write_all(b"}}\n").unwrap();
    let start = std::time::Instant::now();
    while f.read("live", "status.json")["tokens"]["input"] != 24000 {
        assert!(
            start.elapsed().as_secs() < 5,
            "appended usage never appeared"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    fs::write(f.task("live").join("release-worker"), "").unwrap();
    let out = child.wait_with_output().unwrap();
    code(&out, 0);
    assert_eq!(
        json(&out)["tokens"],
        serde_json::json!({"input":190369,"cached":156288,"output":5927})
    );
    assert_eq!(f.read("live", "status.json")["quota"], "5h 34% · wk 7%");
}

#[test]
fn agy_gate_and_silent_guards() {
    use std::io::Write;
    let f = Fixture::new();
    let call = |args: &[&str], tools: Option<&str>| {
        let mut cmd = f.command();
        cmd.args(args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
        if let Some(tools) = tools {
            cmd.env("BATON_AGY_TOOLS", tools);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"toolCall":{"name":"run_command","args":{"CommandLine":"ls"}},"workspacePaths":["/tmp"]}"#)
            .unwrap();
        let out = child.wait_with_output().unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["decision"].clone()
    };
    // A Claude guard that allows prints nothing; that is an allow, not a failed hook.
    let silent = ["hook-adapt", "--from", "agy", "--event", "PreToolUse", "--", "/bin/sh", "-c", "cat >/dev/null"];
    assert_eq!(call(&silent, None), "allow");
    assert_eq!(call(&["agy-gate"], None), "allow");
    assert_eq!(call(&["agy-gate"], Some("read_file,finish")), "deny");
    assert_eq!(call(&["agy-gate"], Some("run_command,finish")), "allow");
}

fn write_fake_claude(dir: &Path) -> PathBuf {
    let fake = dir.join("fake-claude");
    fs::write(
        &fake,
        r#"#!/bin/sh
taskdir="$TMPDIR/claude-trace-$BATON_TASK"
mkdir -p "$taskdir"
printf '%s\n' "$@" > "$taskdir/argv"
env > "$taskdir/env"
cat > "$taskdir/prompt"
if grep -q FAKE_CLAUDE_LIMIT "$taskdir/prompt"; then
  echo '{"type":"system","subtype":"init","session_id":"cc-sess-limit","model":"opus"}'
  echo '{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"cc-sess-limit","result":"You'\''ve hit your limit · resets 5pm (UTC)"}'
  exit 1
fi
if grep -q FAKE_CLAUDE_OPUS "$taskdir/prompt"; then
  echo '{"type":"result","subtype":"success","is_error":true,"session_id":"cc-sess-opus","result":"You'\''ve hit your Opus limit · resets Dec 27, 7pm (UTC)"}'
  exit 1
fi
if grep -q FAKE_CLAUDE_FABLE "$taskdir/prompt"; then
  echo '{"type":"result","subtype":"success","is_error":true,"session_id":"cc-sess-fable","result":"You'\''ve hit your Fable limit · resets Dec 27, 7pm (UTC)"}'
  exit 1
fi
if grep -q FAKE_CLAUDE_READ "$taskdir/prompt" || grep -qx 'dontAsk' "$taskdir/argv"; then
  echo '{"type":"system","subtype":"init","session_id":"cc-sess-read","model":"opus"}'
  echo '{"type":"assistant","session_id":"cc-sess-read","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"README"}}],"usage":{"input_tokens":50,"cache_creation_input_tokens":10,"cache_read_input_tokens":100,"output_tokens":15}}}'
  echo '{"type":"result","subtype":"success","is_error":false,"session_id":"cc-sess-read","num_turns":1,"total_cost_usd":0.01,"result":"Read complete. {\"status\":\"done\",\"notes\":\"README says initial\",\"questions\":[]}","usage":{"input_tokens":50,"cache_creation_input_tokens":10,"cache_read_input_tokens":100,"output_tokens":20}}'
  exit 0
fi
mkdir -p src
echo "claude-line" >> src/output.txt
echo '{"type":"system","subtype":"init","session_id":"cc-sess-edit","model":"opus"}'
echo '{"type":"assistant","session_id":"cc-sess-edit","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Write","input":{"file_path":"src/output.txt"}}],"usage":{"input_tokens":100,"cache_creation_input_tokens":50,"cache_read_input_tokens":200,"output_tokens":30}}}'
echo '{"type":"result","subtype":"success","is_error":false,"session_id":"cc-sess-edit","num_turns":1,"total_cost_usd":0.02,"result":"Done. {\"status\":\"done\",\"notes\":\"wrote src/output.txt\",\"questions\":[]}","usage":{"input_tokens":120,"cache_creation_input_tokens":80,"cache_read_input_tokens":300,"output_tokens":45}}'
"#,
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    fake
}

#[test]
fn claude_worker_edit_read_fix_depth_and_quota() {
    let f = Fixture::new();
    let fake = write_fake_claude(&f.dir);
    let claude = |args: &[&str]| {
        f.command()
            .env("BATON_CLAUDE", &fake)
            .env("CLAUDECODE", "1")
            .env("CLAUDE_CODE_ENTRYPOINT", "cli")
            .args(args)
            .output()
            .unwrap()
    };

    // 1. Edit mode: isolated worktree, stream-json parsing, env scrubbing (CLAUDECODE removed, BATON_WORKER=claude, BATON_DEPTH=1).
    let brief = f.brief("cc-edit", "Write one file", "test -f src/output.txt");
    let out = claude(&["run", "claude", "--task", "cc-edit", "--brief", brief.to_str().unwrap(), "--json"]);
    code(&out, 0);
    let r = json(&out);
    assert_eq!(r["agent"], "claude");
    assert_eq!(r["model"], "opus");
    assert_eq!(r["effort"], "xhigh");
    assert_eq!(r["verified"], true);
    assert_eq!(r["notes"], "wrote src/output.txt");
    assert_eq!(r["tokens"], serde_json::json!({"input": 500, "cached": 300, "output": 45}));
    let trace = f.dir.join("claude-trace-cc-edit");
    let argv = fs::read_to_string(trace.join("argv")).unwrap();
    for part in [
        "-p\n",
        "--output-format\nstream-json\n",
        "--verbose\n",
        "--no-session-persistence\n",
        "--model\nopus\n",
        "--effort\nxhigh\n",
        "--permission-mode\nbypassPermissions\n",
    ] {
        assert!(argv.contains(part), "missing {part}: {argv}");
    }
    let env = fs::read_to_string(trace.join("env")).unwrap();
    assert!(env.contains("BATON_WORKER=claude\n"), "{env}");
    assert!(env.contains("BATON_DEPTH=1\n"), "{env}");
    assert!(!env.contains("CLAUDECODE="), "CLAUDECODE leaked: {env}");
    assert!(!env.contains("CLAUDE_CODE_ENTRYPOINT="), "{env}");
    assert!(!env.contains("should-be-removed"), "{env}");
    assert_eq!(f.read("cc-edit", "meta.json")["thread_id"], "cc-sess-edit");

    // 2. Explicit `baton fix` starts a fresh turn with brief + fix notes + diff.
    let notes = f.dir.join("cc-fix.md");
    fs::write(&notes, "Append another line.").unwrap();
    code(&claude(&["fix", "cc-edit", "--notes", notes.to_str().unwrap(), "--json"]), 0);
    let fix_prompt = fs::read_to_string(trace.join("prompt")).unwrap();
    assert!(fix_prompt.contains("Fix notes:\nAppend another line."));
    assert!(fix_prompt.contains("Current diff:"));
    code(&f.call(&["accept", "cc-edit"]), 0);
    assert_eq!(
        fs::read_to_string(f.repo.join("src/output.txt")).unwrap(),
        "claude-line\nclaude-line\n"
    );

    // 3. Read mode: strictly read-only tools and dontAsk permissions, and pre-existing dirty
    // files in the live git repo must NEVER be reported as out_of_scope or trigger auto-fix.
    fs::write(f.repo.join("unrelated_dirty.txt"), "dirty-before-read\n").unwrap();
    let read_brief = f.brief("cc-read", "FAKE_CLAUDE_READ", "true");
    let out = claude(&[
        "run", "claude", "--task", "cc-read", "--mode", "read",
        "--brief", read_brief.to_str().unwrap(), "--json",
    ]);
    code(&out, 0);
    let read_res = json(&out);
    assert_eq!(read_res["notes"], "README says initial");
    assert_eq!(read_res["verified"], true);
    assert_eq!(read_res["files_changed"], serde_json::json!([]));
    assert_eq!(read_res["out_of_scope"], serde_json::json!([]));
    assert_eq!(read_res["rounds"], 0);
    assert!(!f.task("cc-read").join("fix-1.md").exists());
    let read_meta = f.read("cc-read", "meta.json");
    assert_eq!(read_meta["auto_fix"], 0);
    let _ = fs::remove_file(f.repo.join("unrelated_dirty.txt"));
    let read_argv = fs::read_to_string(f.dir.join("claude-trace-cc-read/argv")).unwrap();
    for part in [
        "--tools\nRead,Grep,Glob\n",
        "--allowedTools\nRead,Grep,Glob\n",
        "--disallowedTools\nEdit,Write,MultiEdit,NotebookEdit,Bash,WebFetch,WebSearch\n",
        "--permission-mode\ndontAsk\n",
        "--add-dir\n",
    ] {
        assert!(read_argv.contains(part), "missing {part}: {read_argv}");
    }
    assert!(!read_argv.contains("bypassPermissions"));

    // 4. Anti-recursion guard: BATON_DEPTH >= 2 is rejected before creating task state.
    let out = f
        .command()
        .env("BATON_CLAUDE", &fake)
        .env("BATON_DEPTH", "2")
        .args(["run", "claude", "--task", "cc-nested", "--brief", brief.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    code(&out, 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("BATON_DEPTH"));
    assert!(!f.task("cc-nested").exists());

    // 5. Pre-flight quota refusal when cached Claude 7d bucket is exhausted (future reset).
    fs::create_dir_all(&f.home).unwrap();
    fs::write(
        f.home.join("usage.json"),
        serde_json::json!({
            "fetched_at": 1,
            "agents": [
                {"agent": "claude", "windows": [
                    {"agent": "claude", "window": "5h", "used": 0.0, "resets_at": 4_000_000_000_u64, "window_secs": 18000, "pace": 0.0},
                    {"agent": "claude", "window": "7d", "used": 1.0, "resets_at": 4_000_000_000_u64, "window_secs": 604800, "pace": 1.1}
                ]}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let out = claude(&["run", "claude", "--task", "cc-preflight", "--mode", "read", "--brief", read_brief.to_str().unwrap(), "--json"]);
    code(&out, 4);
    assert!(json(&out)["notes"].as_str().unwrap().contains("claude 7d bucket exhausted"));
    assert!(!f.dir.join("claude-trace-cc-preflight").exists());

    // 6. Runtime rate-limit failure returns exit 4 and marks claude exhausted in usage.json.
    fs::write(
        f.home.join("usage.json"),
        serde_json::json!({
            "fetched_at": 1,
            "agents": [
                {"agent": "claude", "windows": [
                    {"agent": "claude", "window": "5h", "used": 0.1, "resets_at": 4_000_000_000_u64, "window_secs": 18000, "pace": 0.2},
                    {"agent": "claude", "window": "7d", "used": 0.1, "resets_at": 4_000_000_000_u64, "window_secs": 604800, "pace": 0.2}
                ]}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let lim_brief = f.brief("cc-limit", "FAKE_CLAUDE_LIMIT", "true");
    let out = claude(&["run", "claude", "--task", "cc-limit", "--mode", "read", "--brief", lim_brief.to_str().unwrap(), "--json"]);
    code(&out, 4);
    let cache: Value = serde_json::from_slice(&fs::read(f.home.join("usage.json")).unwrap()).unwrap();
    let cc = cache["agents"].as_array().unwrap().iter().find(|s| s["agent"] == "claude").unwrap();
    assert_eq!(cc["exhausted"], true);
}

#[test]
fn a_limit_on_one_claude_model_leaves_the_others_and_a_mark_stays_with_its_account() {
    let f = Fixture::new();
    let fake = write_fake_claude(&f.dir);
    let run = |account: &str, task: &str, model: &str, goal: &str| {
        let brief = f.brief(task, goal, "true");
        f.command()
            .env("BATON_CLAUDE", &fake)
            .env("CLAUDE_CONFIG_DIR", f.dir.join(account))
            .args(["run", "claude", "--task", task, "--mode", "read", "--model", model, "--json", "--brief"])
            .arg(brief)
            .output()
            .unwrap()
    };
    // The Fable limit fails that run only.
    let out = run("one", "fable", "fable", "FAKE_CLAUDE_FABLE");
    code(&out, 4);
    assert!(json(&out)["notes"].as_str().unwrap().contains("Fable limit"));
    code(&run("one", "opus", "opus", "Read it"), 0);
    // The account's own limit stops every model, on that account only.
    code(&run("one", "limit", "opus", "FAKE_CLAUDE_LIMIT"), 4);
    code(&run("one", "after", "fable", "Read it"), 4);
    assert!(!f.dir.join("claude-trace-after").exists());
    code(&run("two", "other", "opus", "Read it"), 0);
    code(&run("two", "limit-two", "opus", "FAKE_CLAUDE_LIMIT"), 4);
    code(&run("two", "after-two", "opus", "Read it"), 4);
    // Routing always starts Opus, so its limit stops the account like a limit on every model.
    code(&run("three", "limit-opus", "opus", "FAKE_CLAUDE_OPUS"), 4);
    code(&run("three", "after-opus", "opus", "Read it"), 4);
    assert!(!f.dir.join("claude-trace-after-opus").exists());
}

#[test]
fn bidirectional_route_auto_and_review_across_callers() {
    let f = Fixture::new();
    let fake_claude = write_fake_claude(&f.dir);
    fs::create_dir_all(&f.home).unwrap();
    let write_cache = |cc_7d_used: f64| {
        fs::write(
            f.home.join("usage.json"),
            serde_json::json!({
                "fetched_at": 1,
                "agents": [
                    {"agent": "agy", "windows": [
                        {"agent": "agy", "window": "gemini-5h", "used": 0.1, "resets_at": 4_000_000_000_u64, "window_secs": 18000, "pace": 0.2},
                        {"agent": "agy", "window": "gemini-weekly", "used": 0.1, "resets_at": 4_000_000_000_u64, "window_secs": 604800, "pace": 0.2}
                    ]},
                    {"agent": "claude", "windows": [
                        {"agent": "claude", "window": "5h", "used": 0.1, "resets_at": 4_000_000_000_u64, "window_secs": 18000, "pace": 0.2},
                        {"agent": "claude", "window": "7d", "used": cc_7d_used, "resets_at": 4_000_000_000_u64, "window_secs": 604800, "pace": 0.2}
                    ]},
                    {"agent": "codex", "windows": [
                        {"agent": "codex", "window": "5h", "used": 0.1, "resets_at": 4_000_000_000_u64, "window_secs": 18000, "pace": 0.2},
                        {"agent": "codex", "window": "weekly", "used": 0.1, "resets_at": 4_000_000_000_u64, "window_secs": 604800, "pace": 0.2}
                    ]}
                ]
            })
            .to_string(),
        )
        .unwrap();
    };
    write_cache(0.2);

    let brief = f.brief("bidir", "Write one file", "test -f src/output.txt");

    // agy caller (via env detection AND via --caller agy): routes to claude, never agy.
    let out = f
        .command()
        .env("ANTIGRAVITY_AGENT", "1")
        .args(["route", "--brief", brief.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    code(&out, 0);
    let r = json(&out);
    assert_eq!(r["choice"]["agent"], "claude");
    assert_eq!(r["runner_up"]["agent"], "codex");

    // `baton run auto --caller agy` actually dispatches claude worker!
    let out = f
        .command()
        .env("BATON_CLAUDE", &fake_claude)
        .args([
            "run", "auto", "--caller", "agy", "--task", "auto-cc",
            "--brief", brief.to_str().unwrap(), "--json",
        ])
        .output()
        .unwrap();
    code(&out, 0);
    assert_eq!(json(&out)["agent"], "claude");
    assert_eq!(json(&out)["verified"], true);

    // Risky brief with caller=agy returns agy as lead (exit 6), never spawns claude.
    let risky = f.brief("bidir-risk", "Read secrets", "true");
    let out = f
        .command()
        .env("BATON_CLAUDE", &fake_claude)
        .args(["run", "auto", "--caller", "agy", "--brief", risky.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    code(&out, 6);
    assert_eq!(json(&out)["agent"], "agy");

    // When CC 7d is exhausted, agy caller skips claude with clear reason and falls through to codex.
    write_cache(1.0);
    let out = f
        .command()
        .args(["route", "--caller", "agy", "--brief", brief.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    code(&out, 0);
    let r = json(&out);
    assert_eq!(r["choice"]["agent"], "codex");
    let cc = r["candidates"].as_array().unwrap().iter().find(|c| c["agent"] == "claude").unwrap();
    assert_eq!(cc["skipped"], "claude 7d bucket exhausted (0%)");

    // Codex caller routes to agy first (never codex).
    write_cache(0.2);
    let out = f
        .command()
        .args(["route", "--caller", "codex", "--brief", brief.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    code(&out, 0);
    assert_eq!(json(&out)["choice"]["agent"], "agy");
    assert_eq!(json(&out)["runner_up"]["agent"], "claude");

    // `baton review` with explicit `--by claude`, and default `--by` from agy on codex vs claude tasks.
    code(&f.run("cx-src", "Write one file", "true"), 0);
    let rev_cc = f
        .command()
        .env("BATON_CLAUDE", &fake_claude)
        .args(["review", "cx-src", "--by", "claude"])
        .output()
        .unwrap();
    code(&rev_cc, 0);
    assert_eq!(json(&rev_cc)["agent"], "claude");
    assert_eq!(json(&rev_cc)["model"], "opus");

    // Default `--by` when called from agy on a codex task picks claude!
    let rev_default = f
        .command()
        .env("BATON_CLAUDE", &fake_claude)
        .args(["review", "cx-src", "--caller", "agy"])
        .output()
        .unwrap();
    code(&rev_default, 0);
    assert_eq!(json(&rev_default)["agent"], "claude");

    // Default `--by` when called from agy on a claude task (`auto-cc`) picks codex!
    let rev_other = f
        .command()
        .env("BATON_CLAUDE", &fake_claude)
        .args(["review", "auto-cc", "--caller", "agy"])
        .output()
        .unwrap();
    code(&rev_other, 0);
    assert_eq!(json(&rev_other)["agent"], "codex");
}

#[test]
fn closed_stdout_does_not_panic() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_baton"))
        .arg("--help")
        .stdout(writer)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stderr.is_empty());
}
