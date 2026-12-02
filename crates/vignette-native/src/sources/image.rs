//! `image`: an asset decoded once, stretched over the source as the DOM target's `<img>` is.

use serde::Deserialize;
use vignette_target::BoxFuture;
use vignette_target::stream::Source;

use crate::plugin::{PluginError, SourceContext, SourceHandle, SourcePlugin, Updated, props};
use crate::video::{CpuFrame, VideoFrame};

#[derive(Deserialize)]
struct ImageProps {
    src: String,
}

pub(crate) struct ImagePlugin;

struct ImageHandle {
    context: SourceContext,
    src: String,
}

async fn load(context: &SourceContext, src: &str) -> Result<(), PluginError> {
    let path = context.resolve_asset(src)?;
    let frame = tokio::task::spawn_blocking(move || {
        let image = image::open(&path).map_err(|error| PluginError::new(format!("{}: {error}", path.display())))?;
        let rgba = image.into_rgba8();
        Ok::<_, PluginError>(CpuFrame::rgba(rgba.width(), rgba.height(), rgba.into_raw()))
    })
    .await
    .map_err(|error| PluginError::new(error.to_string()))??;
    context.video().present(VideoFrame::Cpu(frame));
    Ok(())
}

impl SourcePlugin for ImagePlugin {
    fn kind(&self) -> &str {
        "image"
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        Box::pin(async move {
            let ImageProps { src } = props(&source)?;
            load(&context, &src).await?;
            Ok(Box::new(ImageHandle { context, src }) as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for ImageHandle {
    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move {
            let ImageProps { src } = props(&source)?;
            if src != self.src {
                load(&self.context, &src).await?;
                self.src = src;
            }
            Ok(Updated::Applied)
        })
    }
}
