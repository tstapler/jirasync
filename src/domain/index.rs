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
    pub parent: Option<String>,
    pub links: Vec<String>,
    pub created: Option<String>,
    pub updated: Option<String>,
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
