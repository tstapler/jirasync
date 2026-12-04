//! Pure request/response shaping for the Jira Cloud REST backend. Kept outside the
//! `rest` feature so default `cargo test` covers it (no network, no reqwest).

use std::future::Future;

use serde_json::{Value, json};

use crate::domain::error::BackendError;
use crate::domain::fields::{parse_link, text_to_adf};
use crate::domain::links::LinkSpec;
use crate::ports::{Component, FieldChange, LinkType, NewIssue, RankPos, Sprint};

/// Jira's documented cap for moving issues into a sprint per call.
pub const SPRINT_CHUNK: usize = 50;

fn adf(v: &Value) -> Value {
    match v {
        Value::String(s) => text_to_adf(s),
        other => other.clone(),
    }
}

fn component_objects(v: &Value) -> Value {
    Value::Array(v.as_array().into_iter().flatten().filter_map(Value::as_str).map(|n| json!({ "name": n })).collect())
}

/// `fields` object for `PUT /issue/{key}` (status and links need separate calls).
pub fn update_fields_payload(changes: &[FieldChange]) -> Result<Value, BackendError> {
    let mut f = serde_json::Map::new();
    for c in changes {
        let v = match c.field.as_str() {
            "summary" | "labels" => c.to.clone(),
            "description" => if c.to.is_null() { Value::Null } else { adf(&c.to) },
            "priority" => c.to.as_str().map_or(Value::Null, |n| json!({ "name": n })),
            "assignee" => c.to.as_str().map_or(Value::Null, |id| json!({ "accountId": id })),
            "parent" => c.to.as_str().map_or(Value::Null, |k| json!({ "key": k })),
            "components" => component_objects(&c.to),
            "status" | "links" => continue,
            other => return Err(BackendError::Unsupported(format!("field {other}"))),
        };
        f.insert(c.field.clone(), v);
    }
    Ok(Value::Object(f))
}

pub fn create_payload(new: &NewIssue) -> Value {
    let mut f = serde_json::Map::new();
    f.insert("project".into(), json!({ "key": new.project }));
    f.insert("issuetype".into(), json!({ "name": new.issue_type }));
    for (k, v) in &new.fields {
        if v.is_null() || matches!(k.as_str(), "status" | "links") || v.as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        let v = match k.as_str() {
            "description" => adf(v),
            "priority" => json!({ "name": v }),
            "assignee" => json!({ "accountId": v }),
            "parent" => json!({ "key": v }),
            "components" => component_objects(v),
            _ => v.clone(),
        };
        f.insert(k.clone(), v);
    }
    json!({ "fields": f })
}

/// Body for `POST /issueLink`. Mapping is inwardIssue = the `--in` issue, outwardIssue = the
/// `--out` issue (INFERRED from acli naming; `link create` reads back to catch a reversal).
pub fn link_spec_payload(spec: &LinkSpec) -> Value {
    json!({ "type": { "name": spec.link_type }, "inwardIssue": { "key": spec.inn }, "outwardIssue": { "key": spec.out } })
}

/// `"T:out:K"` on `key` means key is the `--in` issue and K the `--out` issue.
pub fn link_payload(key: &str, link: &str) -> Option<Value> {
    parse_link(link)?;
    Some(link_spec_payload(&LinkSpec::from_normalized(key, link)?))
}

pub fn component_payload(project: &str, name: &str, description: Option<&str>) -> Value {
    let mut v = json!({ "project": project, "name": name });
    if let Some(d) = description {
        v["description"] = json!(d);
    }
    v
}

pub fn parse_component(v: &Value) -> Option<Component> {
    Some(Component { id: v["id"].as_str().map(String::from), name: v["name"].as_str()?.to_string(), description: v["description"].as_str().map(String::from) })
}

pub fn parse_link_types(v: &Value) -> Vec<LinkType> {
    v["issueLinkTypes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| Some(LinkType { name: t["name"].as_str()?.to_string(), inward: t["inward"].as_str().map(String::from), outward: t["outward"].as_str().map(String::from) }))
        .collect()
}

/// Body for `PUT /rest/agile/1.0/issue/rank`.
pub fn rank_payload(key: &str, pos: &RankPos) -> Value {
    match pos {
        RankPos::Before(k) => json!({ "issues": [key], "rankBeforeIssue": k }),
        RankPos::After(k) => json!({ "issues": [key], "rankAfterIssue": k }),
    }
}

/// Bodies for `POST /rest/agile/1.0/sprint/{id}/issue`, chunked to the API's per-call cap.
pub fn sprint_issue_payloads(keys: &[String]) -> Vec<Value> {
    keys.chunks(SPRINT_CHUNK).map(|c| json!({ "issues": c })).collect()
}

pub fn parse_sprints(page: &Value) -> Vec<Sprint> {
    page["values"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| Some(Sprint { id: s["id"].as_u64()?, name: s["name"].as_str()?.to_string(), state: s["state"].as_str().unwrap_or("unknown").to_string() }))
        .collect()
}

/// Body for `POST /rest/api/3/search/jql` (token-paged; no `startAt`).
pub fn search_body(jql: &str, fields: &[&str], max: u32, token: Option<&str>) -> Value {
    let mut body = json!({ "jql": jql, "fields": fields, "maxResults": max });
    if let Some(t) = token {
        body["nextPageToken"] = json!(t);
    }
    body
}

/// Issues and the next page token (absent on the last page, or when `isLast` is true).
pub fn parse_search_page(page: &Value) -> (Vec<Value>, Option<String>) {
    let issues = page["issues"].as_array().cloned().unwrap_or_default();
    let next = if page["isLast"].as_bool() == Some(true) { None } else { page["nextPageToken"].as_str().filter(|t| !t.is_empty()).map(String::from) };
    (issues, next)
}

/// Drive token paging to the end. A repeated token is an error rather than an endless loop.
pub async fn collect_pages<F, Fut>(mut fetch: F) -> Result<Vec<Value>, BackendError>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Result<Value, BackendError>>,
{
    let (mut all, mut token) = (vec![], None::<String>);
    loop {
        let (issues, next) = parse_search_page(&fetch(token.clone()).await?);
        all.extend(issues);
        match next {
            Some(t) if token.as_deref() == Some(t.as_str()) => return Err(BackendError::Parse("search returned the same page token twice".into())),
            Some(t) => token = Some(t),
            None => return Ok(all),
        }
    }
}

pub fn site_base(site: &str) -> String {
    format!("https://{site}")
}

pub fn gateway_base(cloud_id: &str) -> String {
    format!("https://api.atlassian.com/ex/jira/{cloud_id}")
}

pub fn cloud_id_from_tenant_info(v: &Value) -> Option<String> {
    v["cloudId"].as_str().filter(|s| !s.is_empty()).map(String::from)
}

#[cfg(test)]
mod tests {
    use crate::domain::fields::FieldMap;

    use super::*;

    fn fixture(name: &str) -> Value {
        let p = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    #[test]
    fn update_payload_should_build_rest_shapes() {
        let ch = |f: &str, to: Value| FieldChange { field: f.into(), from: Value::Null, to };
        let p = update_fields_payload(&[ch("summary", json!("s")), ch("priority", json!("P1")), ch("parent", json!("A-1")), ch("assignee", Value::Null), ch("components", json!(["api", "web"])), ch("status", json!("Done"))]).unwrap();
        assert_eq!(p, json!({"summary":"s","priority":{"name":"P1"},"parent":{"key":"A-1"},"assignee":null,"components":[{"name":"api"},{"name":"web"}]}));
    }

    #[test]
    fn update_payload_should_clear_components_with_empty_array() {
        let p = update_fields_payload(&[FieldChange { field: "components".into(), from: json!(["a"]), to: json!([]) }]).unwrap();
        assert_eq!(p, json!({"components":[]}));
    }

    #[test]
    fn create_payload_should_wrap_description_in_adf_and_components_in_objects() {
        let mut fields = FieldMap::new();
        fields.insert("summary".into(), json!("s"));
        fields.insert("description".into(), json!("hello"));
        fields.insert("labels".into(), json!([]));
        fields.insert("components".into(), json!(["api"]));
        let p = create_payload(&NewIssue { project: "A".into(), issue_type: "Task".into(), fields });
        assert_eq!(p["fields"]["project"]["key"], "A");
        assert_eq!(p["fields"]["description"]["type"], "doc");
        assert_eq!(p["fields"]["components"], json!([{"name":"api"}]));
        assert!(p["fields"].get("labels").is_none());
    }

    #[test]
    fn link_payload_should_give_the_in_issue_the_inward_field() {
        let p = link_payload("A-1", "Blocks:out:A-2").unwrap();
        assert_eq!(p["inwardIssue"]["key"], "A-1");
        assert_eq!(p["outwardIssue"]["key"], "A-2");
        let s = link_spec_payload(&LinkSpec { link_type: "Duplicate".into(), out: "A-1".into(), inn: "A-2".into() });
        assert_eq!(s, json!({"type":{"name":"Duplicate"},"inwardIssue":{"key":"A-2"},"outwardIssue":{"key":"A-1"}}));
        assert!(link_payload("A-1", "garbage").is_none());
    }

    #[test]
    fn component_and_link_type_parsers_should_read_rest_shapes() {
        assert_eq!(component_payload("PROJ", "api", None), json!({"project":"PROJ","name":"api"}));
        assert_eq!(component_payload("PROJ", "api", Some("d"))["description"], "d");
        let c = parse_component(&json!({"id":"1","name":"api","description":"d","self":"x"})).unwrap();
        assert_eq!((c.id.as_deref(), c.name.as_str()), (Some("1"), "api"));
        let t = parse_link_types(&json!({"issueLinkTypes":[{"name":"Blocks","inward":"is blocked by","outward":"blocks"}]}));
        assert_eq!(t[0].outward.as_deref(), Some("blocks"));
    }

    #[test]
    fn agile_payloads_should_match_documented_shapes() {
        assert_eq!(rank_payload("A-1", &RankPos::Before("A-2".into())), json!({"issues":["A-1"],"rankBeforeIssue":"A-2"}));
        assert_eq!(rank_payload("A-1", &RankPos::After("A-2".into())), json!({"issues":["A-1"],"rankAfterIssue":"A-2"}));
        let keys: Vec<String> = (1..=120).map(|i| format!("A-{i}")).collect();
        let p = sprint_issue_payloads(&keys);
        assert_eq!(p.len(), 3);
        assert_eq!(p[0]["issues"].as_array().unwrap().len(), 50);
        assert_eq!(p[2]["issues"].as_array().unwrap().len(), 20);
        let s = parse_sprints(&json!({"values":[{"id":5,"name":"Sprint 5","state":"active","originBoardId":1}]}));
        assert_eq!(s, vec![Sprint { id: 5, name: "Sprint 5".into(), state: "active".into() }]);
    }

    #[test]
    fn search_body_should_carry_fields_and_page_token() {
        assert_eq!(search_body("project = A", &["*all"], 100, None), json!({"jql":"project = A","fields":["*all"],"maxResults":100}));
        assert_eq!(search_body("q", &["summary"], 50, Some("tok"))["nextPageToken"], "tok");
    }

    #[test]
    fn parse_search_page_should_read_recorded_shapes() {
        let (issues, next) = parse_search_page(&fixture("search_jql_page1.json"));
        assert_eq!(issues.len(), 2);
        assert_eq!(next.as_deref(), Some("page-two-token"));
        let (issues, next) = parse_search_page(&fixture("search_jql_page2.json"));
        assert_eq!((issues.len(), next), (1, None));
    }

    #[tokio::test]
    async fn collect_pages_should_follow_tokens_to_the_last_page() {
        let pages = [fixture("search_jql_page1.json"), fixture("search_jql_page2.json")];
        let seen = std::cell::RefCell::new(vec![]);
        let all = collect_pages(|t| {
            seen.borrow_mut().push(t.clone());
            let page = pages[usize::from(t.is_some())].clone();
            async move { Ok(page) }
        })
        .await
        .unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(*seen.borrow(), vec![None, Some("page-two-token".to_string())]);
        let key = |i: usize| all[i]["key"].as_str().unwrap().to_string();
        assert_eq!((key(0), key(2)), ("PROJ-101".to_string(), "PROJ-103".to_string()));
    }

    #[tokio::test]
    async fn collect_pages_should_error_When_token_repeats() {
        let page = json!({"issues":[],"nextPageToken":"same"});
        let r = collect_pages(|_| {
            let p = page.clone();
            async move { Ok(p) }
        })
        .await;
        assert!(matches!(r, Err(BackendError::Parse(_))));
    }

    #[test]
    fn gateway_helpers_should_build_urls_and_read_tenant_info() {
        assert_eq!(site_base("example.atlassian.net"), "https://example.atlassian.net");
        assert_eq!(gateway_base("abc-123"), "https://api.atlassian.com/ex/jira/abc-123");
        assert_eq!(cloud_id_from_tenant_info(&json!({"cloudId":"abc-123"})).as_deref(), Some("abc-123"));
        assert_eq!(cloud_id_from_tenant_info(&json!({})), None);
    }
}
