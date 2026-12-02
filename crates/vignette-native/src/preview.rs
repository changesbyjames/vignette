//! The optional preview window. Not implemented yet: the sink accepts frames and drops them.

/// Where the compositor shows each frame for the preview.
#[derive(Debug, Clone)]
pub(crate) struct PreviewSink;

impl PreviewSink {
    pub(crate) fn show(&self, _canvas: &wgpu::Texture) {}
}
