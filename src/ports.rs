//! Ports: what the application needs from the outside world.

use serde_json::Value;

use crate::domain::changelog::ChangeEntry;
use crate::domain::error::BackendError;
use crate::domain::fields::FieldMap;
use crate::domain::links::{LinkRow, LinkSpec, rows as link_rows};

/// One field-level edit: `from` is the remote value at plan time, `to` the desired value.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldChange {
    pub field: String,
    pub from: Value,
    pub to: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewIssue {
    pub project: String,
    pub issue_type: String,
    pub fields: FieldMap,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Component {
    pub id: Option<String>,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LinkType {
    pub name: String,
    pub inward: Option<String>,
    pub outward: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Sprint {
    pub id: u64,
    pub name: String,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RankPos {
    Before(String),
    After(String),
}

fn unsupported<T>(what: &str) -> Result<T, BackendError> {
    Err(BackendError::Unsupported(format!("{what} (use the REST backend)")))
}

// Futures are only awaited from one task (buffer_unordered), so `Send` is not required.
#[allow(async_fn_in_trait)]
pub trait Backend {
    /// Keys of issues matching the JQL.
    async fn search_keys(&self, jql: &str) -> Result<Vec<String>, BackendError>;
    /// Full raw issue (`fields.*`, `issuelinks`, ...).
    async fn get_issue(&self, key: &str) -> Result<Value, BackendError>;
    /// Apply allowlisted field edits to an existing issue.
    async fn apply_changes(&self, key: &str, changes: &[FieldChange]) -> Result<(), BackendError>;
    /// Create an issue; returns the new key.
    async fn create_issue(&self, new: &NewIssue) -> Result<String, BackendError>;

    /// Every issue matching the JQL in one paged search, when the backend can return full
    /// issues from search. `None` means "search keys, then fetch each issue".
    async fn bulk_fetch(&self, _jql: &str) -> Result<Option<Vec<Value>>, BackendError> {
        Ok(None)
    }
    async fn list_components(&self, _project: &str) -> Result<Vec<Component>, BackendError> {
        unsupported("listing components")
    }
    async fn create_component(&self, _project: &str, _name: &str, _description: Option<&str>) -> Result<Component, BackendError> {
        unsupported("creating components")
    }
    async fn link_types(&self) -> Result<Vec<LinkType>, BackendError> {
        unsupported("listing link types")
    }
    async fn create_link(&self, _spec: &LinkSpec) -> Result<(), BackendError> {
        unsupported("creating links")
    }
    async fn delete_link(&self, _spec: &LinkSpec) -> Result<(), BackendError> {
        unsupported("deleting links")
    }
    /// Links on `key` as stored on that issue (read back via the full issue, not `link list`).
    async fn list_links(&self, key: &str) -> Result<Vec<LinkRow>, BackendError> {
        Ok(link_rows(&self.get_issue(key).await?))
    }
    async fn rank(&self, _key: &str, _pos: &RankPos) -> Result<(), BackendError> {
        unsupported("ranking (Agile API)")
    }
    async fn list_sprints(&self, _board: u64) -> Result<Vec<Sprint>, BackendError> {
        unsupported("listing sprints (Agile API)")
    }
    async fn add_to_sprint(&self, _sprint: u64, _keys: &[String]) -> Result<(), BackendError> {
        unsupported("adding to a sprint (Agile API)")
    }
    async fn changelog(&self, _key: &str) -> Result<Vec<ChangeEntry>, BackendError> {
        unsupported("reading changelogs")
    }
}

/// One HTTP GET returning status and parsed JSON body (`Null` when not JSON).
/// Seam so `auth check` is testable without a network.
#[allow(async_fn_in_trait)]
pub trait HttpGet {
    async fn get_json(&self, url: &str) -> Result<(u16, Value), BackendError>;
}

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Seam for process execution so the acli adapter is testable without the binary.
#[allow(async_fn_in_trait)]
pub trait CommandRunner {
    async fn run(&self, program: &str, args: &[String]) -> Result<CmdOutput, BackendError>;
}
