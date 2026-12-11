//! `image`: an asset decoded once, stretched over the source as the DOM target's `<img>` is.

use serde::Deserialize;
use vignette_target::BoxFuture;
use vignette_target::stream::Source;

use crate::plugin::{PluginError, Readiness, SourceContext, SourceHandle, SourcePlugin, Updated, props};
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
    let largest = context.gpu().device.limits().max_texture_dimension_2d;
    let frame = tokio::task::spawn_blocking(move || {
        let mut image = image::open(&path).map_err(|error| PluginError::new(format!("{}: {error}", path.display())))?;
        // Larger than a texture can be: scaled down to fit, as it is stretched over the source anyway.
        if image.width() > largest || image.height() > largest {
            image = image.resize(largest, largest, image::imageops::FilterType::Triangle);
        }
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
    fn readiness(&self) -> Readiness {
        Readiness::Drawn
    }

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
