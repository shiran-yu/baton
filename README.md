<p align="center"><img src="docs/img/hero.jpg" alt="baton: one lead, many hands" width="100%"></p>

**baton** lets Claude Code lead while OpenAI's **Codex CLI** and Google's **Antigravity CLI**
(`agy`) do the bounded work. The lead writes a short brief; a worker implements it in its own git
worktree; baton checks the claim itself (diff present, files in scope, acceptance commands rerun)
and hands back one small JSON result. The lead spends its tokens on decisions and review, not on
typing code, and every subscription you pay for gets used.

One Rust binary, three hosts: the same plugin installs into Claude Code, Codex and Antigravity,
so any of the three can hand work to the others.

## What it looks like

In Claude Code, a delegated task is a row in the agent panel, updated live:

```
● baton:codex  Parser error recovery     codex · medium · 4 files · tests 38/38 · 92k tok · 5h 9%
● baton:agy    Docs for the CLI flags    agy · flash-low · 2 files · 31k tok · wk 47% left
```

When it ends, the lead reads a result like this and nothing else:

```json
{"task":"t-20261019-143210-9f2c","agent":"codex","status":"done","verified":true,
 "files_changed":["src/parser.rs","tests/parser_errors.rs"],"diffstat":"+212 -31 in 2 files",
 "out_of_scope":[],"acceptance":[{"command":"cargo test -q","passed":true,"tail":"38 passed"}],
 "rounds":1,"tokens":{"input":190369,"cached":156288,"output":5927},"seconds":312}
```

## Why it saves tokens

Every number below was measured on a real machine (details in
[`baton-reference`](plugins/baton/skills/baton-reference/)):

| | Default start | baton's lean start |
|---|---|---|
| Codex fixed prompt per call, uncached part (user config with 37 plugins) | 14,292 tokens | **2,459** |
| Antigravity fixed prompt per call (default agent vs a lean worker agent) | 11,906 tokens | **572** |
| Lead's cost per delegated task | the whole implementation | a brief (~400) + one result (~300) + the diff it chooses to read |

Fix rounds stay cheap too: Codex resumes the same thread with its prompt cache warm, and agy keeps
one stream session open per task, because a resumed agy conversation reloads everything uncached.
When acceptance fails, baton sends the failures back to the worker itself before the lead ever
looks (`--auto-fix`).

## How it works

```mermaid
flowchart LR
    L["Claude Code<br/>(lead)"] -- "brief.md" --> B{{"baton"}}
    B -- "lean profile,<br/>own worktree" --> C["Codex CLI"]
    B -- "lean agent,<br/>stream session" --> A["Antigravity CLI"]
    C -- "result + diff" --> B
    A -- "result + diff" --> B
    B -- "verify: diff, scope,<br/>rerun acceptance" --> B
    B -- "one JSON line" --> L
    C -. "baton run claude / agy" .-> B
    A -. "baton run claude / codex" .-> B
```

- **Route by difficulty and quota.** `baton route` scores each worker, model and effort by how
  likely it is to finish this kind of task first time (learned from your own ledger), the tokens
  it usually takes, and how fast you are burning each subscription's 5-hour and weekly windows.
- **Quota for all three, free.** `baton usage` reads Codex limits from its app-server, agy's from
  `/usage`, and Claude's from the status line's store; none of these spends a token.
- **Guard rails.** Briefs that touch secrets or trading are refused for workers. Workers get a
  scrubbed environment. agy workers have no shell at all: baton runs the tests.

## Install

```sh
claude plugin marketplace add shiran-yu/baton
claude plugin install baton@baton
```

Then ask Claude Code to "set up baton" (the `setup` skill), or run `baton setup` yourself. It
builds or downloads the binary, installs the [Codex CLI](https://developers.openai.com/codex/cli)
and the [Antigravity CLI](https://antigravity.google/docs/cli/) if they are missing and tells you the one login command for each, grants agy
read and write on baton's worktree directory only, mirrors your plugins into both, and checks
everything with one tiny call each. Every install and config change asks first.

## Use

Ask Claude Code to delegate ("have Codex implement this with tests", "get agy to write the docs"),
or drive it yourself:

```sh
baton usage                                   # remaining quota of claude, codex, agy, copilot
baton route --brief .baton/parser.md          # who should do it, with which model and effort
baton run codex --brief .baton/parser.md      # run, verify, print the result
baton show <task> --diff                      # read the diff
baton fix <task> --notes .baton/fixes.md      # send fixes back to the same worker
baton accept <task> [--squash] [--rebase-verify] # rebase + re-verify + merge the task branch
baton gc [--dry-run] [--json]                 # self-heal crashed tasks, prune closed/orphan worktrees & ports
baton scorecard                               # first-pass success and tokens, per worker and task type
```

A brief is Markdown with `## Goal`, `## Files`, `## Forbidden` and `## Acceptance` (a code block
of commands that must pass). See the [lead's playbook](plugins/baton/skills/baton/SKILL.md).

## Status

0.1.6, built by baton itself: after the first core, every part was briefed by Claude Code,
implemented by Codex in its own worktree, verified by baton and reviewed before merging.

| Part | State |
|---|---|
| Codex and Antigravity drivers, worktrees, verification, auto-fix, detach and wait | done |
| Quota for the lead and workers (`baton usage`), status-line and agent-panel rows | done |
| Routing by difficulty and quota, ledger and scorecard | done; priors still being tuned from the ledger |
| `baton sync` (Claude Code plugins into Codex and agy, with hook conversion) | done; trading plugins stay out of agy until their guards are proven there; an older Codex copy is replaced; my-status-bar is excluded |
| Automatic sync: each session start (`doctor --quick`) runs `baton sync` in the background when Claude Code's plugin list changed (log `$BATON_HOME/sync.log`; `BATON_NO_AUTO_SYNC=1` turns it off) | done |
| `baton sync --to opencode` (a default host where opencode is installed): skills staged as for agy into `$BATON_HOME/opencode-plugins/`, linked into `~/.config/opencode/skills/`, then `opencode reload`; hooks, agents and MCP servers are not converted, so trading plugins stay out | done |
| opencode worker: DeepSeek v4.1 Flash (free) at `max`; retired 2026-12-10 (`OPENCODE_ROUTED = false`: not routed, read, shown or synced by default; `baton run opencode` refuses) | retired |
| pi worker (0.1.19): the pi coding agent on `step-5` (a research credit grant via a relay) at `max` thinking (its top reasoning_effort); provider, model, keyfob secret and balance files come from the local `~/.local/share/baton/pi.json` (pi unavailable without it); key only through `keyfob run <secret>`, in a user+mount namespace ($HOME read-only); fix rounds resume its session. Any repository except qmri/FlowQmap and paths matching a line of `~/.local/share/baton/pi-deny` (one lower-case path fragment per line, `#` comments); routed first there in edit and read mode while the grant has ≥ ¥5 and is unexpired (`PI_ROUTED`) | done |
| agy chain Carbon (`gemini-4-carbon` at `high`), Neon, Hydrogen (Google AI Pro, agy 1.5.21: Argon and Flash are Enterprise-only and left the chain) | done; replaced 2026-12-05 |
| agy chain per task type (0.1.16): code writing on Claude Opus 5.5, review and research on Carbon, docs/mechanical/test on Hydrogen low; a tier whose buckets are under 25 % yields to the other group (Gemini vs 3p) | done; replaced 2026-12-12 |
| agy chain (0.1.20): every task runs Gemini 4 Neon at `xhigh` until Gemini quota is spent, then Claude Opus 5.5 at its highest listed effort (`BALANCE = 0.0`) | done |
| Bidirectional CLI-to-CLI delegation & `claude` worker (0.2.0): `baton run claude` (`claude -p --output-format stream-json --verbose --no-session-persistence`, `opus` at `xhigh`, edit worktree vs strictly read-only tools, `BATON_DEPTH < 2` anti-recursion guard, pre-flight Claude 5h/7d quota gate), `baton review [--by claude]` (auto-picks a reviewer other than the worker, and other than the caller unless Codex cannot run), host-aware self-excluding `route`/`auto`/`statusline hint` (`--caller claude\|agy\|codex\|pi\|none`), and `agents/claude.md` relay | done |
| Worktree env hot-mount & port isolation, native ACP driver, rebase-verify merge queue & GC (0.2.7): `.baton/worktree.toml`/`.json` symlinks/copy/setup/teardown + optional shared `CARGO_TARGET_DIR` (off by default) + `$BATON_PORT`/`$BATON_URL` lock allocator; `baton run acp` / `--acp` / `--acp-cmd` JSON-RPC 2.0 stdio driver with `session/load` warm resume; `baton accept --rebase-verify` with per-repo merge lock & rollback; `baton gc [--dry-run] [--json]` crash self-healing & orphan worktree/port reclamation | done |
| `baton setup` and release binaries for macOS and Linux (x86_64, arm64) | done |
| Live token counts and quota for Codex while it works; quota and auth failures stop routing to that agent | done |

Design: [DESIGN.md](DESIGN.md).

## Licence

CC BY-NC-SA 4.0. OpenAI's codex plugin, an optional entry in this marketplace that baton does not
need, is Apache-2.0. Codex, Claude Code and Antigravity are products of their respective
companies; baton is an independent tool and is not affiliated with any of them.

GitHub Copilot CLI is also available for bounded read-only checks:

```sh
baton run copilot --brief /path/to/folder/brief.md --mode read --effort medium --json
baton route --brief /path/to/folder/brief.md --mode read --difficulty 1 --json
```

Copilot runs in the folder Codex's read mode uses (the git root, else the current folder), mounted read-only in a required `unshare` namespace with a
private `/tmp`. It refuses edit mode, missing namespaces, and fewer than 20 premium requests
remaining (`BATON_COPILOT_FLOOR` overrides). `baton usage` reads its monthly quota through
`gh api /copilot_internal/user`; missing or failing `gh` produces an error row. Routing can
select Copilot only for read briefs of difficulty 1–2 above the floor. The default model is
`auto` (the student plan refuses every explicit model; auto picks `gpt-5.6-luna`), overridable with
`--model` or `BATON_COPILOT_MODEL`; `BATON_COPILOT` selects the
binary. One run costs one premium request on the measured 200-request monthly account; the
result and ledger record `tokens.premium_requests`. Copilot has no automatic fix rounds or
`baton review --by copilot`. The `baton:copilot` relay and
[CLI reference](plugins/baton/skills/baton-reference/copilot.md) describe the flags and events.
`BATON_COPILOT_NO_NS=1` is exclusively a fake-worker test hook; normal runs never set it.
