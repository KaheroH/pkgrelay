//! On-disk cache of immutable artifacts, one directory per ecosystem: `<root>/<ecosystem>/<key>`.
//!
//! Only content addressed by an exact version goes in (Go `.info`, `.mod`, `.zip`); listings
//! always go upstream. Writes land in a temp file and are renamed into place, so a reader never
//! sees half a zip.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, instrument, warn};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct CacheStats {
    pub entries: u64,
    pub bytes: u64,
}

pub struct Cache {
    root: PathBuf,
    stats: Mutex<CacheStats>,
}

impl Cache {
    #[instrument(fields(root = %root.display()))]
    pub fn open(root: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&root)?;
        let stats = scan(&root);
        info!(entries = stats.entries, bytes = stats.bytes, "cache opened");
        Ok(Self { root, stats: Mutex::new(stats) })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn stats(&self) -> CacheStats {
        *self.stats.lock().expect("cache stats lock")
    }

    fn path(&self, ecosystem: &str, key: &str) -> Option<PathBuf> {
        let safe = !key.is_empty()
            && !key.starts_with('/')
            && key.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
            && !ecosystem.contains('/');
        safe.then(|| self.root.join(ecosystem).join(key))
    }

    pub async fn get(&self, ecosystem: &str, key: &str) -> Option<Bytes> {
        let path = self.path(ecosystem, key)?;
        match tokio::fs::read(&path).await {
            Ok(b) => {
                debug!(ecosystem, key, bytes = b.len(), "cache hit");
                Some(Bytes::from(b))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                debug!(ecosystem, key, "cache miss");
                None
            }
            Err(e) => {
                warn!(ecosystem, key, error = %e, "cache read failed; treating as a miss and fetching upstream");
                None
            }
        }
    }

    pub async fn put(&self, ecosystem: &str, key: &str, body: &Bytes) {
        let Some(path) = self.path(ecosystem, key) else {
            warn!(ecosystem, key, "refusing to cache an unsafe key");
            return;
        };
        let result = async {
            if let Some(dir) = path.parent() {
                tokio::fs::create_dir_all(dir).await?;
            }
            let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
            tokio::fs::write(&tmp, body).await?;
            tokio::fs::rename(&tmp, &path).await
        }
        .await;
        match result {
            Ok(()) => {
                let mut s = self.stats.lock().expect("cache stats lock");
                s.entries += 1;
                s.bytes += body.len() as u64;
                debug!(ecosystem, key, bytes = body.len(), "cached");
            }
            Err(e) => warn!(ecosystem, key, error = %e, "cache write failed; the response is still served"),
        }
    }

    /// Remove everything under `<ecosystem>/<prefix>`, or the whole cache when both are `None`.
    #[instrument(skip(self), ret)]
    pub fn purge(&self, ecosystem: Option<&str>, prefix: Option<&str>) -> Result<CacheStats, String> {
        let target = match (ecosystem, prefix) {
            (None, _) => self.root.clone(),
            (Some(e), None) => self.root.join(e),
            (Some(e), Some(p)) => self.path(e, p).ok_or_else(|| format!("unsafe purge path {e}/{p}"))?,
        };
        if !target.exists() {
            return Ok(CacheStats::default());
        }
        let removed = scan(&target);
        let res = if target.is_dir() { std::fs::remove_dir_all(&target) } else { std::fs::remove_file(&target) };
        res.map_err(|e| format!("removing {}: {e}", target.display()))?;
        std::fs::create_dir_all(&self.root).map_err(|e| e.to_string())?;
        let mut s = self.stats.lock().expect("cache stats lock");
        s.entries = s.entries.saturating_sub(removed.entries);
        s.bytes = s.bytes.saturating_sub(removed.bytes);
        Ok(removed)
    }
}

fn scan(path: &Path) -> CacheStats {
    let mut s = CacheStats::default();
    let Ok(meta) = std::fs::metadata(path) else { return s };
    if meta.is_file() {
        return CacheStats { entries: 1, bytes: meta.len() };
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                Ok(m) => {
                    s.entries += 1;
                    s.bytes += m.len();
                }
                Err(_) => {}
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn put_get_purge_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::open(dir.path().join("c")).unwrap();
        c.put("go", "m/@v/v1.0.0.mod", &Bytes::from_static(b"module m\n")).await;
        c.put("go", "n/@v/v1.0.0.mod", &Bytes::from_static(b"module n\n")).await;
        assert_eq!(c.get("go", "m/@v/v1.0.0.mod").await.unwrap(), Bytes::from_static(b"module m\n"));
        assert_eq!(c.stats().entries, 2);
        let removed = c.purge(Some("go"), Some("m")).unwrap();
        assert_eq!(removed.entries, 1);
        assert!(c.get("go", "m/@v/v1.0.0.mod").await.is_none());
        assert_eq!(c.stats().entries, 1);
    }

    #[tokio::test]
    async fn unsafe_keys_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::open(dir.path().join("c")).unwrap();
        c.put("go", "../escape", &Bytes::from_static(b"x")).await;
        assert!(!dir.path().join("escape").exists());
        assert!(c.get("go", "../escape").await.is_none());
    }
}
