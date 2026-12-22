# Working on baton

- Test: `cargo test --locked`. Lint: `cargo clippy --locked --all-targets -- -D warnings`. CI runs both.
- A bug fix comes with a test that fails without it. Tests use fake CLIs, never the real ones.
- Keep diffs minimal. The source is not rustfmt-clean: do not run `cargo fmt` over whole files.
- No new crates without asking. No `unwrap` or `expect` outside tests in new code: return `Res`,
  with the exit codes at the end of DESIGN.md section 2.
- Five files carry the version and must agree: `Cargo.toml`, `Cargo.lock`, and in `plugins/baton/`
  `plugin.json`, `.claude-plugin/plugin.json` and `.codex-plugin/plugin.json`. Pushing a tag
  `vX.Y.Z` publishes a release.
- Trap: a binary run by hand uses your real state. Point `HOME`, `BATON_HOME`, `BATON_AGY_WT_DIR`,
  `CODEX_HOME`, `CLAUDE_CONFIG_DIR` and the `XDG_*` variables at temporary folders. `gc` deletes
  every worktree in `BATON_AGY_WT_DIR` (default `/tmp/baton-wt`) that has no task in `BATON_HOME`,
  and `doctor --quick` can start `baton sync`, which changes the plugins of the other CLIs.
- Trap: `plugins/baton/bin/baton` prefers this checkout's `target/release/baton`, so a release build
  replaces the binary of a plugin loaded from here.
- Trap: do not restore the default SIGPIPE. baton writes prompts to worker stdin, and a worker that
  exits early would kill it. The print macros in `main.rs` handle a closed stdout.
- Trap: `publish` in `main.rs` writes `exit.json` last, because `wait` takes it as the end of a task.
- Trap: run one test suite at a time on a machine. The gc tests look at every process, so two runs see
  each other's and fail.
