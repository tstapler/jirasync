//! Where the daemon keeps its socket, pidfile, lock, and log.

use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::adapters::store::default_state_root;

/// macOS caps `sun_path` at 104 bytes (Linux 108).
const MAX_SOCKET_PATH: usize = 100;

#[derive(Debug, Clone)]
pub struct EmbedPaths {
    pub dir: PathBuf,
    pub socket: PathBuf,
    pub pidfile: PathBuf,
    pub lockfile: PathBuf,
    pub log: PathBuf,
}

impl EmbedPaths {
    pub fn in_dir(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf(), socket: dir.join("embed.sock"), pidfile: dir.join("embed.pid"), lockfile: dir.join("embed.lock"), log: dir.join("embed.log") }
    }

    /// `$XDG_RUNTIME_DIR/jirasync` when set (Linux), else `<state root>/embed` (macOS has no runtime dir).
    pub fn default_paths() -> Self {
        let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(r) => PathBuf::from(r).join("jirasync"),
            None => default_state_root().join("embed"),
        };
        Self::in_dir(&dir)
    }

    /// Same layout but with an explicit socket path (`--socket`).
    pub fn with_socket(mut self, socket: PathBuf) -> Self {
        self.socket = socket;
        self
    }

    /// Creates the directory with mode 0700 and validates the socket path length.
    pub fn prepare(&self) -> Result<()> {
        std::fs::create_dir_all(&self.dir).with_context(|| format!("creating {}", self.dir.display()))?;
        std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        if let Some(p) = self.socket.parent().filter(|p| !p.exists()) {
            std::fs::create_dir_all(p)?;
        }
        if self.socket.as_os_str().len() > MAX_SOCKET_PATH {
            bail!("socket path too long ({} bytes, max {MAX_SOCKET_PATH}); pass a shorter --socket", self.socket.as_os_str().len());
        }
        Ok(())
    }

    pub fn write_pidfile(&self) -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&self.pidfile)?;
        writeln!(f, "{}", std::process::id())?;
        Ok(())
    }

    pub fn read_pid(&self) -> Option<u32> {
        std::fs::read_to_string(&self.pidfile).ok()?.trim().parse().ok()
    }
}
