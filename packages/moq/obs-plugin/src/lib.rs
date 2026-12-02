//! The `moq` source kind for the Vignette OBS runtime: a stock media source (`ffmpeg_source`)
//! playing RTMP from a local [`moq`](https://github.com/moq-dev/moq) CLI that subscribes to the
//! broadcast and serves it, one relay per source on a free local port.
//!
//! The relay is `vignette-moq-relay`'s. The plugin ships as its own plugin executable (`vignette-moq-obs`), which the runtime loads with `--source`; a Rust
//! host can also register [`MoqPlugin`] directly.

use vignette_moq_relay::{MoqProps, Relay, relay_args, rtmp_url};
use vignette_obs::json::JsonObject;
use vignette_obs::plugin::props;
use vignette_obs::stream::Source;
use vignette_obs::{BoxFuture, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, Updated};

/// The `moq` plugin.
#[derive(Debug, Default, Clone, Copy)]
pub struct MoqPlugin;

/// The media source playing a relay's RTMP. `video: false` cannot drop the track: a media source
/// always shows it.
pub fn relay_input(props: &MoqProps, address: &str) -> ObsInput {
    let mut settings = JsonObject::new();
    settings.insert("input".into(), rtmp_url(props, address).into());
    settings.insert("is_local_file".into(), false.into());
    // The relay may restart; reconnect quickly rather than after OBS's 10 s default.
    settings.insert("reconnect_delay_sec".into(), 1.into());
    // `moq` subscribes only while a player is connected, so this stops the download too.
    settings.insert("close_when_inactive".into(), props.disable_when_hidden.into());
    ObsInput { kind: "ffmpeg_source".into(), settings, audio: true }
}

impl ObsSourcePlugin for MoqPlugin {
    fn kind(&self) -> &str {
        "moq"
    }

    fn create(&self, source: Source, context: PluginContext) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>> {
        Box::pin(async move {
            let moq: MoqProps = props(&source)?;
            let address = format!("127.0.0.1:{}", context.port().await?);
            let relay = Relay::start(source.id.clone(), relay_args(&moq, &address), &address, context.cancel())
                .await
                .map_err(|error| PluginError::new(error.0))?;
            Ok(Box::new(MoqHandle { source_id: source.id, props: moq, address, relay, context }) as Box<dyn ObsHandle>)
        })
    }
}

/// One source's relay. The relay restarts on the same port only when what it subscribes to
/// changes, so the OBS input keeps its settings and OBS reconnects by itself.
struct MoqHandle {
    source_id: String,
    props: MoqProps,
    address: String,
    relay: Relay,
    context: PluginContext,
}

impl ObsHandle for MoqHandle {
    fn input(&self) -> ObsInput {
        relay_input(&self.props, &self.address)
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let next: MoqProps = props(&source)?;
            let same = relay_args(&self.props, &self.address) == relay_args(&next, &self.address);
            self.props = next;
            if !same {
                self.relay.stop().await;
                self.relay = Relay::start(
                    self.source_id.clone(),
                    relay_args(&self.props, &self.address),
                    &self.address,
                    self.context.cancel(),
                )
                .await
                .map_err(|error| PluginError::new(error.0))?;
            }
            Ok(Updated::Applied)
        })
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let mut handle = self;
            handle.relay.stop().await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_the_relay_with_a_media_source() {
        let props = MoqProps {
            url: "https://cdn.moq.dev/demo".into(),
            broadcast: "bbb.hang".into(),
            latency_ms: 250,
            quality: "auto".into(),
            disable_when_hidden: false,
        };
        let input = relay_input(&props, "127.0.0.1:4000");
        assert_eq!(input.kind, "ffmpeg_source");
        assert_eq!(input.settings["input"], "rtmp://127.0.0.1:4000/live/bbb.hang");
    }
}
