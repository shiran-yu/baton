---
name: baton
description: Hand bounded coding work and read-only research bidirectionally between Claude Code, Antigravity (agy), Codex, pi, and Copilot through baton, to save the lead's usage. Use when a task is well specified and checkable by commands (implement with tests, refactor, bugfix with a repro, docs, mechanical edits, a second-opinion review), when the answer is in files on disk and only needs reading (sweep experiment logs or plans for numbers, survey a code base or a paper library, check a claim against a file), before spawning a same-host subagent for such reading, when the user asks to delegate to Claude, Codex, agy/Antigravity, or pi, or asks how much quota each agent has left.
---

# baton: lead the workers (bidirectional)

Any CLI host (Claude Code, Antigravity `agy`, Codex, or shell) can lead while the others do bounded
work. You decide, brief, and judge; workers execute in isolated worktrees (edit) or strictly
read-only mode (read). Every token you spend reading a worker's transcript is a token the
delegation was meant to save, so read only what baton returns.

## When to delegate

Delegate when all hold: the outcome is checkable by commands (tests, build, lint, a script), the
files to touch are known, and no design decision is left open. Keep for yourself: anything that
touches trading, money, `keyfob` or secrets (baton refuses those briefs anyway), architecture and
API decisions, ambiguous requests, and edits too small to brief (a brief costs ~300–600 tokens).
Reading is delegable too, judging is not: see "Read-only research" below.

## 1. Check capacity and pick the worker

```sh
baton usage                                 # remaining for pi, agy, claude, codex, copilot
baton route --brief <file>                  # auto-detects calling host & excludes self
baton route --caller agy --brief <file>     # explicit caller override (claude|agy|codex|pi|none)
```

Follow the route unless you know better; say why if you override it.

### Host-aware routing & self-exclusion (0.2.0)

`baton route`, `baton run auto`, and `baton statusline hint` automatically detect the calling CLI
host from runtime session variables (`CLAUDECODE` / `CLAUDE_CODE_ENTRYPOINT` → `claude`;
`ANTIGRAVITY_*` / `AGY_*` / `GEMINI_CLI` → `agy`; `CODEX_THREAD_ID` / `CODEX_SANDBOX` → `codex`;
`PI_SESSION_ID` → `pi`, overridable via `--caller`) and **never route a caller back to itself**:

| Calling host | Worker priority order | Lead fallback (hard rules / exhausted) |
|---|---|---|
| `claude` (or unset) | `pi` (when allowed) → `agy` → `codex` → `copilot` (read D1–D2) | `claude` |
| `agy` | `pi` (when allowed) → `claude` (CC 5h & 7d > 0%) → `codex` → `copilot` (read D1–D2) | `agy` |
| `codex` | `pi` (when allowed) → `agy` → `claude` → `copilot` (read D1–D2) | `codex` |
| `pi` | `agy` → `claude` → `codex` → `copilot` (read D1–D2) | `pi` |

Nested delegation is guarded by `BATON_DEPTH` (max depth 2) to prevent infinite agent loops.

### Worker model & effort policy

Every worker runs at its strongest model and highest effort (reliability over cost; caller
`--model` and `--effort` always win — never lower them to save quota):

- **claude** (`baton run claude`): `opus` at `xhigh` via headless `claude -p --output-format stream-json --verbose --no-session-persistence`. In `edit` mode it runs inside baton's isolated worktree with `Read,Grep,Glob,Edit,Write,Bash`; in `read` mode it is strictly confined to `Read,Grep,Glob` (`--disallowedTools Edit,Write,MultiEdit,NotebookEdit,Bash,WebFetch,WebSearch`, `--permission-mode dontAsk`). Edit mode is not sandboxed: Bash runs without permission prompts and can reach files outside the worktree, so use it only with briefs and repositories you trust. Gated by cached Claude Code 5h and 7d quotas.
- **agy** (`baton run agy`, or native ACP via `baton run agy --acp` / `baton run acp [--acp-cmd CMD]`): Gemini 4 Neon (`gemini-4-neon`) at `xhigh` until Gemini quota is spent, then Claude Opus 5.5 (`claude-opus-5-5`) at its highest listed effort (`BALANCE = 0.0`). ACP mode uses JSON-RPC 2.0 over stdio (`agy acp --stdio` by default) with warm `session/load` resume on `baton fix`.
- **codex** (`baton run codex`): the strongest model the account lists (`gpt-6-astra`, `gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-6-luna`) at its highest supported effort. Never routed automatically while its login is lost; `baton usage` then prints the fix.
- **pi** (`baton run pi`): `step-5` at `max` thinking (via `~/.local/share/baton/pi.json`; any repo except `qmri`/`FlowQmap` and paths listed in `~/.local/share/baton/pi-deny`, while balance ≥ ¥5 and unexpired). Never send `qmri`/`FlowQmap` code or a listed repository to pi.
- **copilot** (`baton run copilot --mode read`): read-only D1–D2 checks only, in a read-only namespace above the premium-request floor.
- The opencode/DeepSeek worker was retired (`OPENCODE_ROUTED = false`).

## 2. Write the brief

Save it under the repo's `.baton/` (git-ignored) as Markdown with these headings:

~~~markdown
## Goal
What done means, in a few sentences.

## Files
src/parser/**
tests/parser_*.rs

## Forbidden
New dependencies; changing the public API; touching CI.

## Acceptance
```
cargo test -q
cargo clippy --all-targets -- -D warnings
```

## Context
Pointers, not pasted code: "the tokenizer lives in src/lexer.rs; follow its error style".
~~~

`## Files` takes one path or glob per line, without remarks; an edit run refuses "a.txt, b.txt" and
"a.txt (new)".

Make acceptance commands strong enough that passing them means done: baton reruns them itself.

## 3. Dispatch

- **From Claude Code** (panel row): invoke relay subagent `baton:agy`, `baton:codex`, `baton:pi`,
  or `baton:copilot` with prompt `brief: /abs/path/.baton/brief-x.md` (plus `flags: --mode read`
  for a read brief).
- **From Antigravity (`agy`)**: invoke relay subagent `claude` (`baton:claude`), `codex`, `pi`, or
  `copilot`, OR run `baton run claude --brief <file> --json` (or `baton run auto --brief <file> --json`)
  in the shell.
- **From Codex or shell**: run `baton run <agy|claude|pi|auto> --brief <file> --json` (or
  `--detach` + `baton wait <task> --max 570`).

Zero lead tokens while it runs: `baton run <worker> --brief <file> --json` in a background command;
several independent tasks can run in parallel, each in its own worktree.

Do not pass `--timeout` below the default 1800 s: shorter limits often stop a worker before it
finishes.

## 4. Judge

The result is one JSON object: `status`, `verified` (baton's own check: diff present, files in
scope, acceptance rerun), `files_changed`, `diffstat`, `out_of_scope`, `acceptance`, `notes`,
`questions`, `tokens`.

- `verified: true` and the diffstat fits the goal → read the diff (`baton show <task> --diff`),
  skim for design problems the tests cannot see, then `baton accept <task>` (use
  `baton accept <task> --rebase-verify` when merging parallel worktrees onto a moving base branch:
  it takes a per-repo merge lock, rebases onto `base_branch`, re-runs acceptance, and rolls back
  with exit 3 on conflict or test failure). Read what `accept` prints: it also merges a task that
  failed verification, and says so. If the worktree still holds files that were not merged
  (git-ignored results such as `outputs/`, a changed `copy_files` file, files the acceptance rerun
  wrote), it lists them and keeps the worktree: copy what you need, then `baton drop <task>`.
- For larger diffs, get a second opinion first: `baton review <task>` (auto-picks a reviewer other
  than the worker, and other than the caller unless Codex cannot run) or explicit
  `--by <agy|claude|codex>`.
- Fixable problems → write the fix list to a file and `baton fix <task> --notes <file>`. Two
  rounds at most, then take it over yourself.
- `needs_decision` → answer the `questions` in a notes file and `baton fix`.
- `verified: false` with `out_of_scope` → decide whether the extra files were needed; widen
  `## Files` and fix, or drop. After a `--no-worktree` run the list also holds files that were
  uncommitted before it started: do not revert them.
- `baton wait` exits 1 with "was interrupted" → the run was killed: `baton gc`, then fix or drop.
- After crashes or batches of tasks, run `baton gc [--dry-run] [--json]` to mark dead tasks
  `interrupted`, unlock tasks whose `accept` was killed, reclaim closed/orphan worktrees and stale
  port locks, and prune git worktrees.

## Worktree environments (`.baton/worktree.toml`)

Managed edit worktrees automatically hot-mount gitignored `.venv` and `node_modules` symlinks and
reserve collision-free `BATON_PORT` / `BATON_URL` env vars (available to setup hooks, workers, and
acceptance commands). Override per repo with `.baton/worktree.toml` (or `.json`): `symlinks`,
`copy_files`, `share_cargo_target`, `port_base`, `setup`, and `teardown`. Injected symlinks are
excluded from `out_of_scope` and stripped before committing.

- Each Rust worktree builds into its own `target/`. `share_cargo_target = true` exports
  `CARGO_TARGET_DIR=<repo>/target` instead, which saves the first full build, but then the base
  repository and parallel tasks can run each other's binaries.
- `.venv` is the base repository's own environment. It is not linked when it has an editable install
  of the repository; use `setup = ["uv sync --frozen"]` there. Never put `uv sync` or `uv run` in
  Acceptance with a linked `.venv`: uv changes the base environment. Call `.venv/bin/python`.

Tell the user in one line what you delegated, to whom, and the outcome with its token count.

## Read-only research

When the answer sits in files and only needs reading, send it to another worker with `--mode read`
instead of burning the lead's context: sweeping experiment plans and logs for numbers, surveying a
code base or paper library, checking a claim against its source, extracting a table. Read mode makes
no worktree and needs no git repository (`--no-worktree` is implied); run it from the project
folder.

The four headings stay (baton checks them); fill them for reading:

~~~markdown
## Goal
The question, and the answer's shape: "each finding as one line: claim, number, file:line".
## Files
The reading list as paths or globs. Nothing is written, so this bounds the reading, not edits.
## Forbidden
Writing any file; a number not quoted from a file; conclusions beyond what the files state.
## Acceptance
```
true
```
## Context
What is already known or ruled out, so the worker does not re-derive it.
~~~

The answer comes back in the result's `notes`. Keep the synthesis for yourself, and re-read any
number at its cited `file:line` before relying on it.

## Quota discipline

- `baton usage` before a batch of work; `baton route` already weighs remaining quota and pace.
- Batch related changes into one brief rather than many small ones; never trade model or effort for
  quota.
- Do not resume agy or claude conversations; baton starts fresh runs with brief + current diff for
  fix rounds on purpose (keeping user interactive session lists clean).

## Reference

Command maps, flags and measured usage of the supported CLIs: the `baton-reference` skill.
