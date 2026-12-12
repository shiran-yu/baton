use crate::{
    brief::{self, Brief},
    ledger::{self, Entry},
    quota::Usage,
    Error, Res,
};
use serde::Serialize;

pub const TYPES: [&str; 8] = [
    "implement",
    "refactor",
    "bugfix",
    "test",
    "docs",
    "mechanical",
    "review",
    "research",
];
// 2026-11-02T00:00:00Z. The clock is an explicit routing input.
#[allow(dead_code)] // unused while agy's Claude route is commented out (2026-11-12)
pub const THIRD_PARTY_CUTOFF: u64 = 1_793_577_600;

#[derive(Debug, Serialize)]
pub struct Classification {
    #[serde(rename = "type")]
    pub task_type: String,
    pub difficulty: u8,
    pub risky: bool,
}

pub fn classify(
    brief: &Brief,
    task_type: Option<&str>,
    difficulty: Option<u8>,
) -> Res<Classification> {
    if task_type.is_some_and(|t| !TYPES.contains(&t)) {
        return Err(Error::usage("invalid --type"));
    }
    if difficulty.is_some_and(|d| !(1..=4).contains(&d)) {
        return Err(Error::usage("--difficulty must be 1 through 4"));
    }
    let headline = brief
        .title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| {
            let end = brief
                .goal
                .char_indices()
                .find_map(|(i, c)| {
                    (matches!(c, '.' | '!' | '?')
                        && brief.goal[i + c.len_utf8()..]
                            .chars()
                            .next()
                            .is_none_or(char::is_whitespace))
                    .then_some(i + c.len_utf8())
                })
                .unwrap_or(brief.goal.len());
            &brief.goal[..end]
        });
    let rules: &[(&str, &[&str])] = &[
        ("bugfix", &["fix", "bug", "crash"]),
        (
            "mechanical",
            &["rename", "move", "format", "bump", "replace"],
        ),
        (
            "docs",
            &[
                "doc",
                "docs",
                "document",
                "documentation",
                "readme",
                "comment",
            ],
        ),
        ("test", &["test", "tests", "coverage"]),
        ("refactor", &["refactor", "extract", "split"]),
        ("review", &["review", "audit"]),
        ("research", &["investigate", "explain", "find"]),
    ];
    let words = |text: &str| -> Vec<String> {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(String::from)
            .collect()
    };
    let primary = words(headline);
    let context = words(&brief.text);
    let candidates: Vec<_> = rules
        .iter()
        .filter(|(_, keys)| primary.iter().any(|w| keys.contains(&w.as_str())))
        .collect();
    let inferred = if candidates.len() > 1 {
        candidates
            .iter()
            .max_by_key(|(_, keys)| {
                context
                    .iter()
                    .filter(|w| keys.contains(&w.as_str()))
                    .count()
            })
            .map(|r| r.0)
            .unwrap_or("implement")
    } else if let Some(rule) = candidates.first() {
        rule.0
    } else {
        "implement"
    };
    let task_type = task_type.unwrap_or(inferred).to_string();
    let mut d = 2_i32;
    // A wide scope or a very long goal makes a first-pass success less likely. One or two
    // recursive globs (`src/**`, `tests/**`) are an ordinary scope, and a detailed goal with
    // acceptance commands is a well-specified task, so the thresholds are generous.
    if brief.files.len() > 6 || brief.files.iter().filter(|p| p.contains("**")).count() > 2 {
        d += 1;
    }
    if brief.goal.split_whitespace().count() > 300 {
        d += 1;
    }
    if ["mechanical", "docs"].contains(&task_type.as_str()) {
        d -= 1;
    }
    if brief.commands.is_empty() {
        d = 4;
    }
    Ok(Classification {
        task_type,
        difficulty: difficulty.unwrap_or(d.clamp(1, 4) as u8),
        risky: brief::lint(&brief.text).is_err(),
    })
}

pub fn posterior(agent: &str, task_type: &str, difficulty: u8, history: &[Entry]) -> (f64, usize) {
    // Research has no measured prior yet; use the neutral Beta(2, 2).
    let (a, b) = match (agent, task_type) {
        ("codex", "implement" | "refactor" | "bugfix" | "test" | "docs" | "mechanical") => {
            (3.0, 1.0)
        }
        ("codex", "review") => (2.0, 1.0),
        ("agy", "docs" | "mechanical") => (3.0, 1.0),
        ("agy", "implement" | "refactor" | "bugfix") if difficulty <= 2 => (1.5, 2.0),
        ("agy", "implement" | "refactor" | "bugfix") => (1.0, 3.0),
        _ => (2.0, 2.0),
    };
    let entries: Vec<_> = history
        .iter()
        .filter(|e| {
            e.agent == agent && e.task_type == task_type && e.difficulty == Some(difficulty)
        })
        .collect();
    let successes = entries.iter().filter(|e| e.first_pass()).count();
    (
        (successes as f64 + a) / (entries.len() as f64 + a + b),
        entries.len(),
    )
}

#[derive(Clone, Debug, Serialize)]
pub struct Candidate {
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub score: Option<f64>,
    pub p: Option<f64>,
    pub runs: usize,
    pub cost: Option<f64>,
    pub remaining: Option<f64>,
    pub window: Option<String>,
    pub pace: Option<f64>,
    pub skipped: Option<String>,
    pub reason: String,
}
#[derive(Serialize)]
pub struct Routing {
    pub choice: Candidate,
    pub runner_up: Option<Candidate>,
    pub candidates: Vec<Candidate>,
}

fn lead(reason: &str) -> Candidate {
    Candidate {
        agent: "claude".into(),
        model: None,
        effort: None,
        score: None,
        p: None,
        runs: 0,
        cost: None,
        remaining: None,
        window: None,
        pace: None,
        skipped: None,
        reason: reason.into(),
    }
}

pub fn hard_rule(class: &Classification, brief: &Brief) -> Option<&'static str> {
    if class.risky {
        Some("risky brief; keep with the lead")
    } else if brief.commands.is_empty() {
        Some("no acceptance commands; keep with the lead")
    } else if class.difficulty == 4 {
        Some("D4 task; keep with the lead")
    } else {
        None
    }
}

// Expected cost with no history: tokens, or premium requests for copilot.
fn default_cost(agent: &str, d: u8) -> f64 {
    match agent {
        "copilot" => 1.0,
        "codex" => [60_000.0, 120_000.0, 250_000.0, 400_000.0][(d - 1) as usize],
        _ => [20_000.0, 40_000.0, 80_000.0, 150_000.0][(d - 1) as usize],
    }
}

// The eligibility rule: why a worker with this quota cannot take a task of this cost.
pub fn short(agent: &str, remaining: f64, cost: f64) -> Option<&'static str> {
    if agent == "copilot" && remaining <= crate::copilot::floor() {
        Some("copilot premium quota at or below floor")
    } else if remaining < 1.5 * cost || remaining <= 0.0 {
        Some("remaining quota below 1.5 × expected cost")
    } else {
        None
    }
}

/// Whether the cached quota lets agy run `model` on a task of difficulty `d`, by the tightest
/// bucket metering it. With no cached agy usage at all the policy's first choice stands.
pub fn agy_allowed(usage: &Usage, model: &str, d: u8) -> bool {
    match usage.quota("agy", model) {
        Ok(q) => short("agy", q.remaining, default_cost("agy", d)).is_none(),
        Err(_) => usage.source("agy").is_null(),
    }
}

/// Whether every bucket metering `model` has at least agy::BALANCE of its window left (2026-12-05).
/// With no cached agy usage at all, as for `agy_allowed`, the chain's order stands.
pub fn agy_balanced(usage: &Usage, model: &str) -> bool {
    match usage.quota("agy", model) {
        Ok(q) => q.remaining >= crate::agy::BALANCE * crate::quota::BUDGET,
        Err(_) => usage.source("agy").is_null(),
    }
}

/// The user's worker order (2026-11-22): agy, then opencode (free DeepSeek), then Codex (free
/// plan, no credit), then Copilot (premium requests).
/// pi (step-5 on the research credit relay, any repo but qmri/FlowQmap since 2026-12-11) comes first since 2026-12-10 (user: use the grant
/// as much as possible, in edit and read mode, at every difficulty).
pub fn priority(agent: &str) -> u8 {
    match agent {
        "pi" => 0,
        "agy" => 1,
        "opencode" => 2,
        "codex" => 3,
        "copilot" => 4,
        _ => 5,
    }
}

/// Prompt-hook advice from cached quota: the first worker eligible for a default D2 task.
pub fn hint(usage: &Usage) -> String {
    hint_in(usage, crate::pi::PI_ROUTED && crate::pi::here())
}

/// `pi_here`: the current repository may go to pi (pi::guard).
pub fn hint_in(usage: &Usage, pi_here: bool) -> String {
    if pi_here && usage.quota("pi", "").is_ok() {
        return "baton:pi first".into();
    }
    // for agent in ["codex", "agy", "copilot"] {
    for agent in ["agy", "opencode", "codex", "copilot"] {
        if agent == "opencode" && !crate::worker::OPENCODE_ROUTED {
            continue;
        }
        // let quota = usage.quota(agent, false);
        // agy is eligible when any model of its D2 tiers is.
        let models = if agent == "agy" {
            crate::agy::tiers("implement", 2)
        } else {
            vec![""]
        };
        let eligible = models.into_iter().any(|model| {
            usage
                .quota(agent, model)
                .is_ok_and(|q| short(agent, q.remaining, default_cost(agent, 2)).is_none())
        });
        if eligible {
            let read = if agent == "copilot" {
                " (read-only)"
            } else {
                ""
            };
            // opencode has no relay agent: the lead runs it through Bash.
            // if agent == "opencode" {
            //     return "baton run opencode first (Bash, run_in_background)".into();
            // }
            // opencode's relay agent: agents/opencode.md (2026-11-22).
            return format!("baton:{agent} first{read}");
        }
    }
    "workers exhausted; keep the work with the lead".into()
}

pub fn recommend(
    class: &Classification,
    brief: &Brief,
    history: &[Entry],
    usage: &Usage,
    // now: u64,
    _now: u64, // only agy's Claude cutoff read it (commented out 2026-11-12)
    mode: &str,
    // The brief's repository may go to pi (pi::guard); pi then leads in both modes.
    pi_here: bool,
) -> Routing {
    let hard = hard_rule(class, brief);
    // pi takes D4 and command-less briefs too (user 2026-12-10: reviews, analysis, judging at
    // every difficulty); a risky brief always stays with the lead.
    let pi_open = pi_here && crate::pi::PI_ROUTED && !class.risky;
    if let Some(reason) = hard.filter(|_| !pi_open) {
        let choice = lead(reason);
        return Routing {
            candidates: vec![choice.clone()],
            choice,
            runner_up: None,
        };
    }
    let d = class.difficulty;
    // Quota and task type pick the worker, never a weaker model or effort (user 2026-10-29).
    // agy: Claude Opus on the 3p bucket until it leaves agy, else Gemini; strongest first.
    // agy runs Gemini by default since 2026-11-12 (user); a Claude model only through --model.
    // let mut models = vec![("codex", crate::codex::MODEL, false)];
    // if now < THIRD_PARTY_CUTOFF && usage.has_third_party() {
    //     models.push(("agy", crate::agy::MODELS[0], true));
    // }
    // models.push(("agy", crate::agy::GEMINI, false));
    // agy since 2026-11-13 (user): the model policy's tiers in agy.rs, strongest first, each gated
    // by the buckets that meter it (Argon, else Hydrogen; tool work Hydrogen).
    // Since 2026-11-18 (user): Argon, then Neon, then Hydrogen, for every task.
    // let mut models = vec![("codex", crate::codex::MODEL)];
    // Codex: the strongest model the account lists, at its highest effort (2026-11-21).
    let (codex_model, codex_effort) = usage.codex_model();
    let pi_model = crate::pi::model();
    let mut models = Vec::new();
    if pi_open {
        models.push(("pi", pi_model.as_str()));
    }
    if hard.is_none() {
        models.push(("codex", codex_model.as_str()));
    }
    // for model in crate::agy::tiers(&class.task_type, d) {
    //     models.push(("agy", model));
    // }
    // Since 2026-12-05 (user): the task type's chain, its first tier with >= 25 % left in every
    // bucket metering it moved to the front (the same order `baton run agy` applies).
    let agy_chain = crate::agy::balanced(
        &crate::agy::chain(&class.task_type),
        |model| agy_allowed(usage, model, d),
        |model| agy_balanced(usage, model),
    );
    for t in agy_chain.iter().filter(|_| hard.is_none()) {
        models.push(("agy", t.model));
    }
    // opencode's free DeepSeek at max (user 2026-11-22); priority() puts it between agy and codex.
    // Retired 2026-12-10 (user): no DeepSeek; Claude, the lead, takes over when agy runs out.
    if crate::worker::OPENCODE_ROUTED && hard.is_none() {
        models.push(("opencode", crate::worker::OPENCODE_ALIAS));
    }
    if mode == "read" && d <= 2 && hard.is_none() {
        // models.push(("copilot", "auto", false));
        models.push(("copilot", "auto"));
    }
    let mut candidates = Vec::new();
    // for (agent, model, third_party) in models {
    for (agent, model) in models {
        let (p, runs) = posterior(agent, &class.task_type, d, history);
        let cost = if agent == "copilot" {
            default_cost(agent, d)
        } else {
            ledger::median(
                history
                    .iter()
                    .filter(|e| e.agent == agent && e.difficulty == Some(d))
                    .map(Entry::total_tokens)
                    .collect(),
            )
            .unwrap_or_else(|| default_cost(agent, d))
        };
        // agy's effort: the tier's own, else (None) the highest `agy models` lists, checked at run time.
        let effort = match agent {
            "agy" => agy_chain
                .iter()
                .find(|t| t.model == model)
                .and_then(|t| t.effort)
                .map(String::from),
            // "codex" => Some(crate::codex::EFFORT.into()),
            "codex" => Some(codex_effort.clone()),
            "opencode" => Some(crate::worker::OPENCODE_EFFORT.into()),
            "pi" => Some(crate::pi::EFFORT.into()),
            "copilot" => Some(["low", "medium", "high", "xhigh"][(d - 1) as usize].into()),
            _ => None,
        };
        let mut c = Candidate {
            agent: agent.into(),
            model: Some(if agent == "copilot" {
                crate::copilot::model()
            } else {
                model.into()
            }),
            effort,
            score: None,
            p: Some(p),
            runs,
            cost: Some(cost),
            remaining: None,
            window: None,
            pace: None,
            skipped: None,
            reason: String::new(),
        };
        // match usage.quota(agent, third_party) {
        match usage.quota(agent, model) {
            Err(reason) => {
                c.skipped = Some(reason.clone());
                c.reason = reason;
            }
            Ok(q) => {
                c.remaining = Some(q.remaining);
                c.window = Some(q.window.clone());
                c.pace = Some(q.pace);
                if let Some(reason) = short(agent, q.remaining, cost) {
                    c.skipped = Some(reason.into());
                } else if candidates
                    .iter()
                    .any(|o: &Candidate| o.agent == agent && o.score.is_some())
                {
                    c.skipped = Some(format!("an earlier {agent} model of the policy is eligible"));
                } else {
                    c.score = Some(
                        p * 2_f64.powi(i32::from(d) - 1) - cost / q.remaining * q.pace.max(1.0),
                    );
                }
                c.reason = format!(
                    "{} D{d}, p={p:.2} from {runs} runs, {} {} vs {} left in {}, pace {:.1}{}",
                    class.task_type,
                    compact(cost),
                    if agent == "copilot" {
                        "premium request"
                    } else {
                        "tok"
                    },
                    compact(q.remaining),
                    q.window,
                    q.pace,
                    c.skipped
                        .as_deref()
                        .map(|s| format!("; skipped: {s}"))
                        .unwrap_or_default()
                );
            }
        }
        candidates.push(c);
    }
    // Stable sorting keeps deterministic codex/Gemini/model preference on ties.
    // candidates.sort_by(|a, b| {
    //     b.score
    //         .partial_cmp(&a.score)
    //         .unwrap_or(std::cmp::Ordering::Equal)
    // });
    // Eligible first, then the user's worker priority, then score (user 2026-11-22).
    candidates.sort_by(|a, b| {
        b.score
            .is_some()
            .cmp(&a.score.is_some())
            .then(priority(&a.agent).cmp(&priority(&b.agent)))
            .then(
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    let eligible: Vec<_> = candidates
        .iter()
        .filter(|c| c.score.is_some())
        .cloned()
        .collect();
    let fallback = lead(if let Some(reason) = hard {
        reason
    } else if eligible.is_empty() {
        "no eligible workers; keep with the lead"
    } else {
        "lead fallback"
    });
    let choice = eligible
        .first()
        .cloned()
        .unwrap_or_else(|| fallback.clone());
    let runner_up = eligible
        .get(1)
        .cloned()
        .or_else(|| (!eligible.is_empty()).then(|| fallback.clone()));
    candidates.push(fallback);
    Routing {
        choice,
        runner_up,
        candidates,
    }
}

pub fn compact(n: f64) -> String {
    if n >= 1_000_000.0 {
        format!("{:.1}M", n / 1_000_000.0)
    } else if n >= 1000.0 {
        format!("{:.0}k", n / 1000.0)
    } else {
        format!("{n:.0}")
    }
}

pub fn print(c: &Candidate) {
    println!(
        "{} {} {} — {}",
        c.agent,
        c.model.as_deref().unwrap_or("—"),
        c.effort.as_deref().unwrap_or("—"),
        c.reason
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn brief(goal: &str, files: &str, commands: &str) -> Brief {
        Brief::parse_for_route(format!("## Goal\n{goal}\n## Files\n{files}\n## Forbidden\nNone\n## Acceptance\n```sh\n{commands}\n```\n")).unwrap()
    }
    fn usage() -> Usage {
        Usage(json!({
            "codex":{"windows":[{"name":"5h","used":0.1,"pace":0.4},{"name":"weekly","used":0.1,"pace":0.3}]},
            "agy":{"windows":[{"id":"gemini-weekly","used":0.1,"pace":0.5}]}
        }))
    }
    fn recommend_brief(b: &Brief, u: &Usage) -> Routing {
        recommend(
            &classify(b, None, None).unwrap(),
            b,
            &[],
            u,
            THIRD_PARTY_CUTOFF,
            "edit",
            false,
        )
    }
    #[test]
    fn classification_keywords_files_and_overrides() {
        for (goal, kind, d) in [
            ("Add a widget", "implement", 2),
            ("Fix a crash", "bugfix", 2),
            ("Rename the widget", "mechanical", 1),
            ("Update a comment", "docs", 1),
            ("Improve test coverage", "test", 2),
            ("Extract a helper", "refactor", 2),
            ("Audit the widget", "review", 2),
            ("Investigate a slowdown", "research", 2),
            ("Add latest widget", "implement", 2),
        ] {
            let c = classify(&brief(goal, "src/main.rs", "true"), None, None).unwrap();
            assert_eq!((c.task_type.as_str(), c.difficulty), (kind, d), "{goal}");
        }
        let b = brief("Add a widget", "- `README.md`\n- docs/**", "true");
        let c = classify(&b, None, None).unwrap();
        assert_eq!((c.task_type.as_str(), c.difficulty), ("implement", 2)); // one recursive glob is ordinary
        let c = classify(&b, Some("bugfix"), Some(1)).unwrap();
        assert_eq!((c.task_type.as_str(), c.difficulty), ("bugfix", 1));
        assert!(classify(&b, Some("invalid"), None).is_err());
        assert!(classify(&b, None, Some(5)).is_err());
        let mixed = brief("Add a widget", "README.md\nsrc/main.rs", "true");
        assert_eq!(classify(&mixed, None, None).unwrap().task_type, "implement");
    }
    #[test]
    fn repository_briefs_and_headline_priority() {
        for (text, expected) in [
            (
                include_str!("../tests/fixtures/briefs/brief-c5-sync-adapt.md"),
                "implement",
            ),
            (
                include_str!("../tests/fixtures/briefs/brief-c6-setup.md"),
                "implement",
            ),
            (
                include_str!("../tests/fixtures/briefs/mechanical.md"),
                "mechanical",
            ),
            (include_str!("../tests/fixtures/briefs/docs.md"), "docs"),
        ] {
            let b = Brief::parse_for_route(text.into()).unwrap();
            assert_eq!(classify(&b, None, None).unwrap().task_type, expected);
        }
        for (goal, expected) in [
            (
                "Add a widget. Fix bugs, rename modules, and update docs and tests.",
                "implement",
            ),
            ("Rename a widget! Fix bugs and add tests.", "mechanical"),
            (
                "Add a src/widget.rs module. Fix bugs in tests.",
                "implement",
            ),
        ] {
            assert_eq!(
                classify(&brief(goal, "src/**", "true"), None, None)
                    .unwrap()
                    .task_type,
                expected
            );
        }
        let b = Brief::parse_for_route("## Title\nRename the widget\n## Goal\nFix crashes and add tests.\n## Files\nsrc/**\n## Forbidden\nNone\n## Acceptance\n```sh\ntrue\n```".into()).unwrap();
        assert_eq!(classify(&b, None, None).unwrap().task_type, "mechanical");
        let b = brief(
            "Review and refactor the module. Refactor the parser and extract helpers.",
            "src/**",
            "true",
        );
        assert_eq!(classify(&b, None, None).unwrap().task_type, "refactor");
    }

    #[test]
    fn difficulty_uses_entire_goal_and_file_boundaries() {
        let six = (0..6)
            .map(|i| format!("src/{i}.rs"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            classify(&brief("Build it", &six, "true"), None, None)
                .unwrap()
                .difficulty,
            2
        );
        assert_eq!(
            classify(
                &brief("Build it", &format!("{six}\nsrc/6.rs"), "true"),
                None,
                None
            )
            .unwrap()
            .difficulty,
            3
        );
        for (count, expected) in [(300, 2), (301, 3)] {
            let goal = (0..count).map(|_| "word").collect::<Vec<_>>().join("\n");
            assert_eq!(
                classify(&brief(&goal, "src/**\ntests/**", "true"), None, None)
                    .unwrap()
                    .difficulty,
                expected
            );
        }
        assert_eq!(
            classify(&brief("Format it", "src/main.rs", ""), None, None)
                .unwrap()
                .difficulty,
            4
        );
    }
    #[test]
    fn posterior_uses_first_pass_history_and_strata() {
        assert_eq!(posterior("codex", "implement", 2, &[]), (0.75, 0));
        assert_eq!(posterior("agy", "implement", 2, &[]), (1.5 / 3.5, 0));
        assert_eq!(posterior("agy", "bugfix", 3, &[]), (0.25, 0));
        assert_eq!(posterior("agy", "test", 2, &[]), (0.5, 0));
        assert_eq!(posterior("codex", "review", 2, &[]), (2.0 / 3.0, 0));
        assert_eq!(posterior("codex", "research", 2, &[]), (0.5, 0));
        let history: Vec<Entry> = include_str!("../tests/fixtures/ledger/scorecard.jsonl")
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(posterior("codex", "implement", 2, &history), (4.0 / 6.0, 2));
        let b = brief("Build it", "src/main.rs", "true");
        let r = recommend(
            &classify(&b, None, None).unwrap(),
            &b,
            &history,
            &usage(),
            THIRD_PARTY_CUTOFF,
            "edit",
            false,
        );
        let codex = r.candidates.iter().find(|c| c.agent == "codex").unwrap();
        assert_eq!(codex.cost, Some(240.0));
    }
    #[test]
    fn quota_and_pace_move_work_and_explain_skips() {
        let b = brief("Build it", "src/main.rs", "true");
        let mut u = usage();
        let normal = recommend_brief(&b, &u);
        // assert_eq!(normal.choice.agent, "codex");
        // assert_eq!(normal.choice.model.as_deref(), Some("gpt-6-astra"));
        // assert_eq!(normal.choice.effort.as_deref(), Some("xhigh"));
        // assert_eq!(normal.runner_up.unwrap().agent, "agy");
        // assert!((normal.choice.score.unwrap() - (1.5 - 120_000.0 / 2_250_000.0)).abs() < 1e-10);
        // assert!(normal.choice.reason.contains("pace 0.4"));
        // Since 2026-11-22 agy goes first whenever eligible; Codex is still scored.
        assert_eq!(normal.choice.agent, "agy");
        let codex = normal.runner_up.unwrap();
        assert_eq!(codex.agent, "codex");
        assert_eq!(codex.model.as_deref(), Some("gpt-6-astra"));
        assert_eq!(codex.effort.as_deref(), Some("xhigh"));
        assert!((codex.score.unwrap() - (1.5 - 120_000.0 / 2_250_000.0)).abs() < 1e-10);
        assert!(codex.reason.contains("pace 0.4"));
        u.0["codex"]["windows"][0]["used"] = json!(0.96);
        let low = recommend_brief(&b, &u);
        assert_eq!(low.choice.agent, "agy");
        assert_eq!(low.runner_up.as_ref().unwrap().agent, "claude");
        assert!(low
            .candidates
            .iter()
            .find(|c| c.agent == "codex")
            .unwrap()
            .skipped
            .is_some());
        u.0["codex"]["windows"][0]["used"] = json!(0.1);
        u.0["codex"]["windows"][1]["used"] = json!(0.995);
        assert_eq!(recommend_brief(&b, &u).choice.agent, "agy");
        u = usage();
        u.0["codex"]["windows"][0]["pace"] = json!(30.0);
        assert_eq!(recommend_brief(&b, &u).choice.agent, "agy");
        u.0["codex"]["error"] = json!("offline");
        u.0["agy"]["rateLimitReachedType"] = json!("weekly");
        assert_eq!(recommend_brief(&b, &u).choice.agent, "claude");
        assert_eq!(
            recommend_brief(&b, &Usage::default()).choice.agent,
            "claude"
        );
    }
    #[test]
    fn opencode_is_never_routed_after_its_retirement() {
        // The user retired the DeepSeek worker on 2026-12-10: agy, then Codex, then the lead.
        let b = brief("Build it", "src/main.rs", "true");
        let mut u = usage();
        u.0["opencode"] = json!({"agent": "opencode", "plan_type": "free"});
        let r = recommend_brief(&b, &u);
        assert_eq!(r.choice.agent, "agy");
        assert_ne!(r.runner_up.map(|c| c.agent), Some("opencode".to_string()));
        u.0["agy"]["rateLimitReachedType"] = json!("weekly");
        let r = recommend_brief(&b, &u);
        assert_ne!(r.choice.agent, "opencode");
        assert_ne!(hint(&u), "baton:opencode first");
    }
    fn with_pi(left: f64) -> Usage {
        let mut u = usage();
        u.0["pi"] = json!({"agent": "pi", "remaining": left, "quota_reset_date": "2099-01-01T00:00:00Z"});
        u
    }
    #[test]
    fn pi_leads_in_competition_repos_in_both_modes_at_every_difficulty() {
        let b = brief("Build it", "src/main.rs", "true");
        for mode in ["edit", "read"] {
            for d in 1..=4 {
                let class = classify(&b, None, Some(d)).unwrap();
                let r = recommend(&class, &b, &[], &with_pi(999.0), THIRD_PARTY_CUTOFF, mode, true);
                assert_eq!(r.choice.agent, "pi", "{mode} D{d}");
                assert_eq!(r.choice.model, Some(crate::pi::model()));
                assert_eq!(r.choice.effort.as_deref(), Some("max"));
                // Where the guard refuses (qmri/FlowQmap), pi is never a candidate.
                let r = recommend(&class, &b, &[], &with_pi(999.0), THIRD_PARTY_CUTOFF, mode, false);
                assert!(r.candidates.iter().all(|c| c.agent != "pi"), "{mode} D{d}");
            }
        }
        // A brief with no acceptance commands (a review, an analysis) goes to pi too.
        let none = brief("Review the model", "src/main.rs", "");
        let class = classify(&none, None, None).unwrap();
        let r = recommend(&class, &none, &[], &with_pi(999.0), THIRD_PARTY_CUTOFF, "read", true);
        assert_eq!(r.choice.agent, "pi");
        // The other workers keep the hard rule: without pi it stays with the lead.
        let r = recommend(&class, &none, &[], &with_pi(1.0), THIRD_PARTY_CUTOFF, "read", true);
        assert_eq!(r.choice.agent, "claude");
        assert_eq!(r.choice.reason, "no acceptance commands; keep with the lead");
        // A risky brief never goes to pi.
        let risky = brief("Rotate the secret", "src/main.rs", "true");
        let class = classify(&risky, None, None).unwrap();
        let r = recommend(&class, &risky, &[], &with_pi(999.0), THIRD_PARTY_CUTOFF, "edit", true);
        assert_eq!(r.choice.agent, "claude");
        // Below ¥5, or with no cached balance, agy leads as before.
        let class = classify(&b, None, None).unwrap();
        for u in [with_pi(4.0), usage()] {
            let r = recommend(&class, &b, &[], &u, THIRD_PARTY_CUTOFF, "edit", true);
            assert_eq!(r.choice.agent, "agy");
        }
        assert_eq!(hint_in(&with_pi(999.0), true), "baton:pi first");
        assert_eq!(hint_in(&with_pi(999.0), false), "baton:agy first");
        assert_eq!(hint_in(&with_pi(4.0), true), "baton:agy first");
    }
    #[test]
    fn hard_rules_win_even_with_overrides() {
        for b in [
            brief("Read secrets", "src/main.rs", "true"),
            brief("Build it", "src/main.rs", ""),
        ] {
            let class = classify(&b, Some("docs"), Some(1)).unwrap();
            assert_eq!(
                recommend(&class, &b, &[], &usage(), THIRD_PARTY_CUTOFF, "edit", false)
                    .choice
                    .agent,
                "claude"
            );
        }
        let b = brief("Build it", "src/main.rs", "true");
        let class = classify(&b, None, Some(4)).unwrap();
        assert_eq!(
            recommend(&class, &b, &[], &usage(), THIRD_PARTY_CUTOFF, "edit", false)
                .choice
                .agent,
            "claude"
        );
    }
    // Until 2026-11-12 routing proposed agy's Claude Opus on the 3p bucket before the cutoff:
    // #[test]
    // fn third_party_requires_bucket_and_stops_at_cutoff() {
    //     let b = brief("Build it", "src/main.rs", "true");
    //     let class = classify(&b, None, None).unwrap();
    //     let mut u = usage();
    //     assert_eq!(
    //         recommend(&class, &b, &[], &u, THIRD_PARTY_CUTOFF - 1, "edit")
    //             .candidates
    //             .len(),
    //         3
    //     );
    //     u.0["agy"]["windows"]
    //         .as_array_mut()
    //         .unwrap()
    //         .push(json!({"id":"3p-weekly","used":0.0}));
    //     let before = recommend(&class, &b, &[], &u, THIRD_PARTY_CUTOFF - 1, "edit");
    //     assert_eq!(before.candidates.len(), 4);
    //     let agy = |r: &Routing, model: &str| {
    //         r.candidates
    //             .iter()
    //             .find(|c| c.model.as_deref() == Some(model))
    //             .cloned()
    //             .unwrap()
    //     };
    //     let opus = agy(&before, "claude-opus-4-6-thinking");
    //     assert!(opus.effort.is_none() && opus.skipped.is_none() && opus.score.is_some());
    //     // agy runs its strongest eligible model, whatever the Gemini bucket holds.
    //     let gemini = agy(&before, "gemini-3.8-flash");
    //     assert_eq!(
    //         gemini.skipped.as_deref(),
    //         Some("a stronger agy model is eligible")
    //     );
    //     assert!(gemini.score.is_none());
    //     u.0["agy"]["windows"][1]["used"] = json!(0.999);
    //     let short = recommend(&class, &b, &[], &u, THIRD_PARTY_CUTOFF - 1, "edit");
    //     assert!(agy(&short, "gemini-3.8-flash").score.is_some());
    //     for now in [THIRD_PARTY_CUTOFF, THIRD_PARTY_CUTOFF + 1] {
    //         let after = recommend(&class, &b, &[], &u, now, "edit");
    //         assert_eq!(after.candidates.len(), 3);
    //         assert!(agy(&after, "gemini-3.8-flash").effort.is_none());
    //     }
    // }

    // From 2026-11-12 to 11-13 (user) agy was routed on Gemini 3.8 Flash only:
    // #[test]
    // fn agy_routes_gemini_only() {
    //     let b = brief("Build it", "src/main.rs", "true");
    //     let class = classify(&b, None, None).unwrap();
    //     let mut u = usage();
    //     u.0["agy"]["windows"]
    //         .as_array_mut()
    //         .unwrap()
    //         .push(json!({"id":"3p-weekly","used":0.0}));
    //     let r = recommend(&class, &b, &[], &u, THIRD_PARTY_CUTOFF - 1, "edit");
    //     assert_eq!(r.candidates.len(), 3);
    //     assert!(r
    //         .candidates
    //         .iter()
    //         .all(|c| c.model.as_deref() != Some("claude-opus-4-6-thinking")));
    //     let gemini = r
    //         .candidates
    //         .iter()
    //         .find(|c| c.model.as_deref() == Some("gemini-3.8-flash"))
    //         .unwrap();
    //     assert!(gemini.score.is_some() && gemini.skipped.is_none());
    // }

    // Since 2026-11-13 (user): agy's model policy (agy.rs), each model gated by its own buckets.
    // Since 2026-11-18 (user): one chain for every task, Argon, then Neon, then Hydrogen.
    // Since 2026-11-24 (user): Carbon first; here with the Pro buckets of 2026-11-13 (an Argon bucket).
    // Since 2026-12-01 (user, Google AI Pro): Carbon, Neon, Hydrogen; Argon is not in the chain.
    // Since 2026-12-05 (user): a chain per task type with quota balancing (agy::chain); the
    // test of 2026-11-13 to 12-01 (one chain, Carbon, Neon, Hydrogen) is replaced by this one.
    // Until 2026-12-12 (user) a chain per task type with balancing; those two tests, kept for the record:
    // #[test]
    // fn agy_routes_by_task_type_and_balances_the_groups() {
    //     use crate::agy::{CARBON, HYDROGEN, NEON, OPUS, SONNET};
    //     let mut u = usage();
    //     u.0["codex"]["error"] = json!("usage limit reached");
    //     u.0["agy"]["windows"].as_array_mut().unwrap().extend([
    //         json!({"id":"gemini-argon-wtu-weekly","used":0.1,"pace":0.5}),
    //         json!({"id":"gemini-5h","used":0.2,"pace":0.5}),
    //         json!({"id":"3p-weekly","used":0.0}),
    //     ]);
    //     let route = |goal: &str, u: &Usage| {
    //         let b = brief(goal, "src/main.rs", "true");
    //         recommend(&classify(&b, None, None).unwrap(), &b, &[], u, THIRD_PARTY_CUTOFF, "read", false)
    //     };
    //     let agy = |r: &Routing| -> Vec<(String, bool)> {
    //         r.candidates
    //             .iter()
    //             .filter(|c| c.agent == "agy")
    //             .map(|c| (c.model.clone().unwrap(), c.score.is_some()))
    //             .collect()
    //     };
    //     let pair = |m: &str, eligible: bool| (m.to_string(), eligible);
    //     let choice = |r: &Routing| (r.choice.model.clone().unwrap(), r.choice.effort.clone());
    //     let at = |m: &str, e: Option<&str>| (m.to_string(), e.map(String::from));
    //     // Every bucket full: each type's first tier, with its own effort (None: highest listed).
    //     let review = route("Review the parser", &u);
    //     assert_eq!(choice(&review), at(CARBON, Some("high")));
    //     assert_eq!(agy(&review), [pair(CARBON, true), pair(NEON, false), pair(OPUS, false), pair(HYDROGEN, false)]);
    //     assert_eq!(review.candidates.iter().find(|c| c.agent == "agy" && c.score.is_none()).unwrap().skipped.as_deref(), Some("an earlier agy model of the policy is eligible"));
    //     let mechanical = route("Rename the widget", &u);
    //     assert_eq!(choice(&mechanical), at(HYDROGEN, Some("low")));
    //     assert_eq!(agy(&mechanical), [pair(HYDROGEN, true), pair(NEON, false), pair(SONNET, false)]);
    //     assert_eq!(choice(&route("Add a widget", &u)), at(OPUS, None));
    //     assert_eq!(choice(&route("Fix a crash", &u)), at(OPUS, None));
    //     // The Gemini group's 5 h bucket under 25 %: work moves to the 3p group.
    //     u.0["agy"]["windows"][2]["used"] = json!(0.8);
    //     let review = route("Review the parser", &u);
    //     assert_eq!(choice(&review), at(OPUS, None));
    //     assert_eq!(agy(&review)[0], pair(OPUS, true));
    //     assert_eq!(choice(&route("Rename the widget", &u)), at(SONNET, Some("low")));
    //     assert_eq!(choice(&route("Add a widget", &u)), at(OPUS, None));
    //     // The 3p group under 25 % as well: the chain's order stands (pass 2).
    //     u.0["agy"]["windows"][3]["used"] = json!(0.9);
    //     assert_eq!(choice(&route("Review the parser", &u)), at(CARBON, Some("high")));
    //     assert_eq!(choice(&route("Add a widget", &u)), at(OPUS, None));
    //     // Only the 3p group low: code writing moves to Neon at high.
    //     u.0["agy"]["windows"][2]["used"] = json!(0.2);
    //     assert_eq!(choice(&route("Add a widget", &u)), at(NEON, Some("high")));
    //     // The Gemini group used up: its models are short, Opus takes review.
    //     u.0["agy"]["windows"][2]["used"] = json!(0.999);
    //     let review = route("Review the parser", &u);
    //     assert_eq!(choice(&review), at(OPUS, None));
    //     for model in [CARBON, NEON, HYDROGEN] {
    //         let c = review.candidates.iter().find(|c| c.model.as_deref() == Some(model)).unwrap();
    //         assert_eq!(c.window.as_deref(), Some("gemini-5h"));
    //         assert!(c.score.is_none());
    //     }
    //     // Both groups used up: no agy model is eligible.
    //     u.0["agy"]["windows"][3]["used"] = json!(0.999);
    //     assert_eq!(route("Review the parser", &u).choice.agent, "claude");
    // }
    //
    // // Since 2026-11-24: agy 1.5.16 lists no Argon bucket; one Gemini group meters every Gemini model.
    // #[test]
    // fn agy_routes_carbon_first_on_one_gemini_group() {
    //     use crate::agy::{CARBON, NEON};
    //     let mut u = usage();
    //     u.0["codex"]["error"] = json!("usage limit reached");
    //     u.0["agy"]["windows"].as_array_mut().unwrap().extend([
    //         json!({"id":"gemini-5h","used":0.2,"pace":0.5}),
    //         json!({"id":"3p-weekly","used":0.0}),
    //     ]);
    //     let b = brief("Review the parser", "src/main.rs", "true");
    //     let route = |u: &Usage| recommend(&classify(&b, None, None).unwrap(), &b, &[], u, THIRD_PARTY_CUTOFF, "read", false);
    //     assert_eq!(route(&u).choice.model.as_deref(), Some(CARBON));
    //     // The group used up: Neon is out with Carbon, gated by the same 5 h bucket, and agy is not chosen.
    //     u.0["agy"]["windows"][1]["used"] = json!(0.999);
    //     let r = route(&u);
    //     let neon = r.candidates.iter().find(|c| c.model.as_deref() == Some(NEON)).unwrap();
    //     assert_eq!(neon.window.as_deref(), Some("gemini-5h"));
    //     assert!(neon.score.is_none());
    //     // assert_ne!(r.choice.agent, "agy");
    //     // Since 2026-12-05 review's chain goes on to Opus, on the unused 3p group.
    //     assert_eq!(r.choice.model.as_deref(), Some(crate::agy::OPUS));
    //     u.0["agy"]["windows"][2]["used"] = json!(0.999);
    //     assert_ne!(route(&u).choice.agent, "agy");
    // }

    // Since 2026-12-12 (user): every task type runs Neon at xhigh until the Gemini group is spent,
    // then Opus at its highest listed effort; no balancing (agy::BALANCE is 0).
    #[test]
    fn agy_routes_neon_then_opus() {
        use crate::agy::{NEON, OPUS};
        let mut u = usage();
        u.0["codex"]["error"] = json!("usage limit reached");
        u.0["agy"]["windows"].as_array_mut().unwrap().extend([
            json!({"id":"gemini-5h","used":0.2,"pace":0.5}),
            json!({"id":"3p-weekly","used":0.0}),
        ]);
        let route = |goal: &str, u: &Usage| {
            let b = brief(goal, "src/main.rs", "true");
            recommend(&classify(&b, None, None).unwrap(), &b, &[], u, THIRD_PARTY_CUTOFF, "read", false)
        };
        let model = |r: &Routing| r.choice.model.clone().unwrap();
        for goal in ["Review the parser", "Rename the widget", "Add a widget", "Fix a crash"] {
            let r = route(goal, &u);
            assert_eq!(model(&r), NEON, "{goal}");
            let agy: Vec<_> = r.candidates.iter().filter(|c| c.agent == "agy").map(|c| c.model.clone().unwrap()).collect();
            assert_eq!(agy, [NEON, OPUS], "{goal}");
        }
        // Little left in the Gemini group: Neon still keeps the work.
        u.0["agy"]["windows"][1]["used"] = json!(0.9);
        assert_eq!(model(&route("Add a widget", &u)), NEON);
        // The Gemini group spent: Opus takes over.
        u.0["agy"]["windows"][1]["used"] = json!(0.999);
        let r = route("Review the parser", &u);
        assert_eq!(model(&r), OPUS);
        let neon = r.candidates.iter().find(|c| c.model.as_deref() == Some(NEON)).unwrap();
        assert_eq!(neon.window.as_deref(), Some("gemini-5h"));
        assert!(neon.score.is_none());
        // Both spent: agy is not chosen.
        u.0["agy"]["windows"][2]["used"] = json!(0.999);
        assert_ne!(route("Review the parser", &u).choice.agent, "agy");
    }
}
