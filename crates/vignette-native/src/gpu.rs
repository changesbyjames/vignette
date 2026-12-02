//! The GPU device the compositor renders with, shared with plugins that present textures.

/// A wgpu device and its queue. Cloning shares them.
#[derive(Debug, Clone)]
pub struct Gpu {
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
    /// Opens the default high-performance adapter's device, with no window.
    pub fn new() -> Result<Self, GpuError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            ..Default::default()
        }))
        .map_err(|error| GpuError(error.to_string()))?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("vignette-native"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .map_err(|error| GpuError(error.to_string()))?;
        Ok(Self { instance, adapter, device, queue })
    }
}
