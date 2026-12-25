// Vulkan compute video ISP for braun: the middle of a raw 10-bit Bayer
// frame, scaled to the video's size and rendered as `preview.wgsl` renders
// the preview (lens shading, white balance, digital gain, highlight
// rolloff, matrix, tone), as NV12: BT.709 at limited range. The frame stays
// as the sensor lies; players turn it.

struct Params {
    // [width, height, stride, flags]
    // flags: bit 1 = is_mtk, bit 2 = has_shading
    dims0: vec4<u32>,
    // [cells_x, cells_y, 0, 0]
    dims1: vec4<u32>,
    // The part of the frame seen, in cells: [left, top, step_x, step_y],
    // where step is how far apart two pixels of the video lie.
    window: vec4<f32>,
    // Bayer cell offsets for [R, G1, G2, B]
    cell_dx: vec4<u32>,
    cell_dy: vec4<u32>,
    // [black, scale, clip, knee]
    levels: vec4<f32>,
    // [wb_r, wb_g, wb_b, digital]
    wb_dig: vec4<f32>,
    // 3x3 colour correction matrix (rows)
    ccm0: vec4<f32>,
    ccm1: vec4<f32>,
    ccm2: vec4<f32>,
    // 17x13 = 221 lens shading nodes [r, g, b, 0]
    shading: array<vec4<f32>, 221>,
}

@group(0) @binding(0) var<storage, read> raw_words: array<u32>;
@group(0) @binding(1) var<storage, read_write> out_nv12: array<u32>;
@group(0) @binding(3) var<storage, read> tone_lut: array<u32>;
@group(0) @binding(4) var<uniform> params: Params;

const SHADING_COLS: u32 = 17u;
const SHADING_ROWS: u32 = 13u;
const CLIP_RAMP: f32 = 120.0;
const NEUTRAL_FROM: f32 = 0.2;
const NEUTRAL_TO: f32 = 0.4;
const TONE_RANGE: f32 = 4.0;
const TONE_BIT_BASE: u32 = 0x39000000u;
const TONE_BIT_SHIFT: u32 = 16u;

fn read_byte(off: u32) -> u32 {
    return (raw_words[off >> 2u] >> ((off & 3u) * 8u)) & 0xffu;
}

fn read_sample_qcom(row_off: u32, x: u32) -> f32 {
    let group = row_off + (x >> 2u) * 5u;
    let sub = x & 3u;
    let hi = read_byte(group + sub);
    let lo = (read_byte(group + 4u) >> (sub * 2u)) & 3u;
    return f32((hi << 2u) | lo);
}

// The four samples of the cells around `at`, by how near they are, in
// eighths of a cell: top left, top right, bottom left, bottom right.
fn around(at: vec2<f32>) -> vec4<f32> {
    let last = vec2<f32>(params.dims1.xy) - 1.0;
    let eighths = vec2<u32>(clamp(at, vec2<f32>(0.0), last - 0.125) * 8.0 + 0.5);
    let part = eighths & vec2<u32>(7u);
    let left = (eighths.x >> 3u) * 2u;
    let across = vec2<u32>(8u - part.x, part.x);
    let stride = params.dims0.z;
    let row = (eighths.y >> 3u) * 2u * stride;
    if (params.dims0.w & 2u) != 0u {
        // Two samples a word, 10 bits in the top of 14: both are weighed at
        // once, as 64 times 1023 stays within its 16 bits.
        let word = (row >> 2u) + left / 2u;
        let next = stride >> 2u;
        let up = across * (8u - part.y);
        let down = across * part.y;
        let top = ten(word) * up.x + ten(word + 1u) * up.y
            + ten(word + 2u * next) * down.x + ten(word + 2u * next + 1u) * down.y;
        let bottom = ten(word + next) * up.x + ten(word + next + 1u) * up.y
            + ten(word + 3u * next) * down.x + ten(word + 3u * next + 1u) * down.y;
        return vec4<f32>(
            vec4<u32>(top & 0xffffu, top >> 16u, bottom & 0xffffu, bottom >> 16u),
        ) * 0.015625;
    }
    let near = vec2<f32>(across) * 0.125;
    let below = f32(part.y) * 0.125;
    return mix(
        cell_at(row, left) * near.x + cell_at(row, left + 2u) * near.y,
        cell_at(row + 2u * stride, left) * near.x + cell_at(row + 2u * stride, left + 2u) * near.y,
        below,
    );
}

fn ten(word: u32) -> u32 {
    return (raw_words[word] >> 4u) & 0x03ff03ffu;
}

fn cell_at(row0: u32, left: u32) -> vec4<f32> {
    let row1 = row0 + params.dims0.z;
    return vec4<f32>(
        read_sample_qcom(row0, left),
        read_sample_qcom(row0, left + 1u),
        read_sample_qcom(row1, left),
        read_sample_qcom(row1, left + 1u),
    );
}

fn shading_at(cell: vec2<f32>) -> vec3<f32> {
    let nodes = vec2<f32>(f32(SHADING_COLS - 1u), f32(SHADING_ROWS - 1u));
    let place = clamp((cell + 0.5) / vec2<f32>(params.dims1.xy), vec2<f32>(0.0), vec2<f32>(1.0)) * nodes;
    let lx = min(u32(place.x), SHADING_COLS - 2u);
    let ty = min(u32(place.y), SHADING_ROWS - 2u);
    let fx = place.x - f32(lx);
    let fy = place.y - f32(ty);
    let i00 = ty * SHADING_COLS + lx;
    let i01 = i00 + SHADING_COLS;
    let top = mix(params.shading[i00].xyz, params.shading[i00 + 1u].xyz, fx);
    let bot = mix(params.shading[i01].xyz, params.shading[i01 + 1u].xyz, fx);
    return mix(top, bot, fy);
}

fn lift_rgb(v: vec3<f32>, digital: f32) -> vec3<f32> {
    return v * digital / (vec3<f32>(1.0) + (digital - 1.0) * max(v, vec3<f32>(0.0)));
}

fn tone_lookup(v: f32) -> f32 {
    if !(v > 0.0) {
        return f32(tone_lut[0u]);
    }
    let bits = bitcast<u32>(min(v, TONE_RANGE));
    if bits <= TONE_BIT_BASE {
        return f32(tone_lut[0u]);
    }
    return f32(tone_lut[min((bits - TONE_BIT_BASE) >> TONE_BIT_SHIFT, 1920u)]);
}

// The colours of a cell's samples: red, both greens and blue.
fn colours(cell: vec4<f32>) -> vec4<f32> {
    // A cell has its greens on a diagonal, so red and blue say it all.
    let red_right = params.cell_dx.x != 0u;
    let red_below = params.cell_dy.x != 0u;
    let across = select(cell, cell.yxwz, red_right);
    return select(across, across.zwxy, red_below);
}

// Red, green and blue of the cells around `at`, 0 to 255 on the display.
fn pixel(at: vec2<f32>, shade: vec3<f32>) -> vec3<f32> {
    // Red first: then its row's green, its column's green and blue.
    let raw = colours(around(at));
    let r0 = raw.x;
    let g1 = raw.y;
    let g2 = raw.z;
    let b0 = raw.w;
    let brightest = max(max(r0, g1), max(g2, b0));

    let black = params.levels.x;
    let scale = params.levels.y;
    let knee = params.levels.w;
    let light = max(vec3<f32>(r0, (g1 + g2) * 0.5, b0) - black, vec3<f32>(0.0)) * scale * shade;
    var rgb = lift_rgb(light * params.wb_dig.xyz, params.wb_dig.w);

    if brightest > knee {
        let clipping = clamp((brightest - knee) / CLIP_RAMP, 0.0, 1.0);
        let cr = r0 >= knee;
        let cg = g1 >= knee || g2 >= knee;
        let cb = b0 >= knee;
        var held = 0.0;
        if !cr { held = max(held, rgb.x); }
        if !cg { held = max(held, rgb.y); }
        if !cb { held = max(held, rgb.z); }
        if cr { rgb.x = max(rgb.x, held); }
        if cg { rgb.y = max(rgb.y, held); }
        if cb { rgb.z = max(rgb.z, held); }
        let strongest = max(max(rgb.x, rgb.y), rgb.z);
        let weakest = min(min(rgb.x, rgb.y), rgb.z);
        let grey = clamp((weakest / max(strongest, 1e-6) - NEUTRAL_FROM) / (NEUTRAL_TO - NEUTRAL_FROM), 0.0, 1.0);
        let white = clipping * grey * grey * (3.0 - 2.0 * grey);
        rgb = rgb + (vec3<f32>(TONE_RANGE) - rgb) * white;
    }
    return vec3<f32>(
        tone_lookup(dot(params.ccm0.xyz, rgb)),
        tone_lookup(dot(params.ccm1.xyz, rgb)),
        tone_lookup(dot(params.ccm2.xyz, rgb)),
    );
}

fn luma(rgb: vec3<f32>) -> u32 {
    return u32(16.5 + dot(vec3<f32>(0.182586, 0.614231, 0.062007), rgb));
}

// One invocation is 4 x 2 pixels: a word of luma in each of two rows and a
// word of chroma, so no two write the same word.
@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let width = params.dims0.x;
    let height = params.dims0.y;
    let x = id.x * 4u;
    let y = id.y * 2u;
    if x >= width || y >= height {
        return;
    }
    // Lens shading hardly changes over so few pixels.
    let first = params.window.xy + (vec2<f32>(f32(x), f32(y)) + 0.5) * params.window.zw - 0.5;
    var shade = vec3<f32>(1.0);
    if (params.dims0.w & 4u) != 0u {
        shade = shading_at(first + vec2<f32>(1.5, 0.5) * params.window.zw);
    }
    var top = 0u;
    var bottom = 0u;
    var chroma = 0u;
    var sum = vec3<f32>(0.0);
    // Two pixels down, then the next column; after two columns their chroma.
    for (var column = 0u; column < 4u; column++) {
        let shift = column * 8u;
        let at = first + vec2<f32>(f32(column), 0.0) * params.window.zw;
        let above = pixel(at, shade);
        let below = pixel(at + vec2<f32>(0.0, params.window.w), shade);
        top |= luma(above) << shift;
        bottom |= luma(below) << shift;
        sum += above + below;
        if (column & 1u) != 0u {
            let cb = u32(128.5 + dot(vec3<f32>(-0.025161, -0.084643, 0.109804), sum));
            let cr = u32(128.5 + dot(vec3<f32>(0.109804, -0.0997355, -0.0100685), sum));
            chroma |= (cb | (cr << 8u)) << (shift - 8u);
            sum = vec3<f32>(0.0);
        }
    }
    let words = width / 4u;
    out_nv12[y * words + id.x] = top;
    out_nv12[(y + 1u) * words + id.x] = bottom;
    out_nv12[(height + id.y) * words + id.x] = chroma;
}
