//! The live part of the pipeline, on every frame: a small upright preview
//! straight from the raw samples, and the statistics auto exposure, white
//! balance and focus run on. Methods as in Phonewave's libcamera patches for
//! the main camera: exposure meters the mean at 18% grey and lets at most 4%
//! of the frame near clipping; white balance is the grey of the zones near
//! the illuminant locus, projected onto it, which also gives the colour
//! temperature the matrix is chosen by. Lens shading is undone first, by
//! the stock tuning's gain maps.

use crate::camera::{
    Camera, Colour, Pipeline, SHADING_COLUMNS, SHADING_NODES, SHADING_ROWS, place, turned,
};

/// Linear luminance auto exposure aims the mean at.
const TARGET_MEAN: f32 = 0.18;
/// At most this share of the frame may sit over `HIGHLIGHT`.
const HIGHLIGHT_SHARE: f32 = 0.04;
const HIGHLIGHT: f32 = 0.9;
/// A tapped spot is metered this much, the whole frame the rest: a face
/// before a window comes out bright, and one dark speck does not blind it.
const SPOT_SHARE: f32 = 0.85;
/// The spot's size in white balance zones, as large as what focus looks at:
/// zones this near count fully, and one zone further not at all.
const SPOT_RADIUS: f32 = 1.5;
/// Exposure changes by the square root of what the meter asks, at most
/// this factor a step, and not at all within the dead band.
const AE_STEP: f32 = 1.6;
const AE_DEAD_BAND: f32 = 1.08;
/// Mains lamps at 50 Hz flicker every so many microseconds: a longer exposure
/// is a multiple of it, or the picture has bands. A shorter one cannot help it.
const FLICKER: f32 = 10_000.0;
/// Up to so many times `FLICKER`, the analogue gain that is spent before the
/// time grows further: gain this low hardly shows, a moving hand does.
const GAIN_FIRST: [(f32, f32); 3] = [(1.0, 4.0), (2.0, 8.0), (3.0, f32::MAX)];
/// White balance zones.
pub const ZONES_X: usize = 16;
pub const ZONES_Y: usize = 12;
/// A zone is grey when its colour is this close to the locus.
const LOCUS_BAND: f32 = 0.06;
/// A zone this dark (0 to 1, after black) says nothing about colour.
const ZONE_FLOOR: f32 = 4.0 / 1023.0;
/// A light cooler than this is shown neutral, as the RedMagic shows a cool
/// monitor scene; a warmer one is moved this much of the way toward it,
/// and keeps some warmth (a first guess).
const SHOWN_CT: f32 = 5500.0;
const KEEP_WARM: f32 = 0.4;
/// White balance follows its estimate this much each frame, in log space.
const AWB_SPEED: f32 = 0.25;
/// So often, that is all but a hundredth of the way.
const DEVELOP_BALANCES: usize = 16;
/// Raw codes below clipping over which a cell goes to white.
pub const CLIP_RAMP: f32 = 120.0;
/// A clipping cell is a light source, and goes to white, as its colour
/// nears grey: its weakest channel over its strongest, from the first to
/// the second. A saturated colour that clips (a lit blue wall) keeps it.
const NEUTRAL_FROM: f32 = 0.2;
const NEUTRAL_TO: f32 = 0.4;
/// Lens shading is undone fully, as the RedMagic does in a dim room, until
/// the scene is too dark for the sensor and digital gain takes over; then
/// less, to `SHADING_DIM` of its strength (as a power of the gains) at the
/// most digital gain, so the corners do not show the noise the gains lift:
/// the stock tuning dims it in low light to 0.6 and then 0.2.
const SHADING_DIM: f32 = 0.4;
/// The preview is at most about this wide, in source cells.
pub const PREVIEW_CELLS: usize = 1024;
/// The most digital gain auto exposure adds once time and analogue gain
/// are spent: a dark scene is brightened as the RedMagic brightens it.
const MAX_DIGITAL: f32 = 8.0;

/// How a frame is exposed: microseconds times analogue gain on the sensor,
/// and digital gain after it.
#[derive(Clone, Copy, Debug)]
pub struct Exposure {
    pub lines: u32,
    pub gain: f32,
    pub digital: f32,
}

impl Exposure {
    /// Microseconds x analogue gain x digital gain.
    pub fn total(&self, camera: &Camera) -> f32 {
        self.on_sensor(camera) * self.digital
    }

    /// Microseconds x analogue gain: what the sensor collects.
    pub fn on_sensor(&self, camera: &Camera) -> f32 {
        self.lines as f32 * camera.line_us * self.gain
    }

    /// Whether this is about all `camera` can do: then the scene may be
    /// darker than it says.
    pub fn spent(&self, camera: &Camera) -> bool {
        self.total(camera) >= 0.9 * Self::of(f32::MAX, camera).total(camera)
    }

    /// The time that suits `total` microseconds x gain (`time_for`), then
    /// analogue gain, then digital gain.
    pub fn of(total: f32, camera: &Camera) -> Self {
        let step = camera.line_step;
        let lines = Self::time_for(total, camera) / camera.line_us;
        // A line less is made up by gain; a multiple of the flicker is kept
        // as closely as lines allow.
        let lines = if total > FLICKER {
            (lines / step as f32).round() as u32 * step
        } else {
            lines as u32 / step * step
        }
        .clamp(camera.min_lines, camera.max_lines);
        let gain = (total / (lines as f32 * camera.line_us)).clamp(1.0, camera.max_gain);
        // The gain the sensor will really apply.
        let gain = camera.applied_gain(gain);
        let digital = (total / (lines as f32 * camera.line_us * gain)).clamp(1.0, MAX_DIGITAL);
        Self {
            lines,
            gain,
            digital,
        }
    }

    /// Microseconds to expose for `total` microseconds x gain: as short as
    /// little gain allows, in multiples of `FLICKER`, and the longest there
    /// is once those and all gain are spent, for what light there is.
    fn time_for(total: f32, camera: &Camera) -> f32 {
        let longest = camera.max_lines as f32 * camera.line_us;
        if total <= FLICKER {
            return total.min(longest);
        }
        let most = if camera.gain.is_some() {
            camera.max_gain
        } else {
            1.0
        };
        let mut time = longest.min(FLICKER);
        for (index, (times, gain)) in GAIN_FIRST.into_iter().enumerate() {
            let multiple = times * FLICKER;
            if multiple > longest || multiple > total {
                break;
            }
            time = multiple;
            // The last multiple takes all the gain.
            let gain = match GAIN_FIRST.get(index + 1) {
                Some((times, _)) if times * FLICKER <= longest => gain.min(most),
                _ => most,
            };
            if total <= time * gain {
                return time;
            }
        }
        if longest <= total { longest } else { time }
    }
}

/// Digital gain `digital` on scene light `light` (1 at clipping): shadows
/// and mid tones rise by it, and the light the sensor clipped stays where
/// it was, so lights keep their colour.
pub fn lift(light: f32, digital: f32) -> f32 {
    light * digital / (1.0 + (digital - 1.0) * light.max(0.0))
}

/// White balance and colour: gains on raw R and B (G is 1) and the matrix
/// after them, for a light of `light` kelvin shown as `ct` kelvin.
#[derive(Clone, Copy, Debug)]
pub struct Rendering {
    pub wb: [f32; 3],
    pub ccm: [f32; 9],
    /// The light white balance measured.
    pub light: f32,
    /// The light the gains and matrix are for: `light`, or for a warm
    /// light, `light` moved toward `SHOWN_CT`, so it stays a little warm.
    pub ct: f32,
    /// Lens shading gains for `light` at the exposure's digital gain, red,
    /// green and blue, on the grid of `Shading`.
    pub shading: [[f32; 3]; SHADING_NODES],
}

impl Rendering {
    pub fn neutral(colour: &Colour) -> Self {
        let ct = SHOWN_CT;
        Self {
            wb: [2.0, 1.0, 1.6],
            ccm: look(ccm_at(colour, ct)),
            light: ct,
            ct,
            shading: shading_at(colour, ct, 1.0),
        }
    }
}

/// The lens shading gains of `colour` under a light of `light` kelvin at
/// digital gain `digital`: the tuned maps interpolated in mired, dimmed as
/// digital gain rises.
fn shading_at(colour: &Colour, light: f32, digital: f32) -> [[f32; 3]; SHADING_NODES] {
    let maps = &colour.shading;
    if maps.is_empty() {
        return [[1.0; 3]; SHADING_NODES];
    }
    let upper = maps
        .iter()
        .position(|map| map.ct >= light)
        .unwrap_or(maps.len() - 1)
        .max(1)
        .min(maps.len() - 1);
    let lower = upper.saturating_sub(1);
    let (a, b) = (&maps[lower], &maps[upper]);
    let t = if lower == upper {
        0.0
    } else {
        ((1e6 / light - 1e6 / a.ct) / (1e6 / b.ct - 1e6 / a.ct)).clamp(0.0, 1.0)
    };
    let dim = (digital.ln() / MAX_DIGITAL.ln()).clamp(0.0, 1.0);
    let strength = 1.0 - (1.0 - SHADING_DIM) * dim;
    std::array::from_fn(|node| {
        std::array::from_fn(|channel| {
            let gain =
                a.gains[channel][node] + (b.gains[channel][node] - a.gains[channel][node]) * t;
            gain.powf(strength)
        })
    })
}

/// Lens shading gains at any cell of a frame `cells_x` cells wide, by
/// bilinear interpolation of the grid: one row at a time.
pub struct Shader {
    /// Per cell across: the grid column on its left, and how far past it.
    columns: Vec<(usize, f32)>,
    row: [[f32; 3]; SHADING_COLUMNS],
}

impl Shader {
    pub fn new(cells_x: usize) -> Self {
        let columns = (0..cells_x)
            .map(|x| {
                let u = (x as f32 + 0.5) / cells_x as f32 * (SHADING_COLUMNS - 1) as f32;
                let left = (u as usize).min(SHADING_COLUMNS - 2);
                (left, u - left as f32)
            })
            .collect();
        Self {
            columns,
            row: [[1.0; 3]; SHADING_COLUMNS],
        }
    }

    /// Moves to cell row `y` of `cells_y`.
    pub fn row(&mut self, grid: &[[f32; 3]; SHADING_NODES], y: usize, cells_y: usize) {
        let v = (y as f32 + 0.5) / cells_y as f32 * (SHADING_ROWS - 1) as f32;
        let top = (v as usize).min(SHADING_ROWS - 2);
        let t = v - top as f32;
        for column in 0..SHADING_COLUMNS {
            let (a, b) = (
                grid[top * SHADING_COLUMNS + column],
                grid[(top + 1) * SHADING_COLUMNS + column],
            );
            self.row[column] =
                std::array::from_fn(|channel| a[channel] + (b[channel] - a[channel]) * t);
        }
    }

    /// The gains at cell `x` of the current row.
    pub fn at(&self, x: usize) -> [f32; 3] {
        let (left, t) = self.columns[x];
        let (a, b) = (self.row[left], self.row[left + 1]);
        std::array::from_fn(|channel| a[channel] + (b[channel] - a[channel]) * t)
    }
}

/// What one frame says about the scene.
pub struct Stats {
    /// Mean linear luminance, white balanced, after digital gain, 0 to 1.
    pub mean: f32,
    /// Each cell's brightest channel, 0 to 1 in 256 steps.
    histogram: [u32; 256],
    cells: u32,
    /// Colour sums per zone over unclipped cells, and the cells.
    zones: Vec<[f64; 3]>,
    counts: Vec<u32>,
}

/// An upright preview, BGRA.
pub struct Preview {
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
}

/// Scene light to display, by a curve learned from the RedMagic 11 Pro+
/// on a normally exposed scene (a video on a monitor, 2026-10-22): each
/// channel goes through it, as a camera's gamma does, so a saturated
/// colour stays saturated and a bright one turns toward white as its
/// strongest channel tops out. A filmic S: the shadows go deep, the mid
/// tones keep their contrast and the highlights roll off; light past the
/// sensor's clipping (from a photo's short exposures, or a light source)
/// reaches white. Then sRGB encoding.
pub struct Tone {
    /// sRGB code by IEEE-754 float bits above `TONE_BIT_BASE` (128 steps per
    /// octave from 2^-13 to `TONE_RANGE`, 0 below 2^-13).
    lut: Vec<u8>,
}

/// The curve through (scene light, display light): scene light 1 is the
/// sensor's clipping at the preview's exposure. Monotone cubic in log-log
/// between the points, a straight gain below the first.
const TONE_POINTS: [(f32, f32); 14] = [
    (0.003, 0.0008),
    (0.01, 0.0014),
    (0.02, 0.003),
    (0.04, 0.0095),
    (0.07, 0.029),
    (0.1, 0.057),
    (0.15, 0.10),
    (0.22, 0.16),
    (0.35, 0.25),
    (0.55, 0.38),
    (0.8, 0.58),
    (1.1, 0.75),
    (1.6, 0.88),
    (TONE_RANGE, 1.0),
];
/// Scene light shown as white.
pub const TONE_RANGE: f32 = 4.0;
/// 2^-13 in IEEE-754 f32 bits: below this, `srgb(tone_curve(v)) * 255 < 0.02`.
const TONE_BIT_BASE: u32 = 0x3900_0000;
const TONE_BIT_SHIFT: u32 = 16;
const TONE_LUT_LEN: usize = ((0x4080_0000u32 - TONE_BIT_BASE) >> TONE_BIT_SHIFT) as usize + 1;

impl Default for Tone {
    fn default() -> Self {
        Self::new()
    }
}

impl Tone {
    pub fn new() -> Self {
        let mut lut = Vec::with_capacity(TONE_LUT_LEN);
        lut.push(0);
        for index in 1..TONE_LUT_LEN {
            let bits = TONE_BIT_BASE + ((index as u32) << TONE_BIT_SHIFT);
            let light = f32::from_bits(bits).min(TONE_RANGE);
            lut.push((srgb(tone_curve(light)) * 255.0 + 0.5) as u8);
        }
        Self { lut }
    }

    /// The display colour of scene-linear `rgb`, sRGB encoded.
    #[inline]
    pub fn display(&self, rgb: [f32; 3]) -> [u8; 3] {
        let last = self.lut.len() - 1;
        rgb.map(|value| {
            if value.is_nan() || value <= 0.0 {
                return 0;
            }
            let clamped = value.min(TONE_RANGE);
            let bits = clamped.to_bits();
            let index = (bits.saturating_sub(TONE_BIT_BASE) >> TONE_BIT_SHIFT) as usize;
            self.lut[index.min(last)]
        })
    }

    /// Raw sRGB tone LUT entries for GPU upload.
    pub fn lut(&self) -> &[u8] {
        &self.lut
    }
}

/// `TONE_POINTS` as a monotone cubic (Fritsch-Carlson) in log-log.
fn tone_curve(light: f32) -> f32 {
    let (first_light, first_shown) = TONE_POINTS[0];
    if light <= first_light {
        return light * first_shown / first_light;
    }
    let points = TONE_POINTS.map(|(light, shown)| (light.ln(), shown.ln()));
    let slopes: Vec<f32> = points
        .windows(2)
        .map(|pair| (pair[1].1 - pair[0].1) / (pair[1].0 - pair[0].0))
        .collect();
    let mut tangents = vec![0f32; points.len()];
    tangents[0] = slopes[0];
    tangents[points.len() - 1] = slopes[slopes.len() - 1];
    for index in 1..points.len() - 1 {
        let (before, after) = (slopes[index - 1], slopes[index]);
        tangents[index] = if before * after <= 0.0 {
            0.0
        } else {
            2.0 / (1.0 / before + 1.0 / after)
        };
    }
    let x = light.ln().min(points[points.len() - 1].0);
    let index = points
        .windows(2)
        .position(|pair| x <= pair[1].0)
        .unwrap_or(points.len() - 2);
    let ((x0, y0), (x1, y1)) = (points[index], points[index + 1]);
    let h = x1 - x0;
    let t = (x - x0) / h;
    let (t2, t3) = (t * t, t * t * t);
    let y = (2.0 * t3 - 3.0 * t2 + 1.0) * y0
        + (t3 - 2.0 * t2 + t) * h * tangents[index]
        + (-2.0 * t3 + 3.0 * t2) * y1
        + (t3 - t2) * h * tangents[index + 1];
    y.exp()
}

/// The colour look, learned with the curve: hue turned 4 degrees toward
/// blue about the grey axis, after the sensor's matrix, saturation as it
/// is. Linear, so it folds into the matrix.
const LOOK_SATURATION: f32 = 1.0;
const LOOK_HUE_DEGREES: f32 = -4.0;

pub fn look(ccm: [f32; 9]) -> [f32; 9] {
    let luma = [0.2126f32, 0.7152, 0.0722];
    let (sin, cos) = LOOK_HUE_DEGREES.to_radians().sin_cos();
    let k = 1.0 / 3f32.sqrt();
    // Rodrigues: rotation about (1, 1, 1).
    let rotation = [
        cos + k * k * (1.0 - cos),
        k * k * (1.0 - cos) - k * sin,
        k * k * (1.0 - cos) + k * sin,
        k * k * (1.0 - cos) + k * sin,
        cos + k * k * (1.0 - cos),
        k * k * (1.0 - cos) - k * sin,
        k * k * (1.0 - cos) - k * sin,
        k * k * (1.0 - cos) + k * sin,
        cos + k * k * (1.0 - cos),
    ];
    // look = grey + saturation x rotation x (colour - grey), grey = luma . colour.
    let mut matrix = [0f32; 9];
    for row in 0..3 {
        for column in 0..3 {
            let chroma: f32 = (0..3)
                .map(|inner| {
                    rotation[row * 3 + inner]
                        * (if inner == column { 1.0 } else { 0.0 } - luma[column])
                })
                .sum();
            matrix[row * 3 + column] = luma[column] + LOOK_SATURATION * chroma;
        }
    }
    let mut out = [0f32; 9];
    for row in 0..3 {
        for column in 0..3 {
            out[row * 3 + column] = (0..3)
                .map(|inner| matrix[row * 3 + inner] * ccm[inner * 3 + column])
                .sum();
        }
    }
    out
}

pub fn srgb(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// Renders frame `data` (`stride` bytes a row) of `camera` to an
/// upright preview with `rendering` and `digital` gain, and gathers its
/// statistics. `zoom` crops the middle of the frame: the preview and the
/// statistics see only what the photo will.
#[allow(clippy::too_many_arguments)]
pub fn preview(
    data: &[u8],
    stride: usize,
    camera: &Camera,
    rendering: &Rendering,
    digital: f32,
    zoom: f32,
    tone: &Tone,
) -> (Preview, Stats) {
    let cells_x = camera.width as usize / 2;
    let cells_y = camera.height as usize / 2;
    let (seen_x, seen_y) = cropped(cells_x, cells_y, zoom);
    let (first_x, first_y) = ((cells_x - seen_x) / 2, (cells_y - seen_y) / 2);
    let step = seen_x.div_ceil(PREVIEW_CELLS).max(1);
    let width = seen_x / step;
    let height = seen_y / step;
    let (out_width, out_height) = turned(width, height, camera.rotation);
    let cell = camera.bayer.cell();
    let black = camera.black;
    let scale = 1.0 / (1023.0 - black);
    let hist_scale = scale * 255.0;
    let clip = camera.clip;
    let knee = clip - CLIP_RAMP;
    let inv_clip_ramp = 1.0 / CLIP_RAMP;
    let [wr, wg, wb] = rendering.wb;
    let m = rendering.ccm;
    let has_shading = !camera.colour.shading.is_empty();
    let is_mtk = matches!(camera.pipeline, Pipeline::MtkSeninf { .. });
    let zone_of_x: Vec<usize> = (0..width).map(|x| x * ZONES_X / width).collect();

    // When lens shading is flat (untuned), precompute black subtraction,
    // scaling, white balance, and digital-gain lift for every 10-bit code so
    // the inner pixel loop does zero float divisions.
    let mut lut_r = [0f32; 1024];
    let mut lut_g = [0f32; 2047];
    let mut lut_b = [0f32; 1024];
    let mut hist_bin = [0u8; 1024];
    for code in 0..1024usize {
        let norm = ((code as f32 - black).max(0.0)) * scale;
        lut_r[code] = lift(norm * wr, digital);
        lut_b[code] = lift(norm * wb, digital);
        hist_bin[code] = ((code as f32 - black).max(0.0) * hist_scale).min(255.0) as u8;
    }
    for (sum, slot) in lut_g.iter_mut().enumerate() {
        let norm = ((sum as f32 * 0.5 - black).max(0.0)) * scale;
        *slot = lift(norm * wg, digital);
    }

    // Dynamic work-stealing over output-row strips so big.LITTLE CPUs never
    // stall waiting on a slow core holding a large static slice.
    let workers = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .clamp(1, 4)
        .min(out_height.max(1));
    let strip_rows = (out_height / 12).clamp(32, 96);
    let mut bgra = vec![255u8; out_width * out_height * 4];
    let queue = std::sync::Mutex::new(bgra.chunks_mut(strip_rows * out_width * 4).enumerate());
    let black_u16 = black.round().clamp(0.0, 1023.0) as u16;
    let partials: Vec<_> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let queue = &queue;
            let zone_of_x = &zone_of_x;
            let lut_r = &lut_r;
            let lut_g = &lut_g;
            let lut_b = &lut_b;
            let hist_bin = &hist_bin;
            handles.push(scope.spawn(move || {
                const TILE: usize = 8;
                let mut zones = vec![[0f64; 3]; ZONES_X * ZONES_Y];
                let mut counts = vec![0u32; ZONES_X * ZONES_Y];
                let mut histogram = [0u32; 256];
                let mut luminance = 0f64;
                let mut shader = has_shading.then(|| Shader::new(cells_x));
                let rotated_90_270 = camera.rotation % 180 == 90;
                let mut tile: Vec<[u8; 4]> = Vec::new();
                let clip_u16 = clip as u16;
                let knee_u16 = knee as u16;

                loop {
                    let Some((strip, out_chunk)) = queue.lock().unwrap().next() else {
                        break;
                    };
                    let oy_start = strip * strip_rows;
                    let oy_end = (oy_start + strip_rows).min(out_height);
                    let (x_start, x_end, y_start, y_end) = match camera.rotation {
                        90 => (oy_start, oy_end, 0, height),
                        180 => (0, width, height - oy_end, height - oy_start),
                        270 => (width - oy_end, width - oy_start, 0, height),
                        _ => (0, width, oy_start, oy_end),
                    };
                    let band_w = x_end - x_start;
                    if rotated_90_270 {
                        tile.resize(TILE * band_w, [0; 4]);
                    }
                    let mut y0 = y_start;
                    while y0 < y_end {
                        let y1 = (y0 + TILE).min(y_end);
                        let tile_h = y1 - y0;
                        for y in y0..y1 {
                            let cell_y = first_y + y * step;
                            if let Some(shader) = &mut shader {
                                shader.row(&rendering.shading, cell_y, cells_y);
                            }
                            let top = cell_y * 2;
                            let rows = [
                                &data[top * stride..][..stride],
                                &data[(top + 1) * stride..][..stride],
                            ];
                            let zone_row = y * ZONES_Y / height * ZONES_X;
                            let mut row_zones = [[0f32; 3]; ZONES_X];
                            let mut row_zones_u32 = [[0u32; 3]; ZONES_X];
                            let mut row_counts = [0u32; ZONES_X];
                            let tile_row = if rotated_90_270 {
                                &mut tile[(y - y0) * band_w..][..band_w]
                            } else {
                                &mut [][..]
                            };
                            for x in x_start..x_end {
                                let cell_x = first_x + x * step;
                                let left = cell_x * 2;
                                let raw: [u16; 4] = if is_mtk {
                                    let s = |(dx, dy): (usize, usize)| {
                                        let off = (left + dx) * 2;
                                        let row = rows[dy];
                                        (u16::from_le_bytes([row[off], row[off + 1]]) >> 4)
                                            .min(1023)
                                    };
                                    [s(cell[0]), s(cell[1]), s(cell[2]), s(cell[3])]
                                } else {
                                    let s = |(dx, dy): (usize, usize)| {
                                        let px = left + dx;
                                        let row = rows[dy];
                                        let group = (px >> 2) * 5;
                                        let sub = px & 3;
                                        let low = (row[group + 4] >> (sub * 2)) & 3;
                                        ((row[group + sub] as u16) << 2) | low as u16
                                    };
                                    [s(cell[0]), s(cell[1]), s(cell[2]), s(cell[3])]
                                };
                                let brightest = raw[0].max(raw[1]).max(raw[2]).max(raw[3]);
                                let mut rgb = if let Some(shader) = &shader {
                                    let [sr, sg, sb] = shader.at(cell_x);
                                    let r = (raw[0] as f32 - black).max(0.0) * scale * sr;
                                    let g = (((raw[1] + raw[2]) as f32) * 0.5 - black).max(0.0)
                                        * scale
                                        * sg;
                                    let b = (raw[3] as f32 - black).max(0.0) * scale * sb;
                                    if brightest < clip_u16 {
                                        let zone = zone_of_x[x];
                                        row_zones[zone][0] += r;
                                        row_zones[zone][1] += g;
                                        row_zones[zone][2] += b;
                                        row_counts[zone] += 1;
                                    }
                                    [
                                        lift(r * wr, digital),
                                        lift(g * wg, digital),
                                        lift(b * wb, digital),
                                    ]
                                } else {
                                    let g_sum = raw[1] + raw[2];
                                    if brightest < clip_u16 {
                                        let zone = zone_of_x[x];
                                        row_zones_u32[zone][0] +=
                                            raw[0].saturating_sub(black_u16) as u32;
                                        row_zones_u32[zone][1] +=
                                            g_sum.saturating_sub(black_u16 * 2) as u32;
                                        row_zones_u32[zone][2] +=
                                            raw[3].saturating_sub(black_u16) as u32;
                                        row_counts[zone] += 1;
                                    }
                                    [
                                        lut_r[raw[0] as usize],
                                        lut_g[g_sum as usize],
                                        lut_b[raw[3] as usize],
                                    ]
                                };
                                luminance +=
                                    (0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]) as f64;
                                if brightest > knee_u16 {
                                    let clipping =
                                        ((brightest as f32 - knee) * inv_clip_ramp).min(1.0);
                                    let clipped = [
                                        raw[0] >= knee_u16,
                                        raw[1] >= knee_u16 || raw[2] >= knee_u16,
                                        raw[3] >= knee_u16,
                                    ];
                                    rgb = clipped_light(rgb, clipped, clipping);
                                }
                                let [r, g, b] = rgb;
                                histogram[hist_bin[brightest as usize] as usize] += 1;
                                let [red, green, blue] = tone.display([
                                    m[0] * r + m[1] * g + m[2] * b,
                                    m[3] * r + m[4] * g + m[5] * b,
                                    m[6] * r + m[7] * g + m[8] * b,
                                ]);
                                if rotated_90_270 {
                                    tile_row[x - x_start] = [blue, green, red, 255];
                                } else {
                                    let (ox, oy) =
                                        place(x, y, width, height, camera.rotation, camera.mirror);
                                    let at = ((oy - oy_start) * out_width + ox) * 4;
                                    out_chunk[at] = blue;
                                    out_chunk[at + 1] = green;
                                    out_chunk[at + 2] = red;
                                }
                            }
                            if has_shading {
                                for zone in 0..ZONES_X {
                                    for channel in 0..3 {
                                        zones[zone_row + zone][channel] +=
                                            row_zones[zone][channel] as f64;
                                    }
                                    counts[zone_row + zone] += row_counts[zone];
                                }
                            } else {
                                let s = scale as f64;
                                for zone in 0..ZONES_X {
                                    if row_counts[zone] != 0 {
                                        zones[zone_row + zone][0] +=
                                            row_zones_u32[zone][0] as f64 * s;
                                        zones[zone_row + zone][1] +=
                                            row_zones_u32[zone][1] as f64 * (0.5 * s);
                                        zones[zone_row + zone][2] +=
                                            row_zones_u32[zone][2] as f64 * s;
                                        counts[zone_row + zone] += row_counts[zone];
                                    }
                                }
                            }
                        }
                        if rotated_90_270 {
                            let reverse_ox = (camera.rotation == 90) ^ camera.mirror;
                            for lx in 0..band_w {
                                let x = x_start + lx;
                                let oy = if camera.rotation == 90 {
                                    x
                                } else {
                                    width - 1 - x
                                };
                                let row_base = (oy - oy_start) * out_width * 4;
                                if reverse_ox {
                                    let ox_start = height - y1;
                                    let dst_base = row_base + ox_start * 4;
                                    for ty in 0..tile_h {
                                        let px = tile[(tile_h - 1 - ty) * band_w + lx];
                                        out_chunk[dst_base + ty * 4..dst_base + ty * 4 + 4]
                                            .copy_from_slice(&px);
                                    }
                                } else {
                                    let dst_base = row_base + y0 * 4;
                                    for ty in 0..tile_h {
                                        let px = tile[ty * band_w + lx];
                                        out_chunk[dst_base + ty * 4..dst_base + ty * 4 + 4]
                                            .copy_from_slice(&px);
                                    }
                                }
                            }
                        }
                        y0 = y1;
                    }
                }
                (zones, counts, histogram, luminance)
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("preview worker panicked"))
            .collect()
    });

    let mut zones = vec![[0f64; 3]; ZONES_X * ZONES_Y];
    let mut counts = vec![0u32; ZONES_X * ZONES_Y];
    let mut histogram = [0u32; 256];
    let mut luminance = 0f64;
    for (p_zones, p_counts, p_hist, p_luma) in partials {
        for (dst, src) in zones.iter_mut().zip(p_zones) {
            for channel in 0..3 {
                dst[channel] += src[channel];
            }
        }
        for (dst, src) in counts.iter_mut().zip(p_counts) {
            *dst += src;
        }
        for (dst, src) in histogram.iter_mut().zip(p_hist) {
            *dst += src;
        }
        luminance += p_luma;
    }

    let cells = (width * height) as u32;
    let stats = stats_from_raw(&histogram, zones, counts, luminance, cells);
    (
        Preview {
            width: out_width,
            height: out_height,
            bgra,
        },
        stats,
    )
}

/// Builds `Stats` from gathered highlight histogram, zone colour sums/counts,
/// and total linear luminance over `cells` sampled Bayer cells.
pub fn stats_from_raw(
    histogram: &[u32; 256],
    zones: Vec<[f64; 3]>,
    counts: Vec<u32>,
    luminance: f64,
    cells: u32,
) -> Stats {
    Stats {
        mean: (luminance / cells.max(1) as f64) as f32,
        histogram: *histogram,
        cells,
        zones,
        counts,
    }
}

impl Stats {
    /// What the brightest channel of all but `share` of the cells stays
    /// under, 0 to 1.
    fn high(&self, share: f32) -> f32 {
        let mut seen = 0;
        for (bin, count) in self.histogram.iter().enumerate() {
            seen += count;
            if seen as f32 >= self.cells as f32 * (1.0 - share) {
                return (bin as f32 + 1.0) / 256.0;
            }
        }
        1.0
    }

    /// Mean linear luminance around (`u`, `v`), 0 to 1 across and down the
    /// frame as the sensor lies, rendered with the white balance `wb` and
    /// `digital` gain. Zones hold no clipped cells: those missing count as
    /// light.
    fn around(&self, (u, v): (f32, f32), wb: [f32; 3], digital: f32) -> f32 {
        let whole = self.cells as f32 / (ZONES_X * ZONES_Y) as f32;
        let (mut sum, mut weights) = (0.0, 0.0);
        for (index, (zone, &count)) in self.zones.iter().zip(&self.counts).enumerate() {
            let across = (index % ZONES_X) as f32 + 0.5 - u * ZONES_X as f32;
            let down = (index / ZONES_X) as f32 + 0.5 - v * ZONES_Y as f32;
            let weight = (SPOT_RADIUS + 1.0 - across.hypot(down)).clamp(0.0, 1.0);
            if weight == 0.0 {
                continue;
            }
            let held = (count as f32 / whole.max(1.0)).min(1.0);
            let light = if count == 0 {
                0.0
            } else {
                let [r, g, b] = [0, 1, 2].map(|c| (zone[c] / count as f64) as f32 * wb[c]);
                lift(0.2126 * r + 0.7152 * g + 0.0722 * b, digital)
            };
            sum += weight * (light * held + 1.0 - held);
            weights += weight;
        }
        if weights > 0.0 {
            sum / weights
        } else {
            self.mean
        }
    }
}

/// What the user wants of auto exposure.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Metering {
    /// The point of the preview to meter around, 0 to 1 across and down;
    /// the whole frame without one.
    pub spot: Option<(f32, f32)>,
    /// Stops brighter than metered, or darker.
    pub stops: f32,
}

/// Where point (`x`, `y`) of the upright preview is on the frame as the
/// sensor lies, both 0 to 1 across and down: `camera::place` backwards.
fn lying((x, y): (f32, f32), camera: &Camera) -> (f32, f32) {
    let x = if camera.mirror { 1.0 - x } else { x };
    match camera.rotation {
        90 => (y, 1.0 - x),
        180 => (1.0 - x, 1.0 - y),
        270 => (1.0 - y, x),
        _ => (x, y),
    }
}

/// The most bytes a preview of `camera` takes, at any zoom: it is at most
/// `PREVIEW_CELLS` wide, in the frame's aspect.
pub fn largest_preview(camera: &Camera) -> usize {
    let cells_x = camera.width as usize / 2;
    let cells_y = camera.height as usize / 2;
    let width = cells_x.min(PREVIEW_CELLS);
    let height = width * cells_y / cells_x.max(1) + 2;
    width * height * 4
}

/// The middle `1 / zoom` of `width` x `height`, in whole units.
pub fn cropped(width: usize, height: usize, zoom: f32) -> (usize, usize) {
    let zoom = zoom.max(1.0);
    (
        (width as f32 / zoom) as usize,
        (height as f32 / zoom) as usize,
    )
}

/// A cell some of whose channels (`clipped`) are near clipping, `clipping`
/// of the way: such a channel saw at least as much light as the channels
/// that held, and the light past it is shown. A near grey cell is a light
/// source and goes toward white; a saturated colour keeps its colour.
fn clipped_light(mut rgb: [f32; 3], clipped: [bool; 3], clipping: f32) -> [f32; 3] {
    let held = (0..3)
        .filter(|&channel| !clipped[channel])
        .fold(0f32, |a, channel| a.max(rgb[channel]));
    for channel in 0..3 {
        if clipped[channel] {
            rgb[channel] = rgb[channel].max(held);
        }
    }
    let strongest = rgb[0].max(rgb[1]).max(rgb[2]);
    let weakest = rgb[0].min(rgb[1]).min(rgb[2]);
    let grey = ((weakest / strongest.max(1e-6) - NEUTRAL_FROM) / (NEUTRAL_TO - NEUTRAL_FROM))
        .clamp(0.0, 1.0);
    let white = clipping * grey * grey * (3.0 - 2.0 * grey);
    rgb.map(|value| value + (TONE_RANGE - value) * white)
}

/// The exposure the meter asks for after `stats` were taken at `current`
/// and rendered with the white balance `wb`.
pub fn meter(
    stats: &Stats,
    current: Exposure,
    camera: &Camera,
    wb: [f32; 3],
    metering: &Metering,
) -> Option<Exposure> {
    let wanted = wanted(stats, current.digital, camera, wb, metering);
    if wanted < AE_DEAD_BAND && wanted > 1.0 / AE_DEAD_BAND {
        return None;
    }
    let factor = wanted.sqrt().clamp(1.0 / AE_STEP, AE_STEP);
    let next = Exposure::of(current.total(camera) * factor, camera);
    let changed = next.lines != current.lines
        || (next.gain - current.gain).abs() > 0.01
        || (next.digital - current.digital).abs() > 0.01;
    changed.then_some(next)
}

/// How many times brighter `stats`, taken with `digital` gain, should be.
fn wanted(stats: &Stats, digital: f32, camera: &Camera, wb: [f32; 3], metering: &Metering) -> f32 {
    let brighter = metering.stops.exp2();
    match metering.spot {
        // What was tapped is to be seen, whatever clips beside it.
        Some(spot) => {
            let spot = stats.around(lying(spot, camera), wb, digital);
            let mean = spot * SPOT_SHARE + stats.mean * (1.0 - SPOT_SHARE);
            TARGET_MEAN * brighter / mean.max(1e-4)
        }
        // Brighter lets more of the frame clip, not the same share clip
        // further: past clipping there is nothing to measure.
        None => {
            let share = HIGHLIGHT_SHARE * brighter.max(1.0).powi(2);
            let by_mean = TARGET_MEAN * brighter / stats.mean.max(1e-4);
            let by_highlights = HIGHLIGHT * brighter.min(1.0) / stats.high(share).max(1e-4);
            by_mean.min(by_highlights)
        }
    }
}

/// How to show a photo whose light no preview has seen, from raw frame `data`
/// of it, exposed for `exposure` microseconds x gain: the exposure to show it
/// at, the digital gain, and the white balance, from that of the preview
/// before it.
pub fn develop_as(
    data: &[u8],
    stride: usize,
    camera: &Camera,
    before: &Rendering,
    exposure: f32,
    zoom: f32,
    metering: &Metering,
) -> (f32, f32, Rendering) {
    let mut rendering = *before;
    let (_, stats) = preview(data, stride, camera, before, 1.0, zoom, &Tone::new());
    let wanted = wanted(&stats, 1.0, camera, before.wb, metering);
    let digital = wanted.clamp(1.0, MAX_DIGITAL);
    // All the way at once.
    for _ in 0..DEVELOP_BALANCES {
        balance(&stats, &mut rendering, &camera.colour, digital);
    }
    (exposure * wanted.min(1.0), digital, rendering)
}

/// Moves `rendering` toward the white balance `stats` show.
/// Also sets the lens shading for that light at digital gain `digital`.
pub fn balance(stats: &Stats, rendering: &mut Rendering, colour: &Colour, digital: f32) {
    rendering.shading = shading_at(colour, rendering.light, digital);
    let mut sum = [0f64; 3];
    for (zone, &count) in stats.zones.iter().zip(&stats.counts) {
        if count == 0 {
            continue;
        }
        let g = zone[1] / count as f64;
        if (g as f32) < ZONE_FLOOR {
            continue;
        }
        let (mut rg, mut bg) = ((zone[0] / zone[1]) as f32, (zone[2] / zone[1]) as f32);
        if colour.locus.is_empty() || project(colour, &mut rg, &mut bg).1 <= LOCUS_BAND {
            for channel in 0..3 {
                sum[channel] += zone[channel];
            }
        }
    }
    if sum[1] <= 0.0 {
        // No grey zone: the whole frame's grey world.
        for zone in &stats.zones {
            for channel in 0..3 {
                sum[channel] += zone[channel];
            }
        }
        if sum[1] <= 0.0 {
            return;
        }
    }
    let (mut rg, mut bg) = ((sum[0] / sum[1]) as f32, (sum[2] / sum[1]) as f32);
    if !rg.is_finite() || !bg.is_finite() {
        return;
    }
    if colour.locus.is_empty() {
        // No tuning: grey world, shown as measured.
        let target = [1.0 / rg.clamp(0.05, 20.0), 1.0, 1.0 / bg.clamp(0.05, 20.0)];
        for channel in [0, 2] {
            let now = rendering.wb[channel].clamp(0.05, 20.0).ln();
            rendering.wb[channel] = (now + (target[channel].ln() - now) * AWB_SPEED).exp();
        }
        return;
    }
    let light = project(colour, &mut rg, &mut bg).0;
    let mired = 1e6 / rendering.light;
    rendering.light = 1e6 / (mired + (1e6 / light - mired) * AWB_SPEED);
    rendering.ct = shown_ct(rendering.light);
    let (rg, bg) = locus_at(colour, rendering.ct);
    rendering.wb = [1.0 / rg, 1.0, 1.0 / bg];
    rendering.ccm = look(ccm_at(colour, rendering.ct));
}

/// The light a scene lit by `light` kelvin is shown as: itself when it is
/// cooler than `SHOWN_CT`, else moved `KEEP_WARM` of the way toward it, in
/// mired.
fn shown_ct(light: f32) -> f32 {
    if light >= SHOWN_CT {
        return light;
    }
    let (from, to) = (1e6 / light, 1e6 / SHOWN_CT);
    1e6 / (from + (to - from) * KEEP_WARM)
}

/// The grey of the locus at `ct` kelvin, interpolated in mired.
fn locus_at(colour: &Colour, ct: f32) -> (f32, f32) {
    let locus = &colour.locus;
    let mired = 1e6 / ct;
    let upper = locus
        .iter()
        .position(|point| point.ct >= ct)
        .unwrap_or(locus.len() - 1)
        .max(1);
    let (a, b) = (&locus[upper - 1], &locus[upper]);
    let t = ((mired - 1e6 / a.ct) / (1e6 / b.ct - 1e6 / a.ct)).clamp(0.0, 1.0);
    (a.rg + (b.rg - a.rg) * t, a.bg + (b.bg - a.bg) * t)
}

/// Moves (`rg`, `bg`) onto the nearest point of the locus; returns that
/// point's colour temperature, interpolated in mired, and how far it moved.
fn project(colour: &Colour, rg: &mut f32, bg: &mut f32) -> (f32, f32) {
    let mut best = (f32::MAX, 0.0, 0.0, 0.0);
    for pair in colour.locus.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let (dx, dy) = (b.rg - a.rg, b.bg - a.bg);
        let t = (((*rg - a.rg) * dx + (*bg - a.bg) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        let (px, py) = (a.rg + t * dx, a.bg + t * dy);
        let distance = ((*rg - px).powi(2) + (*bg - py).powi(2)).sqrt();
        if distance < best.0 {
            let mired = 1e6 / a.ct + t * (1e6 / b.ct - 1e6 / a.ct);
            best = (distance, px, py, 1e6 / mired);
        }
    }
    *rg = best.1;
    *bg = best.2;
    (best.3, best.0)
}

/// The colour matrix for a light of `ct` kelvin, interpolated between the
/// tuned ones.
pub fn ccm_at(colour: &Colour, ct: f32) -> [f32; 9] {
    let ccms = &colour.ccms;
    let Some(upper) = ccms.iter().position(|ccm| ccm.ct >= ct) else {
        return ccms[ccms.len() - 1].m;
    };
    if upper == 0 {
        return ccms[0].m;
    }
    let (a, b) = (&ccms[upper - 1], &ccms[upper]);
    let t = (ct - a.ct) / (b.ct - a.ct);
    std::array::from_fn(|index| a.m[index] + (b.m[index] - a.m[index]) * t)
}

#[cfg(test)]
mod tests {
    use super::{
        Exposure, FLICKER, Metering, Rendering, TONE_POINTS, TONE_RANGE, Tone, clipped_light,
        develop_as, lift, tone_curve,
    };
    use crate::camera::{Bayer, place, tests::camera, turned};

    #[test]
    fn curve_goes_through_its_points() {
        for (light, shown) in TONE_POINTS {
            assert!(
                (tone_curve(light) / shown - 1.0).abs() < 1e-3,
                "{light} {}",
                tone_curve(light)
            );
        }
        let mut last = 0.0;
        for step in 1..4000 {
            let value = tone_curve(step as f32 / 1000.0);
            assert!(value >= last);
            last = value;
        }
    }

    #[test]
    fn black_stays_and_light_past_clipping_is_near_white() {
        let tone = Tone::new();
        assert_eq!(tone.display([0.0; 3]), [0; 3]);
        assert_eq!(tone.display([-0.0, f32::NAN, f32::NEG_INFINITY]), [0; 3]);
        assert_eq!(tone.display([f32::INFINITY; 3]), [255; 3]);
        assert!(
            tone.display([TONE_RANGE; 3])
                .iter()
                .all(|&value| value >= 240)
        );
        // The brightest light the sensor holds is not white.
        let [red, ..] = tone.display([0.6; 3]);
        assert!(red < 220, "{red}");
        // A bright saturated blue keeps most of its colour.
        let [red, green, blue] = tone.display([0.2, 0.3, 3.0]);
        assert!(
            blue > 240 && red < 200 && green < 200,
            "{red} {green} {blue}"
        );
    }

    #[test]
    fn clipped_grey_goes_white_and_clipped_colour_stays() {
        // A light source whose green clipped first: no pink, white.
        let light = clipped_light([0.9, 1.0, 0.95], [false, true, false], 1.0);
        assert!(
            light.iter().all(|&value| (value - TONE_RANGE).abs() < 1e-3),
            "{light:?}"
        );
        // A lit blue wall whose blue clipped stays as it was.
        let wall = clipped_light([0.1, 0.4, 1.57], [false, false, true], 1.0);
        assert_eq!(wall, [0.1, 0.4, 1.57]);
    }

    #[test]
    fn digital_gain_lifts_shadows_and_keeps_clipping() {
        assert!((lift(0.01, 6.0) / 0.06 - 1.0).abs() < 0.06);
        assert!((lift(1.0, 6.0) - 1.0).abs() < 1e-6);
        assert_eq!(lift(0.3, 1.0), 0.3);
    }

    /// Brighter by a little at a time: what the sensor collects follows
    /// without a step, and no time makes bands under a lamp unless all gain
    /// is spent.
    #[test]
    fn exposure_grows_evenly_in_times_that_suit_lamps() {
        let mut camera = camera(4080, 3072);
        for (line_us, max_lines, line_step) in [
            (10.525, 3146, 1),
            (6.3, 5200, 2),
            (15.0, 1700, 1),
            (9.0, 900, 1),
        ] {
            (camera.line_us, camera.max_lines, camera.line_step) = (line_us, max_lines, line_step);
            let longest = max_lines as f32 * line_us;
            let line = line_us * line_step as f32;
            // More than all gain at the last multiple gives.
            let spent = (longest / FLICKER).floor() * FLICKER * camera.max_gain;
            let mut total = 20.0 * line;
            let mut last = 0.0;
            while total < longest * camera.max_gain * 4.0 {
                let exposure = Exposure::of(total, &camera);
                let time = exposure.lines as f32 * line_us;
                let got = exposure.total(&camera);
                assert!((got / total - 1.0).abs() < 0.03, "{total}: {exposure:?}");
                assert!(got >= last * 0.97, "{total}: {exposure:?}");
                last = got;
                let multiple = (time / FLICKER).round().max(1.0) * FLICKER;
                assert!(
                    time < FLICKER || (time - multiple).abs() <= line || total > spent * 0.98,
                    "{total}: {exposure:?}"
                );
                total *= 1.01;
            }
            // In the dark every line counts.
            assert_eq!(Exposure::of(1e9, &camera).lines, max_lines);
        }
    }

    #[test]
    fn a_room_is_exposed_shorter_than_the_frame_allows() {
        let camera = camera(4080, 3072);
        let time = |total| Exposure::of(total, &camera).lines as f32 * camera.line_us / 1000.0;
        for (total, wanted) in [
            (5_000.0, 5.0),
            (35_000.0, 10.0),
            (45_000.0, 20.0),
            (155_000.0, 20.0),
            (165_000.0, 30.0),
            (470_000.0, 30.0),
        ] {
            assert!(
                (time(total) - wanted).abs() < 0.02,
                "{total}: {}",
                time(total)
            );
        }
    }

    /// Nothing says how to set the gain: time is all there is.
    #[test]
    fn without_gain_time_does_it() {
        let mut camera = camera(4080, 3072);
        (camera.gain, camera.gain_codes) = (None, 0..=0);
        let exposure = Exposure::of(25_000.0, &camera);
        assert!((exposure.lines as f32 * camera.line_us - 20_000.0).abs() < 11.0);
        assert!((exposure.digital - 1.25).abs() < 0.01);
    }

    /// A flash photo is shown as bright as the preview would show it, and in
    /// its own light's colour, however far off its exposure was planned.
    #[test]
    fn a_flash_photo_is_metered_on_its_own_frame() {
        let camera = camera(320, 240);
        let before = Rendering::neutral(&camera.colour);
        for (codes, stops) in [(20, 0.0), (120, 0.0), (120, 1.0), (500, 0.0)] {
            // Green twice as bright as red, blue between.
            let data: Vec<u8> = (0..320 * 240)
                .flat_map(|at| {
                    let light = match (at / 320 % 2, at % 2) {
                        (0, 1) => codes / 2,
                        (1, 0) => codes * 4 / 5,
                        _ => codes,
                    };
                    (((64 + light) as u16) << 4).to_le_bytes()
                })
                .collect();
            let metering = Metering { spot: None, stops };
            let (base, digital, rendering) =
                develop_as(&data, 640, &camera, &before, 1000.0, 1.0, &metering);
            let shown = lift(codes as f32 / 959.0 * base / 1000.0, digital);
            let wanted = 0.18 * stops.exp2();
            assert!((0.75..1.1).contains(&(shown / wanted)), "{codes}: {shown}");
            assert!((rendering.wb[0] - 2.0).abs() < 0.05, "{:?}", rendering.wb);
            assert!((rendering.wb[2] - 1.25).abs() < 0.05, "{:?}", rendering.wb);
        }
    }

    /// Runs auto exposure on a frame whose light at (`x`, `y`) of the lying
    /// frame, 0 to 1, is `light` codes a microsecond x gain, until it rests.
    fn exposed(
        camera: &crate::camera::Camera,
        metering: Metering,
        light: impl Fn(f32, f32) -> f32,
    ) -> Exposure {
        let (width, height) = (camera.width as usize, camera.height as usize);
        let rendering = Rendering {
            wb: [1.0; 3],
            ..Rendering::neutral(&camera.colour)
        };
        let tone = Tone::new();
        let mut exposure = Exposure::of(20_000.0, camera);
        for _ in 0..40 {
            let mut raw = Vec::with_capacity(width * height * 2);
            for y in 0..height {
                for x in 0..width {
                    let light = light(x as f32 / width as f32, y as f32 / height as f32);
                    let code = 64.0 + light * exposure.on_sensor(camera);
                    raw.extend_from_slice(&((code.min(1023.0) as u16) << 4).to_le_bytes());
                }
            }
            let digital = exposure.digital;
            let (_, stats) =
                super::preview(&raw, width * 2, camera, &rendering, digital, 1.0, &tone);
            match super::meter(&stats, exposure, camera, rendering.wb, &metering) {
                Some(next) => exposure = next,
                None => return exposure,
            }
        }
        panic!("the exposure does not come to rest: {exposure:?}");
    }

    /// A room with a bright window over its upper half.
    fn window(_: f32, y: f32) -> f32 {
        if y < 0.5 { 0.05 } else { 0.0012 }
    }

    #[test]
    fn a_tap_brings_out_what_was_tapped() {
        let mut camera = camera(320, 240);
        camera.rotation = 0;
        let total = |spot, stops| exposed(&camera, Metering { spot, stops }, window).total(&camera);
        let whole = total(None, 0.0);
        let dark = total(Some((0.5, 0.8)), 0.0);
        let bright = total(Some((0.5, 0.2)), 0.0);
        assert!(
            dark > 2.0 * whole && bright < whole,
            "{whole} {dark} {bright}"
        );
        // And correction goes on top.
        let brighter = total(Some((0.5, 0.2)), 1.0) / bright;
        assert!((brighter - 2.0).abs() < 0.25, "{brighter}");
    }

    #[test]
    fn a_correction_is_worth_its_stops() {
        let mut camera = camera(320, 240);
        // An even wall, and one with lamps, which hold the exposure back.
        let wall = |x: f32, _: f32| 0.002 + 0.001 * x;
        let lamps = |x: f32, _: f32| if x < 0.1 { 0.05 } else { 0.0005 + 0.002 * x };
        for rotation in [0, 90] {
            camera.rotation = rotation;
            let total = |stops, scene: &dyn Fn(f32, f32) -> f32| {
                exposed(&camera, Metering { spot: None, stops }, scene).total(&camera)
            };
            for stops in [-2.0f32, -1.0, 1.0, 1.5] {
                let factor = total(stops, &wall) / total(0.0, &wall);
                assert!(
                    (factor / stops.exp2() - 1.0).abs() < 0.2,
                    "{stops}: {factor}"
                );
            }
            let mut last = 0.0;
            for stops in [-2.0, -1.0, 0.0, 1.0, 2.0] {
                let now = total(stops, &lamps);
                assert!(now > last * 1.3, "{stops}: {last} {now}");
                last = now;
            }
        }
    }

    /// A tap on the preview meters that place on the sensor, however it is
    /// built in.
    #[test]
    fn a_spot_lies_where_the_preview_shows_it() {
        let mut camera = camera(320, 240);
        camera.bayer = Bayer::Rggb;
        for rotation in [0, 90, 180, 270] {
            for mirror in [false, true] {
                (camera.rotation, camera.mirror) = (rotation, mirror);
                let (wide, high) = turned(320, 240, rotation);
                for (x, y) in [(40, 30), (300, 100), (150, 220)] {
                    let (ox, oy) = place(x, y, 320, 240, rotation, mirror);
                    let (u, v) =
                        super::lying((ox as f32 / wide as f32, oy as f32 / high as f32), &camera);
                    assert!((u * 320.0 - x as f32).abs() <= 1.01, "{rotation} {mirror}");
                    assert!((v * 240.0 - y as f32).abs() <= 1.01, "{rotation} {mirror}");
                }
            }
        }
    }
}
