//! The `vignette-obs` binary: the command line with the built-in plugins only.

use std::process::ExitCode;

fn main() -> ExitCode {
    vignette_obs_cli::main_with(Vec::new())
}
