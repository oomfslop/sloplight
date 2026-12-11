struct Constants {
    // Normalized device coordinates: left, top, right, bottom
    rect: vec4f,
    // The part of the texture that has the picture
    uv_scale: vec2f,
    chroma_offset: vec2f,
    chroma_uv_max: vec2f,
    // Widens the sampled values to what the bit depth's full range is
    sample_scale: f32,
    // Where Y, U and V are, a byte each: plane * 4 + channel
    channels: u32,
    // A column for each of Y, U and V, with its offset in w
    csc: array<vec4f, 3>,
    flags: u32,
    // Of the mastering display, in nits
    source_peak: f32,
}

const FLAG_PQ_OUTPUT = 1u;
const FLAG_TONE_MAP = 2u;

// What SDR white is shown at (ITU-R BT.2408)
const SDR_WHITE_NITS = 203.0;

var<immediate> constants: Constants;
@group(0) @binding(0) var texture_sampler: sampler;
@group(0) @binding(1) var plane0: texture_2d<f32>;
@group(0) @binding(2) var plane1: texture_2d<f32>;
@group(0) @binding(3) var plane2: texture_2d<f32>;

struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}

@vertex
fn draw_quad(@builtin(vertex_index) index: u32) -> Vertex {
    let uv = vec2f(f32(index & 1u), f32(index >> 1u));
    return Vertex(vec4f(mix(constants.rect.xy, constants.rect.zw, uv), 0.0, 1.0), uv);
}

fn pq_to_linear(pq: vec3f) -> vec3f {
    let p = pow(max(pq, vec3f(0.0)), vec3f(1.0 / 78.84375));
    return 10000.0 * pow(max(p - 0.8359375, vec3f(0.0)) / (18.8515625 - 18.6875 * p), vec3f(1.0 / 0.1593017578125));
}

fn linear_to_pq(nits: vec3f) -> vec3f {
    let y = pow(max(nits, vec3f(0.0)) / 10000.0, vec3f(0.1593017578125));
    return pow((0.8359375 + 18.8515625 * y) / (1.0 + 18.6875 * y), vec3f(78.84375));
}

fn srgb_to_linear(c: vec3f) -> vec3f {
    return select(pow((c + 0.055) / 1.055, vec3f(2.4)), c / 12.92, c <= vec3f(0.04045));
}

fn linear_to_srgb(c: vec3f) -> vec3f {
    return select(1.055 * pow(c, vec3f(1.0 / 2.4)) - 0.055, c * 12.92, c <= vec3f(0.0031308));
}

// The roll-off of ITU-R BT.2390 from the source's peak to SDR white, on the brightest channel to keep the hue
fn tone_map(pq: vec3f) -> vec3f {
    let peaks = linear_to_pq(vec3f(max(constants.source_peak, SDR_WHITE_NITS + 1.0), SDR_WHITE_NITS, 0.0));
    let nits = pq_to_linear(pq);
    let brightest = max(max(nits.r, nits.g), max(nits.b, 1e-4));
    let target_peak = peaks.y / peaks.x;
    let knee = 1.5 * target_peak - 0.5;
    var level = min(linear_to_pq(vec3f(brightest)).x / peaks.x, 1.0);
    if level > knee {
        let t = (level - knee) / (1.0 - knee);
        let t2 = t * t;
        let t3 = t2 * t;
        level = (2.0 * t3 - 3.0 * t2 + 1.0) * knee + (t3 - 2.0 * t2 + t) * (1.0 - knee) + (3.0 * t2 - 2.0 * t3) * target_peak;
    }
    let mapped = nits * (pq_to_linear(vec3f(level * peaks.x)).x / brightest) / SDR_WHITE_NITS;
    let rec709 = mat3x3f(1.6605, -0.1246, -0.0182, -0.5876, 1.1329, -0.1006, -0.0728, -0.0083, 1.1187) * mapped;
    return linear_to_srgb(clamp(rec709, vec3f(0.0), vec3f(1.0)));
}

@fragment
fn draw_video(in: Vertex) -> @location(0) vec4f {
    let uv = in.uv * constants.uv_scale;
    let chroma_uv = min(uv + constants.chroma_offset, constants.chroma_uv_max);
    let samples = mat3x4f(
        textureSample(plane0, texture_sampler, uv),
        textureSample(plane1, texture_sampler, chroma_uv),
        textureSample(plane2, texture_sampler, chroma_uv),
    );
    var planes = samples;
    var rgb = vec3f(0.0);
    for (var i = 0u; i < 3u; i++) {
        let channel = (constants.channels >> (i * 8u)) & 0xffu;
        let value = planes[channel >> 2u][channel & 3u] * constants.sample_scale;
        rgb += (value - constants.csc[i].w) * constants.csc[i].xyz;
    }
    if (constants.flags & FLAG_TONE_MAP) != 0u {
        rgb = tone_map(rgb);
    }
    return vec4f(rgb, 1.0);
}

@fragment
fn draw_overlay(in: Vertex) -> @location(0) vec4f {
    let color = textureSample(plane0, texture_sampler, in.uv);
    if (constants.flags & FLAG_PQ_OUTPUT) == 0u {
        return color;
    }
    let rec2020 = mat3x3f(0.6274, 0.0691, 0.0164, 0.3293, 0.9195, 0.0880, 0.0433, 0.0114, 0.8956) * srgb_to_linear(color.rgb);
    return vec4f(linear_to_pq(rec2020 * SDR_WHITE_NITS), color.a);
}
