//! Three-way change detection, modelled on docspan's outcomes but per field.

use serde_json::Value;

use super::fields::{FieldMap, extract};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    UpToDate,
    /// Local has unpushed edits and remote is unchanged.
    LocalOnly,
    FastForward,
    FirstSync,
    Merged,
    Conflict,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Outcome::UpToDate => "up-to-date",
            Outcome::LocalOnly => "local-only",
            Outcome::FastForward => "fast-forward",
            Outcome::FirstSync => "first-sync",
            Outcome::Merged => "merged",
            Outcome::Conflict => "conflict",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldConflict {
    pub field: String,
    pub base: Value,
    pub local: Value,
    pub remote: Value,
}

#[derive(Debug, Clone)]
pub struct MergeResult {
    pub merged: FieldMap,
    pub conflicts: Vec<FieldConflict>,
}

fn get<'a>(m: &'a FieldMap, k: &str) -> &'a Value {
    m.get(k).unwrap_or(&Value::Null)
}

pub fn merge_fields(base: &FieldMap, local: &FieldMap, remote: &FieldMap) -> MergeResult {
    let mut merged = FieldMap::new();
    let mut conflicts = Vec::new();
    let keys: std::collections::BTreeSet<&String> = base.keys().chain(local.keys()).chain(remote.keys()).collect();
    for k in keys {
        let (b, l, r) = (get(base, k), get(local, k), get(remote, k));
        let v = if l == b || l == r {
            r
        } else if r == b {
            l
        } else {
            conflicts.push(FieldConflict { field: k.clone(), base: b.clone(), local: l.clone(), remote: r.clone() });
            l
        };
        merged.insert(k.clone(), v.clone());
    }
    MergeResult { merged, conflicts }
}

#[derive(Debug, Clone)]
pub struct Classification {
    pub outcome: Outcome,
    pub merge: Option<MergeResult>,
}

/// Raw fields that change without a user edit (customfield_10000 is Jira Cloud's
/// "Development" summary, rewritten on every fetch); ignored for change detection.
const VOLATILE_FIELDS: [&str; 1] = ["customfield_10000"];

fn stable(raw: &Value) -> Value {
    let mut v = raw.clone();
    if let Some(f) = v.get_mut("fields").and_then(Value::as_object_mut) {
        for k in VOLATILE_FIELDS {
            f.remove(k);
        }
    }
    v
}

/// `base`/`local`/`remote` are raw issues. "Local changed" looks only at editable
/// fields; "remote changed" compares the whole raw snapshot so read-only updates
/// (comments, timestamps) still refresh the mirror.
pub fn classify(base: Option<&Value>, local: Option<&Value>, remote: &Value) -> Classification {
    let done = |outcome| Classification { outcome, merge: None };
    let remote_f = extract(remote);
    let Some(base) = base else {
        let Some(local) = local else { return done(Outcome::FirstSync) };
        let local_f = extract(local);
        // No base: cannot tell who changed what, so any difference is a conflict.
        let conflicts: Vec<FieldConflict> = local_f
            .iter()
            .filter(|(k, v)| *v != get(&remote_f, k))
            .map(|(k, v)| FieldConflict { field: k.clone(), base: Value::Null, local: v.clone(), remote: get(&remote_f, k).clone() })
            .collect();
        return if conflicts.is_empty() {
            done(Outcome::FirstSync)
        } else {
            Classification { outcome: Outcome::Conflict, merge: Some(MergeResult { merged: local_f, conflicts }) }
        };
    };
    let base_f = extract(base);
    let local_f = local.map_or_else(|| base_f.clone(), extract);
    let local_changed = local_f != base_f;
    let remote_changed = stable(remote) != stable(base);
    match (local_changed, remote_changed) {
        (false, false) => done(Outcome::UpToDate),
        (false, true) => done(Outcome::FastForward),
        (true, false) => done(Outcome::LocalOnly),
        (true, true) => {
            let m = merge_fields(&base_f, &local_f, &remote_f);
            let outcome = if m.conflicts.is_empty() { Outcome::Merged } else { Outcome::Conflict };
            Classification { outcome, merge: Some(m) }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn issue(summary: &str, labels: &[&str], extra: &str) -> Value {
        json!({"fields":{"summary":summary,"labels":labels,"status":{"name":"To Do"}},"note":extra})
    }

    #[test]
    fn classify_should_report_up_to_date_When_nothing_changed() {
        let b = issue("a", &[], "x");
        assert_eq!(classify(Some(&b), Some(&b), &b).outcome, Outcome::UpToDate);
    }

    #[test]
    fn classify_should_report_local_only_When_only_local_edited() {
        let b = issue("a", &[], "x");
        let l = issue("local", &[], "x");
        assert_eq!(classify(Some(&b), Some(&l), &b).outcome, Outcome::LocalOnly);
    }

    #[test]
    fn classify_should_report_fast_forward_When_only_remote_changed() {
        let b = issue("a", &[], "x");
        let r = issue("remote", &[], "x");
        assert_eq!(classify(Some(&b), Some(&b), &r).outcome, Outcome::FastForward);
    }

    #[test]
    fn classify_should_report_fast_forward_When_remote_changed_read_only_part() {
        let b = issue("a", &[], "x");
        let r = issue("a", &[], "y");
        assert_eq!(classify(Some(&b), Some(&b), &r).outcome, Outcome::FastForward);
    }

    #[test]
    fn classify_should_ignore_volatile_development_field() {
        let mut b = issue("a", &[], "x");
        b["fields"]["customfield_10000"] = json!("{\"n\":1}");
        let mut r = b.clone();
        r["fields"]["customfield_10000"] = json!("{\"n\":2}");
        assert_eq!(classify(Some(&b), Some(&b), &r).outcome, Outcome::UpToDate);
    }

    #[test]
    fn classify_should_report_first_sync_When_no_base_and_no_local() {
        let r = issue("a", &[], "x");
        assert_eq!(classify(None, None, &r).outcome, Outcome::FirstSync);
    }

    #[test]
    fn classify_should_report_conflict_When_no_base_and_local_differs() {
        let r = issue("a", &[], "x");
        let l = issue("b", &[], "x");
        assert_eq!(classify(None, Some(&l), &r).outcome, Outcome::Conflict);
    }

    #[test]
    fn classify_should_merge_When_different_fields_changed() {
        let b = issue("a", &["x"], "1");
        let l = issue("local", &["x"], "1");
        let r = issue("a", &["x", "y"], "1");
        let c = classify(Some(&b), Some(&l), &r);
        assert_eq!(c.outcome, Outcome::Merged);
        let m = c.merge.unwrap().merged;
        assert_eq!(m["summary"], json!("local"));
        assert_eq!(m["labels"], json!(["x", "y"]));
    }

    #[test]
    fn classify_should_merge_When_both_sides_made_identical_edit() {
        let b = issue("a", &[], "1");
        let l = issue("same", &[], "1");
        let r = issue("same", &[], "2");
        assert_eq!(classify(Some(&b), Some(&l), &r).outcome, Outcome::Merged);
    }

    #[test]
    fn classify_should_report_conflict_When_same_field_changed_differently() {
        let b = issue("a", &[], "1");
        let l = issue("local", &[], "1");
        let r = issue("remote", &[], "1");
        let c = classify(Some(&b), Some(&l), &r);
        assert_eq!(c.outcome, Outcome::Conflict);
        let conf = c.merge.unwrap().conflicts;
        assert_eq!(conf.len(), 1);
        assert_eq!(conf[0].field, "summary");
    }

    fn with(raw: Value, field: &str, v: Value) -> Value {
        let mut raw = raw;
        raw["fields"][field] = v;
        raw
    }

    #[test]
    fn classify_should_merge_components_and_links_as_independent_fields() {
        let b = issue("a", &[], "1");
        let l = with(b.clone(), "components", json!([{"name":"api"}]));
        let r = with(b.clone(), "issuelinks", json!([{"type":{"name":"Blocks"},"outwardIssue":{"key":"A-2"}}]));
        let c = classify(Some(&b), Some(&l), &r);
        assert_eq!(c.outcome, Outcome::Merged);
        let m = c.merge.unwrap().merged;
        assert_eq!(m["components"], json!(["api"]));
        assert_eq!(m["links"], json!(["Blocks:out:A-2"]));
    }

    #[test]
    fn classify_should_report_conflict_When_components_edited_on_both_sides() {
        let b = issue("a", &[], "1");
        let l = with(b.clone(), "components", json!([{"name":"api"}]));
        let r = with(b.clone(), "components", json!([{"name":"web"}]));
        let c = classify(Some(&b), Some(&l), &r);
        assert_eq!(c.outcome, Outcome::Conflict);
        assert_eq!(c.merge.unwrap().conflicts[0].field, "components");
    }
}
