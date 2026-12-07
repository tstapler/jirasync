//! The daemon: accept loop, request dispatch, idle auto-exit, clean shutdown.

use std::future::Future;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::{Notify, Semaphore};

use super::paths::EmbedPaths;
use super::protocol::{self, Body, MAX_REQUEST_BYTES, Request, Response, VERSION};
use crate::search::embed::Embedder;

/// Per-connection limits; `Default` is what the daemon runs with.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// How long a connection may sit without sending its next request.
    pub read_timeout: Duration,
    /// How long a response write may stall (a client that never reads must not pin the connection).
    pub write_timeout: Duration,
    pub max_connections: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { read_timeout: Duration::from_secs(60), write_timeout: Duration::from_secs(30), max_connections: 32 }
    }
}

/// Accept failures that a retry can outlive (fd exhaustion, client gave up before accept).
pub fn is_transient_accept_error(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(e.kind(), ConnectionAborted | ConnectionReset | Interrupted | WouldBlock | TimedOut) || matches!(e.raw_os_error(), Some(23 | 24 | 12 | 105))
}

pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

pub enum Listener {
    Unix(UnixListener),
    Tcp(TcpListener),
}

impl Listener {
    /// Binds inside a private 0700 temp dir next to `path`, chmods 0600, then renames into place, so the socket is never
    /// reachable through a permissive parent directory (no umask needed).
    pub fn bind_unix(path: &Path) -> Result<Self> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let tmp = parent.join(format!(".jsock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700))?;
        let result = (|| {
            let staged = tmp.join("s");
            let l = UnixListener::bind(&staged).with_context(|| format!("binding {}", staged.display()))?;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
            std::fs::rename(&staged, path).with_context(|| format!("moving socket to {}", path.display()))?;
            Ok(Self::Unix(l))
        })();
        let _ = std::fs::remove_dir_all(&tmp);
        result
    }

    /// Removes a leftover socket at `path` only if it is a socket we own that nothing answers on.
    /// Never touches regular files, symlinks, other users' sockets, or a live daemon.
    pub fn clear_stale_socket(path: &Path, our_uid: u32) -> Result<()> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        anyhow::ensure!(meta.file_type().is_socket(), "{} exists and is not a socket; refusing to remove it", path.display());
        anyhow::ensure!(meta.uid() == our_uid, "{} is owned by another user; refusing to remove it", path.display());
        // A just-closed listener can still accept briefly under load (observed on macOS), so give a
        // dead server a few chances to look dead before calling the socket in use.
        const PROBE_ATTEMPTS: u32 = 5;
        const PROBE_GAP: Duration = Duration::from_millis(50);
        let mut in_use = true;
        for attempt in 0..PROBE_ATTEMPTS {
            if std::os::unix::net::UnixStream::connect(path).is_err() {
                in_use = false;
                break;
            }
            if attempt + 1 < PROBE_ATTEMPTS {
                std::thread::sleep(PROBE_GAP);
            }
        }
        anyhow::ensure!(!in_use, "{} is in use by a running server", path.display());
        std::fs::remove_file(path)?;
        Ok(())
    }

    /// Always loopback; a non-loopback bind is not expressible.
    pub async fn bind_loopback(port: u16) -> Result<Self> {
        Ok(Self::Tcp(TcpListener::bind(("127.0.0.1", port)).await.with_context(|| format!("binding 127.0.0.1:{port}"))?))
    }

    async fn accept(&self) -> std::io::Result<Box<dyn AsyncStream>> {
        Ok(match self {
            Self::Unix(l) => Box::new(l.accept().await?.0),
            Self::Tcp(l) => Box::new(l.accept().await?.0),
        })
    }
}

struct State {
    embedder: Arc<dyn Embedder>,
    started: Instant,
    last_activity: Mutex<Instant>,
    active: AtomicUsize,
    shutdown: Notify,
}

impl State {
    fn touch(&self) {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
    fn idle_for(&self) -> Duration {
        self.last_activity.lock().unwrap_or_else(|e| e.into_inner()).elapsed()
    }
}

/// Serves until `idle` passes with no connection/request (`None` = never), a `shutdown` request, or `stop` resolves.
pub async fn serve(listener: Listener, embedder: Arc<dyn Embedder>, idle: Option<Duration>, limits: Limits, stop: impl Future<Output = ()>) -> Result<()> {
    let st = Arc::new(State { embedder, started: Instant::now(), last_activity: Mutex::new(Instant::now()), active: AtomicUsize::new(0), shutdown: Notify::new() });
    let slots = Arc::new(Semaphore::new(limits.max_connections.max(1)));
    tokio::pin!(stop);
    loop {
        let wait = match idle {
            Some(d) if st.active.load(Ordering::SeqCst) == 0 => d.saturating_sub(st.idle_for()),
            Some(d) => d,
            None => Duration::from_secs(3600),
        };
        tokio::select! {
            // A permit is taken before accepting, so a flood waits in the kernel backlog instead of spawning tasks.
            permit = slots.clone().acquire_owned() => {
                let permit = permit.context("connection semaphore closed")?;
                tokio::select! {
                    conn = listener.accept() => match conn {
                        Ok(conn) => {
                            st.touch();
                            st.active.fetch_add(1, Ordering::SeqCst);
                            let st2 = st.clone();
                            tokio::spawn(async move {
                                let _ = handle(conn, &st2, limits).await;
                                st2.touch();
                                st2.active.fetch_sub(1, Ordering::SeqCst);
                                drop(permit);
                            });
                        }
                        Err(e) => {
                            drop(permit);
                            if !is_transient_accept_error(&e) {
                                return Err(e).context("accept failed");
                            }
                            eprintln!("accept failed ({e}); retrying");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    },
                    _ = tokio::time::sleep(wait) => {
                        if let Some(d) = idle && st.active.load(Ordering::SeqCst) == 0 && st.idle_for() >= d {
                            return Ok(());
                        }
                    }
                    _ = st.shutdown.notified() => return Ok(()),
                    _ = &mut stop => return Ok(()),
                }
            }
            _ = st.shutdown.notified() => return Ok(()),
            _ = &mut stop => return Ok(()),
        }
    }
}

async fn handle(mut conn: Box<dyn AsyncStream>, st: &Arc<State>, limits: Limits) -> Result<()> {
    loop {
        let frame = match tokio::time::timeout(limits.read_timeout, protocol::read_frame_async(&mut conn, MAX_REQUEST_BYTES)).await {
            Err(_) => return Ok(()),
            Ok(Ok(Some(f))) => f,
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(e)) => {
                let _ = tokio::time::timeout(limits.write_timeout, protocol::write_frame_async(&mut conn, &serde_json::to_vec(&Response::err(e.to_string()))?)).await;
                return Ok(());
            }
        };
        st.touch();
        let (resp, stop) = dispatch(&frame, st).await;
        // Large responses serialize off the async worker so they cannot stall timers and other connections.
        let payload = tokio::task::spawn_blocking(move || serde_json::to_vec(&resp)).await??;
        if tokio::time::timeout(limits.write_timeout, protocol::write_frame_async(&mut conn, &payload)).await.is_err() {
            return Ok(());
        }
        st.touch();
        if stop {
            st.shutdown.notify_one();
            return Ok(());
        }
    }
}

async fn dispatch(frame: &[u8], st: &Arc<State>) -> (Response, bool) {
    let req: Request = match serde_json::from_slice(frame) {
        Ok(r) => r,
        Err(e) => return (Response::err(format!("bad request: {e}")), false),
    };
    if req.v != VERSION {
        return (Response::err(format!("unsupported protocol version {} (server speaks {VERSION})", req.v)), false);
    }
    let base = || Response { v: VERSION, ok: true, model: Some(st.embedder.model_id().to_string()), pid: Some(std::process::id()), uptime_secs: Some(st.started.elapsed().as_secs()), ..Default::default() };
    match req.body {
        Body::Ping => (base(), false),
        Body::Shutdown => (base(), true),
        Body::Embed { texts } => {
            if let Err(e) = protocol::validate_embed(&texts) {
                return (Response::err(e.to_string()), false);
            }
            let emb = st.embedder.clone();
            match tokio::task::spawn_blocking(move || emb.embed(&texts)).await {
                Ok(Ok(vectors)) => (Response { dim: vectors.first().map(Vec::len), vectors: Some(vectors), ..base() }, false),
                Ok(Err(e)) => (Response::err(format!("embedding failed: {e:#}")), false),
                Err(e) => (Response::err(format!("embedding task failed: {e}")), false),
            }
        }
    }
}

/// Daemon entry point: single-instance lock, model load, bind, pidfile, serve, cleanup.
pub async fn run_daemon(paths: &EmbedPaths, port: Option<u16>, idle: Option<Duration>, make: impl FnOnce() -> Result<Arc<dyn Embedder>>) -> Result<()> {
    paths.prepare()?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&paths.lockfile)?;
    if lock.try_lock().is_err() {
        eprintln!("embedding server already running ({})", paths.dir.display());
        return Ok(());
    }
    let embedder = make()?;
    let listener = match port {
        Some(p) => Listener::bind_loopback(p).await?,
        None => {
            let our_uid = std::fs::metadata(&paths.lockfile)?.uid(); // we just created/locked it
            Listener::clear_stale_socket(&paths.socket, our_uid)?;
            Listener::bind_unix(&paths.socket)?
        }
    };
    paths.write_pidfile()?;
    eprintln!("embedding server ready: model {} pid {}", embedder.model_id(), std::process::id());
    let result = serve(listener, embedder, idle, Limits::default(), shutdown_signal()).await;
    let _ = std::fs::remove_file(&paths.socket);
    let _ = std::fs::remove_file(&paths.pidfile);
    drop(lock);
    result
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
        return std::future::pending().await;
    };
    tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
}
