//! The TOML config, and where every path comes from when the config leaves it out.
//!
//! Paths resolve in this order: the config file, then the directory systemd hands the unit
//! (`CACHE_DIRECTORY`, `LOGS_DIRECTORY`, `RUNTIME_DIRECTORY`), then the XDG directory for the user.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::token::TokenSource;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Address the package protocols listen on.
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Control socket the TUI connects to.
    pub socket: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub log_dir: Option<PathBuf>,
    /// Seconds between background upstream health checks.
    #[serde(default = "default_health_interval")]
    pub health_interval_secs: u64,
    #[serde(default, rename = "upstream")]
    pub upstreams: Vec<UpstreamConfig>,
    pub go: Option<GoConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpstreamKind {
    Gitlab,
    Github,
}

impl UpstreamKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gitlab => "gitlab",
            Self::Github => "github",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamConfig {
    pub name: String,
    pub kind: UpstreamKind,
    /// GitLab: the instance host (`gitlab.example.com`). GitHub: the API host, default
    /// `api.github.com`.
    pub host: Option<String>,
    pub token: Option<TokenSource>,
}

impl UpstreamConfig {
    pub fn host(&self) -> Result<String> {
        match (&self.host, self.kind) {
            (Some(h), _) => Ok(h.clone()),
            (None, UpstreamKind::Github) => Ok("api.github.com".into()),
            (None, UpstreamKind::Gitlab) => bail!("upstream {:?}: gitlab needs `host`", self.name),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoConfig {
    #[serde(default = "default_go_mount")]
    pub mount: String,
    #[serde(default, rename = "route")]
    pub routes: Vec<GoRoute>,
    #[serde(default, rename = "module")]
    pub modules: Vec<GoModule>,
}

/// Every module whose path starts with `prefix` comes from `upstream`. The project path is the
/// rest of the module path (minus a `/vN` major suffix), with `project_prefix` in front.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoRoute {
    pub prefix: String,
    pub upstream: String,
    #[serde(default)]
    pub project_prefix: String,
    /// Package zips the way the Artifactory upload pipeline did (adds `.jfrog/projects/go.yaml`,
    /// and `version.txt` for commits from 2026-08-31 on), so `go.sum` hashes recorded against
    /// Artifactory still match.
    #[serde(default)]
    pub artifactory_compat: bool,
}

/// One module whose project path doesn't follow from its module path.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoModule {
    pub path: String,
    pub upstream: String,
    pub project: String,
    /// Directory inside the repository holding the module's go.mod; tags are `<subdir>/vX.Y.Z`.
    pub subdir: Option<String>,
    #[serde(default)]
    pub artifactory_compat: bool,
}

fn default_listen() -> String {
    "127.0.0.1:10000".into()
}

fn default_health_interval() -> u64 {
    300
}

fn default_go_mount() -> String {
    "/go".into()
}

pub fn default_config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("pkgrelay/pkgrelay.toml")
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let config: Self = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        let mut names = BTreeSet::new();
        for u in &self.upstreams {
            if !names.insert(u.name.as_str()) {
                bail!("upstream name {:?} is used twice", u.name);
            }
            u.host()?;
        }
        if let Some(go) = &self.go {
            if !go.mount.starts_with('/') || go.mount.len() < 2 || go.mount.ends_with('/') {
                bail!("go.mount {:?} must look like \"/go\"", go.mount);
            }
            for r in &go.routes {
                if !names.contains(r.upstream.as_str()) {
                    bail!("go route {:?} names unknown upstream {:?}", r.prefix, r.upstream);
                }
            }
            for m in &go.modules {
                if !names.contains(m.upstream.as_str()) {
                    bail!("go module {:?} names unknown upstream {:?}", m.path, m.upstream);
                }
            }
        }
        Ok(())
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.cache_dir
            .clone()
            .or_else(|| systemd_dir("CACHE_DIRECTORY"))
            .unwrap_or_else(|| dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("pkgrelay"))
    }

    pub fn log_dir(&self) -> PathBuf {
        self.log_dir
            .clone()
            .or_else(|| systemd_dir("LOGS_DIRECTORY"))
            .unwrap_or_else(state_dir)
    }

    pub fn socket(&self) -> PathBuf {
        self.socket
            .clone()
            .or_else(|| systemd_dir("RUNTIME_DIRECTORY").map(|d| d.join("control.sock")))
            .unwrap_or_else(user_socket)
    }
}

/// systemd sets these to a colon-separated list when a unit declares several; the first is ours.
fn systemd_dir(var: &str) -> Option<PathBuf> {
    let v = std::env::var_os(var)?;
    let s = v.to_string_lossy();
    s.split(':').next().filter(|p| !p.is_empty()).map(PathBuf::from)
}

pub fn state_dir() -> PathBuf {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("pkgrelay")
}

pub fn user_socket() -> PathBuf {
    dirs::runtime_dir().unwrap_or_else(state_dir).join("pkgrelay/control.sock")
}

/// Where the system service puts its socket (`RuntimeDirectory=pkgrelay`).
pub const SYSTEM_SOCKET: &str = "/run/pkgrelay/control.sock";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses() {
        let text = include_str!("../examples/pkgrelay.toml");
        let c: Config = toml::from_str(text).unwrap();
        c.validate().unwrap();
        assert_eq!(c.go.as_ref().unwrap().mount, "/go");
        assert!(c.upstreams.iter().any(|u| u.kind == UpstreamKind::Gitlab));
    }

    #[test]
    fn unknown_upstream_is_rejected() {
        let c: Config = toml::from_str(
            r#"
            [[upstream]]
            name = "gs"
            kind = "gitlab"
            host = "gitlab.example.com"
            [go]
            [[go.route]]
            prefix = "x/"
            upstream = "nope"
            "#,
        )
        .unwrap();
        assert!(c.validate().is_err());
    }
}
