//! Blocking client, plus lazy auto-spawn of the daemon.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::protocol::{self, Body, MAX_RESPONSE_BYTES, MAX_TEXTS, Request, Response, VERSION};
use crate::search::embed::Embedder;

const IO_TIMEOUT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub enum Endpoint {
    Unix(PathBuf),
    Tcp(u16),
}

trait Duplex: Read + Write + Send {}
impl<T: Read + Write + Send> Duplex for T {}

pub struct EmbedClient {
    stream: Mutex<Box<dyn Duplex>>,
    model: String,
}

impl EmbedClient {
    /// Connects and pings; the ping supplies the model id vectors are stored under.
    pub fn connect(ep: &Endpoint) -> Result<Self> {
        let stream: Box<dyn Duplex> = match ep {
            Endpoint::Unix(p) => {
                let s = UnixStream::connect(p).with_context(|| format!("connecting {}", p.display()))?;
                s.set_read_timeout(Some(IO_TIMEOUT))?;
                s.set_write_timeout(Some(IO_TIMEOUT))?;
                Box::new(s)
            }
            Endpoint::Tcp(port) => {
                let s = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, *port)), Duration::from_secs(2))?;
                s.set_read_timeout(Some(IO_TIMEOUT))?;
                s.set_write_timeout(Some(IO_TIMEOUT))?;
                Box::new(s)
            }
        };
        let mut c = Self { stream: Mutex::new(stream), model: String::new() };
        c.model = c.ping()?.model.context("server ping carried no model id")?;
        Ok(c)
    }

    fn call(&self, body: Body) -> Result<Response> {
        let mut s = self.stream.lock().map_err(|_| anyhow::anyhow!("client lock poisoned"))?;
        protocol::write_frame(&mut *s, &serde_json::to_vec(&Request { v: VERSION, body })?)?;
        let resp: Response = serde_json::from_slice(&protocol::read_frame(&mut *s, MAX_RESPONSE_BYTES)?)?;
        if !resp.ok {
            bail!("embedding server: {}", resp.error.unwrap_or_else(|| "unknown error".into()));
        }
        Ok(resp)
    }

    #[cfg(test)]
    pub(crate) fn call_for_test(&self, body: Body) -> Result<Response> {
        self.call(body)
    }

    pub fn ping(&self) -> Result<Response> {
        self.call(Body::Ping)
    }

    pub fn shutdown(&self) -> Result<()> {
        self.call(Body::Shutdown).map(|_| ())
    }
}

impl Embedder for EmbedClient {
    fn model_id(&self) -> &str {
        &self.model
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(MAX_TEXTS) {
            let v = self.call(Body::Embed { texts: chunk.to_vec() })?.vectors.context("response carried no vectors")?;
            anyhow::ensure!(v.len() == chunk.len(), "server returned {} vectors for {} texts", v.len(), chunk.len());
            out.extend(v);
        }
        Ok(out)
    }
}

/// Starts a detached daemon. A port so tests can substitute an in-process server.
pub trait Spawner {
    fn spawn(&mut self) -> Result<()>;
    /// `Some(reason)` when the spawned process already died, so waiting is pointless.
    fn early_exit(&mut self) -> Option<String> {
        None
    }
}

/// Re-executes this binary as `embed serve` in its own process group, logging to a file.
pub struct ProcessSpawner {
    pub socket: PathBuf,
    pub log: PathBuf,
    child: Option<Child>,
}

impl ProcessSpawner {
    pub fn new(socket: &Path, log: &Path) -> Self {
        Self { socket: socket.to_path_buf(), log: log.to_path_buf(), child: None }
    }
}

impl Spawner for ProcessSpawner {
    fn spawn(&mut self) -> Result<()> {
        if let Some(dir) = self.log.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let log = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&self.log)?;
        let child = Command::new(std::env::current_exe()?)
            .args(["embed", "serve", "--socket"])
            .arg(&self.socket)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0)
            .spawn()
            .context("spawning embedding server")?;
        self.child = Some(child);
        Ok(())
    }

    fn early_exit(&mut self) -> Option<String> {
        let status = self.child.as_mut()?.try_wait().ok().flatten()?;
        exit_reason(status, &self.log)
    }
}

/// A clean exit means this daemon lost the single-instance lock to a concurrent spawn, so keep waiting for the winner.
pub fn exit_reason(status: std::process::ExitStatus, log: &Path) -> Option<String> {
    (!status.success()).then(|| format!("server exited with {status}; see {}", log.display()))
}

/// Connects to a running daemon, or spawns one and waits up to `timeout` for it to answer a ping.
pub fn connect_or_spawn(ep: &Endpoint, spawner: &mut dyn Spawner, timeout: Duration) -> Result<EmbedClient> {
    if let Ok(c) = EmbedClient::connect(ep) {
        return Ok(c);
    }
    spawner.spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        match EmbedClient::connect(ep) {
            Ok(c) => return Ok(c),
            Err(e) => {
                if let Some(why) = spawner.early_exit() {
                    bail!("{why}");
                }
                if Instant::now() >= deadline {
                    bail!("server not ready after {}s ({e:#})", timeout.as_secs());
                }
            }
        }
        std::thread::sleep(POLL);
    }
}

/// Hybrid-search helper: a ready embedder, or `None` after one warning line so callers fall back to BM25.
pub fn auto_embedder(ep: &Endpoint, spawner: &mut dyn Spawner, timeout: Duration, warn: impl Fn(&str)) -> Option<Box<dyn Embedder>> {
    match connect_or_spawn(ep, spawner, timeout) {
        Ok(c) => Some(Box::new(c)),
        Err(e) => {
            warn(&format!("warning: embedding server unavailable ({e:#}); falling back to BM25-only"));
            None
        }
    }
}
