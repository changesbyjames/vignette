//! A show's assets as local files OBS loads: each downloaded once, verified against its `sha256-`
//! hash, and kept at `<dir>/<hex digest><extension>` (`obs/asset-store.ts`). Files outlive the
//! runtime, because OBS reloads the inputs naming them whenever it starts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use sha2::{Digest, Sha256};

use crate::stream::AssetEntry;

/// Downloads one asset's bytes.
pub type AssetFetcher =
    Arc<dyn Fn(AssetEntry) -> crate::plugin::BoxFuture<'static, Result<Vec<u8>, String>> + Send + Sync>;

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

    /// Deletes every stored file whose hash is not among `keep`.
    pub async fn evict(&self, keep: &[AssetEntry]) {
        let keep: Vec<String> = keep.iter().map(|entry| entry.hash.to_string()).collect();
        let gone: Vec<PathBuf> = {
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

/// Downloads assets from `serve.assets` + name.
#[cfg(feature = "sse")]
pub fn serve_fetcher(base: Option<String>) -> AssetFetcher {
    let client = reqwest::Client::new();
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
