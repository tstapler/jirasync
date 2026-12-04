use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::domain::batch::Allowed;
use crate::domain::error::SyncError;
use crate::domain::fields::EDITABLE;
use crate::domain::priority::PriorityPolicy;

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    #[default]
    Acli,
    Rest,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Mapping {
    pub name: String,
    pub jql: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Jira Cloud host, e.g. `example.atlassian.net` (used by the REST backend).
    pub site: Option<String>,
    #[serde(default = "d_out")]
    pub output_dir: PathBuf,
    #[serde(default)]
    pub backend: BackendKind,
    #[serde(default = "d_conc")]
    pub concurrency: usize,
    /// Fields `push` may write. Anything else changed locally is reported and skipped.
    #[serde(default = "d_allow")]
    pub write_allowlist: Vec<String>,
    /// Variant priority spelling -> canonical (`Medium: "P3 - Medium"`), applied by `push` and `apply`.
    #[serde(default)]
    pub priority_map: std::collections::BTreeMap<String, String>,
    /// Extra canonical priorities that need no mapping. With `priority_map`, unknown values refuse.
    #[serde(default)]
    pub priorities: Vec<String>,
    /// Components `apply` may set (checked per row). Empty means `apply` refuses component rows.
    #[serde(default)]
    pub allowed_components: Vec<String>,
    /// Labels `apply` may add (checked per row). Empty means `apply` refuses label rows.
    #[serde(default)]
    pub allowed_labels: Vec<String>,
    /// Project key used when creating an issue file that does not name one.
    pub default_project: Option<String>,
    /// Needed by pull/status/push only; `index` and `search` work without any.
    #[serde(default)]
    pub mappings: Vec<Mapping>,
}

fn d_out() -> PathBuf {
    PathBuf::from("jira")
}
fn d_conc() -> usize {
    6
}
fn d_allow() -> Vec<String> {
    ["summary", "description", "labels"].map(String::from).to_vec()
}

impl Config {
    pub fn parse(yaml: &str) -> Result<Self, SyncError> {
        let cfg: Config = serde_yaml::from_str(yaml).map_err(|e| SyncError::Config(e.to_string()))?;
        if cfg.concurrency == 0 {
            return Err(SyncError::Config("concurrency must be >= 1".into()));
        }
        if let Some(bad) = cfg.write_allowlist.iter().find(|f| !EDITABLE.contains(&f.as_str())) {
            return Err(SyncError::Config(format!("write_allowlist: unknown field '{bad}' (allowed: {})", EDITABLE.join(", "))));
        }
        Ok(cfg)
    }

    pub fn priority_policy(&self) -> PriorityPolicy {
        PriorityPolicy::new(self.priority_map.clone(), &self.priorities)
    }

    pub fn allowed(&self) -> Allowed {
        Allowed { components: self.allowed_components.clone(), labels: self.allowed_labels.clone(), priority: self.priority_policy() }
    }

    pub fn require_mappings(&self) -> Result<(), SyncError> {
        if self.mappings.is_empty() {
            return Err(SyncError::Config("at least one mapping is required for pull/status/push".into()));
        }
        Ok(())
    }

    /// Relative `output_dir` is resolved against the config file's directory.
    pub fn load(path: &Path) -> Result<Self, SyncError> {
        let text = std::fs::read_to_string(path).map_err(|source| SyncError::Io { path: path.to_path_buf(), source })?;
        let mut cfg = Self::parse(&text)?;
        if cfg.output_dir.is_relative() {
            let base = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            cfg.output_dir = base.join(&cfg.output_dir);
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_should_apply_defaults() {
        let c = Config::parse("mappings:\n  - {name: a, jql: 'project = X'}\n").unwrap();
        assert_eq!(c.concurrency, 6);
        assert_eq!(c.write_allowlist, ["summary", "description", "labels"]);
        assert_eq!(c.backend, BackendKind::Acli);
    }

    #[test]
    fn parse_should_reject_unknown_allowlist_field_and_unknown_keys() {
        assert!(Config::parse("mappings: [{name: a, jql: x}]\nwrite_allowlist: [bogus]\n").is_err());
        assert!(Config::parse("mappings: [{name: a, jql: x}]\nunknown_key: 1\n").is_err());
    }

    #[test]
    fn parse_should_read_priority_map_and_batch_allowlists() {
        let c = Config::parse("priority_map: {Medium: 'P3 - Medium'}\npriorities: ['P1 - Critical']\nallowed_components: [api]\nallowed_labels: [x]\n").unwrap();
        assert_eq!(c.priority_policy().normalize("Medium").unwrap(), "P3 - Medium");
        assert!(c.priority_policy().normalize("Nope").is_err());
        assert_eq!(c.allowed().components, ["api"]);
        assert!(Config::parse("site: example.atlassian.net\n").unwrap().priority_policy().normalize("Nope").is_ok());
    }

    #[test]
    fn parse_should_allow_missing_mappings_but_require_them_for_sync() {
        let c = Config::parse("site: example.atlassian.net\n").unwrap();
        assert!(c.mappings.is_empty());
        assert!(c.require_mappings().is_err());
        assert!(Config::parse("mappings: [{name: a, jql: x}]\n").unwrap().require_mappings().is_ok());
    }
}
