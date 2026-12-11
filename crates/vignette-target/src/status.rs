//! What the runtime reports: `TargetStatus`, the one status shape every Vignette target shares,
//! and the JSON line `--status-json` writes (`statusRecord` in `cli/obs.ts`).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// Where the runtime is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// No stream yet.
    Idle,
    /// Downloading the setup's assets.
    DownloadingAssets,
    /// Converging a revision.
    Synchronising,
    /// The desired revision is settled.
    Settled,
    /// A revision or the stream failed.
    Error,
    /// Shut down.
    Disposed,
}

/// The newest revision asked for and the newest fully applied.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    /// The newest revision received.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired: Option<i64>,
    /// The newest revision applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled: Option<i64>,
}

/// Progress of the asset stage. `failed` lists asset names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetProgress {
    /// Assets stored.
    pub done: usize,
    /// Assets in the manifest.
    pub total: usize,
    /// Assets that failed.
    pub failed: Vec<String>,
}

/// One source's plugin handle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceStatus {
    /// Its plugin is creating it.
    Preparing,
    /// It has a handle.
    Live,
    /// Its plugin failed; see `source_errors`.
    Error,
}

/// The OBS connection's phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConnectionPhase {
    /// Connecting.
    Connecting,
    /// Connected.
    Open,
    /// Waiting to reconnect.
    RetryWait,
    /// Closed for good: OBS invalidated the session.
    Closed,
}

/// The OBS connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    /// Its phase.
    pub phase: ConnectionPhase,
    /// Why the last attempt failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The runtime's observable state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetStatus {
    /// Its phase.
    pub phase: Phase,
    /// Its revisions.
    #[serde(default)]
    pub revision: Revision,
    /// The asset stage, after a setup that names assets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assets: Option<AssetProgress>,
    /// Handle state per source ID.
    #[serde(default)]
    pub sources: IndexMap<String, SourceStatus>,
    /// Whether the medium has drawn each source a `<Pending>` boundary waits on, by source ID: later
    /// than `live`, which only says the handle exists. Only the content of boundaries is listed.
    #[serde(default)]
    pub ready: IndexMap<String, bool>,
    /// Why each failed source failed.
    #[serde(default)]
    pub source_errors: IndexMap<String, String>,
    /// The failure behind the `error` phase, or the last failed revision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The OBS connection, from its first attempt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<Connection>,
}

impl Default for TargetStatus {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            revision: Revision::default(),
            assets: None,
            sources: IndexMap::new(),
            ready: IndexMap::new(),
            source_errors: IndexMap::new(),
            error: None,
            connection: None,
        }
    }
}

impl TargetStatus {
    /// The status as one JSON line, as `vignette obs --status-json` writes it.
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// One human-readable line, as `vignette obs` prints it: [`describe_as`](Self::describe_as)
    /// with `obs`.
    pub fn describe(&self) -> String {
        self.describe_as("obs")
    }

    /// One human-readable line starting with `label`: the phase, asset progress, the settled
    /// revision, the connection unless it is open, sources still preparing, failed sources, and
    /// any error.
    pub fn describe_as(&self, label: &str) -> String {
        let phase = serde_json::to_value(self.phase)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let mut parts = vec![format!("{label}: {phase}")];
        if let (Phase::DownloadingAssets, Some(assets)) = (self.phase, &self.assets) {
            parts.push(format!("{}/{} assets", assets.done, assets.total));
        }
        if let (Phase::Settled, Some(settled)) = (self.phase, self.revision.settled) {
            parts.push(format!("r{settled}"));
        }
        if let Some(connection) = &self.connection
            && connection.phase != ConnectionPhase::Open
        {
            let phase = serde_json::to_value(connection.phase)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default();
            let reason = connection.error.as_deref().map(|error| format!(": {error}")).unwrap_or_default();
            parts.push(format!("({phase}{reason})"));
        }
        let preparing: Vec<&str> = self
            .sources
            .iter()
            .filter(|(_, status)| **status == SourceStatus::Preparing)
            .map(|(id, _)| id.as_str())
            .collect();
        if !preparing.is_empty() {
            let more = if preparing.len() > 3 { format!(" and {} more", preparing.len() - 3) } else { String::new() };
            parts.push(format!(
                "(preparing {}{more})",
                preparing.iter().take(3).copied().collect::<Vec<_>>().join(", ")
            ));
        }
        for (id, error) in &self.source_errors {
            parts.push(format!("- source '{id}' failed: {error}"));
        }
        if let Some(error) = &self.error {
            parts.push(format!("- {error}"));
        }
        parts.join(" ")
    }
}
