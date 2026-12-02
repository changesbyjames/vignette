//! `vignette-native-moq`: `vignette-native` with the `moq` plugin linked in.

use std::sync::Arc;

fn main() -> std::process::ExitCode {
    vignette_native::cli::main_with(vec![Arc::new(vignette_moq_native::MoqPlugin::default())])
}
