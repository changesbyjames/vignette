//! `color`: a solid colour, as a one-pixel frame stretched over the source.

use serde::Deserialize;
use vignette_target::BoxFuture;
use vignette_target::stream::Source;

use super::parse_hex_color;
use crate::plugin::{PluginError, Readiness, SourceContext, SourceHandle, SourcePlugin, Updated, props};
use crate::video::{CpuFrame, VideoFrame};

#[derive(Deserialize)]
struct ColorProps {
    color: String,
}

pub(crate) struct ColorPlugin;

struct ColorHandle {
    context: SourceContext,
}

impl ColorHandle {
    fn show(&self, source: &Source) -> Result<(), PluginError> {
        let props: ColorProps = props(source)?;
        let rgba = parse_hex_color(&props.color)
            .ok_or_else(|| PluginError::new(format!("invalid color \"{}\"", props.color)))?;
        self.context.video().present(VideoFrame::Cpu(CpuFrame::rgba(1, 1, rgba.to_vec())));
        Ok(())
    }
}

impl SourcePlugin for ColorPlugin {
    fn kind(&self) -> &str {
        "color"
    }

    fn create(
        &self,
        source: Source,
        context: SourceContext,
    ) -> BoxFuture<'_, Result<Box<dyn SourceHandle>, PluginError>> {
        Box::pin(async move {
            let handle = ColorHandle { context };
            handle.show(&source)?;
            Ok(Box::new(handle) as Box<dyn SourceHandle>)
        })
    }
}

impl SourceHandle for ColorHandle {
    fn readiness(&self) -> Readiness {
        Readiness::Drawn
    }

    fn update(&mut self, source: Source) -> BoxFuture<'_, Result<Updated, PluginError>> {
        Box::pin(async move { self.show(&source).map(|()| Updated::Applied) })
    }
}
