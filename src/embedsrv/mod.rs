//! Local embedding daemon: protocol, server, client, and auto-spawn.
//!
//! The daemon loads the model once and serves length-prefixed JSON over a 0600 unix socket
//! (or loopback TCP) so each `index`/`search` run skips model load and shares a warm session.

pub mod client;
pub mod paths;
pub mod protocol;
pub mod server;

#[cfg(test)]
mod tests;

pub use client::{EmbedClient, Endpoint, ProcessSpawner, Spawner, auto_embedder, connect_or_spawn, exit_reason};
pub use paths::EmbedPaths;
