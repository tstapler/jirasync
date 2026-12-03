use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::protocol::{self, Body, Request, Response, VERSION};
use super::*;
use crate::search::embed::Embedder;

/// Deterministic 4-d vectors derived from text length, so order mix-ups are detectable.
struct Fake;
impl Embedder for Fake {
    fn model_id(&self) -> &str {
        "fake-model"
    }
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| vec![t.len() as f32, 1.0, 2.0, 3.0]).collect())
    }
}

fn start(dir: &std::path::Path, idle: Option<Duration>) -> JoinHandle<Result<()>> {
    let paths = EmbedPaths::in_dir(dir);
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        rt.block_on(server::run_daemon(&paths, None, idle, || Ok(Arc::new(Fake) as Arc<dyn Embedder>)))
    })
}

fn wait_for_socket(paths: &EmbedPaths) -> EmbedClient {
    let ep = Endpoint::Unix(paths.socket.clone());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match EmbedClient::connect(&ep) {
            Ok(c) => return c,
            Err(e) if Instant::now() > deadline => panic!("server never came up: {e:#}"),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn dir() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("js").tempdir().unwrap()
}

#[test]
fn protocol_should_round_trip_frames_and_messages() {
    let req = Request { v: VERSION, body: Body::Embed { texts: vec!["a".into(), "b".into()] } };
    let mut buf = Vec::new();
    protocol::write_frame(&mut buf, &serde_json::to_vec(&req).unwrap()).unwrap();
    let back: Request = serde_json::from_slice(&protocol::read_frame(&mut buf.as_slice(), 1024).unwrap()).unwrap();
    assert_eq!(back, req);
    assert_eq!(serde_json::to_string(&Request { v: 1, body: Body::Ping }).unwrap(), r#"{"v":1,"op":"ping"}"#);
    let resp = Response { v: 1, ok: true, model: Some("m".into()), dim: Some(2), vectors: Some(vec![vec![0.5, 1.0]]), ..Default::default() };
    assert_eq!(serde_json::from_str::<Response>(&serde_json::to_string(&resp).unwrap()).unwrap(), resp);
}

#[test]
fn protocol_should_reject_oversize_frames_and_texts() {
    let mut buf = Vec::new();
    protocol::write_frame(&mut buf, &[0u8; 100]).unwrap();
    assert!(protocol::read_frame(&mut buf.as_slice(), 99).is_err());
    assert!(protocol::validate_embed(&vec![String::new(); protocol::MAX_TEXTS + 1]).is_err());
    assert!(protocol::validate_embed(&["x".repeat(protocol::MAX_TEXT_CHARS + 1)]).is_err());
    assert!(protocol::validate_embed(&["x".repeat(protocol::MAX_TEXT_CHARS)]).is_ok());
}

#[test]
fn server_should_embed_in_order_across_client_batches_and_enforce_limits() {
    let d = dir();
    let paths = EmbedPaths::in_dir(d.path());
    let h = start(d.path(), None);
    let c = wait_for_socket(&paths);
    assert_eq!(c.model_id(), "fake-model");
    // 150 texts > MAX_TEXTS forces the client to split into several requests.
    let texts: Vec<String> = (0..150).map(|i| "x".repeat(i + 1)).collect();
    let v = c.embed(&texts).unwrap();
    assert_eq!(v.len(), 150);
    assert!(v.iter().enumerate().all(|(i, v)| v[0] == (i + 1) as f32));
    // A raw oversize request is refused by the server (not just by the client chunking).
    let err = c.call_for_test(Body::Embed { texts: vec!["y".repeat(protocol::MAX_TEXT_CHARS + 1)] }).unwrap_err();
    assert!(format!("{err:#}").contains("exceeds max"), "{err:#}");
    c.shutdown().unwrap();
    h.join().unwrap().unwrap();
}

#[test]
fn server_should_use_owner_only_permissions_and_clean_up_on_shutdown() {
    let d = dir();
    let paths = EmbedPaths::in_dir(d.path());
    let h = start(d.path(), None);
    let c = wait_for_socket(&paths);
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&paths.socket), 0o600);
    assert_eq!(mode(&paths.pidfile), 0o600);
    assert_eq!(mode(&paths.dir), 0o700);
    assert_eq!(paths.read_pid(), Some(std::process::id()));
    c.shutdown().unwrap();
    h.join().unwrap().unwrap();
    assert!(!paths.socket.exists() && !paths.pidfile.exists());
}

#[test]
fn server_should_exit_after_idle_timeout() {
    let d = dir();
    let paths = EmbedPaths::in_dir(d.path());
    let h = start(d.path(), Some(Duration::from_millis(400)));
    drop(wait_for_socket(&paths));
    let t = Instant::now();
    h.join().unwrap().unwrap();
    assert!(t.elapsed() < Duration::from_secs(5), "idle exit took {:?}", t.elapsed());
    assert!(!paths.socket.exists());
}

#[test]
fn server_should_stay_up_while_a_connection_is_open() {
    let d = dir();
    let paths = EmbedPaths::in_dir(d.path());
    let h = start(d.path(), Some(Duration::from_millis(300)));
    let c = wait_for_socket(&paths);
    std::thread::sleep(Duration::from_millis(900));
    assert!(!h.is_finished());
    c.shutdown().unwrap();
    h.join().unwrap().unwrap();
}

struct FakeSpawner {
    dir: std::path::PathBuf,
    spawned: Arc<AtomicUsize>,
    handle: Option<JoinHandle<Result<()>>>,
}

impl Spawner for FakeSpawner {
    fn spawn(&mut self) -> Result<()> {
        self.spawned.fetch_add(1, Ordering::SeqCst);
        self.handle = Some(start(&self.dir, None));
        Ok(())
    }
}

#[test]
fn connect_or_spawn_should_start_server_once_and_reuse_it() {
    let d = dir();
    let paths = EmbedPaths::in_dir(d.path());
    let ep = Endpoint::Unix(paths.socket.clone());
    let count = Arc::new(AtomicUsize::new(0));
    let mut sp = FakeSpawner { dir: d.path().to_path_buf(), spawned: count.clone(), handle: None };
    let c = connect_or_spawn(&ep, &mut sp, Duration::from_secs(10)).unwrap();
    assert_eq!(c.model_id(), "fake-model");
    let _again = connect_or_spawn(&ep, &mut sp, Duration::from_secs(10)).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    c.shutdown().unwrap();
    sp.handle.take().unwrap().join().unwrap().unwrap();
}

struct DeadSpawner(Option<&'static str>);
impl Spawner for DeadSpawner {
    fn spawn(&mut self) -> Result<()> {
        Ok(())
    }
    fn early_exit(&mut self) -> Option<String> {
        self.0.map(String::from)
    }
}

#[test]
fn auto_embedder_should_warn_once_and_fall_back_when_server_cannot_start() {
    let d = dir();
    let ep = Endpoint::Unix(d.path().join("none.sock"));
    for (spawner, timeout, expect) in [(DeadSpawner(Some("model download failed")), Duration::from_secs(5), "model download failed"), (DeadSpawner(None), Duration::from_millis(300), "not ready")] {
        let warnings = std::cell::RefCell::new(Vec::new());
        let mut sp = spawner;
        let t = Instant::now();
        let e = auto_embedder(&ep, &mut sp, timeout, |w| warnings.borrow_mut().push(w.to_string()));
        assert!(e.is_none());
        assert!(t.elapsed() < Duration::from_secs(3));
        let w = warnings.into_inner();
        assert_eq!(w.len(), 1);
        assert!(w[0].starts_with("warning:") && w[0].contains(expect) && w[0].contains("BM25") && !w[0].contains('\n'), "{w:?}");
    }
}

#[test]
fn server_should_report_bad_requests_without_dying() {
    let d = dir();
    let paths = EmbedPaths::in_dir(d.path());
    let h = start(d.path(), None);
    let c = wait_for_socket(&paths);
    let err = c.call_for_test(Body::Embed { texts: vec![] }).map(|r| r.vectors.unwrap().len());
    assert_eq!(err.unwrap(), 0);
    let mut raw = std::os::unix::net::UnixStream::connect(&paths.socket).unwrap();
    protocol::write_frame(&mut raw, br#"{"v":99,"op":"ping"}"#).unwrap();
    let r: Response = serde_json::from_slice(&protocol::read_frame(&mut raw, 4096).unwrap()).unwrap();
    assert!(!r.ok && r.error.unwrap().contains("unsupported protocol version"));
    protocol::write_frame(&mut raw, b"not json").unwrap();
    let r: Response = serde_json::from_slice(&protocol::read_frame(&mut raw, 4096).unwrap()).unwrap();
    assert!(!r.ok);
    c.ping().unwrap();
    c.shutdown().unwrap();
    h.join().unwrap().unwrap();
}
