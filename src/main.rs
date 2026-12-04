use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};

use jirasync::adapters::acli::AcliBackend;
use jirasync::adapters::store::{Store, default_state_root};
use jirasync::app::Engine;
use jirasync::app::apply::{ApplyOptions, Status, results_csv};
use jirasync::app::ops;
use jirasync::domain::batch::parse_batch;
use jirasync::domain::links::LinkSpec;
use jirasync::ports::RankPos;
use jirasync::config::{BackendKind, Config};
use jirasync::ports::Backend;
use jirasync::search::{Index, Kind};
use jirasync::embedsrv::{EmbedClient, EmbedPaths, Endpoint, server};
#[cfg(feature = "embeddings")]
use jirasync::embedsrv::{ProcessSpawner, auto_embedder};
use jirasync::search::embed::Embedder;

#[derive(Parser)]
#[command(name = "jirasync", version, about = "Bidirectional Jira <-> local file sync")]
struct Cli {
    /// Path to jirasync.yaml
    #[arg(short, long, global = true, default_value = "jirasync.yaml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Mirror issues to <output_dir>/issues/<KEY>.json and rebuild index.jsonl
    Pull {
        /// Ad-hoc JQL instead of the configured mappings
        jql: Option<String>,
        /// Only this mapping (by name)
        #[arg(short, long)]
        mapping: Option<String>,
        /// Ignore last-pull time and refetch everything
        #[arg(long)]
        full: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Show local-vs-base differences (and remote with --remote)
    Status {
        /// Also query Jira for issues updated since the last pull
        #[arg(long)]
        remote: bool,
        #[arg(short, long)]
        mapping: Option<String>,
    },
    /// Build/refresh the local search index (SQLite FTS5) from issues/*.json, incrementally
    Index {
        /// Also index markdown files under this directory (repeatable; skips *.comments.md)
        #[arg(long)]
        docs: Vec<PathBuf>,
        /// Skip computing embeddings even when built with `--features embeddings`
        #[arg(long)]
        no_embed: bool,
    },
    /// Find tickets (and indexed doc sections) related to free text, e.g. a statement of work
    Search {
        /// Query text; `-` reads stdin
        query: String,
        #[arg(short, long, default_value_t = 10)]
        limit: usize,
        /// Emit [{kind,key_or_path,title,score,status,epic,snippet,url}]
        #[arg(long)]
        json: bool,
        /// BM25 only, even when vectors are indexed
        #[arg(long)]
        no_embed: bool,
        /// Restrict to tickets, doc chunks, or both (each ranked on its own, then interleaved 2 tickets : 1 doc)
        #[arg(long, default_value = "all", value_parser = ["issue", "doc", "all"])]
        kind: String,
    },
    /// Manage the local embedding daemon used by hybrid `index`/`search` (auto-started on demand)
    Embed {
        #[command(subcommand)]
        cmd: EmbedCmd,
    },
    /// Write allowlisted local edits (and new issue files) back to Jira
    Push {
        /// Limit to these issue keys
        keys: Vec<String>,
        /// Print the field-level diff and stop
        #[arg(long)]
        dry_run: bool,
        /// Apply without the interactive confirmation
        #[arg(short, long)]
        yes: bool,
    },
    /// Check the API token (shape, then GET /myself) without printing it
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    /// List or create project components (REST backend)
    Components {
        #[command(subcommand)]
        cmd: ComponentsCmd,
    },
    /// Issue links: list, link types, create, delete. `--in` gets the outward phrase (see README)
    Link {
        #[command(subcommand)]
        cmd: LinkCmd,
    },
    /// Move an issue within the board backlog (REST backend, Agile API). Dry run unless --yes
    Rank {
        key: String,
        #[arg(long, conflicts_with = "after", required_unless_present = "after")]
        before: Option<String>,
        #[arg(long)]
        after: Option<String>,
        #[command(flatten)]
        write: WriteFlags,
    },
    /// Sprint membership (REST backend, Agile API)
    Sprint {
        #[command(subcommand)]
        cmd: SprintCmd,
    },
    /// Batch-write one field from a CSV (columns: key + component|labels_add|priority|parent). Dry run unless --yes
    Apply {
        file: PathBuf,
        /// Also write issues whose status category is Done
        #[arg(long)]
        include_done: bool,
        /// Overwrite an existing component instead of skipping the issue
        #[arg(long)]
        replace: bool,
        /// Where to write the results CSV (default: <file>.results.csv)
        #[arg(long)]
        results: Option<PathBuf>,
        #[command(flatten)]
        write: WriteFlags,
    },
    /// Show who made each recent change (service account vs a person) from the changelog
    VerifyAttribution {
        keys: Vec<String>,
        /// Newest N changes per issue
        #[arg(long, default_value_t = 5)]
        limit: usize,
    },
}

/// Write commands only change Jira with --yes; otherwise they print what they would do.
#[derive(clap::Args, Clone, Copy)]
struct WriteFlags {
    /// Perform the writes (default is a dry run)
    #[arg(short, long)]
    yes: bool,
    /// Explicit dry run (the default)
    #[arg(long, conflicts_with = "yes")]
    dry_run: bool,
}

impl WriteFlags {
    fn execute(self) -> bool {
        self.yes && !self.dry_run
    }
}

#[derive(Subcommand)]
enum AuthCmd {
    /// Validate the token from JIRA_API_TOKEN or the keychain, then call /myself
    Check,
}

#[derive(Subcommand)]
enum ComponentsCmd {
    List {
        #[arg(long)]
        project: String,
    },
    Create {
        #[arg(long)]
        project: String,
        name: String,
        #[arg(long)]
        description: Option<String>,
        #[command(flatten)]
        write: WriteFlags,
    },
}

#[derive(Subcommand)]
enum LinkCmd {
    /// Links stored on KEY, read from the issue itself
    List { key: String },
    /// Available link type names
    Types,
    Create {
        /// Duplicate: the issue to keep. Blocks: the blocked issue
        #[arg(long = "out")]
        out: String,
        /// Duplicate: the issue to close. Blocks: the blocker (this issue gets the outward phrase)
        #[arg(long = "in")]
        inn: String,
        /// Link type name, e.g. Blocks, Duplicate, Relates
        #[arg(long = "type")]
        link_type: String,
        #[command(flatten)]
        write: WriteFlags,
    },
    Delete {
        #[arg(long = "out")]
        out: String,
        #[arg(long = "in")]
        inn: String,
        #[arg(long = "type")]
        link_type: String,
        #[command(flatten)]
        write: WriteFlags,
    },
}

#[derive(Subcommand)]
enum SprintCmd {
    List {
        #[arg(long)]
        board: u64,
    },
    Add {
        sprint_id: u64,
        keys: Vec<String>,
        #[command(flatten)]
        write: WriteFlags,
    },
}

#[derive(Subcommand)]
enum EmbedCmd {
    /// Run the daemon in the foreground: load the model once, serve embed requests
    Serve {
        /// Unix socket path (default: runtime/state dir, mode 0600)
        #[arg(long, conflicts_with = "port")]
        socket: Option<PathBuf>,
        /// Serve on 127.0.0.1:PORT instead of a unix socket (loopback only)
        #[arg(long)]
        port: Option<u16>,
        /// Exit after this long with no requests: 90s, 15m, 2h; 0 = never
        #[arg(long, default_value = "15m", value_parser = parse_idle)]
        idle: Idle,
    },
    /// Show whether the daemon is running
    Status {
        #[arg(long, conflicts_with = "port")]
        socket: Option<PathBuf>,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Ask the daemon to exit
    Stop {
        #[arg(long, conflicts_with = "port")]
        socket: Option<PathBuf>,
        #[arg(long)]
        port: Option<u16>,
    },
}

/// `None` = never exit on idle.
#[derive(Clone, Copy)]
struct Idle(Option<std::time::Duration>);

/// `0` means never; otherwise a number with an `s`, `m`, or `h` suffix.
fn parse_idle(s: &str) -> Result<Idle, String> {
    let (num, mult) = match s.chars().last() {
        Some('s') => (&s[..s.len() - 1], 1),
        Some('m') => (&s[..s.len() - 1], 60),
        Some('h') => (&s[..s.len() - 1], 3600),
        _ => (s, 1),
    };
    let n: u64 = num.parse().map_err(|_| format!("bad duration {s:?} (use e.g. 90s, 15m, 2h)"))?;
    let secs = n.checked_mul(mult).ok_or_else(|| format!("duration {s:?} is too large"))?;
    Ok(Idle((secs > 0).then(|| std::time::Duration::from_secs(secs))))
}

fn short_hash(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect()
}

fn confirm(n: usize) -> Result<bool> {
    print!("Apply {n} change set(s) to Jira? [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

async fn run<B: Backend>(backend: &B, cfg: &Config, store: &Store, cmd: Cmd, read_only: bool) -> Result<ExitCode> {
    let engine = Engine { backend, store, concurrency: cfg.concurrency };
    match cmd {
        Cmd::Pull { jql, mapping, full, dry_run } => {
            let targets: Vec<(String, String)> = match jql {
                Some(j) => vec![(format!("adhoc-{}", short_hash(&j)), j)],
                None => cfg.mappings.iter().filter(|m| mapping.as_ref().is_none_or(|n| *n == m.name)).map(|m| (m.name.clone(), m.jql.clone())).collect(),
            };
            if targets.is_empty() {
                bail!("no mapping named {:?}", mapping);
            }
            let mut failed = false;
            for (name, jql) in targets {
                let eff = engine.effective_jql(&name, &jql, full);
                eprintln!("[{name}] {eff}");
                let rep = engine.pull(&name, &jql, full, dry_run).await?;
                println!("[{name}] {}", rep.summary());
                for it in rep.items.iter().filter(|i| matches!(i.outcome, jirasync::domain::merge::Outcome::Conflict | jirasync::domain::merge::Outcome::LocalOnly)) {
                    println!("  {} {}{}", it.outcome.label(), it.key, if it.conflicts.is_empty() { String::new() } else { format!(" (fields: {})", it.conflicts.iter().map(|c| c.field.as_str()).collect::<Vec<_>>().join(", ")) });
                }
                for (k, e) in &rep.errors {
                    eprintln!("  error {k}: {e}");
                    failed = true;
                }
                failed |= rep.count(jirasync::domain::merge::Outcome::Conflict) > 0;
            }
            Ok(if failed { ExitCode::from(1) } else { ExitCode::SUCCESS })
        }
        Cmd::Status { remote, mapping } => {
            let m = cfg.mappings.iter().find(|m| mapping.as_ref().is_none_or(|n| *n == m.name)).context("no matching mapping")?;
            let rows = engine.status(remote.then_some((m.name.as_str(), m.jql.as_str()))).await?;
            if rows.is_empty() {
                println!("clean: no local edits{}", if remote { ", remote unchanged" } else { "" });
            }
            for r in rows {
                let local = if r.local_changed.is_empty() { "-".to_string() } else { r.local_changed.join(",") };
                let rem = r.remote.map_or("n/a", |o| o.label());
                println!("{:<24} local: {:<28} remote: {}{}", r.key, local, rem, if r.untracked { "  (untracked)" } else { "" });
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Index { .. } | Cmd::Search { .. } | Cmd::Embed { .. } | Cmd::Auth { .. } => unreachable!("handled before backend setup"),
        Cmd::Components { cmd } => match cmd {
            ComponentsCmd::List { project } => {
                for c in backend.list_components(&project).await? {
                    println!("{}\t{}\t{}", c.id.as_deref().unwrap_or("-"), c.name, c.description.as_deref().unwrap_or(""));
                }
                Ok(ExitCode::SUCCESS)
            }
            ComponentsCmd::Create { project, name, description, write } => report(write, read_only, ops::components_create(backend, &project, &name, description.as_deref(), write.execute() && !read_only).await),
        },
        Cmd::Link { cmd } => match cmd {
            LinkCmd::List { key } => {
                if !jirasync::domain::fields::is_valid_key(&key) {
                    bail!("invalid issue key {key:?}");
                }
                for l in backend.list_links(&key).await? {
                    println!("{}\t{}\t{}\t{}", l.id.as_deref().unwrap_or("-"), l.link_type, l.direction, l.other);
                }
                Ok(ExitCode::SUCCESS)
            }
            LinkCmd::Types => {
                for t in backend.link_types().await? {
                    println!("{}\t{}\t{}", t.name, t.outward.as_deref().unwrap_or(""), t.inward.as_deref().unwrap_or(""));
                }
                Ok(ExitCode::SUCCESS)
            }
            LinkCmd::Create { out, inn, link_type, write } => report(write, read_only, ops::link_create(backend, &LinkSpec { link_type, out, inn }, write.execute() && !read_only).await),
            LinkCmd::Delete { out, inn, link_type, write } => report(write, read_only, ops::link_delete(backend, &LinkSpec { link_type, out, inn }, write.execute() && !read_only).await),
        },
        Cmd::Rank { key, before, after, write } => {
            let pos = match (before, after) {
                (Some(k), _) => RankPos::Before(k),
                (None, Some(k)) => RankPos::After(k),
                (None, None) => unreachable!("clap requires --before or --after"),
            };
            report(write, read_only, ops::rank(backend, &key, &pos, write.execute() && !read_only).await)
        }
        Cmd::Sprint { cmd } => match cmd {
            SprintCmd::List { board } => {
                for sp in backend.list_sprints(board).await? {
                    println!("{}\t{}\t{}", sp.id, sp.state, sp.name);
                }
                Ok(ExitCode::SUCCESS)
            }
            SprintCmd::Add { sprint_id, keys, write } => report(write, read_only, ops::sprint_add(backend, sprint_id, &keys, write.execute() && !read_only).await),
        },
        Cmd::VerifyAttribution { keys, limit } => {
            if keys.is_empty() {
                bail!("give at least one issue key");
            }
            let mut service = 0;
            for (key, entries) in ops::attribution(backend, &keys, limit).await? {
                println!("{key}");
                for e in &entries {
                    let flag = if jirasync::domain::changelog::is_service_account(e) { service += 1; "  <-- service account / app" } else { "" };
                    println!("  {}  {} ({}): {}{flag}", e.created, e.author, e.account_type, e.fields.join(", "));
                }
            }
            if service > 0 {
                println!("{service} recent change(s) were made by an app/service account, not a person.");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Apply { file, include_done, replace, results, write } => {
            let execute = write.execute();
            if execute && read_only {
                bail!("refusing to write: JIRASYNC_READ_ONLY is set");
            }
            let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
            let input = parse_batch(&text).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
            let opts = ApplyOptions { include_done, replace, dry_run: !execute, retry: Default::default() };
            let res = engine.apply_batch(&input, &cfg.allowed(), &opts).await;
            let out_path = results.unwrap_or_else(|| file.with_extension("results.csv"));
            std::fs::write(&out_path, results_csv(&res)).with_context(|| format!("writing {}", out_path.display()))?;
            let count = |st: Status| res.iter().filter(|r| r.status == st).count();
            for r in res.iter().filter(|r| r.status != Status::Noop) {
                println!("{:<5} {:<14} {}", r.status.label(), r.key, r.detail);
            }
            println!("{}{} rows: {} ok, {} dry, {} skipped, {} noop, {} FAILED; results in {}", if execute { "" } else { "[dry-run] " }, res.len(), count(Status::Ok), count(Status::Dry), count(Status::Skip), count(Status::Noop), count(Status::Fail), out_path.display());
            if !execute {
                println!("Nothing was written. Re-run with --yes to apply; run `jirasync pull` afterwards to refresh the mirror.");
            }
            Ok(if count(Status::Fail) > 0 { ExitCode::from(1) } else { ExitCode::SUCCESS })
        }
        Cmd::Push { keys, dry_run, yes } => {
            let mut plan = engine.plan_push(&keys, &cfg.write_allowlist, cfg.default_project.as_deref()).await?;
            plan.normalize_priority(&cfg.priority_policy());
            print!("{}", plan.render());
            let n = plan.writable();
            if dry_run {
                println!("[dry-run] {n} change set(s) would be applied; nothing was written.");
                return Ok(ExitCode::SUCCESS);
            }
            if n > 0 && !yes && !confirm(n)? {
                println!("Aborted; nothing was written.");
                return Ok(ExitCode::from(2));
            }
            let rep = engine.apply_push(plan).await;
            for a in &rep.applied {
                println!("ok   {a}");
            }
            for w in &rep.warnings {
                println!("warn {w}");
            }
            for f in &rep.failures {
                eprintln!("FAIL {f}");
            }
            Ok(if rep.failures.is_empty() { ExitCode::SUCCESS } else { ExitCode::from(1) })
        }
    }
}

/// Print an operation's lines; errors print as FAIL and give exit code 1.
fn report(write: WriteFlags, read_only: bool, r: Result<Vec<String>>) -> Result<ExitCode> {
    match r {
        Ok(lines) => {
            lines.iter().for_each(|l| println!("{l}"));
            if !write.execute() {
                println!("Nothing was written. Re-run with --yes to apply.");
            } else if read_only {
                bail!("refusing to write: JIRASYNC_READ_ONLY is set");
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            eprintln!("FAIL {e:#}");
            Ok(ExitCode::from(1))
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match real_main().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(1)
        }
    }
}

async fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    if let Cmd::Embed { cmd } = cli.cmd {
        return embed_cmd(cmd).await;
    }
    let cfg = match (Config::load(&cli.config), &cli.cmd) {
        (Ok(c), _) => c,
        // `auth check` only needs a site, which JIRA_SITE can supply.
        (Err(_), Cmd::Auth { .. }) => Config::parse("{}")?,
        (Err(e), _) => return Err(e).with_context(|| format!("loading {}", cli.config.display())),
    };
    let store = Store::new(&cfg.output_dir, &default_state_root());
    let cmd = match cli.cmd {
        Cmd::Index { docs, no_embed } => return index_cmd(&cfg, &store, &docs, no_embed),
        Cmd::Search { query, limit, json, no_embed, kind } => return search_cmd(&cfg, &store, &query, limit, json, no_embed, &kind),
        Cmd::Auth { cmd: AuthCmd::Check } => return auth_check(&cfg).await,
        other => other,
    };
    if matches!(cmd, Cmd::Pull { .. } | Cmd::Status { .. } | Cmd::Push { .. }) {
        cfg.require_mappings()?;
    }
    let read_only = std::env::var_os("JIRASYNC_READ_ONLY").is_some_and(|v| !v.is_empty() && v != "0");
    match cfg.backend {
        BackendKind::Acli => {
            let backend = AcliBackend::new(read_only, store.state_dir().join("scratch"));
            run(&backend, &cfg, &store, cmd, read_only).await
        }
        BackendKind::Rest => rest(&cfg, &store, cmd, read_only).await,
    }
}

#[cfg(feature = "rest")]
async fn rest(cfg: &Config, store: &Store, cmd: Cmd, read_only: bool) -> Result<ExitCode> {
    use jirasync::adapters::{rest::RestBackend, secret::load_token};
    let (site, email) = (site(cfg)?, email()?);
    let token = load_token(&email)?;
    let backend = RestBackend::new(&site, email, token, read_only);
    run(&backend, cfg, store, cmd, read_only).await
}

/// `JIRA_SITE` overrides the config's `site` (handy for one-off runs without editing the file).
#[cfg(feature = "rest")]
fn site(cfg: &Config) -> Result<String> {
    std::env::var("JIRA_SITE").ok().filter(|s| !s.is_empty()).or_else(|| cfg.site.clone()).context("set `site` in the config or JIRA_SITE")
}

#[cfg(feature = "rest")]
fn email() -> Result<String> {
    std::env::var("JIRA_EMAIL").ok().filter(|s| !s.is_empty()).or_else(jirasync::adapters::secret::keychain_account).context("set JIRA_EMAIL (or store the keychain item `jirasync` with the email as its account)")
}

#[cfg(feature = "rest")]
async fn auth_check(cfg: &Config) -> Result<ExitCode> {
    use jirasync::adapters::{rest::RestBackend, secret::load_token};
    use jirasync::domain::token::TokenShape;
    let (site, email) = (site(cfg)?, email()?);
    let token = load_token(&email)?;
    let shape = TokenShape::of(token.expose());
    println!("token: {}", shape.summary());
    let backend = RestBackend::new(&site, email, token, true);
    match jirasync::auth::check(&backend, &site, &shape).await {
        Ok(r) => {
            r.warnings.iter().for_each(|w| eprintln!("warning: {w}"));
            println!("ok: authenticated as {} via the {} route", r.display_name, r.route);
            Ok(ExitCode::SUCCESS)
        }
        Err(msg) => {
            eprintln!("FAIL {msg}");
            Ok(ExitCode::from(1))
        }
    }
}

#[cfg(not(feature = "rest"))]
async fn auth_check(_: &Config) -> Result<ExitCode> {
    bail!("`auth check` requires building with `--features rest`")
}

#[cfg(not(feature = "rest"))]
async fn rest(_: &Config, _: &Store, _: Cmd, _: bool) -> Result<ExitCode> {
    bail!("backend: rest requires building with `--features rest`")
}

fn open_index(cfg: &Config, store: &Store) -> Result<Index> {
    Index::open(&store.state_dir().join("search.db"), cfg.site.clone())
}

fn endpoint(paths: &EmbedPaths, port: Option<u16>) -> Endpoint {
    port.map_or_else(|| Endpoint::Unix(paths.socket.clone()), Endpoint::Tcp)
}

#[cfg(feature = "embeddings")]
fn start_timeout() -> std::time::Duration {
    std::time::Duration::from_secs(std::env::var("JIRASYNC_EMBED_START_TIMEOUT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(180))
}

/// Embedder backed by the local daemon (spawned on demand); `None` plus a one-line warning if it cannot start.
#[cfg(feature = "embeddings")]
fn embedder() -> Option<Box<dyn Embedder>> {
    let paths = EmbedPaths::default_paths();
    if let Err(e) = paths.prepare() {
        eprintln!("warning: embedding server unavailable ({e:#}); falling back to BM25-only");
        return None;
    }
    let mut spawner = ProcessSpawner::new(&paths.socket, &paths.log);
    auto_embedder(&Endpoint::Unix(paths.socket.clone()), &mut spawner, start_timeout(), |w| eprintln!("{w}"))
}

#[cfg(not(feature = "embeddings"))]
fn embedder() -> Option<Box<dyn Embedder>> {
    None
}

#[cfg(feature = "embeddings")]
fn load_model() -> Result<std::sync::Arc<dyn Embedder>> {
    Ok(std::sync::Arc::new(jirasync::search::embed::fast::FastEmbedder::new()?))
}

#[cfg(not(feature = "embeddings"))]
fn load_model() -> Result<std::sync::Arc<dyn Embedder>> {
    bail!("this build has no embedding model; rebuild with `--features embeddings`")
}

async fn embed_cmd(cmd: EmbedCmd) -> Result<ExitCode> {
    let paths_for = |socket: Option<PathBuf>| socket.map_or_else(EmbedPaths::default_paths, |s| EmbedPaths::default_paths().with_socket(s));
    match cmd {
        EmbedCmd::Serve { socket, port, idle } => {
            server::run_daemon(&paths_for(socket), port, idle.0, load_model).await?;
            Ok(ExitCode::SUCCESS)
        }
        EmbedCmd::Status { socket, port } => {
            let paths = paths_for(socket);
            match EmbedClient::connect(&endpoint(&paths, port)).and_then(|c| c.ping()) {
                Ok(r) => {
                    println!("running: model {} pid {} up {}s ({})", r.model.unwrap_or_default(), r.pid.unwrap_or(0), r.uptime_secs.unwrap_or(0), paths.dir.display());
                    Ok(ExitCode::SUCCESS)
                }
                Err(_) => {
                    println!("not running");
                    Ok(ExitCode::from(1))
                }
            }
        }
        EmbedCmd::Stop { socket, port } => {
            let paths = paths_for(socket);
            match EmbedClient::connect(&endpoint(&paths, port)) {
                Ok(c) => {
                    c.shutdown()?;
                    println!("stopped");
                }
                Err(_) => println!("not running"),
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn index_cmd(cfg: &Config, store: &Store, docs: &[PathBuf], no_embed: bool) -> Result<ExitCode> {
    let mut ix = open_index(cfg, store)?;
    let emb = if no_embed { None } else { embedder() };
    let st = ix.index_all(&store.issues_dir(), docs, emb.as_deref())?;
    println!("indexed {} rows: +{} ~{} -{} ={} unchanged, {} embedded", ix.count()?, st.added, st.updated, st.removed, st.unchanged, st.embedded);
    Ok(ExitCode::SUCCESS)
}

fn render_hits(out: &mut impl Write, hits: &[jirasync::search::Hit], json: bool) -> std::io::Result<()> {
    if json {
        return writeln!(out, "{}", serde_json::to_string_pretty(hits).map_err(std::io::Error::other)?);
    }
    if hits.is_empty() {
        writeln!(out, "no matches")?;
    }
    for (i, h) in hits.iter().enumerate() {
        let meta = [h.status.as_deref(), h.epic.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" | ");
        writeln!(out, "{:>2}. [{}] {} {}  ({:.3}){}", i + 1, h.kind, h.key_or_path, h.title, h.score, if meta.is_empty() { String::new() } else { format!("  {meta}") })?;
        writeln!(out, "      {}", h.snippet)?;
    }
    Ok(())
}

fn search_cmd(cfg: &Config, store: &Store, query: &str, limit: usize, json: bool, no_embed: bool, kind: &str) -> Result<ExitCode> {
    let ix = open_index(cfg, store)?;
    if ix.count()? == 0 {
        bail!("search index is empty; run `jirasync index` first");
    }
    let text = if query == "-" { std::io::read_to_string(std::io::stdin())? } else { query.to_string() };
    let emb = if no_embed || !ix.has_vectors_for(jirasync::search::embed::MODEL_ID) { None } else { embedder() };
    let hits = ix.search_kind(&text, limit, Kind::parse(kind).context("bad --kind")?, emb.as_deref())?;
    match render_hits(&mut std::io::stdout().lock(), &hits, json) {
        // `search | head` closes the pipe early; that is not an error.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
        other => other?,
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::parse_idle;

    #[test]
    fn parse_idle_should_handle_units_zero_and_overflow() {
        assert_eq!(parse_idle("90s").unwrap().0, Some(std::time::Duration::from_secs(90)));
        assert_eq!(parse_idle("15m").unwrap().0, Some(std::time::Duration::from_secs(900)));
        assert_eq!(parse_idle("2h").unwrap().0, Some(std::time::Duration::from_secs(7200)));
        assert_eq!(parse_idle("0").unwrap().0, None);
        assert!(parse_idle("99999999999999999h").is_err());
        assert!(parse_idle("abc").is_err());
    }
}
