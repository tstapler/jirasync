//! Input side of `jirasync apply`: CSV parsing and per-value validation. Pure.

use super::fields::is_valid_key;
use super::priority::PriorityPolicy;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchField {
    Component,
    LabelsAdd,
    Priority,
    Parent,
}

impl BatchField {
    pub const COLUMNS: [&'static str; 4] = ["component", "labels_add", "priority", "parent"];

    pub fn parse(column: &str) -> Option<Self> {
        match column.trim().to_ascii_lowercase().as_str() {
            "component" => Some(Self::Component),
            "labels_add" => Some(Self::LabelsAdd),
            "priority" => Some(Self::Priority),
            "parent" => Some(Self::Parent),
            _ => None,
        }
    }

    pub fn column(self) -> &'static str {
        match self {
            Self::Component => "component",
            Self::LabelsAdd => "labels_add",
            Self::Priority => "priority",
            Self::Parent => "parent",
        }
    }

    /// The editable issue field this column writes.
    pub fn issue_field(self) -> &'static str {
        match self {
            Self::Component => "components",
            Self::LabelsAdd => "labels",
            Self::Priority => "priority",
            Self::Parent => "parent",
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct BatchInput {
    pub field: BatchField,
    pub rows: Vec<(String, String)>,
}

/// RFC 4180-style parser: quoted cells, `""` escapes, CRLF, optional BOM. Blank lines are skipped.
pub fn parse_csv(text: &str) -> Result<Vec<Vec<String>>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (mut rows, mut row, mut cell) = (vec![], vec![], String::new());
    let (mut quoted, mut in_quotes, mut chars) = (false, false, text.chars().peekable());
    let mut end_row = |row: &mut Vec<String>, cell: &mut String, quoted: &mut bool, rows: &mut Vec<Vec<String>>| {
        row.push(std::mem::take(cell));
        *quoted = false;
        let r = std::mem::take(row);
        if !(r.len() == 1 && r[0].is_empty()) {
            rows.push(r);
        }
    };
    while let Some(c) = chars.next() {
        match (c, in_quotes) {
            ('"', true) if chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            ('"', true) => in_quotes = false,
            ('"', false) if cell.is_empty() && !quoted => {
                in_quotes = true;
                quoted = true;
            }
            (',', false) => {
                row.push(std::mem::take(&mut cell));
                quoted = false;
            }
            ('\r', false) => {}
            ('\n', false) => end_row(&mut row, &mut cell, &mut quoted, &mut rows),
            (c, _) => cell.push(c),
        }
    }
    if in_quotes {
        return Err("unterminated quote in CSV".into());
    }
    if !cell.is_empty() || !row.is_empty() {
        end_row(&mut row, &mut cell, &mut quoted, &mut rows);
    }
    Ok(rows)
}

pub fn csv_line(cells: &[&str]) -> String {
    cells
        .iter()
        .map(|c| if c.contains([',', '"', '\n', '\r']) { format!("\"{}\"", c.replace('"', "\"\"")) } else { (*c).to_string() })
        .collect::<Vec<_>>()
        .join(",")
}

pub fn parse_batch(text: &str) -> Result<BatchInput, String> {
    let mut rows = parse_csv(text)?.into_iter();
    let header = rows.next().ok_or("CSV is empty")?;
    let header: Vec<String> = header.iter().map(|h| h.trim().to_ascii_lowercase()).collect();
    let usage = || format!("header must be `key` plus exactly one of: {}", BatchField::COLUMNS.join(", "));
    if header.len() != 2 {
        return Err(usage());
    }
    let key_at = header.iter().position(|h| h == "key").ok_or_else(usage)?;
    let field = BatchField::parse(&header[1 - key_at]).ok_or_else(usage)?;
    let mut out: Vec<(String, String)> = vec![];
    for (i, r) in rows.enumerate() {
        if r.len() != 2 {
            return Err(format!("row {}: expected 2 columns, found {}", i + 2, r.len()));
        }
        let (key, value) = (r[key_at].trim().to_string(), r[1 - key_at].trim().to_string());
        if out.iter().any(|(k, _)| *k == key) {
            return Err(format!("row {}: duplicate key {key}", i + 2));
        }
        out.push((key, value));
    }
    Ok(BatchInput { field, rows: out })
}

/// Config-supplied allowlists the batch values are checked against.
#[derive(Debug, Clone, Default)]
pub struct Allowed {
    pub components: Vec<String>,
    pub labels: Vec<String>,
    pub priority: PriorityPolicy,
}

/// Validate one row and return the target value(s): a single element except for `labels_add`
/// (`;`-separated). Priorities are normalized through the policy.
pub fn validate(field: BatchField, key: &str, value: &str, allowed: &Allowed) -> Result<Vec<String>, String> {
    if !is_valid_key(key) {
        return Err(format!("invalid issue key {key:?}"));
    }
    if value.is_empty() {
        return Err("empty value".into());
    }
    let listed = |allow: &[String], what: &str, v: &str| {
        if allow.iter().any(|a| a == v) { Ok(v.to_string()) } else { Err(format!("{what} '{v}' is not in the configured allowlist")) }
    };
    match field {
        BatchField::Component => Ok(vec![listed(&allowed.components, "component", value)?]),
        BatchField::LabelsAdd => value.split(';').map(str::trim).filter(|l| !l.is_empty()).map(|l| listed(&allowed.labels, "label", l)).collect(),
        BatchField::Priority => {
            if !allowed.priority.is_configured() {
                return Err("priority values need `priority_map` or `priorities` in the config".into());
            }
            allowed.priority.normalize(value).map(|p| vec![p])
        }
        BatchField::Parent if is_valid_key(value) => Ok(vec![value.to_string()]),
        BatchField::Parent => Err(format!("invalid parent key {value:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed() -> Allowed {
        Allowed {
            components: vec!["api".into()],
            labels: vec!["x".into(), "y".into()],
            priority: PriorityPolicy::new([("Medium".to_string(), "P3 - Medium".to_string())].into(), &[]),
        }
    }

    #[test]
    fn parse_csv_should_handle_quotes_crlf_and_bom() {
        let r = parse_csv("\u{feff}key,component\r\nA-1,\"a, \"\"b\"\"\"\r\n\r\nA-2,c").unwrap();
        assert_eq!(r, vec![vec!["key", "component"], vec!["A-1", "a, \"b\""], vec!["A-2", "c"]]);
        assert!(parse_csv("a,\"b").is_err());
    }

    #[test]
    fn csv_line_should_quote_when_needed_and_round_trip() {
        let l = csv_line(&["A-1", "x, \"y\""]);
        assert_eq!(parse_csv(&l).unwrap(), vec![vec!["A-1", "x, \"y\""]]);
    }

    #[test]
    fn parse_batch_should_accept_either_column_order_and_reject_bad_headers() {
        let b = parse_batch("component,key\napi,PROJ-1\n").unwrap();
        assert_eq!(b.field, BatchField::Component);
        assert_eq!(b.rows, vec![("PROJ-1".to_string(), "api".to_string())]);
        assert!(parse_batch("key,color\nPROJ-1,red\n").is_err());
        assert!(parse_batch("key,component,priority\n").is_err());
        assert!(parse_batch("key,component\nPROJ-1,a\nPROJ-1,b\n").unwrap_err().contains("duplicate"));
        assert!(parse_batch("key,component\nPROJ-1\n").is_err());
    }

    #[test]
    fn validate_should_check_keys_and_allowlists() {
        let a = allowed();
        assert_eq!(validate(BatchField::Component, "PROJ-1", "api", &a).unwrap(), ["api"]);
        assert!(validate(BatchField::Component, "PROJ-1", "web", &a).is_err());
        assert!(validate(BatchField::Component, "../x-1", "api", &a).is_err());
        assert_eq!(validate(BatchField::LabelsAdd, "PROJ-1", "x; y", &a).unwrap(), ["x", "y"]);
        assert!(validate(BatchField::LabelsAdd, "PROJ-1", "x;z", &a).is_err());
        assert_eq!(validate(BatchField::Priority, "PROJ-1", "Medium", &a).unwrap(), ["P3 - Medium"]);
        assert!(validate(BatchField::Priority, "PROJ-1", "Nope", &a).is_err());
        assert!(validate(BatchField::Priority, "PROJ-1", "Medium", &Allowed::default()).is_err());
        assert!(validate(BatchField::Parent, "PROJ-1", "PROJ-9", &a).is_ok());
        assert!(validate(BatchField::Parent, "PROJ-1", "nine", &a).is_err());
        assert!(validate(BatchField::Component, "PROJ-1", "", &a).is_err());
    }
}
