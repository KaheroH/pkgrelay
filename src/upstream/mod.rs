//! Sources of package content: a forge that can list tags and hand over files and archives.
//!
//! Ecosystems only see this trait, so a new forge (Forgejo, a plain git remote) is one more
//! implementation and a new `kind` in the config.

pub mod github;
pub mod gitlab;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{UpstreamConfig, UpstreamKind};
use crate::error::UpstreamError;
use crate::token::TokenCell;

#[derive(Debug, Clone)]
pub struct Tag {
    pub name: String,
    /// Commit time; `None` when the listing endpoint doesn't carry it (GitHub's tag list).
    pub time: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Health {
    pub ok: bool,
    /// Who the token authenticates as, or "anonymous".
    pub identity: Option<String>,
    /// Token expiry date as the forge reports it (`2027-01-05`).
    pub token_expires: Option<String>,
    pub detail: String,
    pub checked_at: Option<DateTime<Utc>>,
}

#[async_trait]
pub trait Upstream: Send + Sync {
    fn name(&self) -> &str;
    fn kind(&self) -> &'static str;
    fn host(&self) -> &str;
    fn token_source(&self) -> String;

    async fn tags(&self, project: &str) -> Result<Vec<Tag>, UpstreamError>;
    async fn tag(&self, project: &str, tag: &str) -> Result<Tag, UpstreamError>;
    async fn file(&self, project: &str, path: &str, git_ref: &str) -> Result<Bytes, UpstreamError>;
    async fn archive_zip(&self, project: &str, git_ref: &str) -> Result<Bytes, UpstreamError>;
    async fn health(&self) -> Health;
    async fn reload_token(&self) -> Result<(), UpstreamError>;
}

pub type Upstreams = Arc<BTreeMap<String, Arc<dyn Upstream>>>;

pub fn build(configs: &[UpstreamConfig]) -> Result<Upstreams> {
    let http = reqwest::Client::builder()
        .user_agent(concat!("pkgrelay/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()?;
    let mut map: BTreeMap<String, Arc<dyn Upstream>> = BTreeMap::new();
    for c in configs {
        let token = TokenCell::new(c.token.clone());
        let host = c.host()?;
        let u: Arc<dyn Upstream> = match c.kind {
            UpstreamKind::Gitlab => Arc::new(gitlab::GitLab::new(c.name.clone(), host, http.clone(), token)),
            UpstreamKind::Github => Arc::new(github::GitHub::new(c.name.clone(), host, http.clone(), token)),
        };
        map.insert(c.name.clone(), u);
    }
    Ok(Arc::new(map))
}

/// The start of an error body, for error messages; forges return HTML or JSON here.
pub(crate) async fn body_snippet(resp: reqwest::Response) -> String {
    let text = resp.text().await.unwrap_or_default();
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(300).collect()
}

pub(crate) fn transport(e: reqwest::Error) -> UpstreamError {
    // reqwest's Display omits the cause chain (DNS, TLS, refused), which is the useful part.
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        src = s.source();
    }
    UpstreamError::Transport(msg)
}
