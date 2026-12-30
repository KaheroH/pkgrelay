//! The control protocol between `pkgrelay tui` and the daemon: one JSON request line per
//! connection on a Unix socket, one JSON response line back.
//!
//! Every request carries the caller's trace ID, so one TUI keypress and everything the daemon
//! did for it share an ID across the process boundary.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::{instrument, trace};

use crate::cache::CacheStats;
use crate::ecosystem::CacheOutcome;
use crate::upstream::Health;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub trace_id: String,
    #[serde(flatten)]
    pub cmd: Command,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Status,
    CheckUpstreams,
    ReloadTokens,
    /// `ecosystem` and `key_prefix` both `None` purges everything.
    PurgeCache { ecosystem: Option<String>, key_prefix: Option<String> },
}

impl Command {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::CheckUpstreams => "check_upstreams",
            Self::ReloadTokens => "reload_tokens",
            Self::PurgeCache { .. } => "purge_cache",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    Status(Box<Status>),
    Done { message: String },
    Error { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    pub started_at: DateTime<Utc>,
    pub listen: String,
    pub cache_dir: String,
    pub log_dir: String,
    pub ecosystems: Vec<EcosystemInfo>,
    pub upstreams: Vec<UpstreamStatus>,
    pub cache: CacheStats,
    /// Newest first.
    pub recent: Vec<RequestRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EcosystemInfo {
    pub name: String,
    pub mount: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamStatus {
    pub name: String,
    pub kind: String,
    pub host: String,
    pub token_source: String,
    pub health: Health,
    pub requests: u64,
    pub errors: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestRecord {
    pub at: DateTime<Utc>,
    pub trace_id: String,
    pub ecosystem: Option<String>,
    pub path: String,
    pub package: String,
    pub file: String,
    pub upstream: Option<String>,
    pub cache: Option<CacheOutcome>,
    pub status: u16,
    pub duration_ms: u64,
    pub bytes: u64,
    pub error: Option<String>,
}

/// Send one request and wait for its response.
#[instrument(skip(socket, req), fields(peer = "daemon", trace_id = %req.trace_id, cmd = req.cmd.name()), err(Display))]
pub async fn call(socket: &Path, req: &Request) -> Result<Response> {
    let fut = async {
        let stream = UnixStream::connect(socket)
            .await
            .with_context(|| format!("connecting to {}", socket.display()))?;
        let (r, mut w) = stream.into_split();
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        w.write_all(line.as_bytes()).await?;
        w.shutdown().await?;
        let mut reader = BufReader::new(r);
        let mut resp = String::new();
        reader.read_line(&mut resp).await?;
        if resp.is_empty() {
            bail!("daemon closed the connection without answering");
        }
        trace!(bytes = resp.len(), "control response");
        Ok(serde_json::from_str::<Response>(&resp)?)
    };
    tokio::time::timeout(Duration::from_secs(30), fut)
        .await
        .context("daemon did not answer within 30s")?
}
