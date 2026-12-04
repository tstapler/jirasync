//! Editable-field projection of a raw Jira issue (`acli ... view --json` shape).
//!
//! Three-way merge and push diffs operate on this normalized `FieldMap`, so
//! volatile or read-only parts of the raw JSON never produce false conflicts.

use std::collections::BTreeMap;

use serde_json::{Value, json};

pub type FieldMap = BTreeMap<String, Value>;

pub const EDITABLE: [&str; 9] = [
    "summary",
    "description",
    "labels",
    "parent",
    "assignee",
    "priority",
    "status",
    "links",
    "components",
];

/// `KEY-123` style keys only. Keys become file names, so this also blocks path traversal.
pub fn is_valid_key(key: &str) -> bool {
    let Some((proj, num)) = key.rsplit_once('-') else {
        return false;
    };
    let mut chars = proj.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit())
}

fn named(v: &Value, name_key: &str) -> Value {
    match v {
        Value::String(_) => v.clone(),
        Value::Object(o) => o.get(name_key).cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

pub fn extract(raw: &Value) -> FieldMap {
    let f = &raw["fields"];
    let mut m = FieldMap::new();
    m.insert("summary".into(), f["summary"].as_str().map_or(json!(""), |s| json!(s)));
    m.insert("description".into(), f["description"].clone());
    let mut labels: Vec<String> = f["labels"]
        .as_array()
        .map(|a| a.iter().filter_map(|l| l.as_str().map(String::from)).collect())
        .unwrap_or_default();
    labels.sort();
    labels.dedup();
    m.insert("labels".into(), json!(labels));
    m.insert("parent".into(), named(&f["parent"], "key"));
    m.insert("assignee".into(), named(&f["assignee"], "accountId"));
    m.insert("priority".into(), named(&f["priority"], "name"));
    m.insert("status".into(), named(&f["status"], "name").as_str().map_or(json!(""), |s| json!(s)));
    let mut links: Vec<String> = f["issuelinks"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|l| {
                    let t = l["type"]["name"].as_str()?;
                    if let Some(k) = l["outwardIssue"]["key"].as_str() {
                        Some(format!("{t}:out:{k}"))
                    } else {
                        l["inwardIssue"]["key"].as_str().map(|k| format!("{t}:in:{k}"))
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    links.sort();
    links.dedup();
    m.insert("links".into(), json!(links));
    let mut components: Vec<String> = f["components"].as_array().map(|a| a.iter().filter_map(|c| c["name"].as_str().or_else(|| c.as_str()).map(String::from)).collect()).unwrap_or_default();
    components.sort();
    components.dedup();
    m.insert("components".into(), json!(components));
    m
}

/// Split a normalized link string `Type:out:KEY` into `(type, direction, key)`.
pub fn parse_link(s: &str) -> Option<(&str, &str, &str)> {
    let mut it = s.rsplitn(3, ':');
    let key = it.next()?;
    let dir = it.next()?;
    let ty = it.next()?;
    matches!(dir, "out" | "in").then_some((ty, dir, key))
}

/// Write one normalized field value back into a raw issue (used for local-wins merges).
pub fn set_field(raw: &mut Value, name: &str, v: &Value) {
    if !raw["fields"].is_object() {
        raw["fields"] = json!({});
    }
    let fields = raw["fields"].as_object_mut().expect("fields is an object");
    let wrap = |key: &str| match v {
        Value::Null => Value::Null,
        other => json!({ key: other }),
    };
    match name {
        "summary" | "description" | "labels" => {
            fields.insert(name.into(), v.clone());
        }
        "components" => {
            let objs: Vec<Value> = v.as_array().into_iter().flatten().filter_map(Value::as_str).map(|n| json!({ "name": n })).collect();
            fields.insert("components".into(), Value::Array(objs));
        }
        "parent" if v.is_null() => {
            fields.remove("parent");
        }
        "parent" => {
            fields.insert("parent".into(), wrap("key"));
        }
        "assignee" => {
            fields.insert("assignee".into(), wrap("accountId"));
        }
        "priority" => {
            fields.insert("priority".into(), wrap("name"));
        }
        "status" => {
            fields.insert("status".into(), wrap("name"));
        }
        "links" => {
            let want: Vec<&str> = v.as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            let existing = fields.get("issuelinks").and_then(Value::as_array).cloned().unwrap_or_default();
            let have = extract(&json!({ "fields": { "issuelinks": existing.clone() } }));
            let have: Vec<String> = have["links"].as_array().unwrap().iter().filter_map(|s| s.as_str().map(String::from)).collect();
            let mut out: Vec<Value> = existing
                .into_iter()
                .filter(|l| {
                    let one = extract(&json!({ "fields": { "issuelinks": [l] } }));
                    one["links"].as_array().unwrap().iter().filter_map(Value::as_str).all(|s| want.contains(&s))
                })
                .collect();
            for w in want.iter().filter(|w| !have.iter().any(|h| h == *w)) {
                if let Some((ty, dir, key)) = parse_link(w) {
                    let side = if dir == "out" { "outwardIssue" } else { "inwardIssue" };
                    out.push(json!({ "type": { "name": ty }, side: { "key": key } }));
                }
            }
            fields.insert("issuelinks".into(), Value::Array(out));
        }
        _ => {}
    }
}

/// Plain-text rendering of an ADF document (or a plain string) for diffs.
pub fn adf_to_text(v: &Value) -> String {
    fn walk(v: &Value, out: &mut String) {
        match v {
            Value::Object(o) => {
                if let Some(t) = o.get("text").and_then(Value::as_str) {
                    out.push_str(t);
                }
                if let Some(c) = o.get("content").and_then(Value::as_array) {
                    for n in c {
                        walk(n, out);
                    }
                    if matches!(o.get("type").and_then(Value::as_str), Some("paragraph" | "heading" | "listItem" | "codeBlock")) {
                        out.push('\n');
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|n| walk(n, out)),
            _ => {}
        }
    }
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => {
            let mut s = String::new();
            walk(other, &mut s);
            s.trim_end().to_string()
        }
    }
}

/// Wrap plain text into a minimal ADF document (one paragraph per line).
pub fn text_to_adf(text: &str) -> Value {
    let content: Vec<Value> = text
        .lines()
        .map(|l| {
            if l.is_empty() {
                json!({ "type": "paragraph" })
            } else {
                json!({ "type": "paragraph", "content": [{ "type": "text", "text": l }] })
            }
        })
        .collect();
    json!({ "type": "doc", "version": 1, "content": content })
}

/// Short human-readable value for dry-run diffs.
pub fn render_value(field: &str, v: &Value) -> String {
    let s = if field == "description" {
        adf_to_text(v).replace('\n', "\\n")
    } else {
        match v {
            Value::Null => "<none>".to_string(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    };
    if s.chars().count() > 100 {
        format!("{}...", s.chars().take(100).collect::<String>())
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({"key":"A-1","fields":{
            "summary":"S","labels":["b","a"],
            "parent":{"key":"A-9"},
            "assignee":{"accountId":"u1","displayName":"U"},
            "priority":{"name":"P3"},"status":{"name":"To Do"},
            "issuelinks":[{"type":{"name":"Blocks"},"outwardIssue":{"key":"A-2"}}]
        }})
    }

    #[test]
    fn extract_should_normalize_editable_fields() {
        let m = extract(&sample());
        assert_eq!(m["labels"], json!(["a", "b"]));
        assert_eq!(m["parent"], json!("A-9"));
        assert_eq!(m["assignee"], json!("u1"));
        assert_eq!(m["links"], json!(["Blocks:out:A-2"]));
        assert_eq!(m["status"], json!("To Do"));
        assert_eq!(m["description"], Value::Null);
        assert_eq!(m["components"], json!([]));
    }

    #[test]
    fn components_should_extract_sorted_names_and_round_trip() {
        let mut raw = json!({"key":"A-1","fields":{"components":[{"id":"2","name":"b"},{"id":"1","name":"a"}]}});
        assert_eq!(extract(&raw)["components"], json!(["a", "b"]));
        set_field(&mut raw, "components", &json!(["z"]));
        assert_eq!(raw["fields"]["components"], json!([{"name":"z"}]));
        assert_eq!(extract(&raw)["components"], json!(["z"]));
    }

    #[test]
    fn set_field_should_round_trip_through_extract() {
        let mut raw = sample();
        set_field(&mut raw, "parent", &Value::Null);
        set_field(&mut raw, "assignee", &json!("u2"));
        set_field(&mut raw, "links", &json!(["Relates:in:A-3"]));
        let m = extract(&raw);
        assert_eq!(m["parent"], Value::Null);
        assert_eq!(m["assignee"], json!("u2"));
        assert_eq!(m["links"], json!(["Relates:in:A-3"]));
    }

    #[test]
    fn is_valid_key_should_reject_path_traversal() {
        assert!(is_valid_key("CAP-1042"));
        assert!(!is_valid_key("../etc-1"));
        assert!(!is_valid_key("cap-1"));
        assert!(!is_valid_key("CAP-"));
        assert!(!is_valid_key("CAP-1/../x"));
    }

    #[test]
    fn adf_to_text_should_join_paragraphs() {
        let d = text_to_adf("one\ntwo");
        assert_eq!(adf_to_text(&d), "one\ntwo");
    }
}
