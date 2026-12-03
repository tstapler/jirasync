use std::path::Path;

use anyhow::Result;
use serde_json::json;

use super::embed::Embedder;
use super::{Index, Kind};

fn issue(key: &str, summary: &str, desc: &str, parent: Option<(&str, &str)>) -> serde_json::Value {
    let mut f = json!({"summary": summary, "status": {"name": "To Do"}, "labels": ["nop"],
        "description": {"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":desc}]}]},
        "comment": {"comments": [{"body": {"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"zebracomment"}]}]}}]}});
    if let Some((k, s)) = parent {
        f["parent"] = json!({"key": k, "fields": {"summary": s}});
    }
    json!({"key": key, "fields": f})
}

fn write(dir: &Path, v: &serde_json::Value) {
    std::fs::write(dir.join(format!("{}.json", v["key"].as_str().unwrap())), serde_json::to_vec(v).unwrap()).unwrap();
}

fn corpus(dir: &Path) {
    write(dir, &issue("CAP-1", "Karpenter 1.15 upgrade", "Upgrade Karpenter controllers across clusters", Some(("CAP-100", "Autoscaling"))));
    write(dir, &issue("CAP-2", "Image signing for supply chain audit", "Sign container images and verify provenance", Some(("CAP-200", "Security"))));
    write(dir, &issue("CAP-3", "Daemonset percentage rollouts", "Blue green deployment safety, roll out daemonsets by percentage", None));
    write(dir, &issue("CAP-4", "Remove failover reservations", "Delete reservations that are no longer used for failover", None));
}

#[test]
fn search_should_rank_matching_issue_first_with_stemming_and_epic() {
    let d = tempfile::tempdir().unwrap();
    corpus(d.path());
    let mut ix = Index::in_memory(Some("example.atlassian.net".into())).unwrap();
    ix.index_issues(d.path()).unwrap();
    let hits = ix.search("We need to upgrading karpenter on all clusters", 5, None).unwrap();
    assert_eq!(hits[0].key_or_path, "CAP-1");
    assert_eq!(hits[0].epic.as_deref(), Some("CAP-100: Autoscaling"));
    assert_eq!(hits[0].url.as_deref(), Some("https://example.atlassian.net/browse/CAP-1"));
    let hits = ix.search("signed images, provenance and auditing of the supply chain", 5, None).unwrap();
    assert_eq!(hits[0].key_or_path, "CAP-2");
}

#[test]
fn search_should_weight_summary_above_body_and_find_comments_and_keys() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), &issue("CAP-10", "Reservations cleanup", "nothing relevant", None));
    write(d.path(), &issue("CAP-11", "Other topic", "reservations reservations reservations", None));
    let mut ix = Index::in_memory(None).unwrap();
    ix.index_issues(d.path()).unwrap();
    assert_eq!(ix.search("reservations", 5, None).unwrap()[0].key_or_path, "CAP-10");
    assert_eq!(ix.search("zebracomment", 5, None).unwrap().len(), 2);
    assert_eq!(ix.search("CAP-11", 5, None).unwrap()[0].key_or_path, "CAP-11");
    assert_eq!(ix.search("reservations", 1, None).unwrap()[0].url, None);
}

#[test]
fn search_should_not_error_on_hostile_input() {
    let d = tempfile::tempdir().unwrap();
    corpus(d.path());
    let mut ix = Index::in_memory(None).unwrap();
    ix.index_issues(d.path()).unwrap();
    for q in ["\"unbalanced", "a AND OR NOT b", "NEAR(a b)", "col:val -x *", "CAP-", "(((", "'; DROP TABLE docs;--", "", "   "] {
        ix.search(q, 5, None).unwrap_or_else(|e| panic!("{q:?}: {e}"));
    }
}

#[test]
fn index_should_be_incremental_by_content_hash_and_remove_deleted() {
    let d = tempfile::tempdir().unwrap();
    corpus(d.path());
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("search.db");
    let mut ix = Index::open(&path, None).unwrap();
    let s = ix.index_issues(d.path()).unwrap();
    assert_eq!((s.added, s.updated, s.unchanged, s.removed), (4, 0, 0, 0));
    drop(ix);
    let mut ix = Index::open(&path, None).unwrap();
    let s = ix.index_issues(d.path()).unwrap();
    assert_eq!((s.added, s.updated, s.unchanged, s.removed), (0, 0, 4, 0));
    write(d.path(), &issue("CAP-1", "Karpenter 1.16 rollout", "changed", None));
    std::fs::remove_file(d.path().join("CAP-4.json")).unwrap();
    write(d.path(), &issue("CAP-5", "Brand new", "fresh", None));
    let s = ix.index_issues(d.path()).unwrap();
    assert_eq!((s.added, s.updated, s.unchanged, s.removed), (1, 1, 2, 1));
    assert_eq!(ix.count().unwrap(), 4);
    assert!(ix.search("failover reservations", 5, None).unwrap().is_empty());
    assert_eq!(ix.search("1.16", 5, None).unwrap()[0].key_or_path, "CAP-1");
}

#[test]
fn index_docs_should_chunk_label_kind_and_skip_comment_files() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("plan.md"), "# Overview\nintro\n## Rollouts\nHeartbeat canary percentage rollouts for daemonsets\n").unwrap();
    std::fs::write(d.path().join("plan.md.comments.md"), "# C\nsecretcomment\n").unwrap();
    let mut ix = Index::in_memory(None).unwrap();
    let s = ix.index_docs(d.path()).unwrap();
    assert_eq!(s.added, 2);
    let hits = ix.search("canary rollouts daemonsets", 3, None).unwrap();
    assert_eq!(hits[0].kind, "doc");
    assert_eq!(hits[0].title, "plan > Rollouts");
    assert!(ix.search("secretcomment", 3, None).unwrap().is_empty());
    let s = ix.index_docs(d.path()).unwrap();
    assert_eq!((s.unchanged, s.added), (2, 0));
}

/// Maps text to a 3-d "topic" vector by keyword, so semantic matches need no shared words.
struct Fake;
impl Embedder for Fake {
    fn model_id(&self) -> &str {
        "fake"
    }
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts
            .iter()
            .map(|t| {
                let t = t.to_lowercase();
                let has = |ws: &[&str]| if ws.iter().any(|w| t.contains(w)) { 1.0 } else { 0.0 };
                vec![has(&["karpenter", "autoscal", "node scaling"]), has(&["signing", "provenance", "supply chain"]), 0.01]
            })
            .collect())
    }
}

#[test]
fn hybrid_search_should_surface_semantic_match_with_no_shared_terms() {
    let d = tempfile::tempdir().unwrap();
    corpus(d.path());
    let mut ix = Index::in_memory(None).unwrap();
    ix.index_issues(d.path()).unwrap();
    assert_eq!(ix.embed_missing(&Fake).unwrap(), 4);
    assert_eq!(ix.embed_missing(&Fake).unwrap(), 0);
    // "node scaling" shares no stemmed term with CAP-1 text, so BM25 alone returns nothing.
    assert!(ix.search("node scaling", 3, None).unwrap().is_empty());
    let hits = ix.search("node scaling", 3, Some(&Fake)).unwrap();
    assert_eq!(hits[0].key_or_path, "CAP-1");
}

#[test]
fn hybrid_search_should_fuse_both_rankings() {
    let d = tempfile::tempdir().unwrap();
    corpus(d.path());
    let mut ix = Index::in_memory(None).unwrap();
    ix.index_issues(d.path()).unwrap();
    ix.embed_missing(&Fake).unwrap();
    // BM25 ranks CAP-2 (matches "image signing") and the vector side ranks CAP-2 first too: top of both lists wins.
    let hits = ix.search("image signing", 4, Some(&Fake)).unwrap();
    assert_eq!(hits[0].key_or_path, "CAP-2");
    assert!(hits[0].score > hits[1].score);
}

#[test]
fn search_should_rank_per_kind_so_doc_chunks_do_not_outrank_tickets() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), &issue("CAP-1", "Failover reservations", "cleanup", None));
    write(d.path(), &issue("CAP-2", "Failover reservations audit", "audit", None));
    write(d.path(), &issue("CAP-3", "Failover reservations review", "review", None));
    let docs = tempfile::tempdir().unwrap();
    let dense = "failover reservations ".repeat(40);
    std::fs::write(docs.path().join("plan.md"), format!("# Failover reservations\n{dense}\n# Other\n{dense}\n")).unwrap();
    let mut ix = Index::in_memory(None).unwrap();
    ix.index_issues(d.path()).unwrap();
    ix.index_docs(docs.path()).unwrap();

    let kinds = |k| ix.search_kind("failover reservations", 10, k, None).unwrap().into_iter().map(|h| h.kind).collect::<Vec<_>>();
    assert_eq!(kinds(Kind::Issue), ["issue"; 3]);
    assert_eq!(kinds(Kind::Doc), ["doc"; 2]);
    // Two tickets per doc chunk, tickets first, even though the doc text is far denser in the query terms.
    assert_eq!(kinds(Kind::All), ["issue", "issue", "doc", "issue", "doc"]);
}

#[test]
fn search_should_fall_back_to_summary_epic_and_labels_for_empty_description() {
    let d = tempfile::tempdir().unwrap();
    let mut v = issue("CAP-7", "Blue green rollouts", "", Some(("CAP-1", "Deployment safety")));
    v["fields"]["description"] = serde_json::Value::Null;
    v["fields"]["comment"] = serde_json::Value::Null;
    write(d.path(), &v);
    let mut ix = Index::in_memory(None).unwrap();
    ix.index_issues(d.path()).unwrap();
    let h = &ix.search("blue green", 3, None).unwrap()[0];
    assert_eq!(h.snippet, "Blue green rollouts | CAP-1: Deployment safety | labels: nop");
}

#[test]
fn index_should_not_need_mappings_in_config() {
    // `index`/`search` take only `output_dir`/`site`; see config tests for the parse-level guarantee.
    let c = crate::config::Config::parse("output_dir: jira\n").unwrap();
    assert!(c.mappings.is_empty());
}
