//! End-to-end checks of the real binary (always `--no-embed`, so no daemon or model is involved).

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_jirasync"))
}

fn setup() -> (tempfile::TempDir, tempfile::TempDir) {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("jirasync.yaml"), "site: example.atlassian.net\noutput_dir: jira\n").unwrap();
    let issues = work.path().join("jira/issues");
    std::fs::create_dir_all(&issues).unwrap();
    for i in 0..30 {
        let v = serde_json::json!({"key": format!("CAP-{i}"), "fields": {"summary": format!("Karpenter widget {i}"), "status": {"name": "To Do"}, "labels": ["nop"], "description": null}});
        std::fs::write(issues.join(format!("CAP-{i}.json")), v.to_string()).unwrap();
    }
    std::fs::create_dir(work.path().join("docs")).unwrap();
    std::fs::write(work.path().join("docs/plan.md"), "# Plan\nkarpenter widget rollout\n").unwrap();
    (work, state)
}

fn run(work: &Path, state: &Path, args: &[&str]) -> Output {
    bin().current_dir(work).env("XDG_STATE_HOME", state).env("XDG_CACHE_HOME", state.join("cache")).env_remove("XDG_RUNTIME_DIR").args(args).output().unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn index_and_search_should_run_without_any_mappings_in_the_config() {
    let (w, s) = setup();
    let o = run(w.path(), s.path(), &["index", "--no-embed", "--docs", "docs"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(out(&o).contains("indexed 31 rows"), "{}", out(&o));
    let o = run(w.path(), s.path(), &["search", "karpenter widget", "--no-embed", "--kind", "issue", "--limit", "2", "--json"]);
    let hits: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(hits.as_array().unwrap().len(), 2);
    assert!(hits.as_array().unwrap().iter().all(|h| h["kind"] == "issue" && h["url"].as_str().unwrap().starts_with("https://example.atlassian.net/browse/")));
    assert!(hits[0]["snippet"].as_str().unwrap().contains("Karpenter widget"), "empty description must fall back to the summary: {hits}");
    let o = run(w.path(), s.path(), &["search", "karpenter widget", "--no-embed", "--kind", "doc", "--json"]);
    let hits: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert!(hits.as_array().unwrap().iter().all(|h| h["kind"] == "doc") && !hits.as_array().unwrap().is_empty());
    assert!(!run(w.path(), s.path(), &["search", "x", "--kind", "bogus"]).status.success());
}

#[test]
fn pull_should_still_require_a_mapping() {
    let (w, s) = setup();
    let o = run(w.path(), s.path(), &["status"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("at least one mapping"));
}

#[test]
fn search_should_exit_quietly_when_stdout_closes_early() {
    let (w, s) = setup();
    run(w.path(), s.path(), &["index", "--no-embed"]);
    let mut child = bin().current_dir(w.path()).env("XDG_STATE_HOME", s.path()).args(["search", "karpenter widget", "--no-embed", "--limit", "30"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    drop(child.stdout.take()); // like `| head -0`: the first write hits a closed pipe
    let o = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("panicked"), "{err}");
}

#[test]
fn embed_status_and_stop_should_report_not_running_without_a_daemon() {
    let (w, s) = setup();
    let o = run(w.path(), s.path(), &["embed", "status"]);
    assert_eq!((o.status.code(), out(&o).trim().to_string()), (Some(1), "not running".to_string()));
    let o = run(w.path(), s.path(), &["embed", "stop"]);
    assert!(o.status.success() && out(&o).contains("not running"));
    assert!(!run(w.path(), s.path(), &["embed", "serve", "--port", "1", "--socket", "/tmp/x"]).status.success());
    let o = run(w.path(), s.path(), &["embed", "serve", "--idle", "99999999999999999h"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("too large"));
}

#[cfg(not(feature = "embeddings"))]
#[test]
fn embed_serve_should_explain_when_the_build_has_no_model() {
    let (w, s) = setup();
    let o = run(w.path(), s.path(), &["embed", "serve"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("--features embeddings"));
}

// ---- write commands: dry-run defaults and offline validation (the acli binary is never invoked)

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn write_commands_should_dry_run_by_default_without_touching_jira() {
    let (w, s) = setup();
    let o = run(w.path(), s.path(), &["link", "create", "--out", "PROJ-1", "--in", "PROJ-2", "--type", "Blocks"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(out(&o).contains("[dry-run] would create link Blocks --out PROJ-1 --in PROJ-2"), "{}", out(&o));
    let o = run(w.path(), s.path(), &["rank", "PROJ-1", "--before", "PROJ-2"]);
    assert!(out(&o).contains("[dry-run] would rank PROJ-1 before PROJ-2"), "{}", out(&o));
    let o = run(w.path(), s.path(), &["sprint", "add", "5", "PROJ-1", "PROJ-2"]);
    assert!(out(&o).contains("[dry-run] would add 2 issue(s) to sprint 5"), "{}", out(&o));
}

#[test]
fn write_commands_should_reject_invalid_keys_and_conflicting_flags() {
    let (w, s) = setup();
    let o = run(w.path(), s.path(), &["link", "create", "--out", "../x", "--in", "PROJ-2", "--type", "Blocks"]);
    assert!(!o.status.success() && stderr(&o).contains("invalid issue key"), "{}", stderr(&o));
    assert!(!run(w.path(), s.path(), &["rank", "PROJ-1"]).status.success());
    assert!(!run(w.path(), s.path(), &["rank", "PROJ-1", "--before", "PROJ-2", "--after", "PROJ-3"]).status.success());
    assert!(!run(w.path(), s.path(), &["components", "create", "--project", "PROJ", "x", "--yes", "--dry-run"]).status.success());
}

#[test]
fn apply_should_fail_invalid_rows_offline_and_write_a_results_csv() {
    let (w, s) = setup();
    let csv = w.path().join("batch.csv");
    std::fs::write(&csv, "key,component\n../x-1,api\nPROJ-1,not-configured\n").unwrap();
    let o = run(w.path(), s.path(), &["apply", "batch.csv"]);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    let results = std::fs::read_to_string(w.path().join("batch.results.csv")).unwrap();
    assert!(results.starts_with("key,field,value,status,detail\n"), "{results}");
    assert_eq!(results.matches(",FAIL,").count(), 2, "{results}");
    assert!(out(&o).contains("2 FAILED"), "{}", out(&o));
}

#[test]
fn apply_should_reject_bad_headers_and_honor_read_only() {
    let (w, s) = setup();
    std::fs::write(w.path().join("bad.csv"), "key,color\nPROJ-1,red\n").unwrap();
    let o = run(w.path(), s.path(), &["apply", "bad.csv"]);
    assert!(!o.status.success() && stderr(&o).contains("header must be"), "{}", stderr(&o));
    std::fs::write(w.path().join("ok.csv"), "key,priority\nPROJ-1,Medium\n").unwrap();
    let o = bin().current_dir(w.path()).env("XDG_STATE_HOME", s.path()).env("JIRASYNC_READ_ONLY", "1").args(["apply", "ok.csv", "--yes"]).output().unwrap();
    assert!(!o.status.success() && stderr(&o).contains("JIRASYNC_READ_ONLY"), "{}", stderr(&o));
    assert!(!w.path().join("ok.results.csv").exists());
}
