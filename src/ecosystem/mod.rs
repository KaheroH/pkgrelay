//! Package protocols. Each ecosystem is mounted under a path prefix (`/go`) and turns a request
//! path into upstream calls. Adding Cargo or npm means one more implementation of `Ecosystem`
//! and a config section; the server, cache, TUI and upstreams don't change.

pub mod go;

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::error::ProxyError;

pub struct Served {
    pub body: Bytes,
    pub content_type: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheOutcome {
    Hit,
    Miss,
    /// Not cacheable (a mutable listing).
    Bypass,
}

/// What an ecosystem learned while handling a request, recorded even when it fails.
#[derive(Debug, Clone, Default)]
pub struct Note {
    pub package: String,
    pub file: String,
    pub upstream: Option<String>,
    pub cache: Option<CacheOutcome>,
}

#[async_trait]
pub trait Ecosystem: Send + Sync {
    fn name(&self) -> &'static str;
    fn mount(&self) -> &str;
    /// Handle `path`, the request path with the mount stripped (no leading slash).
    async fn handle(&self, path: &str, note: &mut Note) -> Result<Served, ProxyError>;
}
