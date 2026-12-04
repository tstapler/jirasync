# AGENTS.md

## Architecture
Ports and adapters: `src/domain` (pure), `src/ports.rs` (traits), `src/adapters`
(acli, REST, store), `src/app*` (use cases), `src/main.rs` (CLI). Tests use the
fake backend in `src/app/tests.rs` or recorded-shape fixtures; no test touches
the network. Keep `cargo clippy --all-targets -- -D warnings` and `cargo test`
(also `--features rest`) green.

## Rules
- Never write to a real Jira from development or tests. Write paths are tested
  with the fake backend or `--dry-run`.
- The repo is public. No employer or host names, real project keys, people names
  or real issue content anywhere (use `example.atlassian.net`, `PROJ-123`, `Alice`).
- Never print or log an API token.

## Findings log
Whenever you discover a Jira, acli or REST behavior or limitation, append a dated
entry to `FINDINGS.md` stating how it was verified, then add or update a test or a
feature so the tool encodes it.
