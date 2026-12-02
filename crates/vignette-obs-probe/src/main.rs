//! `vignette-obs-probe`: `vignette-obs` with the Rust probe plugin linked in, how the conformance
//! harness runs the `plugin` cases against a plugin written in Rust.

use std::process::ExitCode;
use std::sync::Arc;

fn main() -> ExitCode {
    vignette_obs_cli::main_with(vec![Arc::new(vignette_obs_probe::ProbePlugin)])
}
