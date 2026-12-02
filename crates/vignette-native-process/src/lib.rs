//! Run [Vignette](https://github.com/changesbyjames/vignette)'s native runtime (`vignette-native`)
//! from another program, as a supervised child process, and write source plugins for it, without
//! linking the runtime (FFmpeg, Chromium, wgpu) into that program.
//!
//! - [`process`]: [`NativeProcess`], the runtime as a supervised child process.
//! - [`plugin`]: source plugins for the runtime, as their own executables ([`plugin::serve`]).
//! - [`protocol`]: the control protocol the runtime speaks with `--control`, and its configuration
//!   and statistics types.
//!
//! ```no_run
//! # async fn example() {
//! use vignette_native_process::{NativeProcess, NativeProcessOptions};
//! use vignette_native_process::protocol::{OutputConfig, OutputKind, ProgramConfig};
//!
//! let runtime = NativeProcess::spawn(NativeProcessOptions::new("/opt/vignette-native/vignette-native"));
//! let outputs = vec![OutputConfig { id: "program".into(), kind: OutputKind::Stream { url: "rtmp://127.0.0.1/show/program".into() } }];
//! runtime.configure(ProgramConfig { encoding: None, outputs }, Some(5.0));
//! let stream = vignette_target::stream::connect("https://example.com/show/stream", Default::default()).unwrap();
//! runtime.follow(stream);
//! # }
//! ```

pub mod plugin;
pub mod process;
pub mod protocol;

pub use process::{NativeProcess, NativeProcessOptions, ProcessPhase, ProcessState, RestartPolicy};
