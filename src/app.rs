//! Application use-cases: pull, status, push. Generic over the `Backend` port.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};
use serde_json::{Value, json};

use crate::adapters::store::Store;
use crate::domain::priority::PriorityPolicy;
use crate::domain::error::{BackendError, SyncError};
use crate::domain::fields::{EDITABLE, FieldMap, extract, is_valid_key, render_value, set_field};
use crate::domain::index::row_from_raw;
use crate::domain::merge::{FieldConflict, Outcome, classify, merge_fields};
use crate::ports::{Backend, FieldChange, NewIssue};

pub mod apply;
pub mod ops;

pub struct Engine<'a, B: Backend> {
    pub backend: &'a B,
    pub store: &'a Store,
    pub concurrency: usize,
}

/// Append `updated >= "<since>"` to a JQL, keeping any trailing ORDER BY last.
pub fn incremental_jql(jql: &str, since: &str) -> String {
    let lower = jql.to_lowercase();
    let (cond, order) = match lower.rfind(" order by ") {
        Some(i) => (jql[..i].trim(), &jql[i..]),
        None if lower.trim_start().starts_with("order by ") => ("", jql.trim()),
        None => (jql.trim(), ""),
    };
    let since_clause = format!("updated >= \"{since}\"");
    let order = if order.is_empty() { String::new() } else { format!(" {}", order.trim()) };
    if cond.is_empty() { format!("{since_clause}{order}") } else { format!("({cond}) AND {since_clause}{order}") }
}

/// `YYYY-MM-DD HH:MM` in local time, with a 5 minute safety margin for clock skew and
/// JQL's minute resolution.
pub fn since_string(last: DateTime<Utc>) -> String {
    (last - chrono::Duration::minutes(5)).with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()
}

#[derive(Debug)]
pub struct PullItem {
    pub key: String,
    pub outcome: Outcome,
    pub conflicts: Vec<FieldConflict>,
    pub remote: Value,
    /// Remote snapshot with local-wins fields overlaid (only for `Merged`).
    pub merged_raw: Option<Value>,
}

#[derive(Debug, Default)]
pub struct PullReport {
    pub items: Vec<PullItem>,
    pub errors: Vec<(String, String)>,
    pub dry_run: bool,
}

impl PullReport {
    pub fn count(&self, o: Outcome) -> usize {
        self.items.iter().filter(|i| i.outcome == o).count()
    }
    pub fn summary(&self) -> String {
        let mut s = format!("{}{} issues", if self.dry_run { "[dry-run] " } else { "" }, self.items.len());
        for o in [Outcome::FirstSync, Outcome::FastForward, Outcome::Merged, Outcome::LocalOnly, Outcome::Conflict, Outcome::UpToDate] {
            s.push_str(&format!(", {} {}", self.count(o), o.label()));
        }
        s.push_str(&format!(", {} errors", self.errors.len()));
        s
    }
}

pub fn plan_issue(store: &Store, key: &str, remote: Value) -> Result<PullItem, SyncError> {
    let base = store.read_base(key)?;
    let local = store.read_local(key)?;
    let c = classify(base.as_ref(), local.as_ref(), &remote);
    let (conflicts, merged_raw) = match (&c.merge, c.outcome) {
        (Some(m), Outcome::Merged) => {
            let remote_f = extract(&remote);
            let mut raw = remote.clone();
            for (k, v) in &m.merged {
                if remote_f.get(k) != Some(v) {
                    set_field(&mut raw, k, v);
                }
            }
            (vec![], Some(raw))
        }
        (Some(m), _) => (m.conflicts.clone(), None),
        _ => (vec![], None),
    };
    Ok(PullItem { key: key.to_string(), outcome: c.outcome, conflicts, remote, merged_raw })
}

pub fn conflict_json(item: &PullItem) -> Value {
    let fields: serde_json::Map<String, Value> =
        item.conflicts.iter().map(|c| (c.field.clone(), json!({ "base": c.base, "local": c.local, "remote": c.remote }))).collect();
    json!({ "key": item.key, "note": "Resolve by editing the local issue file, then run `jirasync pull` again.", "conflicts": fields })
}

impl<B: Backend> Engine<'_, B> {
    async fn fetch_many(&self, keys: Vec<String>) -> Vec<(String, Result<Value, BackendError>)> {
        stream::iter(keys)
            .map(|k| async move {
                let r = self.backend.get_issue(&k).await;
                (k, r)
            })
            .buffer_unordered(self.concurrency.max(1))
            .collect()
            .await
    }

    fn plan_many(&self, fetched: Vec<(String, Result<Value, BackendError>)>) -> PullReport {
        let mut rep = PullReport::default();
        for (k, r) in fetched {
            match r.map_err(SyncError::from).and_then(|raw| if is_valid_key(&k) { plan_issue(self.store, &k, raw) } else { Err(SyncError::InvalidKey(k.clone())) }) {
                Ok(item) => rep.items.push(item),
                Err(e) => rep.errors.push((k, e.to_string())),
            }
        }
        rep.items.sort_by(|a, b| a.key.cmp(&b.key));
        rep.errors.sort();
        rep
    }

    /// Effective JQL for a mapping: incremental when a last-pull time is known.
    pub fn effective_jql(&self, state_name: &str, jql: &str, full: bool) -> String {
        match (full, self.store.last_pull(state_name)) {
            (false, Some(t)) => incremental_jql(jql, &since_string(t)),
            _ => jql.to_string(),
        }
    }

    /// Fetch everything `jql` matches and classify it, writing nothing.
    pub async fn plan_pull(&self, jql: &str) -> Result<PullReport, SyncError> {
        if let Some(issues) = self.backend.bulk_fetch(jql).await? {
            let fetched = issues.into_iter().map(|raw| (raw["key"].as_str().unwrap_or_default().to_string(), Ok(raw))).collect();
            return Ok(self.plan_many(fetched));
        }
        let keys = self.backend.search_keys(jql).await?;
        Ok(self.plan_many(self.fetch_many(keys).await))
    }

    pub fn apply_pull(&self, rep: &PullReport) -> Result<(), SyncError> {
        for it in &rep.items {
            match it.outcome {
                Outcome::UpToDate | Outcome::LocalOnly => {}
                Outcome::FirstSync | Outcome::FastForward => {
                    self.store.write_local(&it.key, &it.remote)?;
                    self.store.write_base(&it.key, &it.remote)?;
                    self.store.remove_conflict(&it.key)?;
                }
                Outcome::Merged => {
                    self.store.write_local(&it.key, it.merged_raw.as_ref().unwrap_or(&it.remote))?;
                    self.store.write_base(&it.key, &it.remote)?;
                    self.store.remove_conflict(&it.key)?;
                }
                Outcome::Conflict => self.store.write_conflict(&it.key, &conflict_json(it))?,
            }
        }
        self.rebuild_index()
    }

    pub fn rebuild_index(&self) -> Result<(), SyncError> {
        let mut rows = vec![];
        for k in self.store.local_keys()? {
            if let Some(raw) = self.store.read_local(&k)? {
                rows.extend(row_from_raw(&raw));
            }
        }
        self.store.write_index(&rows)
    }

    /// Pull one mapping. `state_name` keys the last-pull timestamp.
    pub async fn pull(&self, state_name: &str, jql: &str, full: bool, dry_run: bool) -> Result<PullReport, SyncError> {
        let started = Utc::now();
        let eff = self.effective_jql(state_name, jql, full);
        let mut rep = self.plan_pull(&eff).await?;
        rep.dry_run = dry_run;
        if !dry_run {
            self.apply_pull(&rep)?;
            if rep.errors.is_empty() {
                self.store.set_last_pull(state_name, started)?;
            }
        }
        Ok(rep)
    }

    /// Local-vs-base differences, optionally enriched with remote classification for
    /// issues updated since the last pull (plus locally edited ones).
    pub async fn status(&self, remote: Option<(&str, &str)>) -> Result<Vec<StatusRow>, SyncError> {
        let mut rows: Vec<StatusRow> = vec![];
        let mut keys: Vec<String> = vec![];
        for k in self.store.local_keys()? {
            let local = self.store.read_local(&k)?;
            let base = self.store.read_base(&k)?;
            let changed = match (&local, &base) {
                (Some(l), Some(b)) => changed_fields(&extract(b), &extract(l)),
                _ => vec![],
            };
            if !changed.is_empty() {
                keys.push(k.clone());
            }
            rows.push(StatusRow { key: k, untracked: base.is_none(), local_changed: changed, remote: None });
        }
        for f in self.store.new_files()? {
            rows.push(StatusRow { key: format!("(new) {}", f.file_name().unwrap_or_default().to_string_lossy()), untracked: true, local_changed: vec!["create".into()], remote: None });
        }
        if let Some((state_name, jql)) = remote {
            let eff = self.effective_jql(state_name, jql, false);
            let mut all = self.backend.search_keys(&eff).await?;
            all.extend(keys);
            all.sort();
            all.dedup();
            let rep = self.plan_many(self.fetch_many(all).await);
            for it in rep.items {
                if let Some(r) = rows.iter_mut().find(|r| r.key == it.key) {
                    r.remote = Some(it.outcome);
                } else {
                    rows.push(StatusRow { key: it.key, untracked: false, local_changed: vec![], remote: Some(it.outcome) });
                }
            }
            for (k, e) in rep.errors {
                eprintln!("warning: {k}: {e}");
            }
        }
        rows.retain(|r| r.untracked || !r.local_changed.is_empty() || r.remote.is_some_and(|o| o != Outcome::UpToDate));
        rows.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(rows)
    }
}

#[derive(Debug, PartialEq)]
pub struct StatusRow {
    pub key: String,
    pub untracked: bool,
    pub local_changed: Vec<String>,
    pub remote: Option<Outcome>,
}

fn changed_fields(base: &FieldMap, local: &FieldMap) -> Vec<String> {
    EDITABLE.iter().filter(|f| base.get(**f) != local.get(**f)).map(|f| f.to_string()).collect()
}

// ---------------------------------------------------------------- push

#[derive(Debug)]
pub enum PushAction {
    Update { key: String, changes: Vec<FieldChange>, skipped: Vec<String> },
    Create { file: PathBuf, new: NewIssue, follow_up: Vec<String>, skipped: Vec<String> },
    Conflict { key: String, conflicts: Vec<FieldConflict> },
    Error { subject: String, message: String },
}

#[derive(Debug, Default)]
pub struct PushPlan {
    pub actions: Vec<PushAction>,
}

impl PushPlan {
    pub fn writable(&self) -> usize {
        self.actions.iter().filter(|a| matches!(a, PushAction::Update { .. } | PushAction::Create { .. })).count()
    }
    /// Rewrite priority values through `policy`; unknown values turn the action into an error
    /// so nothing is written for that issue. Changes that normalize to the remote value drop out.
    pub fn normalize_priority(&mut self, policy: &PriorityPolicy) {
        for a in &mut self.actions {
            let mut refusal = None;
            match a {
                PushAction::Update { changes, .. } => {
                    for c in changes.iter_mut().filter(|c| c.field == "priority") {
                        if let Some(p) = c.to.as_str() {
                            match policy.normalize(p) {
                                Ok(n) => c.to = json!(n),
                                Err(e) => refusal = Some(e),
                            }
                        }
                    }
                    changes.retain(|c| c.field != "priority" || c.from != c.to);
                }
                PushAction::Create { new, .. } => {
                    if let Some(p) = new.fields.get("priority").and_then(Value::as_str).map(String::from) {
                        match policy.normalize(&p) {
                            Ok(n) => {
                                new.fields.insert("priority".into(), json!(n));
                            }
                            Err(e) => refusal = Some(e),
                        }
                    }
                }
                _ => {}
            }
            if let Some(message) = refusal {
                let subject = match a {
                    PushAction::Update { key, .. } => key.clone(),
                    PushAction::Create { file, .. } => file.display().to_string(),
                    _ => continue,
                };
                *a = PushAction::Error { subject, message };
            }
        }
    }

    pub fn render(&self) -> String {
        if self.actions.is_empty() {
            return "Nothing to push.\n".into();
        }
        let mut s = String::new();
        for a in &self.actions {
            match a {
                PushAction::Update { key, changes, skipped } => {
                    s.push_str(&format!("~ {key}\n"));
                    for c in changes {
                        s.push_str(&format!("    {}: {}  ->  {}\n", c.field, render_value(&c.field, &c.from), render_value(&c.field, &c.to)));
                    }
                    for f in skipped {
                        s.push_str(&format!("    {f}: SKIPPED (not in write_allowlist)\n"));
                    }
                }
                PushAction::Create { file, new, follow_up, skipped } => {
                    s.push_str(&format!("+ create in {} ({}) from {}\n", new.project, new.issue_type, file.display()));
                    for (k, v) in &new.fields {
                        s.push_str(&format!("    {k}: {}\n", render_value(k, v)));
                    }
                    for f in follow_up {
                        s.push_str(&format!("    {f}: applied after create\n"));
                    }
                    for f in skipped {
                        s.push_str(&format!("    {f}: SKIPPED (not in write_allowlist)\n"));
                    }
                }
                PushAction::Conflict { key, conflicts } => {
                    s.push_str(&format!("! {key}: REFUSED, remote changed since last sync\n"));
                    for c in conflicts {
                        s.push_str(&format!("    {}: base={} local={} remote={}\n", c.field, render_value(&c.field, &c.base), render_value(&c.field, &c.local), render_value(&c.field, &c.remote)));
                    }
                }
                PushAction::Error { subject, message } => s.push_str(&format!("x {subject}: {message}\n")),
            }
        }
        s
    }
}

fn is_blank(v: &Value) -> bool {
    v.is_null() || v.as_str().is_some_and(str::is_empty) || v.as_array().is_some_and(Vec::is_empty)
}

impl<B: Backend> Engine<'_, B> {
    /// Build the push plan. Reads remote state; writes nothing.
    pub async fn plan_push(&self, only: &[String], allowlist: &[String], default_project: Option<&str>) -> Result<PushPlan, SyncError> {
        let allowed = |f: &str| allowlist.iter().any(|a| a == f);
        let mut plan = PushPlan::default();

        let mut candidates = vec![];
        for k in self.store.local_keys()? {
            if !only.is_empty() && !only.contains(&k) {
                continue;
            }
            if let (Some(l), Some(b)) = (self.store.read_local(&k)?, self.store.read_base(&k)?)
                && extract(&l) != extract(&b) {
                    candidates.push(k);
                }
        }
        let mut fetched = self.fetch_many(candidates).await;
        fetched.sort_by(|a, b| a.0.cmp(&b.0));
        for (key, remote) in fetched {
            let remote = match remote {
                Ok(r) => r,
                Err(e) => {
                    plan.actions.push(PushAction::Error { subject: key, message: e.to_string() });
                    continue;
                }
            };
            let base_f = extract(&self.store.read_base(&key)?.unwrap_or(Value::Null));
            let local_f = extract(&self.store.read_local(&key)?.unwrap_or(Value::Null));
            let remote_f = extract(&remote);
            let merge = merge_fields(&base_f, &local_f, &remote_f);
            let conflicts: Vec<_> = merge.conflicts.into_iter().filter(|c| allowed(&c.field)).collect();
            if !conflicts.is_empty() {
                plan.actions.push(PushAction::Conflict { key, conflicts });
                continue;
            }
            let (mut changes, mut skipped) = (vec![], vec![]);
            for f in EDITABLE {
                let (b, l, r) = (&base_f[f], &local_f[f], &remote_f[f]);
                if l == b || l == r {
                    continue;
                }
                if allowed(f) {
                    changes.push(FieldChange { field: f.into(), from: r.clone(), to: l.clone() });
                } else {
                    skipped.push(f.to_string());
                }
            }
            if !changes.is_empty() || !skipped.is_empty() {
                plan.actions.push(PushAction::Update { key, changes, skipped });
            }
        }

        for file in self.store.new_files()? {
            if !only.is_empty() {
                continue;
            }
            plan.actions.push(self.plan_create(file, allowlist, default_project)?);
        }
        Ok(plan)
    }

    fn plan_create(&self, file: PathBuf, allowlist: &[String], default_project: Option<&str>) -> Result<PushAction, SyncError> {
        let err = |m: &str| Ok(PushAction::Error { subject: file.display().to_string(), message: m.to_string() });
        let raw = match Store::read_json(&file) {
            Ok(Some(r)) => r,
            Ok(None) => return err("file vanished"),
            Err(e) => return err(&e.to_string()),
        };
        let project = raw["fields"]["project"]["key"].as_str().or(default_project).map(String::from);
        let Some(project) = project else { return err("no fields.project.key and no default_project in config") };
        let Some(issue_type) = raw["fields"]["issuetype"]["name"].as_str().map(String::from) else { return err("missing fields.issuetype.name") };
        let all = extract(&raw);
        if !allowlist.iter().any(|a| a == "summary") || is_blank(&all["summary"]) {
            return err("create needs a non-empty summary and 'summary' in write_allowlist");
        }
        let (mut fields, mut follow_up, mut skipped) = (FieldMap::new(), vec![], vec![]);
        for f in EDITABLE {
            if is_blank(&all[f]) {
                continue;
            }
            if !allowlist.iter().any(|a| a == f) {
                skipped.push(f.to_string());
            } else if f == "status" || f == "links" {
                follow_up.push(f.to_string());
                fields.insert(f.into(), all[f].clone());
            } else {
                fields.insert(f.into(), all[f].clone());
            }
        }
        Ok(PushAction::Create { file, new: NewIssue { project, issue_type, fields }, follow_up, skipped })
    }
}

#[derive(Debug, Default)]
pub struct PushReport {
    pub applied: Vec<String>,
    pub warnings: Vec<String>,
    pub failures: Vec<String>,
}

impl<B: Backend> Engine<'_, B> {
    /// Execute a plan. Every write is read back and compared; mismatches are warnings.
    pub async fn apply_push(&self, plan: PushPlan) -> PushReport {
        let mut rep = PushReport::default();
        for a in plan.actions {
            match a {
                PushAction::Conflict { key, conflicts } => {
                    let item = PullItem { key: key.clone(), outcome: Outcome::Conflict, conflicts, remote: Value::Null, merged_raw: None };
                    if let Err(e) = self.store.write_conflict(&key, &conflict_json(&item)) {
                        rep.failures.push(format!("{key}: cannot write conflict file: {e}"));
                    }
                    rep.failures.push(format!("{key}: refused (conflict; see issues/{key}.conflict.json)"));
                }
                PushAction::Error { subject, message } => rep.failures.push(format!("{subject}: {message}")),
                PushAction::Update { key, changes, skipped } => match self.push_update(&key, &changes, &skipped, &mut rep).await {
                    Ok(()) => rep.applied.push(format!("{key}: updated {}", changes.iter().map(|c| c.field.as_str()).collect::<Vec<_>>().join(", "))),
                    Err(e) => rep.failures.push(format!("{key}: {e}")),
                },
                PushAction::Create { file, new, follow_up, .. } => match self.push_create(&file, &new, &follow_up, &mut rep).await {
                    Ok(key) => rep.applied.push(format!("{key}: created from {}", file.display())),
                    Err(e) => rep.failures.push(format!("{}: {e}", file.display())),
                },
            }
        }
        if let Err(e) = self.rebuild_index() {
            rep.warnings.push(format!("index rebuild failed: {e}"));
        }
        rep
    }

    async fn push_update(&self, key: &str, changes: &[FieldChange], skipped: &[String], rep: &mut PushReport) -> Result<(), SyncError> {
        let local_f = extract(&self.store.read_local(key)?.unwrap_or(Value::Null));
        if !changes.is_empty() {
            self.backend.apply_changes(key, changes).await?;
        }
        let mut fresh = self.backend.get_issue(key).await?;
        let fresh_f = extract(&fresh);
        for c in changes {
            if fresh_f[&c.field] != c.to {
                rep.warnings.push(format!("{key}: {} not reflected after write (remote={})", c.field, render_value(&c.field, &fresh_f[&c.field])));
            }
        }
        self.store.write_base(key, &fresh)?;
        for f in skipped {
            set_field(&mut fresh, f, &local_f[f.as_str()]);
        }
        self.store.write_local(key, &fresh)?;
        self.store.remove_conflict(key)
    }

    async fn push_create(&self, file: &std::path::Path, new: &NewIssue, follow_up: &[String], rep: &mut PushReport) -> Result<String, SyncError> {
        let mut first = new.clone();
        for f in follow_up {
            first.fields.remove(f);
        }
        let key = self.backend.create_issue(&first).await?;
        let wrap = |e: SyncError| SyncError::Config(format!("created {key} but follow-up failed: {e}"));
        let mut remote = self.backend.get_issue(&key).await.map_err(|e| wrap(e.into()))?;
        let rf = extract(&remote);
        let mut extra = vec![];
        for f in follow_up {
            let want = &new.fields[f];
            if &rf[f] != want {
                extra.push(FieldChange { field: f.clone(), from: rf[f].clone(), to: want.clone() });
            }
        }
        if !extra.is_empty() {
            self.backend.apply_changes(&key, &extra).await.map_err(|e| wrap(e.into()))?;
            remote = self.backend.get_issue(&key).await.map_err(|e| wrap(e.into()))?;
            let rf = extract(&remote);
            for c in &extra {
                if rf[&c.field] != c.to {
                    rep.warnings.push(format!("{key}: {} not reflected after create", c.field));
                }
            }
        }
        self.store.write_base(&key, &remote)?;
        self.store.write_local(&key, &remote)?;
        std::fs::remove_file(file).map_err(|source| SyncError::Io { path: file.to_path_buf(), source })?;
        Ok(key)
    }
}

#[cfg(test)]
mod tests;
