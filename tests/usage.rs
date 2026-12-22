use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
static NEXT: AtomicUsize = AtomicUsize::new(0);
struct Fixture {
    dir: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "baton-usage-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("state")).unwrap();
        fs::create_dir_all(dir.join("store")).unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();
        let f = Self { dir };
        let init = json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"baton","version":env!("CARGO_PKG_VERSION")}}});
        let read = json!({"id":2,"method":"account/rateLimits/read","params":{"excludeResetCreditDetails":true}});
        f.script(
            "codex",
            &format!(
                r#"[ "$1" = app-server ] || exit 1
echo codex >> "$BATON_HOME/calls"
IFS= read -r line
[ "$line" = '{init}' ] || exit 2
echo '{{"method":"notification"}}'
echo '{{"id":1,"result":{{}}}}'
IFS= read -r line
[ "$line" = '{{"method":"initialized"}}' ] || exit 3
IFS= read -r line
[ "$line" = '{read}' ] || exit 4
echo '{{"method":"notification"}}'
/bin/cat "$HOME/codex.json"
echo
IFS= read -r line
"#
            ),
        );
        f.script(
            "agy",
            r#"[ "$*" = '-p /usage --output-format json' ] || exit 1
if IFS= read -r line; then exit 2; fi
echo agy >> "$BATON_HOME/calls"
/bin/cat "$HOME/agy.json"
"#,
        );
        f.script(
            "gh",
            r#"[ "$*" = 'api /copilot_internal/user' ] || exit 1
/bin/cat "$HOME/copilot.json"
"#,
        );
        fs::write(
            f.dir.join("copilot.json"),
            include_str!("fixtures/usage/copilot-user.json"),
        )
        .unwrap();
        fs::write(
            f.dir.join("codex.json"),
            serde_json::from_str::<Value>(include_str!("fixtures/usage/codex-ratelimits.json"))
                .unwrap()
                .to_string(),
        )
        .unwrap();
        fs::write(
            f.dir.join("agy.json"),
            include_str!("fixtures/usage/agy-usage.json"),
        )
        .unwrap();
        fs::write(
            f.dir.join("store/account.json"),
            include_str!("fixtures/usage/claude-usage-store.json"),
        )
        .unwrap();
        f
    }
    fn script(&self, name: &str, text: &str) {
        let path = self.dir.join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{text}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_baton"));
        c.env_clear()
            .env("HOME", &self.dir)
            .env("PATH", self.dir.join("bin"))
            .env("BATON_HOME", self.dir.join("state"))
            .env("BATON_CODEX", self.dir.join("bin/codex"))
            .env("BATON_AGY", self.dir.join("bin/agy"))
            .env("BATON_CLAUDE_STORE", self.dir.join("store"))
            .env("CODEX_HOME", self.dir.join("codex-home"));
        c
    }
    fn call(&self, args: &[&str]) -> Output {
        let output = self.command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
    fn usage(&self, refresh: bool) -> Value {
        let args = if refresh {
            vec!["usage", "--json", "--refresh"]
        } else {
            vec!["usage", "--json"]
        };
        serde_json::from_slice(&self.call(&args).stdout).unwrap()
    }
    fn input(&self, text: &str) -> Output {
        let mut child = self
            .command()
            .args(["statusline", "subagent"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        output
    }
    fn task(&self, id: &str, agent: &str, started: u64) {
        let path = self.dir.join("state/tasks").join(id);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("status.json"), json!({"task":id,"agent":agent,"started":started,"effort":"medium","files":3,"commands":9,"tests":"12/14","tokens":{"input":78000,"output":2000}}).to_string()).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
fn source<'a>(snapshot: &'a Value, name: &str) -> &'a Value {
    snapshot["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["agent"] == name)
        .unwrap()
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn fixtures_exchange_normalization_cache_and_refresh() {
    let f = Fixture::new();
    // pi (2026-12-10): the relay grant's cached balance and its expiry, named by the local config.
    fs::write(
        f.dir.join("state/pi.json"),
        r#"{"provider": "relay", "model": "relay/step-5", "secret": "relay-api-key", "cost_cache": "~/.cache/relay-cost.json", "expiry": "~/.pi/agent/relay.json"}"#,
    )
    .unwrap();
    fs::create_dir_all(f.dir.join(".cache")).unwrap();
    fs::create_dir_all(f.dir.join(".pi/agent")).unwrap();
    fs::write(
        f.dir.join(".cache/relay-cost.json"),
        r#"{"total": 1000.0, "used": 10.4, "left": 989.6, "currency": "CNY", "fetched_at": "2026-12-10T17:49:51+00:00"}"#,
    )
    .unwrap();
    fs::write(f.dir.join(".pi/agent/relay.json"), r#"{"expires_at": "2099-12-17T16:18:00Z"}"#).unwrap();
    let first = f.usage(false);
    // assert_eq!(first["agents"].as_array().unwrap().len(), 4);
    // opencode joined 2026-11-22 and was retired 2026-12-10 (user): usage no longer reads it.
    // pi joined 2026-12-10.
    assert_eq!(first["agents"].as_array().unwrap().len(), 5);
    let st = source(&first, "pi");
    assert_eq!(st["remaining"], 989.6);
    assert_eq!(st["entitlement"], 1000.0);
    assert_eq!(st["quota_reset_date"], "2099-12-17T16:18:00Z");
    assert_eq!(st["model"], "relay/step-5");
    let line = String::from_utf8(f.call(&["statusline", "line"]).stdout).unwrap();
    assert!(line.starts_with("pi ¥989 · AG "), "{line}");
    assert!(first["agents"].as_array().unwrap().iter().all(|s| s["agent"] != "opencode"));
    let cx = source(&first, "codex");
    assert_eq!(cx["plan_type"], "plus");
    assert_eq!(cx["ordinary_usage_allowed"], true);
    assert_eq!(cx["windows"][0]["used"], 0.07);
    assert_eq!(cx["windows"][0]["window"], "5h");
    assert_eq!(cx["windows"][1]["window"], "weekly");
    assert_eq!(cx["windows"][1]["window_secs"], 604800);
    let ag = source(&first, "agy");
    assert!((ag["windows"][0]["used"].as_f64().unwrap() - 0.4697504043579102).abs() < 1e-12);
    assert_eq!(ag["windows"][0]["window"], "gemini-weekly");
    assert_eq!(ag["windows"][0]["resets_at"], 1793019034_u64);
    assert_eq!(ag["windows"][1]["used"], 0.0);
    let cp = source(&first, "copilot");
    assert_eq!(cp["entitlement"], 200.0);
    assert_eq!(cp["remaining"], 124.0);
    assert_eq!(cp["percent_remaining"], 62.3);
    assert_eq!(cp["quota_reset_date"], "2026-11-01");
    assert_eq!(cp["windows"][0]["window"], "premium-monthly");
    let cc = source(&first, "claude");
    assert_eq!(cc["fetched_at"], 1792418477_u64);
    assert_eq!(cc["windows"][0]["used"], 0.36);
    assert_eq!(cc["windows"][1]["window"], "7d");
    // for s in first["agents"].as_array().unwrap() {
    // opencode (not installed here, no windows) is checked above.
    // pi has a balance, no windows (checked above).
    for s in first["agents"].as_array().unwrap().iter().filter(|s| s["agent"] != "opencode" && s["agent"] != "pi") {
        assert!(s["error"].is_null(), "{s}");
        for w in s["windows"].as_array().unwrap() {
            let elapsed = (1.0
                - (w["resets_at"].as_f64().unwrap() - first["fetched_at"].as_f64().unwrap())
                    / w["window_secs"].as_f64().unwrap())
            .clamp(0.01, 1.0);
            assert!(
                (w["pace"].as_f64().unwrap() - w["used"].as_f64().unwrap() / elapsed).abs() < 0.01
            );
            assert_eq!(w["agent"], s["agent"]);
        }
    }
    let calls = fs::read_to_string(f.dir.join("state/calls")).unwrap();
    assert_eq!(calls.lines().count(), 2);
    f.script("codex", "exit 1");
    f.script("agy", "exit 1");
    assert_eq!(f.usage(false), first);
    assert_eq!(
        fs::read_to_string(f.dir.join("state/calls")).unwrap(),
        calls
    );
    let refreshed = f.usage(true);
    assert!(source(&refreshed, "codex")["error"].is_string());
    assert!(source(&refreshed, "agy")["error"].is_string());
    assert_eq!(
        source(&refreshed, "claude")["windows"][0]["used"],
        cc["windows"][0]["used"]
    );
    // An expired cache must also refetch without --refresh.
    let mut expired = first.clone();
    expired["fetched_at"] = json!(now() - 300);
    fs::write(f.dir.join("state/usage.json"), expired.to_string()).unwrap();
    assert!(source(&f.usage(false), "agy")["error"].is_string());
}

#[test]
fn newest_rollout_last_rate_limits_and_failure_isolation() {
    let f = Fixture::new();
    f.script("codex", "exit 1");
    f.script("agy", "exit 1");
    let dir = f.dir.join("codex-home/sessions/2026/10/19");
    fs::create_dir_all(&dir).unwrap();
    let older = dir.join("rollout-old.jsonl");
    fs::write(&older, "{\"rate_limits\":{}}\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&older)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1)))
        .unwrap();
    // A premium bucket with null windows follows the last codex line; a newer rollout has only that.
    let premium = "{\"payload\":{\"rate_limits\":{\"limit_id\":\"premium\",\"primary\":null,\"secondary\":null,\"plan_type\":\"plus\"}}}\n";
    let new = dir.join("rollout-new.jsonl");
    let (soon, later) = (now() + 3600, now() + 86400);
    fs::write(&new, format!(
        "{{\"payload\":{{\"rate_limits\":{{\"primary\":{{\"used_percent\":1,\"window_minutes\":300,\"resets_at\":{soon}}}}}}}}}\n\
         {{\"payload\":{{\"rate_limits\":{{\"limit_id\":\"codex\",\"plan_type\":\"plus\",\"primary\":{{\"used_percent\":14,\"window_minutes\":300,\"resets_at\":{soon}}},\"secondary\":{{\"used_percent\":3,\"window_minutes\":10080,\"resets_at\":{later}}}}}}}}}\n\
         {{\"payload\":{{\"type\":\"other\"}}}}\n{premium}")).unwrap();
    fs::File::options()
        .write(true)
        .open(&new)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(2)))
        .unwrap();
    fs::write(dir.join("rollout-newest.jsonl"), premium).unwrap();
    let v = f.usage(true);
    assert_eq!(source(&v, "codex")["stale"], true);
    assert_eq!(source(&v, "codex")["windows"][0]["used"], 0.14);
    assert!(source(&v, "agy")["error"].is_string());
    assert_eq!(source(&v, "claude")["windows"][0]["used"], 0.36);
    // With no codex bucket anywhere, both the live and the rollout error are kept.
    fs::remove_file(&new).unwrap();
    let error = source(&f.usage(true), "codex")["error"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(error.starts_with("live read: "), "{error}");
    assert!(error.ends_with("; rollouts: no codex rate limits in recent rollouts"));
}

#[test]
fn old_rollout_windows_past_their_reset_are_unused() {
    let f = Fixture::new();
    f.script("codex", "exit 1");
    let dir = f.dir.join("codex-home/sessions/2026/10/01");
    fs::create_dir_all(&dir).unwrap();
    let line = |primary: u64, secondary: u64| {
        json!({"payload":{"rate_limits":{"limit_id":"codex","rate_limit_reached_type":"primary",
            "primary":{"used_percent":100,"window_minutes":300,"resets_at":primary},
            "secondary":{"used_percent":40,"window_minutes":10080,"resets_at":secondary}}}})
        .to_string()
    };
    let path = dir.join("rollout-old.jsonl");
    // Only the 5h window has reset: it reads 0, the weekly one keeps its use and the limit type.
    fs::write(&path, line(now() - 60, now() + 86400)).unwrap();
    let codex = source(&f.usage(true), "codex").clone();
    assert_eq!(codex["windows"][0]["used"], 0.0);
    assert_eq!(codex["windows"][0]["pace"], 0.0);
    assert_eq!(codex["windows"][1]["used"], 0.4);
    assert_eq!(codex["rate_limit_reached_type"], "primary");
    // Every window has reset: the old limit type is dropped.
    fs::write(&path, line(now() - 60, now() - 30)).unwrap();
    let codex = source(&f.usage(true), "codex").clone();
    assert_eq!(codex["windows"][1]["used"], 0.0);
    assert!(codex["rate_limit_reached_type"].is_null());
}

#[test]
fn live_codex_prefers_the_codex_bucket_by_limit_id() {
    let f = Fixture::new();
    let mut v: Value =
        serde_json::from_str(include_str!("fixtures/usage/codex-ratelimits.json")).unwrap();
    v["result"]["rateLimits"] =
        json!({"limitId":"premium","planType":"plus","primary":null,"secondary":null});
    fs::write(f.dir.join("codex.json"), v.to_string()).unwrap();
    let cx = source(&f.usage(true), "codex").clone();
    assert!(cx["error"].is_null(), "{cx}");
    assert_eq!(cx["plan_type"], "plus");
    assert_eq!(cx["windows"][0]["used"], 0.07);
    assert!(cx["stale"].is_null());
}

#[test]
fn claude_selects_seen_at_without_disclosing_secrets() {
    let f = Fixture::new();
    let mut account: Value =
        serde_json::from_str(include_str!("fixtures/usage/claude-usage-store.json")).unwrap();
    account["seenAt"] = json!(9999999999_u64);
    account["usage"]["fh"] = json!(42);
    account["accessToken"] = json!("NEVER-PRINT-THIS");
    account["organizationName"] = json!("PRIVATE-ORG");
    fs::write(f.dir.join("store/new.json"), account.to_string()).unwrap();
    fs::write(f.dir.join("store/broken.json"), "NEVER-PRINT-THIS").unwrap();
    let v = f.usage(true);
    assert_eq!(source(&v, "claude")["windows"][0]["used"], 0.42);
    let output = f.call(&["usage"]);
    for bytes in [
        output.stdout,
        fs::read(f.dir.join("state/usage.json")).unwrap(),
    ] {
        let text = String::from_utf8(bytes).unwrap();
        for secret in [
            "NEVER-PRINT-THIS",
            "PRIVATE-ORG",
            "accessToken",
            "organizationName",
        ] {
            assert!(!text.contains(secret));
        }
    }
    account["usage"]["fh"] = json!("NEVER-PRINT-THIS");
    fs::write(f.dir.join("store/new.json"), account.to_string()).unwrap();
    let v = f.usage(true);
    assert_eq!(source(&v, "claude")["error"], "invalid quota data");
    assert!(!v.to_string().contains("NEVER-PRINT-THIS"));
}

#[test]
fn statusline_cache_only_and_malformed_cache() {
    let f = Fixture::new();
    assert!(f.call(&["statusline", "line"]).stdout.is_empty());
    assert!(!f.dir.join("state/calls").exists());
    f.usage(true);
    f.script("codex", "exit 99");
    f.script("agy", "exit 99");
    let out = f.call(&["statusline", "line"]);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        // "CX 5h 7% wk 3% · AG gem 53% 3p 100% · CC 5h 36% 7d 7%\n"
        // agy: Argon and the Gemini group, fractions left; the 3p group is left out.
        // "CX 5h 7% wk 3% · AG wk 53% · CC 5h 36% 7d 7%\n"
        // The worker order since 2026-11-22; opencode is not installed here, so DS is hidden.
        // pi has no cost data here, so it is hidden.
        "AG wk 53% · CX 5h 7% wk 3% · CC 5h 36% 7d 7%\n"
    );
    assert_eq!(
        fs::read_to_string(f.dir.join("state/calls"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    fs::write(f.dir.join("state/usage.json"), "malformed").unwrap();
    assert!(f.call(&["statusline", "line"]).stdout.is_empty());
}

#[test]
fn pro_plan_buckets_in_usage_statusline_and_hint() {
    let f = Fixture::new();
    fs::write(
        f.dir.join("agy.json"),
        include_str!("fixtures/usage/agy-usage-pro.json"),
    )
    .unwrap();
    let snapshot = f.usage(true);
    let ids: Vec<_> = source(&snapshot, "agy")["windows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["window"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        ids,
        ["gemini-argon-wtu-weekly", "gemini-5h", "gemini-weekly", "3p-5h", "3p-weekly"]
    );
    let line = String::from_utf8(f.call(&["statusline", "line"]).stdout).unwrap();
    // assert!(line.contains(" · AG argon 75% 5h 40% wk 90% · "), "{line}");
    assert!(line.starts_with("AG argon 75% 5h 40% wk 90% · "), "{line}");
    let table = String::from_utf8(f.call(&["usage"]).stdout).unwrap();
    for part in ["argon wk 75% left", "gemini 5h 40% left", "gemini wk 90% left", "claude+gpt 5h 100% left"] {
        assert!(table.contains(part), "{part}: {table}");
    }
    // Codex and Copilot out of quota leave the agy line and its hint intact.
    let mut snapshot = snapshot;
    for agent in snapshot["agents"].as_array_mut().unwrap() {
        match agent["agent"].as_str().unwrap() {
            "codex" => {
                agent["error"] = json!("You've hit your usage limit.");
                agent["exhausted"] = json!(true);
            }
            "copilot" => agent["error"] = json!("copilot unavailable: subscription ended"),
            _ => {}
        }
    }
    fs::write(f.dir.join("state/usage.json"), snapshot.to_string()).unwrap();
    let hint = String::from_utf8(f.call(&["statusline", "hint"]).stdout).unwrap();
    assert!(hint.contains("AG argon 75% 5h 40% wk 90%"), "{hint}");
    assert!(hint.trim_end().ends_with("baton:agy first"), "{hint}");
}

#[test]
fn statusline_hint_names_the_first_eligible_worker() {
    let f = Fixture::new();
    let mut snapshot = f.usage(true);
    let hint = |snapshot: &Value| {
        fs::write(f.dir.join("state/usage.json"), snapshot.to_string()).unwrap();
        let out = String::from_utf8(f.call(&["statusline", "hint"]).stdout).unwrap();
        out.rsplit_once(": ").unwrap().1.trim_end().to_string()
    };
    // assert_eq!(hint(&snapshot), "baton:codex first");
    // agy first whenever eligible (2026-11-22); opencode is not installed here.
    assert_eq!(hint(&snapshot), "baton:agy first");
    for agent in snapshot["agents"].as_array_mut().unwrap() {
        if agent["agent"] == "agy" {
            agent["error"] = json!("quota reached");
        }
    }
    assert_eq!(hint(&snapshot), "baton:codex first");
    for agent in snapshot["agents"].as_array_mut().unwrap() {
        match agent["agent"].as_str().unwrap() {
            // 5h window 99% used: 25k tokens left, below 1.5 × the 120k D2 cost.
            "codex" => agent["windows"][0]["used"] = json!(0.99),
            "agy" => agent["error"] = json!("quota reached"),
            _ => {}
        }
    }
    assert_eq!(hint(&snapshot), "baton:copilot first (read-only)");
    for agent in snapshot["agents"].as_array_mut().unwrap() {
        if agent["agent"] == "copilot" {
            agent["remaining"] = json!(20);
        }
    }
    assert_eq!(
        hint(&snapshot),
        "workers exhausted; keep the work with the lead"
    );
}

#[test]
fn subagent_explicit_time_matching_claims_and_ignored_rows() {
    let f = Fixture::new();
    f.usage(true);
    let id = "t-20261019-120000-abcd";
    let ag = "t-20261019-120001-0001";
    let cx = "t-20261019-120002-0002";
    f.task(id, "codex", 1000);
    f.task(ag, "agy", 1001);
    f.task(cx, "codex", 1002);
    let input = json!({"tasks":[
        {"id":"ignored","agentType":"other","description":id},
        {"id":"time","agentType":"codex","startTime":1000000},
        {"id":"label","agentType":"baton:codex","label":format!("Run {id}")},
        {"id":"agy","agentType":"agy","startTime":1000000},
        {"id":"duplicate","agentType":"baton:agy","startTime":1000000},
        {"id":"old","agentType":"codex","startTime":2000000}
    ]});
    let out = f.input(&input.to_string());
    let rows: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["id"], "time");
    assert_eq!(rows[1]["id"], "label");
    assert_eq!(rows[2]["id"], "agy");
    assert_eq!(
        rows[0]["content"],
        "codex · medium · 3 files · 9 cmds · tests 12/14 · 80k tok · 5h 7% · wk 3%"
    );
    let description = json!({"tasks":[{"id":"desc","agentType":"baton:codex","description":format!("baton {id} now")} ]});
    assert!(!f.input(&description.to_string()).stdout.is_empty());
    for bad in [
        "{",
        "{}",
        "[]",
        "{\"tasks\":{}}",
        "{\"tasks\":[{\"agentType\":\"codex\"}]}",
    ] {
        assert!(f.input(bad).stdout.is_empty());
    }
    // Even a late malformed row must not produce a partial response.
    assert!(f.input(&json!({"tasks":[{"id":"ok","agentType":"codex","description":id},{"agentType":"codex"}]}).to_string()).stdout.is_empty());
}

#[test]
fn subagent_start_time_boundaries_recent_limit_and_unknown_parts() {
    let f = Fixture::new();
    f.task("t-20261019-120000-abcd", "codex", 1000);
    for (start, matched) in [
        (1005000, true),
        (1005001, false),
        (400000, true),
        (399999, false),
    ] {
        let input = json!({"tasks":[{"id":"row","agentType":"codex","startTime":start}]});
        assert_eq!(
            !f.input(&input.to_string()).stdout.is_empty(),
            matched,
            "start {start}"
        );
    }
    // The handler inspects at most the newest 20 candidates.
    for n in 0..20 {
        f.task(&format!("t-20261019-130000-{n:04x}"), "agy", 1000);
    }
    assert!(f
        .input(&json!({"tasks":[{"id":"row","agentType":"codex","startTime":1000000}]}).to_string())
        .stdout
        .is_empty());
    let id = "t-20261019-140000-abcd";
    f.task(id, "codex", 1000);
    fs::write(
        f.dir.join("state/tasks").join(id).join("status.json"),
        json!({"task":id,"agent":"codex"}).to_string(),
    )
    .unwrap();
    let out =
        f.input(&json!({"tasks":[{"id":"row","agentType":"codex","description":id}]}).to_string());
    let row: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["content"], "codex");
}

#[test]
fn quick_doctor_is_silent_or_names_missing_without_spawning() {
    let f = Fixture::new();
    f.script("codex", "echo spawned > \"$HOME/spawned\"");
    f.script("agy", "echo spawned > \"$HOME/spawned\"");
    assert!(f.call(&["doctor", "--quick"]).stdout.is_empty());
    assert!(!f.dir.join("spawned").exists());
    fs::remove_file(f.dir.join("bin/agy")).unwrap();
    let out = f
        .command()
        .env_remove("BATON_AGY")
        .args(["doctor", "--quick"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "baton doctor: missing agy on PATH\n"
    );
    fs::write(f.dir.join("not-a-dir"), "").unwrap();
    let out = f
        .command()
        .env("BATON_HOME", f.dir.join("not-a-dir/child"))
        .args(["doctor", "--quick"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("writable BATON_HOME"));
}

#[test]
fn quick_doctor_starts_one_background_sync_per_plugin_change() {
    let f = Fixture::new();
    let plugins = f.dir.join(".claude/plugins");
    fs::create_dir_all(&plugins).unwrap();
    fs::write(plugins.join("installed_plugins.json"), r#"{"plugins":{}}"#).unwrap();
    let quick = || String::from_utf8(f.call(&["doctor", "--quick"]).stdout).unwrap();
    // assert!(quick().contains("syncing them to Codex and agy in the background"));
    assert!(quick().contains("syncing them to the other CLIs in the background"));
    assert_eq!(
        fs::read_to_string(f.dir.join("state/synced_plugins.json")).unwrap(),
        r#"{"plugins":{}}"#
    );
    // Unchanged inventory: no second sync.
    assert!(quick().is_empty());
    fs::write(plugins.join("installed_plugins.json"), r#"{"plugins":{"x@m":[]}}"#).unwrap();
    assert!(!quick().is_empty());
    assert!(f
        .command()
        .env("BATON_NO_AUTO_SYNC", "1")
        .args(["doctor", "--quick"])
        .output()
        .unwrap()
        .stdout
        .is_empty());
}

#[test]
fn doctor_scan_nested_help_skips_help_and_stops_at_depth_three() {
    let f = Fixture::new();
    for agent in ["codex", "agy", "claude", "copilot"] {
        f.script(agent, r#"case "$*" in
--version) echo fake-version ;;
--help) echo 'Commands:'; echo '  first  First command'; echo '    Wrapped description'; echo '  help   Show help'; echo '  Options:'; echo '  --flag x' ;;
'first --help') echo 'Available subcommands:'; echo '  nested  Nested command' ;;
'first nested --help') echo 'Commands:'; echo '  third Third level' ;;
'first nested third --help') echo 'Commands:'; echo '  fourth Too deep' ;;
*) exit 1 ;;
esac
"#);
    }
    let dir = f.dir.join("scan");
    let out = f
        .command()
        .args(["doctor", "--scan", "--out"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let versions = fs::read_to_string(dir.join("versions.txt")).unwrap();
    for agent in ["codex", "agy", "claude", "copilot"] {
        assert!(versions.contains(&format!("{agent}: fake-version")));
        for tail in ["", "_first", "_first_nested", "_first_nested_third"] {
            assert!(dir.join(agent).join(format!("{agent}{tail}.txt")).exists());
        }
        assert_eq!(fs::read_dir(dir.join(agent)).unwrap().count(), 4);
    }
}

#[test]
fn full_doctor_auth_presence_hooks_versions_and_usage() {
    let f = Fixture::new();
    // Versions and usage share fake executables; no installed user CLIs are reachable.
    for (agent, fixture) in [("codex", "codex.json"), ("agy", "agy.json")] {
        let old = fs::read_to_string(f.dir.join("bin").join(agent)).unwrap();
        f.script(
            agent,
            &format!(
                "if [ \"$1\" = --version ]; then echo fake-{agent}; exit 0; fi\n{}",
                old.strip_prefix("#!/bin/sh\n").unwrap()
            ),
        );
        assert!(f.dir.join(fixture).exists());
    }
    f.script("copilot", "echo fake-copilot");
    fs::create_dir_all(f.dir.join(".codex")).unwrap();
    fs::write(
        f.dir.join(".codex/auth.json"),
        "do-not-read-auth-invalid-json",
    )
    .unwrap();
    fs::create_dir_all(f.dir.join(".gemini/config")).unwrap();
    fs::write(
        f.dir.join(".gemini/config/hooks.json"),
        json!({"test-hook":{"enabled":true,"PreInvocation":[{"command":"secret-command"}]}})
            .to_string(),
    )
    .unwrap();
    let text = String::from_utf8(f.call(&["doctor"]).stdout).unwrap();
    for expected in [
        concat!("baton: ", env!("CARGO_PKG_VERSION")),
        "fake-codex",
        "fake-agy",
        "fake-copilot",
        "claude: not installed",
        "auth.json: present",
        "test-hook",
        "run on every worker call",
        "plus",
        "gemini",
        "36% used",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    assert!(!text.contains("secret-command"));
    assert!(!text.contains("do-not-read-auth"));
}

#[test]
fn exhausted_source_survives_cache_expiry_until_explicit_refresh() {
    let f = Fixture::new();
    let mut snapshot = f.usage(true);
    snapshot["fetched_at"] = json!(0);
    let codex = snapshot["agents"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|s| s["agent"] == "codex")
        .unwrap();
    codex["exhausted"] = json!(true);
    codex["error"] = json!("usage limit reached");
    fs::write(f.dir.join("state/usage.json"), snapshot.to_string()).unwrap();
    let cached = f.usage(false);
    assert_eq!(source(&cached, "codex")["error"], "usage limit reached");
    assert_eq!(source(&cached, "codex")["exhausted"], true);
    let refreshed = f.usage(true);
    assert!(source(&refreshed, "codex")["error"].is_null());
    assert!(source(&refreshed, "codex")["exhausted"].is_null());
}

#[test]
fn claude_exhausted_clears_automatically_when_window_rolls_over() {
    let f = Fixture::new();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let old_reset = now - 60;
    let new_reset = now + 18_000;
    let weekly_reset = now + 200_000;
    let store_path = f.dir.join("store/account.json");
    // 1. Seed a freshly-exhausted Claude 5h window whose reset time just passed (within 300s cache TTL).
    let mut snapshot = f.usage(true);
    snapshot["fetched_at"] = json!(old_reset - 30);
    let claude = snapshot["agents"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|s| s["agent"] == "claude")
        .unwrap();
    claude["exhausted"] = json!(true);
    claude["error"] = json!("You've hit your 5-hour limit");
    claude["windows"] = json!([
        {"agent": "claude", "window": "5h", "used": 0.99, "resets_at": old_reset, "window_secs": 18000, "pace": 1.0},
        {"agent": "claude", "window": "7d", "used": 0.46, "resets_at": weekly_reset, "window_secs": 604800, "pace": 0.8}
    ]);
    fs::write(f.dir.join("state/usage.json"), snapshot.to_string()).unwrap();

    // 2. Live store rolls 5h forward, while 7d is STILL at 99% -> must keep exhausted mark.
    fs::write(
        &store_path,
        json!({
            "organizationName": "Example Org",
            "seenAt": now,
            "usage": {"fh": 4, "fh_reset": new_reset, "sd": 99, "sd_reset": weekly_reset, "fetched_at": now}
        })
        .to_string(),
    )
    .unwrap();
    let still_capped = f.usage(false);
    assert_eq!(source(&still_capped, "claude")["exhausted"], true);

    // 3. Re-seed pre-reset exhausted cache, now with 7d at 47% -> non-refresh read bypasses TTL and clears exhausted.
    fs::write(f.dir.join("state/usage.json"), snapshot.to_string()).unwrap();
    fs::write(
        &store_path,
        json!({
            "organizationName": "Example Org",
            "seenAt": now,
            "usage": {"fh": 4, "fh_reset": new_reset, "sd": 47, "sd_reset": weekly_reset, "fetched_at": now}
        })
        .to_string(),
    )
    .unwrap();
    let recovered = f.usage(false);
    assert!(source(&recovered, "claude")["exhausted"].is_null());
    assert!(source(&recovered, "claude")["error"].is_null());
    assert!((source(&recovered, "claude")["windows"][0]["used"].as_f64().unwrap() - 0.04).abs() < 1e-6);
}

#[test]
fn copilot_gh_failure_and_missing_binary_are_isolated() {
    let f = Fixture::new();
    f.script("gh", "exit 1");
    let snapshot = f.usage(true);
    assert!(source(&snapshot, "copilot")["error"].is_string());
    assert!(source(&snapshot, "codex")["error"].is_null());
    fs::remove_file(f.dir.join("bin/gh")).unwrap();
    let snapshot = f.usage(true);
    assert!(source(&snapshot, "copilot")["error"]
        .as_str()
        .unwrap()
        .contains("gh unavailable"));
    assert!(source(&snapshot, "agy")["error"].is_null());
}

#[test]
fn copilot_subagent_matches_task_and_shows_premium_requests() {
    let f = Fixture::new();
    let id = "t-20261024-120000-abcd";
    f.task(id, "copilot", 1000);
    let status = f.dir.join("state/tasks").join(id).join("status.json");
    fs::write(
        &status,
        json!({"task":id,"agent":"copilot","effort":"low","tokens":{"premium_requests":1}})
            .to_string(),
    )
    .unwrap();
    for name in ["copilot", "baton:copilot"] {
        let out =
            f.input(&json!({"tasks":[{"id":"cp","agentType":name,"description":id}]}).to_string());
        let row: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(row["content"], "copilot · low · 1 premium request");
    }
}

#[test]
fn statusline_hint_excludes_caller_and_subagent_recognizes_claude() {
    let f = Fixture::new();
    let mut snapshot = f.usage(true);
    let hint_with = |snapshot: &Value, env_key: &str, env_val: &str| {
        fs::write(f.dir.join("state/usage.json"), snapshot.to_string()).unwrap();
        let out = f
            .command()
            .env(env_key, env_val)
            .args(["statusline", "hint"])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout)
            .unwrap()
            .rsplit_once(": ")
            .unwrap()
            .1
            .trim_end()
            .to_string()
    };
    // From agy: self-excludes agy and recommends claude while CC has quota.
    assert_eq!(hint_with(&snapshot, "ANTIGRAVITY_AGENT", "1"), "baton:claude first");
    // From codex: self-excludes codex and recommends agy.
    assert_eq!(hint_with(&snapshot, "CODEX_THREAD_ID", "th-1"), "baton:agy first");
    // When Claude 7d is exhausted (100% used), agy falls through to codex.
    for agent in snapshot["agents"].as_array_mut().unwrap() {
        if agent["agent"] == "claude" {
            agent["windows"][1]["used"] = json!(1.0);
        }
    }
    assert_eq!(hint_with(&snapshot, "ANTIGRAVITY_AGENT", "1"), "baton:codex first");

    // Subagent statusline recognizes baton:claude and claude relay rows.
    let id = "t-20261213-120000-abcd";
    f.task(id, "claude", 1000);
    for name in ["claude", "baton:claude"] {
        let out = f.input(
            &json!({"tasks":[{"id":"cc","agentType":name,"description":id}]}).to_string(),
        );
        let row: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(
            row["content"].as_str().unwrap().starts_with("claude · medium · 3 files"),
            "{row}"
        );
    }
}

const BRIEF: &str = "## Goal\nBuild it\n## Files\n- `src/**`\n## Forbidden\nNone\n## Acceptance\n```sh\ntrue\n```\n";

/// Worker limits whose windows are still open, so a cached read stays valid.
fn open_windows(f: &Fixture) {
    for (file, dates) in [
        ("agy.json", ["2026-10-26T12:50:34Z", "2026-10-26T14:01:20Z"]),
        ("codex.json", ["1792432873", "1792957281"]),
        ("copilot.json", ["2026-11-01", "2026-11-01"]),
    ] {
        let mut text = fs::read_to_string(f.dir.join(file)).unwrap();
        for date in dates {
            let open = match date.len() {
                10 if date.contains('-') => "2099-01-01",
                10 => "4070908800",
                _ => "2099-01-01T00:00:00Z",
            };
            text = text.replace(date, open);
        }
        fs::write(f.dir.join(file), text).unwrap();
    }
    let account = json!({"seenAt": now(), "usage": {"fh": 36, "fh_reset": now() + 9000, "sd": 7, "sd_reset": now() + 90000, "fetched_at": now()}});
    fs::write(f.dir.join("store/account.json"), account.to_string()).unwrap();
    fs::write(f.dir.join("brief.md"), BRIEF).unwrap();
}

fn route(f: &Fixture, caller: &str) -> Value {
    let brief = f.dir.join("brief.md");
    let args = ["route", "--caller", caller, "--brief", brief.to_str().unwrap(), "--json"];
    serde_json::from_slice(&f.call(&args).stdout).unwrap()
}

fn age(f: &Fixture, secs: u64) {
    let path = f.dir.join("state/usage.json");
    let mut cache: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    cache["fetched_at"] = json!(now() - secs);
    fs::write(path, cache.to_string()).unwrap();
}

#[test]
fn a_full_claude_account_does_not_block_another() {
    let f = Fixture::new();
    open_windows(&f);
    let account = |name: &str, used: u64| {
        let dir = f.dir.join(name);
        fs::create_dir_all(dir.join("usage-accounts")).unwrap();
        let usage = json!({"seenAt": now(), "usage": {"fh": used, "fh_reset": now() + 9000, "sd": 10, "sd_reset": now() + 90000, "fetched_at": now()}});
        fs::write(dir.join("usage-accounts/a.json"), usage.to_string()).unwrap();
        dir
    };
    let (full, free) = (account("full", 100), account("free", 3));
    let call = |dir: &PathBuf, args: &[&str]| {
        let mut c = f.command();
        c.env_remove("BATON_CLAUDE_STORE").env("CLAUDE_CONFIG_DIR", dir);
        let out = c.args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let brief = f.dir.join("brief.md");
    let choice = |dir: &PathBuf| {
        let args = ["route", "--caller", "agy", "--brief", brief.to_str().unwrap(), "--json"];
        let routing: Value = serde_json::from_str(&call(dir, &args)).unwrap();
        routing["choice"]["agent"].as_str().unwrap().to_string()
    };
    call(&full, &["usage", "--refresh"]);
    assert_eq!(choice(&full), "codex");
    assert!(call(&full, &["statusline", "line"]).contains("CC 5h 100%"));
    // The other account: no borrowed numbers, and its own from the next read.
    assert!(!call(&free, &["statusline", "line"]).contains("CC"));
    assert_eq!(choice(&free), "claude");
    assert!(call(&free, &["statusline", "line"]).contains("CC 5h 3%"));
    assert_eq!(choice(&full), "codex");
    // The switches read only the local Claude store, not the workers again.
    let calls = fs::read_to_string(f.dir.join("state/calls")).unwrap();
    assert_eq!(calls.lines().count(), 2);
}

#[test]
fn a_failed_read_keeps_the_last_good_numbers_with_their_age() {
    let f = Fixture::new();
    open_windows(&f);
    f.usage(true);
    assert_eq!(route(&f, "claude")["choice"]["agent"], "agy");
    f.script("agy", "exit 1");
    age(&f, 1500);
    let kept = source(&f.usage(false), "agy").clone();
    assert!(kept["error"].is_null(), "{kept}");
    assert_eq!(kept["stale"], true);
    assert_eq!(kept["read_error"], "command failed");
    assert!(now() - kept["fetched_at"].as_u64().unwrap() >= 1500);
    assert_eq!(kept["windows"].as_array().unwrap().len(), 2);
    assert_eq!(route(&f, "claude")["choice"]["agent"], "agy");
    let table = String::from_utf8(f.call(&["usage"]).stdout).unwrap();
    assert!(table.contains("[25 min old: command failed]"), "{table}");
    // A second failure keeps the first age.
    age(&f, 400);
    let kept = source(&f.usage(false), "agy").clone();
    assert!(now() - kept["fetched_at"].as_u64().unwrap() >= 1500, "{kept}");
    // Numbers older than five hours say nothing.
    let path = f.dir.join("state/usage.json");
    let mut cache: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for agent in cache["agents"].as_array_mut().unwrap() {
        if agent["agent"] == "agy" {
            agent["fetched_at"] = json!(now() - 5 * 3600);
        }
    }
    fs::write(&path, cache.to_string()).unwrap();
    assert_eq!(source(&f.usage(true), "agy")["error"], "command failed");
    assert_ne!(route(&f, "claude")["choice"]["agent"], "agy");
}

#[test]
fn routing_retries_a_failed_read_after_five_minutes() {
    let f = Fixture::new();
    open_windows(&f);
    let working = fs::read_to_string(f.dir.join("bin/agy")).unwrap();
    f.script("agy", "exit 1");
    f.usage(true);
    f.script("agy", working.strip_prefix("#!/bin/sh\n").unwrap());
    assert_ne!(route(&f, "claude")["choice"]["agent"], "agy");
    age(&f, 400);
    assert_eq!(route(&f, "claude")["choice"]["agent"], "agy");
}

#[test]
fn a_lost_codex_login_is_named_and_never_routed() {
    let f = Fixture::new();
    open_windows(&f);
    // agy is out, so codex is next in line.
    f.script("agy", "exit 1");
    let limits = fs::read_to_string(f.dir.join("codex.json")).unwrap();
    // Good numbers in an old rollout say nothing about the login.
    let dir = f.dir.join("codex-home/sessions/2026/12/01");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("rollout-old.jsonl"), json!({"payload":{"rate_limits":{"limit_id":"codex","primary":{"used_percent":1,"window_minutes":300,"resets_at":now() + 3600}}}}).to_string()).unwrap();
    let fix = "run `codex logout`, then `codex login`";
    for message in [
        "failed to fetch codex rate limits: Your access token could not be refreshed. Please log out and sign in again.",
        "codex account authentication required to read rate limits",
        "failed to fetch codex rate limits: GET failed: 401 Unauthorized",
    ] {
        fs::write(f.dir.join("codex.json"), json!({"id":2,"error":{"code":-32603,"message":message}}).to_string()).unwrap();
        let codex = source(&f.usage(true), "codex").clone();
        assert!(codex["error"].as_str().unwrap().contains(fix), "{codex}");
        assert!(codex["windows"].is_null());
        let routing = route(&f, "claude");
        assert_ne!(routing["choice"]["agent"], "codex");
        let skipped = routing["candidates"].as_array().unwrap().iter().find(|c| c["agent"] == "codex").unwrap()["skipped"].clone();
        assert!(skipped.as_str().unwrap().contains(fix), "{skipped}");
        assert!(String::from_utf8(f.call(&["doctor"]).stdout).unwrap().contains(fix));
    }
    // No answer from Codex does not bring it back: only a live read does.
    let live = fs::read_to_string(f.dir.join("bin/codex")).unwrap();
    f.script("codex", "exit 1");
    assert!(source(&f.usage(true), "codex")["error"].as_str().unwrap().contains(fix));
    f.script("codex", live.strip_prefix("#!/bin/sh\n").unwrap());
    fs::write(f.dir.join("codex.json"), limits).unwrap();
    // A failed run's mark goes the same way, without --refresh.
    let path = f.dir.join("state/usage.json");
    let mut cache: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for agent in cache["agents"].as_array_mut().unwrap() {
        if agent["agent"] == "codex" {
            agent["exhausted"] = json!(true);
        }
    }
    fs::write(&path, cache.to_string()).unwrap();
    age(&f, 400);
    assert_eq!(route(&f, "claude")["choice"]["agent"], "codex");
}

#[test]
fn a_codex_api_key_is_not_a_lost_login() {
    let f = Fixture::new();
    open_windows(&f);
    let answer = |message: &str| {
        let answer = json!({"id":2,"error":{"code":-32600,"message":message}});
        fs::write(f.dir.join("codex.json"), answer.to_string()).unwrap();
        source(&f.usage(true), "codex").clone()
    };
    let lost = answer("codex account authentication required to read rate limits");
    assert!(lost["error"].as_str().unwrap().contains("codex logout"), "{lost}");
    // The answer of codex 0.171 after `codex login` with a key: it works, but has no limits to read.
    let key = answer("chatgpt authentication required to read rate limits");
    assert!(key["error"].is_null(), "{key}");
    assert_eq!(key["plan_type"], "api key");
    assert!(!String::from_utf8(f.call(&["doctor"]).stdout).unwrap().contains("codex logout"));
}

#[test]
fn a_codex_limit_ends_when_the_login_changes_between_chatgpt_and_an_api_key() {
    let f = Fixture::new();
    open_windows(&f);
    let chatgpt = fs::read_to_string(f.dir.join("codex.json")).unwrap();
    let key = json!({"id":2,"error":{"code":-32600,"message":"chatgpt authentication required to read rate limits"}}).to_string();
    let cache = f.dir.join("state/usage.json");
    // The mark that a run leaves when it reaches a limit.
    let mark = || {
        let mut v: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
        for agent in v["agents"].as_array_mut().unwrap() {
            if agent["agent"] == "codex" {
                agent["exhausted"] = json!(true);
                agent["error"] = json!("You've hit your usage limit.");
            }
        }
        fs::write(&cache, v.to_string()).unwrap();
    };
    let next_read = |answer: &str| {
        fs::write(f.dir.join("codex.json"), answer).unwrap();
        age(&f, 400);
        source(&f.usage(false), "codex").clone()
    };
    for (old, new) in [(&chatgpt, &key), (&key, &chatgpt)] {
        fs::write(f.dir.join("codex.json"), old).unwrap();
        f.usage(true);
        mark();
        assert_eq!(next_read(old)["exhausted"], true);
        let codex = next_read(new);
        assert!(codex["error"].is_null(), "{codex}");
        assert_ne!(codex["exhausted"], true);
    }
}

#[test]
fn a_codex_that_does_not_start_is_reported_as_missing() {
    let f = Fixture::new();
    // Good numbers in an old rollout do not make it run.
    let dir = f.dir.join("codex-home/sessions/2026/12/01");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("rollout-old.jsonl"), json!({"payload":{"rate_limits":{"limit_id":"codex","primary":{"used_percent":1,"window_minutes":300,"resets_at":now() + 3600}}}}).to_string()).unwrap();
    fs::remove_file(f.dir.join("bin/codex")).unwrap();
    let codex = source(&f.usage(true), "codex").clone();
    assert_eq!(codex["error"], "codex is not installed or cannot be started");
}
