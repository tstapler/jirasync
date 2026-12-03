//! API-token handling. The token never appears in Debug/Display output.

use std::fmt;
use std::process::Command;

use crate::domain::error::BackendError;

pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Token from `JIRA_API_TOKEN`, else the macOS keychain item `jirasync` (account = email).
pub fn load_token(email: &str) -> Result<Secret, BackendError> {
    if let Ok(t) = std::env::var("JIRA_API_TOKEN")
        && !t.trim().is_empty() {
            return Ok(Secret::new(t.trim()));
        }
    if cfg!(target_os = "macos") {
        let out = Command::new("security").args(["find-generic-password", "-s", "jirasync", "-a", email, "-w"]).output();
        if let Ok(o) = out
            && o.status.success() {
                return Ok(Secret::new(String::from_utf8_lossy(&o.stdout).trim()));
            }
    }
    Err(BackendError::Auth("set JIRA_API_TOKEN or add a keychain item (service 'jirasync')".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_should_redact_token() {
        let s = Secret::new("hunter2");
        assert!(!format!("{s:?}").contains("hunter2"));
        assert_eq!(s.expose(), "hunter2");
    }
}
