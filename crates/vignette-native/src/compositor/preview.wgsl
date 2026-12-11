@group(0) @binding(0) var canvas: texture_2d<f32>;

// The preview: the canvas, letterboxed into the window.

struct Preview {
    scale: vec2<f32>,
}

@group(0) @binding(1) var<uniform> preview: Preview;
@group(0) @binding(2) var preview_sampler: sampler;

struct PreviewVaryings {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn preview_vertex(@builtin(vertex_index) index: u32) -> PreviewVaryings {
    let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
    var out: PreviewVaryings;
    out.position = vec4<f32>((corner * 2.0 - 1.0) * vec2<f32>(preview.scale.x, -preview.scale.y), 0.0, 1.0);
    out.uv = corner;
    return out;
}

@fragment
fn preview_fragment(in: PreviewVaryings) -> @location(0) vec4<f32> {
    return vec4<f32>(textureSample(canvas, preview_sampler, in.uv).rgb, 1.0);
}
