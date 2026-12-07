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

## 2026-12-03 entries from building the REST backend

### 11. REST pull via `search/jql` (VERIFIED, read-only)
- `POST /rest/api/3/search/jql` with `fields: ["*all"]` and `nextPageToken` returns
  full issues in the same raw shape as `GET /issue/{key}?fields=*all`. A real pull of
  8 issues took one search call; a repeat `pull --full` classified all 8 as up-to-date,
  so `*all` adds no new volatile fields for that sample.
- Rank (LexoRank string) was present on every sampled issue; the Sprint custom field
  id is site-specific, so rank and sprint are detected by value shape. The sample had
  no sprint data, so sprint detection is fixture-tested only.
- Encoded in: `bulk_fetch` / `collect_pages` (`src/adapters/rest_payload.rs`, tests with
  `tests/fixtures/search_jql_page*.json`), `src/domain/index.rs`.

### 12. `auth check` works on the site URL (VERIFIED, read-only)
- With a correct 192-character token, `GET /rest/api/3/myself` on the site URL
  returns 200. The gateway fallback (`/_edge/tenant_info` then `api.atlassian.com`) is
  covered by fake-transport tests only.

### 13. First-pull state key moved when the mirror directory appeared (VERIFIED, fixed)
- `Store::new` hashed `canonicalize(output_dir)`, falling back to the raw path when the
  directory did not exist yet. After the first pull created it, the hash changed
  (symlinked `/tmp`, relative paths), so base snapshots were orphaned and the next pull
  re-ran first-sync. Seen against a real pull; the first-pull and second-pull state
  directories differed.
- Encoded in: `canonical_even_if_missing` and its test in `src/adapters/store.rs`.

### 14. Read-only checks that worked (VERIFIED)
- `link types` and `components list --project P` and `link list KEY` return data on a
  real site; `verify-attribution` returns changelog authors with `accountType`.

### 15. Embedding daemon test flakes under CPU load (symptoms VERIFIED, causes INFERRED, 2026-12-04)
- `clear_stale_socket_..._we_own` failed with "is in use by a running server" in about 2 of
  12 full-suite runs under 18 busy loops on macOS: a connect to a just-closed unix listener
  can still succeed briefly. Never reproduced when the test ran alone, and a standalone
  socket probe (3000 iterations, idle and loaded) always got ECONNREFUSED, so the cause is
  inferred, not proven: either deferred kernel cleanup or a concurrent fork in another test briefly
  holding the inherited listener fd until exec closes it (untested alternative). Fix: the stale check retries the probe a
  few times (up to about 200 ms) before calling the socket in use.
- `server_should_not_let_a_client_that_never_reads_block_idle_exit` failed in 2 of 2 loaded
  full-suite runs: the likely cause (inferred, not profiled) is response serialization of a
  very large JSON in a debug build running on the async worker thread and starving the timers
  past the test's 20 s budget. Fix: serialize in
  `spawn_blocking`; the test uses a smaller (still larger than the socket buffer) payload and
  a 60 s ceiling.
- After both fixes: no failures observed in 20 full-suite runs under the same load (not conclusive at the earlier ~17% rate).

## Open items
- REST link direction (finding 4) is not yet confirmed by a real write.
- Rank, sprint, component, link and `apply` writes are covered by payload and
  fake-backend tests only, not by a live write.
- `acli ... link delete --id` is run without `--yes` (its help lists no such flag); not
  exercised live.
- Sprint field detection and the Agile sprint-add 50-issue cap (from Atlassian docs) are
  not verified against a live site.
