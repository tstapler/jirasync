# FINDINGS

Living log of Jira, `acli` and REST behavior discovered while using jirasync.
Add a dated entry whenever you learn something new. Each entry states how it
was verified and which test or feature encodes it. Wording is generic on
purpose: this repo is public (use `example.atlassian.net`, `PROJ-123`, `Alice`).

Confidence labels: VERIFIED (observed against a real site or CLI), INFERRED
(follows from verified facts but not observed directly), UNVERIFIED.

## 2026-12-03 seed entries

### 1. acli edit/search limits and speed (VERIFIED)
- `acli jira workitem edit --labels` ADDS to the existing labels; use
  `--remove-labels` to remove. Verified by editing a scratch issue and reading it back.
- `acli ... search` only returns a small field set: summary, status, issuetype,
  labels, assignee, priority, reporter, description. Full data needs one
  `view KEY --fields '*all' --json` per issue. That is slow: about 456 issues
  took 7.5 minutes at 6-way concurrency.
- acli has no component, priority, parent-edit, rank or sprint-add commands.
- acli writes are attributed to the signed-in user.
- Encoded in: `build_invocations` / `build_create` in `src/adapters/acli.rs`
  (labels diff into add/remove, unsupported fields refuse up front) and the
  REST-backed bulk pull (feature H, `jirasync pull` with `backend: rest`).

### 2. Service account vs personal token attribution (VERIFIED)
- The Jira MCP / service-account route can set priority, parent and components,
  but the change history names the service account, not the user. A personal
  API token over REST shows the user.
- Encoded in: `jirasync verify-attribution KEY...` (finding 6).

### 3. Keychain truncates prompted secrets at 128 characters (VERIFIED)
- `security add-generic-password -w` with no value prompts and truncates the
  secret at 128 characters. An Atlassian API token is 192 characters, ending in
  `=` plus 8 hex digits. A truncated token returns 401 on both the site URL and
  the `api.atlassian.com/ex/jira/<cloudId>` gateway.
- Store it with `-w "$(pbpaste)"`, then clear the clipboard.
- Encoded in: `jirasync auth check` (`src/domain/token.rs`) reports length and
  shape (never the value) and warns when the length is exactly 128.

### 4. Issue link direction (VERIFIED for acli, INFERRED for REST)
- `acli jira workitem link create --out A --in B --type T`: the `--in` issue
  gets the outward phrase. Duplicate: `--out` is the one to keep, `--in` the one
  to close. Blocks: `--out` is the blocked issue, `--in` is the blocker.
- `--type` takes the type name.
- `link list` shows a blank linked-ticket cell on the `--out` end, so read back
  with `view --json` (`fields.issuelinks`).
- In the normalized `links` field, `Type:out:K` on issue X means X carries the
  outward phrase toward K, so X was the `--in` issue and K the `--out` issue.
- REST `POST /rest/api/3/issueLink` is mapped as inwardIssue = `--in`,
  outwardIssue = `--out`. That mapping is INFERRED from acli naming, not observed.
  `jirasync link create` reads the link back and reports FAIL if the direction
  came out reversed.
- Encoded in: `src/domain/links.rs`, `link_payload` in `src/adapters/rest.rs`,
  `build_invocations` link tests, README "Issue links".

### 5. Components (VERIFIED)
- Components are multi-valued and created per project:
  `POST /rest/api/3/component`. Set on an issue with
  `{"fields":{"components":[{"name":"x"}]}}`; the PUT returns 204.
- A 2xx does not prove the field changed, so read it back.
- Encoded in: `components` field in `src/domain/fields.rs`, `jirasync components`,
  `jirasync apply` read-back.

### 6. Changelog author (VERIFIED)
- Jira's changelog `author` identifies who made each change (`accountType` is
  `atlassian` for people and `app` for service accounts and integrations).
- Encoded in: `jirasync verify-attribution`.

### 7. Priority spellings are inconsistent in real backlogs (VERIFIED)
- A backlog can mix `P3 - Medium` and `Medium`. Normalize before bulk writes.
- Encoded in: `priority_map` / `priorities` in `jirasync.yaml`, applied by `push`
  and `apply`; unknown values refuse.

### 8. `Development` summary custom field churns (VERIFIED)
- The Development summary custom field changes on every fetch and is ignored in
  change detection (`VOLATILE_FIELDS` in `src/domain/merge.rs`).

### 9. Epic membership is the Parent field (VERIFIED); epic under epic is untested
- Membership uses `parent`. Nesting an epic under an epic has not been tried.

### 10. Rank and sprint live in the Agile API (VERIFIED)
- Board backlog rank and sprint membership are in the Agile REST API
  (`/rest/agile/1.0/issue/rank`, `/rest/agile/1.0/sprint/{id}/issue`), not in
  the platform API or acli.
- Encoded in: `jirasync rank`, `jirasync sprint`.

## Open items
- REST link direction (finding 4) is not yet confirmed by a real write.
- Rank and sprint writes and the full REST pull path are covered by payload and
  fixture tests only, not by a live write.
