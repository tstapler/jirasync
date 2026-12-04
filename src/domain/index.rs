//! Normalized, analysis-friendly row per issue (written as JSON Lines).

use serde::Serialize;
use serde_json::Value;

use super::fields::extract;

#[derive(Debug, Serialize, PartialEq)]
pub struct IndexRow {
    pub key: String,
    #[serde(rename = "type")]
    pub issue_type: Option<String>,
    pub status: Option<String>,
    pub summary: String,
    pub assignee: Option<String>,
    pub priority: Option<String>,
    pub labels: Vec<String>,
    pub components: Vec<String>,
    pub sprint: Option<String>,
    pub rank: Option<String>,
    pub parent: Option<String>,
    pub links: Vec<String>,
    pub created: Option<String>,
    pub updated: Option<String>,
}

/// Sprint and Rank are site-specific custom fields, so they are found by value shape:
/// Sprint is an array of objects carrying `boardId` and `state`; Rank is a LexoRank string.
fn custom_fields(f: &Value) -> impl Iterator<Item = &Value> {
    f.as_object().into_iter().flatten().filter(|(k, _)| k.starts_with("customfield_")).map(|(_, v)| v)
}

/// Ids of every sprint the issue is (or was) in, found by the same shape test.
pub fn sprint_ids(f: &Value) -> Vec<u64> {
    custom_fields(f).filter_map(Value::as_array).flatten().filter(|s| s["boardId"].is_number() && s["state"].is_string()).filter_map(|s| s["id"].as_u64()).collect()
}

/// Name of the active sprint, else the most recent one (highest id).
fn sprint_name(f: &Value) -> Option<String> {
    custom_fields(f)
        .filter_map(Value::as_array)
        .flatten()
        .filter(|s| s["boardId"].is_number() && s["state"].is_string() && s["name"].is_string())
        .max_by_key(|s| (s["state"] == "active", s["id"].as_u64().unwrap_or(0)))
        .and_then(|s| s["name"].as_str().map(String::from))
}

/// LexoRank looks like `0|i0001z:` (bucket digit, pipe, base-36 body, colon).
pub fn rank_value(f: &Value) -> Option<String> {
    let is_rank = |s: &str| {
        let Some((bucket, rest)) = s.split_once('|') else { return false };
        let Some(body) = rest.split_once(':').map(|(b, _)| b) else { return false };
        bucket.len() == 1 && bucket.chars().all(|c| c.is_ascii_digit()) && !body.is_empty() && body.chars().all(|c| c.is_ascii_alphanumeric())
    };
    custom_fields(f).filter_map(Value::as_str).find(|s| is_rank(s)).map(String::from)
}

pub fn row_from_raw(raw: &Value) -> Option<IndexRow> {
    let key = raw["key"].as_str()?.to_string();
    let f = &raw["fields"];
    let m = extract(raw);
    let strs = |k: &str| -> Vec<String> { m[k].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default() };
    let opt = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(String::from);
    Some(IndexRow {
        key,
        issue_type: opt(&f["issuetype"]["name"]),
        status: opt(&m["status"]),
        summary: m["summary"].as_str().unwrap_or_default().to_string(),
        assignee: opt(&f["assignee"]["displayName"]).or_else(|| opt(&m["assignee"])),
        priority: opt(&m["priority"]),
        labels: strs("labels"),
        components: strs("components"),
        sprint: sprint_name(f),
        rank: rank_value(f),
        parent: opt(&m["parent"]),
        links: strs("links"),
        created: opt(&f["created"]),
        updated: opt(&f["updated"]),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn row_from_raw_should_flatten_fields() {
        let raw = json!({"key":"A-1","fields":{
            "summary":"S","issuetype":{"name":"Task"},"status":{"name":"Done"},
            "assignee":{"accountId":"u","displayName":"Una"},"labels":["x"],
            "parent":{"key":"A-0"},"created":"c","updated":"u",
            "issuelinks":[{"type":{"name":"Blocks"},"inwardIssue":{"key":"A-5"}}]}});
        let r = row_from_raw(&raw).unwrap();
        assert_eq!(r.issue_type.as_deref(), Some("Task"));
        assert_eq!(r.assignee.as_deref(), Some("Una"));
        assert_eq!(r.parent.as_deref(), Some("A-0"));
        assert_eq!(r.links, vec!["Blocks:in:A-5"]);
        assert!(r.components.is_empty() && r.sprint.is_none() && r.rank.is_none());
    }

    #[test]
    fn row_from_raw_should_find_components_sprint_and_rank_by_shape() {
        let raw = json!({"key":"A-1","fields":{
            "summary":"S","components":[{"name":"api"},{"name":"web"}],
            "customfield_10020":[
                {"id":3,"name":"Sprint 3","state":"closed","boardId":7},
                {"id":5,"name":"Sprint 5","state":"active","boardId":7}],
            "customfield_10019":"0|i0002b:",
            "customfield_10000":"{summaryBean=x}","customfield_10050":["not","sprints"]}});
        let r = row_from_raw(&raw).unwrap();
        assert_eq!(r.components, vec!["api", "web"]);
        assert_eq!(r.sprint.as_deref(), Some("Sprint 5"));
        assert_eq!(r.rank.as_deref(), Some("0|i0002b:"));
    }

    /// Run with `JIRASYNC_GOLDEN_DIR=<dir of raw acli view JSON> cargo test -- --ignored`.
    #[test]
    #[ignore = "needs a directory of real acli output"]
    fn golden_fixture_should_index_every_issue() {
        let dir = std::env::var("JIRASYNC_GOLDEN_DIR").expect("JIRASYNC_GOLDEN_DIR");
        let (mut n, mut with_parent, mut with_links, mut with_assignee) = (0, 0, 0, 0);
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let raw: Value = serde_json::from_slice(&std::fs::read(e.path()).unwrap()).unwrap();
            let r = row_from_raw(&raw).unwrap_or_else(|| panic!("no row for {:?}", e.path()));
            assert!(crate::domain::fields::is_valid_key(&r.key));
            assert!(r.status.is_some() && r.issue_type.is_some() && r.created.is_some() && r.updated.is_some());
            n += 1;
            with_parent += r.parent.is_some() as u32;
            with_links += !r.links.is_empty() as u32;
            with_assignee += r.assignee.is_some() as u32;
        }
        println!("indexed {n}: parent={with_parent} links={with_links} assignee={with_assignee}");
        assert!(n > 0);
    }
}
