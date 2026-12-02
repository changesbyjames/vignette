//! A source's picture: the frames a source's handle presents, and the slot the compositor reads the
//! latest one from.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The layout of a CPU frame's pixels, four bytes each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Red, green, blue, alpha.
    Rgba8,
    /// Blue, green, red, alpha: what Chromium paints.
    Bgra8,
}

/// A frame in memory.
#[derive(Debug, Clone)]
pub struct CpuFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The pixel layout.
    pub format: PixelFormat,
    /// Bytes per row, at least `width * 4`.
    pub stride: u32,
    /// The pixels, `stride * height` bytes.
    pub data: Vec<u8>,
    /// Whether colour is already multiplied by alpha.
    pub premultiplied: bool,
}

impl CpuFrame {
    /// A tightly packed RGBA frame with straight alpha.
    pub fn rgba(width: u32, height: u32, data: Vec<u8>) -> Self {
        Self { width, height, format: PixelFormat::Rgba8, stride: width * 4, data, premultiplied: false }
    }
}

/// One picture of a source. Its size need not be the source's declared size: the compositor maps
/// the whole frame onto it, as a browser scales an element's content.
#[derive(Debug, Clone)]
pub enum VideoFrame {
    /// Pixels in memory, uploaded by the compositor.
    Cpu(CpuFrame),
    /// A texture on the runtime's GPU device ([`crate::Gpu`]), `Rgba8Unorm` or `Bgra8Unorm`,
    /// with `TEXTURE_BINDING` usage.
    Texture {
        /// The texture.
        texture: wgpu::Texture,
        /// Whether colour is already multiplied by alpha.
        premultiplied: bool,
    },
}

/// Generations are unique across slots and presents, so a cleared and re-presented slot never
/// repeats one.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// The latest frame of one source, with a generation that changes on every present or clear.
#[derive(Debug, Default)]
pub(crate) struct VideoSlot {
    latest: Mutex<(u64, Option<Arc<VideoFrame>>)>,
}

impl VideoSlot {
    /// The current generation and frame, when the generation is not `seen`.
    pub(crate) fn newer_than(&self, seen: u64) -> Option<(u64, Option<Arc<VideoFrame>>)> {
        let latest = self.latest.lock().expect("video slot");
        if latest.0 == seen { None } else { Some(latest.clone()) }
    }

    fn set(&self, frame: Option<VideoFrame>) {
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        *self.latest.lock().expect("video slot") = (generation, frame.map(Arc::new));
    }
}

/// Where a source's handle presents its pictures. Cloning shares the slot.
#[derive(Debug, Clone, Default)]
pub struct VideoOutput {
    pub(crate) slot: Arc<VideoSlot>,
}

impl VideoOutput {
    /// Shows `frame` from the next composited frame on, until another is presented.
    pub fn present(&self, frame: VideoFrame) {
        self.slot.set(Some(frame));
    }

    /// Shows nothing, until a frame is presented.
    pub fn clear(&self) {
        self.slot.set(None);
    }
}
