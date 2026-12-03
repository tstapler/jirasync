//! Jira Cloud REST v3 backend (feature `rest`). Stub-level: request construction is
//! unit-tested; it has not been exercised against a live site.

use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};

use super::retry::{RetryPolicy, with_retry};
use super::secret::Secret;
use crate::domain::error::BackendError;
use crate::domain::fields::{parse_link, text_to_adf};
use crate::ports::{Backend, FieldChange, NewIssue};

pub struct RestBackend {
    client: Client,
    base: String,
    email: String,
    token: Secret,
    read_only: bool,
    retry: RetryPolicy,
}

impl std::fmt::Debug for RestBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestBackend").field("base", &self.base).field("token", &self.token).finish()
    }
}

fn adf(v: &Value) -> Value {
    match v {
        Value::String(s) => text_to_adf(s),
        other => other.clone(),
    }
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
            _ => v.clone(),
        };
        f.insert(k.clone(), v);
    }
    json!({ "fields": f })
}

/// Body for `POST /issueLink`. UNVERIFIED direction: "T:out:K" on `key` => inward=key, outward=K.
pub fn link_payload(key: &str, link: &str) -> Option<Value> {
    let (ty, dir, other) = parse_link(link)?;
    let (inward, outward) = if dir == "out" { (key, other) } else { (other, key) };
    Some(json!({ "type": { "name": ty }, "inwardIssue": { "key": inward }, "outwardIssue": { "key": outward } }))
}

impl RestBackend {
    pub fn new(site: &str, email: String, token: Secret, read_only: bool) -> Self {
        Self { client: Client::new(), base: format!("https://{site}"), email, token, read_only, retry: RetryPolicy::default() }
    }

    fn req(&self, m: Method, path: &str) -> RequestBuilder {
        self.client.request(m, format!("{}{path}", self.base)).basic_auth(&self.email, Some(self.token.expose()))
    }

    async fn send(&self, make: impl Fn() -> RequestBuilder) -> Result<Value, BackendError> {
        with_retry(self.retry, || async {
            let resp = make().send().await.map_err(|e| BackendError::Http(e.without_url().to_string()))?;
            let status = resp.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                let ra = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.parse().ok()).map(std::time::Duration::from_secs);
                return Err(BackendError::RateLimited(ra));
            }
            if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                return Err(BackendError::Auth(format!("HTTP {status}")));
            }
            let text = resp.text().await.map_err(|e| BackendError::Http(e.to_string()))?;
            if !status.is_success() {
                return Err(BackendError::Http(format!("HTTP {status}: {}", text.chars().take(300).collect::<String>())));
            }
            if text.is_empty() { Ok(Value::Null) } else { serde_json::from_str(&text).map_err(|e| BackendError::Parse(e.to_string())) }
        })
        .await
    }
}

impl Backend for RestBackend {
    async fn search_keys(&self, jql: &str) -> Result<Vec<String>, BackendError> {
        let mut keys = vec![];
        let mut token: Option<String> = None;
        loop {
            let mut body = json!({ "jql": jql, "fields": ["summary"], "maxResults": 100 });
            if let Some(t) = &token {
                body["nextPageToken"] = json!(t);
            }
            let v = self.send(|| self.req(Method::POST, "/rest/api/3/search/jql").json(&body)).await?;
            keys.extend(v["issues"].as_array().into_iter().flatten().filter_map(|i| i["key"].as_str().map(String::from)));
            match v["nextPageToken"].as_str() {
                Some(t) => token = Some(t.to_string()),
                None => return Ok(keys),
            }
        }
    }

    async fn get_issue(&self, key: &str) -> Result<Value, BackendError> {
        self.send(|| self.req(Method::GET, &format!("/rest/api/3/issue/{key}")).query(&[("fields", "*all")])).await
    }

    async fn apply_changes(&self, key: &str, changes: &[FieldChange]) -> Result<(), BackendError> {
        if self.read_only {
            return Err(BackendError::ReadOnly);
        }
        let fields = update_fields_payload(changes)?;
        if fields.as_object().is_some_and(|o| !o.is_empty()) {
            let body = json!({ "fields": fields });
            self.send(|| self.req(Method::PUT, &format!("/rest/api/3/issue/{key}")).json(&body)).await?;
        }
        for c in changes {
            match c.field.as_str() {
                "status" => {
                    let want = c.to.as_str().unwrap_or_default();
                    let ts = self.send(|| self.req(Method::GET, &format!("/rest/api/3/issue/{key}/transitions"))).await?;
                    let id = ts["transitions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|t| t["to"]["name"].as_str() == Some(want) || t["name"].as_str() == Some(want))
                        .and_then(|t| t["id"].as_str().map(String::from))
                        .ok_or_else(|| BackendError::Unsupported(format!("no transition to '{want}' from current status")))?;
                    let body = json!({ "transition": { "id": id } });
                    self.send(|| self.req(Method::POST, &format!("/rest/api/3/issue/{key}/transitions")).json(&body)).await?;
                }
                "links" => {
                    let from: Vec<&str> = c.from.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    for l in c.to.as_array().into_iter().flatten().filter_map(Value::as_str).filter(|l| !from.contains(l)) {
                        let body = link_payload(key, l).ok_or_else(|| BackendError::Parse(format!("bad link {l}")))?;
                        self.send(|| self.req(Method::POST, "/rest/api/3/issueLink").json(&body)).await?;
                    }
                    if from.iter().any(|l| !c.to.as_array().into_iter().flatten().any(|t| t.as_str() == Some(l))) {
                        return Err(BackendError::Unsupported("removing issue links (needs link ids)".into()));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn create_issue(&self, new: &NewIssue) -> Result<String, BackendError> {
        if self.read_only {
            return Err(BackendError::ReadOnly);
        }
        let body = create_payload(new);
        let v = self.send(|| self.req(Method::POST, "/rest/api/3/issue").json(&body)).await?;
        v["key"].as_str().map(String::from).ok_or_else(|| BackendError::Parse("create response has no key".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_payload_should_build_rest_shapes() {
        let ch = |f: &str, to: Value| FieldChange { field: f.into(), from: Value::Null, to };
        let p = update_fields_payload(&[ch("summary", json!("s")), ch("priority", json!("P1")), ch("parent", json!("A-1")), ch("assignee", Value::Null), ch("status", json!("Done"))]).unwrap();
        assert_eq!(p, json!({"summary":"s","priority":{"name":"P1"},"parent":{"key":"A-1"},"assignee":null}));
    }

    #[test]
    fn create_payload_should_wrap_description_in_adf() {
        let mut fields = crate::domain::fields::FieldMap::new();
        fields.insert("summary".into(), json!("s"));
        fields.insert("description".into(), json!("hello"));
        fields.insert("labels".into(), json!([]));
        let p = create_payload(&NewIssue { project: "A".into(), issue_type: "Task".into(), fields });
        assert_eq!(p["fields"]["project"]["key"], "A");
        assert_eq!(p["fields"]["description"]["type"], "doc");
        assert!(p["fields"].get("labels").is_none());
    }

    #[test]
    fn link_payload_should_orient_by_direction() {
        let p = link_payload("A-1", "Blocks:out:A-2").unwrap();
        assert_eq!(p["inwardIssue"]["key"], "A-1");
        assert_eq!(p["outwardIssue"]["key"], "A-2");
    }

    #[test]
    fn debug_should_not_leak_token() {
        let b = RestBackend::new("example.atlassian.net", "me@example.com".into(), Secret::new("s3cr3t"), true);
        assert!(!format!("{b:?}").contains("s3cr3t"));
    }

    #[tokio::test]
    async fn read_only_should_block_writes() {
        let b = RestBackend::new("example.atlassian.net", "e".into(), Secret::new("t"), true);
        assert!(matches!(b.apply_changes("A-1", &[]).await, Err(BackendError::ReadOnly)));
    }
}
