//! `video` and `audio`: an asset played by a [`Player`]. `loop` plays it again from the start at
//! its end; `restartOnShow` restarts it whenever it is shown again; `media:restart` restarts it now.

use serde::Deserialize;
use vignette_target::BoxFuture;
use vignette_target::stream::{ShowEvent, Source};

use crate::media::{FileOptions, Player};
use crate::plugin::{PluginError, Readiness, SourceContext, SourceHandle, SourcePlugin, Updated, props};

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
    video: bool,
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
            Ok(Box::new(MediaHandle { props, player, shown: None, video }) as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for MediaHandle {
    fn readiness(&self) -> Readiness {
        if self.video { Readiness::Drawn } else { Readiness::Live }
    }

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

/// `live`, an input for process plugins: a stream FFmpeg reads (`url`), played live and opened
/// again whenever it ends or fails; `video: false` plays only its sound.
pub(crate) struct LivePlugin;

#[derive(Deserialize, PartialEq, Clone)]
struct LiveProps {
    url: String,
    #[serde(default = "yes")]
    video: bool,
}

fn yes() -> bool {
    true
}

struct LiveHandle {
    props: LiveProps,
    player: Player,
}

impl SourcePlugin for LivePlugin {
    fn kind(&self) -> &str {
        "live"
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        Box::pin(async move {
            let props: LiveProps = props(&source)?;
            let player = Player::live(&props.url, props.video, &context)?;
            Ok(Box::new(LiveHandle { props, player }) as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for LiveHandle {
    fn readiness(&self) -> Readiness {
        if self.props.video { Readiness::Drawn } else { Readiness::Live }
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let props: LiveProps = props(&source)?;
            Ok(if props == self.props { Updated::Applied } else { Updated::Recreate })
        })
    }

    fn event(&mut self, event: &ShowEvent) {
        if event.kind.as_str() == "media:restart" {
            self.player.restart();
        }
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(self.player.stop())
    }
}

/// `file`, an input for process plugins: a local media file (`path`), played once or looping
/// (`loop`); `video: false` plays only its sound. `media:restart` plays it from the start.
pub(crate) struct FilePlugin;

#[derive(Deserialize, PartialEq, Clone)]
struct FileProps {
    path: std::path::PathBuf,
    #[serde(default)]
    r#loop: bool,
    #[serde(default = "yes")]
    video: bool,
}

struct FileHandle {
    props: FileProps,
    player: Player,
}

impl SourcePlugin for FilePlugin {
    fn kind(&self) -> &str {
        "file"
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        Box::pin(async move {
            let props: FileProps = props(&source)?;
            let options = FileOptions { looping: props.r#loop, video: props.video };
            let player = Player::file(&props.path, options, &context)?;
            Ok(Box::new(FileHandle { props, player }) as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for FileHandle {
    fn readiness(&self) -> Readiness {
        if self.props.video { Readiness::Drawn } else { Readiness::Live }
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let props: FileProps = props(&source)?;
            Ok(if props == self.props { Updated::Applied } else { Updated::Recreate })
        })
    }

    fn event(&mut self, event: &ShowEvent) {
        if event.kind.as_str() == "media:restart" {
            self.player.restart();
        }
    }

    fn dispose(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(self.player.stop())
    }
}
