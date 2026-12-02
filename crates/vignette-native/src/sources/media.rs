//! `video` and `audio`: an asset played by a [`Player`]. `loop` plays it again from the start at
//! its end; `restartOnShow` restarts it whenever it is shown again; `media:restart` restarts it now.

use serde::Deserialize;
use vignette_target::BoxFuture;
use vignette_target::stream::{ShowEvent, Source};

use crate::media::{FileOptions, Player};
use crate::plugin::{PluginError, SourceContext, SourceHandle, SourcePlugin, Updated, props};

#[derive(Deserialize, PartialEq, Clone)]
#[serde(rename_all = "camelCase")]
struct MediaProps {
    src: String,
    #[serde(default)]
    r#loop: bool,
    #[serde(default)]
    restart_on_show: bool,
}

/// The plugin for `video` (`with_video`) or `audio`.
pub(crate) struct MediaPlugin {
    pub(crate) kind: &'static str,
    pub(crate) with_video: bool,
}

struct MediaHandle {
    props: MediaProps,
    player: Player,
    shown: Option<bool>,
}

impl SourcePlugin for MediaPlugin {
    fn kind(&self) -> &str {
        self.kind
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        let video = self.with_video;
        Box::pin(async move {
            let props: MediaProps = props(&source)?;
            let path = context.resolve_asset(&props.src)?;
            let player = Player::file(&path, FileOptions { looping: props.r#loop, video }, &context)?;
            Ok(Box::new(MediaHandle { props, player, shown: None }) as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for MediaHandle {
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let props: MediaProps = props(&source)?;
            // Only `restartOnShow` can change in place; another file or looping re-creates.
            if props.src != self.props.src || props.r#loop != self.props.r#loop {
                return Ok(Updated::Recreate);
            }
            self.props = props;
            Ok(Updated::Applied)
        })
    }

    fn event(&mut self, event: &ShowEvent) {
        if event.kind.as_str() == "media:restart" {
            self.player.restart();
        }
    }

    fn shown(&mut self, shown: bool) {
        if shown && self.shown == Some(false) && self.props.restart_on_show {
            self.player.restart();
        }
        self.shown = Some(shown);
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(self.player.stop())
    }
}
