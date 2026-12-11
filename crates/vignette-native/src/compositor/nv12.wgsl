// The canvas as NV12 for the encoder: BT.709, limited range, on the canvas's gamma-encoded values.

@group(0) @binding(0) var canvas: texture_2d<f32>;

@vertex
fn fullscreen_vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}

fn opaque(color: vec4<f32>) -> vec3<f32> {
    // The canvas is premultiplied over black, so its colour is already what shows.
    return color.rgb;
}

@fragment
fn luma_fragment(@builtin(position) position: vec4<f32>) -> @location(0) f32 {
    let rgb = opaque(textureLoad(canvas, vec2<i32>(position.xy), 0));
    let y = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    return (16.0 + 219.0 * y) / 255.0;
}

@fragment
fn chroma_fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec2<f32> {
    let origin = vec2<i32>(position.xy) * 2;
    let rgb = (opaque(textureLoad(canvas, origin, 0))
        + opaque(textureLoad(canvas, origin + vec2<i32>(1, 0), 0))
        + opaque(textureLoad(canvas, origin + vec2<i32>(0, 1), 0))
        + opaque(textureLoad(canvas, origin + vec2<i32>(1, 1), 0))) * 0.25;
    let cb = dot(rgb, vec3<f32>(-0.1146, -0.3854, 0.5));
    let cr = dot(rgb, vec3<f32>(0.5, -0.4542, -0.0458));
    return (vec2<f32>(128.0, 128.0) + 224.0 * vec2<f32>(cb, cr)) / 255.0;
}
