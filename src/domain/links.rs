//! Issue-link direction semantics, verified against `acli jira workitem link create`
//! (see FINDINGS.md entry 4).
//!
//! With `--out A --in B --type T`, the `--in` issue (B) carries the outward phrase.
//! In the normalized `links` field that is `T:out:A` on B and `T:in:B` on A.

use serde::Serialize;
use serde_json::Value;

use super::fields::parse_link;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpec {
    pub link_type: String,
    /// The `--out` issue: Duplicate => the one to keep; Blocks => the blocked issue.
    pub out: String,
    /// The `--in` issue: Duplicate => the one to close; Blocks => the blocker.
    pub inn: String,
}

impl LinkSpec {
    /// What `key`'s normalized `links` should contain once this link exists.
    pub fn expected_on(&self, key: &str) -> Option<String> {
        if key == self.inn {
            Some(format!("{}:out:{}", self.link_type, self.out))
        } else if key == self.out {
            Some(format!("{}:in:{}", self.link_type, self.inn))
        } else {
            None
        }
    }

    /// Spec for the normalized link string `link` as seen on `key`.
    pub fn from_normalized(key: &str, link: &str) -> Option<Self> {
        let (ty, dir, other) = parse_link(link)?;
        let (out, inn) = if dir == "out" { (other, key) } else { (key, other) };
        Some(Self { link_type: ty.into(), out: out.into(), inn: inn.into() })
    }
}

/// One link as seen from a given issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkRow {
    pub id: Option<String>,
    pub link_type: String,
    /// `out`: this issue carries the outward phrase toward `other`; `in`: the inward phrase.
    pub direction: String,
    pub other: String,
}

pub fn rows(raw: &Value) -> Vec<LinkRow> {
    raw["fields"]["issuelinks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| {
            let link_type = l["type"]["name"].as_str()?.to_string();
            let (direction, other) = match (l["outwardIssue"]["key"].as_str(), l["inwardIssue"]["key"].as_str()) {
                (Some(k), _) => ("out", k),
                (None, Some(k)) => ("in", k),
                _ => return None,
            };
            Some(LinkRow { id: l["id"].as_str().map(String::from), link_type, direction: direction.into(), other: other.into() })
        })
        .collect()
}

/// Id of the link `spec` on a raw issue (`key` is read from the issue itself).
pub fn find_link_id(raw: &Value, spec: &LinkSpec) -> Option<String> {
    let key = raw["key"].as_str()?;
    let want = spec.expected_on(key)?;
    rows(raw).into_iter().find(|r| format!("{}:{}:{}", r.link_type, r.direction, r.other) == want).and_then(|r| r.id)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn spec() -> LinkSpec {
        LinkSpec { link_type: "Blocks".into(), out: "A-1".into(), inn: "A-2".into() }
    }

    #[test]
    fn expected_on_should_give_the_in_issue_the_outward_phrase() {
        assert_eq!(spec().expected_on("A-2").as_deref(), Some("Blocks:out:A-1"));
        assert_eq!(spec().expected_on("A-1").as_deref(), Some("Blocks:in:A-2"));
        assert_eq!(spec().expected_on("A-3"), None);
    }

    #[test]
    fn from_normalized_should_invert_expected_on() {
        assert_eq!(LinkSpec::from_normalized("A-2", "Blocks:out:A-1"), Some(spec()));
        assert_eq!(LinkSpec::from_normalized("A-1", "Blocks:in:A-2"), Some(spec()));
        assert_eq!(LinkSpec::from_normalized("A-1", "garbage"), None);
    }

    #[test]
    fn find_link_id_should_match_type_direction_and_peer() {
        let raw = json!({"key":"A-2","fields":{"issuelinks":[
            {"id":"10","type":{"name":"Relates"},"outwardIssue":{"key":"A-1"}},
            {"id":"11","type":{"name":"Blocks"},"outwardIssue":{"key":"A-1"}}]}});
        assert_eq!(find_link_id(&raw, &spec()).as_deref(), Some("11"));
        let other = LinkSpec { out: "A-2".into(), inn: "A-1".into(), ..spec() };
        assert_eq!(find_link_id(&raw, &other), None);
    }

    #[test]
    fn rows_should_report_direction_per_end() {
        let raw = json!({"key":"A-1","fields":{"issuelinks":[{"id":"11","type":{"name":"Blocks"},"inwardIssue":{"key":"A-2"}}]}});
        assert_eq!(rows(&raw), vec![LinkRow { id: Some("11".into()), link_type: "Blocks".into(), direction: "in".into(), other: "A-2".into() }]);
    }
}
