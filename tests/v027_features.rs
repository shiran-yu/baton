use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct V027Fixture {
    dir: PathBuf,
    repo: PathBuf,
    home: PathBuf,
    agy_wt: PathBuf,
    codex: PathBuf,
}

impl V027Fixture {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "baton-v027-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let repo = dir.join("repo");
        fs::create_dir(&repo).unwrap();
        let home = dir.join("home");
        let agy_wt = dir.join("agy-wt");
        let codex = dir.join("fake-codex");
        // Lightweight fake codex worker that creates `src/<BATON_TASK>.txt` (or `src/output.txt`).
        let fake_codex_script = r#"#!/bin/sh
set -eu
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
cat >/dev/null
mkdir -p src
target="src/${BATON_TASK:-output}.txt"
printf 'written by %s\n' "${BATON_TASK:-output}" >> "$target"
printf '{"type":"thread.started","thread_id":"fake-thread-%s"}\n' "${BATON_TASK:-x}"
printf '{"type":"turn.completed","usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":120}}\n'
report='{"status":"done","notes":"updated file","questions":[]}'
if [ -n "$out" ]; then
  printf '%s' "$report" > "$out"
else
  printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"status\":\"done\",\"notes\":\"fixed file\",\"questions\":[]}"}}'
fi
"#;
        fs::write(&codex, fake_codex_script).unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();

        let fixture = Self {
            dir,
            repo,
            home,
            agy_wt,
            codex,
        };
        fixture.git(&["init", "-b", "main"]);
        fixture.git(&["config", "user.name", "Test"]);
        fixture.git(&["config", "user.email", "test@localhost"]);
        fs::create_dir_all(fixture.repo.join("src")).unwrap();
        fs::write(fixture.repo.join("src/base.txt"), "base\n").unwrap();
        fixture.git(&["add", "."]);
        fixture.git(&["commit", "-m", "initial"]);
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        git_in(&self.repo, args)
    }

    fn command(&self) -> Command {
        self.command_as(env!("CARGO_BIN_EXE_baton"))
    }

    fn command_as(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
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
            "BATON_ACP_CMD",
            "CLAUDE_CONFIG_DIR",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
            "XDG_STATE_HOME",
        ] {
            cmd.env_remove(var);
        }
        cmd.current_dir(&self.repo)
            .env("HOME", self.dir.join("user-home"))
            .env("BATON_HOME", &self.home)
            .env("BATON_CODEX", &self.codex)
            .env("CODEX_HOME", self.dir.join("codex-home"))
            .env("TMPDIR", &self.dir)
            .env("BATON_AGY_WT_DIR", &self.agy_wt)
            .env("BATON_NO_USAGE_REFRESH", "1")
            .env("USER", "baton-test-user")
            .env("SHELL", "/bin/sh")
            .env("LC_ALL", "C");
        cmd
    }

    fn call(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn brief(&self, name: &str, files: &str, acceptance: &str) -> PathBuf {
        let path = self.dir.join(format!("{name}.md"));
        fs::write(
            &path,
            format!(
                "## Goal\nTask {name}\n\n## Files\n{files}\n\n## Forbidden\nNo unrelated changes.\n\n## Acceptance\n```sh\n{acceptance}\n```\n"
            ),
        )
        .unwrap();
        path
    }

    /// Replaces the fake worker's first step, which must read stdin.
    fn worker(&self, step: &str) {
        let script = fs::read_to_string(&self.codex).unwrap();
        fs::write(&self.codex, script.replace("cat >/dev/null", step)).unwrap();
    }

    fn run(&self, id: &str, files: &str, acceptance: &str, extra: &[&str]) -> Output {
        self.command()
            .args(["run", "codex", "--task", id, "--brief"])
            .arg(self.brief(id, files, acceptance))
            .arg("--json")
            .args(extra)
            .output()
            .unwrap()
    }

    fn task(&self, id: &str) -> PathBuf {
        self.home.join("tasks").join(id)
    }

    fn read_json(&self, path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }
}

impl Drop for V027Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn assert_code(out: &Output, expected: i32) {
    assert_eq!(
        out.status.code(),
        Some(expected),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn worktree_toml_setup_symlinks_port_and_teardown_e2e() {
    let f = V027Fixture::new("wt-env");
    fs::create_dir_all(f.repo.join(".baton")).unwrap();
    fs::create_dir_all(f.repo.join(".venv/bin")).unwrap();
    fs::write(f.repo.join(".venv/marker"), "venv-ready").unwrap();
    fs::write(f.repo.join(".env.local"), "MODE=test\n").unwrap();
    fs::write(f.repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::create_dir_all(f.repo.join("target")).unwrap();

    // Commit .baton/worktree.toml and Cargo.toml, intentionally leaving .venv and .env.local
    // unignored to verify verify::run excludes injected paths and commit strips them!
    fs::write(
        f.repo.join(".baton/worktree.toml"),
        r#"[worktree]
symlinks = [".venv"]
copy_files = [".env.local"]
share_cargo_target = true
port_base = 24000
setup = [
  "printf '%s|%s' \"$BATON_PORT\" \"$BATON_URL\" > \"$BATON_REPO_ROOT/.setup_marker\"",
]
teardown = [
  "printf '%s' \"$BATON_PORT\" > \"$BATON_REPO_ROOT/.teardown_marker\"",
]
"#,
    )
    .unwrap();
    fs::write(
        f.repo.join(".gitignore"),
        "target/\n.setup_marker\n.teardown_marker\n",
    )
    .unwrap();
    f.git(&["add", ".baton/worktree.toml", "Cargo.toml", ".gitignore"]);
    f.git(&["commit", "-m", "add worktree config"]);

    let brief = f.brief(
        "wt-e2e",
        "- `src/**`",
        "test -L .venv\n\
         test -f .env.local\n\
         test -n \"$BATON_PORT\"\n\
         test \"$BATON_URL\" = \"http://127.0.0.1:$BATON_PORT\"\n\
         test -n \"$CARGO_TARGET_DIR\"\n\
         test -f src/wt-e2e.txt",
    );

    let out = f
        .command()
        .args(["run", "codex", "--task", "wt-e2e", "--brief"])
        .arg(&brief)
        .arg("--json")
        .output()
        .unwrap();
    assert_code(&out, 0);

    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["verified"], true);
    assert_eq!(result["out_of_scope"], json!([]));
    assert_eq!(result["files_changed"], json!(["src/wt-e2e.txt"]));

    // Prepared env persisted and port lock reserved.
    let prep = f.read_json(&f.task("wt-e2e").join("worktree_env.json"));
    let port = prep["port"].as_u64().unwrap();
    assert!((24000..=49999).contains(&port));
    assert!(f.home.join(format!("ports/{port}.lock")).exists());
    assert_eq!(
        fs::read_to_string(f.repo.join(".setup_marker")).unwrap(),
        format!("{port}|http://127.0.0.1:{port}")
    );

    // Injected symlink and unignored copy were stripped before git commit.
    let wt = f.home.join("wt/wt-e2e");
    assert!(fs::symlink_metadata(wt.join(".venv")).is_err());
    assert!(!wt.join(".env.local").exists());
    let committed = git_in(&wt, &["show", "--name-only", "--format=", "HEAD"]);
    assert_eq!(committed.trim(), "src/wt-e2e.txt");

    // Clean untracked source fixtures from base checkout before accepting so base repo is clean.
    fs::remove_dir_all(f.repo.join(".venv")).unwrap();
    fs::remove_file(f.repo.join(".env.local")).unwrap();

    // Accept triggers teardown hook, frees port lock, and merges cleanly.
    let acc = f.call(&["accept", "wt-e2e"]);
    assert_code(&acc, 0);
    assert!(!wt.exists());
    assert!(!f.home.join(format!("ports/{port}.lock")).exists());
    assert_eq!(
        fs::read_to_string(f.repo.join(".teardown_marker")).unwrap(),
        port.to_string()
    );
    assert!(f.repo.join("src/wt-e2e.txt").is_file());
}

#[test]
fn accept_rebase_verify_parallel_worktrees_pass_and_rollback() {
    let f = V027Fixture::new("rebase-verify");

    // --- Scenario 1: Two parallel worktrees, clean rebase + re-verify succeeds ---
    let brief_a = f.brief("par-a", "- `src/**`", "test -f src/par-a.txt");
    let brief_b = f.brief(
        "par-b",
        "- `src/**`",
        "test -f src/par-b.txt && test -f src/base.txt",
    );

    let out_a = f
        .command()
        .args(["run", "codex", "--task", "par-a", "--brief"])
        .arg(&brief_a)
        .arg("--json")
        .output()
        .unwrap();
    assert_code(&out_a, 0);

    // Run Task B from the same base commit before Task A is accepted.
    let out_b = f
        .command()
        .args(["run", "codex", "--task", "par-b", "--brief"])
        .arg(&brief_b)
        .arg("--json")
        .output()
        .unwrap();
    assert_code(&out_b, 0);

    // Accept Task A first, advancing `main`.
    assert_code(&f.call(&["accept", "par-a"]), 0);
    let main_after_a = f.git(&["rev-parse", "HEAD"]);
    assert_ne!(
        f.read_json(&f.task("par-b").join("meta.json"))["base_commit"]
            .as_str()
            .unwrap(),
        main_after_a
    );

    // Accept Task B with --rebase-verify (and --squash in reverse order too).
    assert_code(&f.call(&["accept", "par-b", "--rebase-verify"]), 0);
    assert!(f.repo.join("src/par-a.txt").is_file());
    assert!(f.repo.join("src/par-b.txt").is_file());
    let meta_b = f.read_json(&f.task("par-b").join("meta.json"));
    assert_eq!(meta_b["closed"], true);
    assert_eq!(meta_b["base_commit"], main_after_a);

    // --- Scenario 2: Semantic conflict caught by --rebase-verify triggers clean rollback ---
    let brief_c = f.brief("par-c", "- `src/**`", "test -f src/par-c.txt");
    // Task D's acceptance asserts src/par-c.txt does not exist (simulating a semantic conflict
    // introduced when Task C merges to main first).
    let brief_d = f.brief(
        "par-d",
        "- `src/**`",
        "test -f src/par-d.txt && test ! -f src/par-c.txt",
    );

    assert_code(
        &f.command()
            .args(["run", "codex", "--task", "par-c", "--brief"])
            .arg(&brief_c)
            .arg("--json")
            .output()
            .unwrap(),
        0,
    );
    assert_code(
        &f.command()
            .args(["run", "codex", "--task", "par-d", "--brief"])
            .arg(&brief_d)
            .arg("--json")
            .output()
            .unwrap(),
        0,
    );

    assert_code(&f.call(&["accept", "par-c"]), 0);
    let main_after_c = f.git(&["rev-parse", "HEAD"]);
    let wt_d = f.home.join("wt/par-d");
    let head_d_before = git_in(&wt_d, &["rev-parse", "HEAD"]);
    let base_d_before = f.read_json(&f.task("par-d").join("meta.json"))["base_commit"]
        .as_str()
        .unwrap()
        .to_string();

    let acc_d = f.call(&["accept", "par-d", "--rebase-verify"]);
    assert_code(&acc_d, 3);
    assert!(String::from_utf8_lossy(&acc_d.stderr).contains("rolled back"));

    // Main is untouched, and Task D's worktree HEAD + base_commit were rolled back cleanly.
    assert_eq!(f.git(&["rev-parse", "HEAD"]), main_after_c);
    assert!(!f.repo.join("src/par-d.txt").exists());
    assert_eq!(git_in(&wt_d, &["rev-parse", "HEAD"]), head_d_before);
    let meta_d_after = f.read_json(&f.task("par-d").join("meta.json"));
    assert_eq!(meta_d_after["base_commit"], base_d_before);
    assert_eq!(meta_d_after["closed"], false);
    // status.json was preserved rather than left stuck in "verifying".
    assert_eq!(
        f.read_json(&f.task("par-d").join("status.json"))["phase"],
        "done"
    );

    // Dropping Task D afterwards works cleanly.
    assert_code(&f.call(&["drop", "par-d"]), 0);
}

#[test]
fn gc_dry_run_and_real_heals_crashed_task_and_reclaims_orphans() {
    let f = V027Fixture::new("gc-cli");
    fs::create_dir_all(f.home.join("tasks/t-crashed")).unwrap();
    fs::create_dir_all(f.home.join("tasks/t-closed")).unwrap();
    fs::create_dir_all(f.home.join("tasks/t-open")).unwrap();
    fs::create_dir_all(f.home.join("wt/t-closed")).unwrap();
    fs::create_dir_all(f.home.join("wt/t-open")).unwrap();
    fs::create_dir_all(f.agy_wt.join("t-orphan")).unwrap();
    fs::create_dir_all(f.home.join("ports")).unwrap();

    // 1. Crashed running task with dead PID lock + port lock.
    let crashed_meta = json!({
        "task": "t-crashed",
        "agent": "codex",
        "model": "gpt-6-astra",
        "effort": "xhigh",
        "mode": "edit",
        "type": "implement",
        "difficulty": 2,
        "base": "HEAD",
        "base_commit": "abc",
        "base_branch": "main",
        "repo_root": f.repo.display().to_string(),
        "worktree": f.home.join("wt/t-crashed").display().to_string(),
        "branch": "baton/t-crashed",
        "thread_id": null,
        "timeout": 600,
        "rounds": 0,
        "auto_fix": 1,
        "closed": false
    });
    fs::write(
        f.task("t-crashed").join("meta.json"),
        serde_json::to_vec(&crashed_meta).unwrap(),
    )
    .unwrap();
    fs::write(
        f.task("t-crashed").join("status.json"),
        serde_json::to_vec(&json!({
            "task": "t-crashed",
            "agent": "codex",
            "model": "gpt-6-astra",
            "effort": "xhigh",
            "phase": "working",
            "commands": 2,
            "last": "cargo test",
            "files": 1,
            "tests": "",
            "tokens": {"input": 10, "cached": 0, "output": 5},
            "quota": "",
            "started": 1000,
            "updated": 1010
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(f.task("t-crashed").join("active.lock"), "99999999\n").unwrap();
    fs::write(f.home.join("ports/44123.lock"), "t-crashed\n99999999\n").unwrap();

    // 2. Closed task with leftover worktree + stale port lock.
    let mut closed_meta = crashed_meta.clone();
    closed_meta["task"] = json!("t-closed");
    closed_meta["closed"] = json!(true);
    closed_meta["worktree"] = json!(f.home.join("wt/t-closed").display().to_string());
    fs::write(
        f.task("t-closed").join("meta.json"),
        serde_json::to_vec(&closed_meta).unwrap(),
    )
    .unwrap();
    fs::write(f.home.join("ports/44124.lock"), "t-closed\n99999999\n").unwrap();

    // 3. Open finished task whose worktree and port lock MUST be preserved.
    let mut open_meta = crashed_meta.clone();
    open_meta["task"] = json!("t-open");
    open_meta["closed"] = json!(false);
    open_meta["worktree"] = json!(f.home.join("wt/t-open").display().to_string());
    fs::write(
        f.task("t-open").join("meta.json"),
        serde_json::to_vec(&open_meta).unwrap(),
    )
    .unwrap();
    fs::write(
        f.task("t-open").join("status.json"),
        serde_json::to_vec(&json!({
            "task": "t-open",
            "agent": "codex",
            "model": "gpt-6-astra",
            "effort": "xhigh",
            "phase": "done",
            "commands": 1,
            "last": "",
            "files": 1,
            "tests": "1/1",
            "tokens": {"input": 10, "cached": 0, "output": 5},
            "quota": "",
            "started": 1000,
            "updated": 1010
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(f.task("t-open").join("exit.json"), "0").unwrap();
    fs::write(f.home.join("ports/44125.lock"), "t-open\n99999999\n").unwrap();

    // Dry-run reports everything without mutating disk.
    let dry = f.call(&["gc", "--dry-run", "--json"]);
    assert_code(&dry, 0);
    let dry_report: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_report["dry_run"], true);
    assert_eq!(dry_report["interrupted_tasks"], json!(["t-crashed"]));
    let dry_wts: Vec<String> = dry_report["removed_worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(dry_wts.iter().any(|p| p.ends_with("wt/t-closed")));
    assert!(dry_wts.iter().any(|p| p.ends_with("t-orphan")));
    assert!(!dry_wts.iter().any(|p| p.ends_with("wt/t-open")));
    assert_eq!(dry_report["freed_ports"], json!([44123, 44124]));

    // Verify dry-run left disk untouched.
    assert_eq!(
        f.read_json(&f.task("t-crashed").join("status.json"))["phase"],
        "working"
    );
    assert!(f.task("t-crashed").join("active.lock").exists());
    assert!(f.home.join("wt/t-closed").exists());
    assert!(f.agy_wt.join("t-orphan").exists());
    assert!(f.home.join("ports/44123.lock").exists());

    // Real GC applies all cleanup while preserving t-open.
    let real = f.call(&["gc", "--json"]);
    assert_code(&real, 0);
    let real_report: Value = serde_json::from_slice(&real.stdout).unwrap();
    assert_eq!(real_report["dry_run"], false);
    assert_eq!(real_report["interrupted_tasks"], json!(["t-crashed"]));
    assert_eq!(real_report["freed_ports"], json!([44123, 44124]));

    assert_eq!(
        f.read_json(&f.task("t-crashed").join("status.json"))["phase"],
        "interrupted"
    );
    assert!(!f.task("t-crashed").join("active.lock").exists());
    assert!(f.task("t-crashed").join("result.json").exists());
    assert_eq!(f.read_json(&f.task("t-crashed").join("exit.json")), 1);
    assert!(!f.home.join("wt/t-closed").exists());
    assert!(!f.agy_wt.join("t-orphan").exists());
    assert!(!f.home.join("ports/44123.lock").exists());
    assert!(!f.home.join("ports/44124.lock").exists());
    // Open task preserved.
    assert!(f.home.join("wt/t-open").exists());
    assert!(f.home.join("ports/44125.lock").exists());
}

#[test]
fn acp_cli_run_and_fix_warm_session_load_e2e() {
    let f = V027Fixture::new("acp-cli");
    let server = f.dir.join("mock_acp.py");
    let log_file = f.dir.join("acp-calls.jsonl");
    let script = format!(
        r#"import json, os, pathlib, sys

log_path = pathlib.Path({log:?})
session_id = None

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    with log_path.open("a") as fp:
        fp.write(json.dumps({{"method": method, "params": params, "port": os.environ.get("BATON_PORT", "")}}) + "\n")
    if method == "initialize":
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"protocolVersion": 1}}}})
    elif method == "session/new":
        session_id = "acp-sess-42"
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"sessionId": session_id, "models": {{"availableModels": [{{"modelId": "mock-model-high"}}]}}}}}})
    elif method == "session/load":
        session_id = params.get("sessionId")
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"sessionId": session_id}}}})
    elif method in ("session/set_model", "session/set_mode", "session/close"):
        send({{"jsonrpc": "2.0", "id": mid, "result": {{}}}})
    elif method == "session/prompt":
        prompt_text = params["prompt"][0]["text"]
        p = pathlib.Path("src/acp-out.txt")
        p.parent.mkdir(parents=True, exist_ok=True)
        with p.open("a") as fp:
            fp.write("turn\n")
        send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": session_id, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": json.dumps({{"status": "done", "notes": "acp ok", "questions": []}})}}}}}}}})
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"stopReason": "end_turn", "usage": {{"inputTokens": 321, "cachedReadTokens": 111, "outputTokens": 45}}}}}})
"#,
        log = log_file.to_str().unwrap()
    );
    fs::write(&server, script).unwrap();

    let brief = f.brief("acp-e2e", "- `src/**`", "test -f src/acp-out.txt");
    let acp_cmd = format!("python3 '{}'", server.display());
    let run_out = f
        .command()
        .args([
            "run",
            "acp",
            "--acp-cmd",
            &acp_cmd,
            "--model",
            "mock-model",
            "--effort",
            "high",
            "--task",
            "acp-e2e",
            "--brief",
        ])
        .arg(&brief)
        .arg("--json")
        .output()
        .unwrap();
    assert_code(&run_out, 0);

    let res: Value = serde_json::from_slice(&run_out.stdout).unwrap();
    assert_eq!(res["verified"], true);
    assert_eq!(res["agent"], "acp");
    assert_eq!(res["tokens"]["input"], 321);
    assert_eq!(res["tokens"]["cached"], 111);
    assert_eq!(res["tokens"]["output"], 45);

    let meta = f.read_json(&f.task("acp-e2e").join("meta.json"));
    assert_eq!(meta["acp"], true);
    assert_eq!(meta["acp_cmd"], acp_cmd);
    assert_eq!(meta["thread_id"], "acp-sess-42");

    // Now run `baton fix` and confirm it warm-resumes via `session/load` with direct fix notes.
    let notes = f.dir.join("fix-notes.md");
    fs::write(&notes, "Add one more line.").unwrap();
    let fix_out = f
        .command()
        .args(["fix", "acp-e2e", "--notes"])
        .arg(&notes)
        .arg("--json")
        .output()
        .unwrap();
    assert_code(&fix_out, 0);

    let calls: Vec<Value> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // Verify worktree env BATON_PORT was forwarded to the ACP server.
    assert!(calls.iter().any(|c| !c["port"].as_str().unwrap_or("").is_empty()));
    // Verify session/load was called with the saved sessionId on fix.
    assert!(calls
        .iter()
        .any(|c| c["method"] == "session/load" && c["params"]["sessionId"] == "acp-sess-42"));
    // Verify the fix prompt sent the notes directly (not the full brief + Current diff wrapper).
    let prompts: Vec<&str> = calls
        .iter()
        .filter(|c| c["method"] == "session/prompt")
        .map(|c| c["params"]["prompt"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains("Add one more line."));
    assert!(!prompts[1].contains("Current diff:"));
}

#[test]
fn no_worktree_run_never_asks_the_worker_to_revert_earlier_changes() {
    let f = V027Fixture::new("no-worktree");
    // A worker that does what the fix prompt says.
    f.worker(r#"case "$(cat)" in *"revert these changes"*) rm -f notes.md ;; esac"#);
    fs::write(f.repo.join("notes.md"), "my notes\n").unwrap();
    let out = f.run("dirty", "- `src/**`", "true", &["--no-worktree"]);
    assert_code(&out, 3);
    assert_eq!(
        fs::read_to_string(f.repo.join("notes.md")).unwrap(),
        "my notes\n"
    );
    assert!(!f.task("dirty").join("fix-1.md").exists());

    // A failed acceptance command still gets its fix round when no other file is dirty.
    fs::remove_file(f.repo.join("notes.md")).unwrap();
    let out = f.run(
        "clean",
        "- `src/**`",
        "test \"$(grep -c clean src/clean.txt)\" = 2",
        &["--no-worktree"],
    );
    assert_code(&out, 0);
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["rounds"], 1);
}

#[test]
fn accept_conflict_restores_the_base_checkout_and_names_the_file() {
    let f = V027Fixture::new("conflict");
    f.worker("cat >/dev/null; printf '%s\\n' \"$BATON_TASK\" > src/base.txt");
    for id in ["first", "second"] {
        assert_code(&f.run(id, "- `src/**`", "true", &[]), 0);
    }
    assert_code(&f.call(&["accept", "first"]), 0);
    let head = f.git(&["rev-parse", "HEAD"]);
    for args in [
        &["accept", "second"][..],
        &["accept", "second", "--squash"][..],
    ] {
        let out = f.call(args);
        assert_code(&out, 3);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(stderr.contains("Merge conflict in src/base.txt"), "{stderr}");
        assert_eq!(f.git(&["status", "--porcelain"]), "");
        assert!(!f.repo.join(".git/MERGE_HEAD").exists());
        assert_eq!(f.git(&["rev-parse", "HEAD"]), head);
        assert!(f.home.join("wt/second").exists());
    }
}

#[test]
fn accept_keeps_edits_made_in_the_base_checkout_during_rebase_verify() {
    let f = V027Fixture::new("late-edit");
    f.worker("cat >/dev/null; printf '%s\\n' \"$BATON_TASK\" > src/$BATON_TASK-only.txt");
    // The second run of this command, inside accept, stands for a user who stages an edit meanwhile.
    let acceptance = "if [ -e \"$BATON_REPO_ROOT/.git/verified-once\" ]; then \
         echo mine > \"$BATON_REPO_ROOT/src/base.txt\"; git -C \"$BATON_REPO_ROOT\" add src/base.txt; \
         else touch \"$BATON_REPO_ROOT/.git/verified-once\"; fi";
    assert_code(&f.run("late", "- `src/**`", acceptance, &[]), 0);
    let out = f.call(&["accept", "late", "--rebase-verify"]);
    assert_code(&out, 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("must be clean"));
    assert_eq!(
        fs::read_to_string(f.repo.join("src/base.txt")).unwrap(),
        "mine\n"
    );
    assert_eq!(f.git(&["status", "--porcelain"]), "M  src/base.txt");
}

#[test]
fn wait_reports_a_killed_run_and_a_reused_pid() {
    let f = V027Fixture::new("killed");
    let worker_pid = f.dir.join("worker.pid");
    f.worker(&format!(
        "cat >/dev/null; echo $$ > '{}'; exec sleep 60",
        worker_pid.display()
    ));
    let mut run = f
        .command()
        .args(["run", "codex", "--task", "killed", "--brief"])
        .arg(f.brief("killed", "- `src/**`", "true"))
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if fs::read_to_string(&worker_pid).is_ok_and(|s| s.ends_with('\n')) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert_code(&f.call(&["wait", "killed", "--max", "0"]), 7);
    run.kill().unwrap();
    run.wait().unwrap();
    let pid = fs::read_to_string(&worker_pid).unwrap();
    Command::new("/bin/kill").arg(pid.trim()).status().unwrap();

    let out = f.call(&["wait", "killed", "--max", "1"]);
    assert_code(&out, 1);
    assert!(String::from_utf8_lossy(&out.stderr).contains("baton gc"));

    // A lock from another PID namespace, as in a sandbox: only the age of the task's files counts.
    let lock = f.task("killed").join("active.lock");
    let owner = fs::read_to_string(&lock).unwrap();
    assert_eq!(owner.lines().count(), 2, "{owner}");
    fs::write(&lock, format!("{}\nelsewhere pid:[1]\n", pid.trim())).unwrap();
    assert_code(&f.call(&["wait", "killed", "--max", "0"]), 7);
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for name in ["active.lock", "status.json"] {
        let file = fs::OpenOptions::new().append(true).open(f.task("killed").join(name)).unwrap();
        file.set_modified(hour_ago).unwrap();
    }
    assert_code(&f.call(&["wait", "killed", "--max", "0"]), 1);

    // A crash can leave the lock empty. The shell that runs wait is not the task.
    fs::write(&lock, "").unwrap();
    let shell = format!("{} wait killed --max 1; exit $?", env!("CARGO_BIN_EXE_baton"));
    assert_code(&f.command_as("sh").args(["-c", &shell]).output().unwrap(), 1);
    // Nor is a shell that runs gc and then the next step.
    let shell = format!("{} gc --dry-run --json; : killed", env!("CARGO_BIN_EXE_baton"));
    let gc = f.command_as("sh").args(["-c", &shell]).output().unwrap();
    let report: Value = serde_json::from_slice(&gc.stdout).unwrap();
    assert_eq!(report["interrupted_tasks"], json!(["killed"]));

    // After a reboot another program can have the recorded pid.
    let mut other = Command::new("sleep").arg("60").spawn().unwrap();
    fs::write(
        f.task("killed").join("active.lock"),
        format!("{}\n", other.id()),
    )
    .unwrap();
    let out = f.call(&["wait", "killed", "--max", "1"]);
    let gc = f.call(&["gc", "--json"]);
    other.kill().unwrap();
    other.wait().unwrap();
    assert_code(&out, 1);
    assert_code(&gc, 0);
    let report: Value = serde_json::from_slice(&gc.stdout).unwrap();
    assert_eq!(report["interrupted_tasks"], json!(["killed"]));

    // gc writes a result, so wait prints it like any other.
    let out = f.call(&["wait", "killed", "--max", "1"]);
    assert_code(&out, 1);
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "failed");
    assert_code(&f.call(&["drop", "killed"]), 0);
}

#[test]
fn accept_keeps_a_worktree_that_holds_ignored_results() {
    let f = V027Fixture::new("ignored");
    fs::write(
        f.repo.join(".gitignore"),
        "outputs/\ntarget/\n__pycache__/\n*.log\n.env.local\nconf/\n",
    )
    .unwrap();
    fs::create_dir_all(f.repo.join(".baton")).unwrap();
    fs::write(
        f.repo.join(".baton/worktree.toml"),
        "copy_files = [\".env.local\", \"conf/local.env\"]\n",
    )
    .unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-m", "ignore"]);
    f.git(&["config", "status.showUntrackedFiles", "no"]);
    fs::write(f.repo.join(".env.local"), "MODE=test\n").unwrap();
    fs::create_dir(f.repo.join("conf")).unwrap();
    fs::write(f.repo.join("conf/local.env"), "MODE=test\n").unwrap();
    let build = "cat >/dev/null; mkdir -p target src/__pycache__; touch target/a src/__pycache__/b.pyc";
    f.worker(&format!(
        "{build}; if [ \"$BATON_TASK\" = results ]; then mkdir -p outputs; echo 1 > outputs/m.csv; echo 2 > src/run.log; echo 3 > conf/found.env; fi"
    ));
    for id in ["build-only", "results"] {
        assert_code(&f.run(id, "- `src/**`", "true", &[]), 0);
    }

    // Build output and copied files do not keep the worktree.
    let out = f.call(&["accept", "build-only"]);
    assert_code(&out, 0);
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert!(!f.home.join("wt/build-only").exists());

    let wt = f.home.join("wt/results");
    let out = f.call(&["accept", "results"]);
    assert_code(&out, 0);
    assert!(f.repo.join("src/results.txt").is_file());
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.contains("conf/, outputs/, src/run.log"), "{stderr}");
    assert!(stderr.contains("baton drop results"), "{stderr}");
    for other in ["target", "__pycache__", ".env.local"] {
        assert!(!stderr.contains(other), "{stderr}");
    }
    assert_code(&f.call(&["gc"]), 0);
    assert_eq!(
        fs::read_to_string(wt.join("outputs/m.csv")).unwrap(),
        "1\n"
    );

    assert_code(&f.call(&["drop", "results"]), 0);
    assert!(!wt.exists());
    assert!(f.repo.join("src/results.txt").is_file());
}

#[test]
fn accept_never_deletes_files_it_did_not_merge() {
    let f = V027Fixture::new("unmerged");
    // These checks change files, but only when accept repeats them on top of the first task.
    let writes = "if [ -f src/first.txt ]; then echo 2 > src/base.txt; echo new > src/report.txt; fi";
    for (id, check) in [("first", "true"), ("second", writes)] {
        assert_code(&f.run(id, "- `src/**`", check, &[]), 0);
    }
    assert_code(&f.call(&["accept", "first"]), 0);
    let out = f.call(&["accept", "second", "--rebase-verify"]);
    assert_code(&out, 0);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("src/base.txt, src/report.txt"), "{stderr}");
    let report = f.home.join("wt/second/src/report.txt");
    assert_eq!(fs::read_to_string(report).unwrap(), "new\n");

    // Git can be told not to list untracked files.
    f.git(&["config", "status.showUntrackedFiles", "no"]);
    assert_code(&f.run("third", "- `src/**`", "true", &[]), 0);
    let by_hand = f.home.join("wt/third/src/by_hand.txt");
    fs::write(&by_hand, "mine\n").unwrap();
    let out = f.call(&["accept", "third"]);
    assert_code(&out, 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("uncommitted changes"));
    assert!(by_hand.exists());
}

#[test]
fn accept_leaves_an_unfinished_merge_in_the_base_checkout_alone() {
    let f = V027Fixture::new("unfinished");
    assert_code(&f.run("task", "- `src/**`", "true", &[]), 0);
    f.git(&["checkout", "-q", "-b", "other"]);
    f.git(&["commit", "-q", "--allow-empty", "-m", "theirs"]);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["commit", "-q", "--allow-empty", "-m", "ours"]);
    // Resolved to this side: git status lists nothing, but the merge is not committed yet.
    f.git(&["merge", "-q", "-s", "ours", "--no-commit", "other"]);
    assert_eq!(f.git(&["status", "--porcelain"]), "");
    for args in [
        &["accept", "task"][..],
        &["accept", "task", "--squash"][..],
        &["accept", "task", "--rebase-verify"][..],
    ] {
        let out = f.call(args);
        assert_code(&out, 2);
        assert!(String::from_utf8_lossy(&out.stderr).contains("finish the merge"));
        assert!(f.repo.join(".git/MERGE_HEAD").exists());
    }
    f.git(&["commit", "-q", "-m", "merge other"]);
    assert_code(&f.call(&["accept", "task"]), 0);
}

#[test]
fn squash_accept_never_takes_the_users_untracked_files() {
    let f = V027Fixture::new("squash-untracked");
    for id in ["first", "second"] {
        assert_code(&f.run(id, "- `src/**`", "true", &[]), 0);
    }
    f.git(&["config", "status.showUntrackedFiles", "no"]);
    fs::write(f.repo.join("notes.md"), "mine\n").unwrap();
    assert_code(&f.call(&["accept", "first", "--squash"]), 0);
    assert_eq!(
        f.git(&["show", "--name-only", "--format=", "HEAD"]),
        "src/first.txt"
    );
    // A stale lock makes the commit fail, and accept then undoes the merge.
    fs::write(f.repo.join(".git/refs/heads/main.lock"), "").unwrap();
    assert_code(&f.call(&["accept", "second", "--squash"]), 3);
    assert_eq!(
        fs::read_to_string(f.repo.join("notes.md")).unwrap(),
        "mine\n"
    );
}

#[test]
fn rebase_verify_refuses_a_base_that_moved_during_the_checks() {
    let f = V027Fixture::new("moved");
    // The second run of this command, inside accept, stands for a user who commits meanwhile.
    let acceptance = "if [ -e \"$BATON_REPO_ROOT/.git/verified-once\" ]; then \
         git -C \"$BATON_REPO_ROOT\" commit -q --allow-empty -m mine; \
         else touch \"$BATON_REPO_ROOT/.git/verified-once\"; fi";
    assert_code(&f.run("task", "- `src/**`", acceptance, &[]), 0);
    let out = f.call(&["accept", "task", "--rebase-verify"]);
    assert_code(&out, 3);
    assert!(String::from_utf8_lossy(&out.stderr).contains("moved during the checks"));
    assert_eq!(f.git(&["log", "-1", "--format=%s"]), "mine");
    assert_code(&f.call(&["accept", "task"]), 0);
}

#[test]
fn rebase_verify_refuses_a_task_branch_that_moved_during_the_checks() {
    let f = V027Fixture::new("task-moved");
    // The second run of this command, inside accept, stands for a lead who commits to the task.
    let acceptance = "if [ -e \"$BATON_REPO_ROOT/.git/verified-once\" ]; then \
         git commit -q --allow-empty -m unchecked; \
         else touch \"$BATON_REPO_ROOT/.git/verified-once\"; fi";
    assert_code(&f.run("task", "- `src/**`", acceptance, &[]), 0);
    let out = f.call(&["accept", "task", "--rebase-verify"]);
    assert_code(&out, 3);
    assert!(String::from_utf8_lossy(&out.stderr).contains("task branch moved"));
    assert_eq!(f.git(&["log", "-1", "--format=%s"]), "initial");
    assert_code(&f.call(&["accept", "task"]), 0);
}

#[test]
fn accept_refuses_a_worktree_that_is_not_on_the_task_branch() {
    let f = V027Fixture::new("detached");
    f.worker("cat >/dev/null; git checkout -q --detach");
    assert_code(&f.run("task", "- `src/**`", "true", &[]), 1);
    let wt = f.home.join("wt/task");
    git_in(&wt, &["add", "-A"]);
    git_in(&wt, &["commit", "-q", "-m", "work"]);
    for args in [&["accept", "task"][..], &["accept", "task", "--rebase-verify"][..]] {
        let out = f.call(args);
        assert_code(&out, 2);
        assert!(String::from_utf8_lossy(&out.stderr).contains("not on its branch 'baton/task'"));
    }
    git_in(&wt, &["checkout", "-q", "-B", "baton/task"]);
    assert_code(&f.call(&["accept", "task", "--rebase-verify"]), 0);
    assert!(f.repo.join("src/task.txt").is_file());
}

#[test]
fn rebase_verify_leaves_removed_base_commits_behind() {
    let f = V027Fixture::new("amended");
    let commit = |file: &str| {
        fs::write(f.repo.join(file), "x\n").unwrap();
        f.git(&["add", file]);
        f.git(&["commit", "-q", "-m", file]);
    };
    commit("src/oops.txt");
    assert_code(&f.run("task", "- `src/**`", "true", &[]), 0);
    // This task starts from a commit that main never had.
    f.git(&["checkout", "-q", "-b", "other"]);
    commit("src/other.txt");
    let other = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "-q", "main"]);
    assert_code(&f.run("on-other", "- `src/**`", "true", &["--base", &other]), 0);

    f.git(&["rm", "-q", "src/oops.txt"]);
    f.git(&["commit", "-q", "--amend", "--allow-empty", "-m", "without oops"]);
    for id in ["task", "on-other"] {
        assert_code(&f.call(&["accept", id, "--rebase-verify"]), 0);
        assert!(f.repo.join(format!("src/{id}.txt")).is_file());
        assert!(!f.repo.join("src/oops.txt").exists());
    }
    // The commit from the other branch is still merged with its task.
    assert!(f.repo.join("src/other.txt").is_file());
}

#[test]
fn accept_and_review_take_batons_own_links_out_of_the_worktree() {
    let f = V027Fixture::new("own-links");
    fs::write(f.repo.join(".gitignore"), "data/\n").unwrap();
    fs::create_dir(f.repo.join(".baton")).unwrap();
    fs::write(
        f.repo.join(".baton/worktree.toml"),
        "symlinks = [\"data\"]\nsetup = [\"exit 1\"]\n",
    )
    .unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-q", "-m", "config"]);
    let scan = f.repo.join("data/scan.csv");
    fs::create_dir(f.repo.join("data")).unwrap();
    fs::write(&scan, "only copy\n").unwrap();
    // The failed setup hook leaves the link, which the pattern `data/` does not ignore.
    for id in ["reviewed", "committed"] {
        assert_code(&f.run(id, "- `src/**`", "true", &[]), 1);
        assert_eq!(git_in(&f.home.join("wt").join(id), &["status", "--porcelain"]), "?? data");
    }
    let wt = f.home.join("wt/committed");
    git_in(&wt, &["add", "-A"]);
    git_in(&wt, &["commit", "-q", "-m", "the link too"]);
    let out = f.call(&["accept", "committed"]);
    assert_code(&out, 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("uncommitted changes"));
    assert_eq!(fs::read_to_string(&scan).unwrap(), "only copy\n");
    // Committing what is left takes the link out again.
    git_in(&wt, &["commit", "-q", "-a", "-m", "no link"]);
    assert_code(&f.call(&["accept", "committed"]), 0);
    assert_eq!(fs::read_to_string(&scan).unwrap(), "only copy\n");

    assert_code(&f.call(&["review", "reviewed", "--by", "codex"]), 0);
}

/// Returns the copy of `conf/local.env` that a failed setup hook left in the worktree of `task`.
fn leftover_copy(f: &V027Fixture) -> PathBuf {
    fs::create_dir(f.repo.join(".baton")).unwrap();
    fs::write(
        f.repo.join(".baton/worktree.toml"),
        "copy_files = [\"conf/local.env\"]\nsetup = [\"exit 1\"]\n",
    )
    .unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-q", "-m", "config"]);
    // This .gitignore is not in the worktree, so git ignores the file only in the base checkout.
    fs::create_dir(f.repo.join("conf")).unwrap();
    fs::write(f.repo.join("conf/.gitignore"), "*\n").unwrap();
    fs::write(f.repo.join("conf/local.env"), "MODE=test\n").unwrap();
    assert_code(&f.run("task", "- `src/**`", "true", &[]), 1);
    let wt = f.home.join("wt/task");
    assert_eq!(git_in(&wt, &["status", "--porcelain"]), "?? conf/");
    wt.join("conf/local.env")
}

#[test]
fn accept_and_review_keep_a_copied_file_that_was_edited_by_hand() {
    let f = V027Fixture::new("edited-copy");
    let copy = leftover_copy(&f);
    fs::write(&copy, "MODE=mine\n").unwrap();
    for (args, refusal) in [
        (&["review", "task", "--by", "codex"][..], "before reviewing"),
        (&["accept", "task"][..], "uncommitted changes"),
    ] {
        let out = f.call(args);
        assert_code(&out, 2);
        assert!(String::from_utf8_lossy(&out.stderr).contains(refusal));
        assert_eq!(fs::read_to_string(&copy).unwrap(), "MODE=mine\n");
    }
}

#[test]
fn accept_and_review_remove_an_unchanged_copied_file() {
    let f = V027Fixture::new("unchanged-copy");
    let copy = leftover_copy(&f);
    let wt = f.home.join("wt/task");
    fs::write(wt.join("src/task.txt"), "work\n").unwrap();
    git_in(&wt, &["add", "src"]);
    git_in(&wt, &["commit", "-q", "-m", "work"]);
    assert_code(&f.call(&["review", "task", "--by", "codex"]), 0);
    assert!(!copy.exists());
    // The fake reviewer writes a file too.
    git_in(&wt, &["clean", "-fdq", "src"]);

    fs::copy(f.repo.join("conf/local.env"), &copy).unwrap();
    assert_code(&f.call(&["accept", "task"]), 0);
    assert!(f.repo.join("src/task.txt").is_file());
    assert_eq!(git_in(&f.repo, &["ls-files", "conf"]), "");
    assert!(!wt.exists());
}

#[test]
fn review_without_codex_picks_the_caller() {
    let f = V027Fixture::new("no-codex");
    assert_code(&f.run("task", "- `src/**`", "true", &[]), 0);
    // As if Claude had done the task.
    let path = f.task("task").join("meta.json");
    let mut meta = f.read_json(&path);
    meta["agent"] = json!("claude");
    fs::write(&path, meta.to_string()).unwrap();
    // No agent is installed: only git and sh can be found.
    let bin = f.dir.join("bin");
    fs::create_dir(&bin).unwrap();
    let dirs: Vec<_> = std::env::split_paths(&std::env::var_os("PATH").unwrap()).collect();
    for tool in ["git", "sh"] {
        let found = dirs.iter().map(|dir| dir.join(tool)).find(|p| p.is_file()).unwrap();
        std::os::unix::fs::symlink(found, bin.join(tool)).unwrap();
    }
    let out = f
        .command()
        .args(["review", "task", "--caller", "agy"])
        .env("PATH", &bin)
        .env_remove("BATON_CODEX")
        .env_remove("BATON_NO_USAGE_REFRESH")
        .output()
        .unwrap();
    // The caller agy is missing too, so the review itself fails.
    assert_code(&out, 1);
    let line = String::from_utf8_lossy(&out.stdout).into_owned();
    let result: Value = serde_json::from_str(line.lines().last().unwrap()).unwrap();
    assert_eq!(result["agent"], "agy", "{line}");
}

#[test]
fn accept_never_replaces_untracked_files_of_the_base_checkout() {
    let f = V027Fixture::new("base-ignored");
    // The worker makes its own link to a folder of the base checkout.
    f.worker("cat >/dev/null; mkdir -p src; ln -s \"$BATON_REPO_ROOT/raw\" raw; echo theirs > src/out.csv");
    assert_code(&f.run("task", "- `src/**`\n- raw", "true", &[]), 0);
    fs::write(f.repo.join(".gitignore"), "raw/\nsrc/out.csv\n").unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-q", "-m", "ignore"]);
    fs::create_dir(f.repo.join("raw")).unwrap();
    for file in ["raw/scan.csv", "src/out.csv"] {
        fs::write(f.repo.join(file), "mine\n").unwrap();
    }
    for file in ["raw", "src/out.csv"] {
        for args in [&["accept", "task"][..], &["accept", "task", "--squash"][..]] {
            let out = f.call(args);
            assert_code(&out, 2);
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(stderr.contains(&format!("adds '{file}'")), "{stderr}");
        }
        fs::rename(f.repo.join(file), f.dir.join(file.replace('/', "-"))).unwrap();
    }
    assert_eq!(fs::read_to_string(f.dir.join("raw/scan.csv")).unwrap(), "mine\n");
    assert_eq!(fs::read_to_string(f.dir.join("src-out.csv")).unwrap(), "mine\n");
    assert_code(&f.call(&["accept", "task"]), 0);
}

#[test]
fn accept_keeps_changed_copies_replaced_links_and_nested_repositories() {
    let f = V027Fixture::new("changed-copies");
    fs::write(f.repo.join(".gitignore"), "conf/\nouts\n").unwrap();
    fs::create_dir(f.repo.join(".baton")).unwrap();
    fs::write(
        f.repo.join(".baton/worktree.toml"),
        "symlinks = [\"outs\"]\ncopy_files = [\"conf/local.yaml\"]\n",
    )
    .unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-q", "-m", "config"]);
    for dir in ["conf", "outs"] {
        fs::create_dir(f.repo.join(dir)).unwrap();
    }
    fs::write(f.repo.join("conf/local.yaml"), "lr: 1\n").unwrap();
    f.worker(
        "cat >/dev/null; echo 'lr: 3' > conf/local.yaml; rm outs; mkdir outs; echo 1 > outs/result.csv; \
         mkdir -p src/sub; cd src/sub; git init -q; echo code > code.py; git add .; \
         git -c user.name=w -c user.email=w@localhost commit -q -m sub; cd ../..",
    );
    assert_code(&f.run("task", "- `src/**`", "true", &[]), 0);
    let out = f.call(&["accept", "task"]);
    assert_code(&out, 0);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("not merged: conf/, outs/, src/sub."), "{stderr}");
    let wt = f.home.join("wt/task");
    for file in ["conf/local.yaml", "outs/result.csv", "src/sub/code.py"] {
        assert!(wt.join(file).is_file(), "{file}");
    }
    assert_code(&f.call(&["drop", "task"]), 0);
    assert!(!wt.exists());
}

#[test]
fn gc_unlocks_a_task_whose_accept_was_killed() {
    let f = V027Fixture::new("killed-accept");
    // The pattern `data/` does not match baton's own link, which the kill leaves behind.
    fs::write(f.repo.join(".gitignore"), "data/\n").unwrap();
    fs::create_dir(f.repo.join(".baton")).unwrap();
    fs::write(f.repo.join(".baton/worktree.toml"), "symlinks = [\"data\"]\n").unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-q", "-m", "config"]);
    fs::create_dir(f.repo.join("data")).unwrap();
    fs::write(f.repo.join("data/scan.csv"), "only copy\n").unwrap();
    let check_pid = f.dir.join("check.pid");
    // Hangs only the first time accept repeats it on top of the first task.
    let hangs = format!(
        "if [ -f src/first.txt ] && [ ! -e '{0}' ]; then echo $$ > '{0}'; exec sleep 60; fi",
        check_pid.display()
    );
    for (id, check) in [("first", "true"), ("second", hangs.as_str())] {
        assert_code(&f.run(id, "- `src/**`", check, &[]), 0);
    }
    assert_code(&f.call(&["accept", "first"]), 0);
    let mut accept = f
        .command()
        .args(["accept", "second", "--rebase-verify"])
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if fs::read_to_string(&check_pid).is_ok_and(|s| s.ends_with('\n')) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let lock = f.task("second").join("active.lock");
    let gc = |args: &[&str]| -> Value {
        let out = f.call(args);
        assert_code(&out, 0);
        serde_json::from_slice(&out.stdout).unwrap()
    };
    assert_eq!(gc(&["gc", "--json"])["unlocked_tasks"], json!([]));
    assert!(lock.exists());
    accept.kill().unwrap();
    accept.wait().unwrap();
    let pid = fs::read_to_string(&check_pid).unwrap();
    Command::new("/bin/kill").arg(pid.trim()).status().unwrap();

    let out = f.call(&["drop", "second"]);
    assert_code(&out, 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("baton gc"));
    // In another PID namespace it could be a review, which leaves these files alone for up to
    // the task's timeout of 30 minutes.
    let owner = fs::read_to_string(&lock).unwrap();
    fs::write(&lock, "1\nelsewhere pid:[1]\n").unwrap();
    for (minutes, unlocked) in [(20, json!([])), (40, json!(["second"]))] {
        let time = std::time::SystemTime::now() - std::time::Duration::from_secs(minutes * 60);
        for name in ["active.lock", "status.json"] {
            let file = fs::OpenOptions::new().append(true).open(f.task("second").join(name)).unwrap();
            file.set_modified(time).unwrap();
        }
        assert_eq!(gc(&["gc", "--dry-run", "--json"])["unlocked_tasks"], unlocked);
    }
    fs::write(&lock, owner).unwrap();
    assert_eq!(gc(&["gc", "--dry-run", "--json"])["unlocked_tasks"], json!(["second"]));
    assert!(lock.exists());
    assert_eq!(gc(&["gc", "--json"])["unlocked_tasks"], json!(["second"]));
    assert!(!lock.exists());
    assert_eq!(f.read_json(&f.task("second").join("status.json"))["phase"], "done");
    // The branch was already rebased, and fix compares it with this commit.
    assert_eq!(
        f.read_json(&f.task("second").join("meta.json"))["base_commit"],
        f.git(&["rev-parse", "HEAD"])
    );
    assert_code(&f.call(&["accept", "second", "--rebase-verify"]), 0);
    assert_eq!(
        fs::read_to_string(f.repo.join("data/scan.csv")).unwrap(),
        "only copy\n"
    );
}

#[test]
fn accept_says_when_the_task_was_not_verified() {
    let f = V027Fixture::new("unverified");
    f.worker("cat >/dev/null; if [ \"$BATON_TASK\" = bad ]; then echo x > extra.txt; fi");
    assert_code(&f.run("bad", "- `src/**`", "test -f missing", &[]), 3);
    assert_code(&f.run("good", "- `src/**`", "true", &[]), 0);
    let out = f.call(&["accept", "bad"]);
    assert_code(&out, 0);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.contains("test -f missing"), "{stderr}");
    assert!(stderr.contains("extra.txt"), "{stderr}");
    assert!(f.repo.join("extra.txt").is_file());
    let out = f.call(&["accept", "good"]);
    assert_code(&out, 0);
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
}

#[test]
fn rebase_verify_reports_a_failed_rollback() {
    let f = V027Fixture::new("rollback");
    // Inside accept this command cuts the worktree off from git, so verification and rollback fail.
    let acceptance = "if [ -f src/first.txt ]; then rm .git; fi";
    for id in ["first", "second"] {
        let check = if id == "second" { acceptance } else { "true" };
        assert_code(&f.run(id, "- `src/**`", check, &[]), 0);
    }
    assert_code(&f.call(&["accept", "first"]), 0);
    let out = f.call(&["accept", "second", "--rebase-verify"]);
    assert_code(&out, 1);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("rebase was not rolled back"), "{stderr}");
    assert!(stderr.contains("reset --hard"), "{stderr}");
}

#[test]
fn edit_run_refuses_a_files_line_that_matches_nothing() {
    let f = V027Fixture::new("files-line");
    fs::write(f.repo.join("notes.md"), "x\n").unwrap();
    for (id, line) in [
        ("two", "- src/two.txt, src/b.txt"),
        ("known", "- src/base.txt notes.md"),
        ("remark", "- `src/remark.txt` (new)"),
    ] {
        let out = f.run(id, line, "true", &[]);
        assert_code(&out, 2);
        assert!(String::from_utf8_lossy(&out.stderr).contains("one path or glob per line"));
        assert!(!f.task(id).exists());
        // A read brief's Files section is only a reading list.
        assert_code(&f.run(id, line, "true", &["--mode", "read"]), 0);
    }
    fs::write(f.repo.join("src/a.txt (old), b.txt"), "x\n").unwrap();
    let out = f.run(
        "literal",
        "- src/a.txt (old), b.txt\n- src/literal.txt",
        "true",
        &[],
    );
    assert_code(&out, 0);
}
