# baton — design

Claude Code leads. Codex CLI and Antigravity CLI (`agy`) do bounded work. Any of the three can call
the others through one binary, `baton`, written in Rust. Efficiency rules every decision: the lead
reads a few hundred tokens per delegated task, never a worker's transcript.

## 1. Flow

1. The lead writes a brief (§3) and calls `baton route` (§8), or names the worker.
2. The lead dispatches through a thin subagent (`baton:codex`, `baton:agy`, §7) so the run shows
   up as a row in Claude Code's agent panel, or runs `baton run` in a background Bash task.
3. `baton run` starts the worker with its profile (§5) in a fresh git worktree, streams
   progress to a status file, and when the worker stops it verifies the claim itself: the diff
   is not empty for an edit task, every changed path is allowed by the brief, and the acceptance
   commands pass when baton reruns them.
4. If verification fails, baton itself sends the failing acceptance output back to the same worker
   (Codex resumes its thread; agy gets the next turn on its open stream session, where the prompt
   cache is warm) and verifies again, up to `--auto-fix` rounds (default 1). The lead only ever
   sees the final state. A `--no-worktree` run with out-of-scope files gets no such round: they can
   be the user's own uncommitted work.
5. `baton run` prints one result object (§4) and appends a ledger line (§9).
6. Optionally a second worker reviews read-only (`baton review`), returning findings in the same
   contract.
7. The lead reads the result, the diff stat and the findings, then accepts (`baton accept` merges
   the worktree branch), sends fixes (`baton fix`), or takes over. Two fix rounds at most.

## 2. Commands

```
baton run <pi|codex|agy|claude|copilot|acp|auto> --brief FILE [--caller claude|agy|codex|pi|none]
          [--mode edit|read] [--effort low|medium|high|xhigh] [--model SLUG]
          [--acp] [--acp-cmd CMD] [--task ID] [--base REF] [--timeout SECS]
          [--no-worktree] [--json] [--auto-fix N] [--detach]
baton wait <task> [--max SECS]         block until the task ends or SECS pass; prints the result
                                       line, or one progress line and exit 7 while it still runs;
                                       exit 1 when the run was killed
baton fix <task> --notes FILE          send the fix list back to the same worker (Codex/pi resume
                                       their session; ACP attempts session/load; non-ACP agy/claude
                                       start fresh with notes + diff)
baton review <task> [--by <codex|agy|claude>] [--caller ...]  read-only review (auto-picks a host
                                       other than the worker, and other than the caller unless Codex
                                       cannot run)
baton accept <task> [--squash] [--rebase-verify]
                                       merge the task branch into the base branch, remove the worktree
                                       (kept when it holds unmerged files other than build output);
                                       a conflict is undone in the base checkout, exit 3; exit 2 when
                                       the merge would delete an untracked file or folder there
                                       (--rebase-verify acquires a per-repo merge lock, rebases onto
                                       base, re-runs acceptance, and rolls back with exit 3 on failure)
baton drop <task>                      teardown worktree env, remove the worktree and branch
baton gc [--dry-run] [--json]          crash self-healing (mark dead running tasks interrupted,
                                       unlock tasks whose accept, drop, fix or review was killed),
                                       reclaim closed/orphan worktrees & stale port locks, git prune
baton show <task> [--diff|--log|--brief]
baton ps [--json]                      running and recent tasks
baton usage [--json] [--refresh]       remaining quota of lead and workers, cached 5 minutes
baton route --brief FILE [--json]      recommended worker, model and effort, with the reason
baton ledger [--since DAYS] / baton scorecard   per worker, per task type
baton statusline subagent              Claude Code subagentStatusLine handler (stdin -> rows)
baton statusline line                  one compact usage line for a main status line
baton statusline hint                  that line plus the first worker eligible for a D2 task (prompt hook)
baton doctor [--quick]                versions, auth-file presence, global agy hooks and usage;
                                       --quick checks executables and writable state only
baton doctor --scan --out DIR         capture installed CLIs and subcommands through depth 3
baton sync [--dry-run] [--to codex,agy,copilot]   mirror installed Claude Code plugins into Codex, agy and Copilot
baton hook-adapt --from <codex|agy> -- CMD...   run a Claude-format hook under another host
baton setup                            fresh machine: install codex and agy, log in, write profiles,
                                       register marketplaces, sync, self-test
```

Exit codes: 0 done, 2 usage error, 3 worker claimed success but verification failed (or `accept`
met a conflict), 4 auth or quota problem, 5 timeout, 6 needs a decision (see `questions`), 7 still running (`wait`).

## 3. Brief

Markdown with these level-2 headings, in any order. `baton run` refuses a brief that lacks one.

| Heading | Content |
|---|---|
| `## Goal` | what done means, in a few sentences |
| `## Files` | paths or globs the worker may change, one per line without remarks; `none` for a read-only task |
| `## Forbidden` | things it must not do |
| `## Acceptance` | shell commands, one per line in a code block; all must exit 0 |
| `## Context` (optional) | pointers the worker needs; paths, not pasted file contents |

Risk lint: a brief that mentions `keyfob`, order placement or account endpoints of the trading
venues, or asks to read secrets is refused for codex and agy (exit 2). Those stay with the lead.

## 4. Result contract

Every worker returns, and `baton run` prints, this object (schema in `plugins/baton/schema/result.json`):

```json
{
  "task": "t-20261019-1432-ab12", "agent": "codex", "model": "gpt-6-astra", "effort": "xhigh",
  "status": "done | partial | blocked | needs_decision | failed",
  "verified": true,
  "files_changed": ["src/x.rs"], "diffstat": "+120 -40 in 3 files",
  "out_of_scope": [],
  "acceptance": [{"command": "cargo test", "passed": true, "tail": "test result: ok. 42 passed"}],
  "notes": "one or two sentences from the worker",
  "questions": [],
  "tokens": {"input": 190369, "cached": 156288, "output": 5927},
  "seconds": 312, "worktree": "~/.local/share/baton/wt/t-...", "branch": "baton/t-..."
}
```

`verified` is baton's own check (§1.3), not the worker's claim. `status` from the worker is kept;
a `done` with failed verification becomes exit code 3.

## 5. Worker profiles

Each worker runs its strongest model at its highest effort, with the user's own config, plugins
and skills: reliability over cost (user, 2026-10-29: "模型都要用最好的…贵没关系, 主要是可靠").
`--model` and `--effort` override; neither the task's difficulty nor routing (§8) lowers them.
The token levers measured before that decision (`--ignore-user-config`, lean agy agents) stay
documented, unused, in `plugins/baton/skills/baton-reference/codex-prompt-anatomy.md` and
`plugins/baton/skills/baton-reference/agy.md`.

**codex**
```
codex exec -m gpt-6-astra -c model_reasoning_effort="xhigh"
  -c model_reasoning_summary="none" -c model_verbosity="low" -c features.apps=false
  [-c web_search="disabled"]                                   # read mode only: local files
  -s read-only|workspace-write -C <worktree>
  --output-schema <schema> -o <task>/last.json --json -        # brief on stdin
codex exec resume <thread_id> ... -                            # baton fix
```
`gpt-6-astra` is the strongest model `codex debug models` lists ("Frontier intelligence for the
most demanding work", 2026-10-29); the user's interactive `~/.codex/config.toml` already runs it at
`xhigh`. The model also offers `max` and `ultra`, which baton does not use. Without
`--ignore-user-config` the worker loads that config: enabled plugins and their skills, plugin MCP
servers, and the plugin hooks the user trusted in Codex's `/hooks` (academic ones today; the
trading `desk` guard is not trusted, so the risk lint of §3 still keeps trading briefs away).
Sandbox and approval policy are baton's; web search is off in read mode and Codex's default in
edit mode. Measured on a two-line read brief (2026-10-29): 56,319 input tokens (37,248 cached),
469 output, 29 s. Non-fatal warnings on every run: the ibkr MCP server needs a login, a plugin
`hooks.json` with a Claude `modules` field is skipped, and Codex's skills budget drops every
description and 139 of the user's ~280 skills, as it does in the user's own sessions
(`-c skills.max_context_tokens=100000` would list all of them).
No `--ephemeral`: the rollout under `~/.codex/sessions/` carries live `token_count` events and
`rate_limits`, which baton tails for progress and quota.

**agy** (measured details in `plugins/baton/skills/baton-reference/agy.md`)

- Managed agy worktrees live under `$BATON_AGY_WT_DIR`, default `/tmp/baton-wt` (canonicalised, so
  `/private/tmp/baton-wt` on macOS): agy resolves its workspace to a trusted ancestor such as `~`,
  which would hide the worktree's worker agent; and outside a trusted workspace agy soft-denies even
  reads, so `baton setup` adds `read_file(<root>/)` and `write_file(<root>/)` to agy's
  `permissions.allow`. Codex worktrees stay under `$BATON_HOME/wt/`.
- Since 2026-12-12 (user, baton 0.1.20) one chain for every task (`agy::chain`): Gemini 4 Neon
  (`gemini-4-neon`) at `xhigh` until the Gemini group's buckets are spent, then Claude Opus 5.5
  (`claude-opus-5-5`) at the highest effort `agy models` lists (`high` today; `xhigh` once listed).
  No quota balancing between groups (`agy::BALANCE = 0.0`): Opus takes over only once Neon is out.
  The caller's `--model` and `--effort` still win.
- Since 2026-12-05 (user, Google AI Pro) a chain per task type (`agy::chain`), each tier with its
  own effort, gated by the quota and balanced between agy's two bucket groups (Gemini; Claude and
  GPT, `3p`):
  - implement, bugfix, refactor and any unlisted type (code writing): Claude Opus 5.5
    (`claude-opus-5-5`) at the highest effort `agy models` lists (`high` today; `xhigh` once listed),
    then Neon `high`, Carbon `high`, Hydrogen `high`.
  - review: Carbon `high`, Neon `high`, Opus at its highest, Hydrogen `high`, so the reviewer is a
    different model from the one that wrote the code.
  - research: Carbon, Neon, Opus, Hydrogen, each at `medium` (research reads huge inputs).
  - docs, mechanical, test: Hydrogen `low`, Neon `low`, Claude Sonnet 5.5 `low`.
  - Pass 1 takes the first tier agy lists, the quota allows and whose every metering bucket
    (weekly and 5 h) has at least 25 % left (`agy::BALANCE`, `route::agy_balanced`); pass 2 the
    first listed and allowed one; else the chain's last, which agy refuses itself. A tier's effort
    is used only when agy lists it for the model, else the highest listed. `baton route` shows the
    same order (the balanced tier first, its effort or none for "highest listed"); `baton run
    auto` hands agy to this policy rather than to the route's model. `--model` and `--effort` win.
  - Why (baton ledger since 2026-12-01): every agy task ran Carbon `high`; implement took 41 % of
    Gemini spend, review 20 %, research 19 %, docs and test 10 %; the Gemini weekly bucket was at
    about 0.6 % while the 3p group sat unused at 75 %. Carbon reviews well and codes less well.
  - 0.1.15 called the account Google AI Ultra; agy's banner says Google AI Pro. The 2026-12-01 entry
    below keeps its date but not that name.
- Since 2026-12-01 (user) the chain is Carbon, Neon, Hydrogen: agy 1.5.21 lists
  neither Argon nor Gemini 3.8 Flash (Enterprise only on Antigravity's models page), so both left
  it, and with no quota for any model the run names Hydrogen and agy refuses it itself.
- Since 2026-11-24 (user) the chain starts with Carbon (`gemini-4-carbon`, at `high`, the highest
  effort `agy models` lists for it), then Argon, Neon, Hydrogen as below; a model agy does not list
  is skipped. The text below is the policy of 2026-11-18.
- Model and effort, chosen at run time by the user's policy (2026-11-18, Pro plan; one place,
  `src/agy.rs`): one chain for every task, strongest first. Argon (`gemini-4-argon`, the flagship)
  while its own `gemini-argon-wtu-weekly` bucket allows, then Neon (`gemini-4-neon`), then Hydrogen
  (`gemini-4-hydrogen`). Until 2026-11-18 tool work (mechanical, docs, research, D1) went to
  Hydrogen and judgement work to Argon, else Hydrogen. Each runs at the highest effort `agy models`
  lists for it as `<model>-<effort>` (Argon `high`, Neon and Hydrogen `xhigh` today; the listing is
  free, about 3 s); Gemini 3.8 Flash at its highest is the last fallback when none is listed or has
  quota. The caller's `--model` and `--effort` win; a model from `gemini-4-argon`, `gemini-4-neon`,
  `gemini-4-hydrogen`, `gemini-3.8-flash` that agy no longer lists falls back to the next listed
  one, and any other `--model` is used as given. A model listed bare gets no `--effort` (agy
  refuses one). agy's Claude 5.5 models draw on the `3p` buckets and run only when `--model` names
  them. A failed listing leaves the choice to the quota.
- Worker agent: agy's **default agent**, never `--agent`. Since agy 1.5.17 custom agents
  (`--agent`, `.agents/agents/*`, `~/.gemini/config/agents/*`, plugin agents) are billed at 4x
  (google-antigravity/antigravity-cli#1890, confirmed intentional); until 2026-11-29 baton's
  `baton-worker`/`baton-read-worker` agents put 163 of 168 local agy sessions on that tier. The
  agents' instructions now open the first message, and their tool lists became a PreToolUse hook:
  baton keeps a `baton-gate` entry in `~/.gemini/config/hooks.json` (merged, other keys kept) that
  allows at once when `BATON_AGY_TOOLS` is unset (the user's own sessions) and otherwise runs
  `baton agy-gate`, which allows only the listed tool names and fails closed. Global, because a
  workspace hook would have to be written into the user's folder on read runs. The hook sees
  agy's canonical names (`read_file`, `write_file`, `edit_file`), so both name sets are listed.
  As a backstop each run passes `--settings` denying `command(*)`, `mcp(*)`, `read_url(*)`,
  `execute_url(*)` and `download_url(*)`. `--json-schema` still returns `structured_output` on
  the default agent (it has `finish`). Measured 2026-11-29 on agy 1.5.20 (Claude Sonnet 5.5,
  low): read and edit runs log `agentScript=false`, finish `done`/verified, about 29k-37k input
  tokens per turn (mostly cached); a denied tool shows as `tool call denied by pre-tool hook`,
  which is not counted as a permission block. The default agent hands Claude and GPT models a
  shell-style tool set without grep or listing tools, so on those models workers search less.
- Edit tasks may use `[read_file/view_file, list_dir, find_by_name, grep_search,
  write_file/write_to_file, edit_file/replace_file_content, multi_replace_file_content, finish]`;
  read tasks only `[read_file/view_file, grep_search, finish]`, so baton expands the brief's
  `## Files` into at most 200 absolute paths
  (git's file list, else a walk from each pattern's literal leading folder that prunes folders no
  pattern can reach, within 50,000 entries; a cut list says so). No `run_command`: baton reruns
  the acceptance commands itself, so the worker never needs a shell.
- Read runs pass `--add-dir <root>` and open the first message with the absolute root. Reads
  outside it are refused twice: by the prompt, and by agy's headless soft-deny of file access
  outside the workspace (measured 2026-10-29, agy 1.4.9: `view_file /etc/os-release` gave
  `denied_actions: [read_file]` and ended the turn). A user `read_file(...)` allow rule or
  `allowNonWorkspaceAccess: true` in agy's settings would lift the second guard.
- One long-lived process per task, so fix rounds hit the prompt cache (agy caches only once the
  context passes ~17k tokens; `--conversation` resume reloads everything uncached):
  ```
  agy --input-format stream-json --output-format stream-json --settings <deny json>
      --model <model> [--effort <effort>] --mode accept-edits
      --json-schema <schema> --print-timeout <secs>s  < (baton writes {"event":"user",...} lines)
  ```
  cwd = worktree, stdin always a pipe baton controls (with no credentials agy waits 60 s on a TTY).
  Close stdin to end the session.
- Soft-deny looks like success (exit 0, `status: SUCCESS`, often `response: ""`). Treat as
  `blocked` when any of: `result.denied_actions` non-empty, a `step_update` with `state: ERROR`
  and "permission check failed", the stderr line `jetski: no output produced`, or an empty
  response. Always require `structured_output` to be present.
- Timeouts: `--print-timeout`, then SIGTERM, then SIGKILL. agy ignores SIGALRM; a timed-out
  run exits 0 with partial output, so baton checks `status`.
- Pin `--model`; never `-c` (it picks the last conversation for the cwd and races between
  parallel runs); never an unknown `--mode` (it only warns and runs a default turn).
- Quota: `agy -p /usage --output-format json` is free and returns `remaining_fraction` and reset
  time per bucket. On the Pro plan (2026-11-13) each group has a weekly and a 5 h bucket:
  `gemini-weekly` and `gemini-5h` (Gemini Models: Neon, Hydrogen, Flash), `3p-weekly` and `3p-5h`
  (Claude and GPT models), plus `gemini-argon-wtu-weekly` (Gemini 4 Argon). baton parses any bucket
  by its `window` and skips one it cannot read; each model is gated by the tightest bucket that
  meters it. A successful live read replaces a sticky exhaustion mark on agy, so a run that used up
  Argon does not keep Hydrogen blocked.
- Since 2026-11-24 (agy 1.5.16) `/usage` lists no Argon bucket: one Gemini group (`gemini-weekly`,
  `gemini-5h`) meters Carbon, Argon, Neon, Hydrogen and Flash. Argon is gated by its own bucket only
  when `/usage` lists one, else by the Gemini group's (`agy::meters`).
- Global hooks in `~/.gemini/config/hooks.json` (for example Orca's status hooks) run on every
  worker call and add process start-up time; `baton doctor` reports them.

**claude** (0.2.0: first-class bidirectional worker, `src/claude.rs`)
```
claude -p --output-format stream-json --verbose --no-session-persistence
  --disable-slash-commands --strict-mcp-config --exclude-dynamic-system-prompt-sections
  --model opus --effort xhigh
  # edit mode (isolated worktree):
  --tools "Read,Grep,Glob,Edit,Write,Bash" --permission-mode bypassPermissions --permission-prompts none
  # read mode (strictly read-only):
  --tools "Read,Grep,Glob" --allowedTools "Read,Grep,Glob"
  --disallowedTools "Edit,Write,MultiEdit,NotebookEdit,Bash,WebFetch,WebSearch"
  --permission-mode dontAsk --permission-prompts none --add-dir <worktree>
```
`--bare` would be leaner but needs an API key; a subscription login cannot use it.
Child environment removes `CLAUDECODE`, `CLAUDE_CODE_ENTRYPOINT` and `CLAUDE_CODE_SESSION_ID`, sets
`BATON_WORKER=claude`, and increments `BATON_DEPTH` (all runs refuse `BATON_DEPTH >= 2`).
Pre-flight quota checks cached Claude 5h/7d buckets (`usage.json`) before spawning; `baton route`
and `baton run auto` detect the calling CLI host (`--caller` overrides) and self-exclude the caller
(agy lead: `pi -> claude -> codex -> copilot`; Codex lead: `pi -> agy -> claude -> copilot`; Claude
lead: `pi -> agy -> codex -> copilot`).

Environment: workers get a scrubbed environment (no `*_API_KEY`, `*_TOKEN`, `*_SECRET`,
`KEYFOB*`), `HOME`, `PATH`, `LANG`, and `BATON_TASK`.

## 6. Status file and live progress

`$BATON_HOME/tasks/<id>/status.json`, rewritten at most twice a second:

```json
{"task": "...", "agent": "codex", "model": "gpt-6-astra", "effort": "xhigh", "phase": "working",
 "commands": 9, "last": "cargo test -q", "files": 3, "tests": "12/14",
 "tokens": {"input": 80211, "cached": 70100, "output": 2100},
 "quota": "5h 14% · wk 3%", "started": 1792416557, "updated": 1792416800}
```

`usage.json` stores `{fetched_at, agents: [...]}` for 300 seconds. Each agent has `windows`
(normalized `agent`, `window`, `used`, `resets_at`, `window_secs`, `pace`) or an `error`;
Codex rollout fallback carries `stale: true`. Fetches run in parallel; one source failure does
not hide the others. Claude account files contribute quota fields only. `--refresh` bypasses
the cache. Statusline handlers only read this cache and never start quota commands.

- A failed agy, Claude or Copilot read keeps the last good numbers for up to 5 hours, with `stale`,
  `fetched_at` (when they were read) and `read_error`; `baton usage` prints their age. Routing
  retries a failed read after 5 minutes.
- The Claude entry carries `store`, its account folder. Under another `CLAUDE_CONFIG_DIR` the entry
  and its exhausted mark are ignored and that account's numbers are read. The cache holds one
  Claude entry: reading another account replaces it, with its mark.
- A limit message that names one Claude model ("your Fable limit") fails that run and sets no mark,
  except for Opus, the model that routing starts.
- A lost Codex login (in a run or in the quota read) keeps Codex out of automatic routing and of the
  default reviewer until a live quota read works again. `baton usage`, `doctor` and `route` print
  the fix: `codex logout`, then `codex login`. `baton run codex` still starts it. A Codex that
  cannot be started (not installed) is kept out in the same way.
- A Codex that uses an API key (`plan_type` `api key`) has no limits to read: `run auto` skips it,
  `baton run codex` and the default reviewer use it.

Phases: `starting`, `working`, `verifying`, `done`, `failed`. Human-readable lines go to
`log.txt` and to stdout, so a background Bash task or `claude attach` shows them live.

## 7. Claude Code integration

- Thin subagents `agents/codex.md` and `agents/agy.md`: `model: haiku`, `tools: Bash`,
  `maxTurns: 3`. The body says: run exactly `baton run <agent> --brief <path> --task <id>`
  from the prompt, wait, and return its final JSON line unchanged.
- The plugin's `settings.json` sets `subagentStatusLine` to `baton statusline subagent`. For each
  panel row whose `agentType` is `baton:codex`, `baton:agy`, `codex` or `agy`, it finds the task
  id in `description` or `label` (`baton t-...`), otherwise matches an unclaimed task of that
  agent among the newest 20 status files, starting −5 s…+600 s from the row's `startTime`.
  It prints `{"id": <row id>, "content": "codex · xhigh · 3 files ·
  tests 12/14 · 80k tok · 5h 14%"}`. Other rows are left untouched (no output for them).
- Skill `baton`: the lead's playbook (brief template, when to delegate, routing, review loop).
- Skill `baton-reference`: the command references of all three CLIs, read on demand.
- `hooks/hooks.json`: SessionStart runs `baton doctor --quick` (a few file stats, no network,
  under 20 ms) and prints one line only when something is missing.

## 8. Routing

`baton route` scores each candidate (worker, model, effort):

    score = p_success(type, difficulty) × value(difficulty) − cost_tokens / remaining_tokens × pace

- `type`: implement, refactor, bugfix, test, docs, mechanical, review, research (from the brief's
  verbs and file kinds; the lead can pass `--type`).
- `difficulty` D1–D4 from the number of files, whether acceptance commands exist, and ambiguity
  markers; the lead can pass `--difficulty`.
- `p_success` starts from priors (benchmarks and design intent) and is updated from the ledger
  with a Beta(2,2) prior per (worker, type, difficulty): first-pass verified successes.
- `cost_tokens`: median tokens of past tasks at that difficulty, else a prior.
- `pace` = used fraction of the window ÷ elapsed fraction of the window (≥1 means burning faster
  than the window refills), per window (5 h and weekly), the worse of the two.
- Hard rules: risky briefs go to the lead; D4 or no acceptance commands go to the lead; a worker
  whose remaining quota is below the task's expected cost is skipped.
- Quota and task type pick the worker; model and effort are always that worker's best (§5),
  whatever the difficulty (user, 2026-10-29). Codex: the first of `codex::MODELS` the account's
  `model/list` offers, at its highest listed effort, cached by `baton usage` (2026-11-21; was
  `gpt-6-astra` at `xhigh`, which the free plan lacks). agy: the model
  policy of §5 (2026-12-05): the task type's chain, its first tier with 25 % left in every metering
  bucket moved to the front, each a candidate gated by its own buckets, a later one skipped while
  an earlier one is eligible, with the tier's effort (checked against `agy models` at run time).
  Until 2026-12-05: Carbon, then Argon, Neon, Hydrogen for every task (2026-11-24). Copilot keeps its own difficulty ladder.

## 9. Ledger

`$BATON_HOME/ledger.jsonl`, one line per run, fix and review: task, agent, model, effort, type,
difficulty, status, verified, rounds, tokens, seconds, quota before and after. `baton scorecard`
aggregates it.

## 10. Plugins in three hosts

- One plugin directory serves all three: `.claude-plugin/plugin.json`, `.codex-plugin/plugin.json`
  (with `"hooks": "./hooks/codex.json"` when the Claude hooks use `modules` or `ask`) and a
  root `plugin.json` for agy.
- `baton sync` reads `~/.claude/plugins/installed_plugins.json`, and for each of the user's own
  plugins installs it into Codex (`codex plugin marketplace add` / `codex plugin add`) and into agy
  (`agy plugin install <dir>`), generating the missing manifest and converting hooks:
  `modules` are dropped (Claude Code only), `ask` decisions become `deny` under Codex, and the
  hook command is wrapped in `baton hook-adapt --from <host>` so a Claude-format hook script sees
  Claude-format input under any host. Trading plugins are mirrored to agy only after their guard
  passes the adapter's tests.
- For agy, each skill Claude Code loads is staged as its Claude-native SKILL.md: a Codex adapter
  shim in `skills/<s>/` is replaced by the SKILL.md it points at, the folders a marketplace entry
  lists under `skills` are staged, and a plugin with only a root SKILL.md gets it as a skill. The
  plugin files a skill refers to are copied with it (one over 2 MB stays behind and the sync line
  says so), and `${CLAUDE_PLUGIN_ROOT}` in its Markdown becomes the agy install path: headless agy
  reads inside the installed plugin but soft-denies `~/.claude/plugins/cache/`, and `agy plugin
  install` refuses a symlink leaving the plugin. `.baton-sync.json` records the plugin version,
  its source and the converter version; a change in any of them re-stages the plugin on the next
  `baton sync` (nothing runs it automatically).

## 11. State

`BATON_HOME` defaults to `~/.local/share/baton`: `tasks/<id>/` (brief.md, status.json, log.txt,
events.jsonl, result.json, worktree_env.json, active.lock storing the live PID and the host and PID
namespace in which it is valid), `wt/<id>/` worktrees, `ports/<port>.lock` collision-free port
reservations, `merge-locks/<hash>.lock` per-repository merge locks, `usage.json`, `ledger.jsonl`.

## Worktree environments, ACP driver, rebase-verify & GC (0.2.7)

- **Worktree environment hot-mount & port isolation (`src/worktree_env.rs`)**: Immediately after
  `git worktree add`, baton loads `<repo>/.baton/worktree.json` or `.baton/worktree.toml` (zero-dep
  parser; default zero-config symlinks gitignored `.venv` and `node_modules`, except a `.venv` with
  an editable install of the repository; `share_cargo_target = true` exports
  `CARGO_TARGET_DIR=<repo>/target` when `Cargo.toml` + `target/` exist). It allocates a
  collision-free port in `[port_base..49999]` (`BATON_PORT`, `BATON_URL`, backed by atomic
  `$BATON_HOME/ports/<port>.lock` + `TcpListener` probe), copies `copy_files`, runs `setup` hooks
  in the worktree, and persists `worktree_env.json`. Verification excludes injected paths from
  `out_of_scope` and passes prepared env vars to acceptance commands; injected symlinks are
  stripped right before `git commit`, `accept` and `review` (restored on `baton fix` /
  `--rebase-verify`) and `teardown` hooks + port release run before `git worktree remove`.
- **Native ACP JSON-RPC 2.0 stdio driver (`src/acp.rs`)**: `baton run agy --acp`, `baton run acp`,
  or `--acp-cmd <CMD>` (or `BATON_ACP_CMD`) drives any ACP-compatible stdio agent (`initialize` →
  `session/load` or `session/new` → `session/set_model` → `session/set_mode` → `session/prompt`,
  defaulting to `agy acp --stdio --dangerously-skip-permissions` with global `BATON_AGY_TOOLS`
  hooks). One long-lived child process serves `--auto-fix` rounds with a warm prompt cache, and
  `baton fix` attempts `session/load` warm resume via `meta.thread_id`.
- **Parallel merge queue (`baton accept --rebase-verify`, `src/gc.rs`)**: `baton accept` acquires
  an advisory per-repository `RepoMergeLock` (a system file lock, released when baton dies). With
  `--rebase-verify`, baton rebases the task branch onto the latest `base_branch` (aborting cleanly
  with exit 3 on conflict), restores injected symlinks, re-runs `verify::run` against the rebased
  tree, strips symlinks, and rolls back (`git reset --hard`) with exit 3 if verification fails.
  Commits that were amended or reset away on the base branch, as its reflog shows, are not replayed.
- **Crash self-healing & worktree GC (`baton gc [--dry-run] [--json]`, `src/gc.rs`)**: Detects
  tasks stuck in `starting|working|verifying` without `exit.json` whose PID in `active.lock` (or
  legacy process scan) is dead or now belongs to another program, marks them `interrupted`, removes
  stale `active.lock`, and writes recovery `result.json` + `exit.json`. A PID from another host or
  PID namespace (the Codex sandbox) cannot be looked up: such a task counts as dead, here and in
  `baton wait`, after 5 minutes without a write to `status.json` or `active.lock`; a finished task,
  which a review may hold, after 5 minutes plus the task's timeout. Also removes the
  dead lock that a killed `accept`, `drop`, `fix` or `review` left on a finished task. Reclaims
  closed and orphaned worktrees under `$BATON_HOME/wt` and `$BATON_AGY_WT_DIR` (preserving
  open/interrupted worktrees), sweeps stale port locks, and runs `git worktree prune` on known
  repositories.

## Copilot read worker

`baton run copilot --brief FILE --mode read` adds a third worker through `worker::Worker`.
Omitting read mode is a usage error (`copilot runs read briefs only`), and Copilot cannot review
managed edit tasks. The default model is `auto`, which takes no effort flag; `--model`, `BATON_COPILOT_MODEL` and
`BATON_COPILOT` provide model/binary overrides. Efforts are low, medium, high and xhigh for an explicit model.

The driver reuses Codex's scrubbed environment, process-group cleanup and namespace probe without
changing Codex or agy invocations. It additionally retains Copilot home and GitHub authentication
environment variables and forces `COPILOT_AUTO_UPDATE=false`. A successful user/mount namespace
probe is required and cached once per process. The wrapper mounts a private tmpfs `/tmp`, binds
`meta.worktree` (the git root, else the current folder, as in Codex's read mode), remounts that bind read-only, then execs Copilot. Probe or
mount failure never falls back to a writable run. `BATON_COPILOT_NO_NS=1` is a test-only hook
for fake executables, never set by real runs. The complete recipe and measured CLI behavior are
in `plugins/baton/skills/baton-reference/copilot.md`.

The brief and fixed read-only/result instructions go on stdin. JSONL assistant/tool events drive
progress. The last JSON object in the final assistant message gives status, notes and questions;
otherwise the whole message is notes and the result event's exit code determines success. The
result always has an empty `files_changed`; normal read-mode acceptance checks still run, with
no automatic fix rounds. Premium request usage from the result event is serialized as
`tokens.premium_requests` in status, results and ledger; checkpoints are cumulative, not additive.

Usage reads `gh api /copilot_internal/user` and normalizes premium interactions to a monthly
window, also retaining entitlement, remaining requests, percent remaining and reset date. It uses
the existing five-minute cache and source error handling. Runs refuse below a default floor of
20 requests (`BATON_COPILOT_FLOOR` overrides), protecting an account that permits billed overage.
`baton route --mode read` may add Copilot for difficulty 1–2 only, strictly above that floor;
default edit routing retains its candidates and scores. Copilot's routing cost is one premium
request rather than an estimated token count. `baton doctor` includes installation and version.

## pi worker (0.1.19)

`baton run pi` drives the pi coding agent (`pi --mode json`) on `step-5`, paid from a research
credit grant served through a third-party relay. Because the relay sees everything the model reads,
pi runs in any repository except one whose path names qmri or FlowQmap or contains a fragment listed
in `<baton home>/pi-deny` (`pi::guard`, checked at `run` and again on every turn). That file holds one
lower-case path fragment per line, `#` starts a comment, and pi refuses everything while the file
exists but cannot be read. The guard checks the repository only: pi can still read the rest of $HOME.
Every deployment-specific name lives outside the repository in `<baton home>/pi.json`
(`~/.local/share/baton/pi.json`, `pi::Config`): `provider` (the entry in `~/.pi/agent/models.json`),
`model` (e.g. `relay/step-5`), `secret` (the keyfob secret), `cost_cache` (a JSON file with total,
used, left in CNY, fetched_at), optional `cost_refresh` (argv run under keyfob when the cache is
older than 30 min) and optional `expiry` (a JSON file with expires_at). Without that file pi is
unavailable: `baton run pi` refuses and usage leaves it out. The key reaches pi only through
`keyfob run <secret> --`, inside a user+mount namespace with $HOME read-only, the worktree writable
in edit mode, and the task folder (pi's config copy with only the configured provider, its sessions,
TMPDIR) and `~/.npm` writable. The prompt goes through stdin; the session id is the task id, so
`baton fix` resumes it. Below ¥5 or past expiry pi is unavailable. 402/429/balance/quota
errors mark it exhausted. Where the guard allows it, routing puts pi first in both modes at every
difficulty (only risky briefs stay with the lead).
