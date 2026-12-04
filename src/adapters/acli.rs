//! v0 backend: shells out to the authenticated Atlassian CLI (`acli jira workitem ...`).

use std::path::PathBuf;

use serde_json::{Value, json};

use super::retry::{RetryPolicy, with_retry};
use crate::domain::error::BackendError;
use crate::domain::fields::parse_link;
use crate::domain::links::{LinkSpec, find_link_id};
use crate::ports::{Backend, CmdOutput, CommandRunner, FieldChange, LinkType, NewIssue};

pub struct TokioRunner;

impl CommandRunner for TokioRunner {
    async fn run(&self, program: &str, args: &[String]) -> Result<CmdOutput, BackendError> {
        let out = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .map_err(|e| BackendError::Command(format!("cannot run {program}: {e}")))?;
        Ok(CmdOutput {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

pub struct AcliBackend<R: CommandRunner> {
    runner: R,
    program: String,
    read_only: bool,
    scratch: PathBuf,
    retry: RetryPolicy,
}

impl AcliBackend<TokioRunner> {
    /// `scratch` receives short-lived JSON/ADF files passed to acli.
    pub fn new(read_only: bool, scratch: PathBuf) -> Self {
        Self::with_runner(TokioRunner, "acli".into(), read_only, scratch)
    }
}

/// An acli invocation plus any scratch files it needs written first.
#[derive(Debug, PartialEq)]
pub struct Invocation {
    pub args: Vec<String>,
    pub files: Vec<(PathBuf, String)>,
}

fn args(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// Translate field changes into acli calls. Fails up front, before any call is made,
/// for fields acli cannot write so a push is never half-applied by design.
pub fn build_invocations(key: &str, changes: &[FieldChange], scratch: &std::path::Path) -> Result<Vec<Invocation>, BackendError> {
    let mut edit = args(&["jira", "workitem", "edit", "--key", key, "--yes"]);
    let mut files = vec![];
    let mut edits = 0;
    let mut after = vec![];
    for c in changes {
        match c.field.as_str() {
            "summary" => {
                edit.extend(args(&["--summary", c.to.as_str().unwrap_or_default()]));
                edits += 1;
            }
            "description" => {
                match &c.to {
                    Value::String(s) => edit.extend(args(&["--description", s])),
                    Value::Null => return Err(BackendError::Unsupported("clearing description via acli".into())),
                    adf => {
                        let path = scratch.join(format!("description-{key}.json"));
                        edit.extend(args(&["--description-file", &path.to_string_lossy()]));
                        files.push((path, adf.to_string()));
                    }
                }
                edits += 1;
            }
            "labels" => {
                let (from, to) = (strings(&c.from), strings(&c.to));
                let add: Vec<_> = to.iter().filter(|l| !from.contains(l)).cloned().collect();
                let rem: Vec<_> = from.iter().filter(|l| !to.contains(l)).cloned().collect();
                if !add.is_empty() {
                    edit.extend(args(&["--labels", &add.join(",")]));
                }
                if !rem.is_empty() {
                    edit.extend(args(&["--remove-labels", &rem.join(",")]));
                }
                edits += 1;
            }
            "assignee" => {
                match c.to.as_str() {
                    Some(a) => edit.extend(args(&["--assignee", a])),
                    None => edit.push("--remove-assignee".into()),
                }
                edits += 1;
            }
            "status" => after.push(Invocation {
                args: args(&["jira", "workitem", "transition", "--key", key, "--status", c.to.as_str().unwrap_or_default(), "--yes"]),
                files: vec![],
            }),
            "links" => {
                let (from, to) = (strings(&c.from), strings(&c.to));
                if from.iter().any(|l| !to.contains(l)) {
                    // `AcliBackend::apply_changes` deletes removed links (by id) before calling this.
                    return Err(BackendError::Unsupported("removing issue links without link ids".into()));
                }
                // Verified direction (FINDINGS.md 4): "T:out:K" on this issue => --in this --out K.
                for l in to.iter().filter(|l| !from.contains(l)) {
                    let (ty, dir, other) = parse_link(l).ok_or_else(|| BackendError::Parse(format!("bad link {l}")))?;
                    let (out, inn) = if dir == "out" { (other, key) } else { (key, other) };
                    after.push(Invocation { args: link_create_args(&LinkSpec { link_type: ty.into(), out: out.into(), inn: inn.into() }), files: vec![] });
                }
            }
            other => return Err(BackendError::Unsupported(format!("writing '{other}' via acli (use the REST backend)"))),
        }
    }
    let mut out = vec![];
    if edits > 0 {
        out.push(Invocation { args: edit, files });
    }
    out.extend(after);
    Ok(out)
}

pub fn link_create_args(spec: &LinkSpec) -> Vec<String> {
    args(&["jira", "workitem", "link", "create", "--out", &spec.out, "--in", &spec.inn, "--type", &spec.link_type, "--yes"])
}

/// `acli ... link type` prints a header, a blank line, then one type name per line.
pub fn parse_link_types(out: &str) -> Vec<LinkType> {
    out.lines()
        .skip_while(|l| !l.trim().is_empty())
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|name| LinkType { name: name.to_string(), inward: None, outward: None })
        .collect()
}

/// The change with removals dropped (`from` limited to what stays), leaving only additions.
fn keep_additions(c: &FieldChange) -> FieldChange {
    let to = strings(&c.to);
    let kept: Vec<String> = strings(&c.from).into_iter().filter(|l| to.contains(l)).collect();
    FieldChange { field: c.field.clone(), from: json!(kept), to: c.to.clone() }
}

pub fn build_create(new: &NewIssue, scratch: &std::path::Path) -> Result<Invocation, BackendError> {
    if new.fields.get("priority").is_some_and(|p| !p.is_null()) {
        return Err(BackendError::Unsupported("setting priority at create via acli".into()));
    }
    if new.fields.get("components").is_some_and(|c| c.as_array().is_some_and(|a| !a.is_empty())) {
        return Err(BackendError::Unsupported("setting components at create via acli".into()));
    }
    let mut body = json!({
        "projectKey": new.project,
        "type": new.issue_type,
        "summary": new.fields.get("summary").cloned().unwrap_or(json!("")),
    });
    if let Some(d) = new.fields.get("description").filter(|d| !d.is_null()) {
        body["description"] = match d {
            Value::String(s) => crate::domain::fields::text_to_adf(s),
            adf => adf.clone(),
        };
    }
    if let Some(l) = new.fields.get("labels").filter(|l| l.as_array().is_some_and(|a| !a.is_empty())) {
        body["labels"] = l.clone();
    }
    if let Some(p) = new.fields.get("parent").and_then(Value::as_str) {
        body["parentIssueId"] = json!(p);
    }
    if let Some(a) = new.fields.get("assignee").and_then(Value::as_str) {
        body["assignee"] = json!(a);
    }
    let path = scratch.join(format!("create-{}.json", std::process::id()));
    Ok(Invocation { args: args(&["jira", "workitem", "create", "--from-json", &path.to_string_lossy(), "--json"]), files: vec![(path, body.to_string())] })
}

/// First `ABC-123`-shaped token in the output (acli's create output is JSON with `key`).
pub fn find_key(out: &str) -> Option<String> {
    if let Ok(v) = serde_json::from_str::<Value>(out)
        && let Some(k) = v["key"].as_str() {
            return Some(k.to_string());
        }
    out.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).find(|t| crate::domain::fields::is_valid_key(t)).map(String::from)
}

impl<R: CommandRunner> AcliBackend<R> {
    pub fn with_runner(runner: R, program: String, read_only: bool, scratch: PathBuf) -> Self {
        Self { runner, program, read_only, scratch, retry: RetryPolicy::default() }
    }

    pub fn with_retry_policy(mut self, p: RetryPolicy) -> Self {
        self.retry = p;
        self
    }

    async fn exec(&self, args: Vec<String>) -> Result<String, BackendError> {
        with_retry(self.retry, || async {
            let out = self.runner.run(&self.program, &args).await?;
            if out.success {
                return Ok(out.stdout);
            }
            let msg = format!("{}{}", out.stderr, out.stdout);
            let low = msg.to_lowercase();
            if low.contains("429") || low.contains("rate limit") || low.contains("too many requests") {
                return Err(BackendError::RateLimited(None));
            }
            let first: String = msg.trim().chars().take(400).collect();
            Err(BackendError::Command(format!("acli {}: {first}", args.iter().take(3).cloned().collect::<Vec<_>>().join(" "))))
        })
        .await
    }

    async fn run_invocation(&self, inv: Invocation) -> Result<String, BackendError> {
        for (p, content) in &inv.files {
            std::fs::create_dir_all(&self.scratch).map_err(|e| BackendError::Command(e.to_string()))?;
            std::fs::write(p, content).map_err(|e| BackendError::Command(format!("write {}: {e}", p.display())))?;
        }
        let r = self.exec(inv.args).await;
        for (p, _) in &inv.files {
            let _ = std::fs::remove_file(p);
        }
        r
    }
}

impl<R: CommandRunner> Backend for AcliBackend<R> {
    async fn search_keys(&self, jql: &str) -> Result<Vec<String>, BackendError> {
        let out = self.exec(args(&["jira", "workitem", "search", "--jql", jql, "--paginate", "--json", "--fields", "summary"])).await?;
        if out.trim().is_empty() {
            return Ok(vec![]);
        }
        let v: Value = serde_json::from_str(&out).map_err(|e| BackendError::Parse(format!("search output: {e}")))?;
        let arr = v.as_array().ok_or_else(|| BackendError::Parse("search output is not an array".into()))?;
        Ok(arr.iter().filter_map(|i| i["key"].as_str().map(String::from)).collect())
    }

    async fn get_issue(&self, key: &str) -> Result<Value, BackendError> {
        let out = self.exec(args(&["jira", "workitem", "view", key, "--fields", "*all", "--json"])).await?;
        serde_json::from_str(&out).map_err(|e| BackendError::Parse(format!("view {key}: {e}")))
    }

    async fn apply_changes(&self, key: &str, changes: &[FieldChange]) -> Result<(), BackendError> {
        if self.read_only {
            return Err(BackendError::ReadOnly);
        }
        // Validate everything first so a refusal happens before any link is deleted.
        let kept: Vec<FieldChange> = changes.iter().map(|c| if c.field == "links" { keep_additions(c) } else { c.clone() }).collect();
        let invs = build_invocations(key, &kept, &self.scratch)?;
        for c in changes.iter().filter(|c| c.field == "links") {
            let to = strings(&c.to);
            for l in strings(&c.from).iter().filter(|l| !to.contains(l)) {
                let spec = LinkSpec::from_normalized(key, l).ok_or_else(|| BackendError::Parse(format!("bad link {l}")))?;
                self.delete_link(&spec).await?;
            }
        }
        for inv in invs {
            self.run_invocation(inv).await?;
        }
        Ok(())
    }

    async fn link_types(&self) -> Result<Vec<LinkType>, BackendError> {
        Ok(parse_link_types(&self.exec(args(&["jira", "workitem", "link", "type"])).await?))
    }

    async fn create_link(&self, spec: &LinkSpec) -> Result<(), BackendError> {
        if self.read_only {
            return Err(BackendError::ReadOnly);
        }
        self.exec(link_create_args(spec)).await.map(|_| ())
    }

    async fn delete_link(&self, spec: &LinkSpec) -> Result<(), BackendError> {
        if self.read_only {
            return Err(BackendError::ReadOnly);
        }
        let raw = self.get_issue(&spec.inn).await?;
        let id = find_link_id(&raw, spec).ok_or_else(|| BackendError::Command(format!("no {} link from {} to {} to delete", spec.link_type, spec.out, spec.inn)))?;
        self.exec(args(&["jira", "workitem", "link", "delete", "--id", &id])).await.map(|_| ())
    }

    async fn create_issue(&self, new: &NewIssue) -> Result<String, BackendError> {
        if self.read_only {
            return Err(BackendError::ReadOnly);
        }
        let inv = build_create(new, &self.scratch)?;
        let out = self.run_invocation(inv).await?;
        find_key(&out).ok_or_else(|| BackendError::Parse(format!("no key in create output: {}", out.chars().take(200).collect::<String>())))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::Path;

    use super::*;

    fn ch(field: &str, from: Value, to: Value) -> FieldChange {
        FieldChange { field: field.into(), from, to }
    }

    #[test]
    fn build_invocations_should_merge_edit_flags_and_split_transition() {
        let invs = build_invocations(
            "A-1",
            &[ch("summary", json!("a"), json!("b")), ch("labels", json!(["x", "y"]), json!(["y", "z"])), ch("status", json!("To Do"), json!("Done"))],
            Path::new("/tmp/s"),
        )
        .unwrap();
        assert_eq!(invs.len(), 2);
        assert_eq!(invs[0].args, args(&["jira", "workitem", "edit", "--key", "A-1", "--yes", "--summary", "b", "--labels", "z", "--remove-labels", "x"]));
        assert_eq!(invs[1].args, args(&["jira", "workitem", "transition", "--key", "A-1", "--status", "Done", "--yes"]));
    }

    #[test]
    fn build_invocations_should_use_description_file_for_adf() {
        let invs = build_invocations("A-1", &[ch("description", Value::Null, json!({"type":"doc"}))], Path::new("/tmp/s")).unwrap();
        assert!(invs[0].args.contains(&"--description-file".to_string()));
        assert_eq!(invs[0].files.len(), 1);
    }

    #[test]
    fn build_invocations_should_reject_fields_acli_cannot_write() {
        for f in ["parent", "priority"] {
            let e = build_invocations("A-1", &[ch(f, Value::Null, json!("x"))], Path::new("/tmp")).unwrap_err();
            assert!(matches!(e, BackendError::Unsupported(_)), "{f}");
        }
        let e = build_invocations("A-1", &[ch("links", json!(["Blocks:out:A-2"]), json!([]))], Path::new("/tmp")).unwrap_err();
        assert!(matches!(e, BackendError::Unsupported(_)));
    }

    #[test]
    fn build_invocations_should_create_links() {
        let invs = build_invocations("A-1", &[ch("links", json!([]), json!(["Blocks:out:A-2"]))], Path::new("/tmp")).unwrap();
        assert_eq!(invs[0].args, args(&["jira", "workitem", "link", "create", "--out", "A-2", "--in", "A-1", "--type", "Blocks", "--yes"]));
    }

    #[test]
    fn find_key_should_read_json_or_scan_text() {
        assert_eq!(find_key(r#"{"key":"A-7"}"#).as_deref(), Some("A-7"));
        assert_eq!(find_key("Work item A-8 created").as_deref(), Some("A-8"));
        assert_eq!(find_key("nothing"), None);
    }

    struct Fake {
        calls: RefCell<Vec<Vec<String>>>,
        replies: RefCell<Vec<CmdOutput>>,
    }
    impl CommandRunner for Fake {
        async fn run(&self, _p: &str, a: &[String]) -> Result<CmdOutput, BackendError> {
            self.calls.borrow_mut().push(a.to_vec());
            Ok(self.replies.borrow_mut().remove(0))
        }
    }
    fn ok(s: &str) -> CmdOutput {
        CmdOutput { success: true, stdout: s.into(), stderr: String::new() }
    }

    fn backend(replies: Vec<CmdOutput>, read_only: bool) -> AcliBackend<Fake> {
        AcliBackend::with_runner(Fake { calls: RefCell::new(vec![]), replies: RefCell::new(replies) }, "acli".into(), read_only, std::env::temp_dir().join("jirasync-test"))
            .with_retry_policy(RetryPolicy { max_attempts: 3, base: std::time::Duration::from_millis(1), max_delay: std::time::Duration::from_millis(2) })
    }

    #[tokio::test]
    async fn read_only_guard_should_refuse_writes_without_running_anything() {
        let b = backend(vec![], true);
        let r = b.apply_changes("A-1", &[ch("summary", json!("a"), json!("b"))]).await;
        assert!(matches!(r, Err(BackendError::ReadOnly)));
        assert!(b.runner.calls.borrow().is_empty());
        let n = NewIssue { project: "A".into(), issue_type: "Task".into(), fields: Default::default() };
        assert!(matches!(b.create_issue(&n).await, Err(BackendError::ReadOnly)));
    }

    #[tokio::test]
    async fn exec_should_retry_When_stderr_mentions_429() {
        let limited = CmdOutput { success: false, stdout: String::new(), stderr: "HTTP 429 Too Many Requests".into() };
        let b = backend(vec![limited, ok(r#"[{"key":"A-1"},{"key":"A-2"}]"#)], false);
        assert_eq!(b.search_keys("project = A").await.unwrap(), vec!["A-1", "A-2"]);
        assert_eq!(b.runner.calls.borrow().len(), 2);
    }

    #[test]
    fn parse_link_types_should_skip_header_and_blank_line() {
        let t = parse_link_types("\u{2713} Available work item link types:\n\nBlocks\nDuplicate\n");
        assert_eq!(t.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["Blocks", "Duplicate"]);
    }

    #[test]
    fn build_create_should_refuse_components_acli_cannot_set() {
        let mut n = NewIssue { project: "A".into(), issue_type: "Task".into(), fields: Default::default() };
        n.fields.insert("summary".into(), json!("s"));
        n.fields.insert("components".into(), json!(["api"]));
        assert!(matches!(build_create(&n, Path::new("/tmp")), Err(BackendError::Unsupported(_))));
        n.fields.insert("components".into(), json!([]));
        assert!(build_create(&n, Path::new("/tmp")).is_ok());
    }

    #[test]
    fn build_invocations_should_refuse_components() {
        let e = build_invocations("A-1", &[ch("components", json!([]), json!(["api"]))], Path::new("/tmp")).unwrap_err();
        assert!(matches!(e, BackendError::Unsupported(_)));
    }

    #[tokio::test]
    async fn apply_changes_should_delete_removed_links_by_id_and_create_added_ones() {
        let view = r#"{"key":"A-1","fields":{"issuelinks":[{"id":"77","type":{"name":"Blocks"},"outwardIssue":{"key":"A-9"}}]}}"#;
        let b = backend(vec![ok(view), ok(""), ok("")], false);
        let c = ch("links", json!(["Blocks:out:A-9"]), json!(["Duplicate:in:A-3"]));
        b.apply_changes("A-1", &[c]).await.unwrap();
        let calls = b.runner.calls.borrow();
        assert_eq!(calls[0], args(&["jira", "workitem", "view", "A-1", "--fields", "*all", "--json"]));
        assert_eq!(calls[1], args(&["jira", "workitem", "link", "delete", "--id", "77"]));
        assert_eq!(calls[2], args(&["jira", "workitem", "link", "create", "--out", "A-1", "--in", "A-3", "--type", "Duplicate", "--yes"]));
    }

    #[tokio::test]
    async fn delete_link_should_error_When_no_matching_link_exists() {
        let b = backend(vec![ok(r#"{"key":"A-2","fields":{"issuelinks":[]}}"#)], false);
        let spec = LinkSpec { link_type: "Blocks".into(), out: "A-1".into(), inn: "A-2".into() };
        assert!(matches!(b.delete_link(&spec).await, Err(BackendError::Command(_))));
        assert_eq!(b.runner.calls.borrow().len(), 1);
    }
}
