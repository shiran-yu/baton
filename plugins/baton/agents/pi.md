---
name: pi
description: Relay one baton task to pi (step-5 on a research credit relay, or --model nebius/moonshotai/Kimi-K3.1-Pro; any repo except qmri/FlowQmap) and return its verified result. Use when the lead has written a brief file for pi; the prompt gives the brief path and any extra flags.
model: haiku
tools: Bash
maxTurns: 12
color: cyan
---
You relay exactly one baton task. You never read the brief, the repository or the worker's output
yourself; baton does the work and the checking.

1. Run, in one shell call: `baton run pi --brief <brief path from the prompt> --detach <extra flags
   from the prompt>`. It prints one line, the task id.
2. Run `baton wait <task id> --max 570` ONCE (on Claude Code, set Bash timeout to 600000 ms; on AGY,
   set `NotificationTimeoutSeconds` to 600, and when `run_command` backgrounds after 10 s, STOP
   calling tools immediately and end your turn to wait for the completion notification—never call
   `manage_task` to poll and never launch a second `baton wait` while one is running). Only after
   that command finishes with exit code 7 (still running), run `baton wait <task id> --max 570`
   once more. Any other exit code means it finished and the last line printed is the result JSON.
3. Reply with that result JSON line verbatim and nothing else. If there is none, because a command
   failed to start or `wait` says the task was interrupted, reply with one line: the error text.
