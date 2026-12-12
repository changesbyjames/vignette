//! The `moq` source kind for the native runtime, and the worked example of its plugin interface: a
//! [`SourcePlugin`] whose handles start the shared `moq` relay on a free local port and play its
//! RTMP with the runtime's [`Player`], which reconnects whenever the relay restarts.
//!
//! `disableWhenHidden` stops playing while the source is hidden; the relay subscribes only while a
//! player is connected, so that stops the download too.

use tokio_util::sync::CancellationToken;
use vignette_moq_relay::{MoqProps, Relay, relay_args, rtmp_url};
use vignette_native::media::Player;
use vignette_native::plugin::props;
use vignette_native::{PluginError, SourceContext, SourceHandle, SourcePlugin, Updated};
use vignette_target::BoxFuture;
use vignette_target::stream::Source;

/// The `moq` plugin.
#[derive(Debug, Default)]
pub struct MoqPlugin {
    cancel: CancellationToken,
}

struct MoqHandle {
    context: SourceContext,
    cancel: CancellationToken,
    props: MoqProps,
    address: String,
    relay: Relay,
    player: Option<Player>,
}

fn free_address() -> Result<String, PluginError> {
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|error| PluginError::new(error.to_string()))?;
    let port = listener.local_addr().map_err(|error| PluginError::new(error.to_string()))?.port();
    Ok(format!("127.0.0.1:{port}"))
}

impl SourcePlugin for MoqPlugin {
    fn kind(&self) -> &str {
        "moq"
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        Box::pin(async move {
            let props: MoqProps = props(&source)?;
            let address = free_address()?;
            let relay = Relay::start(source.id.clone(), relay_args(&props, &address), &address, &self.cancel)
                .await
                .map_err(|error| PluginError::new(error.0))?;
            let player = Some(Player::live(&rtmp_url(&props, &address), true, &context)?);
            let cancel = self.cancel.clone();
            Ok(Box::new(MoqHandle { context, cancel, props, address, relay, player }) as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for MoqHandle {
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let next: MoqProps = props(&source)?;
            // The relay restarts on the same port when what it subscribes to changes; the player
            // reconnects by itself.
            if relay_args(&next, &self.address) != relay_args(&self.props, &self.address) {
                self.relay.stop().await;
                self.relay =
                    Relay::start(source.id.clone(), relay_args(&next, &self.address), &self.address, &self.cancel)
                        .await
                        .map_err(|error| PluginError::new(error.0))?;
            }
            self.props = next;
            Ok(Updated::Applied)
        })
    }

    fn shown(&mut self, shown: bool) {
        if self.props.disable_when_hidden && !shown {
            self.player = None;
            self.context.video().clear();
        } else if self.player.is_none() {
            match Player::live(&rtmp_url(&self.props, &self.address), true, &self.context) {
                Ok(player) => self.player = Some(player),
                Err(error) => tracing_warn(&self.context, &error),
            }
        }
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        let MoqHandle { player, mut relay, .. } = *self;
        Box::pin(async move {
            if let Some(player) = player {
                player.stop().await;
            }
            relay.stop().await;
        })
    }
}

fn tracing_warn(context: &SourceContext, error: &PluginError) {
    eprintln!("@strangecyan/vignette-moq: source '{}': {error}", context.id());
}
