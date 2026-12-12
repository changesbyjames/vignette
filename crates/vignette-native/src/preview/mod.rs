//! The optional preview window: the program as composited, letterboxed into a window. The window
//! lives on the main thread ([`Preview::pump`]): a plain AppKit window on macOS, a winit window
//! elsewhere. The compositor presents each frame to its surface from its own thread. Closing the
//! window closes the preview, not the runtime.

use std::sync::{Arc, Mutex};

use crate::gpu::Gpu;

#[cfg(target_os = "macos")]
mod appkit;
#[cfg(target_os = "macos")]
pub use appkit::Preview;
#[cfg(not(target_os = "macos"))]
mod window;
#[cfg(not(target_os = "macos"))]
pub use window::Preview;

const SHADER: &str = include_str!("../compositor/preview.wgsl");

/// The window's surface, shared between the main thread (which creates and sizes it) and the
/// compositor (which draws to it).
#[derive(Default)]
struct Shared {
    surface: Option<wgpu::Surface<'static>>,
    /// The window's content size in pixels.
    size: (u32, u32),
    /// The size the surface is configured for.
    configured: Option<(u32, u32)>,
    closed: bool,
}

/// Where the compositor shows each frame. Cloning shares the window.
#[derive(Clone)]
pub struct PreviewSink {
    shared: Arc<Mutex<Shared>>,
    renderer: Arc<Mutex<Option<Renderer>>>,
}

impl std::fmt::Debug for PreviewSink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("PreviewSink").finish_non_exhaustive()
    }
}

struct Renderer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    scale: wgpu::Buffer,
    format: wgpu::TextureFormat,
}

impl PreviewSink {
    fn new(shared: &Arc<Mutex<Shared>>) -> Self {
        Self { shared: Arc::clone(shared), renderer: Arc::new(Mutex::new(None)) }
    }

    /// Draws `canvas` into the window, if it is open.
    pub(crate) fn show(&self, gpu: &Gpu, canvas: &wgpu::Texture) {
        let mut shared = self.shared.lock().expect("preview");
        if shared.closed {
            return;
        }
        let size = shared.size;
        if size.0 == 0 || size.1 == 0 {
            return;
        }
        let Some(surface) = shared.surface.as_ref() else { return };
        let mut renderer = self.renderer.lock().expect("preview renderer");
        let renderer = renderer.get_or_insert_with(|| {
            // The canvas holds gamma-encoded values: show them as they are, not encoded again.
            let formats = surface.get_capabilities(&gpu.adapter).formats;
            let format = formats
                .iter()
                .copied()
                .find(|format| !format.is_srgb())
                .or_else(|| formats.first().copied())
                .unwrap_or(wgpu::TextureFormat::Bgra8Unorm);
            Renderer::new(gpu, format)
        });
        if shared.configured != Some(size) {
            surface.configure(
                &gpu.device,
                &wgpu::SurfaceConfiguration {
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    format: renderer.format,
                    width: size.0,
                    height: size.1,
                    present_mode: wgpu::PresentMode::AutoNoVsync,
                    desired_maximum_frame_latency: 1,
                    alpha_mode: wgpu::CompositeAlphaMode::Auto,
                    color_space: wgpu::SurfaceColorSpace::Auto,
                    view_formats: vec![],
                },
            );
            shared.configured = Some(size);
            tracing::debug!("preview: presenting at {}x{}", size.0, size.1);
        }
        let surface = shared.surface.as_ref().expect("checked above");
        let frame = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            // Hidden or busy: nothing to draw this frame.
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => return,
            _ => {
                shared.configured = None;
                return;
            }
        };
        renderer.draw(gpu, canvas, &frame.texture, size);
        gpu.queue.present(frame);
    }
}

impl Renderer {
    fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        let device = &gpu.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("preview"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("preview"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("preview"),
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("preview"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("preview_vertex"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("preview_fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let scale = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("preview scale"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self { pipeline, layout, sampler, scale, format }
    }

    fn draw(&self, gpu: &Gpu, canvas: &wgpu::Texture, target: &wgpu::Texture, size: (u32, u32)) {
        // Letterbox: the canvas's aspect, as large as fits.
        let canvas_aspect = canvas.width() as f32 / canvas.height() as f32;
        let window_aspect = size.0 as f32 / size.1 as f32;
        let scale = if window_aspect > canvas_aspect {
            [canvas_aspect / window_aspect, 1.0, 0.0, 0.0]
        } else {
            [1.0, window_aspect / canvas_aspect, 0.0, 0.0]
        };
        gpu.queue.write_buffer(&self.scale, 0, bytemuck::cast_slice(&scale));
        let canvas_view = canvas.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("preview"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&canvas_view) },
                wgpu::BindGroupEntry { binding: 1, resource: self.scale.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("preview") });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("preview"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color { r: 0.05, g: 0.05, b: 0.05, a: 1.0 }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..4, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
    }
}
