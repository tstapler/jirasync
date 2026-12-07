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

#[test]
fn exit_reason_should_treat_a_clean_exit_as_a_lost_race_not_a_failure() {
    let ok = std::process::Command::new("true").status().unwrap();
    let bad = std::process::Command::new("false").status().unwrap();
    let log = std::path::Path::new("/tmp/x.log");
    assert_eq!(exit_reason(ok, log), None);
    assert!(exit_reason(bad, log).unwrap().contains("x.log"));
}

/// Starts two daemons at once, like two parallel `search` runs; the loser exits 0 on the lock.
struct RaceSpawner {
    dir: std::path::PathBuf,
    handles: Vec<JoinHandle<Result<()>>>,
}

impl Spawner for RaceSpawner {
    fn spawn(&mut self) -> Result<()> {
        self.handles = vec![start(&self.dir, None), start(&self.dir, None)];
        Ok(())
    }
    fn early_exit(&mut self) -> Option<String> {
        let loser_done = self.handles.iter().any(|h| h.is_finished());
        loser_done.then(|| exit_reason(std::process::Command::new("true").status().unwrap(), std::path::Path::new("log"))).flatten()
    }
}

#[test]
fn connect_or_spawn_should_succeed_when_a_concurrent_spawn_loses_the_lock() {
    let d = dir();
    let ep = Endpoint::Unix(EmbedPaths::in_dir(d.path()).socket);
    let mut sp = RaceSpawner { dir: d.path().to_path_buf(), handles: vec![] };
    let c = connect_or_spawn(&ep, &mut sp, Duration::from_secs(10)).expect("loser exiting 0 must not abort the wait");
    c.shutdown().unwrap();
    for h in sp.handles {
        h.join().unwrap().unwrap();
    }
}

fn run_serve(sock: &std::path::Path, emb: Arc<dyn Embedder>, idle: Option<Duration>, limits: server::Limits) -> JoinHandle<Result<()>> {
    let path = sock.to_path_buf();
    let h = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        rt.block_on(async { server::serve(server::Listener::bind_unix(&path)?, emb, idle, limits, std::future::pending()).await })
    });
    while !sock.exists() && !h.is_finished() {
        std::thread::sleep(Duration::from_millis(10));
    }
    h
}

#[test]
fn server_should_cap_connections_and_drop_idle_ones_after_the_read_timeout() {
    let d = dir();
    let sock = d.path().join("c.sock");
    let limits = server::Limits { read_timeout: Duration::from_millis(400), write_timeout: Duration::from_secs(5), max_connections: 1 };
    let h = run_serve(&sock, Arc::new(Fake), None, limits);
    let hog = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    let t = Instant::now();
    let c = EmbedClient::connect(&Endpoint::Unix(sock.clone())).unwrap();
    assert!(t.elapsed() >= Duration::from_millis(300), "second client was served while the only slot was held ({:?})", t.elapsed());
    assert!(t.elapsed() < Duration::from_secs(5));
    drop(hog);
    c.shutdown().unwrap();
    h.join().unwrap().unwrap();
}

struct Huge;
impl Embedder for Huge {
    fn model_id(&self) -> &str {
        "huge"
    }
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|_| vec![0.123_456_79; 8_000]).collect())
    }
}

#[test]
fn server_should_not_let_a_client_that_never_reads_block_idle_exit() {
    let d = dir();
    let sock = d.path().join("w.sock");
    let limits = server::Limits { read_timeout: Duration::from_secs(60), write_timeout: Duration::from_millis(300), max_connections: 4 };
    let h = run_serve(&sock, Arc::new(Huge), Some(Duration::from_millis(800)), limits);
    let mut raw = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    let req = Request { v: VERSION, body: Body::Embed { texts: vec!["x".into(); 64] } };
    protocol::write_frame(&mut raw, &serde_json::to_vec(&req).unwrap()).unwrap();
    // never read the multi-MB response; the daemon must give up on the write and then idle out.
    let t = Instant::now();
    while !h.is_finished() && t.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(h.is_finished(), "daemon pinned by a non-reading client");
    drop(raw);
    h.join().unwrap().unwrap();
}

#[test]
fn accept_errors_should_be_retried_only_when_transient() {
    use std::io::{Error, ErrorKind};
    assert!(server::is_transient_accept_error(&Error::from_raw_os_error(24)), "EMFILE");
    assert!(server::is_transient_accept_error(&Error::from(ErrorKind::ConnectionAborted)));
    assert!(!server::is_transient_accept_error(&Error::from(ErrorKind::PermissionDenied)));
}

#[test]
fn clear_stale_socket_should_only_remove_an_unused_socket_we_own() {
    use std::os::unix::fs::MetadataExt;
    let d = dir();
    let uid = std::fs::metadata(d.path()).unwrap().uid();
    let clear = |p: &std::path::Path| server::Listener::clear_stale_socket(p, uid);

    assert!(clear(&d.path().join("absent")).is_ok());

    let file = d.path().join("precious");
    std::fs::write(&file, "data").unwrap();
    assert!(clear(&file).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "data");

    let link = d.path().join("link");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    assert!(clear(&link).is_err());
    assert!(link.symlink_metadata().is_ok());

    let sock = d.path().join("s.sock");
    let live = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    assert!(clear(&sock).unwrap_err().to_string().contains("in use"));
    assert!(clear_as_other(&sock, uid).is_err());
    drop(live); // the socket file stays behind with nobody listening: stale
    assert!(clear_as_other(&sock, uid).unwrap_err().to_string().contains("another user"));
    assert!(clear(&sock).is_ok());
    assert!(!sock.exists());
}

fn clear_as_other(p: &std::path::Path, uid: u32) -> Result<()> {
    server::Listener::clear_stale_socket(p, uid.wrapping_add(1))
}

#[test]
fn bind_unix_should_publish_a_0600_socket_without_leaving_staging_dirs_in_a_permissive_parent() {
    let d = dir();
    let parent = d.path().join("open");
    std::fs::create_dir(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
    let sock = parent.join("b.sock");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let _l = server::Listener::bind_unix(&sock).unwrap();
    assert_eq!(std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    let names: Vec<_> = std::fs::read_dir(&parent).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["b.sock"]);
    assert!(std::os::unix::net::UnixStream::connect(&sock).is_ok());
}
