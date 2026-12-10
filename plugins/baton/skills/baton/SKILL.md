---
name: baton
description: Hand bounded coding work and read-only research from Claude Code to Codex or Antigravity (agy) and check it, to save the lead's usage. Use when a task is well specified and checkable by commands (implement with tests, refactor, bugfix with a repro, docs, mechanical edits, a second-opinion review), when the answer is in files on disk and only needs reading (sweep experiment logs or plans for numbers, survey a code base or a paper library, check a claim against a file), before spawning a Claude subagent for such reading, when the user asks to use Codex, agy or Antigravity, or asks how much quota each agent has left.
---

# baton: lead the workers

You are the lead. Codex and agy do bounded work; you decide, brief, and judge. Every token you
spend reading a worker's transcript is a token the delegation was meant to save, so read only
what baton returns.

## When to delegate

Delegate when all hold: the outcome is checkable by commands (tests, build, lint, a script), the
files to touch are known, and no design decision is left open. Keep for yourself: anything that
touches trading, money, `keyfob` or secrets (baton refuses those briefs anyway), architecture and
API decisions, ambiguous requests, and edits too small to brief (a brief costs ~300–600 tokens).
Reading is delegable too, judging is not: see "Read-only research" below.

## 1. Check capacity and pick the worker

```sh
baton usage                       # remaining for claude, agy (gemini 5h and wk), codex, copilot
baton route --brief <file>        # worker, model, effort and the reason
```

Follow the route unless you know better; say why if you override it.

Every worker runs at its highest effort, with the user's own plugins and skills (user, 2026-10-29:
reliability over cost): Codex the strongest model its account lists (`gpt-6-astra`, then
`gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-6-luna`; the free plan gets Terra) at that model's highest
effort (Terra: `ultra`), read by `baton usage`, with the user's `~/.codex/config.toml`.
agy picks its model by the user's policy (2026-12-05, Google AI Pro), a chain per task type, each
model where `agy models` lists it, at the tier's effort if agy lists it, else the highest listed:

| Task type | Chain |
|---|---|
| implement, bugfix, refactor, other (code writing) | **Claude Opus 5.5** (`claude-opus-5-5`, highest listed: `high`), Neon `high`, Carbon `high`, Hydrogen `high` |
| review | **Carbon** (`gemini-4-carbon`) `high`, Neon `high`, Opus highest, Hydrogen `high` |
| research | Carbon, Neon, Opus, Hydrogen, all `medium` |
| docs, mechanical, test | **Hydrogen** (`gemini-4-hydrogen`) `low`, Neon `low`, Claude Sonnet 5.5 `low` |

- Quota balancing: agy has two bucket groups, Gemini (`gemini-5h`, `gemini-weekly`) and Claude/GPT
  (`3p-5h`, `3p-weekly`). The first tier whose buckets all have at least 25 % left wins; if none
  has, the first tier with any quota; with no quota at all the run names the chain's last and agy
  refuses it with its own message.
- Review runs on a different model from the one that writes code (Carbon reviews well, codes less
  well). Argon and Gemini 3.8 Flash left on 2026-12-01 (Enterprise only on Antigravity's models page).
- Your `--model` and `--effort` win (the caller's effort is passed as given).

`baton route` and `baton run agy` without `--model` apply these tiers, each model gated by the
tightest bucket that meters it. Routing picks the worker, never a weaker model or effort. Do not
pass `--model` or `--effort` to save quota.

Worker priority (user, 2026-12-10): **pi first in competition repos** (under `~/code/comps/`),
then **agy, then Codex**, then Copilot for small read briefs.
Routing takes the first eligible worker in that order; score only breaks ties. When agy is used up
and Codex is out, the lead (Claude) does the work itself: that is the user's choice, not a fallback
to avoid.

- The opencode/DeepSeek worker was retired on 2026-12-10 (user): routing, `baton usage` and the
  quota line no longer show it, and `baton run opencode` refuses. Do not use DeepSeek.
- Codex is on the free plan without credit (2026-11), hence after agy.
- pi (2026-12-10): the pi coding agent on `step-5` (a research credit grant via a relay configured in
  `~/.local/share/baton/pi.json`; heavy use may get
  it extended, so use it as much as possible). In a repo under `~/code/comps/` route **every** task
  to `baton:pi` first, edit and read mode alike (code, reviews, analysis, judging), at every
  difficulty, while the grant has at least ¥5 left and has not expired (`baton usage`, `pi ¥…` on
  the quota line). The model sits behind a third-party relay: `baton run pi` refuses any repo outside
  `~/code/comps/` and anything named qmri or FlowQmap. Never send other code to pi.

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

Make acceptance commands strong enough that passing them means done: baton reruns them itself.

## 3. Dispatch

Visible in the agent panel (recommended): call the Agent tool with `subagent_type` `baton:agy`
or `baton:codex`, a description naming the job, and a prompt of one line:
`brief: /abs/path/.baton/brief-x.md` (with `flags: --mode read` for a read brief). The panel row
shows live progress (`codex · xhigh · 3 files · tests 12/14 · 80k tok · 5h 14%`).

Zero lead tokens while it runs: `baton run <worker> --brief <file> --json` with Bash
`run_in_background: true`; you are notified when it exits. Several independent tasks can run at
once; each gets its own worktree.

## 4. Judge

The result is one JSON object: `status`, `verified` (baton's own check: diff present, files in
scope, acceptance rerun), `files_changed`, `diffstat`, `out_of_scope`, `acceptance`, `notes`,
`questions`, `tokens`.

- `verified: true` and the diffstat fits the goal → read the diff (`baton show <task> --diff`),
  skim for design problems the tests cannot see, then `baton accept <task>`.
- For larger diffs, get a second opinion first: `baton review <task> --by agy` (or `--by codex`).
- Fixable problems → write the fix list to a file and `baton fix <task> --notes <file>`. Two
  rounds at most, then take it over yourself.
- `needs_decision` → answer the `questions` in a notes file and `baton fix`.
- `verified: false` with `out_of_scope` → decide whether the extra files were needed; widen
  `## Files` and fix, or drop.

Tell the user in one line what you delegated, to whom, and the outcome with its token count.

## Read-only research

When the answer sits in files and only needs reading, send it to Codex instead of a Claude subagent:
sweeping experiment plans and logs for numbers, surveying what a code base or a paper library says
on a question, checking a claim against its source, extracting a table. Run with `--mode read`:
Codex gets a read-only sandbox with web search off, so local files only. Read mode makes no
worktree and needs no git repository, so `--no-worktree` is implied; run it from the project
folder. Several read briefs can run at once, one per slice of the material. agy reads too, inside
or outside git, and writes nothing into the folder (its read-only agent lives in
`~/.gemini/config/agents/`): baton names the absolute folder as its workspace, forbids anything
outside it (agy's headless mode also denies reads outside the workspace), and expands `## Files`
into at most 200 explicit paths, because the read agent has no listing or file-search tools (only
`view_file` and `grep_search`). So list what to read in `## Files`, with a literal leading folder
(`src/**`, not `**/*.rs`) in a large folder outside git.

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

The answer comes back in the result's `notes`. Keep the synthesis for yourself: what the findings
mean, which matter, ranking, and anything the user will act on. Before relying on a number,
re-read it at its cited `file:line`.

Copilot is for bounded read-only checks completed in one prompt, never judgement. Use
`baton run copilot --brief <file> --mode read` (or relay through `baton:copilot`); each run costs
one premium request out of 200 a month, whatever the number of tool calls. Baton requires a
read-only namespace and refuses at or below its premium-request floor, as routing does. An ended
subscription shows as `copilot unavailable: subscription ended` in usage, routing and runs.

## Quota discipline

- `baton usage` before a batch of work; `baton route` already weighs remaining quota and pace.
- With the user's plugins loaded, a two-line read brief took Codex 56k input tokens (37k cached)
  and agy on Opus 13k (10k cached). Batch related changes into one brief rather than many small
  ones; never trade model or effort for quota.
- Do not resume agy conversations; baton starts fresh runs for agy fixes on purpose.

## Reference

Command maps, flags and measured usage of the supported CLIs: the `baton-reference` skill.
