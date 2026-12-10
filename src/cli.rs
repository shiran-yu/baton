use crate::{Error, Res};
use std::path::PathBuf;

pub enum Cli {
    Sync(crate::sync::Options),
    HookAdapt(crate::hook_adapt::Options),
    AgyGate,
    Run(Run),
    Route(Route),
    Scorecard {
        since: Option<u64>,
        json: bool,
    },
    Review {
        task: String,
        by: String,
    },
    Supervise(String),
    Wait {
        task: String,
        max: u64,
    },
    Fix {
        task: String,
        notes: PathBuf,
        json: bool,
    },
    Ps {
        json: bool,
    },
    Show {
        task: String,
        view: String,
    },
    Accept {
        task: String,
        squash: bool,
    },
    Drop(String),
    Usage {
        json: bool,
        refresh: bool,
    },
    Statusline(String),
    Doctor {
        quick: bool,
        out: Option<PathBuf>,
    },
    Setup(crate::setup::Options),
    Help,
}

pub struct Run {
    pub agent: String,
    pub detach: bool,
    pub auto_fix: u32,
    pub brief: PathBuf,
    pub mode: String,
    // None: the highest effort agy lists for the model, found at run time.
    pub effort: Option<String>,
    pub model: String,
    pub task: Option<String>,
    pub base: String,
    pub timeout: u64,
    pub no_worktree: bool,
    pub json: bool,
    pub task_type: Option<String>,
    pub difficulty: Option<u8>,
}

pub struct Route {
    pub mode: String,
    pub brief: PathBuf,
    pub task_type: Option<String>,
    pub difficulty: Option<u8>,
    pub json: bool,
}

fn parse_type(value: String) -> Res<String> {
    if !crate::route::TYPES.contains(&value.as_str()) {
        return Err(Error::usage("invalid --type"));
    }
    Ok(value)
}

fn parse_difficulty(value: String) -> Res<u8> {
    value
        .parse()
        .ok()
        .filter(|d| (1..=4).contains(d))
        .ok_or_else(|| Error::usage("--difficulty must be 1 through 4"))
}

pub fn task_id(id: &str) -> Res<()> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.len() > 100
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    {
        return Err(Error::usage(
            "task ID must contain only letters, digits, '-', '_' or '.'",
        ));
    }
    Ok(())
}

pub fn parse(args: impl Iterator<Item = String>) -> Res<Cli> {
    let mut args = args.peekable();
    let cmd = args.next().unwrap_or_else(|| "--help".into());
    let value = |args: &mut std::iter::Peekable<_>, flag: &str| -> Res<String> {
        args.next()
            .ok_or_else(|| Error::usage(format!("{flag} requires a value")))
    };
    match cmd.as_str() {
        "sync" => {
            let mut options = crate::sync::Options::default();
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--dry-run" => options.dry_run = true,
                    "--include-trading" => options.include_trading = true,
                    "--only" => {
                        options.only = value(&mut args, &flag)?
                            .split(',')
                            .map(String::from)
                            .collect();
                        for name in &options.only {
                            task_id(name)?;
                        }
                    }
                    "--to" => {
                        options.hosts = value(&mut args, &flag)?
                            .split(',')
                            .map(String::from)
                            .collect();
                        if options
                            .hosts
                            .iter()
                            // .any(|host| !["codex", "agy", "copilot"].contains(&host.as_str()))
                            .any(|host| {
                                !["codex", "agy", "copilot", "opencode"].contains(&host.as_str())
                            })
                        {
                            return Err(Error::usage(
                                "--to must list codex, agy, copilot or opencode, comma-separated",
                            ));
                        }
                        options.hosts.dedup();
                    }
                    _ => return Err(Error::usage(format!("unknown option: {flag}"))),
                }
            }
            Ok(Cli::Sync(options))
        }
        "agy-gate" => Ok(Cli::AgyGate),
        "hook-adapt" => {
            let (mut host, mut event) = (String::new(), String::new());
            let mut command = Vec::new();
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--from" => host = value(&mut args, &flag)?,
                    "--event" => event = value(&mut args, &flag)?,
                    "--" => {
                        command.extend(args);
                        break;
                    }
                    _ => return Err(Error::usage(format!("unknown option: {flag}"))),
                }
            }
            if !["agy", "codex"].contains(&host.as_str()) || event.is_empty() || command.is_empty()
            {
                return Err(Error::usage("usage: baton hook-adapt --from <agy|codex> --event <ClaudeEvent> -- CMD [ARGS...]"));
            }
            Ok(Cli::HookAdapt(crate::hook_adapt::Options {
                host,
                event,
                command,
            }))
        }
        "--help" | "-h" | "help" => Ok(Cli::Help),
        "setup" => crate::setup::parse(args).map(Cli::Setup),
        "usage" => {
            let (mut json, mut refresh) = (false, false);
            for flag in args {
                match flag.as_str() {
                    "--json" => json = true,
                    "--refresh" => refresh = true,
                    _ => return Err(Error::usage("usage: baton usage [--json] [--refresh]")),
                }
            }
            Ok(Cli::Usage { json, refresh })
        }
        "statusline" => {
            let mode = value(&mut args, "statusline")?;
            if !["line", "hint", "subagent"].contains(&mode.as_str()) || args.next().is_some() {
                return Err(Error::usage("usage: baton statusline <line|hint|subagent>"));
            }
            Ok(Cli::Statusline(mode))
        }
        "doctor" => {
            let (mut quick, mut scan, mut out) = (false, false, None);
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--quick" => quick = true,
                    "--scan" => scan = true,
                    "--out" => out = Some(PathBuf::from(value(&mut args, "--out")?)),
                    _ => {
                        return Err(Error::usage(
                            "usage: baton doctor [--quick | --scan --out DIR]",
                        ))
                    }
                }
            }
            if scan != out.is_some() || (quick && scan) {
                return Err(Error::usage(
                    "usage: baton doctor [--quick | --scan --out DIR]",
                ));
            }
            Ok(Cli::Doctor { quick, out })
        }
        "run" => {
            let agent = args.next().unwrap_or_default();
            // if !["codex", "agy", "copilot", "auto"].contains(&agent.as_str()) {
            //     return Err(Error::usage("worker must be codex, agy, copilot or auto"));
            // }
            if !["codex", "agy", "opencode", "pi", "copilot", "auto"].contains(&agent.as_str()) {
                return Err(Error::usage("worker must be pi, agy, codex, copilot or auto"));
            }
            if agent == "opencode"
                && !crate::worker::OPENCODE_ROUTED
                && std::env::var("BATON_ALLOW_OPENCODE").as_deref() != Ok("1")
            {
                return Err(Error::usage(
                    "the opencode (DeepSeek) worker was retired on 2026-12-10: use agy or codex, or keep the work with the lead",
                ));
            }
            // Each worker's strongest model and highest effort (user 2026-10-29: reliability over cost).
            let (model, effort) = match agent.as_str() {
                "copilot" => (crate::copilot::model(), Some("medium".into())),
                // "agy" => (crate::agy::MODELS[0].into(), None),
                // "agy" => (crate::agy::GEMINI.into(), None), // Gemini by default (user 2026-11-12); --model picks a Claude model
                "agy" => (String::new(), None), // no --model: start() applies agy's model policy (agy.rs)
                "codex" => (String::new(), None), // no --model: start() takes the best the account lists
                // DeepSeek v4.1 Flash (free) at max, shown as "deepseek" (user 2026-11-22).
                "opencode" => (
                    crate::worker::OPENCODE_ALIAS.into(),
                    Some(crate::worker::OPENCODE_EFFORT.into()),
                ),
                // step-5 (the local relay config's model) at max thinking (user 2026-12-10); --effort is pi's --thinking.
                "pi" => (crate::pi::model(), Some(crate::pi::EFFORT.into())),
                _ => (
                    crate::codex::MODEL.into(),
                    Some(crate::codex::EFFORT.into()),
                ),
            };
            let mut run = Run {
                model,
                agent,
                detach: false,
                auto_fix: 1,
                brief: PathBuf::new(),
                mode: "edit".into(),
                effort,
                task: None,
                base: "HEAD".into(),
                timeout: 1800,
                no_worktree: false,
                json: false,
                task_type: None,
                difficulty: None,
            };
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--brief" => run.brief = value(&mut args, &flag)?.into(),
                    "--type" => run.task_type = Some(parse_type(value(&mut args, &flag)?)?),
                    "--difficulty" => {
                        run.difficulty = Some(parse_difficulty(value(&mut args, &flag)?)?)
                    }
                    "--mode" => run.mode = value(&mut args, &flag)?,
                    "--effort" => run.effort = Some(value(&mut args, &flag)?),
                    "--model" => run.model = value(&mut args, &flag)?,
                    "--task" => {
                        let id = value(&mut args, &flag)?;
                        task_id(&id)?;
                        run.task = Some(id);
                    }
                    "--base" => run.base = value(&mut args, &flag)?,
                    "--timeout" => {
                        run.timeout = value(&mut args, &flag)?
                            .parse()
                            .ok()
                            .filter(|n| *n > 0)
                            .ok_or_else(|| Error::usage("--timeout must be a positive integer"))?
                    }
                    "--no-worktree" => run.no_worktree = true,
                    "--json" => run.json = true,
                    "--detach" => run.detach = true,
                    "--auto-fix" => {
                        run.auto_fix = value(&mut args, &flag)?.parse().map_err(|_| {
                            Error::usage("--auto-fix must be a non-negative integer")
                        })?
                    }
                    _ => return Err(Error::usage(format!("unknown option: {flag}"))),
                }
            }
            if run.agent == "copilot" && run.mode != "read" {
                return Err(Error::usage("copilot runs read briefs only"));
            }
            if run.brief.as_os_str().is_empty() {
                return Err(Error::usage("--brief is required"));
            }
            if !["edit", "read"].contains(&run.mode.as_str()) {
                return Err(Error::usage("--mode must be edit or read"));
            }
            if let Some(effort) = &run.effort {
                // if !["low", "medium", "high", "xhigh"].contains(&effort.as_str()) {
                // Codex lists max and ultra too (gpt-5.6-terra, 2026-11-21)
                if !["low", "medium", "high", "xhigh", "max", "ultra"].contains(&effort.as_str()) {
                    return Err(Error::usage("invalid --effort"));
                }
                // Gemini 4 Hydrogen lists xhigh (2026-11-13); agy refuses a level a model lacks.
                // if run.agent == "agy" && effort == "xhigh" {
                //     return Err(Error::usage("agy effort must be low, medium or high"));
                // }
            }
            // if run.model.is_empty() || run.base.is_empty() || run.base.starts_with('-') {
            // if (run.model.is_empty() && run.agent != "agy")
            if (run.model.is_empty() && run.agent != "agy" && run.agent != "codex")
                || run.base.is_empty()
                || run.base.starts_with('-')
            {
                return Err(Error::usage("invalid model or base ref"));
            }
            Ok(Cli::Run(run))
        }
        "route" => {
            let mut route = Route {
                mode: "edit".into(),
                brief: PathBuf::new(),
                task_type: None,
                difficulty: None,
                json: false,
            };
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--mode" => route.mode = value(&mut args, &flag)?,
                    "--brief" => route.brief = value(&mut args, &flag)?.into(),
                    "--type" => route.task_type = Some(parse_type(value(&mut args, &flag)?)?),
                    "--difficulty" => {
                        route.difficulty = Some(parse_difficulty(value(&mut args, &flag)?)?)
                    }
                    "--json" => route.json = true,
                    _ => return Err(Error::usage(format!("unknown option: {flag}"))),
                }
            }
            if route.brief.as_os_str().is_empty() {
                return Err(Error::usage("--brief is required"));
            }
            if !["edit", "read"].contains(&route.mode.as_str()) {
                return Err(Error::usage("--mode must be edit or read"));
            }
            Ok(Cli::Route(route))
        }
        "scorecard" => {
            let mut since = None;
            let mut json = false;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--since" => {
                        since = Some(value(&mut args, &flag)?.parse().map_err(|_| {
                            Error::usage("--since must be a non-negative number of days")
                        })?)
                    }
                    "--json" => json = true,
                    _ => return Err(Error::usage(format!("unknown option: {flag}"))),
                }
            }
            Ok(Cli::Scorecard { since, json })
        }
        "review" => {
            let task = value(&mut args, "task")?;
            task_id(&task)?;
            let mut by = String::new();
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--by" => by = value(&mut args, &flag)?,
                    // Reviews already print only the final result JSON.
                    "--json" => {}
                    _ => {
                        return Err(Error::usage(
                            "usage: baton review <task> --by <codex|agy> [--json]",
                        ))
                    }
                }
            }
            if !["codex", "agy"].contains(&by.as_str()) {
                return Err(Error::usage(
                    "usage: baton review <task> --by <codex|agy> [--json]",
                ));
            }
            Ok(Cli::Review { task, by })
        }
        "wait" | "__supervise" => {
            let task = value(&mut args, "task")?;
            task_id(&task)?;
            let mut max = 570;
            if cmd == "wait" && args.peek().is_some() {
                if args.next().as_deref() != Some("--max") {
                    return Err(Error::usage("usage: baton wait <task> [--max SECS]"));
                }
                max = value(&mut args, "--max")?
                    .parse()
                    .map_err(|_| Error::usage("--max must be a non-negative integer"))?;
            }
            if args.next().is_some() {
                return Err(Error::usage("unexpected argument"));
            }
            Ok(if cmd == "wait" {
                Cli::Wait { task, max }
            } else {
                Cli::Supervise(task)
            })
        }
        "ps" => {
            let json = match args.next().as_deref() {
                None => false,
                Some("--json") => true,
                _ => return Err(Error::usage("usage: baton ps [--json]")),
            };
            if args.next().is_some() {
                return Err(Error::usage("usage: baton ps [--json]"));
            }
            Ok(Cli::Ps { json })
        }
        "fix" | "show" | "accept" | "drop" => {
            let task = value(&mut args, "task")?;
            task_id(&task)?;
            let command = match cmd.as_str() {
                "fix" => {
                    let mut notes = None;
                    let mut json = false;
                    while let Some(flag) = args.next() {
                        match flag.as_str() {
                            "--notes" => notes = Some(value(&mut args, &flag)?.into()),
                            "--json" => json = true,
                            _ => {
                                return Err(Error::usage(
                                    "usage: baton fix <task> --notes FILE [--json]",
                                ))
                            }
                        }
                    }
                    Cli::Fix {
                        task,
                        notes: notes.ok_or_else(|| {
                            Error::usage("usage: baton fix <task> --notes FILE [--json]")
                        })?,
                        json,
                    }
                }
                "show" => {
                    let view = args.next().unwrap_or_default();
                    if !["", "--diff", "--log", "--brief"].contains(&view.as_str()) {
                        return Err(Error::usage("invalid show option"));
                    }
                    Cli::Show { task, view }
                }
                "accept" => {
                    let squash = match args.next().as_deref() {
                        None => false,
                        Some("--squash") => true,
                        _ => return Err(Error::usage("invalid accept option")),
                    };
                    Cli::Accept { task, squash }
                }
                _ => Cli::Drop(task),
            };
            if args.next().is_some() {
                return Err(Error::usage("unexpected argument"));
            }
            Ok(command)
        }
        _ => Err(Error::usage(format!("unknown command: {cmd}"))),
    }
}
