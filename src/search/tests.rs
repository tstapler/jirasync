use std::path::Path;

use anyhow::Result;
use serde_json::json;

use super::embed::Embedder;
use super::{Entry, Index, Kind};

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

fn entry(kind: &'static str, reference: &str, title: &str, labels: &str, body: &str) -> Entry {
    Entry { kind, reference: reference.into(), source: reference.into(), title: title.into(), labels: labels.into(), epic: String::new(), status: String::new(), body: body.into() }
}

fn mem_with(entries: Vec<Entry>) -> Index {
    let mut ix = Index::in_memory(None).unwrap();
    ix.sync("issue", "", entries).unwrap();
    ix
}

#[test]
fn sync_should_not_delete_rows_of_a_sibling_directory_sharing_a_name_prefix() {
    let d = tempfile::tempdir().unwrap();
    for sub in ["docs", "docs-old", "do_cs"] {
        std::fs::create_dir(d.path().join(sub)).unwrap();
        std::fs::write(d.path().join(sub).join("a.md"), format!("# T\n{sub} content\n")).unwrap();
    }
    let mut ix = Index::in_memory(None).unwrap();
    for sub in ["docs", "docs-old", "do_cs"] {
        ix.index_docs(&d.path().join(sub)).unwrap();
    }
    assert_eq!(ix.count().unwrap(), 3);
    std::fs::remove_file(d.path().join("docs").join("a.md")).unwrap();
    let s = ix.index_docs(&d.path().join("docs")).unwrap();
    assert_eq!((s.removed, ix.count().unwrap()), (1, 2));
    // `_` is a LIKE wildcard: re-indexing `do_cs` must not touch `docs`-style siblings either.
    let s = ix.index_docs(&d.path().join("do_cs")).unwrap();
    assert_eq!((s.removed, s.unchanged), (0, 1));
}

#[test]
fn sync_should_detect_changes_in_body_title_and_labels_separately() {
    let mut ix = mem_with(vec![entry("issue", "A", "t", "l", "b")]);
    for changed in [entry("issue", "A", "t", "l", "b2"), entry("issue", "A", "t2", "l", "b2"), entry("issue", "A", "t2", "l2", "b2")] {
        let s = ix.sync("issue", "", vec![changed]).unwrap();
        assert_eq!((s.updated, s.unchanged), (1, 0));
    }
    assert_eq!(ix.sync("issue", "", vec![entry("issue", "A", "t2", "l2", "b2")]).unwrap().unchanged, 1);
}

#[test]
fn sync_update_should_drop_old_text_and_old_vector_and_removal_should_drop_vector() {
    let mut ix = mem_with(vec![entry("issue", "A", "karpenter", "", "oldterm"), entry("issue", "B", "other", "", "x")]);
    assert_eq!(ix.embed_missing(&Fake).unwrap(), 2);
    ix.sync("issue", "", vec![entry("issue", "A", "karpenter", "", "newterm"), entry("issue", "B", "other", "", "x")]).unwrap();
    assert!(ix.search("oldterm", 5, None).unwrap().is_empty(), "stale fts row survived the update");
    assert_eq!(ix.search("newterm", 5, None).unwrap().len(), 1);
    assert_eq!(ix.embed_missing(&Fake).unwrap(), 1, "updated row must be re-embedded");
    ix.sync("issue", "", vec![entry("issue", "B", "other", "", "x")]).unwrap();
    assert!(ix.search("karpenter", 5, None).unwrap().is_empty());
    assert_eq!(ix.embed_missing(&Fake).unwrap(), 0);
    ix.sync("issue", "", vec![entry("issue", "A", "karpenter", "", "again"), entry("issue", "B", "other", "", "x")]).unwrap();
    assert_eq!(ix.embed_missing(&Fake).unwrap(), 1, "a removed row's vector must not be reused by a re-added row");
}

#[test]
fn open_should_reset_the_index_when_the_schema_version_differs() {
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("search.db");
    let mut ix = Index::open(&path, None).unwrap();
    ix.sync("issue", "", vec![entry("issue", "A", "t", "", "b")]).unwrap();
    drop(ix);
    rusqlite::Connection::open(&path).unwrap().execute("UPDATE meta SET v='0' WHERE k='schema'", []).unwrap();
    assert_eq!(Index::open(&path, None).unwrap().count().unwrap(), 0);
    assert_eq!(Index::open(&path, None).unwrap().count().unwrap(), 0);
}

#[test]
fn embed_missing_should_refuse_to_mix_models_and_keep_existing_vectors() {
    let mut ix = mem_with(vec![entry("issue", "A", "karpenter", "", "b")]);
    ix.embed_missing(&Fake).unwrap();
    let err = ix.embed_missing(&OtherModel).unwrap_err();
    assert!(format!("{err:#}").contains("refusing to mix"), "{err:#}");
    assert!(ix.has_vectors_for("fake") && !ix.has_vectors_for("other"));
    // The failed attempt did not purge: the original model still searches semantically.
    assert_eq!(ix.search("node scaling", 3, Some(&Fake)).unwrap()[0].key_or_path, "A");
}

#[test]
fn index_all_should_warn_and_stay_usable_when_embedding_fails() {
    let d = tempfile::tempdir().unwrap();
    corpus(d.path());
    let mut ix = Index::in_memory(None).unwrap();
    let st = ix.index_all(d.path(), &[], Some(&Failing)).unwrap();
    assert_eq!((st.added, st.embedded), (4, 0));
    assert!(!ix.has_vectors_for("fake"));
}

#[test]
fn search_should_fall_back_to_bm25_when_embedding_the_query_fails() {
    let mut ix = mem_with(vec![entry("issue", "A", "karpenter upgrade", "", "b")]);
    ix.embed_missing(&Fake).unwrap();
    let hits = ix.search("karpenter", 3, Some(&Failing)).unwrap();
    assert_eq!(hits[0].key_or_path, "A");
}

#[test]
fn search_should_ignore_vectors_of_another_model_or_dimension() {
    let mut ix = mem_with(vec![entry("issue", "A", "karpenter", "", "b")]);
    ix.embed_missing(&Fake).unwrap();
    // "node scaling" has no BM25 match; only a cosine hit could return A.
    assert!(ix.search("node scaling", 3, Some(&OtherModel)).unwrap().is_empty(), "other model id must not be searched");
    assert!(ix.search("node scaling", 3, Some(&WideFake)).unwrap().is_empty(), "rows with a different vector length must be skipped, not ranked at random");
}

#[test]
fn hybrid_score_should_be_two_reciprocal_ranks_for_an_item_first_in_both_lists() {
    let mut ix = mem_with(vec![entry("issue", "CAP-2", "image signing", "", "provenance"), entry("issue", "CAP-3", "unrelated", "", "x")]);
    ix.embed_missing(&Fake).unwrap();
    let h = &ix.search_kind("image signing", 3, Kind::Issue, Some(&Fake)).unwrap()[0];
    assert_eq!(h.key_or_path, "CAP-2");
    assert!((h.score - 2.0 / 61.0).abs() < 1e-9, "{}", h.score);
}

#[test]
fn search_should_return_all_matches_up_to_the_limit_even_beyond_the_candidate_pool() {
    let entries: Vec<Entry> = (0..60).map(|i| entry("issue", &format!("K-{i}"), "widget", "", "x")).collect();
    let ix = mem_with(entries);
    assert_eq!(ix.search("widget", 100, None).unwrap().len(), 60);
    assert_eq!(ix.search("widget", 3, None).unwrap().len(), 3);
}

#[test]
fn hybrid_search_should_respect_kind_when_ranking_by_vector() {
    let mut ix = mem_with(vec![entry("issue", "I-1", "signing keys", "", "x")]);
    ix.sync("doc", "", vec![entry("doc", "/d/a.md#0", "Karpenter autoscaling", "", "node scaling")]).unwrap();
    ix.embed_missing(&Fake).unwrap();
    // The doc is the nearest vector to "node scaling"; the issue filter must exclude it.
    assert!(ix.search_kind("node scaling", 5, Kind::Issue, Some(&Fake)).unwrap().iter().all(|h| h.kind == "issue"));
    let docs = ix.search_kind("node scaling", 5, Kind::Doc, Some(&Fake)).unwrap();
    assert!(!docs.is_empty() && docs.iter().all(|h| h.kind == "doc"));
}

#[test]
fn kind_all_should_show_a_monotone_score_and_keep_the_raw_kind_score() {
    let mut ix = mem_with(vec![entry("issue", "I-1", "failover reservations", "", "x"), entry("issue", "I-2", "failover reservations audit", "", "x")]);
    ix.sync("doc", "", vec![entry("doc", "/d/a.md#0", "failover", "", &"failover reservations ".repeat(30))]).unwrap();
    let hits = ix.search_kind("failover reservations", 5, Kind::All, None).unwrap();
    assert_eq!(hits.iter().map(|h| h.kind.as_str()).collect::<Vec<_>>(), ["issue", "issue", "doc"]);
    assert!(hits.windows(2).all(|w| w[0].score > w[1].score), "{hits:?}");
    assert!(hits[2].kind_score > 0.0 && hits[2].kind_score != hits[2].score);
}

#[test]
fn snippet_should_fall_back_when_the_body_is_only_whitespace() {
    let mut ix = mem_with(vec![entry("issue", "I-1", "blue green", "nop", "  \n\t ")]);
    let h = &ix.search("blue", 3, None).unwrap()[0];
    assert_eq!(h.snippet, "blue green | labels: nop");
    ix.sync("issue", "", vec![entry("issue", "I-1", "blue green", "nop", "  padded body  ")]).unwrap();
    assert_eq!(ix.search("padded", 3, None).unwrap()[0].snippet.trim(), "padded body");
}

#[test]
fn cosine_should_be_zero_for_mismatched_lengths() {
    assert_eq!(super::embed::cosine(&[1.0, 2.0], &[1.0, 2.0, 3.0]), 0.0);
}

struct OtherModel;
impl Embedder for OtherModel {
    fn model_id(&self) -> &str {
        "other"
    }
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Fake.embed(texts)
    }
}

/// Same model id as `Fake` but a different vector length.
struct WideFake;
impl Embedder for WideFake {
    fn model_id(&self) -> &str {
        "fake"
    }
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(Fake.embed(texts)?.into_iter().map(|mut v| {
            v.extend([0.5, 0.5]);
            v
        }).collect())
    }
}

struct Failing;
impl Embedder for Failing {
    fn model_id(&self) -> &str {
        "fake"
    }
    fn embed(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
        anyhow::bail!("daemon went away")
    }
}
