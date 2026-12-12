//! Where the runtime keeps the files OBS loads by default.

use std::path::PathBuf;

/// `vignette/obs` in the user's cache directory: `%LOCALAPPDATA%` on Windows, `~/Library/Caches`
/// on macOS, `$XDG_CACHE_HOME` or `~/.cache` elsewhere. Not the temp directory: OBS saves the
/// paths of the files kept here in its scene collection, and the OS empties temp directories.
pub fn default_directory() -> PathBuf {
    cache_root().join("vignette").join("obs")
}

fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}

fn cache_root() -> PathBuf {
    if cfg!(windows) {
        return std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join("AppData").join("Local"));
    }
    if cfg!(target_os = "macos") {
        return home().join("Library").join("Caches");
    }
    std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".cache"))
}
