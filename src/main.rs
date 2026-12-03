use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};

use jirasync::adapters::acli::AcliBackend;
use jirasync::adapters::store::{Store, default_state_root};
use jirasync::app::Engine;
use jirasync::config::{BackendKind, Config};
use jirasync::ports::Backend;
use jirasync::search::{Index, Kind};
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

async fn run<B: Backend>(backend: &B, cfg: &Config, store: &Store, cmd: Cmd) -> Result<ExitCode> {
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
        Cmd::Index { .. } | Cmd::Search { .. } => unreachable!("handled before backend setup"),
        Cmd::Push { keys, dry_run, yes } => {
            let plan = engine.plan_push(&keys, &cfg.write_allowlist, cfg.default_project.as_deref()).await?;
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
    let cfg = Config::load(&cli.config).with_context(|| format!("loading {}", cli.config.display()))?;
    let store = Store::new(&cfg.output_dir, &default_state_root());
    let cmd = match cli.cmd {
        Cmd::Index { docs, no_embed } => return index_cmd(&cfg, &store, &docs, no_embed),
        Cmd::Search { query, limit, json, no_embed, kind } => return search_cmd(&cfg, &store, &query, limit, json, no_embed, &kind),
        other => other,
    };
    cfg.require_mappings()?;
    let read_only = std::env::var_os("JIRASYNC_READ_ONLY").is_some_and(|v| !v.is_empty() && v != "0");
    match cfg.backend {
        BackendKind::Acli => {
            let backend = AcliBackend::new(read_only, store.state_dir().join("scratch"));
            run(&backend, &cfg, &store, cmd).await
        }
        BackendKind::Rest => rest(&cfg, &store, cmd, read_only).await,
    }
}

#[cfg(feature = "rest")]
async fn rest(cfg: &Config, store: &Store, cmd: Cmd, read_only: bool) -> Result<ExitCode> {
    use jirasync::adapters::{rest::RestBackend, secret::load_token};
    let site = cfg.site.as_deref().context("config: `site` is required for backend: rest")?;
    let email = std::env::var("JIRA_EMAIL").context("set JIRA_EMAIL for backend: rest")?;
    let token = load_token(&email)?;
    let backend = RestBackend::new(site, email, token, read_only);
    run(&backend, cfg, store, cmd).await
}

#[cfg(not(feature = "rest"))]
async fn rest(_: &Config, _: &Store, _: Cmd, _: bool) -> Result<ExitCode> {
    bail!("backend: rest requires building with `--features rest`")
}

fn open_index(cfg: &Config, store: &Store) -> Result<Index> {
    Index::open(&store.state_dir().join("search.db"), cfg.site.clone())
}

#[cfg(feature = "embeddings")]
fn embedder() -> Result<Option<Box<dyn Embedder>>> {
    Ok(Some(Box::new(jirasync::search::embed::fast::FastEmbedder::new()?)))
}

#[cfg(not(feature = "embeddings"))]
fn embedder() -> Result<Option<Box<dyn Embedder>>> {
    Ok(None)
}

fn index_cmd(cfg: &Config, store: &Store, docs: &[PathBuf], no_embed: bool) -> Result<ExitCode> {
    let mut ix = open_index(cfg, store)?;
    let emb = if no_embed { None } else { embedder()? };
    let st = ix.index_all(&store.issues_dir(), docs, emb.as_deref())?;
    println!("indexed {} rows: +{} ~{} -{} ={} unchanged, {} embedded", ix.count()?, st.added, st.updated, st.removed, st.unchanged, st.embedded);
    Ok(ExitCode::SUCCESS)
}

fn search_cmd(cfg: &Config, store: &Store, query: &str, limit: usize, json: bool, no_embed: bool, kind: &str) -> Result<ExitCode> {
    let ix = open_index(cfg, store)?;
    if ix.count()? == 0 {
        bail!("search index is empty; run `jirasync index` first");
    }
    let text = if query == "-" { std::io::read_to_string(std::io::stdin())? } else { query.to_string() };
    let emb = if no_embed || !ix.has_vectors() { None } else { embedder()? };
    let hits = ix.search_kind(&text, limit, Kind::parse(kind).context("bad --kind")?, emb.as_deref())?;
    if json {
        println!("{}", serde_json::to_string_pretty(&hits)?);
    } else if hits.is_empty() {
        println!("no matches");
    }
    if !json {
        for (i, h) in hits.iter().enumerate() {
            let meta = [h.status.as_deref(), h.epic.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" | ");
            println!("{:>2}. [{}] {} {}  ({:.3}){}", i + 1, h.kind, h.key_or_path, h.title, h.score, if meta.is_empty() { String::new() } else { format!("  {meta}") });
            println!("      {}", h.snippet);
        }
    }
    Ok(ExitCode::SUCCESS)
}
