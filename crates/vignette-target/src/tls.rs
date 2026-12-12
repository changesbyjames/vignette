//! The rustls crypto provider for the stream readers and asset downloads.
//!
//! Vignette builds rustls on `ring` only, never `aws-lc-rs`, and its HTTP client (reqwest) takes no
//! provider of its own: it uses the process default. Every client this crate builds calls
//! [`install_default_provider`] first, which installs `ring` as the process default unless the
//! program already installed one. A program that wants another provider installs it before it
//! starts a stream; one that installs `ring` itself loses nothing.

/// Installs rustls's `ring` provider as the process default, unless a default is already
/// installed. Cheap and idempotent: call it before building any TLS client.
pub fn install_default_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // Losing a race to another thread's install is fine: either way a default is installed.
        // rustls 0.23.48 deprecates `ring::default_provider` because ring has no post-quantum key
        // exchange; it is still the provider, and has no replacement.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}
