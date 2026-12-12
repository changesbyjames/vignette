// Items: each is an axis-aligned rectangle in canvas pixels (its frame, clip and destination
// intersected), rotated about its frame's centre, textured from its source.

struct Item {
    rect: vec4<f32>,      // x, y, width, height of the visible part, before rotation
    uv: vec4<f32>,        // u0, v0, u1, v1 at the rect's corners
    center: vec2<f32>,    // rotation centre: the frame's centre
    rotation: vec2<f32>,  // cos, sin
    canvas: vec2<f32>,
    opacity: f32,
    premultiplied: f32,
}

@group(0) @binding(0) var<uniform> item: Item;
@group(1) @binding(0) var source: texture_2d<f32>;
@group(1) @binding(1) var source_sampler: sampler;

struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn item_vertex(@builtin(vertex_index) index: u32) -> Varyings {
    let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
    let point = item.rect.xy + corner * item.rect.zw;
    let offset = point - item.center;
    let rotated = vec2<f32>(
        offset.x * item.rotation.x - offset.y * item.rotation.y,
        offset.x * item.rotation.y + offset.y * item.rotation.x,
    ) + item.center;
    var out: Varyings;
    out.position = vec4<f32>(rotated.x / item.canvas.x * 2.0 - 1.0, 1.0 - rotated.y / item.canvas.y * 2.0, 0.0, 1.0);
    out.uv = mix(item.uv.xy, item.uv.zw, corner);
    return out;
}

@fragment
fn item_fragment(in: Varyings) -> @location(0) vec4<f32> {
    var color = textureSample(source, source_sampler, in.uv);
    if item.premultiplied < 0.5 {
        color = vec4<f32>(color.rgb * color.a, color.a);
    }
    return color * item.opacity;
}

// Video's own planes: Y′CbCr, each an 8-bit texture, to R′G′B′ through the frame's matrix.
struct Conversion {
    // Rows of the matrix applied to (Y′, Cb, Cr, 1) after scaling to range: R′, G′, B′.
    red: vec4<f32>,
    green: vec4<f32>,
    blue: vec4<f32>,
    interleaved: f32,
}

@group(1) @binding(2) var plane_y: texture_2d<f32>;
@group(1) @binding(3) var plane_cb: texture_2d<f32>;
@group(1) @binding(4) var plane_cr: texture_2d<f32>;
@group(1) @binding(5) var<uniform> conversion: Conversion;

@fragment
fn item_yuv_fragment(in: Varyings) -> @location(0) vec4<f32> {
    let chroma = textureSample(plane_cb, source_sampler, in.uv).rg;
    var cr = chroma.g;
    if conversion.interleaved < 0.5 {
        cr = textureSample(plane_cr, source_sampler, in.uv).r;
    }
    let yuv = vec4<f32>(textureSample(plane_y, source_sampler, in.uv).r, chroma.r, cr, 1.0);
    let rgb = clamp(vec3<f32>(dot(conversion.red, yuv), dot(conversion.green, yuv), dot(conversion.blue, yuv)), vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(rgb, 1.0) * item.opacity;
}
