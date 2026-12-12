//! What every Rust target of a [Vignette](https://github.com/changesbyjames/vignette) show needs:
//! the stream's message types and readers, the status a target reports, and the store that keeps a
//! show's assets as local files. `vignette-obs` and `vignette-native` are built on it.

use std::future::Future;
use std::pin::Pin;

pub mod assets;
pub mod kernel;
pub mod rpc;
pub mod serve;
pub mod status;
pub mod stream;
pub mod text_page;
#[cfg(feature = "tls")]
pub mod tls;

pub use status::TargetStatus;

/// A boxed, sendable future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
