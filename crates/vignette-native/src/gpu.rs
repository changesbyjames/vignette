//! The GPU device the compositor renders with, shared with plugins that present textures.

/// A wgpu device and its queue. Cloning shares them.
#[derive(Debug, Clone)]
pub struct Gpu {
    /// The thread that uploads sources' frames ([`crate::VideoOutput::present`]).
    pub(crate) uploader: crate::video::Uploader,
    /// The instance the device was opened from, for surfaces such as the preview's.
    pub instance: wgpu::Instance,
    /// The adapter the device was opened on.
    pub adapter: wgpu::Adapter,
    /// The device.
    pub device: wgpu::Device,
    /// Its queue.
    pub queue: wgpu::Queue,
}

/// Why no GPU device could be opened.
#[derive(Debug, thiserror::Error)]
#[error("no usable GPU: {0}")]
pub struct GpuError(String);

impl Gpu {
    /// Opens the default high-performance adapter's device, with no window. `WGPU_BACKEND` picks
    /// the backend; otherwise it is the one Chromium's shared textures import into: Metal on
    /// macOS, Direct3D 12 on Windows, Vulkan (or GL, without a Vulkan driver) on Linux.
    pub fn new() -> Result<Self, GpuError> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        if std::env::var_os("WGPU_BACKEND").is_none() {
            if cfg!(target_os = "windows") {
                descriptor.backends = wgpu::Backends::DX12;
            } else if cfg!(target_os = "linux") {
                descriptor.backends = wgpu::Backends::VULKAN | wgpu::Backends::GL;
            }
        }
        let instance = wgpu::Instance::new(descriptor);
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            ..Default::default()
        }))
        .map_err(|error| GpuError(error.to_string()))?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("vignette-native"),
            // Chromium's shared textures import through these where the driver offers them;
            // without them pages paint through the CPU.
            required_features: adapter.features()
                & (wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF | wgpu::Features::VULKAN_EXTERNAL_MEMORY_WIN32),
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .map_err(|error| GpuError(error.to_string()))?;
        // wgpu panics on an uncaught validation error by default, which would end the compositor
        // over one bad frame from a plugin. Log it instead: the first few, then one in a thousand.
        let errors = std::sync::atomic::AtomicU64::new(0);
        device.on_uncaptured_error(std::sync::Arc::new(move |error| {
            let count = errors.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if count < 10 || count.is_multiple_of(1000) {
                tracing::error!("GPU error ({} so far): {error}", count + 1);
            }
        }));
        Ok(Self { uploader: crate::video::Uploader::start(), instance, adapter, device, queue })
    }
}
