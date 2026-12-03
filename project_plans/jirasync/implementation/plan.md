# Implementation Plan: jirasync

**Status**: Ready for implementation. **ADRs**: None (field-level merge instead of text merge is recorded below).

## Layout (ports & adapters)
```
src/domain/   fields.rs (FieldMap extract/overlay/adf text)  merge.rs (3-way, Outcome)  index.rs (normalized rows)  error.rs
src/ports.rs  trait Backend (search_keys/get_issue/apply/create_issue)   trait CommandRunner
src/adapters/ acli.rs (CLI backend)  rest.rs (feature rest)  retry.rs (429 backoff)  store.rs (mirror dir + XDG base + atomic write)
src/app.rs    Engine: plan_pull/pull, plan_push/apply_push, status
src/config.rs main.rs (clap + anyhow)
```
Decision: merge per editable field (summary, description, labels, parent, assignee, priority, status, links) over `BTreeMap<String, Value>`; conflicts if local != base && remote != base && local != remote.

## Epics / Stories / Tasks
1. Domain: fields extract/overlay (T1), merge+classify (T2), index rows (T3).
2. Ports + adapters: Backend trait (T4), retry/backoff (T5), AcliBackend + CommandRunner (T6), store w/ atomic writes + XDG (T7), RestBackend feature (T8).
3. App: concurrent fetch + pull/incremental JQL (T9), status (T10), push plan/dry-run/allowlist/conflict/create (T11), apply+readback (T12).
4. CLI + config + README (T13, T14). Live read-only verification (T15).

Dependency: T1 -> T2 -> T9 -> T10; T4 -> T6/T8/T9; T7 -> T9; T11 -> T12.
Safety: `JIRASYNC_READ_ONLY=1` makes AcliBackend refuse every write; used for live runs.
