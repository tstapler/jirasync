use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::adapters::retry::RetryPolicy;
use crate::app::apply::{ApplyOptions, Status, results_csv};
use crate::app::ops;
use crate::domain::batch::{Allowed, BatchField, BatchInput, parse_batch};
use crate::domain::changelog::ChangeEntry;
use crate::domain::links::LinkSpec;
use crate::domain::priority::PriorityPolicy;
use crate::ports::{Component, RankPos};

#[derive(Default)]
struct Fake {
    issues: RefCell<BTreeMap<String, Value>>,
    updates: RefCell<Vec<(String, Vec<FieldChange>)>>,
    creates: RefCell<Vec<NewIssue>>,
    fail_get: RefCell<Vec<String>>,
    inflight: Cell<usize>,
    max_inflight: Cell<usize>,
    gets: Cell<usize>,
    bulk: Cell<bool>,
    /// First N `apply_changes` calls fail with a transient 503.
    transient_applies: Cell<u32>,
    /// Accept writes but change nothing (simulates a 2xx that did not stick).
    drop_writes: Cell<bool>,
    /// Store created links with the direction flipped.
    reverse_links: Cell<bool>,
    components: RefCell<Vec<String>>,
    ranked: RefCell<Vec<(String, RankPos)>>,
    sprint_adds: RefCell<Vec<(u64, Vec<String>)>>,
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
        self.gets.set(self.gets.get() + 1);
        self.inflight.set(self.inflight.get() + 1);
        self.max_inflight.set(self.max_inflight.get().max(self.inflight.get()));
        tokio::task::yield_now().await;
        self.inflight.set(self.inflight.get() - 1);
        if self.fail_get.borrow().iter().any(|k| k == key) {
            return Err(BackendError::Command("boom".into()));
        }
        self.issues.borrow().get(key).cloned().ok_or_else(|| BackendError::Command("missing".into()))
    }
    async fn bulk_fetch(&self, _jql: &str) -> Result<Option<Vec<Value>>, BackendError> {
        Ok(self.bulk.get().then(|| self.issues.borrow().values().cloned().collect()))
    }
    async fn apply_changes(&self, key: &str, changes: &[FieldChange]) -> Result<(), BackendError> {
        if self.transient_applies.get() > 0 {
            self.transient_applies.set(self.transient_applies.get() - 1);
            return Err(BackendError::Transient("HTTP 503".into()));
        }
        self.updates.borrow_mut().push((key.into(), changes.to_vec()));
        if self.drop_writes.get() {
            return Ok(());
        }
        for c in changes {
            self.edit(key, &c.field, c.to.clone());
        }
        Ok(())
    }
    async fn list_components(&self, _project: &str) -> Result<Vec<Component>, BackendError> {
        Ok(self.components.borrow().iter().map(|n| Component { id: None, name: n.clone(), description: None }).collect())
    }
    async fn create_component(&self, _p: &str, name: &str, _d: Option<&str>) -> Result<Component, BackendError> {
        self.components.borrow_mut().push(name.into());
        Ok(Component { id: None, name: name.into(), description: None })
    }
    async fn create_link(&self, spec: &LinkSpec) -> Result<(), BackendError> {
        let (out, inn) = if self.reverse_links.get() { (&spec.inn, &spec.out) } else { (&spec.out, &spec.inn) };
        let mut issues = self.issues.borrow_mut();
        let on_inn = issues.get_mut(inn.as_str()).ok_or_else(|| BackendError::Command("missing".into()))?;
        let mut links = on_inn["fields"]["issuelinks"].as_array().cloned().unwrap_or_default();
        links.push(json!({"id":"1","type":{"name":spec.link_type},"outwardIssue":{"key":out}}));
        on_inn["fields"]["issuelinks"] = Value::Array(links);
        Ok(())
    }
    async fn delete_link(&self, spec: &LinkSpec) -> Result<(), BackendError> {
        let mut issues = self.issues.borrow_mut();
        if let Some(i) = issues.get_mut(spec.inn.as_str()) {
            i["fields"]["issuelinks"] = json!([]);
        }
        Ok(())
    }
    async fn rank(&self, key: &str, pos: &RankPos) -> Result<(), BackendError> {
        self.ranked.borrow_mut().push((key.into(), pos.clone()));
        Ok(())
    }
    async fn add_to_sprint(&self, sprint: u64, keys: &[String]) -> Result<(), BackendError> {
        self.sprint_adds.borrow_mut().push((sprint, keys.to_vec()));
        if !self.drop_writes.get() {
            for k in keys {
                self.issues.borrow_mut().get_mut(k.as_str()).unwrap()["fields"]["customfield_10020"] = json!([{"id": sprint, "name": "S", "state": "active", "boardId": 1}]);
            }
        }
        Ok(())
    }
    async fn changelog(&self, _key: &str) -> Result<Vec<ChangeEntry>, BackendError> {
        Ok(vec![
            ChangeEntry { author: "Alice".into(), account_type: "atlassian".into(), created: "2026-01-01".into(), fields: vec!["labels".into()] },
            ChangeEntry { author: "svc".into(), account_type: "app".into(), created: "2026-01-02".into(), fields: vec!["priority".into()] },
        ])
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

// ---------------------------------------------------------------- bulk pull, push priority

#[tokio::test]
async fn pull_should_use_bulk_search_without_per_issue_fetches_When_backend_supports_it() {
    let e = env();
    e.fake.put("T-1", "one", &[]);
    e.fake.put("T-2", "two", &[]);
    e.fake.bulk.set(true);
    let rep = e.engine().pull("m", "project = T", true, false).await.unwrap();
    assert_eq!(rep.count(Outcome::FirstSync), 2);
    assert_eq!(e.fake.gets.get(), 0);
    assert_eq!(e.local("T-2")["fields"]["summary"], "two");
}

#[tokio::test]
async fn pull_should_index_components_priority_and_parent_When_present() {
    let e = env();
    e.fake.put("T-1", "one", &[]);
    e.fake.edit("T-1", "components", json!(["api"]));
    e.fake.edit("T-1", "priority", json!("P3 - Medium"));
    e.fake.edit("T-1", "parent", json!("T-9"));
    e.engine().pull("m", "q", true, false).await.unwrap();
    let idx = std::fs::read_to_string(e.store.index_path()).unwrap();
    assert!(idx.contains("\"components\":[\"api\"]") && idx.contains("\"priority\":\"P3 - Medium\"") && idx.contains("\"parent\":\"T-9\""), "{idx}");
}

fn policy() -> PriorityPolicy {
    PriorityPolicy::new([("Medium".to_string(), "P3 - Medium".to_string())].into(), &[])
}

#[tokio::test]
async fn push_plan_should_normalize_priority_and_refuse_unknown_values() {
    let e = env();
    e.fake.put("T-1", "one", &[]);
    e.fake.put("T-2", "two", &[]);
    e.engine().pull("m", "q", true, false).await.unwrap();
    e.edit_local("T-1", "priority", json!("Medium"));
    e.edit_local("T-2", "priority", json!("Urgent"));
    let mut plan = e.engine().plan_push(&[], &allow(&["priority"]), None).await.unwrap();
    plan.normalize_priority(&policy());
    let text = plan.render();
    assert!(text.contains("<none>  ->  P3 - Medium"), "{text}");
    assert!(text.contains("x T-2: unknown priority 'Urgent'"), "{text}");
    assert_eq!(plan.writable(), 1);
    let rep = e.engine().apply_push(plan).await;
    assert_eq!(rep.applied.len(), 1);
    assert_eq!(e.fake.issues.borrow()["T-1"]["fields"]["priority"]["name"], "P3 - Medium");
    assert_eq!(e.fake.issues.borrow()["T-2"]["fields"].get("priority"), None);
}

#[tokio::test]
async fn push_should_write_components_When_allowlisted_and_skip_otherwise() {
    let e = env();
    e.fake.put("T-1", "one", &[]);
    e.engine().pull("m", "q", true, false).await.unwrap();
    e.edit_local("T-1", "components", json!(["api"]));
    let plan = e.engine().plan_push(&[], &allow(&["summary"]), None).await.unwrap();
    assert!(plan.render().contains("components: SKIPPED"));
    let plan = e.engine().plan_push(&[], &allow(&["components"]), None).await.unwrap();
    e.engine().apply_push(plan).await;
    assert_eq!(e.fake.issues.borrow()["T-1"]["fields"]["components"], json!([{"name":"api"}]));
}

// ---------------------------------------------------------------- apply

fn fast() -> RetryPolicy {
    RetryPolicy { max_attempts: 3, base: std::time::Duration::from_millis(1), max_delay: std::time::Duration::from_millis(2) }
}

fn opts(dry_run: bool) -> ApplyOptions {
    ApplyOptions { include_done: false, replace: false, dry_run, retry: fast() }
}

fn allowed() -> Allowed {
    Allowed { components: vec!["api".into(), "web".into()], labels: vec!["x".into(), "y".into()], priority: policy() }
}

fn batch(field: BatchField, rows: &[(&str, &str)]) -> BatchInput {
    BatchInput { field, rows: rows.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }
}

#[tokio::test]
async fn apply_should_set_component_and_verify_by_read_back() {
    let e = env();
    e.fake.put("PROJ-1", "one", &[]);
    let r = e.engine().apply_batch(&batch(BatchField::Component, &[("PROJ-1", "api")]), &allowed(), &opts(false)).await;
    assert_eq!(r[0].status, Status::Ok, "{:?}", r[0]);
    assert_eq!(e.fake.issues.borrow()["PROJ-1"]["fields"]["components"], json!([{"name":"api"}]));
    let csv = results_csv(&r);
    assert!(csv.starts_with("key,field,value,status,detail\nPROJ-1,component,api,OK,"), "{csv}");
}

#[tokio::test]
async fn apply_should_write_nothing_When_dry_run() {
    let e = env();
    e.fake.put("PROJ-1", "one", &[]);
    let r = e.engine().apply_batch(&batch(BatchField::Component, &[("PROJ-1", "api")]), &allowed(), &opts(true)).await;
    assert_eq!(r[0].status, Status::Dry);
    assert_eq!(r[0].detail, "components: []  ->  [\"api\"]");
    assert!(e.fake.updates.borrow().is_empty());
}

#[tokio::test]
async fn apply_should_refuse_overwriting_component_unless_replace() {
    let e = env();
    e.fake.put("PROJ-1", "one", &[]);
    e.fake.edit("PROJ-1", "components", json!(["web"]));
    let input = batch(BatchField::Component, &[("PROJ-1", "api")]);
    let r = e.engine().apply_batch(&input, &allowed(), &opts(false)).await;
    assert_eq!(r[0].status, Status::Skip);
    assert!(r[0].detail.contains("--replace"));
    assert!(e.fake.updates.borrow().is_empty());
    let r = e.engine().apply_batch(&input, &allowed(), &ApplyOptions { replace: true, ..opts(false) }).await;
    assert_eq!(r[0].status, Status::Ok);
    assert_eq!(e.fake.issues.borrow()["PROJ-1"]["fields"]["components"], json!([{"name":"api"}]));
}

#[tokio::test]
async fn apply_should_skip_done_issues_unless_include_done() {
    let e = env();
    e.fake.put("PROJ-1", "one", &[]);
    e.fake.issues.borrow_mut().get_mut("PROJ-1").unwrap()["fields"]["status"] = json!({"name":"Closed","statusCategory":{"key":"done"}});
    let input = batch(BatchField::Priority, &[("PROJ-1", "Medium")]);
    assert_eq!(e.engine().apply_batch(&input, &allowed(), &opts(false)).await[0].status, Status::Skip);
    let r = e.engine().apply_batch(&input, &allowed(), &ApplyOptions { include_done: true, ..opts(false) }).await;
    assert_eq!(r[0].status, Status::Ok);
    assert_eq!(e.fake.issues.borrow()["PROJ-1"]["fields"]["priority"]["name"], "P3 - Medium");
}

#[tokio::test]
async fn apply_should_fail_rows_that_break_validation_without_touching_the_backend() {
    let e = env();
    e.fake.put("PROJ-1", "one", &[]);
    let input = batch(BatchField::Component, &[("../x-1", "api"), ("PROJ-1", "not-allowed"), ("PROJ-1", "api")]);
    let r = e.engine().apply_batch(&input, &allowed(), &opts(false)).await;
    assert_eq!([r[0].status, r[1].status, r[2].status], [Status::Fail, Status::Fail, Status::Ok]);
    assert!(r[1].detail.contains("allowlist"));
    assert_eq!(e.fake.updates.borrow().len(), 1);
}

#[tokio::test]
async fn apply_should_report_fail_When_read_back_shows_no_change() {
    let e = env();
    e.fake.put("PROJ-1", "one", &[]);
    e.fake.drop_writes.set(true);
    let r = e.engine().apply_batch(&batch(BatchField::Priority, &[("PROJ-1", "Medium")]), &allowed(), &opts(false)).await;
    assert_eq!(r[0].status, Status::Fail);
    assert!(r[0].detail.contains("did not change"), "{}", r[0].detail);
}

#[tokio::test]
async fn apply_should_retry_transient_errors_then_succeed() {
    let e = env();
    e.fake.put("PROJ-1", "one", &[]);
    e.fake.transient_applies.set(2);
    let r = e.engine().apply_batch(&batch(BatchField::Priority, &[("PROJ-1", "P3 - Medium")]), &allowed(), &opts(false)).await;
    assert_eq!(r[0].status, Status::Ok, "{:?}", r[0]);
    e.fake.put("PROJ-2", "two", &[]);
    e.fake.transient_applies.set(10);
    let r = e.engine().apply_batch(&batch(BatchField::Priority, &[("PROJ-2", "P3 - Medium")]), &allowed(), &opts(false)).await;
    assert_eq!(r[0].status, Status::Fail);
}

#[tokio::test]
async fn apply_should_add_labels_as_a_union_and_noop_when_present() {
    let e = env();
    e.fake.put("PROJ-1", "one", &["x"]);
    let r = e.engine().apply_batch(&batch(BatchField::LabelsAdd, &[("PROJ-1", "x;y")]), &allowed(), &opts(false)).await;
    assert_eq!(r[0].status, Status::Ok);
    assert_eq!(e.fake.issues.borrow()["PROJ-1"]["fields"]["labels"], json!(["x", "y"]));
    let r = e.engine().apply_batch(&batch(BatchField::LabelsAdd, &[("PROJ-1", "y")]), &allowed(), &opts(false)).await;
    assert_eq!(r[0].status, Status::Noop);
}

#[tokio::test]
async fn apply_should_set_parent_from_parsed_csv() {
    let e = env();
    e.fake.put("PROJ-1", "one", &[]);
    let input = parse_batch("key,parent\nPROJ-1,PROJ-9\n").unwrap();
    let r = e.engine().apply_batch(&input, &allowed(), &opts(false)).await;
    assert_eq!(r[0].status, Status::Ok);
    assert_eq!(e.fake.issues.borrow()["PROJ-1"]["fields"]["parent"]["key"], "PROJ-9");
}

// ---------------------------------------------------------------- ops

fn spec() -> LinkSpec {
    LinkSpec { link_type: "Blocks".into(), out: "PROJ-1".into(), inn: "PROJ-2".into() }
}

#[tokio::test]
async fn link_create_should_verify_direction_by_read_back() {
    let e = env();
    e.fake.put("PROJ-1", "a", &[]);
    e.fake.put("PROJ-2", "b", &[]);
    let dry = ops::link_create(&e.fake, &spec(), false).await.unwrap();
    assert!(dry[0].starts_with("[dry-run]") && e.fake.issues.borrow()["PROJ-2"]["fields"].get("issuelinks").is_none());
    let ok = ops::link_create(&e.fake, &spec(), true).await.unwrap();
    assert!(ok[0].contains("verified"));
    assert_eq!(extract(&e.fake.issues.borrow()["PROJ-2"])["links"], json!(["Blocks:out:PROJ-1"]));
}

#[tokio::test]
async fn link_create_should_fail_When_backend_stores_the_direction_reversed() {
    let e = env();
    e.fake.put("PROJ-1", "a", &[]);
    e.fake.put("PROJ-2", "b", &[]);
    e.fake.reverse_links.set(true);
    let err = ops::link_create(&e.fake, &spec(), true).await.unwrap_err().to_string();
    assert!(err.contains("direction reversed"), "{err}");
}

#[tokio::test]
async fn link_delete_should_verify_the_link_is_gone() {
    let e = env();
    e.fake.put("PROJ-1", "a", &[]);
    e.fake.put("PROJ-2", "b", &[]);
    ops::link_create(&e.fake, &spec(), true).await.unwrap();
    assert!(ops::link_delete(&e.fake, &spec(), true).await.unwrap()[0].contains("verified gone"));
    assert!(ops::link_delete(&e.fake, &LinkSpec { out: "bad".into(), ..spec() }, true).await.is_err());
}

#[tokio::test]
async fn components_create_should_be_idempotent_and_dry_run_by_default() {
    let e = env();
    assert!(ops::components_create(&e.fake, "PROJ", "api", None, false).await.unwrap()[0].starts_with("[dry-run]"));
    assert!(e.fake.components.borrow().is_empty());
    assert!(ops::components_create(&e.fake, "PROJ", "api", None, true).await.unwrap()[0].contains("verified"));
    assert!(ops::components_create(&e.fake, "PROJ", "api", None, true).await.unwrap()[0].contains("already exists"));
    assert_eq!(e.fake.components.borrow().len(), 1);
    assert_eq!(e.fake.list_components("PROJ").await.unwrap(), vec![Component { id: None, name: "api".into(), description: None }]);
}

#[tokio::test]
async fn rank_and_sprint_should_dry_run_validate_and_verify() {
    let e = env();
    e.fake.put("PROJ-1", "a", &[]);
    e.fake.put("PROJ-2", "b", &[]);
    let pos = RankPos::Before("PROJ-2".into());
    assert!(ops::rank(&e.fake, "PROJ-1", &pos, false).await.unwrap()[0].starts_with("[dry-run]"));
    assert!(e.fake.ranked.borrow().is_empty());
    assert!(ops::rank(&e.fake, "nope", &pos, true).await.is_err());
    assert!(ops::rank(&e.fake, "PROJ-1", &pos, true).await.unwrap()[0].contains("not verified"));
    assert_eq!(e.fake.ranked.borrow().len(), 1);

    let keys = vec!["PROJ-1".to_string(), "PROJ-2".to_string()];
    assert!(ops::sprint_add(&e.fake, 5, &keys, false).await.unwrap()[0].starts_with("[dry-run]"));
    assert!(e.fake.sprint_adds.borrow().is_empty());
    assert!(ops::sprint_add(&e.fake, 5, &keys, true).await.unwrap()[0].contains("verified"));
    e.fake.drop_writes.set(true);
    e.fake.put("PROJ-3", "c", &[]);
    assert!(ops::sprint_add(&e.fake, 6, &["PROJ-3".to_string()], true).await.unwrap_err().to_string().contains("PROJ-3"));
}

#[tokio::test]
async fn attribution_should_return_newest_changes_first_and_flag_service_accounts() {
    let e = env();
    let rows = ops::attribution(&e.fake, &["PROJ-1".to_string()], 1).await.unwrap();
    assert_eq!(rows[0].1.len(), 1);
    assert_eq!(rows[0].1[0].author, "svc");
    assert!(crate::domain::changelog::is_service_account(&rows[0].1[0]));
    assert!(ops::attribution(&e.fake, &["bad".to_string()], 1).await.is_err());
}
