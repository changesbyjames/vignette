//! A source's picture: the frames a source's handle presents, and the slot the compositor reads the
//! latest one from.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use crate::gpu::Gpu;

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

/// Borrow the planes only while wgpu copies them into staging memory.
struct YuvView<'a> {
    width: u32,
    height: u32,
    planes: [&'a [u8]; 3],
    strides: [u32; 3],
    /// NV12 stores both chroma components in the second plane.
    interleaved: bool,
    matrix: YuvMatrix,
    full_range: bool,
}

impl YuvView<'_> {
    fn plane_count(&self) -> usize {
        if self.interleaved { 2 } else { 3 }
    }

    /// Each plane's size in samples.
    fn plane_sizes(&self) -> [(u32, u32); 3] {
        let chroma = (self.width.div_ceil(2), self.height.div_ceil(2));
        [(self.width, self.height), chroma, chroma]
    }

    /// Whether every plane holds its rows.
    fn is_complete(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.plane_sizes().into_iter().take(self.plane_count()).enumerate().all(|(i, (width, height))| {
                let bytes = if self.interleaved && i == 1 { 2 } else { 1 };
                self.strides[i] >= width * bytes && self.strides[i] as usize * height as usize <= self.planes[i].len()
            })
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

/// A presented picture, on the GPU, ready to bind: RGBA, or Y′CbCr planes with their conversion.
#[derive(Debug, Clone)]
pub(crate) enum Surface {
    Rgba { texture: wgpu::Texture, premultiplied: bool },
    Yuv { planes: [wgpu::Texture; 3], conversion: wgpu::Buffer },
}

/// What a ring's surfaces hold; a frame of another kind or size starts a new ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RingKey {
    Rgba(u32, u32, wgpu::TextureFormat),
    Yuv(u32, u32, bool),
}

/// How many surfaces a source cycles through: the compositor may still draw the previous one or
/// two while the next is written. (Writes are ordered with the GPU's submissions, so a reused one
/// is never seen half written.)
const RING: usize = 3;

#[derive(Debug, Default)]
struct Ring {
    key: Option<RingKey>,
    surfaces: Vec<Surface>,
    next: usize,
}

impl Ring {
    fn take(&mut self, key: RingKey, make: impl FnOnce() -> Surface) -> Surface {
        if self.key != Some(key) {
            *self = Self { key: Some(key), ..Self::default() };
        }
        if self.surfaces.len() < RING {
            self.surfaces.push(make());
            return self.surfaces.last().expect("just pushed").clone();
        }
        let surface = self.surfaces[self.next].clone();
        self.next = (self.next + 1) % RING;
        surface
    }
}

/// One source's picture: the latest presented surface, with a generation that changes on every
/// present or clear, and the ring presents upload into.
#[derive(Debug)]
pub(crate) struct VideoSlot {
    gpu: Gpu,
    latest: Mutex<(u64, Option<Surface>)>,
    /// Which handle may present: each new handle of the source takes the next epoch, so a replaced
    /// or disposed handle's late frames are dropped.
    epoch: AtomicU64,
    ring: Mutex<Ring>,
    warned: std::sync::atomic::AtomicBool,
    /// Frames presented by the current handle, for the statistics.
    pub(crate) presented: AtomicU64,
    /// Whether the slot holds a picture for the compositor: false from each new handle until it
    /// presents a frame. A `<Pending>` boundary waits on it.
    drawn: watch::Sender<bool>,
}

impl VideoSlot {
    /// The current generation and surface, when the generation is not `seen`.
    pub(crate) fn newer_than(&self, seen: u64) -> Option<(u64, Option<Surface>)> {
        let latest = self.latest.lock().expect("video slot");
        if latest.0 == seen { None } else { Some(latest.clone()) }
    }

    fn set(&self, surface: Option<Surface>) {
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        let drawn = surface.is_some();
        *self.latest.lock().expect("video slot") = (generation, surface);
        self.drawn.send_if_modified(|current| std::mem::replace(current, drawn) != drawn);
    }

    /// Whether the slot holds a picture, now and as it changes.
    pub(crate) fn drawn(&self) -> watch::Receiver<bool> {
        self.drawn.subscribe()
    }

    /// Ends the current epoch: what any earlier output presents is dropped from now on.
    fn next_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Uploads a frame into the ring's next surface.
    fn upload(&self, frame: UploadFrame) -> Option<Surface> {
        let (width, height) = match &frame {
            UploadFrame::Cpu(cpu) => (cpu.width, cpu.height),
            UploadFrame::Yuv(yuv) => (yuv.width, yuv.height),
            UploadFrame::Decoded { picture, .. } => (picture.width(), picture.height()),
        };
        let largest = self.gpu.device.limits().max_texture_dimension_2d;
        if width > largest || height > largest {
            if !self.warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "a {width}x{height} frame is larger than the GPU's largest texture ({largest}); not drawn"
                );
            }
            return None;
        }
        match frame {
            UploadFrame::Cpu(cpu) => self.upload_rgba(&cpu),
            UploadFrame::Yuv(yuv) => self.upload_yuv(YuvView {
                width,
                height,
                planes: yuv.planes.each_ref().map(Vec::as_slice),
                strides: yuv.strides,
                interleaved: false,
                matrix: yuv.matrix,
                full_range: yuv.full_range,
            }),
            UploadFrame::Decoded { picture, matrix, full_range } => {
                let interleaved = picture.format() == ffmpeg_next::format::Pixel::NV12;
                let count = if interleaved { 2 } else { 3 };
                if picture.planes() < count {
                    return None;
                }
                // FFmpeg uses signed linesizes. Reject negative strides before requesting data slices.
                let mut strides = [0; 3];
                let mut planes = [&[][..]; 3];
                for (index, stride) in strides.iter_mut().take(count).enumerate() {
                    *stride = i32::try_from(picture.stride(index)).ok()? as u32;
                    planes[index] = picture.data(index);
                }
                self.upload_yuv(YuvView { width, height, strides, planes, interleaved, matrix, full_range })
            }
        }
    }

    fn upload_rgba(&self, cpu: &CpuFrame) -> Option<Surface> {
        if cpu.width == 0 || cpu.height == 0 || (cpu.stride as usize) * (cpu.height as usize) > cpu.data.len() {
            return None;
        }
        let format = match cpu.format {
            PixelFormat::Rgba8 => wgpu::TextureFormat::Rgba8Unorm,
            PixelFormat::Bgra8 => wgpu::TextureFormat::Bgra8Unorm,
        };
        let surface = self.ring.lock().expect("ring").take(RingKey::Rgba(cpu.width, cpu.height, format), || {
            Surface::Rgba { texture: self.texture(cpu.width, cpu.height, format), premultiplied: cpu.premultiplied }
        });
        let Surface::Rgba { texture, .. } = &surface else { return None };
        self.write(texture, &cpu.data, cpu.stride, (cpu.width, cpu.height));
        Some(Surface::Rgba { texture: texture.clone(), premultiplied: cpu.premultiplied })
    }

    fn upload_yuv(&self, yuv: YuvView<'_>) -> Option<Surface> {
        if !yuv.is_complete() {
            return None;
        }
        let sizes = yuv.plane_sizes();
        let key = RingKey::Yuv(yuv.width, yuv.height, yuv.interleaved);
        let surface = self.ring.lock().expect("ring").take(key, || {
            let plane = |(width, height): (u32, u32)| self.texture(width, height, wgpu::TextureFormat::R8Unorm);
            // The shader shares a layout across both formats. Bind the same texture twice for
            // NV12, without allocating, uploading or sampling a separate Cr plane.
            let (cb, cr) = if yuv.interleaved {
                let uv = self.texture(sizes[1].0, sizes[1].1, wgpu::TextureFormat::Rg8Unorm);
                (uv.clone(), uv)
            } else {
                (plane(sizes[1]), plane(sizes[2]))
            };
            Surface::Yuv {
                planes: [plane(sizes[0]), cb, cr],
                conversion: self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("source conversion"),
                    size: std::mem::size_of::<[[f32; 4]; 4]>() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
            }
        });
        let Surface::Yuv { planes, conversion: buffer } = &surface else { return None };
        for (i, (texture, size)) in planes.iter().zip(sizes).take(yuv.plane_count()).enumerate() {
            self.write(texture, yuv.planes[i], yuv.strides[i], size);
        }
        let [r, g, b] = conversion(yuv.matrix, yuv.full_range);
        let layout = [f32::from(yuv.interleaved), 0.0, 0.0, 0.0];
        self.gpu.queue.write_buffer(buffer, 0, bytemuck::cast_slice(&[r, g, b, layout]));
        Some(surface)
    }

    fn texture(&self, width: u32, height: u32, format: wgpu::TextureFormat) -> wgpu::Texture {
        self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("source frame"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    fn write(&self, texture: &wgpu::Texture, data: &[u8], stride: u32, (width, height): (u32, u32)) {
        self.gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride), rows_per_image: Some(height) },
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
    }
}

/// The rows of the matrix taking (Y′, Cb, Cr, 1), as sampled from 8-bit planes, to R′G′B′.
pub(crate) fn conversion(matrix: YuvMatrix, full_range: bool) -> [[f32; 4]; 3] {
    let (kr, kb) = match matrix {
        YuvMatrix::Bt709 => (0.2126f32, 0.0722f32),
        YuvMatrix::Bt601 => (0.299, 0.114),
    };
    let kg = 1.0 - kr - kb;
    // Y′ = sy (Y - oy); Cb′ = sc (Cb - oc), likewise Cr′.
    let (sy, oy, sc) = if full_range { (1.0, 0.0, 1.0) } else { (255.0 / 219.0, 16.0 / 255.0, 255.0 / 224.0) };
    let oc = 128.0 / 255.0;
    let (rv, bu) = (2.0 * (1.0 - kr), 2.0 * (1.0 - kb));
    let (gu, gv) = (2.0 * kb * (1.0 - kb) / kg, 2.0 * kr * (1.0 - kr) / kg);
    [
        [sy, 0.0, rv * sc, -sy * oy - rv * sc * oc],
        [sy, -gu * sc, -gv * sc, -sy * oy + (gu + gv) * sc * oc],
        [sy, bu * sc, 0.0, -sy * oy - bu * sc * oc],
    ]
}

// Keep the public plugin API independent of FFmpeg. The decoded frame owns its buffers
// through upload, including when a newer frame supersedes it in the queue.
enum UploadFrame {
    Cpu(CpuFrame),
    Yuv(YuvFrame),
    Decoded { picture: ffmpeg_next::frame::Video, matrix: YuvMatrix, full_range: bool },
}

/// One frame waiting for the uploader.
struct Upload {
    slot: Arc<VideoSlot>,
    epoch: u64,
    frame: UploadFrame,
}

/// The thread that uploads sources' frames, one per device. wgpu copies a written frame into its
/// staging memory while holding the queue's lock, which the compositor's submissions also take:
/// with every player uploading on its own thread, the compositor queued behind all their copies.
/// One writer leaves it waiting on at most one, and a frame superseded before its turn is never
/// uploaded.
#[derive(Debug, Clone)]
pub(crate) struct Uploader {
    sender: std::sync::mpsc::Sender<Upload>,
}

impl std::fmt::Debug for Upload {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Upload").field("epoch", &self.epoch).finish_non_exhaustive()
    }
}

impl Uploader {
    pub(crate) fn start() -> Self {
        let (sender, receiver) = std::sync::mpsc::channel::<Upload>();
        std::thread::Builder::new()
            .name("vignette-uploads".into())
            .spawn(move || {
                while let Ok(first) = receiver.recv() {
                    // The newest frame per source; the rest are already stale.
                    let mut newest: Vec<Upload> = Vec::new();
                    for upload in std::iter::once(first).chain(receiver.try_iter()) {
                        match newest.iter_mut().find(|waiting| Arc::ptr_eq(&waiting.slot, &upload.slot)) {
                            Some(waiting) => *waiting = upload,
                            None => newest.push(upload),
                        }
                    }
                    for Upload { slot, epoch, frame } in newest {
                        if slot.epoch.load(Ordering::Acquire) != epoch {
                            continue;
                        }
                        if let Some(surface) = slot.upload(frame)
                            && slot.epoch.load(Ordering::Acquire) == epoch
                        {
                            slot.set(Some(surface));
                        }
                    }
                }
            })
            .expect("spawn the uploader");
        Self { sender }
    }
}

/// Where a source's handle presents its pictures: frames in memory go to the device's uploader,
/// so neither the presenting thread nor the compositor waits on the copy. Cloning shares the slot.
#[derive(Debug, Clone)]
pub struct VideoOutput {
    pub(crate) slot: Arc<VideoSlot>,
    epoch: u64,
}

impl VideoOutput {
    /// A new source's output, on the runtime's GPU.
    pub(crate) fn new(gpu: Gpu) -> Self {
        Self {
            slot: Arc::new(VideoSlot {
                gpu,
                latest: Mutex::new((0, None)),
                epoch: AtomicU64::new(0),
                ring: Mutex::new(Ring::default()),
                warned: std::sync::atomic::AtomicBool::new(false),
                presented: AtomicU64::new(0),
                drawn: watch::channel(false).0,
            }),
            epoch: 0,
        }
    }

    /// Shows `frame` from the next composited frame on (once uploaded), until another is presented.
    /// Ignored once the handle this output was given to is replaced or disposed.
    pub fn present(&self, frame: VideoFrame) {
        match frame {
            VideoFrame::Cpu(cpu) => self.enqueue(UploadFrame::Cpu(cpu)),
            VideoFrame::Yuv(yuv) => self.enqueue(UploadFrame::Yuv(yuv)),
            VideoFrame::Texture { texture, premultiplied } => {
                if self.begin_present() {
                    self.slot.set(Some(Surface::Rgba { texture, premultiplied }));
                }
            }
        }
    }

    pub(crate) fn present_decoded(&self, matrix: YuvMatrix, full_range: bool, picture: ffmpeg_next::frame::Video) {
        self.enqueue(UploadFrame::Decoded { picture, matrix, full_range });
    }

    fn begin_present(&self) -> bool {
        if !self.current() {
            return false;
        }
        PRESENTED.fetch_add(1, Ordering::Relaxed);
        self.slot.presented.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn enqueue(&self, frame: UploadFrame) {
        if !self.begin_present() {
            return;
        }
        let upload = Upload { slot: Arc::clone(&self.slot), epoch: self.epoch, frame };
        let _ = self.slot.gpu.uploader.sender.send(upload);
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
