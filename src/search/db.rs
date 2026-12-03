use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::embed::{Embedder, cosine, from_blob, rrf, to_blob};
use super::{adf, docs, query};

const SCHEMA_VERSION: &str = "2";
const CANDIDATES: usize = 50;
const RRF_K: f64 = 60.0;
const EMBED_BATCH: usize = 32;
/// ~200 tokens: embedding cost grows with token count, and the head of a ticket carries its topic.
const EMBED_TEXT_MAX: usize = 800;
/// In the combined list, every third slot goes to a doc chunk (tickets are the primary answer).
const DOC_EVERY: usize = 3;

/// Which rows a search considers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    All,
    Issue,
    Doc,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "all" => Some(Kind::All),
            "issue" => Some(Kind::Issue),
            "doc" => Some(Kind::Doc),
            _ => None,
        }
    }
}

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

    pub fn embed_text(&self) -> String {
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
    /// Ordering score: raw per-kind score for `--kind issue|doc`; for `--kind all` a rank-based fused score
    /// (`1/(60+position)`) so the list is monotone. Not comparable across queries.
    pub score: f64,
    /// Raw BM25 (or hybrid) score within this hit's own kind.
    pub kind_score: f64,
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
        conn.execute_batch("PRAGMA case_sensitive_like=ON; CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);")?;
        let ver: Option<String> = conn.query_row("SELECT v FROM meta WHERE k='schema'", [], |r| r.get(0)).ok();
        if ver.as_deref() != Some(SCHEMA_VERSION) {
            conn.execute_batch("DROP TABLE IF EXISTS fts; DROP TABLE IF EXISTS docs; DROP TABLE IF EXISTS vec;")?;
            conn.execute("INSERT OR REPLACE INTO meta VALUES('schema', ?1)", [SCHEMA_VERSION])?;
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS docs(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, ref TEXT NOT NULL UNIQUE, source TEXT NOT NULL,
                 hash TEXT NOT NULL, title TEXT, status TEXT, epic TEXT, labels TEXT, body TEXT);
             CREATE TABLE IF NOT EXISTS vec(id INTEGER PRIMARY KEY, model TEXT NOT NULL, v BLOB NOT NULL);",
        )?;
        conn.execute_batch("CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(key, title, labels, epic, body, tokenize='porter unicode61 remove_diacritics 2');")?;
        Ok(Self { conn, site })
    }

    /// Replace the set of rows of `kind` (restricted to sources starting with `scope`) by `entries`,
    /// touching only rows whose content hash changed.
    pub fn sync(&mut self, kind: &str, scope: &str, entries: Vec<Entry>) -> Result<IndexStats> {
        let mut st = IndexStats::default();
        let tx = self.conn.transaction()?;
        let existing: HashMap<String, (i64, String)> = {
            // `scope` is a directory (or empty = all): match whole path components, not a raw string prefix.
            let mut q = tx.prepare("SELECT ref, id, hash FROM docs WHERE kind=?1 AND (?2='' OR source=?2 OR source LIKE ?3 ESCAPE '\\')")?;
            q.query_map(params![kind, scope, like_under(scope)], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, i64>(1)?, r.get::<_, String>(2)?))))?.collect::<Result<_, _>>()?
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
            tx.execute("INSERT INTO docs(kind,ref,source,hash,title,status,epic,labels,body) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)", params![e.kind, e.reference, e.source, hash, e.title, e.status, e.epic, e.labels, e.body])?;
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
        let other: Option<String> = self.conn.query_row("SELECT model FROM vec WHERE model<>?1 LIMIT 1", [emb.model_id()], |r| r.get(0)).ok();
        if let Some(m) = other {
            anyhow::bail!("index holds vectors from model {m:?} but the embedder is {:?}; refusing to mix them (delete search.db to re-embed)", emb.model_id());
        }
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
            match self.embed_missing(e) {
                Ok(n) => st.embedded = n,
                Err(err) => eprintln!("warning: embeddings skipped ({err:#}); the index is usable BM25-only"),
            }
        }
        Ok(st)
    }

    /// True when at least one vector was stored by `model`.
    pub fn has_vectors_for(&self, model: &str) -> bool {
        self.conn.query_row("SELECT EXISTS(SELECT 1 FROM vec WHERE model=?1)", [model], |r| r.get::<_, bool>(0)).unwrap_or(false)
    }

    pub fn count(&self) -> Result<usize> {
        Ok(self.conn.query_row("SELECT count(*) FROM docs", [], |r| r.get::<_, i64>(0))? as usize)
    }

    fn bm25(&self, m: &str, kind: &str, n: usize) -> Result<Vec<(i64, f64, String)>> {
        let mut q = self.conn.prepare(
            "SELECT fts.rowid, bm25(fts, 8.0, 10.0, 3.0, 3.0, 1.0), snippet(fts, 4, '', '', '...', 24) FROM fts JOIN docs ON docs.id = fts.rowid
             WHERE fts MATCH ?1 AND docs.kind = ?2 ORDER BY bm25(fts, 8.0, 10.0, 3.0, 3.0, 1.0), docs.id LIMIT ?3",
        )?;
        Ok(q.query_map(params![m, kind, n as i64], |r| Ok((r.get(0)?, -r.get::<_, f64>(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?)
    }

    fn cosine_rank(&self, qv: &[f32], model: &str, kind: &str, n: usize) -> Result<Vec<(i64, f32)>> {
        let mut q = self.conn.prepare("SELECT vec.id, vec.v FROM vec JOIN docs ON docs.id = vec.id WHERE vec.model=?1 AND docs.kind=?2")?;
        let mut all: Vec<(i64, f32)> = q.query_map(params![model, kind], |r| Ok((r.get::<_, i64>(0)?, from_blob(&r.get::<_, Vec<u8>>(1)?))))?.filter(|x| x.as_ref().is_ok_and(|(_, v)| v.len() == qv.len())).map(|x| x.map(|(id, v)| (id, cosine(qv, &v)))).collect::<Result<_, _>>()?;
        all.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0)));
        all.truncate(n);
        Ok(all)
    }

    /// Best-first `(id, score)` for one kind: BM25, or BM25 fused with cosine by RRF when `qv` is given.
    fn rank_kind(&self, kind: &str, match_expr: Option<&str>, qv: Option<(&[f32], &str)>, n: usize, snippets: &mut HashMap<i64, String>) -> Result<Vec<(i64, f64)>> {
        let bm = match match_expr {
            Some(m) => self.bm25(m, kind, n)?,
            None => vec![],
        };
        snippets.extend(bm.iter().map(|(id, _, s)| (*id, s.clone())));
        let Some((qv, model)) = qv else {
            return Ok(bm.into_iter().map(|(id, s, _)| (id, s)).collect());
        };
        let cos = self.cosine_rank(qv, model, kind, n)?;
        Ok(rrf(&[bm.iter().map(|b| b.0).collect(), cos.iter().map(|c| c.0).collect()], RRF_K))
    }

    /// BM25 search over all kinds; with an embedder and stored vectors, fuse with cosine ranking via RRF.
    pub fn search(&self, text: &str, limit: usize, emb: Option<&dyn Embedder>) -> Result<Vec<Hit>> {
        self.search_kind(text, limit, Kind::All, emb)
    }

    /// Each kind is ranked on its own (BM25 scores are only comparable within one corpus slice), then
    /// `Kind::All` interleaves them: two issues per doc chunk, the rest filling once one list runs out.
    pub fn search_kind(&self, text: &str, limit: usize, kind: Kind, emb: Option<&dyn Embedder>) -> Result<Vec<Hit>> {
        let m = query::to_match(text);
        let n = CANDIDATES.max(limit);
        let qv = match emb {
            Some(e) if self.has_vectors_for(e.model_id()) => match e.embed(&[text.chars().take(EMBED_TEXT_MAX).collect()]).map(|v| v.into_iter().next()) {
                Ok(Some(v)) => Some((v, e.model_id().to_string())),
                Ok(None) => None,
                Err(err) => {
                    eprintln!("warning: embedding the query failed ({err:#}); showing BM25-only results");
                    None
                }
            },
            _ => None,
        };
        let qv_ref = qv.as_ref().map(|(v, m)| (v.as_slice(), m.as_str()));
        let mut snippets = HashMap::new();
        let mut lists: Vec<Vec<(i64, f64)>> = Vec::new();
        for k in [("issue", Kind::Issue), ("doc", Kind::Doc)] {
            if kind == Kind::All || kind == k.1 {
                lists.push(self.rank_kind(k.0, m.as_deref(), qv_ref, n, &mut snippets)?);
            }
        }
        let merged = match lists.len() {
            1 => lists.remove(0),
            _ => interleave(&lists[0], &lists[1], DOC_EVERY),
        };
        merged
            .into_iter()
            .take(limit)
            .enumerate()
            .map(|(pos, (id, score))| {
                let mut h = self.hit(id, score, snippets.get(&id))?;
                if kind == Kind::All {
                    h.score = 1.0 / (RRF_K + pos as f64 + 1.0);
                }
                Ok(h)
            })
            .collect()
    }

    fn hit(&self, id: i64, score: f64, snippet: Option<&String>) -> Result<Hit> {
        let (kind, source, title, status, epic, labels, body): (String, String, String, String, String, String, String) = self.conn.query_row(
            "SELECT kind, source, title, status, epic, labels, body FROM docs WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )?;
        let snippet = snippet.filter(|s| !s.trim().is_empty()).cloned().unwrap_or_else(|| fallback_snippet(&title, &epic, &labels, &body)).replace('\n', " ");
        let url = if kind == "issue" { self.site.as_deref().map(|site| format!("{}/browse/{source}", base_url(site))) } else { Some(format!("file://{source}")) };
        let nz = |s: String| (!s.is_empty()).then_some(s);
        Ok(Hit { kind, key_or_path: source, title, score, kind_score: score, status: nz(status), epic: nz(epic), snippet, url })
    }
}

/// Start of the body, or for rows with no body the summary, epic, and labels so the snippet is never blank.
fn fallback_snippet(title: &str, epic: &str, labels: &str, body: &str) -> String {
    if !body.trim().is_empty() {
        return body.trim().chars().take(160).collect();
    }
    let parts = [title.to_string(), epic.to_string(), if labels.is_empty() { String::new() } else { format!("labels: {labels}") }];
    parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" | ")
}

/// `primary` order with one `secondary` item after every `every - 1` primaries; leftovers append.
fn interleave(primary: &[(i64, f64)], secondary: &[(i64, f64)], every: usize) -> Vec<(i64, f64)> {
    let (mut p, mut s) = (primary.iter(), secondary.iter());
    let mut out = Vec::with_capacity(primary.len() + secondary.len());
    loop {
        let before = out.len();
        for _ in 0..every - 1 {
            out.extend(p.next().copied());
        }
        out.extend(s.next().copied());
        if out.len() == before {
            return out;
        }
    }
}

/// LIKE pattern matching paths strictly under `dir` (`%`, `_` and `\` in `dir` are literal).
fn like_under(dir: &str) -> String {
    let mut p = String::with_capacity(dir.len() + 2);
    for c in dir.trim_end_matches('/').chars() {
        if matches!(c, '%' | '_' | '\\') {
            p.push('\\');
        }
        p.push(c);
    }
    p.push_str("/%");
    p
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
