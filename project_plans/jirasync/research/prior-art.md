# Research (condensed; stack/features/architecture/pitfalls)

Read: `docspan --help`, `docspan pull --help`, `src/docspan/core/{merge,state}.py`.

- **State design to reuse**: per-file base snapshot in XDG state (not in repo); outcomes up-to-date / local-only / fast-forward(first-sync) / merged / conflict; `--dry-run` classifies without writing. docspan merges text with merge3; jirasync merges per *field* instead (issues are structured).
- **acli quirks** (verified by running `acli jira workitem --help`, `edit/create/transition/link --help`, `--generate-json`): `search --fields` limited; `view KEY --fields '*all' --json` gives full raw (`fields.*`, ADF description, `issuelinks`, `parent`). `edit` has summary/description(-file)/labels/--remove-labels/assignee only (no parent/priority); `transition --key --status --yes`; `link create --out --in --type --yes`; `create` via flags or `--from-json` (projectKey, type, summary, description ADF, labels, parentIssueId, assignee).
- **Fixture**: `cap-planning/jira/issues/*.json` (456 raw `view` outputs) used read-only to confirm field extraction shape.
- **Pitfalls**: 429s (acli: sniff stderr); JQL `updated >=` has minute resolution and server/user tz skew -> subtract a safety margin; ADF description round-trips (compare structurally, never as text); non-atomic writes corrupt mirror -> tmp+rename; volatile raw fields can make every issue look "changed" -> verify second pull is up-to-date on real data; never log tokens (redacting `Secret`).
- **Stack**: tokio (process, Semaphore/buffer_unordered), clap derive, serde_json/serde_yaml, thiserror, anyhow, chrono, sha2 (state dir key), reqwest optional (feature `rest`).
