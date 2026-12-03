# Requirements: jirasync

**Date**: 2026-12-03
**Type**: new service (local-only personal CLI)

## Problem Statement
Analyzing and editing a Jira backlog means interactive CLIs/TUIs or ad-hoc scripts. There is no mirror+merge tool: nothing keeps a local, analyzable copy of issues that can also be edited and written back safely. (Prior art checked: go-jira, jira-cli, fjira, jiratui are interactive; `docspan` is the design model for sync semantics.)

## Users / Consumers
A single engineer, plus jq/python/duckdb scripts reading `index.jsonl`.

## Success Metrics
- `pull` mirrors a 456-issue project to `issues/<KEY>.json` plus a normalized `index.jsonl`, incrementally on re-run.
- `push --dry-run` prints a field-level diff; real push needs `--yes`/confirm and refuses on remote drift.
- `cargo clippy -- -D warnings` and `cargo test` pass; three-way merge matrix, dry-run, allowlist and conflict paths covered with a fake backend.

## Constraints
- Live Jira is shared: NEVER write to it during development/tests. Read-only verification only.
- Generic: no employer-specific hostnames in code or committed defaults.
- Local-only git repo; no remote, no push; no secrets committed.
- Rust; ports-and-adapters; thiserror (lib) / anyhow (main); clap; tokio.

## Scope
### In Scope
Config (`jirasync.yaml`), `pull`/`push`/`status`/`create`-via-push, three-way merge with XDG base snapshots, conflict files, `AcliBackend` (v0), `RestBackend` (feature `rest`, stubbed), bounded concurrency, 429 backoff.

### Out of Scope
Comments, attachments, worklogs, sprints/boards, custom fields write-back, deleting issues, any GUI, publishing.

## Open Questions
- acli cannot edit parent/priority or delete links (only REST can).
- Direction semantics of `acli link create --out/--in` cannot be verified without a write.
- Keychain token lookup beyond macOS `security`.
