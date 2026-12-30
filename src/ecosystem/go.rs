//! The GOPROXY protocol (`go help goproxy`) over forge tags.
//!
//! Served paths, relative to the mount:
//!   `<module>/@v/list`              tags that are valid versions for the module, one per line
//!   `<module>/@v/<version>.info`    `{"Version", "Time"}` from the tag's commit
//!   `<module>/@v/<version>.mod`     the module's go.mod at that tag, byte for byte
//!   `<module>/@v/<version>.zip`     the repository archive repacked as a module zip
//! `@latest` answers 404, which makes `go` fall back to `@v/list`.
//!
//! Module paths and versions arrive case-encoded (`!a` for `A`); the encoded form is also the
//! cache key, which keeps it filesystem-safe.

use std::io::{Cursor, Read, Write};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use tracing::{debug, info, instrument};

use super::{CacheOutcome, Ecosystem, Note, Served};
use crate::cache::Cache;
use crate::config::{GoConfig, GoModule, GoRoute};
use crate::error::{ProxyError, UpstreamError};
use crate::upstream::{Upstream, Upstreams};

pub struct Go {
    mount: String,
    routes: Vec<GoRoute>,
    modules: Vec<GoModule>,
    upstreams: Upstreams,
    cache: Arc<Cache>,
}

/// Where one module lives upstream.
#[derive(Clone)]
struct Resolved {
    upstream: Arc<dyn Upstream>,
    project: String,
    subdir: Option<String>,
    /// Major version from a `/vN` suffix (N ≥ 2); `None` means v0/v1.
    major: Option<u64>,
    artifactory_compat: bool,
}

/// The date the Artifactory pipeline started adding `version.txt` to uploaded module zips.
fn version_txt_cutoff() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 31, 0, 0, 0).unwrap()
}

/// What the Artifactory upload pipeline put in every module zip. Must stay byte-identical, or
/// `go.sum` hashes recorded against Artifactory stop matching.
const JFROG_NONCE: &str = "version: 1
type: go
resolver:
    repo: go-local
    serverId: Default-Server
deployer:
    repo: go-local
    serverId: Default-Server
";

impl Go {
    pub fn new(cfg: &GoConfig, upstreams: Upstreams, cache: Arc<Cache>) -> Self {
        Self {
            mount: cfg.mount.clone(),
            routes: cfg.routes.clone(),
            modules: cfg.modules.clone(),
            upstreams,
            cache,
        }
    }

    fn upstream(&self, name: &str) -> Result<Arc<dyn Upstream>, ProxyError> {
        self.upstreams.get(name).cloned().ok_or_else(|| {
            ProxyError::Internal(format!("upstream {name:?} vanished from the registry"))
        })
    }

    /// An exact `[[go.module]]` entry wins; otherwise the longest matching `[[go.route]]` prefix.
    fn resolve(&self, module: &str) -> Result<Resolved, ProxyError> {
        let (_, major) = split_major(module);
        if let Some(m) = self.modules.iter().find(|m| m.path == module) {
            debug!(module, project = %m.project, upstream = %m.upstream, "chose module override because its path matches exactly");
            return Ok(Resolved {
                upstream: self.upstream(&m.upstream)?,
                project: m.project.clone(),
                subdir: m.subdir.clone().filter(|s| !s.is_empty()),
                major,
                artifactory_compat: m.artifactory_compat,
            });
        }
        let route = self
            .routes
            .iter()
            .filter(|r| module.starts_with(&r.prefix))
            .max_by_key(|r| r.prefix.len())
            .ok_or_else(|| ProxyError::NotFound(format!("no route for module {module}")))?;
        let (base, _) = split_major(&module[route.prefix.len()..]);
        if base.is_empty() {
            return Err(ProxyError::NotFound(format!(
                "module {module} is only a route prefix"
            )));
        }
        let project = if route.project_prefix.is_empty() {
            base.to_string()
        } else {
            format!("{}/{}", route.project_prefix.trim_end_matches('/'), base)
        };
        debug!(module, %project, prefix = %route.prefix, upstream = %route.upstream, "chose route because it is the longest matching prefix");
        Ok(Resolved {
            upstream: self.upstream(&route.upstream)?,
            project,
            subdir: None,
            major,
            artifactory_compat: route.artifactory_compat,
        })
    }

    fn tag_name(r: &Resolved, version: &str) -> String {
        match &r.subdir {
            Some(d) => format!("{d}/{version}"),
            None => version.to_string(),
        }
    }

    async fn cached(&self, key: &str, note: &mut Note) -> Option<Bytes> {
        let hit = self.cache.get("go", key).await;
        note.cache = Some(if hit.is_some() {
            CacheOutcome::Hit
        } else {
            CacheOutcome::Miss
        });
        hit
    }

    #[instrument(skip(self, r), fields(project = %r.project), err(Display))]
    async fn list(&self, r: &Resolved) -> Result<Bytes, ProxyError> {
        let tags = r.upstream.tags(&r.project).await?;
        let total = tags.len();
        let versions: Vec<String> = tags
            .iter()
            .filter_map(|t| version_for_tag(&t.name, r.subdir.as_deref(), r.major))
            .collect();
        info!(total, kept = versions.len(), "listed versions");
        let mut body = versions.join("\n");
        if !body.is_empty() {
            body.push('\n');
        }
        Ok(Bytes::from(body))
    }

    async fn commit_time(&self, r: &Resolved, version: &str) -> Result<DateTime<Utc>, ProxyError> {
        let tag = r
            .upstream
            .tag(&r.project, &Self::tag_name(r, version))
            .await?;
        tag.time.ok_or_else(|| {
            ProxyError::Upstream(UpstreamError::Decode(format!(
                "tag {} has no commit time",
                tag.name
            )))
        })
    }

    #[instrument(skip(self, r), fields(project = %r.project), err(Display))]
    async fn info(&self, r: &Resolved, version: &str) -> Result<Bytes, ProxyError> {
        let time = self.commit_time(r, version).await?;
        let body = serde_json::json!({
            "Version": version,
            "Time": time.to_rfc3339_opts(SecondsFormat::Secs, true),
        });
        Ok(Bytes::from(body.to_string()))
    }

    #[instrument(skip(self, r), fields(project = %r.project), err(Display))]
    async fn go_mod(&self, r: &Resolved, module: &str, version: &str) -> Result<Bytes, ProxyError> {
        let path = match &r.subdir {
            Some(d) => format!("{d}/go.mod"),
            None => "go.mod".to_string(),
        };
        match r
            .upstream
            .file(&r.project, &path, &Self::tag_name(r, version))
            .await
        {
            Ok(b) => Ok(b),
            // A repository from before modules: `go` synthesizes this same go.mod itself.
            Err(UpstreamError::NotFound(_)) => {
                info!(
                    module,
                    version,
                    "no go.mod at tag; synthesizing a module line like the go command does"
                );
                Ok(Bytes::from(format!("module {module}\n")))
            }
            Err(e) => Err(e.into()),
        }
    }

    #[instrument(skip(self, r), fields(project = %r.project, compat = r.artifactory_compat), err(Display))]
    async fn zip(&self, r: &Resolved, module: &str, version: &str) -> Result<Bytes, ProxyError> {
        let archive = r
            .upstream
            .archive_zip(&r.project, &Self::tag_name(r, version))
            .await?;
        let pack = if r.artifactory_compat {
            let time = self.commit_time(r, version).await?;
            let version_txt = time >= version_txt_cutoff();
            debug!(%time, version_txt, "artifactory packing: version.txt included because the commit is on or after 2026-08-31");
            Pack::Artifactory { version_txt }
        } else {
            Pack::Standard {
                subdir: r.subdir.clone(),
            }
        };
        let (module, version) = (module.to_string(), version.to_string());
        let in_len = archive.len();
        let out =
            tokio::task::spawn_blocking(move || repackage(&archive, &module, &version, &pack))
                .await
                .map_err(|e| ProxyError::Internal(format!("repack task: {e}")))?
                .map_err(ProxyError::Internal)?;
        info!(
            archive_bytes = in_len,
            zip_bytes = out.len(),
            "repacked module zip"
        );
        Ok(Bytes::from(out))
    }
}

#[async_trait]
impl Ecosystem for Go {
    fn name(&self) -> &'static str {
        "go"
    }

    fn mount(&self) -> &str {
        &self.mount
    }

    async fn handle(&self, path: &str, note: &mut Note) -> Result<Served, ProxyError> {
        if path.ends_with("/@latest") {
            return Err(ProxyError::NotFound(
                "@latest is not served; go falls back to @v/list".into(),
            ));
        }
        let (enc_module, file) = path
            .rsplit_once("/@v/")
            .ok_or_else(|| ProxyError::NotFound(format!("not a GOPROXY path: {path}")))?;
        check_encoded(enc_module)?;
        check_encoded(file)?;
        let module = decode_case(enc_module)?;
        note.package = module.clone();
        note.file = file.to_string();
        let r = self.resolve(&module)?;
        note.upstream = Some(r.upstream.name().to_string());

        if file == "list" {
            note.cache = Some(CacheOutcome::Bypass);
            return Ok(Served {
                body: self.list(&r).await?,
                content_type: "text/plain; charset=utf-8",
            });
        }
        let (enc_version, ext) = file
            .rsplit_once('.')
            .ok_or_else(|| ProxyError::NotFound(format!("unknown GOPROXY file {file}")))?;
        let version = decode_case(enc_version)?;
        if version_for_tag(&version, None, r.major).is_none() {
            return Err(ProxyError::NotFound(format!(
                "{version} is not a tagged version of {module}"
            )));
        }
        let content_type = match ext {
            "info" => "application/json",
            "mod" => "text/plain; charset=utf-8",
            "zip" => "application/zip",
            _ => return Err(ProxyError::NotFound(format!("unknown GOPROXY file {file}"))),
        };
        let key = format!("{enc_module}/@v/{file}");
        if let Some(body) = self.cached(&key, note).await {
            return Ok(Served { body, content_type });
        }
        let body = match ext {
            "info" => self.info(&r, &version).await?,
            "mod" => self.go_mod(&r, &module, &version).await?,
            _ => self.zip(&r, &module, &version).await?,
        };
        self.cache.put("go", &key, &body).await;
        Ok(Served { body, content_type })
    }
}

/// Split a trailing `/vN` (N ≥ 2) off a module path.
fn split_major(path: &str) -> (&str, Option<u64>) {
    if let Some((base, last)) = path.rsplit_once('/')
        && let Some(n) = last.strip_prefix('v')
        && !n.is_empty()
        && n.bytes().all(|b| b.is_ascii_digit())
        && !n.starts_with('0')
        && let Ok(n) = n.parse::<u64>()
        && n >= 2
    {
        return (base, Some(n));
    }
    (path, None)
}

/// The module version a tag stands for, or `None` when the tag isn't one: wrong subdirectory
/// prefix, not semver, or a major version this module path doesn't own.
///
/// `subdir` is the module's directory inside the repo (tags look like `<subdir>/v1.2.3`);
/// `major` is `Some(n)` for a `/vN` module path and `None` for v0/v1 module paths.
fn version_for_tag(tag: &str, subdir: Option<&str>, major: Option<u64>) -> Option<String> {
    let version = tag.split("/").last().unwrap_or(tag);
    let pre = tag.strip_suffix(&format!("/{version}")).unwrap_or("");
    if let Some(m) = semver_major(version) {
        match subdir {
            None if !pre.is_empty() => return None,
            Some(subdir) if subdir != pre => return None,
            _ => {}
        }

        // A path without a /vN suffix owns v0 and v1 only; with one, exactly vN.
        // +incompatible versions are not served.
        match major {
            None if m > 1 => return None,
            Some(major) if m != major => return None,
            _ => {}
        }

        Some(String::from(version))
    } else {
        None
    }
}

/// The major version of a Go semver string (`v1.2.3`, `v2.0.0-rc.1+meta`), or `None` if it
/// isn't one. Leading zeros and empty components are rejected, as `golang.org/x/mod/semver` does.
fn semver_major(v: &str) -> Option<u64> {
    let rest = v.strip_prefix('v')?;
    let (core, _) = rest.split_once('+').map_or((rest, ""), |(c, b)| (c, b));
    let (core, pre) = core
        .split_once('-')
        .map_or((core, None), |(c, p)| (c, Some(p)));
    if let Some(pre) = pre
        && (pre.is_empty() || pre.split('.').any(|p| p.is_empty()))
    {
        return None;
    }
    let nums: Vec<&str> = core.split('.').collect();
    if nums.len() != 3 {
        return None;
    }
    for n in &nums {
        if n.is_empty()
            || !n.bytes().all(|b| b.is_ascii_digit())
            || (n.len() > 1 && n.starts_with('0'))
        {
            return None;
        }
    }
    nums[0].parse().ok()
}

/// Reject anything that isn't a plausible case-encoded module path or file name, before it is
/// used as a cache path or an upstream path.
fn check_encoded(s: &str) -> Result<(), ProxyError> {
    let ok = !s.is_empty()
        && !s.starts_with('/')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-._~/!+".contains(&b))
        && s.split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..");
    if ok {
        Ok(())
    } else {
        Err(ProxyError::NotFound(format!(
            "invalid module path or file: {s}"
        )))
    }
}

/// Undo the GOPROXY case encoding: `!a` → `A`.
fn decode_case(s: &str) -> Result<String, ProxyError> {
    let mut out = String::with_capacity(s.len());
    let mut bang = false;
    for c in s.chars() {
        if bang {
            if !c.is_ascii_lowercase() {
                return Err(ProxyError::NotFound(format!("bad case escape in {s}")));
            }
            out.push(c.to_ascii_uppercase());
            bang = false;
        } else if c == '!' {
            bang = true;
        } else {
            out.push(c);
        }
    }
    if bang {
        return Err(ProxyError::NotFound(format!("dangling case escape in {s}")));
    }
    Ok(out)
}

#[derive(Debug, Clone)]
enum Pack {
    /// `golang.org/x/mod/zip` rules: only the module's files, no nested modules, no vendored
    /// packages, no VCS directories.
    Standard { subdir: Option<String> },
    /// Byte-for-byte what the Artifactory pipeline uploaded: every archive file plus the JFrog
    /// metadata file (and `version.txt` for newer commits).
    Artifactory { version_txt: bool },
}

/// Turn a forge archive (one top-level directory) into a module zip with `module@version/` paths.
fn repackage(archive: &[u8], module: &str, version: &str, pack: &Pack) -> Result<Vec<u8>, String> {
    let mut zin =
        zip::ZipArchive::new(Cursor::new(archive)).map_err(|e| format!("reading archive: {e}"))?;
    let mut files: Vec<(String, Vec<u8>)> = Vec::with_capacity(zin.len() + 2);
    if let Pack::Artifactory { version_txt } = pack {
        files.push((
            ".jfrog/projects/go.yaml".into(),
            JFROG_NONCE.as_bytes().to_vec(),
        ));
        if *version_txt {
            files.push((
                "version.txt".into(),
                format!("{}\n", version.trim_start_matches('v')).into_bytes(),
            ));
        }
    }
    for i in 0..zin.len() {
        let mut f = zin
            .by_index(i)
            .map_err(|e| format!("archive entry {i}: {e}"))?;
        let name = f.name().to_string();
        let Some((_, rest)) = name.split_once('/') else {
            continue;
        };
        if rest.is_empty() || rest.ends_with('/') {
            continue;
        }
        let mut content = Vec::with_capacity(f.size() as usize);
        f.read_to_end(&mut content)
            .map_err(|e| format!("reading {name}: {e}"))?;
        files.push((rest.to_string(), content));
    }

    if let Pack::Standard { subdir } = pack {
        files = standard_filter(files, subdir.as_deref());
    }

    let mut zout = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let prefix = format!("{module}@{version}/");
    for (name, content) in &files {
        zout.start_file(format!("{prefix}{name}"), opts)
            .map_err(|e| format!("writing {name}: {e}"))?;
        zout.write_all(content)
            .map_err(|e| format!("writing {name}: {e}"))?;
    }
    Ok(zout
        .finish()
        .map_err(|e| format!("finishing zip: {e}"))?
        .into_inner())
}

fn standard_filter(files: Vec<(String, Vec<u8>)>, subdir: Option<&str>) -> Vec<(String, Vec<u8>)> {
    // Re-root at the module directory.
    let files: Vec<(String, Vec<u8>)> = match subdir {
        Some(d) => {
            let p = format!("{}/", d.trim_end_matches('/'));
            files
                .into_iter()
                .filter_map(|(n, c)| n.strip_prefix(&p).map(|r| (r.to_string(), c)))
                .collect()
        }
        None => files,
    };
    // Directories (other than the root) holding their own go.mod are separate modules.
    let nested: Vec<String> = files
        .iter()
        .filter_map(|(n, _)| n.strip_suffix("/go.mod").map(|d| format!("{d}/")))
        .collect();
    files
        .into_iter()
        .filter(|(n, _)| {
            !nested.iter().any(|d| n.starts_with(d.as_str()))
                && !n
                    .split('/')
                    .any(|seg| matches!(seg, ".git" | ".hg" | ".svn" | ".bzr"))
                && !is_vendored_package(n)
        })
        .collect()
}

/// Mirrors `isVendoredPackage` in golang.org/x/mod/zip: files in a vendor directory's
/// subdirectories are dropped, files directly in `vendor/` (modules.txt) are kept.
fn is_vendored_package(name: &str) -> bool {
    let i = if let Some(rest) = name.strip_prefix("vendor/") {
        rest
    } else if let Some(j) = name.find("/vendor/") {
        &name[j + "/vendor/".len()..]
    } else {
        return false;
    };
    i.contains('/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    #[test]
    fn decodes_case_escapes() {
        assert_eq!(
            decode_case("github.com/!burnt!sushi/toml").unwrap(),
            "github.com/BurntSushi/toml"
        );
        assert!(decode_case("a/!").is_err());
        assert!(decode_case("a/!1").is_err());
    }

    #[test]
    fn rejects_traversal_and_uppercase() {
        assert!(check_encoded("gitlab.example.com/a/b").is_ok());
        assert!(check_encoded("a/../b").is_err());
        assert!(check_encoded("a//b").is_err());
        assert!(check_encoded("/a").is_err());
        assert!(check_encoded("A/b").is_err());
    }

    #[test]
    fn splits_major_suffix() {
        assert_eq!(split_major("x/mod/v2"), ("x/mod", Some(2)));
        assert_eq!(split_major("x/lib"), ("x/lib", None));
        assert_eq!(split_major("x/v1"), ("x/v1", None));
        assert_eq!(split_major("x/v02"), ("x/v02", None));
    }

    #[test]
    fn semver_major_follows_go_rules() {
        assert_eq!(semver_major("v0.7.0"), Some(0));
        assert_eq!(semver_major("v2.38.4"), Some(2));
        assert_eq!(semver_major("v1.0.0-rc.1+build.5"), Some(1));
        assert_eq!(semver_major("v1.0"), None);
        assert_eq!(semver_major("1.0.0"), None);
        assert_eq!(semver_major("v01.0.0"), None);
        assert_eq!(semver_major("v1.0.0-"), None);
    }

    #[test]
    fn tags_map_to_versions() {
        assert_eq!(
            version_for_tag("v0.7.0", None, None).as_deref(),
            Some("v0.7.0")
        );
        assert_eq!(
            version_for_tag("v1.2.3", None, None).as_deref(),
            Some("v1.2.3")
        );
        assert_eq!(version_for_tag("v2.0.0", None, None), None);
        assert_eq!(
            version_for_tag("v2.38.4", None, Some(2)).as_deref(),
            Some("v2.38.4")
        );
        assert_eq!(version_for_tag("v1.9.0", None, Some(2)), None);
        assert_eq!(version_for_tag("release-1", None, None), None);
        assert_eq!(
            version_for_tag("api/v1.4.0", Some("api"), None).as_deref(),
            Some("v1.4.0")
        );
        assert_eq!(version_for_tag("v1.4.0", Some("api"), None), None);
        assert_eq!(version_for_tag("other/v1.4.0", Some("api"), None), None);
        assert_eq!(version_for_tag("other/v1.4.0", None, None), None);
        assert_eq!(version_for_tag("api/v2.0.0", Some("api"), None), None);
        assert_eq!(
            version_for_tag("api/v2.1.0", Some("api"), Some(2)).as_deref(),
            Some("v2.1.0")
        );
        assert_eq!(
            version_for_tag("a/b/v1.0.0", Some("a/b"), None).as_deref(),
            Some("v1.0.0")
        );
    }

    fn archive(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default();
        for (n, c) in entries {
            if n.ends_with('/') {
                w.add_directory(n.trim_end_matches('/'), o).unwrap();
            } else {
                w.start_file(*n, o).unwrap();
                w.write_all(c.as_bytes()).unwrap();
            }
        }
        w.finish().unwrap().into_inner()
    }

    fn names(zip_bytes: &[u8]) -> Vec<String> {
        let mut z = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let mut v: Vec<String> = (0..z.len())
            .map(|i| z.by_index(i).unwrap().name().to_string())
            .collect();
        v.sort();
        v
    }

    /// The `h1:` hash `go.sum` records: golang.org/x/mod/sumdb/dirhash.Hash1 over the zip.
    fn h1(zip_bytes: &[u8]) -> String {
        let mut z = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let mut lines: Vec<(String, String)> = Vec::new();
        for i in 0..z.len() {
            let mut f = z.by_index(i).unwrap();
            let mut c = Vec::new();
            f.read_to_end(&mut c).unwrap();
            lines.push((f.name().to_string(), format!("{:x}", Sha256::digest(&c))));
        }
        lines.sort();
        let mut s = String::new();
        for (n, h) in lines {
            s.push_str(&format!("{h}  {n}\n"));
        }
        format!(
            "h1:{}",
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(s.as_bytes()))
        )
    }

    #[test]
    fn standard_pack_follows_module_zip_rules() {
        let a = archive(&[
            ("proj-v1.0.0-abc/", ""),
            ("proj-v1.0.0-abc/go.mod", "module example.com/proj\n"),
            ("proj-v1.0.0-abc/main.go", "package main\n"),
            ("proj-v1.0.0-abc/vendor/modules.txt", "# x\n"),
            ("proj-v1.0.0-abc/vendor/x/y.go", "package y\n"),
            (
                "proj-v1.0.0-abc/tools/go.mod",
                "module example.com/proj/tools\n",
            ),
            ("proj-v1.0.0-abc/tools/t.go", "package tools\n"),
        ]);
        let out = repackage(
            &a,
            "example.com/proj",
            "v1.0.0",
            &Pack::Standard { subdir: None },
        )
        .unwrap();
        assert_eq!(
            names(&out),
            vec![
                "example.com/proj@v1.0.0/go.mod",
                "example.com/proj@v1.0.0/main.go",
                "example.com/proj@v1.0.0/vendor/modules.txt",
            ]
        );
    }

    #[test]
    fn standard_pack_reroots_subdir_modules() {
        let a = archive(&[
            ("p-x/api/go.mod", "module m/api\n"),
            ("p-x/api/a.go", "package api\n"),
            ("p-x/root.go", "x"),
        ]);
        let out = repackage(
            &a,
            "m/api",
            "v1.4.0",
            &Pack::Standard {
                subdir: Some("api".into()),
            },
        )
        .unwrap();
        assert_eq!(
            names(&out),
            vec!["m/api@v1.4.0/a.go", "m/api@v1.4.0/go.mod"]
        );
    }

    #[test]
    fn artifactory_pack_adds_jfrog_metadata_and_keeps_everything() {
        let a = archive(&[
            ("p-x/", ""),
            ("p-x/go.mod", "module m\n"),
            ("p-x/vendor/x/y.go", "package y\n"),
        ]);
        let old = repackage(&a, "m", "v0.7.0", &Pack::Artifactory { version_txt: false }).unwrap();
        assert_eq!(
            names(&old),
            vec![
                "m@v0.7.0/.jfrog/projects/go.yaml",
                "m@v0.7.0/go.mod",
                "m@v0.7.0/vendor/x/y.go"
            ]
        );
        let new = repackage(&a, "m", "v0.8.0", &Pack::Artifactory { version_txt: true }).unwrap();
        assert!(names(&new).contains(&"m@v0.8.0/version.txt".to_string()));
        // Hashes depend only on names and contents, so repacking twice is stable.
        assert_eq!(
            h1(&old),
            h1(&repackage(&a, "m", "v0.7.0", &Pack::Artifactory { version_txt: false }).unwrap())
        );
    }
}
