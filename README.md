# jirasync

Bidirectional sync between Jira and local files, modelled on [docspan](https://github.com/tstapler/docspan):
a YAML config of JQL mappings, `pull` / `push` / `status`, a last-sync **base snapshot** per issue for
three-way change detection, and `--dry-run` everywhere that matters.

Local-only personal project. Generic: no site, project, or credentials are baked in.

## Install / build

```sh
cargo build --release              # binary: target/release/jirasync
cargo build --release --features rest   # also compile the Jira Cloud REST v3 + Agile backend
```

Needs the authenticated [`acli`](https://developer.atlassian.com/cloud/acli/) on `PATH` for the default backend.

## Config

Copy `jirasync.example.yaml` to `jirasync.yaml` (site and project are placeholders):

```yaml
output_dir: jira                 # relative to the config file
concurrency: 6
default_project: PROJ
write_allowlist: [summary, description, labels]   # fields push may write
mappings:
  - name: open-backlog
    jql: "project = PROJ AND statusCategory != Done"
```

`write_allowlist` choices: `summary description labels parent assignee priority status links components`.

Optional keys used by `push` and `apply` (see `jirasync.example.yaml`):

```yaml
priority_map: {Medium: "P3 - Medium"}     # variant spelling -> canonical; unknown values then refuse
priorities: ["P1 - Critical"]             # extra canonical values
allowed_components: [api, web]            # `apply` refuses component values not listed
allowed_labels: [needs-triage]            # `apply` refuses label values not listed
```

Behaviors discovered while using real backlogs are logged in [FINDINGS.md](FINDINGS.md).

## Usage

```sh
jirasync pull                    # all mappings, incremental after the first run
jirasync pull "project = PROJ AND updated >= -7d"   # ad-hoc JQL (own last-pull clock)
jirasync pull --full             # ignore last-pull time
jirasync pull --dry-run          # fetch + classify, write nothing
jirasync status                  # local edits vs. base snapshot
jirasync status --remote         # ...plus remote changes since the last pull
jirasync push --dry-run          # field-level diff, nothing written
jirasync push                    # shows the diff, then asks [y/N]
jirasync push --yes PROJ-12      # apply without prompt, only this issue
```

Commands added for grooming (all write commands are a **dry run unless `--yes`**, read the change back after writing, and honor `JIRASYNC_READ_ONLY`):

```sh
jirasync auth check                                   # token shape + GET /myself (needs --features rest)
jirasync components list --project PROJ               # REST backend
jirasync components create --project PROJ api --yes
jirasync link list PROJ-12                            # read from the issue itself (see "Issue links")
jirasync link types
jirasync link create --out PROJ-1 --in PROJ-2 --type Blocks --yes
jirasync link delete --out PROJ-1 --in PROJ-2 --type Blocks --yes
jirasync rank PROJ-5 --before PROJ-3 --yes            # Agile API, REST backend
jirasync sprint list --board 7
jirasync sprint add 42 PROJ-5 PROJ-6 --yes
jirasync apply fixes.csv                              # dry run; add --yes to write, --include-done, --replace
jirasync verify-attribution PROJ-5 PROJ-6 --limit 5   # who changed what (person vs service account)
```

### Authentication (REST backend)

`jirasync auth check` reads the token from `JIRA_API_TOKEN` or the macOS keychain item `jirasync`
(account = your email, also used when `JIRA_EMAIL` is unset), validates its shape without ever printing it
(length, `ATATT` prefix, `=` plus 8 hex digits at the end), then calls `GET /rest/api/3/myself` and prints your
display name. If the site URL answers 401 it looks up the cloudId at `/_edge/tenant_info` and retries through
`https://api.atlassian.com/ex/jira/<cloudId>`. `JIRA_SITE` overrides `site` from the config.

**Truncation pitfall:** `security add-generic-password -w` with no value prompts for the secret and silently
cuts it at 128 characters. An Atlassian API token is 192 characters, so a prompted-in token fails with 401 on
both URLs. Store it from the clipboard instead, then clear the clipboard:

```sh
security add-generic-password -s jirasync -a you@example.com -w "$(pbpaste)" -U && pbcopy < /dev/null
```

`auth check` warns when the length is exactly 128.

### Issue links

`--out A --in B --type T` gives the **`--in`** issue the outward phrase:

| Type | `--out` | `--in` |
|---|---|---|
| Duplicate | the issue to keep | the issue to close |
| Blocks | the blocked issue | the blocker |

`--type` is the link type *name* (`jirasync link types`). In `index.jsonl` and the `links` field, `Blocks:out:A` on
issue B means B carries the outward phrase toward A (B was the `--in` issue). `acli ... link list` leaves the
linked-ticket cell blank on the `--out` end, so `link list` here reads `fields.issuelinks` of the issue instead.
Add `links` to `write_allowlist` to let `push` create and delete links through either backend. Each `link create`
is read back and fails if the direction came out reversed.

### Batch writer (`apply`)

`fixes.csv` has a `key` column and exactly one of `component`, `labels_add` (`;`-separated), `priority`, `parent`.
Keys must look like `PROJ-123`; component, label and priority values must be in the config allowlists
(priorities go through `priority_map`). Per issue: Done issues are skipped unless `--include-done`; an existing
different component is kept unless `--replace`; 429 and 5xx responses are retried with backoff; every write is
read back, and a field that did not change is reported as `FAIL`. Results go to `<file>.results.csv`
(`key,field,value,status,detail`); the exit code is 1 if any row failed. `parent`, `priority` and `components`
need the REST backend, because `acli` cannot write them.

### What gets written where

- `<output_dir>/issues/<KEY>.json`: full raw issue (the shape of `acli jira workitem view KEY --fields '*all' --json`).
- `<output_dir>/index.jsonl`: one normalized row per issue: `key, type, status, summary, assignee, priority, labels, components, sprint, rank, parent, links, created, updated` (`sprint` and `rank` are found by value shape in the custom fields, so they need the REST backend's full pull or `acli view --fields '*all'`).
  ```sh
  jq -r 'select(.status=="To Do") | [.key,.summary] | @tsv' jira/index.jsonl
  duckdb -c "select status, count(*) from read_json_auto('jira/index.jsonl') group by 1"
  ```
- Base snapshots and last-pull times: `$XDG_STATE_HOME/jirasync/<hash of output dir>/` (default `~/.local/state/jirasync`). Never in the repo tree. All writes are tmp+rename.
- Removing the state dir is safe: the next pull treats every issue as first-sync (and flags any local edit that differs from remote as a conflict).

### Pull outcomes (per issue)

| outcome | meaning | action |
|---|---|---|
| `up-to-date` | nothing changed | none |
| `fast-forward` / `first-sync` | remote changed (or no base yet), no local edits | local file and base replaced |
| `local-only` | you edited, remote did not change | skipped; push it |
| `merged` | both changed, but different fields | remote + your edits, base = remote |
| `conflict` | same field changed differently on both sides | `<KEY>.conflict.json` (base/local/remote per field), local file untouched, exit code 1 |

Change detection is **per editable field** (not per text line): summary, description, labels, parent, assignee (accountId), priority, status, links.

### Editing locally

Edit the fields in `issues/<KEY>.json` directly:
`fields.summary`, `fields.labels`, `fields.description` (ADF object, or a plain string which is sent as plain text),
`fields.parent.key`, `fields.assignee.accountId`, `fields.priority.name`, `fields.status.name` (push performs a transition),
`fields.issuelinks[]` (`{"type":{"name":"Blocks"},"outwardIssue":{"key":"PROJ-2"}}`).

### Creating issues

Drop a JSON file in `issues/` whose name is *not* an issue key (e.g. `issues/new-login-bug.json`):

```json
{"fields": {"project": {"key": "PROJ"}, "issuetype": {"name": "Task"}, "summary": "Login fails", "labels": ["bug"]}}
```

`push` lists it as `+ create`; after creation the file is replaced by `issues/<NEW-KEY>.json` read back from Jira.
`status` and `links` are applied as a second step after creation.

### Push safety

1. Only `write_allowlist` fields are ever written; other local edits are listed as `SKIPPED` and stay local.
2. Before writing, the current remote issue is re-read. If a field you changed was also changed remotely since the base snapshot, the issue is **refused** and a `.conflict.json` is written; no partial overwrite.
3. A real push requires `--yes` or an interactive `y`. `--dry-run` never writes.
4. Every write is read back; a field that did not take effect is reported as a warning.
5. `JIRASYNC_READ_ONLY=1` makes the backend refuse every write (useful for demos and CI).

## Search (find related tickets for a statement of work)

```sh
jirasync index [--docs DIR]...          # incremental (content hash); index lives at $XDG_STATE_HOME/jirasync/<hash>/search.db
jirasync search "free text or a whole paragraph" [--limit 10] [--kind issue|doc|all] [--json]
jirasync search - < sow.txt             # query from stdin
```

`index` and `search` only need `output_dir` (and `site` for URLs) in `jirasync.yaml`; a `mappings` entry is required by `pull`/`status`/`push` only.

SQLite FTS5 (bundled) with BM25 over one row per issue (key, summary, labels, epic `KEY: summary`, status, description and
comments flattened from ADF). Summary and key outweigh body (weights 10/8 vs 1). Query text is tokenized into quoted, OR-ed,
porter-stemmed terms with stopwords dropped, so operators, quotes, colons and `CAP-123` cannot break FTS5 syntax.
`--docs DIR` also indexes markdown (recursive, skips `*.comments.md`) chunked by heading; hits carry `kind` = `issue` or `doc`.

Tickets and doc chunks are **ranked separately** (their BM25 scores are not comparable), then `--kind all` (default) interleaves
two tickets per doc chunk; `--kind issue` / `--kind doc` return one kind. Rows without a description show summary, epic and
labels as the snippet. `--json` emits `[{kind, key_or_path, title, score, kind_score, status, epic, snippet, url}]`.
`score` orders the list: the raw per-kind score for `--kind issue|doc`, and for `--kind all` a rank-based fused score
(`1/(60+position)`), so it is always monotone down the list. `kind_score` is the raw BM25 (or hybrid) score within that hit's own kind;
neither is comparable across queries. Ties break by index insertion order. Indexing `--docs DIR` only ever removes rows under `DIR/`, never a sibling such as `DIR-old`.

### Semantic (hybrid) search, no docker/Python/Ollama

```sh
cargo install --path . --features embeddings     # one binary; embeddings via fastembed + ONNX Runtime, in-process
jirasync index --docs ../docs                    # first run downloads the model and starts the daemon
jirasync search "keep nodes from running out of IPs" --kind issue
```

With the `embeddings` feature, `index` stores a vector per row and `search` fuses BM25 and cosine (brute force) per kind by
reciprocal rank fusion (k=60). `--no-embed` skips it on either command.

- **Daemon.** Embedding runs in a small local daemon (`jirasync embed serve`) that loads the quantized `bge-small-en-v1.5`
  once. `index`/`search` start it on demand (detached, log in `embed.log`), wait up to 180s (`JIRASYNC_EMBED_START_TIMEOUT_SECS`)
  for it, and **fall back to BM25-only with a one-line warning** if it cannot start. It exits after 15 idle minutes
  (`--idle 90s|15m|2h|0`), on SIGTERM, or on `jirasync embed stop`. `jirasync embed status` shows pid, model, uptime.
- **Where things live.** Socket, pidfile, lock and log: `$XDG_RUNTIME_DIR/jirasync/` if set, else
  `$XDG_STATE_HOME/jirasync/embed/` (default `~/.local/state/jirasync/embed/`). Directory 0700, files and socket 0600.
  `--port N` serves on `127.0.0.1:N` instead (loopback only; never non-loopback).
- **Protocol.** Length-prefixed JSON (`u32` big-endian length, then `{"v":1,"op":"embed","texts":[...]}` ->
  `{"v":1,"ok":true,"model","dim","vectors"}`); max 64 texts / 8192 chars per text / 4 MiB per request.
- **Model cache.** `$XDG_CACHE_HOME/jirasync/models` (default `~/.cache/jirasync/models`), 64 MB, downloaded once from the pinned revision below.
- **Failure behaviour.** If the daemon dies mid-search, `search` prints a warning and returns BM25-only results. If it fails during `index`, rows are still indexed without vectors. An index holding vectors from a different model is never mixed or purged: delete `search.db` to re-embed.
- **Threads.** ONNX intra-op threads default to half the cores, at most 6; override with `JIRASYNC_EMBED_THREADS`.

#### Security

- **Model integrity.** The model is fetched from `Qdrant/bge-small-en-v1.5-onnx-Q` at the pinned Hugging Face commit
  `aa8f8b060edb00e03bfdd08813a2949946c8ba55`, and each of the five files (ONNX model and four tokenizer files) is checked against a
  SHA-256 compiled into the binary before it is loaded; a mismatch aborts with an error. The pins live in `src/search/embed.rs`
  (`REVISION`, `FILES`). This is integrity pinning of what the client downloaded over HTTPS, not a signature from the model author.
  `fastembed`'s own download path cannot pin a revision or verify checksums, so jirasync does not use it.
- **Local access.** The unix socket is 0600 in a 0700 directory (published by rename from a private staging dir, so there is no window
  with looser permissions), and `--socket PATH` only replaces a leftover socket you own that nothing answers on; it refuses regular files, symlinks and live servers.
  Connections are capped (32), and a client that stalls on reading or writing is dropped after 60s/30s.
- **TCP mode is unauthenticated.** `--port N` binds `127.0.0.1` only, but any local process (any user on a shared host) can then request
  embeddings or shut the daemon down. It is kept as an explicit opt-in for setups where a unix socket is not reachable; prefer the default socket. I did not add a token
  file because that would not protect against a same-user attacker and the default path already avoids the problem.

Optional launchd agent (example only, not installed; the daemon already auto-starts, so this just keeps it warm; adjust the binary path):

```xml
<!-- ~/Library/LaunchAgents/dev.jirasync.embed.plist -->
<plist version="1.0"><dict>
  <key>Label</key><string>dev.jirasync.embed</string>
  <key>ProgramArguments</key><array>
    <string>/Users/YOU/.cargo/bin/jirasync</string><string>embed</string><string>serve</string><string>--idle</string><string>0</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict></plist>
```

### Measured (Apple-silicon Mac, 18 cores, 501 rows = 457 issues + 44 doc chunks)

The host was saturated by unrelated processes (load average 40-65), so wall times varied up to 2.6x between identical runs.
- Embedding all rows, previous in-process code: 170-243 s (about 0.4 s/row). Now: 27 s twice at load 40-55, 71 s once at load 50-70.
- Cold first run with model download (64 MB) and embed, previous code: 2m32s. Model load from a warm cache takes 0.1-0.5 s (`load=` in `embed_bench`); the download itself was not re-timed.
- Unchanged re-index 0.1 s; BM25-only index about 1 s; release binary with embeddings 39 MB.
- `cargo run --release --features embeddings --example embed_bench -- <issues_dir>` reproduces the per-config probes (env knobs listed in its header).

### Retrieval check

`eval/queries.tsv` holds 5 lexical and 12 paraphrase queries with the ticket keys judged relevant from titles; `eval/heldout.tsv`
holds 5 more written and committed before they were first run. Any relevant ticket in the top 3:

| set | mode | BM25-only | hybrid (RRF) |
|---|---|---|---|
| 17 queries | `--kind issue` (3 ticket slots) | 9 | 13 |
| 17 queries | default `--kind all` (2 ticket slots + 1 doc) | 8 | 11 |
| 5 held-out | `--kind issue` / `--kind all` | 2 / 2 | 3 / 3 |

Hybrid loses one query that BM25 wins (P10): BM25 scores 2430, 2582 and 2262 within 2% (12.45, 12.17, 12.07) and the vectors rank
2582, 2262 and 2583 above 2430, so RRF puts it fourth. Normalized-score fusion was also tried and was not better (12/17, 3/5 held-out), so RRF stays. One judge, 22
queries, one corpus: a smoke test, not a benchmark.

## Backends

- **`acli` (default)**: shells out to `acli jira workitem search|view|edit|create|transition|link`.
  Limits (reported as per-issue errors, never silently dropped): acli cannot edit `parent`, `priority` or components, has no rank or sprint commands, and cannot clear a description.
  Search returns only a few fields, so `pull` fetches each issue with `view` (about 456 issues in 7.5 minutes at 6-way concurrency).
- **`rest` (feature `rest`)**: Jira Cloud REST v3 and Agile (`/rest/api/3/...`, `/rest/agile/1.0/...`, Basic auth with email + API token).
  `pull` uses `POST /rest/api/3/search/jql` with `fields: ["*all"]` and page tokens: 100 issues per call instead of one call per issue.
  Token from `JIRA_API_TOKEN` or, on macOS, the keychain item `jirasync` (account = email); email from `JIRA_EMAIL`. The token is wrapped in a redacting type and never logged.
  Request shaping and paging are unit-tested against fixtures; read-only calls were checked against a real site, writes were not (see FINDINGS.md "Open items").

Rate limiting: HTTP 429 (REST) or 429/"rate limit" text from acli triggers exponential backoff (2s base, 60s cap, 6 attempts, honouring `Retry-After`); REST 5xx responses are retried the same way.

## Development

```sh
cargo test                       # 173 tests (175 with --features rest)
cargo clippy --all-targets -- -D warnings   # also with --features embeddings
```

Layout (ports and adapters): `src/domain` (pure: fields, merge, index), `src/ports.rs` (`Backend`, `CommandRunner`),
`src/adapters` (acli, rest, rest_payload, retry, secret, store), `src/search` (FTS5 index, embedder port), `src/embedsrv` (embedding daemon: protocol, server, client, auto-spawn), `src/app.rs` (pull/status/push use-cases), `src/main.rs` (clap + anyhow).
Planning artifacts: `project_plans/jirasync/`.

## Known limitations

- REST issue-link direction is inferred from acli naming and not yet confirmed by a live write; `link create` reads back and fails on a reversed link. `acli link delete` is run without `--yes` because its help lists no such flag (unverified).
- Rank, sprint and component writes are covered by payload and fake-backend tests only.
- Issues that leave a mapping's JQL (e.g. become Done) are not removed from the mirror.
- Description conflicts are compared structurally (ADF), not merged by text.
