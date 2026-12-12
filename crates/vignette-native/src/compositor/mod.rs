//! The compositor: draws the active scene's items into the canvas, as the DOM target lays them out,
//! and converts the canvas to NV12 for the encoder.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bytemuck::{Pod, Zeroable};
use vignette_target::stream::{Item, Rect, Size};

use crate::gpu::Gpu;
use crate::state::RenderState;
use crate::video::{Surface, VideoSlot};

/// Bound both GPU memory and the number of pictures ahead of audio, including the one
/// being encoded. Three 3840 × 2160 NV12 buffers occupy about 36 MiB.
const VIDEO_IN_FLIGHT: usize = 3;

/// The compositor owns one reference. While the encoder owns another, this buffer
/// cannot be reused, even after the compositor has moved on to another frame.
#[derive(Debug)]
struct Readback {
    device: wgpu::Device,
    buffer: wgpu::Buffer,
    stride: usize,
    height: usize,
}

#[derive(Debug)]
pub(crate) struct Nv12Frame {
    readback: Arc<Readback>,
    submission: wgpu::SubmissionIndex,
}

impl Nv12Frame {
    /// Wait on the encoder thread for this picture only. Later uploads and draws may
    /// already have been submitted. A stuck device must not block shutdown indefinitely.
    pub(crate) fn map(&self) -> Option<MappedNv12<'_>> {
        let wait = wgpu::PollType::Wait {
            submission_index: Some(self.submission.clone()),
            timeout: Some(Duration::from_millis(500)),
        };
        if let Err(error) = self.readback.device.poll(wait) {
            tracing::warn!("waiting for NV12 readback: {error}");
            return None;
        }
        let data = self
            .readback
            .buffer
            .slice(..)
            .get_mapped_range()
            .inspect_err(|error| tracing::warn!("mapping NV12 readback: {error}"))
            .ok()?;
        Some(MappedNv12 { data, readback: &self.readback })
    }
}

impl Drop for Nv12Frame {
    fn drop(&mut self) {
        // Also cancels a pending map when the queue is closed or an output disappears.
        self.readback.buffer.unmap();
    }
}

/// Borrowing the frame keeps the mapped view inside the buffer's lease.
pub(crate) struct MappedNv12<'a> {
    data: wgpu::BufferView,
    readback: &'a Readback,
}

impl MappedNv12<'_> {
    pub(crate) fn planes(&self) -> (&[u8], &[u8], usize) {
        let stride = self.readback.stride;
        let (y, uv) = self.data.split_at(stride * self.readback.height);
        (y, uv, stride)
    }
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
    bind_group: wgpu::BindGroup,
    premultiplied: bool,
    /// Drawn through the Y′CbCr pipeline.
    yuv: bool,
}

pub(crate) struct Compositor {
    gpu: Gpu,
    width: u32,
    height: u32,
    /// The canvas size items are laid out in; the frame is `width` × `height`, smaller when the
    /// canvas is larger than the GPU's largest texture.
    layout: [f32; 2],
    canvas: wgpu::Texture,
    canvas_view: wgpu::TextureView,
    item_pipeline: wgpu::RenderPipeline,
    yuv_pipeline: wgpu::RenderPipeline,
    uniform_layout: wgpu::BindGroupLayout,
    texture_layout: wgpu::BindGroupLayout,
    yuv_layout: wgpu::BindGroupLayout,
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
    readbacks: Vec<Arc<Readback>>,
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
    /// A compositor drawing a canvas of `layout` size into `width` × `height` frames (both even).
    #[allow(clippy::too_many_lines)]
    pub(crate) fn new(gpu: Gpu, width: u32, height: u32, layout: [f32; 2]) -> Self {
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
        let plane = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let yuv_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("item planes"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                plane(2),
                plane(3),
                plane(4),
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let item_pipeline_for = |layout: &wgpu::BindGroupLayout, fragment: &str| {
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(fragment),
                bind_group_layouts: &[Some(&uniform_layout), Some(layout)],
                ..Default::default()
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(fragment),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("item_vertex"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(fragment),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let item_pipeline = item_pipeline_for(&texture_layout, "item_fragment");
        let yuv_pipeline = item_pipeline_for(&yuv_layout, "item_yuv_fragment");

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

        Self {
            gpu,
            width,
            height,
            layout,
            canvas,
            canvas_view,
            item_pipeline,
            yuv_pipeline,
            uniform_layout,
            texture_layout,
            yuv_layout,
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
            readbacks: Vec::new(),
            cache: HashMap::new(),
        }
    }

    /// The canvas texture, for the preview.
    pub(crate) fn canvas(&self) -> &wgpu::Texture {
        &self.canvas
    }

    /// Draw even when the encoder is busy. Only schedule conversion and readback when
    /// an output wants the picture and a buffer is free.
    pub(crate) fn render(&mut self, state: &RenderState, nv12: bool) -> Option<Nv12Frame> {
        self.refresh_textures(state);
        let canvas = self.layout;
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
            let mut yuv = None;
            for (index, (_, key)) in draws.iter().enumerate() {
                let Some(bound) = self.cache.get(key).and_then(|cached| cached.bound.as_ref()) else { continue };
                if yuv != Some(bound.yuv) {
                    pass.set_pipeline(if bound.yuv { &self.yuv_pipeline } else { &self.item_pipeline });
                    yuv = Some(bound.yuv);
                }
                pass.set_bind_group(0, &self.uniform_bind_group, &[(index as u64 * self.uniform_stride) as u32]);
                pass.set_bind_group(1, &bound.bind_group, &[]);
                pass.draw(0..4, 0..1);
            }
        }
        let Some(readback) = nv12.then(|| self.take_readback()).flatten() else {
            self.gpu.queue.submit([encoder.finish()]);
            return None;
        };
        self.convert(&mut encoder, &readback);
        let submission = self.gpu.queue.submit([encoder.finish()]);
        readback.buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        Some(Nv12Frame { readback, submission })
    }

    fn take_readback(&mut self) -> Option<Arc<Readback>> {
        for slot in &mut self.readbacks {
            // An exclusive reference means the previous owner finished unmapping it.
            if Arc::get_mut(slot).is_some() {
                return Some(Arc::clone(slot));
            }
        }
        if self.readbacks.len() == VIDEO_IN_FLIGHT {
            return None;
        }
        // Both rows have the same byte width: one Y per pixel, one UV pair per two.
        let stride = aligned(self.width);
        let buffer = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nv12 readback"),
            size: u64::from(stride) * u64::from(self.height + self.height / 2),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let slot = Arc::new(Readback {
            buffer,
            device: self.gpu.device.clone(),
            stride: stride as usize,
            height: self.height as usize,
        });
        self.readbacks.push(Arc::clone(&slot));
        Some(slot)
    }

    fn convert(&self, encoder: &mut wgpu::CommandEncoder, readback: &Readback) {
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
        let luma_bytes = (readback.stride * readback.height) as u64;
        for (texture, offset, width, height) in
            [(&self.luma, 0, self.width, self.height), (&self.chroma, luma_bytes, self.width / 2, self.height / 2)]
        {
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(readback.stride as u32),
                        rows_per_image: Some(height),
                    },
                },
                wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            );
        }
    }

    /// Binds each item's newest surface (its source uploaded it), and forgets sources no item
    /// shows.
    fn refresh_textures(&mut self, state: &RenderState) {
        let mut live = Vec::with_capacity(state.items.len());
        for render_item in &state.items {
            let key = Arc::as_ptr(&render_item.video) as usize;
            live.push(key);
            let seen = self.cache.get(&key).map_or(0, |cached| cached.generation);
            let Some((generation, surface)) = render_item.video.newer_than(seen) else { continue };
            let bound = surface.map(|surface| self.bind(&surface));
            self.cache.insert(key, Cached { _slot: Arc::clone(&render_item.video), generation, bound });
        }
        self.cache.retain(|key, _| live.contains(key));
    }

    fn bind(&self, surface: &Surface) -> Bound {
        match surface {
            Surface::Rgba { texture, premultiplied } => {
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                Bound { bind_group: self.texture_bind_group(&view), premultiplied: *premultiplied, yuv: false }
            }
            Surface::Yuv { planes, conversion } => {
                let views: Vec<wgpu::TextureView> =
                    planes.iter().map(|plane| plane.create_view(&wgpu::TextureViewDescriptor::default())).collect();
                let bind_group = self.gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("source planes"),
                    layout: &self.yuv_layout,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                        wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&views[0]) },
                        wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&views[1]) },
                        wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&views[2]) },
                        wgpu::BindGroupEntry { binding: 5, resource: conversion.as_entire_binding() },
                    ],
                });
                Bound { bind_group, premultiplied: true, yuv: true }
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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::state::RenderItem;
    use crate::video::{CpuFrame, VideoFrame, VideoOutput, YuvFrame, YuvMatrix};

    fn rect() -> impl Strategy<Value = serde_json::Value> {
        (-500.0f64..2500.0, -500.0f64..1500.0, 0.0f64..2500.0, 0.0f64..1500.0)
            .prop_map(|(x, y, width, height)| json!({ "x": x, "y": y, "width": width, "height": height }))
    }

    fn item_json(
        frame: serde_json::Value,
        destination: serde_json::Value,
        clip: Option<serde_json::Value>,
        crop: [f64; 4],
        opacity: f64,
        rotation: f64,
    ) -> serde_json::Value {
        let mut item = json!({
            "id": "item",
            "sourceId": "source",
            "frame": frame,
            "placement": {
                "destination": destination,
                "sourceCrop": { "top": crop[0], "right": crop[1], "bottom": crop[2], "left": crop[3] },
                "alignment": { "horizontal": "center", "vertical": "center" },
                "fit": "stretch",
            },
            "visible": true,
            "opacity": opacity,
            "rotation": rotation,
        });
        if let Some(clip) = clip {
            item["clip"] = clip;
        }
        item
    }

    fn item() -> impl Strategy<Value = (Item, Size)> {
        (
            rect(),
            rect(),
            prop::option::of(rect()),
            [0.0f64..300.0, 0.0f64..300.0, 0.0f64..300.0, 0.0f64..300.0],
            -0.5f64..1.5,
            -720.0f64..720.0,
            (1.0f64..4000.0, 1.0f64..4000.0),
        )
            .prop_map(|(frame, destination, clip, crop, opacity, rotation, (width, height))| {
                let item = item_json(frame, destination, clip, crop, opacity, rotation);
                (serde_json::from_value(item).expect("an item"), Size { width, height })
            })
    }

    fn contains(outer: &Rect, inner: [f32; 4]) -> bool {
        let slack = 1e-3 * (1.0 + outer.x.abs().max(outer.width.abs()) as f32);
        inner[0] >= outer.x as f32 - slack
            && inner[1] >= outer.y as f32 - slack
            && inner[0] + inner[2] <= (outer.x + outer.width) as f32 + slack
            && inner[1] + inner[3] <= (outer.y + outer.height) as f32 + slack
    }

    proptest! {
        /// What an item draws lies within its frame, its destination and its clip; it samples only
        /// the cropped source; and every value is finite.
        #[test]
        fn items_draw_within_their_bounds((item, size) in item()) {
            let Some(uniform) = item_uniform(&item, &size, [1920.0, 1080.0], true) else {
                return Ok(());
            };
            let values = [uniform.rect.as_slice(), &uniform.uv, &uniform.center, &uniform.rotation, &[uniform.opacity]].concat();
            prop_assert!(values.iter().all(|value| value.is_finite()), "{values:?}");
            prop_assert!(uniform.rect[2] > 0.0 && uniform.rect[3] > 0.0);
            prop_assert!(contains(&item.frame, uniform.rect));
            prop_assert!(contains(&item.placement.destination, uniform.rect));
            if let Some(clip) = &item.clip {
                prop_assert!(contains(clip, uniform.rect));
            }
            let crop = &item.placement.source_crop;
            let (u0, u1) = ((crop.left / size.width) as f32, ((size.width - crop.right) / size.width) as f32);
            let (v0, v1) = ((crop.top / size.height) as f32, ((size.height - crop.bottom) / size.height) as f32);
            let slack = 1e-4;
            prop_assert!(uniform.uv[0] >= u0 - slack && uniform.uv[2] <= u1 + slack && uniform.uv[0] <= uniform.uv[2] + slack);
            prop_assert!(uniform.uv[1] >= v0 - slack && uniform.uv[3] <= v1 + slack && uniform.uv[1] <= uniform.uv[3] + slack);
            prop_assert!((0.0..=1.0).contains(&uniform.opacity) && uniform.opacity > 0.0);
        }
    }

    /// One device for every test: sources upload on the device the compositor draws with.
    fn gpu() -> Gpu {
        static GPU: std::sync::OnceLock<Gpu> = std::sync::OnceLock::new();
        GPU.get_or_init(|| Gpu::new().expect("a GPU for compositor tests")).clone()
    }

    /// Waits for the uploader to show what `output` presented (or a moment, for a frame it drops).
    fn uploaded(output: &VideoOutput) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while output.slot.newer_than(0).is_none_or(|(_, surface)| surface.is_none())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// A render state of one item showing `frame` at `destination` (also its frame), unrotated.
    fn one_item(frame: CpuFrame, destination: [f64; 4]) -> (RenderState, VideoOutput) {
        let output = VideoOutput::new(gpu());
        output.present(VideoFrame::Cpu(frame.clone()));
        if frame.width <= gpu().device.limits().max_texture_dimension_2d {
            uploaded(&output);
        }
        let rect =
            json!({ "x": destination[0], "y": destination[1], "width": destination[2], "height": destination[3] });
        let item: Item =
            serde_json::from_value(item_json(rect.clone(), rect, None, [0.0; 4], 1.0, 0.0)).expect("an item");
        let state = RenderState {
            revision: 1,
            items: vec![RenderItem {
                item,
                source_size: Size { width: f64::from(frame.width), height: f64::from(frame.height) },
                video: Arc::clone(&output.slot),
            }],
            ..Default::default()
        };
        (state, output)
    }

    /// Luma of BT.709 limited-range white and black.
    const WHITE: u8 = 235;
    const BLACK: u8 = 16;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// A white item lands exactly on its rectangle: luma inside it (a pixel in from its edges)
        /// is white, outside (a pixel out) black.
        #[test]
        fn items_render_where_they_are_placed(x in -50i64..300, y in -50i32..200, width in 4u32..300, height in 4u32..200) {
            let (canvas_width, canvas_height) = (320u32, 240u32);
            let frame = CpuFrame::rgba(4, 4, vec![255; 64]);
            let (state, _output) = one_item(frame, [x as f64, f64::from(y), f64::from(width), f64::from(height)]);
            let layout = [canvas_width as f32, canvas_height as f32];
            let mut compositor = Compositor::new(gpu(), canvas_width, canvas_height, layout);
            let nv12 = compositor.render(&state, true).expect("NV12");
            let mapped = nv12.map().expect("mapped");
            let (y_plane, _, stride) = mapped.planes();
            let luma = |px: i64, py: i64| y_plane[(py as usize) * stride + px as usize];
            for py in 0..i64::from(canvas_height) {
                for px in 0..i64::from(canvas_width) {
                    let (left, top) = (x, i64::from(y));
                    let (right, bottom) = (left + i64::from(width), top + i64::from(height));
                    let inside = px > left && px < right - 1 && py > top && py < bottom - 1;
                    let outside = px < left - 1 || px > right || py < top - 1 || py > bottom;
                    if inside {
                        prop_assert!(luma(px, py).abs_diff(WHITE) <= 2, "({px}, {py}) inside is {}", luma(px, py));
                    } else if outside {
                        prop_assert!(luma(px, py).abs_diff(BLACK) <= 2, "({px}, {py}) outside is {}", luma(px, py));
                    }
                }
            }
        }
    }

    /// R′G′B′ (0–1) as 8-bit Y′CbCr through `matrix` and range: the reference the decoder's
    /// planes are checked against.
    fn encode(rgb: [f64; 3], matrix: YuvMatrix, full_range: bool) -> [u8; 3] {
        let (kr, kb) = match matrix {
            YuvMatrix::Bt709 => (0.2126, 0.0722),
            YuvMatrix::Bt601 => (0.299, 0.114),
        };
        let luma = kr * rgb[0] + (1.0 - kr - kb) * rgb[1] + kb * rgb[2];
        let (cb, cr) = ((rgb[2] - luma) / (2.0 * (1.0 - kb)), (rgb[0] - luma) / (2.0 * (1.0 - kr)));
        let (y, c) = if full_range { (255.0 * luma, 255.0) } else { (16.0 + 219.0 * luma, 224.0) };
        [y, 128.0 + c * cb, 128.0 + c * cr].map(|value| value.round().clamp(0.0, 255.0) as u8)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// A video frame's planes come out of the compositor as the same colour: through the
        /// frame's matrix and range to R′G′B′, then the encoder's BT.709 to NV12, within rounding.
        #[test]
        fn video_planes_keep_their_colour(rgb in [0.05f64..0.95, 0.05f64..0.95, 0.05f64..0.95], bt709 in any::<bool>(), full_range in any::<bool>(), width in 2u32..40, height in 2u32..40) {
            let matrix = if bt709 { YuvMatrix::Bt709 } else { YuvMatrix::Bt601 };
            let [y, cb, cr] = encode(rgb, matrix, full_range);
            let chroma = (width.div_ceil(2), height.div_ceil(2));
            let frame = YuvFrame {
                width,
                height,
                planes: [vec![y; (width * height) as usize], vec![cb; (chroma.0 * chroma.1) as usize], vec![cr; (chroma.0 * chroma.1) as usize]],
                strides: [width, chroma.0, chroma.0],
                matrix,
                full_range,
            };
            let output = VideoOutput::new(gpu());
            output.present(VideoFrame::Yuv(frame));
            uploaded(&output);
            let rect = json!({ "x": 0, "y": 0, "width": 64, "height": 64 });
            let item: Item = serde_json::from_value(item_json(rect.clone(), rect, None, [0.0; 4], 1.0, 0.0)).expect("an item");
            let state = RenderState {
                revision: 1,
                items: vec![RenderItem { item, source_size: Size { width: f64::from(width), height: f64::from(height) }, video: Arc::clone(&output.slot) }],
                ..Default::default()
            };
            let mut compositor = Compositor::new(gpu(), 64, 64, [64.0, 64.0]);
            let nv12 = compositor.render(&state, true).expect("NV12");
            let expected = encode(rgb, YuvMatrix::Bt709, false);
            let mapped = nv12.map().expect("mapped");
            let (y, uv, stride) = mapped.planes();
            let actual = [y[32 * stride + 32], uv[16 * stride + 32], uv[16 * stride + 33]];
            for (actual, expected) in actual.iter().zip(expected) {
                prop_assert!(actual.abs_diff(expected) <= 3, "{actual:?} for {expected:?}: {rgb:?} {matrix:?} full {full_range}");
            }
        }
    }

    /// A frame larger than the GPU's largest texture (a panoramic image, say) is not drawn, and
    /// the compositor carries on, rather than panicking on wgpu's validation error.
    #[test]
    fn an_oversized_frame_does_not_stop_the_compositor() {
        let gpu = gpu();
        let too_wide = gpu.device.limits().max_texture_dimension_2d + 1;
        let frame = CpuFrame::rgba(too_wide, 1, vec![255; too_wide as usize * 4]);
        let (state, _output) = one_item(frame, [0.0, 0.0, 64.0, 64.0]);
        let mut compositor = Compositor::new(gpu, 64, 64, [64.0, 64.0]);
        let nv12 = compositor.render(&state, true).expect("NV12");
        let mapped = nv12.map().expect("mapped");
        let (y, _, stride) = mapped.planes();
        assert!(y.chunks_exact(stride).all(|row| row[..64].iter().all(|luma| luma.abs_diff(BLACK) <= 2)));
    }
}
