//! Jira Cloud REST v3 + Agile backend (feature `rest`). Request shaping lives in
//! `rest_payload` and is unit-tested without a network; the HTTP calls here have been
//! exercised against a real site only for read-only requests (see FINDINGS.md).

use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};

use super::rest_payload::*;
use super::retry::{RetryPolicy, with_retry};
use super::secret::Secret;
use crate::domain::changelog::{ChangeEntry, parse_histories};
use crate::domain::error::BackendError;
use crate::domain::links::{LinkSpec, find_link_id};
use crate::ports::{Backend, Component, FieldChange, HttpGet, LinkType, NewIssue, RankPos, Sprint};

pub use super::rest_payload::{create_payload, link_payload, update_fields_payload};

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

impl RestBackend {
    pub fn new(site: &str, email: String, token: Secret, read_only: bool) -> Self {
        Self { client: Client::new(), base: site_base(site), email, token, read_only, retry: RetryPolicy::default() }
    }

    /// Talk to a different root, e.g. `gateway_base(cloud_id)` when the site URL answers 401.
    pub fn with_base(mut self, base: String) -> Self {
        self.base = base;
        self
    }

    fn req(&self, m: Method, path: &str) -> RequestBuilder {
        self.client.request(m, format!("{}{path}", self.base)).basic_auth(&self.email, Some(self.token.expose()))
    }

    fn writable(&self) -> Result<(), BackendError> {
        if self.read_only { Err(BackendError::ReadOnly) } else { Ok(()) }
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
            if status.is_server_error() {
                return Err(BackendError::Transient(format!("HTTP {status}: {}", text.chars().take(200).collect::<String>())));
            }
            if !status.is_success() {
                return Err(BackendError::Http(format!("HTTP {status}: {}", text.chars().take(300).collect::<String>())));
            }
            if text.is_empty() { Ok(Value::Null) } else { serde_json::from_str(&text).map_err(|e| BackendError::Parse(e.to_string())) }
        })
        .await
    }

    async fn search_page(&self, jql: &str, fields: &[&str], max: u32, token: Option<String>) -> Result<Value, BackendError> {
        let body = search_body(jql, fields, max, token.as_deref());
        self.send(|| self.req(Method::POST, "/rest/api/3/search/jql").json(&body)).await
    }
}

impl HttpGet for RestBackend {
    async fn get_json(&self, url: &str) -> Result<(u16, Value), BackendError> {
        let resp = self.client.get(url).basic_auth(&self.email, Some(self.token.expose())).send().await.map_err(|e| BackendError::Http(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| BackendError::Http(e.to_string()))?;
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
    }
}

impl Backend for RestBackend {
    async fn search_keys(&self, jql: &str) -> Result<Vec<String>, BackendError> {
        let issues = collect_pages(|t| self.search_page(jql, &["summary"], 100, t)).await?;
        Ok(issues.iter().filter_map(|i| i["key"].as_str().map(String::from)).collect())
    }

    async fn bulk_fetch(&self, jql: &str) -> Result<Option<Vec<Value>>, BackendError> {
        // `*all` returns the same raw shape as GET /issue/{key}?fields=*all, 100 issues per call.
        Ok(Some(collect_pages(|t| self.search_page(jql, &["*all"], 100, t)).await?))
    }

    async fn get_issue(&self, key: &str) -> Result<Value, BackendError> {
        self.send(|| self.req(Method::GET, &format!("/rest/api/3/issue/{key}")).query(&[("fields", "*all")])).await
    }

    async fn apply_changes(&self, key: &str, changes: &[FieldChange]) -> Result<(), BackendError> {
        self.writable()?;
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
                    let strs = |v: &Value| -> Vec<String> { v.as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect() };
                    let (from, to) = (strs(&c.from), strs(&c.to));
                    for l in to.iter().filter(|l| !from.contains(l)) {
                        let spec = LinkSpec::from_normalized(key, l).ok_or_else(|| BackendError::Parse(format!("bad link {l}")))?;
                        self.create_link(&spec).await?;
                    }
                    for l in from.iter().filter(|l| !to.contains(l)) {
                        let spec = LinkSpec::from_normalized(key, l).ok_or_else(|| BackendError::Parse(format!("bad link {l}")))?;
                        self.delete_link(&spec).await?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn create_issue(&self, new: &NewIssue) -> Result<String, BackendError> {
        self.writable()?;
        let body = create_payload(new);
        let v = self.send(|| self.req(Method::POST, "/rest/api/3/issue").json(&body)).await?;
        v["key"].as_str().map(String::from).ok_or_else(|| BackendError::Parse("create response has no key".into()))
    }

    async fn list_components(&self, project: &str) -> Result<Vec<Component>, BackendError> {
        let v = self.send(|| self.req(Method::GET, &format!("/rest/api/3/project/{project}/components"))).await?;
        Ok(v.as_array().into_iter().flatten().filter_map(parse_component).collect())
    }

    async fn create_component(&self, project: &str, name: &str, description: Option<&str>) -> Result<Component, BackendError> {
        self.writable()?;
        let body = component_payload(project, name, description);
        let v = self.send(|| self.req(Method::POST, "/rest/api/3/component").json(&body)).await?;
        parse_component(&v).ok_or_else(|| BackendError::Parse("component response has no name".into()))
    }

    async fn link_types(&self) -> Result<Vec<LinkType>, BackendError> {
        Ok(parse_link_types(&self.send(|| self.req(Method::GET, "/rest/api/3/issueLinkType")).await?))
    }

    async fn create_link(&self, spec: &LinkSpec) -> Result<(), BackendError> {
        self.writable()?;
        let body = link_spec_payload(spec);
        self.send(|| self.req(Method::POST, "/rest/api/3/issueLink").json(&body)).await?;
        Ok(())
    }

    async fn delete_link(&self, spec: &LinkSpec) -> Result<(), BackendError> {
        self.writable()?;
        let raw = self.get_issue(&spec.inn).await?;
        let id = find_link_id(&raw, spec).ok_or_else(|| BackendError::Command(format!("no {} link from {} to {} to delete", spec.link_type, spec.out, spec.inn)))?;
        self.send(|| self.req(Method::DELETE, &format!("/rest/api/3/issueLink/{id}"))).await?;
        Ok(())
    }

    async fn rank(&self, key: &str, pos: &RankPos) -> Result<(), BackendError> {
        self.writable()?;
        let body = rank_payload(key, pos);
        self.send(|| self.req(Method::PUT, "/rest/agile/1.0/issue/rank").json(&body)).await?;
        Ok(())
    }

    async fn list_sprints(&self, board: u64) -> Result<Vec<Sprint>, BackendError> {
        let (mut out, mut start) = (vec![], 0usize);
        loop {
            let v = self
                .send(|| self.req(Method::GET, &format!("/rest/agile/1.0/board/{board}/sprint")).query(&[("startAt", start.to_string()), ("maxResults", "50".into())]))
                .await?;
            let page = parse_sprints(&v);
            start += v["values"].as_array().map_or(0, Vec::len);
            let empty = page.is_empty();
            out.extend(page);
            if v["isLast"].as_bool() != Some(false) || empty {
                return Ok(out);
            }
        }
    }

    async fn add_to_sprint(&self, sprint: u64, keys: &[String]) -> Result<(), BackendError> {
        self.writable()?;
        for body in sprint_issue_payloads(keys) {
            self.send(|| self.req(Method::POST, &format!("/rest/agile/1.0/sprint/{sprint}/issue")).json(&body)).await?;
        }
        Ok(())
    }

    async fn changelog(&self, key: &str) -> Result<Vec<ChangeEntry>, BackendError> {
        let (mut out, mut start) = (vec![], 0usize);
        loop {
            let v = self
                .send(|| self.req(Method::GET, &format!("/rest/api/3/issue/{key}/changelog")).query(&[("startAt", start.to_string()), ("maxResults", "100".into())]))
                .await?;
            let n = v["values"].as_array().map_or(0, Vec::len);
            out.extend(parse_histories(&v["values"]));
            start += n;
            if v["isLast"].as_bool() != Some(false) || n == 0 {
                return Ok(out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_should_not_leak_token() {
        let b = RestBackend::new("example.atlassian.net", "me@example.com".into(), Secret::new("s3cr3t"), true);
        assert!(!format!("{b:?}").contains("s3cr3t"));
    }

    #[tokio::test]
    async fn read_only_should_block_every_write_path() {
        let b = RestBackend::new("example.atlassian.net", "e".into(), Secret::new("t"), true);
        assert!(matches!(b.apply_changes("A-1", &[]).await, Err(BackendError::ReadOnly)));
        assert!(matches!(b.create_component("A", "x", None).await, Err(BackendError::ReadOnly)));
        assert!(matches!(b.rank("A-1", &RankPos::Before("A-2".into())).await, Err(BackendError::ReadOnly)));
        assert!(matches!(b.add_to_sprint(1, &["A-1".into()]).await, Err(BackendError::ReadOnly)));
        let spec = LinkSpec { link_type: "Blocks".into(), out: "A-1".into(), inn: "A-2".into() };
        assert!(matches!(b.create_link(&spec).await, Err(BackendError::ReadOnly)));
        assert!(matches!(b.delete_link(&spec).await, Err(BackendError::ReadOnly)));
    }
}
