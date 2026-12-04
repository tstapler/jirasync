//! `jirasync auth check`: validate token shape, then prove it with `GET /myself`.
//! The token is never part of any value returned or printed here.

use crate::adapters::rest_payload::{cloud_id_from_tenant_info, gateway_base, site_base};
use crate::domain::token::TokenShape;
use crate::ports::HttpGet;

#[derive(Debug, PartialEq)]
pub struct AuthReport {
    /// `site` or `gateway` (api.atlassian.com/ex/jira/<cloudId>).
    pub route: &'static str,
    pub display_name: String,
    pub warnings: Vec<String>,
}

fn who(v: &serde_json::Value) -> Option<String> {
    v["displayName"].as_str().map(String::from)
}

/// Try the site URL; on 401 look up the cloudId at `/_edge/tenant_info` and retry via the gateway.
/// `Err` carries an actionable message.
pub async fn check<H: HttpGet>(http: &H, site: &str, shape: &TokenShape) -> Result<AuthReport, String> {
    let warnings = shape.warnings();
    let hint = || if warnings.is_empty() { String::new() } else { format!(" Token shape problems: {}", warnings.join("; ")) };
    let base = site_base(site);
    let (status, body) = http.get_json(&format!("{base}/rest/api/3/myself")).await.map_err(|e| format!("cannot reach {site}: {e}"))?;
    if status == 200 {
        return Ok(AuthReport { route: "site", display_name: who(&body).unwrap_or_else(|| "(no displayName)".into()), warnings });
    }
    if status != 401 {
        return Err(format!("GET /myself on the site URL returned HTTP {status}; check `site` ({site}) and network access."));
    }
    let (ts, tenant) = http.get_json(&format!("{base}/_edge/tenant_info")).await.map_err(|e| format!("site URL returned 401 and tenant lookup failed: {e}"))?;
    let Some(cloud_id) = (ts == 200).then(|| cloud_id_from_tenant_info(&tenant)).flatten() else {
        return Err(format!("site URL returned 401 and /_edge/tenant_info gave no cloudId (HTTP {ts}). Check the token and JIRA_EMAIL.{}", hint()));
    };
    let (gs, gbody) = http.get_json(&format!("{}/rest/api/3/myself", gateway_base(&cloud_id))).await.map_err(|e| format!("gateway request failed: {e}"))?;
    match gs {
        200 => Ok(AuthReport { route: "gateway", display_name: who(&gbody).unwrap_or_else(|| "(no displayName)".into()), warnings }),
        401 => Err(format!("401 on both the site URL and the api.atlassian.com gateway: the token is wrong, expired, truncated, or does not belong to JIRA_EMAIL.{}", hint())),
        other => Err(format!("gateway /myself returned HTTP {other}.{}", hint())),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use serde_json::{Value, json};

    use super::*;
    use crate::domain::error::BackendError;

    struct Fake {
        routes: Vec<(&'static str, u16, Value)>,
        seen: RefCell<Vec<String>>,
    }
    impl HttpGet for Fake {
        async fn get_json(&self, url: &str) -> Result<(u16, Value), BackendError> {
            self.seen.borrow_mut().push(url.to_string());
            Ok(self.routes.iter().find(|(u, _, _)| *u == url).map_or((404, Value::Null), |(_, s, b)| (*s, b.clone())))
        }
    }

    fn fake(routes: Vec<(&'static str, u16, Value)>) -> Fake {
        Fake { routes, seen: RefCell::new(vec![]) }
    }

    const SITE: &str = "https://example.atlassian.net/rest/api/3/myself";
    const TENANT: &str = "https://example.atlassian.net/_edge/tenant_info";
    const GATEWAY: &str = "https://api.atlassian.com/ex/jira/cid-1/rest/api/3/myself";

    fn shape(len: usize) -> TokenShape {
        TokenShape::of(&"A".repeat(len))
    }

    #[tokio::test]
    async fn check_should_use_site_url_When_it_answers_200() {
        let f = fake(vec![(SITE, 200, json!({"displayName":"Alice"}))]);
        let r = check(&f, "example.atlassian.net", &shape(192)).await.unwrap();
        assert_eq!((r.route, r.display_name.as_str()), ("site", "Alice"));
        assert_eq!(f.seen.borrow().len(), 1);
    }

    #[tokio::test]
    async fn check_should_fall_back_to_gateway_When_site_returns_401() {
        let f = fake(vec![(SITE, 401, Value::Null), (TENANT, 200, json!({"cloudId":"cid-1"})), (GATEWAY, 200, json!({"displayName":"Alice"}))]);
        let r = check(&f, "example.atlassian.net", &shape(192)).await.unwrap();
        assert_eq!(r.route, "gateway");
    }

    #[tokio::test]
    async fn check_should_explain_truncation_When_both_routes_return_401() {
        let f = fake(vec![(SITE, 401, Value::Null), (TENANT, 200, json!({"cloudId":"cid-1"})), (GATEWAY, 401, Value::Null)]);
        let e = check(&f, "example.atlassian.net", &shape(128)).await.unwrap_err();
        assert!(e.contains("both the site URL and the api.atlassian.com gateway"), "{e}");
        assert!(e.contains("truncated"), "{e}");
    }

    #[tokio::test]
    async fn check_should_not_fall_back_When_status_is_not_401() {
        let f = fake(vec![(SITE, 503, Value::Null)]);
        assert!(check(&f, "example.atlassian.net", &shape(192)).await.unwrap_err().contains("503"));
        assert_eq!(f.seen.borrow().len(), 1);
    }

    #[tokio::test]
    async fn check_should_fail_When_tenant_info_has_no_cloud_id() {
        let f = fake(vec![(SITE, 401, Value::Null), (TENANT, 200, json!({}))]);
        assert!(check(&f, "example.atlassian.net", &shape(192)).await.unwrap_err().contains("no cloudId"));
    }
}
