//! The Vignette OBS runtime as a library: follow a show's stream and converge OBS Studio to each
//! snapshot over obs-websocket.
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use vignette_obs::{ObsRuntime, stream};
//!
//! let runtime = ObsRuntime::builder().url("ws://127.0.0.1:4455").build()?;
//! let _following = runtime.follow(stream::connect("http://localhost:4173/stream", Default::default())?);
//! runtime.settled(1).await?;
//! # Ok(()) }
//! ```
//!
//! It never touches OBS resources outside `vignette/<show>`. Plugins render source kinds:
//! implement [`ObsSourcePlugin`] and register it with [`ObsRuntimeBuilder::plugin`], or run one in
//! another process with [`process_plugin::ProcessPlugin`].

pub mod audio;
pub mod clock;
pub mod directory;
pub mod execute;
pub mod json;
mod medium;
pub mod model;
pub mod naming;
pub mod obs;
pub mod observe;
pub mod plan;
pub mod plugin;
#[cfg(feature = "process-plugins")]
pub mod process_plugin;
mod runtime;
#[cfg(feature = "builtins")]
pub mod sources;
pub mod stack;

pub use vignette_target::{assets, status, stream};

pub use plugin::{BoxFuture, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, Readiness, Updated};
pub use runtime::{BuildError, Following, ObsRuntime, ObsRuntimeBuilder, RetryOptions, SettleError};
pub use status::TargetStatus;
