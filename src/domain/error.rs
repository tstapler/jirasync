use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("rate limited (retry after {0:?})")]
    RateLimited(Option<Duration>),
    #[error("not supported by this backend: {0}")]
    Unsupported(String),
    #[error("write refused: read-only mode is on (JIRASYNC_READ_ONLY)")]
    ReadOnly,
    #[error("command failed: {0}")]
    Command(String),
    #[error("could not parse backend response: {0}")]
    Parse(String),
    #[error("authentication problem: {0}")]
    Auth(String),
    #[error("http error: {0}")]
    Http(String),
    #[error("transient server error: {0}")]
    Transient(String),
}

#[derive(Debug, Error)]
pub enum SyncError {
    #[error(transparent)]
    Backend(#[from] BackendError),
    #[error("io error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid json in {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid issue key {0:?}")]
    InvalidKey(String),
    #[error("config error: {0}")]
    Config(String),
}
