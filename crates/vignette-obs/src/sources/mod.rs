//! The built-in source plugins: color, image, video, audio, browser, frame and text. Ports of
//! `packages/vignette/src/obs/sources`, input for input.

mod text;

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use crate::json::{JsonObject, number};
use crate::plugin::{BoxFuture, ObsHandle, ObsInput, ObsSourcePlugin, PluginContext, PluginError, props};
use crate::stream::{ShowEvent, Size, Source};

pub use text::TextPlugin;

/// Every built-in plugin.
pub fn builtins() -> Vec<Arc<dyn ObsSourcePlugin>> {
    vec![
        Arc::new(ColorPlugin),
        Arc::new(ImagePlugin),
        Arc::new(TextPlugin),
        Arc::new(MediaPlugin { kind: "video" }),
        Arc::new(MediaPlugin { kind: "audio" }),
        Arc::new(BrowserPlugin),
        Arc::new(FramePlugin),
    ]
}

/// A handle whose input never changes; changed props re-create it.
struct FixedHandle {
    input: ObsInput,
}

impl ObsHandle for FixedHandle {
    fn input(&self) -> ObsInput {
        self.input.clone()
    }
}

/// JavaScript's `Math.round`: halves round up.
pub(crate) fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// Makes the page body transparent and unscrolled, as a broadcast overlay expects.
const TRANSPARENT_BODY_CSS: &str = "body { background-color: rgba(0, 0, 0, 0); margin: 0px auto; overflow: hidden; }";

/// A `browser_source` input for a page at `url` with a `size` viewport, its audio rerouted to OBS.
pub(crate) fn browser_input(url: &str, size: &Size, shutdown: bool) -> ObsInput {
    let mut settings = JsonObject::new();
    settings.insert("url".into(), url.into());
    settings.insert("width".into(), number(js_round(size.width)));
    settings.insert("height".into(), number(js_round(size.height)));
    settings.insert("css".into(), TRANSPARENT_BODY_CSS.into());
    settings.insert("shutdown".into(), shutdown.into());
    settings.insert("reroute_audio".into(), true.into());
    ObsInput { kind: "browser_source".into(), settings, audio: true }
}

/// A `browser_source` input showing the local HTML file `file` with a `size` viewport.
pub(crate) fn local_page_input(file: &str, size: &Size) -> ObsInput {
    let mut settings = JsonObject::new();
    settings.insert("is_local_file".into(), true.into());
    settings.insert("local_file".into(), file.into());
    settings.insert("width".into(), number(js_round(size.width)));
    settings.insert("height".into(), number(js_round(size.height)));
    settings.insert("css".into(), TRANSPARENT_BODY_CSS.into());
    settings.insert("shutdown".into(), false.into());
    ObsInput { kind: "browser_source".into(), settings, audio: false }
}

/// `<Color>` as a `color_source_v3` of the source's size.
pub struct ColorPlugin;

#[derive(Deserialize)]
struct ColorProps {
    color: String,
}

impl ObsSourcePlugin for ColorPlugin {
    fn kind(&self) -> &str {
        "color"
    }

    fn create(
        &self,
        source: Source,
        _context: PluginContext,
    ) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>> {
        Box::pin(async move {
            let color: ColorProps = props(&source)?;
            let mut settings = JsonObject::new();
            settings.insert("color".into(), abgr(&color.color).into());
            settings.insert("width".into(), number(js_round(source.size.width)));
            settings.insert("height".into(), number(js_round(source.size.height)));
            Ok(Box::new(FixedHandle { input: ObsInput { kind: "color_source_v3".into(), settings, audio: false } })
                as Box<dyn ObsHandle>)
        })
    }
}

/// `#rrggbb` or `#rrggbbaa` as the unsigned ABGR integer OBS color sources store.
pub fn abgr(color: &str) -> u32 {
    let channel =
        |range: std::ops::Range<usize>| color.get(range).and_then(|hex| u32::from_str_radix(hex, 16).ok()).unwrap_or(0);
    let alpha = if color.len() == 9 { channel(7..9) } else { 255 };
    (alpha << 24) | (channel(5..7) << 16) | (channel(3..5) << 8) | channel(1..3)
}

/// `<Image>` as an `image_source` reading the downloaded asset file.
pub struct ImagePlugin;

#[derive(Deserialize)]
struct ImageProps {
    src: String,
}

impl ObsSourcePlugin for ImagePlugin {
    fn kind(&self) -> &str {
        "image"
    }

    fn create(&self, source: Source, context: PluginContext) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>> {
        Box::pin(async move {
            let image: ImageProps = props(&source)?;
            let file = context.resolve_asset(&image.src).await?;
            let mut settings = JsonObject::new();
            settings.insert("file".into(), file.to_string_lossy().into_owned().into());
            settings.insert("unload".into(), false.into());
            Ok(Box::new(FixedHandle { input: ObsInput { kind: "image_source".into(), settings, audio: false } })
                as Box<dyn ObsHandle>)
        })
    }
}

/// `<Video>` and `<Audio>` as an `ffmpeg_source` playing the downloaded asset file.
/// `restartOnShow` restarts it whenever its item becomes active; `media:restart` restarts it now.
pub struct MediaPlugin {
    kind: &'static str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaProps {
    src: String,
    #[serde(rename = "loop")]
    looping: bool,
    restart_on_show: bool,
}

struct MediaHandle {
    input: ObsInput,
    source_id: String,
    context: PluginContext,
}

impl ObsHandle for MediaHandle {
    fn input(&self) -> ObsInput {
        self.input.clone()
    }

    fn event(&mut self, event: ShowEvent) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if event.kind.as_str() != "media:restart" {
                return;
            }
            let mut data = JsonObject::new();
            data.insert("mediaAction".into(), "OBS_WEBSOCKET_MEDIA_INPUT_ACTION_RESTART".into());
            let _ = self.context.request(&self.source_id, "TriggerMediaInputAction", data).await;
        })
    }
}

impl ObsSourcePlugin for MediaPlugin {
    fn kind(&self) -> &str {
        self.kind
    }

    fn create(&self, source: Source, context: PluginContext) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>> {
        Box::pin(async move {
            let media: MediaProps = props(&source)?;
            let file = context.resolve_asset(&media.src).await?;
            let mut settings = JsonObject::new();
            settings.insert("is_local_file".into(), true.into());
            settings.insert("local_file".into(), file.to_string_lossy().into_owned().into());
            settings.insert("looping".into(), media.looping.into());
            settings.insert("restart_on_activate".into(), media.restart_on_show.into());
            Ok(Box::new(MediaHandle {
                input: ObsInput { kind: "ffmpeg_source".into(), settings, audio: true },
                source_id: source.id.clone(),
                context,
            }) as Box<dyn ObsHandle>)
        })
    }
}

/// `<Browser>` as a `browser_source` whose viewport is the source's laid-out size.
pub struct BrowserPlugin;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowserProps {
    url: String,
    shutdown_when_hidden: bool,
}

impl ObsSourcePlugin for BrowserPlugin {
    fn kind(&self) -> &str {
        "browser"
    }

    fn create(
        &self,
        source: Source,
        _context: PluginContext,
    ) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>> {
        Box::pin(async move {
            let browser: BrowserProps = props(&source)?;
            Ok(Box::new(FixedHandle { input: browser_input(&browser.url, &source.size, browser.shutdown_when_hidden) })
                as Box<dyn ObsHandle>)
        })
    }
}

/// `<Frame>` as a `browser_source` of the frame page. Params changes leave the URL, and the page,
/// as they are: the page follows the stream for them. A new `build` changes the URL's `v=`.
pub struct FramePlugin;

#[derive(Deserialize)]
struct FrameProps {
    frame: String,
    build: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    params: Value,
}

impl ObsSourcePlugin for FramePlugin {
    fn kind(&self) -> &str {
        "frame"
    }

    fn create(&self, source: Source, context: PluginContext) -> BoxFuture<'_, Result<Box<dyn ObsHandle>, PluginError>> {
        Box::pin(async move {
            let frame: FrameProps = props(&source)?;
            let url = context.frame_url(&frame.frame, &source.id, frame.build.as_deref())?;
            Ok(Box::new(FixedHandle { input: browser_input(&url, &source.size, false) }) as Box<dyn ObsHandle>)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_are_abgr() {
        assert_eq!(abgr("#1d4ed8"), 4292365853);
        assert_eq!(abgr("#00000080"), 0x8000_0000);
    }
}
