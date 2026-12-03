//! Wire protocol v1: `u32` big-endian length, then a JSON body.
//!
//! Request:  `{"v":1,"op":"embed","texts":["..."]}` | `{"v":1,"op":"ping"}` | `{"v":1,"op":"shutdown"}`
//! Response: `{"v":1,"ok":true,"model":"..","dim":384,"vectors":[[..]]}` or `{"v":1,"ok":false,"error":".."}`

use std::io::{Read, Write};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION: u32 = 1;
/// Largest request frame the server will read (guards allocation).
pub const MAX_REQUEST_BYTES: usize = 4 << 20;
/// Largest response frame a client will read.
pub const MAX_RESPONSE_BYTES: usize = 32 << 20;
pub const MAX_TEXTS: usize = 64;
pub const MAX_TEXT_CHARS: usize = 8192;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Body {
    Ping,
    Embed { texts: Vec<String> },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub v: u32,
    #[serde(flatten)]
    pub body: Body,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub v: u32,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dim: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vectors: Option<Vec<Vec<f32>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
}

impl Response {
    pub fn err(msg: impl Into<String>) -> Self {
        Self { v: VERSION, ok: false, error: Some(msg.into()), ..Default::default() }
    }
}

/// Checks the limits a server enforces on an embed request.
pub fn validate_embed(texts: &[String]) -> Result<()> {
    if texts.len() > MAX_TEXTS {
        bail!("too many texts: {} (max {MAX_TEXTS})", texts.len());
    }
    if let Some(t) = texts.iter().find(|t| t.chars().count() > MAX_TEXT_CHARS) {
        bail!("text of {} chars exceeds max {MAX_TEXT_CHARS}", t.chars().count());
    }
    Ok(())
}

pub fn write_frame<W: Write>(w: &mut W, payload: &[u8]) -> Result<()> {
    w.write_all(&u32::try_from(payload.len())?.to_be_bytes())?;
    w.write_all(payload)?;
    w.flush()?;
    Ok(())
}

pub fn read_frame<R: Read>(r: &mut R, max: usize) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > max {
        bail!("frame of {n} bytes exceeds limit {max}");
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// `Ok(None)` on clean EOF before a frame starts.
pub async fn read_frame_async<R: AsyncRead + Unpin>(r: &mut R, max: usize) -> Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let n = u32::from_be_bytes(len) as usize;
    if n > max {
        bail!("frame of {n} bytes exceeds limit {max}");
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

pub async fn write_frame_async<W: AsyncWrite + Unpin>(w: &mut W, payload: &[u8]) -> Result<()> {
    w.write_all(&u32::try_from(payload.len())?.to_be_bytes()).await?;
    w.write_all(payload).await?;
    w.flush().await?;
    Ok(())
}
