use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;

#[derive(Default)]
struct Fake {
    issues: RefCell<BTreeMap<String, Value>>,
    updates: RefCell<Vec<(String, Vec<FieldChange>)>>,
    creates: RefCell<Vec<NewIssue>>,
    fail_get: RefCell<Vec<String>>,
    inflight: Cell<usize>,
    max_inflight: Cell<usize>,
}

impl Fake {
    fn put(&self, key: &str, summary: &str, labels: &[&str]) {
        self.issues.borrow_mut().insert(key.into(), issue(key, summary, labels));
    }
    fn edit(&self, key: &str, field: &str, v: Value) {
        set_field(self.issues.borrow_mut().get_mut(key).unwrap(), field, &v);
    }
}

fn issue(key: &str, summary: &str, labels: &[&str]) -> Value {
    json!({"key":key,"fields":{"summary":summary,"labels":labels,"status":{"name":"To Do"},
        "issuetype":{"name":"Task"},"created":"2026-01-01","updated":"2026-01-02"}})
}

impl Backend for Fake {
    async fn search_keys(&self, _jql: &str) -> Result<Vec<String>, BackendError> {
        Ok(self.issues.borrow().keys().cloned().collect())
    }
    async fn get_issue(&self, key: &str) -> Result<Value, BackendError> {
        self.inflight.set(self.inflight.get() + 1);
        self.max_inflight.set(self.max_inflight.get().max(self.inflight.get()));
        tokio::task::yield_now().await;
        self.inflight.set(self.inflight.get() - 1);
        if self.fail_get.borrow().iter().any(|k| k == key) {
            return Err(BackendError::Command("boom".into()));
        }
        self.issues.borrow().get(key).cloned().ok_or_else(|| BackendError::Command("missing".into()))
    }
    async fn apply_changes(&self, key: &str, changes: &[FieldChange]) -> Result<(), BackendError> {
        self.updates.borrow_mut().push((key.into(), changes.to_vec()));
        for c in changes {
            self.edit(key, &c.field, c.to.clone());
        }
        Ok(())
    }
    async fn create_issue(&self, new: &NewIssue) -> Result<String, BackendError> {
        self.creates.borrow_mut().push(new.clone());
        let key = format!("T-{}", 100 + self.creates.borrow().len());
        let mut raw = issue(&key, "", &[]);
        for (f, v) in &new.fields {
            set_field(&mut raw, f, v);
        }
        self.issues.borrow_mut().insert(key.clone(), raw);
        Ok(key)
    }
}

struct Env {
    _out: TempDir,
    _st: TempDir,
    store: Store,
    fake: Fake,
}

fn env() -> Env {
    let out = tempfile::tempdir().unwrap();
    let st = tempfile::tempdir().unwrap();
    let store = Store::new(out.path(), st.path());
    Env { _out: out, _st: st, store, fake: Fake::default() }
}

impl Env {
    fn engine(&self) -> Engine<'_, Fake> {
        Engine { backend: &self.fake, store: &self.store, concurrency: 3 }
    }
    fn local(&self, k: &str) -> Value {
        self.store.read_local(k).unwrap().unwrap()
    }
    fn edit_local(&self, k: &str, field: &str, v: Value) {
        let mut raw = self.local(k);
        set_field(&mut raw, field, &v);
        self.store.write_local(k, &raw).unwrap();
    }
}

fn allow(f: &[&str]) -> Vec<String> {
    f.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn pull_should_write_issue_index_and_base_When_first_sync() {
    let e = env();
    e.fake.put("T-1", "one", &["a"]);
    e.fake.put("T-2", "two", &[]);
    let rep = e.engine().pull("m", "project = T", false, false).await.unwrap();
    assert_eq!(rep.count(Outcome::FirstSync), 2);
    assert_eq!(e.local("T-1")["fields"]["summary"], "one");
    assert_eq!(e.store.read_base("T-1").unwrap().unwrap(), e.local("T-1"));
    let idx = std::fs::read_to_string(e.store.index_path()).unwrap();
    assert_eq!(idx.lines().count(), 2);
    assert!(idx.contains("\"key\":\"T-1\"") && idx.contains("\"type\":\"Task\""));
    assert!(e.store.last_pull("m").is_some());
    let again = e.engine().pull("m", "project = T", true, false).await.unwrap();
    assert_eq!(again.count(Outcome::UpToDate), 2);
}

#[tokio::test]
async fn pull_should_not_write_anything_When_dry_run() {
    let e = env();
    e.fake.put("T-1", "one", &[]);
    let rep = e.engine().pull("m", "project = T", false, true).await.unwrap();
    assert_eq!(rep.count(Outcome::FirstSync), 1);
    assert!(e.store.read_local("T-1").unwrap().is_none());
    assert!(e.store.last_pull("m").is_none());
}

#[tokio::test]
async fn pull_should_fast_forward_When_only_remote_changed() {
    let e = env();
    e.fake.put("T-1", "one", &[]);
    e.engine().pull("m", "q", true, false).await.unwrap();
    e.fake.edit("T-1", "summary", json!("one v2"));
    let rep = e.engine().pull("m", "q", true, false).await.unwrap();
    assert_eq!(rep.count(Outcome::FastForward), 1);
    assert_eq!(e.local("T-1")["fields"]["summary"], "one v2");
}

#[tokio::test]
async fn pull_should_skip_When_local_only_edit() {
    let e = env();
    e.fake.put("T-1", "one", &[]);
    e.engine().pull("m", "q", true, false).await.unwrap();
    e.edit_local("T-1", "summary", json!("mine"));
    let rep = e.engine().pull("m", "q", true, false).await.unwrap();
    assert_eq!(rep.count(Outcome::LocalOnly), 1);
    assert_eq!(e.local("T-1")["fields"]["summary"], "mine");
}

#[tokio::test]
async fn pull_should_merge_When_edits_touch_different_fields() {
    let e = env();
    e.fake.put("T-1", "one", &[]);
    e.engine().pull("m", "q", true, false).await.unwrap();
    e.edit_local("T-1", "summary", json!("mine"));
    e.fake.edit("T-1", "labels", json!(["remote"]));
    let rep = e.engine().pull("m", "q", true, false).await.unwrap();
    assert_eq!(rep.count(Outcome::Merged), 1);
    let m = extract(&e.local("T-1"));
    assert_eq!(m["summary"], "mine");
    assert_eq!(m["labels"], json!(["remote"]));
    assert_eq!(extract(&e.store.read_base("T-1").unwrap().unwrap())["summary"], "one");
}

#[tokio::test]
async fn pull_should_write_conflict_json_and_keep_local_When_same_field_diverged() {
    let e = env();
    e.fake.put("T-1", "one", &[]);
    e.engine().pull("m", "q", true, false).await.unwrap();
    e.edit_local("T-1", "summary", json!("mine"));
    e.fake.edit("T-1", "summary", json!("theirs"));
    let rep = e.engine().pull("m", "q", true, false).await.unwrap();
    assert_eq!(rep.count(Outcome::Conflict), 1);
    assert_eq!(e.local("T-1")["fields"]["summary"], "mine");
    let c = Store::read_json(&e.store.conflict_path("T-1").unwrap()).unwrap().unwrap();
    assert_eq!(c["conflicts"]["summary"], json!({"base":"one","local":"mine","remote":"theirs"}));
    assert_eq!(extract(&e.store.read_base("T-1").unwrap().unwrap())["summary"], "one");
}

#[tokio::test]
async fn pull_should_record_error_and_continue_When_one_fetch_fails() {
    let e = env();
    e.fake.put("T-1", "one", &[]);
    e.fake.put("T-2", "two", &[]);
    e.fake.fail_get.borrow_mut().push("T-1".into());
    let rep = e.engine().pull("m", "q", true, false).await.unwrap();
    assert_eq!(rep.errors.len(), 1);
    assert_eq!(rep.count(Outcome::FirstSync), 1);
    assert!(e.store.last_pull("m").is_none(), "failed pull must not advance last-pull");
}

#[tokio::test]
async fn fetch_should_respect_concurrency_bound() {
    let e = env();
    for i in 1..=10 {
        e.fake.put(&format!("T-{i}"), "s", &[]);
    }
    e.engine().pull("m", "q", true, false).await.unwrap();
    let max = e.fake.max_inflight.get();
    assert!(max > 1 && max <= 3, "max in flight = {max}");
}

#[test]
fn incremental_jql_should_append_updated_clause_and_keep_order_by_last() {
    assert_eq!(incremental_jql("project = A", "2026-01-01 10:00"), "(project = A) AND updated >= \"2026-01-01 10:00\"");
    assert_eq!(incremental_jql("project = A ORDER BY created DESC", "S"), "(project = A) AND updated >= \"S\" ORDER BY created DESC");
    assert_eq!(incremental_jql("order by key", "S"), "updated >= \"S\" order by key");
}

async fn seeded_for_push() -> Env {
    let e = env();
    e.fake.put("T-1", "one", &["a"]);
    e.engine().pull("m", "q", true, false).await.unwrap();
    e
}

#[tokio::test]
async fn push_plan_should_filter_non_allowlisted_fields() {
    let e = seeded_for_push().await;
    e.edit_local("T-1", "summary", json!("new"));
    e.edit_local("T-1", "labels", json!(["a", "b"]));
    let plan = e.engine().plan_push(&[], &allow(&["summary"]), None).await.unwrap();
    match &plan.actions[..] {
        [PushAction::Update { changes, skipped, .. }] => {
            assert_eq!(changes.iter().map(|c| c.field.as_str()).collect::<Vec<_>>(), ["summary"]);
            assert_eq!(skipped, &["labels"]);
        }
        other => panic!("unexpected plan: {other:?}"),
    }
    let text = plan.render();
    assert!(text.contains("summary: one  ->  new") && text.contains("labels: SKIPPED"), "{text}");
}

#[tokio::test]
async fn push_dry_run_should_not_call_backend_writes() {
    let e = seeded_for_push().await;
    e.edit_local("T-1", "summary", json!("new"));
    let _plan = e.engine().plan_push(&[], &allow(&["summary"]), None).await.unwrap();
    assert!(e.fake.updates.borrow().is_empty());
    assert!(e.fake.creates.borrow().is_empty());
    assert_eq!(extract(&e.fake.issues.borrow()["T-1"])["summary"], "one");
}

#[tokio::test]
async fn push_apply_should_write_read_back_and_keep_skipped_local_edits() {
    let e = seeded_for_push().await;
    e.edit_local("T-1", "summary", json!("new"));
    e.edit_local("T-1", "labels", json!(["zzz"]));
    let plan = e.engine().plan_push(&[], &allow(&["summary"]), None).await.unwrap();
    let rep = e.engine().apply_push(plan).await;
    assert!(rep.failures.is_empty() && rep.warnings.is_empty(), "{rep:?}");
    assert_eq!(e.fake.updates.borrow().len(), 1);
    assert_eq!(extract(&e.fake.issues.borrow()["T-1"])["summary"], "new");
    assert_eq!(extract(&e.store.read_base("T-1").unwrap().unwrap())["summary"], "new");
    assert_eq!(extract(&e.local("T-1"))["labels"], json!(["zzz"]), "non-allowlisted local edit survives");
    assert_eq!(extract(&e.fake.issues.borrow()["T-1"])["labels"], json!(["a"]), "labels never pushed");
}

#[tokio::test]
async fn push_should_refuse_When_remote_drifted_on_same_field() {
    let e = seeded_for_push().await;
    e.edit_local("T-1", "summary", json!("mine"));
    e.fake.edit("T-1", "summary", json!("theirs"));
    let plan = e.engine().plan_push(&[], &allow(&["summary"]), None).await.unwrap();
    assert!(matches!(&plan.actions[..], [PushAction::Conflict { .. }]));
    assert_eq!(plan.writable(), 0);
    let rep = e.engine().apply_push(plan).await;
    assert_eq!(rep.failures.len(), 1);
    assert!(e.fake.updates.borrow().is_empty());
    assert!(e.store.conflict_path("T-1").unwrap().exists());
    assert_eq!(extract(&e.fake.issues.borrow()["T-1"])["summary"], "theirs");
}

#[tokio::test]
async fn push_should_proceed_When_remote_drifted_on_other_field_only() {
    let e = seeded_for_push().await;
    e.edit_local("T-1", "summary", json!("mine"));
    e.fake.edit("T-1", "labels", json!(["a", "remote"]));
    let plan = e.engine().plan_push(&[], &allow(&["summary", "labels"]), None).await.unwrap();
    let rep = e.engine().apply_push(plan).await;
    assert!(rep.failures.is_empty(), "{rep:?}");
    let (_, ch) = &e.fake.updates.borrow()[0];
    assert_eq!(ch.iter().map(|c| c.field.as_str()).collect::<Vec<_>>(), ["summary"]);
    assert_eq!(extract(&e.fake.issues.borrow()["T-1"])["labels"], json!(["a", "remote"]));
}

#[tokio::test]
async fn push_should_create_new_local_issue_and_rename_file() {
    let e = env();
    let f = e.store.issues_dir().join("new-thing.json");
    Store::write_json(&f, &json!({"fields":{"issuetype":{"name":"Task"},"summary":"fresh","labels":["x"],"status":{"name":"In Progress"}}})).unwrap();
    let plan = e.engine().plan_push(&[], &allow(&["summary", "labels", "status"]), Some("T")).await.unwrap();
    assert!(matches!(&plan.actions[..], [PushAction::Create { .. }]), "{plan:?}");
    let rep = e.engine().apply_push(plan).await;
    assert!(rep.failures.is_empty() && rep.warnings.is_empty(), "{rep:?}");
    assert!(!f.exists());
    assert_eq!(e.local("T-101")["fields"]["summary"], "fresh");
    assert_eq!(extract(&e.local("T-101"))["status"], "In Progress");
    assert_eq!(e.fake.creates.borrow()[0].project, "T");
    assert!(!e.fake.creates.borrow()[0].fields.contains_key("status"), "status applied as follow-up, not at create");
    assert!(e.store.read_base("T-101").unwrap().is_some());
}

#[tokio::test]
async fn push_should_report_error_When_new_issue_has_no_project() {
    let e = env();
    Store::write_json(&e.store.issues_dir().join("n.json"), &json!({"fields":{"issuetype":{"name":"Task"},"summary":"s"}})).unwrap();
    let plan = e.engine().plan_push(&[], &allow(&["summary"]), None).await.unwrap();
    assert!(matches!(&plan.actions[..], [PushAction::Error { .. }]));
    assert_eq!(plan.writable(), 0);
}

#[tokio::test]
async fn status_should_list_local_edits_and_new_files() {
    let e = seeded_for_push().await;
    e.edit_local("T-1", "labels", json!(["q"]));
    Store::write_json(&e.store.issues_dir().join("draft.json"), &json!({})).unwrap();
    let rows = e.engine().status(None).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().find(|r| r.key == "T-1").unwrap().local_changed, ["labels"]);
    assert!(rows.iter().any(|r| r.key.starts_with("(new)")));
}

#[tokio::test]
async fn status_remote_should_classify_remote_changes() {
    let e = seeded_for_push().await;
    e.fake.edit("T-1", "summary", json!("remote edit"));
    let rows = e.engine().status(Some(("m", "q"))).await.unwrap();
    assert_eq!(rows[0].remote, Some(Outcome::FastForward));
}
