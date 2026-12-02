//! `vignette-obs-probe`: the conformance probe as a plugin executable, which a runtime loads with
//! `--source <path>`.

use std::sync::Arc;

#[tokio::main]
async fn main() {
    vignette_obs::process_plugin::serve(vec![Arc::new(vignette_obs_probe::ProbePlugin)]).await;
}
