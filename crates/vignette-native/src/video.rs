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

/// The matrix that turns a video's Y′CbCr into R′G′B′.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvMatrix {
    /// ITU-R BT.709: HD video.
    Bt709,
    /// ITU-R BT.601: SD video.
    Bt601,
}

/// A 4:2:0 picture as the decoder made it: full-size luma and half-size Cb and Cr planes, each a
/// byte per sample, converted to RGB on the GPU.
#[derive(Debug, Clone)]
pub struct YuvFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The Y, Cb and Cr planes: `strides[i]` bytes per row; the chroma planes are
    /// `width.div_ceil(2)` × `height.div_ceil(2)`.
    pub planes: [Vec<u8>; 3],
    /// Bytes per row of each plane.
    pub strides: [u32; 3],
    /// The conversion matrix.
    pub matrix: YuvMatrix,
    /// Full range (0–255) rather than video range (16–235 luma, 16–240 chroma).
    pub full_range: bool,
}

impl YuvFrame {
    /// Each plane's size in samples.
    pub(crate) fn plane_sizes(&self) -> [(u32, u32); 3] {
        let chroma = (self.width.div_ceil(2), self.height.div_ceil(2));
        [(self.width, self.height), chroma, chroma]
    }

    /// Whether every plane holds its rows.
    pub(crate) fn is_complete(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.plane_sizes().iter().zip(&self.planes).zip(&self.strides).all(
                |(((width, height), plane), stride)| {
                    *stride >= *width && (*stride as usize) * (*height as usize) <= plane.len()
                },
            )
    }
}

/// One picture of a source. Its size need not be the source's declared size: the compositor maps
/// the whole frame onto it, as a browser scales an element's content.
#[derive(Debug, Clone)]
pub enum VideoFrame {
    /// Pixels in memory, uploaded by the compositor.
    Cpu(CpuFrame),
    /// Video's own planes, uploaded by the compositor and converted to RGB as it draws. Opaque.
    Yuv(YuvFrame),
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

/// Frames presented by every source, for the pipeline's statistics.
pub(crate) static PRESENTED: AtomicU64 = AtomicU64::new(0);

/// The latest frame of one source, with a generation that changes on every present or clear.
#[derive(Debug, Default)]
pub(crate) struct VideoSlot {
    latest: Mutex<(u64, Option<Arc<VideoFrame>>)>,
    /// Which handle may present: each new handle of the source takes the next epoch, so a replaced
    /// or disposed handle's late frames are dropped.
    epoch: AtomicU64,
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

    /// Ends the current epoch: what any earlier output presents is dropped from now on.
    fn next_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::AcqRel) + 1
    }
}

/// Where a source's handle presents its pictures. Cloning shares the slot.
#[derive(Debug, Clone, Default)]
pub struct VideoOutput {
    pub(crate) slot: Arc<VideoSlot>,
    epoch: u64,
}

impl VideoOutput {
    /// Shows `frame` from the next composited frame on, until another is presented. Ignored once
    /// the handle this output was given to is replaced or disposed.
    pub fn present(&self, frame: VideoFrame) {
        if self.current() {
            PRESENTED.fetch_add(1, Ordering::Relaxed);
            self.slot.set(Some(frame));
        }
    }

    /// Shows nothing, until a frame is presented.
    pub fn clear(&self) {
        if self.current() {
            self.slot.set(None);
        }
    }

    fn current(&self) -> bool {
        self.slot.epoch.load(Ordering::Acquire) == self.epoch
    }

    /// The same slot for a new handle: from now on only the returned output presents. Cleared.
    pub(crate) fn renew(&self) -> Self {
        let epoch = self.slot.next_epoch();
        self.slot.set(None);
        Self { slot: Arc::clone(&self.slot), epoch }
    }
}
