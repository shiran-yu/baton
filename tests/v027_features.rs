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
  printf '{"type":"item.completed","item":{"type":"agent_message","text":"{\"status\":\"done\",\"notes\":\"fixed file\",\"questions\":[]}"}}\n'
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_baton"));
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
