//! `jirasync apply`: batch-write one field from a CSV with per-issue guards and read-back.

use serde_json::{Value, json};

use super::Engine;
use crate::adapters::retry::{RetryPolicy, with_retry};
use crate::domain::batch::{Allowed, BatchField, BatchInput, csv_line, validate};
use crate::domain::fields::{extract, render_value};
use crate::ports::{Backend, FieldChange};

#[derive(Debug, Clone, Copy)]
pub struct ApplyOptions {
    pub include_done: bool,
    pub replace: bool,
    pub dry_run: bool,
    pub retry: RetryPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Fail,
    Skip,
    Noop,
    Dry,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Ok => "OK",
            Status::Fail => "FAIL",
            Status::Skip => "SKIP",
            Status::Noop => "NOOP",
            Status::Dry => "DRY",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApplyResult {
    pub key: String,
    pub field: &'static str,
    pub value: String,
    pub status: Status,
    pub detail: String,
}

pub fn results_csv(results: &[ApplyResult]) -> String {
    let mut s = csv_line(&["key", "field", "value", "status", "detail"]) + "\n";
    for r in results {
        s.push_str(&csv_line(&[&r.key, r.field, &r.value, r.status.label(), &r.detail]));
        s.push('\n');
    }
    s
}

fn is_done(raw: &Value) -> bool {
    let s = &raw["fields"]["status"];
    s["statusCategory"]["key"].as_str() == Some("done") || s["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case("done"))
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect()
}

/// What to write for one issue, or why not.
enum Plan {
    Write(FieldChange),
    Noop(String),
    Skip(String),
}

fn plan(field: BatchField, raw: &Value, target: &[String], replace: bool) -> Plan {
    let f = extract(raw);
    let name = field.issue_field();
    let from = f[name].clone();
    match field {
        BatchField::Component => {
            let have = strs(&from);
            if have == target {
                Plan::Noop("component already set".into())
            } else if !have.is_empty() && !replace {
                Plan::Skip(format!("already has component(s) {}; use --replace to overwrite", have.join(", ")))
            } else {
                Plan::Write(FieldChange { field: name.into(), from, to: json!(target) })
            }
        }
        BatchField::LabelsAdd => {
            let mut all = strs(&from);
            if target.iter().all(|t| all.contains(t)) {
                return Plan::Noop("labels already present".into());
            }
            all.extend(target.iter().cloned());
            all.sort();
            all.dedup();
            Plan::Write(FieldChange { field: name.into(), from, to: json!(all) })
        }
        BatchField::Priority | BatchField::Parent => {
            if from.as_str() == Some(target[0].as_str()) {
                Plan::Noop(format!("{name} already {}", target[0]))
            } else {
                Plan::Write(FieldChange { field: name.into(), from, to: json!(target[0]) })
            }
        }
    }
}

/// Fresh remote value satisfies the change (labels: contains all wanted; others: equal).
fn reflected(c: &FieldChange, fresh: &Value) -> bool {
    let now = &extract(fresh)[&c.field];
    if c.field == "labels" {
        let have = strs(now);
        strs(&c.to).iter().all(|l| have.contains(l))
    } else {
        now == &c.to
    }
}

impl<B: Backend> Engine<'_, B> {
    /// Rows run sequentially (rate limits) and independently: one failure never stops the batch.
    pub async fn apply_batch(&self, input: &BatchInput, allowed: &Allowed, opts: &ApplyOptions) -> Vec<ApplyResult> {
        let mut out = Vec::with_capacity(input.rows.len());
        for (key, value) in &input.rows {
            let (status, detail) = self.apply_row(input.field, key, value, allowed, opts).await;
            out.push(ApplyResult { key: key.clone(), field: input.field.column(), value: value.clone(), status, detail });
        }
        out
    }

    async fn apply_row(&self, field: BatchField, key: &str, value: &str, allowed: &Allowed, opts: &ApplyOptions) -> (Status, String) {
        let fail = |e: &dyn std::fmt::Display| (Status::Fail, e.to_string());
        let target = match validate(field, key, value, allowed) {
            Ok(t) => t,
            Err(e) => return fail(&e),
        };
        let raw = match with_retry(opts.retry, || self.backend.get_issue(key)).await {
            Ok(r) => r,
            Err(e) => return fail(&e),
        };
        if is_done(&raw) && !opts.include_done {
            return (Status::Skip, "issue is Done; use --include-done".into());
        }
        let change = match plan(field, &raw, &target, opts.replace) {
            Plan::Noop(m) => return (Status::Noop, m),
            Plan::Skip(m) => return (Status::Skip, m),
            Plan::Write(c) => c,
        };
        let diff = format!("{}: {} -> {}", change.field, render_value(&change.field, &change.from), render_value(&change.field, &change.to));
        if opts.dry_run {
            return (Status::Dry, diff);
        }
        if let Err(e) = with_retry(opts.retry, || self.backend.apply_changes(key, std::slice::from_ref(&change))).await {
            return fail(&e);
        }
        match with_retry(opts.retry, || self.backend.get_issue(key)).await {
            Ok(fresh) if reflected(&change, &fresh) => (Status::Ok, diff),
            Ok(fresh) => (Status::Fail, format!("write accepted but {} did not change (remote now {})", change.field, render_value(&change.field, &extract(&fresh)[&change.field]))),
            Err(e) => (Status::Fail, format!("written but read-back failed: {e}")),
        }
    }
}
