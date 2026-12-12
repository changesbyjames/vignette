//! A show's assets as local files: each downloaded once, verified against its `sha256-` hash, and
//! kept at `<dir>/<hex digest><extension>`. Files outlive the runtime, because OBS reloads the inputs
//! naming them whenever it starts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use sha2::{Digest, Sha256};

use crate::stream::AssetEntry;

/// Downloads one asset's bytes.
pub type AssetFetcher = Arc<dyn Fn(AssetEntry) -> crate::BoxFuture<'static, Result<Vec<u8>, String>> + Send + Sync>;

/// The content-addressed file store.
#[derive(Debug)]
pub struct AssetStore {
    dir: PathBuf,
    /// Stored files by hash.
    stored: Mutex<HashMap<String, PathBuf>>,
    /// Hashes by asset name, for the current manifest.
    names: Mutex<HashMap<String, String>>,
}

impl AssetStore {
    /// A store keeping files in `dir`.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, stored: Mutex::new(HashMap::new()), names: Mutex::new(HashMap::new()) }
    }

    /// The file of an ensured asset, by name.
    pub fn resolve(&self, name: &str) -> Result<PathBuf, String> {
        let names = self.names.lock().expect("asset names");
        let hash = names.get(name).ok_or_else(|| format!("Asset \"{name}\" is not in the show's manifest."))?;
        self.stored
            .lock()
            .expect("stored assets")
            .get(hash)
            .cloned()
            .ok_or_else(|| format!("Asset \"{name}\" has not been downloaded."))
    }

    /// Downloads, verifies and stores every entry not stored yet, reporting each as it finishes.
    /// Fails, after reporting each, if any failed.
    pub async fn ensure(
        self: &Arc<Self>,
        entries: &[AssetEntry],
        fetch: AssetFetcher,
        progress: impl Fn(&str, Option<String>) + Send + Sync,
    ) -> Result<(), String> {
        {
            let mut names = self.names.lock().expect("asset names");
            *names = entries.iter().map(|entry| (entry.name.to_string(), entry.hash.to_string())).collect();
        }
        let downloads = entries.iter().map(|entry| {
            let store = Arc::clone(self);
            let fetch = Arc::clone(&fetch);
            let entry = entry.clone();
            async move {
                let result = store.download(entry.clone(), fetch).await;
                (entry.name.to_string(), result)
            }
        });
        let mut failed = Vec::new();
        for (name, result) in futures_util::future::join_all(downloads).await {
            match result {
                Ok(()) => progress(&name, None),
                Err(error) => {
                    progress(&name, Some(error.clone()));
                    failed.push(format!("{name}: {error}"));
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("Assets failed to download: {}", failed.join("; "))) }
    }

    async fn download(&self, entry: AssetEntry, fetch: AssetFetcher) -> Result<(), String> {
        let hash = entry.hash.to_string();
        let path = self.dir.join(file_name(&entry));
        if self.stored.lock().expect("stored assets").contains_key(&hash) {
            return Ok(());
        }
        // A file from an earlier run with the right content needs no download.
        if let Ok(bytes) = tokio::fs::read(&path).await
            && verify(&hash, &bytes)
        {
            self.stored.lock().expect("stored assets").insert(hash, path);
            return Ok(());
        }
        let bytes = fetch(entry.clone()).await?;
        if !verify(&hash, &bytes) {
            return Err(format!("Asset \"{}\" does not match its hash {hash}.", entry.name.as_str()));
        }
        tokio::fs::create_dir_all(&self.dir).await.map_err(|error| error.to_string())?;
        tokio::fs::write(&path, &bytes).await.map_err(|error| error.to_string())?;
        self.stored.lock().expect("stored assets").insert(hash, path);
        Ok(())
    }

    /// Deletes every stored file whose hash is not among `keep`, nor in the manifest the newest
    /// [`ensure`](Self::ensure) stores: an eviction that runs late, after another setup's assets were
    /// ensured, must not delete them.
    pub async fn evict(&self, keep: &[AssetEntry]) {
        let gone: Vec<PathBuf> = {
            let names = self.names.lock().expect("asset names");
            let keep: Vec<String> =
                keep.iter().map(|entry| entry.hash.to_string()).chain(names.values().cloned()).collect();
            let mut stored = self.stored.lock().expect("stored assets");
            let gone = stored.iter().filter(|(hash, _)| !keep.contains(hash)).map(|(_, path)| path.clone()).collect();
            stored.retain(|hash, _| keep.contains(hash));
            gone
        };
        for path in gone {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

/// `<hex digest><extension>`: content-addressed, and still recognisable to OBS by extension.
fn file_name(entry: &AssetEntry) -> String {
    let digest = base64::engine::general_purpose::STANDARD
        .decode(entry.hash.trim_start_matches("sha256-"))
        .map(hex::encode)
        .unwrap_or_default();
    let extension = Path::new(entry.name.as_str())
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    format!("{digest}{extension}")
}

fn verify(hash: &str, bytes: &[u8]) -> bool {
    let actual = format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(Sha256::digest(bytes)));
    actual == hash
}

/// How long an asset download may wait to connect, and between reads, before it fails: a server
/// that stalls would otherwise hold the setup (and every update after it) for good.
#[cfg(feature = "sse")]
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
#[cfg(feature = "sse")]
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Downloads assets from `serve.assets` + name.
#[cfg(feature = "sse")]
pub fn serve_fetcher(base: Option<String>) -> AssetFetcher {
    serve_fetcher_with(base, CONNECT_TIMEOUT, READ_TIMEOUT)
}

#[cfg(feature = "sse")]
fn serve_fetcher_with(base: Option<String>, connect: std::time::Duration, read: std::time::Duration) -> AssetFetcher {
    crate::tls::install_default_provider();
    let client = reqwest::Client::builder()
        .connect_timeout(connect)
        .read_timeout(read)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    Arc::new(move |entry: AssetEntry| {
        let client = client.clone();
        let base = base.clone();
        Box::pin(async move {
            let base = base.ok_or_else(|| {
                "MISSING_SERVE: the setup lists assets but publishes no serve.assets location to fetch them from."
                    .to_owned()
            })?;
            let url = url::Url::parse(&base)
                .and_then(|base| base.join(entry.name.as_str()))
                .map_err(|error| error.to_string())?;
            let response = client.get(url).send().await.map_err(|error| error.to_string())?;
            if !response.status().is_success() {
                return Err(format!(
                    "Asset \"{}\" download failed with HTTP {}.",
                    entry.name.as_str(),
                    response.status().as_u16()
                ));
            }
            response.bytes().await.map(|bytes| bytes.to_vec()).map_err(|error| error.to_string())
        })
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use super::*;

    fn entry(name: &str, bytes: &[u8]) -> AssetEntry {
        let hash = format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(Sha256::digest(bytes)));
        serde_json::from_value(serde_json::json!({ "name": name, "hash": hash })).expect("an asset entry")
    }

    fn fetcher(files: HashMap<String, Vec<u8>>) -> AssetFetcher {
        Arc::new(move |entry: AssetEntry| {
            let bytes = files.get(entry.name.as_str()).cloned();
            Box::pin(async move { bytes.ok_or_else(|| "missing".to_owned()) })
        })
    }

    /// The native engine evicts what one setup does not list after ensuring its assets, in a task
    /// of its own. When that task ran after the next setup's assets were ensured, it deleted them.
    #[tokio::test]
    async fn a_late_eviction_keeps_the_newest_manifest() {
        let dir = std::env::temp_dir().join(format!("vignette-assets-{}", std::process::id()));
        let store = Arc::new(AssetStore::new(dir.clone()));
        let first = vec![entry("a.png", b"first")];
        let second = vec![entry("b.png", b"second")];
        let files = HashMap::from([("a.png".to_owned(), b"first".to_vec()), ("b.png".to_owned(), b"second".to_vec())]);
        store.ensure(&first, fetcher(files.clone()), |_, _| {}).await.expect("first");
        store.ensure(&second, fetcher(files), |_, _| {}).await.expect("second");
        // The first setup's eviction, late.
        store.evict(&first).await;
        let path = store.resolve("b.png").expect("b.png resolves");
        assert!(path.exists(), "the newest setup's asset was deleted");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A server that accepts and then says nothing fails the download after the read timeout,
    /// rather than holding the setup for good.
    #[cfg(feature = "sse")]
    #[tokio::test]
    async fn a_stalled_server_fails_the_download() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a listener");
        let base = format!("http://{}/", listener.local_addr().expect("an address"));
        let held = tokio::spawn(async move {
            let mut connections = Vec::new();
            while let Ok((connection, _)) = listener.accept().await {
                connections.push(connection);
            }
        });
        let fetch = serve_fetcher_with(Some(base), Duration::from_secs(2), Duration::from_millis(300));
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(10), fetch(entry("a.png", b"x"))).await;
        assert!(matches!(result, Ok(Err(_))), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        held.abort();
    }

    /// Whatever an asset is called, its file stays in the store's directory.
    #[test]
    fn file_names_stay_in_the_directory() {
        for name in ["../../etc/passwd", "a/../../b.png", "..", "x.png/..", "C:\\evil.exe", "a.b\\..\\..\\c"] {
            let file = file_name(&entry(name, b"x"));
            assert!(!file.contains('/') && file != ".." && !file.is_empty(), "{name:?} became {file:?}");
            #[cfg(windows)]
            assert!(!file.contains('\\'), "{name:?} became {file:?}");
        }
    }
}
