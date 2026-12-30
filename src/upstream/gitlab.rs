//! GitLab REST API v4: tags, raw files, repository archives, and token introspection.

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use tracing::{debug, info, instrument, warn};

use super::{Health, Tag, Upstream, body_snippet, transport};
use crate::error::UpstreamError;
use crate::token::TokenCell;

pub struct GitLab {
    name: String,
    host: String,
    http: reqwest::Client,
    token: TokenCell,
}

#[derive(Deserialize)]
struct ApiTag {
    name: String,
    commit: ApiCommit,
}

#[derive(Deserialize)]
struct ApiCommit {
    committed_date: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct ApiTokenSelf {
    name: String,
    expires_at: Option<String>,
    active: bool,
    revoked: bool,
    #[serde(default)]
    scopes: Vec<String>,
}

#[derive(Deserialize)]
struct ApiUser {
    username: String,
}

impl GitLab {
    pub fn new(name: String, host: String, http: reqwest::Client, token: TokenCell) -> Self {
        Self { name, host, http, token }
    }

    fn project_id(project: &str) -> String {
        urlencoding::encode(project).into_owned()
    }

    /// GET an API path, retrying once after re-reading the token when GitLab answers 401, so a
    /// rotated token file is picked up without a reload.
    async fn get(&self, path_and_query: &str, what: &str) -> Result<reqwest::Response, UpstreamError> {
        let url = format!("https://{}/api/v4{}", self.host, path_and_query);
        for attempt in 0..2 {
            let mut req = self.http.get(&url);
            if let Some(t) = self.token.get().await? {
                req = req.header("PRIVATE-TOKEN", t);
            }
            let resp = req.send().await.map_err(transport)?;
            let status = resp.status().as_u16();
            debug!(status, attempt, path = path_and_query, "gitlab response");
            match status {
                200..=299 => return Ok(resp),
                401 if attempt == 0 && self.token.configured() => {
                    warn!(source = %self.token.describe(), "gitlab answered 401; re-reading the token source once before failing");
                    self.token.refresh().await?;
                }
                401 | 403 => {
                    return Err(UpstreamError::Auth { status, detail: body_snippet(resp).await });
                }
                404 => return Err(UpstreamError::NotFound(what.to_string())),
                _ => return Err(UpstreamError::Status { status, detail: body_snippet(resp).await }),
            }
        }
        unreachable!("the loop returns on its second attempt")
    }

    async fn json<T: for<'de> Deserialize<'de>>(resp: reqwest::Response) -> Result<T, UpstreamError> {
        resp.json::<T>().await.map_err(|e| UpstreamError::Decode(e.to_string()))
    }
}

#[async_trait]
impl Upstream for GitLab {
    fn name(&self) -> &str {
        &self.name
    }
    fn kind(&self) -> &'static str {
        "gitlab"
    }
    fn host(&self) -> &str {
        &self.host
    }
    fn token_source(&self) -> String {
        self.token.describe()
    }

    #[instrument(skip(self), fields(peer = %self.name), err(Display))]
    async fn tags(&self, project: &str) -> Result<Vec<Tag>, UpstreamError> {
        let id = Self::project_id(project);
        let mut out = Vec::new();
        let mut page = 1u32;
        // GitLab pages tags at 20 by default; without paging, older versions vanish from `list`.
        loop {
            let resp = self
                .get(
                    &format!("/projects/{id}/repository/tags?per_page=100&page={page}"),
                    &format!("project {project}"),
                )
                .await?;
            let next = resp
                .headers()
                .get("x-next-page")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u32>().ok());
            let batch: Vec<ApiTag> = Self::json(resp).await?;
            out.extend(batch.into_iter().map(|t| Tag { name: t.name, time: t.commit.committed_date }));
            match next {
                Some(n) if n > page => page = n,
                _ => break,
            }
        }
        debug!(count = out.len(), pages = page, "tags listed");
        Ok(out)
    }

    #[instrument(skip(self), fields(peer = %self.name), err(Display))]
    async fn tag(&self, project: &str, tag: &str) -> Result<Tag, UpstreamError> {
        let resp = self
            .get(
                &format!("/projects/{}/repository/tags/{}", Self::project_id(project), urlencoding::encode(tag)),
                &format!("tag {tag} of {project}"),
            )
            .await?;
        let t: ApiTag = Self::json(resp).await?;
        Ok(Tag { name: t.name, time: t.commit.committed_date })
    }

    #[instrument(skip(self), fields(peer = %self.name), err(Display))]
    async fn file(&self, project: &str, path: &str, git_ref: &str) -> Result<Bytes, UpstreamError> {
        let resp = self
            .get(
                &format!(
                    "/projects/{}/repository/files/{}/raw?ref={}",
                    Self::project_id(project),
                    urlencoding::encode(path),
                    urlencoding::encode(git_ref)
                ),
                &format!("{path} at {git_ref} of {project}"),
            )
            .await?;
        let body = resp.bytes().await.map_err(transport)?;
        debug!(bytes = body.len(), "file fetched");
        Ok(body)
    }

    #[instrument(skip(self), fields(peer = %self.name), err(Display))]
    async fn archive_zip(&self, project: &str, git_ref: &str) -> Result<Bytes, UpstreamError> {
        let resp = self
            .get(
                &format!(
                    "/projects/{}/repository/archive.zip?sha={}",
                    Self::project_id(project),
                    urlencoding::encode(git_ref)
                ),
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
            h.ok = true;
            h.identity = Some("anonymous".into());
            h.detail = "no token configured; only public projects are reachable".into();
            return h;
        }
        match self.get("/user", "current user").await {
            Ok(resp) => match Self::json::<ApiUser>(resp).await {
                Ok(u) => h.identity = Some(u.username),
                Err(e) => h.detail = e.to_string(),
            },
            Err(e) => {
                h.detail = e.to_string();
                warn!(error = %e, "health check failed");
                return h;
            }
        }
        // Token introspection exists for personal/project/group access tokens; other token
        // kinds get a 404 here, which isn't a health problem.
        match self.get("/personal_access_tokens/self", "token details").await {
            Ok(resp) => match Self::json::<ApiTokenSelf>(resp).await {
                Ok(t) => {
                    h.ok = t.active && !t.revoked;
                    h.token_expires = t.expires_at.clone();
                    h.detail = format!(
                        "token {:?} scopes [{}]{}{}",
                        t.name,
                        t.scopes.join(", "),
                        if t.revoked { ", revoked" } else { "" },
                        if t.active { "" } else { ", inactive" }
                    );
                }
                Err(e) => {
                    h.ok = true;
                    h.detail = format!("token details unreadable: {e}");
                }
            },
            Err(UpstreamError::NotFound(_)) => {
                h.ok = true;
                h.detail = "token kind has no introspection endpoint".into();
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
