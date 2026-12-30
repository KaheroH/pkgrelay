//! Where an upstream's token comes from, and the cell that caches it between reads.
//!
//! Token values never reach a log line: spans and events name the *source* (`file:/run/...`,
//! `credential:gs`, `command:pass`), never the secret.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::{debug, instrument, warn};

use crate::error::UpstreamError;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenSource {
    /// A file holding the token (first line). Re-read on reload, so rotating the file and
    /// pressing `r` in the TUI is enough.
    File(PathBuf),
    /// An environment variable of the daemon.
    Env(String),
    /// A systemd credential name, read from `$CREDENTIALS_DIRECTORY/<name>` (`LoadCredential=`).
    /// systemd copies it at unit start, so rotating it needs a restart.
    Credential(String),
    /// A command whose first stdout line is the token (`["pass", "show", "gitlab/gs"]`).
    Command(Vec<String>),
}

impl TokenSource {
    /// A loggable name for the source, never the value.
    pub fn describe(&self) -> String {
        match self {
            Self::File(p) => format!("file:{}", p.display()),
            Self::Env(v) => format!("env:{v}"),
            Self::Credential(n) => format!("credential:{n}"),
            Self::Command(argv) => format!("command:{}", argv.first().map_or("", String::as_str)),
        }
    }

    #[instrument(skip_all, fields(source = %self.describe()), err(Display))]
    pub async fn read(&self) -> Result<String, UpstreamError> {
        let raw = match self {
            Self::File(p) => tokio::fs::read_to_string(p)
                .await
                .map_err(|e| UpstreamError::Token(format!("{}: {e}", self.describe())))?,
            Self::Env(v) => std::env::var(v).map_err(|e| UpstreamError::Token(format!("{}: {e}", self.describe())))?,
            Self::Credential(n) => {
                let dir = std::env::var_os("CREDENTIALS_DIRECTORY").ok_or_else(|| {
                    UpstreamError::Token(format!(
                        "{}: CREDENTIALS_DIRECTORY is unset (only systemd units with LoadCredential= get it)",
                        self.describe()
                    ))
                })?;
                let path = PathBuf::from(dir).join(n);
                tokio::fs::read_to_string(&path)
                    .await
                    .map_err(|e| UpstreamError::Token(format!("{}: {e}", path.display())))?
            }
            Self::Command(argv) => run_command(argv).await.map_err(UpstreamError::Token)?,
        };
        let token = raw.lines().next().unwrap_or("").trim().to_string();
        if token.is_empty() {
            return Err(UpstreamError::Token(format!("{} produced an empty token", self.describe())));
        }
        debug!(len = token.len(), "token read");
        Ok(token)
    }
}

async fn run_command(argv: &[String]) -> Result<String, String> {
    let (prog, args) = argv.split_first().ok_or("command token source is empty")?;
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(args).kill_on_drop(true);
    if let Some(id) = crate::telemetry::current_trace() {
        cmd.env(crate::telemetry::ENV, id);
    }
    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .map_err(|_| format!("{prog} did not finish within 30s"))?
        .map_err(|e| format!("running {prog}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{prog} exited with {}: {}", out.status, stderr.trim()));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("{prog} printed non-UTF-8: {e}"))
}

/// A token read lazily on first use and kept until `refresh`.
pub struct TokenCell {
    source: Option<TokenSource>,
    cached: RwLock<Option<String>>,
}

impl TokenCell {
    pub fn new(source: Option<TokenSource>) -> Self {
        Self { source, cached: RwLock::new(None) }
    }

    pub fn describe(&self) -> String {
        self.source.as_ref().map_or_else(|| "none".into(), TokenSource::describe)
    }

    pub fn configured(&self) -> bool {
        self.source.is_some()
    }

    /// The token, reading the source the first time. `None` when no source is configured.
    pub async fn get(&self) -> Result<Option<String>, UpstreamError> {
        let Some(source) = &self.source else { return Ok(None) };
        if let Some(t) = self.cached.read().await.as_ref() {
            return Ok(Some(t.clone()));
        }
        let mut slot = self.cached.write().await;
        if let Some(t) = slot.as_ref() {
            return Ok(Some(t.clone()));
        }
        let t = source.read().await?;
        *slot = Some(t.clone());
        Ok(Some(t))
    }

    /// Drop the cached token and read the source again.
    pub async fn refresh(&self) -> Result<(), UpstreamError> {
        let Some(source) = &self.source else { return Ok(()) };
        let mut slot = self.cached.write().await;
        match source.read().await {
            Ok(t) => {
                *slot = Some(t);
                Ok(())
            }
            Err(e) => {
                warn!(source = %source.describe(), error = %e, "token refresh failed; dropping the cached token so the next request retries the source");
                *slot = None;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn file_source_takes_first_line_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t");
        std::fs::write(&p, "  glpat-abc \nsecond\n").unwrap();
        assert_eq!(TokenSource::File(p).read().await.unwrap(), "glpat-abc");
    }

    #[tokio::test]
    async fn command_source_runs() {
        let src = TokenSource::Command(vec!["printf".into(), "tok\\n".into()]);
        assert_eq!(src.read().await.unwrap(), "tok");
    }

    #[tokio::test]
    async fn empty_token_is_an_error() {
        let src = TokenSource::Command(vec!["true".into()]);
        assert!(src.read().await.is_err());
    }

    #[test]
    fn describe_never_contains_values() {
        let src = TokenSource::Command(vec!["pass".into(), "show".into(), "secret/path".into()]);
        assert_eq!(src.describe(), "command:pass");
    }
}
