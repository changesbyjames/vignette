//! The compositor: draws the active scene's items into the canvas, as the DOM target lays them out,
//! and converts the canvas to NV12 for the encoder.

use std::collections::HashMap;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use vignette_target::stream::{Item, Rect, Size};

use crate::gpu::Gpu;
use crate::state::RenderState;
use crate::video::{PixelFormat, VideoFrame, VideoSlot};

/// One composited frame as NV12: a full-size luma plane and a half-size interleaved chroma plane,
/// both tightly packed.
#[derive(Debug)]
pub(crate) struct Nv12Frame {
    pub(crate) y: Vec<u8>,
    pub(crate) uv: Vec<u8>,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct ItemUniform {
    rect: [f32; 4],
    uv: [f32; 4],
    center: [f32; 2],
    rotation: [f32; 2],
    canvas: [f32; 2],
    opacity: f32,
    premultiplied: f32,
}

/// A source's texture, as last uploaded or presented.
struct Cached {
    /// Keeps the slot alive so its address, the cache key, is not reused.
    _slot: Arc<VideoSlot>,
    generation: u64,
    bound: Option<Bound>,
}

struct Bound {
    /// The texture the compositor owns, for CPU frames; reused while the size and format hold.
    owned: Option<(wgpu::Texture, u32, u32, wgpu::TextureFormat)>,
    bind_group: wgpu::BindGroup,
    premultiplied: bool,
}

pub(crate) struct Compositor {
    gpu: Gpu,
    width: u32,
    height: u32,
    canvas: wgpu::Texture,
    canvas_view: wgpu::TextureView,
    item_pipeline: wgpu::RenderPipeline,
    uniform_layout: wgpu::BindGroupLayout,
    texture_layout: wgpu::BindGroupLayout,
    uniforms: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    uniform_capacity: usize,
    uniform_stride: u64,
    sampler: wgpu::Sampler,
    luma_pipeline: wgpu::RenderPipeline,
    chroma_pipeline: wgpu::RenderPipeline,
    canvas_bind_group: wgpu::BindGroup,
    luma: wgpu::Texture,
    chroma: wgpu::Texture,
    readback: wgpu::Buffer,
    luma_row: u32,
    chroma_row: u32,
    cache: HashMap<usize, Cached>,
}

const ITEMS: &str = include_str!("items.wgsl");
const NV12: &str = include_str!("nv12.wgsl");

/// Rows copied out of a texture are padded to this many bytes.
const ROW_ALIGNMENT: u32 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;

fn aligned(bytes: u32) -> u32 {
    bytes.div_ceil(ROW_ALIGNMENT) * ROW_ALIGNMENT
}

impl Compositor {
    /// A compositor for a `width` × `height` canvas; both must be even.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn new(gpu: Gpu, width: u32, height: u32) -> Self {
        let device = &gpu.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("items"),
            source: wgpu::ShaderSource::Wgsl(ITEMS.into()),
        });
        let nv12 = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nv12"),
            source: wgpu::ShaderSource::Wgsl(NV12.into()),
        });
        let canvas = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("canvas"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let canvas_view = canvas.create_view(&wgpu::TextureViewDescriptor::default());

        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("item uniform"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(std::mem::size_of::<ItemUniform>() as u64),
                },
                count: None,
            }],
        });
        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("item texture"),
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
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let item_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("item"),
            bind_group_layouts: &[Some(&uniform_layout), Some(&texture_layout)],
            ..Default::default()
        });
        let item_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("item"),
            layout: Some(&item_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("item_vertex"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("item_fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let uniform_stride = u64::from(device.limits().min_uniform_buffer_offset_alignment)
            .max(std::mem::size_of::<ItemUniform>() as u64);
        let uniform_capacity = 64;
        let (uniforms, uniform_bind_group) = uniform_buffer(device, &uniform_layout, uniform_capacity, uniform_stride);

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("source"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let canvas_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("canvas"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let canvas_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("canvas"),
            layout: &canvas_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&canvas_view) }],
        });
        let conversion_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nv12"),
            bind_group_layouts: &[Some(&canvas_layout)],
            ..Default::default()
        });
        let conversion = |entry: &str, format: wgpu::TextureFormat| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&conversion_layout),
                vertex: wgpu::VertexState {
                    module: &nv12,
                    entry_point: Some("fullscreen_vertex"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &nv12,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let luma_pipeline = conversion("luma_fragment", wgpu::TextureFormat::R8Unorm);
        let chroma_pipeline = conversion("chroma_fragment", wgpu::TextureFormat::Rg8Unorm);
        let plane = |label: &str, width: u32, height: u32, format: wgpu::TextureFormat| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        };
        let luma = plane("luma", width, height, wgpu::TextureFormat::R8Unorm);
        let chroma = plane("chroma", width / 2, height / 2, wgpu::TextureFormat::Rg8Unorm);
        let luma_row = aligned(width);
        let chroma_row = aligned(width);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nv12 readback"),
            size: u64::from(luma_row) * u64::from(height) + u64::from(chroma_row) * u64::from(height / 2),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        Self {
            gpu,
            width,
            height,
            canvas,
            canvas_view,
            item_pipeline,
            uniform_layout,
            texture_layout,
            uniforms,
            uniform_bind_group,
            uniform_capacity,
            uniform_stride,
            sampler,
            luma_pipeline,
            chroma_pipeline,
            canvas_bind_group,
            luma,
            chroma,
            readback,
            luma_row,
            chroma_row,
            cache: HashMap::new(),
        }
    }

    /// The canvas texture, for the preview.
    pub(crate) fn canvas(&self) -> &wgpu::Texture {
        &self.canvas
    }

    /// Draws `state` into the canvas and, when `nv12` is asked for, reads it back as NV12.
    pub(crate) fn render(&mut self, state: &RenderState, nv12: bool) -> Option<Nv12Frame> {
        self.refresh_textures(state);
        let canvas = [self.width as f32, self.height as f32];
        let mut draws: Vec<(ItemUniform, usize)> = Vec::new();
        for render_item in &state.items {
            let key = Arc::as_ptr(&render_item.video) as usize;
            let Some(bound) = self.cache.get(&key).and_then(|cached| cached.bound.as_ref()) else { continue };
            if let Some(uniform) =
                item_uniform(&render_item.item, &render_item.source_size, canvas, bound.premultiplied)
            {
                draws.push((uniform, key));
            }
        }
        if draws.len() > self.uniform_capacity {
            self.uniform_capacity = draws.len().next_power_of_two();
            (self.uniforms, self.uniform_bind_group) =
                uniform_buffer(&self.gpu.device, &self.uniform_layout, self.uniform_capacity, self.uniform_stride);
        }
        for (index, (uniform, _)) in draws.iter().enumerate() {
            self.gpu.queue.write_buffer(
                &self.uniforms,
                index as u64 * self.uniform_stride,
                bytemuck::bytes_of(uniform),
            );
        }

        let mut encoder =
            self.gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("composite") });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("items"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.canvas_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.item_pipeline);
            for (index, (_, key)) in draws.iter().enumerate() {
                let Some(bound) = self.cache.get(key).and_then(|cached| cached.bound.as_ref()) else { continue };
                pass.set_bind_group(0, &self.uniform_bind_group, &[(index as u64 * self.uniform_stride) as u32]);
                pass.set_bind_group(1, &bound.bind_group, &[]);
                pass.draw(0..4, 0..1);
            }
        }
        if !nv12 {
            self.gpu.queue.submit([encoder.finish()]);
            return None;
        }
        self.convert(&mut encoder);
        self.gpu.queue.submit([encoder.finish()]);
        Some(self.read_nv12())
    }

    fn convert(&self, encoder: &mut wgpu::CommandEncoder) {
        for (pipeline, target) in [(&self.luma_pipeline, &self.luma), (&self.chroma_pipeline, &self.chroma)] {
            let view = target.create_view(&wgpu::TextureViewDescriptor::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nv12"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.canvas_bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        let luma_bytes = u64::from(self.luma_row) * u64::from(self.height);
        for (texture, row, offset, width, height) in [
            (&self.luma, self.luma_row, 0, self.width, self.height),
            (&self.chroma, self.chroma_row, luma_bytes, self.width / 2, self.height / 2),
        ] {
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(row),
                        rows_per_image: Some(height),
                    },
                },
                wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            );
        }
    }

    fn read_nv12(&self) -> Nv12Frame {
        let slice = self.readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = self.gpu.device.poll(wgpu::PollType::wait_indefinitely());
        let width = self.width as usize;
        let height = self.height as usize;
        let mut y = Vec::with_capacity(width * height);
        let mut uv = Vec::with_capacity(width * height / 2);
        {
            let data = slice.get_mapped_range().expect("the readback buffer is mapped");
            let luma_row = self.luma_row as usize;
            let chroma_row = self.chroma_row as usize;
            for row in 0..height {
                y.extend_from_slice(&data[row * luma_row..row * luma_row + width]);
            }
            let base = luma_row * height;
            for row in 0..height / 2 {
                let start = base + row * chroma_row;
                uv.extend_from_slice(&data[start..start + width]);
            }
        }
        self.readback.unmap();
        Nv12Frame { y, uv }
    }

    /// Uploads or binds each item's newest frame, and forgets sources no item shows.
    fn refresh_textures(&mut self, state: &RenderState) {
        let mut live = Vec::with_capacity(state.items.len());
        for render_item in &state.items {
            let key = Arc::as_ptr(&render_item.video) as usize;
            live.push(key);
            let seen = self.cache.get(&key).map_or(0, |cached| cached.generation);
            let Some((generation, frame)) = render_item.video.newer_than(seen) else { continue };
            let previous = self.cache.remove(&key).and_then(|cached| cached.bound);
            let bound = frame.and_then(|frame| self.bind(&frame, previous));
            self.cache.insert(key, Cached { _slot: Arc::clone(&render_item.video), generation, bound });
        }
        self.cache.retain(|key, _| live.contains(key));
    }

    fn bind(&self, frame: &VideoFrame, previous: Option<Bound>) -> Option<Bound> {
        let device = &self.gpu.device;
        match frame {
            VideoFrame::Texture { texture, premultiplied } => {
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                Some(Bound { owned: None, bind_group: self.texture_bind_group(&view), premultiplied: *premultiplied })
            }
            VideoFrame::Cpu(cpu) => {
                if cpu.width == 0 || cpu.height == 0 || (cpu.stride as usize) * (cpu.height as usize) > cpu.data.len() {
                    return None;
                }
                let format = match cpu.format {
                    PixelFormat::Rgba8 => wgpu::TextureFormat::Rgba8Unorm,
                    PixelFormat::Bgra8 => wgpu::TextureFormat::Bgra8Unorm,
                };
                let reusable = previous.and_then(|bound| bound.owned).filter(|(_, width, height, owned_format)| {
                    *width == cpu.width && *height == cpu.height && *owned_format == format
                });
                let texture = match reusable {
                    Some((texture, ..)) => texture,
                    None => device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("source frame"),
                        size: wgpu::Extent3d { width: cpu.width, height: cpu.height, depth_or_array_layers: 1 },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                        view_formats: &[],
                    }),
                };
                self.gpu.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &cpu.data,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(cpu.stride),
                        rows_per_image: Some(cpu.height),
                    },
                    wgpu::Extent3d { width: cpu.width, height: cpu.height, depth_or_array_layers: 1 },
                );
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let bind_group = self.texture_bind_group(&view);
                Some(Bound {
                    owned: Some((texture, cpu.width, cpu.height, format)),
                    bind_group,
                    premultiplied: cpu.premultiplied,
                })
            }
        }
    }

    fn texture_bind_group(&self, view: &wgpu::TextureView) -> wgpu::BindGroup {
        self.gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("source"),
            layout: &self.texture_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        })
    }
}

fn uniform_buffer(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    capacity: usize,
    stride: u64,
) -> (wgpu::Buffer, wgpu::BindGroup) {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("items"),
        size: stride * capacity as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("items"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &buffer,
                offset: 0,
                size: wgpu::BufferSize::new(std::mem::size_of::<ItemUniform>() as u64),
            }),
        }],
    });
    (buffer, bind_group)
}

/// The intersection of two rectangles, or `None` when they do not overlap.
fn intersect(first: &Rect, second: &Rect) -> Option<Rect> {
    let x = first.x.max(second.x);
    let y = first.y.max(second.y);
    let right = (first.x + first.width).min(second.x + second.width);
    let bottom = (first.y + first.height).min(second.y + second.height);
    if right <= x || bottom <= y {
        return None;
    }
    Some(Rect { x, y, width: right - x, height: bottom - y })
}

/// How the DOM target places an item, as one textured quad: the wrapper at the frame, clipped to
/// the frame and the clip and rotated about the frame's centre; the content host at the destination;
/// the source cropped by the placement's crop and scaled into it.
fn item_uniform(item: &Item, size: &Size, canvas: [f32; 2], premultiplied: bool) -> Option<ItemUniform> {
    if !item.visible || item.opacity <= 0.0 {
        return None;
    }
    let destination = &item.placement.destination;
    let crop = &item.placement.source_crop;
    let mut visible = intersect(&item.frame, destination)?;
    if let Some(clip) = &item.clip {
        visible = intersect(&visible, clip)?;
    }
    let effective_width = size.width - crop.left - crop.right;
    let effective_height = size.height - crop.top - crop.bottom;
    if effective_width <= 0.0 || effective_height <= 0.0 || destination.width <= 0.0 || destination.height <= 0.0 {
        return None;
    }
    let u = |x: f64| ((crop.left + (x - destination.x) * effective_width / destination.width) / size.width) as f32;
    let v = |y: f64| ((crop.top + (y - destination.y) * effective_height / destination.height) / size.height) as f32;
    let radians = item.rotation.to_radians();
    Some(ItemUniform {
        rect: [visible.x as f32, visible.y as f32, visible.width as f32, visible.height as f32],
        uv: [u(visible.x), v(visible.y), u(visible.x + visible.width), v(visible.y + visible.height)],
        center: [(item.frame.x + item.frame.width / 2.0) as f32, (item.frame.y + item.frame.height / 2.0) as f32],
        rotation: [radians.cos() as f32, radians.sin() as f32],
        canvas,
        opacity: item.opacity.clamp(0.0, 1.0) as f32,
        premultiplied: if premultiplied { 1.0 } else { 0.0 },
    })
}
