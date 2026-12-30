//! GitHub REST API (github.com or GitHub Enterprise via `host`): tags, contents, zipballs.

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use tracing::{debug, info, instrument, warn};

use super::{Health, Tag, Upstream, body_snippet, transport};
use crate::error::UpstreamError;
use crate::token::TokenCell;

pub struct GitHub {
    name: String,
    host: String,
    http: reqwest::Client,
    token: TokenCell,
}

#[derive(Deserialize)]
struct ApiTag {
    name: String,
}

#[derive(Deserialize)]
struct ApiCommit {
    commit: ApiCommitInner,
}

#[derive(Deserialize)]
struct ApiCommitInner {
    committer: ApiSignature,
}

#[derive(Deserialize)]
struct ApiSignature {
    date: DateTime<Utc>,
}

#[derive(Deserialize)]
struct ApiUser {
    login: String,
}

impl GitHub {
    pub fn new(name: String, host: String, http: reqwest::Client, token: TokenCell) -> Self {
        Self { name, host, http, token }
    }

    fn base(&self) -> String {
        if self.host == "api.github.com" {
            "https://api.github.com".into()
        } else {
            format!("https://{}/api/v3", self.host)
        }
    }

    fn encode_path(path: &str) -> String {
        path.split('/').map(|s| urlencoding::encode(s).into_owned()).collect::<Vec<_>>().join("/")
    }

    async fn get(&self, path_and_query: &str, accept: &str, what: &str) -> Result<reqwest::Response, UpstreamError> {
        let url = format!("{}{}", self.base(), path_and_query);
        for attempt in 0..2 {
            let mut req = self
                .http
                .get(&url)
                .header("Accept", accept)
                .header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(t) = self.token.get().await? {
                req = req.bearer_auth(t);
            }
            let resp = req.send().await.map_err(transport)?;
            let status = resp.status().as_u16();
            debug!(status, attempt, path = path_and_query, "github response");
            match status {
                200..=299 => return Ok(resp),
                401 if attempt == 0 && self.token.configured() => {
                    warn!(source = %self.token.describe(), "github answered 401; re-reading the token source once before failing");
                    self.token.refresh().await?;
                }
                401 | 403 => return Err(UpstreamError::Auth { status, detail: body_snippet(resp).await }),
                404 => return Err(UpstreamError::NotFound(what.to_string())),
                _ => return Err(UpstreamError::Status { status, detail: body_snippet(resp).await }),
            }
        }
        unreachable!("the loop returns on its second attempt")
    }
}

const JSON: &str = "application/vnd.github+json";

#[async_trait]
impl Upstream for GitHub {
    fn name(&self) -> &str {
        &self.name
    }
    fn kind(&self) -> &'static str {
        "github"
    }
    fn host(&self) -> &str {
        &self.host
    }
    fn token_source(&self) -> String {
        self.token.describe()
    }

    #[instrument(skip(self), fields(peer = %self.name), err(Display))]
    async fn tags(&self, project: &str) -> Result<Vec<Tag>, UpstreamError> {
        let mut out = Vec::new();
        for page in 1u32.. {
            let resp = self
                .get(&format!("/repos/{project}/tags?per_page=100&page={page}"), JSON, &format!("repo {project}"))
                .await?;
            let batch: Vec<ApiTag> = resp.json().await.map_err(|e| UpstreamError::Decode(e.to_string()))?;
            let n = batch.len();
            out.extend(batch.into_iter().map(|t| Tag { name: t.name, time: None }));
            if n < 100 {
                break;
            }
        }
        debug!(count = out.len(), "tags listed");
        Ok(out)
    }

    #[instrument(skip(self), fields(peer = %self.name), err(Display))]
    async fn tag(&self, project: &str, tag: &str) -> Result<Tag, UpstreamError> {
        let resp = self
            .get(
                &format!("/repos/{project}/commits/{}", urlencoding::encode(tag)),
                JSON,
                &format!("tag {tag} of {project}"),
            )
            .await?;
        let c: ApiCommit = resp.json().await.map_err(|e| UpstreamError::Decode(e.to_string()))?;
        Ok(Tag { name: tag.to_string(), time: Some(c.commit.committer.date) })
    }

    #[instrument(skip(self), fields(peer = %self.name), err(Display))]
    async fn file(&self, project: &str, path: &str, git_ref: &str) -> Result<Bytes, UpstreamError> {
        let resp = self
            .get(
                &format!("/repos/{project}/contents/{}?ref={}", Self::encode_path(path), urlencoding::encode(git_ref)),
                "application/vnd.github.raw",
                &format!("{path} at {git_ref} of {project}"),
            )
            .await?;
        resp.bytes().await.map_err(transport)
    }

    #[instrument(skip(self), fields(peer = %self.name), err(Display))]
    async fn archive_zip(&self, project: &str, git_ref: &str) -> Result<Bytes, UpstreamError> {
        let resp = self
            .get(
                &format!("/repos/{project}/zipball/{}", urlencoding::encode(git_ref)),
                JSON,
                &format!("archive {git_ref} of {project}"),
            )
            .await?;
        let body = resp.bytes().await.map_err(transport)?;
        debug!(bytes = body.len(), "archive fetched");
        Ok(body)
    }

    #[instrument(skip(self), fields(peer = %self.name))]
    async fn health(&self) -> Health {
        let mut h = Health { checked_at: Some(Utc::now()), ..Health::default() };
        if !self.token.configured() {
            match self.get("/rate_limit", JSON, "rate limit").await {
                Ok(_) => {
                    h.ok = true;
                    h.identity = Some("anonymous".into());
                    h.detail = "no token configured; public repositories only, 60 requests/hour".into();
                }
                Err(e) => h.detail = e.to_string(),
            }
            return h;
        }
        match self.get("/user", JSON, "current user").await {
            Ok(resp) => {
                h.token_expires = resp
                    .headers()
                    .get("github-authentication-token-expiration")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.split(' ').next().unwrap_or(s).to_string());
                match resp.json::<ApiUser>().await {
                    Ok(u) => {
                        h.ok = true;
                        h.identity = Some(u.login);
                        h.detail = "token accepted".into();
                    }
                    Err(e) => h.detail = format!("user unreadable: {e}"),
                }
            }
            Err(e) => h.detail = e.to_string(),
        }
        info!(ok = h.ok, identity = ?h.identity, token_expires = ?h.token_expires, "health checked");
        h
    }

    #[instrument(skip(self), fields(peer = %self.name, source = %self.token.describe()), err(Display))]
    async fn reload_token(&self) -> Result<(), UpstreamError> {
        self.token.refresh().await
    }
}
