//! Priority spelling normalization (FINDINGS.md entry 7).

use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PriorityPolicy {
    map: BTreeMap<String, String>,
    canonical: BTreeSet<String>,
}

impl PriorityPolicy {
    /// `map`: variant spelling -> canonical. `extra`: canonical values that need no mapping.
    pub fn new(map: BTreeMap<String, String>, extra: &[String]) -> Self {
        let canonical = map.values().chain(extra.iter()).cloned().collect();
        Self { map, canonical }
    }

    /// With no map and no list configured, priorities pass through unchanged.
    pub fn is_configured(&self) -> bool {
        !self.canonical.is_empty()
    }

    pub fn canonical(&self) -> impl Iterator<Item = &String> {
        self.canonical.iter()
    }

    pub fn normalize(&self, value: &str) -> Result<String, String> {
        if !self.is_configured() {
            return Ok(value.to_string());
        }
        let v = value.trim();
        if let Some(c) = self.map.get(v) {
            return Ok(c.clone());
        }
        if self.canonical.contains(v) {
            return Ok(v.to_string());
        }
        Err(format!("unknown priority '{v}' (known: {})", self.canonical.iter().cloned().collect::<Vec<_>>().join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> PriorityPolicy {
        PriorityPolicy::new([("Medium".to_string(), "P3 - Medium".to_string())].into(), &["P1 - Critical".to_string()])
    }

    #[test]
    fn normalize_should_map_variants_and_keep_canonical() {
        assert_eq!(policy().normalize("Medium").unwrap(), "P3 - Medium");
        assert_eq!(policy().normalize("P3 - Medium").unwrap(), "P3 - Medium");
        assert_eq!(policy().normalize("P1 - Critical").unwrap(), "P1 - Critical");
    }

    #[test]
    fn normalize_should_refuse_unknown_When_policy_configured() {
        assert!(policy().normalize("Urgent").unwrap_err().contains("unknown priority"));
    }

    #[test]
    fn normalize_should_pass_through_When_unconfigured() {
        assert_eq!(PriorityPolicy::default().normalize("Anything").unwrap(), "Anything");
    }
}
