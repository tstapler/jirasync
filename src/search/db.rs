use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::embed::{Embedder, cosine, from_blob, rrf, to_blob};
use super::{adf, docs, query};

const SCHEMA_VERSION: &str = "1";
const CANDIDATES: usize = 50;
const RRF_K: f64 = 60.0;
const EMBED_BATCH: usize = 32;
const EMBED_TEXT_MAX: usize = 1500;

/// One searchable row (an issue or a doc chunk).
#[derive(Debug, Clone)]
pub struct Entry {
    pub kind: &'static str,
    /// Unique id: issue key, or `<path>#<n>` for doc chunks.
    pub reference: String,
    /// Origin file/key shown to users (issue key or file path).
    pub source: String,
    pub title: String,
    pub labels: String,
    pub epic: String,
    pub status: String,
    pub body: String,
}

impl Entry {
    fn hash(&self) -> String {
        let mut h = Sha256::new();
        for p in [self.kind, &self.reference, &self.source, &self.title, &self.labels, &self.epic, &self.status, &self.body] {
            h.update(p.as_bytes());
            h.update([0]);
        }
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn embed_text(&self) -> String {
        let t = format!("{}. {} {}", self.title, self.epic, self.body);
        t.chars().take(EMBED_TEXT_MAX).collect()
    }

    /// Build from a raw `issues/<KEY>.json` value (ADF description and comments flattened).
    pub fn from_issue(raw: &Value) -> Option<Entry> {
        let key = raw["key"].as_str()?.to_string();
        let f = &raw["fields"];
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let mut body = adf::flatten(&f["description"]);
        for c in f["comment"]["comments"].as_array().into_iter().flatten() {
            let t = adf::flatten(&c["body"]);
            if !t.is_empty() {
                body.push('\n');
                body.push_str(&t);
            }
        }
        let epic = match (f["parent"]["key"].as_str(), f["parent"]["fields"]["summary"].as_str()) {
            (Some(k), Some(sm)) => format!("{k}: {sm}"),
            (Some(k), None) => k.to_string(),
            _ => String::new(),
        };
        let labels = f["labels"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
        Some(Entry { kind: "issue", reference: key.clone(), source: key, title: s(&f["summary"]), labels, epic, status: s(&f["status"]["name"]), body })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct IndexStats {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub unchanged: usize,
    pub embedded: usize,
}

impl IndexStats {
    fn merge(&mut self, o: IndexStats) {
        self.added += o.added;
        self.updated += o.updated;
        self.removed += o.removed;
        self.unchanged += o.unchanged;
        self.embedded += o.embedded;
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Hit {
    pub kind: String,
    pub key_or_path: String,
    pub title: String,
    pub score: f64,
    pub status: Option<String>,
    pub epic: Option<String>,
    pub snippet: String,
    pub url: Option<String>,
}

pub struct Index {
    conn: Connection,
    site: Option<String>,
}

impl Index {
    pub fn open(path: &Path, site: Option<String>) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Self::init(Connection::open(path).with_context(|| format!("opening {}", path.display()))?, site)
    }

    pub fn in_memory(site: Option<String>) -> Result<Self> {
        Self::init(Connection::open_in_memory()?, site)
    }

    fn init(conn: Connection, site: Option<String>) -> Result<Self> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);
             CREATE TABLE IF NOT EXISTS docs(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, ref TEXT NOT NULL UNIQUE, source TEXT NOT NULL,
                 hash TEXT NOT NULL, title TEXT, status TEXT, epic TEXT, body TEXT);
             CREATE TABLE IF NOT EXISTS vec(id INTEGER PRIMARY KEY, model TEXT NOT NULL, v BLOB NOT NULL);",
        )?;
        let ver: Option<String> = conn.query_row("SELECT v FROM meta WHERE k='schema'", [], |r| r.get(0)).ok();
        if ver.as_deref() != Some(SCHEMA_VERSION) {
            conn.execute_batch("DROP TABLE IF EXISTS fts; DELETE FROM docs; DELETE FROM vec;")?;
            conn.execute("INSERT OR REPLACE INTO meta VALUES('schema', ?1)", [SCHEMA_VERSION])?;
        }
        conn.execute_batch("CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(key, title, labels, epic, body, tokenize='porter unicode61 remove_diacritics 2');")?;
        Ok(Self { conn, site })
    }

    /// Replace the set of rows of `kind` (restricted to sources starting with `scope`) by `entries`,
    /// touching only rows whose content hash changed.
    pub fn sync(&mut self, kind: &str, scope: &str, entries: Vec<Entry>) -> Result<IndexStats> {
        let mut st = IndexStats::default();
        let tx = self.conn.transaction()?;
        let existing: HashMap<String, (i64, String)> = {
            let mut q = tx.prepare("SELECT ref, id, hash FROM docs WHERE kind=?1 AND substr(source,1,length(?2))=?2")?;
            q.query_map(params![kind, scope], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, i64>(1)?, r.get::<_, String>(2)?))))?.collect::<Result<_, _>>()?
        };
        let mut seen = std::collections::HashSet::new();
        for e in entries {
            let hash = e.hash();
            seen.insert(e.reference.clone());
            match existing.get(&e.reference) {
                Some((_, h)) if *h == hash => {
                    st.unchanged += 1;
                    continue;
                }
                Some((id, _)) => {
                    delete_row(&tx, *id)?;
                    st.updated += 1;
                }
                None => st.added += 1,
            }
            tx.execute("INSERT INTO docs(kind,ref,source,hash,title,status,epic,body) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)", params![e.kind, e.reference, e.source, hash, e.title, e.status, e.epic, e.body])?;
            let id = tx.last_insert_rowid();
            tx.execute("INSERT INTO fts(rowid,key,title,labels,epic,body) VALUES(?1,?2,?3,?4,?5,?6)", params![id, e.source, e.title, e.labels, e.epic, e.body])?;
        }
        for (r, (id, _)) in &existing {
            if !seen.contains(r) {
                delete_row(&tx, *id)?;
                st.removed += 1;
            }
        }
        tx.commit()?;
        Ok(st)
    }

    /// Index `<dir>/issues/*.json`.
    pub fn index_issues(&mut self, issues_dir: &Path) -> Result<IndexStats> {
        let mut entries = Vec::new();
        let rd = std::fs::read_dir(issues_dir).with_context(|| format!("reading {}", issues_dir.display()))?;
        for ent in rd {
            let p = ent?.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if p.extension().is_none_or(|e| e != "json") || name.ends_with(".conflict.json") {
                continue;
            }
            let raw: Value = serde_json::from_slice(&std::fs::read(&p)?).with_context(|| format!("parsing {}", p.display()))?;
            if let Some(e) = Entry::from_issue(&raw) {
                entries.push(e);
            }
        }
        self.sync("issue", "", entries)
    }

    /// Index markdown files under `dir` (recursive), skipping `*.comments.md`.
    pub fn index_docs(&mut self, dir: &Path) -> Result<IndexStats> {
        let dir = dir.canonicalize().with_context(|| format!("docs dir {}", dir.display()))?;
        let mut files = Vec::new();
        collect_md(&dir, &mut files)?;
        files.sort();
        let mut entries = Vec::new();
        for f in &files {
            let text = std::fs::read_to_string(f)?;
            let stem = f.file_stem().and_then(|s| s.to_str()).unwrap_or("doc");
            let source = f.to_string_lossy().into_owned();
            for (i, c) in docs::chunk_markdown(stem, &text).into_iter().enumerate() {
                entries.push(Entry { kind: "doc", reference: format!("{source}#{i}"), source: source.clone(), title: c.title, labels: String::new(), epic: String::new(), status: String::new(), body: c.body });
            }
        }
        self.sync("doc", &dir.to_string_lossy(), entries)
    }

    /// Embed every row lacking a vector for this model; drop vectors from other models.
    pub fn embed_missing(&mut self, emb: &dyn Embedder) -> Result<usize> {
        self.conn.execute("DELETE FROM vec WHERE model<>?1", [emb.model_id()])?;
        let todo: Vec<(i64, String)> = {
            let mut q = self.conn.prepare("SELECT id, title, epic, body FROM docs WHERE id NOT IN (SELECT id FROM vec)")?;
            q.query_map([], |r| {
                let e = Entry { kind: "", reference: String::new(), source: String::new(), title: r.get(1)?, labels: String::new(), epic: r.get(2)?, status: String::new(), body: r.get(3)? };
                Ok((r.get(0)?, e.embed_text()))
            })?
            .collect::<Result<_, _>>()?
        };
        for batch in todo.chunks(EMBED_BATCH) {
            let texts: Vec<String> = batch.iter().map(|b| b.1.clone()).collect();
            let vecs = emb.embed(&texts)?;
            anyhow::ensure!(vecs.len() == batch.len(), "embedder returned {} vectors for {} texts", vecs.len(), batch.len());
            let tx = self.conn.transaction()?;
            for ((id, _), v) in batch.iter().zip(vecs) {
                tx.execute("INSERT OR REPLACE INTO vec(id,model,v) VALUES(?1,?2,?3)", params![id, emb.model_id(), to_blob(&v)])?;
            }
            tx.commit()?;
        }
        Ok(todo.len())
    }

    pub fn index_all(&mut self, issues_dir: &Path, doc_dirs: &[std::path::PathBuf], emb: Option<&dyn Embedder>) -> Result<IndexStats> {
        let mut st = self.index_issues(issues_dir)?;
        for d in doc_dirs {
            st.merge(self.index_docs(d)?);
        }
        if let Some(e) = emb {
            st.embedded = self.embed_missing(e)?;
        }
        Ok(st)
    }

    pub fn has_vectors(&self) -> bool {
        self.conn.query_row("SELECT EXISTS(SELECT 1 FROM vec)", [], |r| r.get::<_, bool>(0)).unwrap_or(false)
    }

    pub fn count(&self) -> Result<usize> {
        Ok(self.conn.query_row("SELECT count(*) FROM docs", [], |r| r.get::<_, i64>(0))? as usize)
    }

    fn bm25(&self, m: &str, n: usize) -> Result<Vec<(i64, f64, String)>> {
        let mut q = self.conn.prepare(
            "SELECT rowid, bm25(fts, 8.0, 10.0, 3.0, 3.0, 1.0), snippet(fts, 4, '', '', '...', 24) FROM fts WHERE fts MATCH ?1 ORDER BY bm25(fts, 8.0, 10.0, 3.0, 3.0, 1.0) LIMIT ?2",
        )?;
        Ok(q.query_map(params![m, n as i64], |r| Ok((r.get(0)?, -r.get::<_, f64>(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?)
    }

    fn cosine_rank(&self, qv: &[f32], model: &str, n: usize) -> Result<Vec<(i64, f32)>> {
        let mut q = self.conn.prepare("SELECT id, v FROM vec WHERE model=?1")?;
        let mut all: Vec<(i64, f32)> = q.query_map([model], |r| Ok((r.get::<_, i64>(0)?, from_blob(&r.get::<_, Vec<u8>>(1)?))))?.map(|x| x.map(|(id, v)| (id, cosine(qv, &v)))).collect::<Result<_, _>>()?;
        all.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        all.truncate(n);
        Ok(all)
    }

    /// BM25 search; with an embedder and stored vectors, fuse with cosine ranking via RRF.
    pub fn search(&self, text: &str, limit: usize, emb: Option<&dyn Embedder>) -> Result<Vec<Hit>> {
        let bm = match query::to_match(text) {
            Some(m) => self.bm25(&m, CANDIDATES.max(limit))?,
            None => vec![],
        };
        let snippets: HashMap<i64, String> = bm.iter().map(|(id, _, s)| (*id, s.clone())).collect();
        let mut ranked: Vec<(i64, f64)> = bm.iter().map(|(id, s, _)| (*id, *s)).collect();
        if let Some(e) = emb {
            let have: i64 = self.conn.query_row("SELECT count(*) FROM vec WHERE model=?1", [e.model_id()], |r| r.get(0))?;
            if have > 0 {
                let qv = e.embed(&[text.chars().take(EMBED_TEXT_MAX).collect()])?.into_iter().next().context("embedder returned nothing")?;
                let cos = self.cosine_rank(&qv, e.model_id(), CANDIDATES.max(limit))?;
                ranked = rrf(&[bm.iter().map(|b| b.0).collect(), cos.iter().map(|c| c.0).collect()], RRF_K);
            }
        }
        ranked.truncate(limit);
        ranked.into_iter().map(|(id, score)| self.hit(id, score, snippets.get(&id))).collect()
    }

    fn hit(&self, id: i64, score: f64, snippet: Option<&String>) -> Result<Hit> {
        let (kind, source, title, status, epic, body): (String, String, String, String, String, String) = self.conn.query_row(
            "SELECT kind, source, title, status, epic, body FROM docs WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )?;
        let snippet = snippet.filter(|s| !s.is_empty()).cloned().unwrap_or_else(|| body.chars().take(160).collect()).replace('\n', " ");
        let url = if kind == "issue" { self.site.as_deref().map(|site| format!("{}/browse/{source}", base_url(site))) } else { Some(format!("file://{source}")) };
        let nz = |s: String| (!s.is_empty()).then_some(s);
        Ok(Hit { kind, key_or_path: source, title, score, status: nz(status), epic: nz(epic), snippet, url })
    }
}

fn base_url(site: &str) -> String {
    let s = site.trim_end_matches('/');
    if s.starts_with("http") { s.to_string() } else { format!("https://{s}") }
}

fn delete_row(tx: &rusqlite::Transaction, id: i64) -> Result<()> {
    tx.execute("DELETE FROM docs WHERE id=?1", [id])?;
    tx.execute("DELETE FROM fts WHERE rowid=?1", [id])?;
    tx.execute("DELETE FROM vec WHERE id=?1", [id])?;
    Ok(())
}

fn collect_md(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<()> {
    for ent in std::fs::read_dir(dir)? {
        let p = ent?.path();
        if p.is_dir() {
            collect_md(&p, out)?;
        } else if p.extension().is_some_and(|e| e == "md") && !p.to_string_lossy().ends_with(".comments.md") {
            out.push(p);
        }
    }
    Ok(())
}
