//! `vignette-moq-obs`: the `moq` plugin executable, which the OBS runtime loads with `--source`.

use std::sync::Arc;

#[tokio::main]
async fn main() {
    vignette_obs::process_plugin::serve(vec![Arc::new(vignette_moq_obs::MoqPlugin)]).await;
}
