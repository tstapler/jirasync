# jirasync

Bidirectional sync between Jira and local files, modelled on [docspan](https://github.com/tstapler/docspan):
a YAML config of JQL mappings, `pull` / `push` / `status`, a last-sync **base snapshot** per issue for
three-way change detection, and `--dry-run` everywhere that matters.

Local-only personal project. Generic: no site, project, or credentials are baked in.

## Install / build

```sh
cargo build --release              # binary: target/release/jirasync
cargo build --release --features rest   # also compile the Jira Cloud REST v3 backend (stub-level)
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

`write_allowlist` choices: `summary description labels parent assignee priority status links`.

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

### What gets written where

- `<output_dir>/issues/<KEY>.json`: full raw issue (the shape of `acli jira workitem view KEY --fields '*all' --json`).
- `<output_dir>/index.jsonl`: one normalized row per issue: `key, type, status, summary, assignee, priority, labels, parent, links, created, updated`.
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
labels as the snippet. `--json` emits `[{kind, key_or_path, title, score, status, epic, snippet, url}]`; scores are only comparable within one kind.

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
- **Model cache.** `$XDG_CACHE_HOME/jirasync/models` (default `~/.cache/jirasync/models`), 64 MB, downloaded once.
- **Threads.** ONNX intra-op threads default to half the cores, at most 6; override with `JIRASYNC_EMBED_THREADS`.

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

`eval/queries.tsv` holds 5 lexical and 12 paraphrase queries with the ticket keys judged relevant from titles. Top-3 tickets
(`--kind issue`), any relevant hit: BM25-only 9/17, hybrid 13/17 (lexical 2/5 vs 4/5, paraphrase 7/12 vs 9/12). One judge,
17 queries, one corpus: treat it as a smoke test, not a benchmark.

## Backends

- **`acli` (default)**: shells out to `acli jira workitem search|view|edit|create|transition|link`.
  Limits (reported as per-issue errors, never silently dropped): acli cannot edit `parent` or `priority`, cannot clear a description, cannot remove issue links.
- **`rest` (feature `rest`, stub-level)**: Jira Cloud REST v3 (`/rest/api/3/...`, Basic auth with email + API token).
  Token from `JIRA_API_TOKEN` or, on macOS, the keychain item `jirasync` (account = email); email from `JIRA_EMAIL`. The token is wrapped in a redacting type and never logged.
  Request construction is unit-tested; it has **not** been run against a real site.

Rate limiting: HTTP 429 (REST) or 429/"rate limit" text from acli triggers exponential backoff (2s base, 60s cap, 6 attempts, honouring `Retry-After`).

## Development

```sh
cargo test                       # 80 tests (85 with --features rest)
cargo clippy --all-targets -- -D warnings   # also with --features embeddings
```

Layout (ports and adapters): `src/domain` (pure: fields, merge, index), `src/ports.rs` (`Backend`, `CommandRunner`),
`src/adapters` (acli, rest, retry, secret, store), `src/search` (FTS5 index, embedder port), `src/embedsrv` (embedding daemon: protocol, server, client, auto-spawn), `src/app.rs` (pull/status/push use-cases), `src/main.rs` (clap + anyhow).
Planning artifacts: `project_plans/jirasync/`.

## Known limitations

- Issue-link direction for link creation is unverified against a live write (see report / open questions).
- Issues that leave a mapping's JQL (e.g. become Done) are not removed from the mirror.
- Description conflicts are compared structurally (ADF), not merged by text.
