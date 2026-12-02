//! The optional preview window: the program as composited, letterboxed into a window. The window
//! is a plain AppKit window on the main thread ([`Preview::pump`]); the compositor presents each
//! frame to its surface from its own thread. Closing the window closes the preview, not the
//! runtime. With Chromium running, its pump delivers the window's events; without it,
//! [`Preview::pump`] does.
#![allow(unsafe_code)]

use std::sync::{Arc, Mutex};

use crate::gpu::Gpu;

const SHADER: &str = include_str!("compositor/preview.wgsl");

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

/// The preview window, on the main thread.
pub struct Preview {
    window: objc2::rc::Retained<objc2_app_kit::NSWindow>,
    shared: Arc<Mutex<Shared>>,
    /// Whether [`pump`](Self::pump) delivers AppKit's events (no Chromium pump does).
    pump_events: bool,
}

impl Preview {
    /// Opens the preview window, and the sink the runtime draws to. Call on the main thread, after
    /// Chromium starts if it does; `pump_events` when nothing else pumps AppKit's events.
    pub fn new(gpu: &Gpu, title: &str, pump_events: bool) -> Result<(Self, PreviewSink), String> {
        use objc2::{MainThreadMarker, MainThreadOnly as _};
        use objc2_app_kit::{
            NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSWindow, NSWindowStyleMask,
        };
        use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

        let main = MainThreadMarker::new().ok_or("the preview must open on the main thread")?;
        let app = NSApplication::sharedApplication(main);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        if pump_events {
            app.finishLaunching();
        }
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(960.0, 540.0));
        // SAFETY: on the main thread; the window is not released when closed, so `window` stays
        // valid for the surface, which is dropped first.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main),
                frame,
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        window.setTitle(&NSString::from_str(title));
        window.center();
        window.makeKeyAndOrderFront(None);
        app.activate();

        let view = window.contentView().ok_or("the window has no content view")?;
        let pointer = std::ptr::NonNull::new(objc2::rc::Retained::as_ptr(&view).cast_mut().cast())
            .ok_or("the content view is null")?;
        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(wgpu::rwh::RawDisplayHandle::AppKit(wgpu::rwh::AppKitDisplayHandle::new())),
            raw_window_handle: wgpu::rwh::RawWindowHandle::AppKit(wgpu::rwh::AppKitWindowHandle::new(pointer)),
        };
        // SAFETY: the view outlives the surface: the window keeps it, and `Preview` keeps the window
        // until the surface is dropped.
        let surface = unsafe { gpu.instance.create_surface_unsafe(target) }.map_err(|error| error.to_string())?;
        let shared = Arc::new(Mutex::new(Shared { surface: Some(surface), ..Default::default() }));
        let sink = PreviewSink { shared: Arc::clone(&shared), renderer: Arc::new(Mutex::new(None)) };
        let mut preview = Self { window, shared, pump_events };
        preview.measure();
        Ok((preview, sink))
    }

    /// Delivers AppKit's waiting events (when asked to) and follows the window's size, without
    /// blocking. `false` once the window is closed.
    pub fn pump(&mut self) -> bool {
        if self.pump_events {
            use objc2_app_kit::{NSApplication, NSEventMask};
            use objc2_foundation::{NSDate, NSDefaultRunLoopMode};
            if let Some(main) = objc2::MainThreadMarker::new() {
                let app = NSApplication::sharedApplication(main);
                let past = NSDate::distantPast();
                // SAFETY: a static AppKit constant.
                let mode = unsafe { NSDefaultRunLoopMode };
                while let Some(event) =
                    app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&past), mode, true)
                {
                    app.sendEvent(&event);
                }
            }
        }
        if !self.window.isVisible() && !self.window.isMiniaturized() {
            let mut shared = self.shared.lock().expect("preview");
            shared.closed = true;
            shared.surface = None;
            return false;
        }
        self.measure();
        true
    }

    fn measure(&mut self) {
        let Some(view) = self.window.contentView() else { return };
        let bounds = view.bounds();
        let scale = self.window.backingScaleFactor();
        let size = ((bounds.size.width * scale).round() as u32, (bounds.size.height * scale).round() as u32);
        self.shared.lock().expect("preview").size = size;
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        // The surface goes before the window that holds its view.
        self.shared.lock().expect("preview").surface = None;
        self.window.close();
    }
}
