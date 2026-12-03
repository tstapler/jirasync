//! Ports: what the application needs from the outside world.

use serde_json::Value;

use crate::domain::error::BackendError;
use crate::domain::fields::FieldMap;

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
