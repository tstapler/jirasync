//! Who made each change to an issue (FINDINGS.md entry 6).

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangeEntry {
    pub author: String,
    /// `atlassian` (a person), `app` (service account / integration), or `unknown`.
    pub account_type: String,
    pub created: String,
    pub fields: Vec<String>,
}

/// `histories` is `changelog.histories` (issue GET with expand) or `values` (changelog endpoint).
pub fn parse_histories(histories: &Value) -> Vec<ChangeEntry> {
    histories
        .as_array()
        .into_iter()
        .flatten()
        .map(|h| ChangeEntry {
            author: h["author"]["displayName"].as_str().or_else(|| h["author"]["accountId"].as_str()).unwrap_or("unknown").to_string(),
            account_type: h["author"]["accountType"].as_str().unwrap_or("unknown").to_string(),
            created: h["created"].as_str().unwrap_or_default().to_string(),
            fields: h["items"].as_array().into_iter().flatten().filter_map(|i| i["field"].as_str().map(String::from)).collect(),
        })
        .collect()
}

/// Newest `limit` entries first.
pub fn recent(mut entries: Vec<ChangeEntry>, limit: usize) -> Vec<ChangeEntry> {
    entries.sort_by(|a, b| b.created.cmp(&a.created));
    entries.truncate(limit);
    entries
}

pub fn is_service_account(e: &ChangeEntry) -> bool {
    e.account_type == "app"
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parse_histories_should_extract_author_type_and_fields() {
        let h = json!([
            {"created":"2026-01-01T10:00:00.000+0000","author":{"displayName":"Alice","accountType":"atlassian"},"items":[{"field":"labels"}]},
            {"created":"2026-01-02T10:00:00.000+0000","author":{"displayName":"svc-bot","accountType":"app"},"items":[{"field":"priority"},{"field":"Component"}]}]);
        let e = recent(parse_histories(&h), 10);
        assert_eq!(e[0].author, "svc-bot");
        assert!(is_service_account(&e[0]));
        assert_eq!(e[0].fields, ["priority", "Component"]);
        assert!(!is_service_account(&e[1]));
        assert_eq!(recent(parse_histories(&h), 1).len(), 1);
    }
}
