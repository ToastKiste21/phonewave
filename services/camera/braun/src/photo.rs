//! A photo from a bracketed raw burst at the sensor's full output: every
//! frame aligned to one reference, merged by exposure in linear radiance on
//! the raw mosaic with clipped cells left out, lens shading undone,
//! demosaiced, white balanced and colour corrected, turned upright, and shown through the preview's tone (`isp::Tone`) at the
//! preview's exposure, so the photo looks like the preview with less noise
//! and more detail.

use std::fs::File;
use std::io::Write;

use crate::camera::{Camera, place, turned};
use crate::isp::{self, Rendering, Shader, TONE_RANGE, Tone, lift};

/// Frames are aligned by up to this many cells (2x2 sensor pixels).
const MAX_SHIFT: i32 = 64;
/// A shift is taken when it leaves at most this share of the unlikeness of
/// no shift.
const SHIFT_WORTH: f32 = 0.9;
/// The first frame is the reference unless more than this share clipped.
const REFERENCE_CLIPPED: f32 = 0.25;
/// What moved is told tile by tile, this many blocks of 2x2 cells wide.
const TILE: usize = 8;
/// The mean square difference of a tile from the reference's, over what
/// noise and detail explain: up to the first it is still and counts fully,
/// from the second on something moved there and it counts not at all.
const STILL: f32 = 2.2;
const MOVED: f32 = 3.5;
/// A difference in light up to this share is no motion.
const SAME_LIGHT: f32 = 0.02;
/// Something that clipped and then moved away is taken to be this much
/// brighter than clipping: the preview's exposure holds up to twice that.
const BLOWN: f32 = 1.5;
/// The most a bracket is taken to be off the exposure asked for.
const BRACKET_OFF: f32 = 1.2;
const QUALITY: u8 = 92;

/// Frames taken at one exposure.
pub struct Group {
    /// Microseconds x gain.
    pub exposure: f32,
    pub frames: Vec<Vec<u8>>,
}

/// One channel of an image.
#[derive(Clone)]
struct Plane {
    width: usize,
    height: usize,
    data: Vec<f32>,
}

impl Plane {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![0.0; width * height],
        }
    }

    fn at(&self, x: usize, y: usize) -> f32 {
        self.data[y * self.width + x]
    }
}

type Rgb = [Plane; 3];

/// A frame's green per cell over black, which frames are aligned on, and
/// the cells where any sample clipped.
fn green(data: &[u8], stride: usize, camera: &Camera) -> (Plane, Vec<bool>) {
    let (width, height) = (camera.width as usize / 2, camera.height as usize / 2);
    let mut plane = Plane::new(width, height);
    let mut clipped = vec![false; width * height];
    let cell = camera.bayer.cell();
    for y in 0..height {
        let rows = [
            &data[2 * y * stride..][..stride],
            &data[(2 * y + 1) * stride..][..stride],
        ];
        for x in 0..width {
            let raw = cell.map(|(dx, dy)| camera.sample(rows[dy], 2 * x + dx));
            let at = y * width + x;
            clipped[at] = raw.iter().any(|&value| value >= camera.clip);
            plane.data[at] = (raw[1] + raw[2]) * 0.5 - camera.black;
        }
    }
    (plane, clipped)
}

/// Log radiance of the green.
fn guide(green: &Plane, exposure: f32) -> Plane {
    let mut plane = Plane::new(green.width, green.height);
    for (out, &value) in plane.data.iter_mut().zip(&green.data) {
        *out = (1.0 + value.max(0.0) / exposure * 1e4).ln();
    }
    plane
}

fn halve(plane: &Plane) -> Plane {
    let mut out = Plane::new(plane.width / 2, plane.height / 2);
    for y in 0..out.height {
        for x in 0..out.width {
            out.data[y * out.width + x] = 0.25
                * (plane.at(2 * x, 2 * y)
                    + plane.at(2 * x + 1, 2 * y)
                    + plane.at(2 * x, 2 * y + 1)
                    + plane.at(2 * x + 1, 2 * y + 1));
        }
    }
    out
}

fn pyramid(plane: Plane, levels: usize) -> Vec<Plane> {
    let mut out = vec![plane];
    for _ in 1..levels {
        let next = halve(out.last().unwrap());
        out.push(next);
    }
    out
}

/// How unlike `a` and `b` shifted by (`dx`, `dy`) are over the middle of
/// the image: one minus their correlation, 0 for the same picture. Frames
/// of different brackets differ in brightness and contrast wherever their
/// exposures are off from what was asked; correlation leaves both out, so
/// a shift is not taken to make up for them.
fn unlikeness(a: &Plane, b: &Plane, dx: i32, dy: i32, margin: usize) -> f32 {
    let step = (a.width / 256).max(1);
    let (mut sa, mut sb, mut saa, mut sbb, mut sab, mut n) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
    for y in (margin..a.height - margin).step_by(step) {
        let by = (y as i32 + dy) as usize;
        for x in (margin..a.width - margin).step_by(step) {
            let bx = (x as i32 + dx) as usize;
            let (va, vb) = (a.at(x, y) as f64, b.at(bx, by) as f64);
            sa += va;
            sb += vb;
            saa += va * va;
            sbb += vb * vb;
            sab += va * vb;
            n += 1.0;
        }
    }
    let covariance = sab - sa * sb / n;
    let spread = ((saa - sa * sa / n) * (sbb - sb * sb / n)).sqrt();
    if spread <= 0.0 {
        return 1.0;
    }
    (1.0 - covariance / spread) as f32
}

/// The shift in cells that lays `frame` on `reference`, coarse to fine; no
/// shift unless it makes the two clearly more alike. A frame of noise, as
/// a short exposure in the dark gives, fits some shift a little better by
/// chance, and taking it would smear the photo and bring the edge in.
fn align(reference: &[Plane], frame: &[Plane]) -> (i32, i32) {
    let found = search(reference, frame);
    if found == (0, 0) {
        return found;
    }
    let margin = MAX_SHIFT as usize + 2;
    let (a, b) = (&reference[0], &frame[0]);
    if a.width <= 2 * margin || a.height <= 2 * margin {
        return (0, 0);
    }
    let shifted = unlikeness(a, b, found.0, found.1, margin);
    let still = unlikeness(a, b, 0, 0, margin);
    if shifted < still * SHIFT_WORTH {
        found
    } else {
        (0, 0)
    }
}

fn search(reference: &[Plane], frame: &[Plane]) -> (i32, i32) {
    let levels = reference.len();
    let (mut dx, mut dy) = (0, 0);
    for level in (0..levels).rev() {
        dx *= 2;
        dy *= 2;
        let search = if level == levels - 1 {
            MAX_SHIFT >> level
        } else {
            1
        };
        let margin = (MAX_SHIFT >> level) as usize + 2;
        let (a, b) = (&reference[level], &frame[level]);
        if a.width <= 2 * margin || a.height <= 2 * margin {
            continue;
        }
        let mut best = (f32::MAX, dx, dy);
        for oy in -search..=search {
            for ox in -search..=search {
                let (cx, cy) = (dx + ox, dy + oy);
                if cx.unsigned_abs() as usize >= margin || cy.unsigned_abs() as usize >= margin {
                    continue;
                }
                let score = unlikeness(a, b, cx, cy, margin);
                if score < best.0 {
                    best = (score, cx, cy);
                }
            }
        }
        (dx, dy) = (best.1, best.2);
    }
    (dx, dy)
}

/// A frame laid on the reference, for telling what moved: the radiance of
/// the green in blocks of 2x2 cells, and the blocks where nothing clipped.
struct Still {
    light: Plane,
    held: Vec<bool>,
    /// Half a code, in radiance: less is no difference.
    grain: f32,
}

/// Per tile, how much a frame counts there.
struct Shares {
    across: usize,
    down: usize,
    shares: Vec<f32>,
}

impl Still {
    /// The frame whose `green` this is, exposed for `exposure`, moved by
    /// `shift` cells.
    fn of((green, clipped): &(Plane, Vec<bool>), exposure: f32, (dx, dy): (i32, i32)) -> Self {
        let mut light = Plane::new(green.width / 2, green.height / 2);
        let mut held = vec![true; light.data.len()];
        let columns: Vec<usize> = (0..light.width * 2)
            .map(|x| (x as i32 + dx).clamp(0, green.width as i32 - 1) as usize)
            .collect();
        for y in 0..light.height * 2 {
            let row = (y as i32 + dy).clamp(0, green.height as i32 - 1) as usize * green.width;
            for (x, column) in columns.iter().enumerate() {
                let at = y / 2 * light.width + x / 2;
                light.data[at] += green.data[row + column] * 0.25 / exposure;
                held[at] &= !clipped[row + column];
            }
        }
        Self {
            light,
            held,
            grain: 0.5 / exposure,
        }
    }

    /// Takes over from `other` where this one clipped, unless that is darker
    /// than what clipped here: then it shows something else.
    fn fill(&mut self, other: &Still) {
        for (at, held) in self.held.iter_mut().enumerate() {
            if !*held && other.held[at] && other.light.data[at] > 0.9 * self.light.data[at] {
                *held = true;
                self.light.data[at] = other.light.data[at];
            }
        }
    }

    /// How much of `other` goes into the photo, tile by tile: nothing where
    /// it shows something else than this one. `None` when all of it does.
    /// Sets `other` to the same brightness first: a bracket may be a little
    /// off what was asked.
    ///
    /// Two frames of a still tile differ by their noise, which also sets
    /// each block apart from its neighbours; so does detail, which excuses
    /// the part of a cell the alignment leaves. No noise has to be known.
    fn shares(&self, other: &mut Still) -> Option<Shares> {
        let (width, height) = (self.light.width, self.light.height);
        let (across, down) = (width.div_ceil(TILE), height.div_ceil(TILE));
        let tiles = || (0..down).flat_map(move |y| (0..across).map(move |x| (x * TILE, y * TILE)));
        let blocks = |(left, top): (usize, usize)| {
            (top..(top + TILE).min(height)).flat_map(move |y| {
                (left..(left + TILE).min(width)).map(move |x| (x, y, y * width + x))
            })
        };
        let mut ratios: Vec<f32> = tiles()
            .filter_map(|tile| {
                let (mut ours, mut theirs, mut n) = (0.0, 0.0, 0);
                for (.., at) in blocks(tile).filter(|&(.., at)| self.held[at] && other.held[at]) {
                    ours += self.light.data[at];
                    theirs += other.light.data[at];
                    n += 1;
                }
                // Not from the dark, where black decides.
                let floor = 16.0 * n as f32 * self.grain.max(other.grain);
                (n > 0 && ours > floor && theirs > floor).then(|| ours / theirs)
            })
            .collect();
        if !ratios.is_empty() {
            let middle = ratios.len() / 2;
            let ratio = *ratios.select_nth_unstable_by(middle, f32::total_cmp).1;
            let ratio = ratio.clamp(1.0 / BRACKET_OFF, BRACKET_OFF);
            for value in &mut other.light.data {
                *value *= ratio;
            }
        }

        let (a, b) = (&self.light.data, &other.light.data);
        let rough: Vec<f32> = tiles()
            .map(|tile| {
                let (mut apart, mut light, mut n) = (0f32, 0f32, 0);
                let mut uneven = [(0f32, 0); 2];
                for (x, y, at) in blocks(tile) {
                    // What clipped is at least as bright as it says.
                    apart += match (self.held[at], other.held[at]) {
                        (true, true) => a[at] - b[at],
                        (false, true) => (a[at] - b[at]).max(0.0),
                        (true, false) => (b[at] - a[at]).max(0.0),
                        (false, false) => continue,
                    }
                    .powi(2);
                    light += a[at];
                    n += 1;
                    for next in [
                        (x + 1 < width).then_some(at + 1),
                        (y + 1 < height).then_some(at + width),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        for ((sum, pairs), frame) in uneven.iter_mut().zip([self, &*other]) {
                            if frame.held[at] && frame.held[next] {
                                *sum += (frame.light.data[next] - frame.light.data[at]).powi(2);
                                *pairs += 1;
                            }
                        }
                    }
                }
                // Light that clipped in both says nothing.
                if n < TILE * TILE / 4 {
                    return 1.0;
                }
                let n = n as f32;
                let expected = uneven
                    .iter()
                    .map(|&(sum, pairs)| 0.5 * sum / pairs.max(1) as f32)
                    .sum::<f32>()
                    + self.grain.max(other.grain).powi(2)
                    + (SAME_LIGHT * light / n).powi(2);
                let unlike = apart / n / expected;
                ((MOVED - unlike) / (MOVED - STILL)).clamp(0.0, 1.0)
            })
            .collect();
        if rough.iter().all(|&share| share == 1.0) {
            return None;
        }
        // The edge of what moved may just reach into the next tile.
        let shares = (0..down * across)
            .map(|at| {
                let (x, y) = (at % across, at / across);
                (y.saturating_sub(1)..(y + 2).min(down))
                    .flat_map(|y| (x.saturating_sub(1)..(x + 2).min(across)).map(move |x| (x, y)))
                    .map(|(x, y)| rough[y * across + x])
                    .fold(1.0, f32::min)
            })
            .collect();
        Some(Shares {
            across,
            down,
            shares,
        })
    }
}

impl Shares {
    /// The share of each cell of row `y`, blended between the tiles'
    /// middles, so no tile shows its edge.
    fn row(&self, y: usize, out: &mut [f32]) {
        let place = |cell: usize, tiles: usize| {
            let at = ((cell as f32 + 0.5) / (2 * TILE) as f32 - 0.5).clamp(0.0, (tiles - 1) as f32);
            let before = (at as usize).min(tiles.saturating_sub(2));
            (before, (before + 1).min(tiles - 1), at - before as f32)
        };
        let (above, below, t) = place(y, self.down);
        let column = |x: usize| {
            let (a, b) = (above * self.across + x, below * self.across + x);
            self.shares[a] + (self.shares[b] - self.shares[a]) * t
        };
        for (x, share) in out.iter_mut().enumerate() {
            let (left, right, t) = place(x, self.across);
            let (a, b) = (column(left), column(right));
            *share = a + (b - a) * t;
        }
    }
}

/// `index` folded back into 0..`length` by whole cells, so a sample keeps
/// its colour.
fn fold(index: isize, length: usize) -> usize {
    let length = length as isize;
    let folded = if index < 0 {
        index + 2 * ((1 - index) / 2)
    } else if index >= length {
        index - 2 * ((index - length) / 2 + 1)
    } else {
        index
    };
    folded.clamp(0, length - 1) as usize
}

/// Malvar-He-Cutler demosaicing of a linear mosaic whose cells are laid
/// out as `cell` (red, two greens, blue).
fn demosaic(mosaic: &Plane, cell: [(usize, usize); 4]) -> Rgb {
    let (width, height) = (mosaic.width, mosaic.height);
    let mut colour_of = [[1usize; 2]; 2];
    colour_of[cell[0].1][cell[0].0] = 0;
    colour_of[cell[3].1][cell[3].0] = 2;
    // The row of the cell red is on.
    let red_row = cell[0].1;
    let mut rgb: Rgb = [
        Plane::new(width, height),
        Plane::new(width, height),
        Plane::new(width, height),
    ];
    for y in 0..height {
        let rows: [usize; 5] =
            std::array::from_fn(|tap| fold(y as isize + tap as isize - 2, height) * width);
        for x in 0..width {
            let cols: [usize; 5] =
                std::array::from_fn(|tap| fold(x as isize + tap as isize - 2, width));
            let p = |dx: usize, dy: usize| mosaic.data[rows[dy] + cols[dx]];
            let c = p(2, 2);
            let cross = p(2, 1) + p(2, 3) + p(1, 2) + p(3, 2);
            let far = p(2, 0) + p(2, 4) + p(0, 2) + p(4, 2);
            let diagonal = p(1, 1) + p(3, 1) + p(1, 3) + p(3, 3);
            let across = p(1, 2) + p(3, 2);
            let down = p(2, 1) + p(2, 3);
            let far_across = p(0, 2) + p(4, 2);
            let far_down = p(2, 0) + p(2, 4);
            let at = y * width + x;
            let (r, g, b) = match colour_of[y % 2][x % 2] {
                0 | 2 => {
                    let green = (4.0 * c + 2.0 * cross - far) / 8.0;
                    let other = (6.0 * c + 2.0 * diagonal - 1.5 * far) / 8.0;
                    if colour_of[y % 2][x % 2] == 0 {
                        (c, green, other)
                    } else {
                        (other, green, c)
                    }
                }
                _ => {
                    // Green: the colour of the row's neighbours, and the
                    // colour of the column's.
                    let by_row =
                        (5.0 * c + 4.0 * across - diagonal - far_across + 0.5 * far_down) / 8.0;
                    let by_column =
                        (5.0 * c + 4.0 * down - diagonal - far_down + 0.5 * far_across) / 8.0;
                    if y % 2 == red_row {
                        (by_row, c, by_column)
                    } else {
                        (by_column, c, by_row)
                    }
                }
            };
            rgb[0].data[at] = r;
            rgb[1].data[at] = g;
            rgb[2].data[at] = b;
        }
    }
    rgb
}

/// A burst on one mosaic.
struct Merged {
    /// Codes over black, summed over the frames each cell was taken from.
    light: Plane,
    /// The exposures of those frames, summed: `light` over it is radiance.
    weights: Vec<f32>,
    /// The shortest group's exposure, and the cells it clipped.
    shortest: f32,
    shortest_clipped: Vec<bool>,
}

/// Merges the frames, for the white balance `wb`, as they lie on the reference, leaving out what moved.
/// Longer exposures count more (better signal to noise), and not where any
/// of their group clipped. Each frame is let go once it is in.
fn merge(groups: Vec<Group>, camera: &Camera, stride: usize, wb: [f32; 3]) -> Merged {
    let (width, height) = (camera.width as usize, camera.height as usize);
    let (cells_x, cells_y) = (width / 2, height / 2);
    let levels = 5;
    let mut numerator = Plane::new(width, height);
    let mut weights = vec![0f32; cells_x * cells_y];
    let mut shortest_clipped = vec![false; cells_x * cells_y];
    let shortest = groups
        .iter()
        .map(|group| group.exposure)
        .fold(f32::MAX, f32::min);
    // The reference: the first frame, the nearest to the shutter. If too
    // much of it clipped to lay the others on it, the middle group's first.
    let first = green(&groups[0].frames[0], stride, camera);
    let blown = first.1.iter().filter(|&&clip| clip).count();
    let chosen = if blown as f32 > REFERENCE_CLIPPED * first.1.len() as f32 {
        groups.len() / 2
    } else {
        0
    };
    let first = match chosen {
        0 => first,
        middle => green(&groups[middle].frames[0], stride, camera),
    };
    let kept_at = groups[chosen].exposure;
    let mut still = Still::of(&first, kept_at, (0, 0));
    let reference = pyramid(guide(&first.0, kept_at), levels);
    drop(first);
    let mut kept = Vec::new();

    for (nth, group) in groups.into_iter().enumerate() {
        let exposure = group.exposure;
        let mut sum = Plane::new(width, height);
        let mut taken = vec![0f32; cells_x * cells_y];
        let mut clipped = vec![false; cells_x * cells_y];
        for (index, frame) in group.frames.into_iter().enumerate() {
            let seen = green(&frame, stride, camera);
            let (dx, dy) = if (nth, index) == (chosen, 0) {
                (0, 0)
            } else {
                align(&reference, &pyramid(guide(&seen.0, exposure), levels))
            };
            let mut other = Still::of(&seen, exposure, (dx, dy));
            let shares = still.shares(&mut other);
            if index == 0 {
                still.fill(&other);
            }
            drop(other);
            let clip = seen.1;
            let mut share = vec![1f32; cells_x];
            for y in 0..cells_y {
                if let Some(shares) = &shares {
                    shares.row(y, &mut share);
                }
                let cells = y * cells_x..(y + 1) * cells_x;
                let sy = (y as i32 + dy).clamp(0, cells_y as i32 - 1) as usize;
                for (x, at) in cells.enumerate() {
                    let sx = (x as i32 + dx).clamp(0, cells_x as i32 - 1) as usize;
                    clipped[at] |= share[x] > 0.0 && clip[sy * cells_x + sx];
                    taken[at] += share[x];
                }
                for y in 2 * y..2 * y + 2 {
                    let sy = fold(y as isize + 2 * dy as isize, height);
                    let row = &frame[sy * stride..][..stride];
                    let out = &mut sum.data[y * width..][..width];
                    for (x, value) in out.iter_mut().enumerate() {
                        let share = share[x / 2];
                        if share > 0.0 {
                            let sample =
                                camera.sample(row, fold(x as isize + 2 * dx as isize, width));
                            *value += share * (sample - camera.black);
                        }
                    }
                }
            }
            if (nth, index) == (chosen, 0) {
                kept = frame;
            }
        }
        for y in 0..height {
            for x in 0..width {
                if !clipped[y / 2 * cells_x + x / 2] {
                    numerator.data[y * width + x] += sum.data[y * width + x];
                }
            }
        }
        for ((weight, &taken), &clip) in weights.iter_mut().zip(&taken).zip(&clipped) {
            if !clip {
                *weight += taken * exposure;
            }
        }
        if exposure == shortest {
            shortest_clipped = clipped;
        }
    }
    // Something bright clipped in the reference and was gone in the shorter
    // frames: how bright it was no frame says, only that it clipped.
    let cell = camera.bayer.cell();
    for (at, weight) in weights.iter_mut().enumerate() {
        if *weight > 0.0 || shortest_clipped[at] {
            continue;
        }
        *weight = kept_at;
        let (x, y) = (at % cells_x * 2, at / cells_x * 2);
        for ((dx, dy), wb) in cell.into_iter().zip([wb[0], wb[1], wb[1], wb[2]]) {
            let code = camera.sample(&kept[(y + dy) * stride..][..stride], x + dx);
            let blown = (camera.clip - camera.black) * BLOWN / wb;
            numerator.data[(y + dy) * width + x + dx] = if code >= camera.clip {
                (code - camera.black).max(blown)
            } else {
                code - camera.black
            };
        }
    }
    Merged {
        light: numerator,
        weights,
        shortest,
        shortest_clipped,
    }
}

/// Bytes a burst of `frames` frames and its development take at most, a
/// little rounded up: the frames at `stride` bytes a row, and beside them the
/// mosaics and what frames are aligned and compared on.
pub fn memory(camera: &Camera, stride: usize, frames: usize) -> u64 {
    let (width, height) = (camera.width as u64, camera.height as u64);
    frames as u64 * stride as u64 * height + 16 * width * height
}

/// Develops the burst into a JPEG written to `out`. `rendering` is the white
/// balance and matrix of the preview when the shutter was pressed, `base`
/// its exposure on the sensor (microseconds x analogue gain) and `digital`
/// its digital gain. With a `size`, the photo is the middle of the frame
/// at its aspect ratio, scaled to it.
#[allow(clippy::too_many_arguments)]
pub fn develop(
    groups: Vec<Group>,
    camera: &Camera,
    stride: usize,
    base: f32,
    digital: f32,
    zoom: f32,
    size: Option<(u32, u32)>,
    rendering: &Rendering,
    out: File,
) -> std::io::Result<()> {
    let started = std::time::Instant::now();
    let (width, height) = (camera.width as usize, camera.height as usize);
    let (cells_x, cells_y) = (width / 2, height / 2);
    let frames = groups.iter().map(|group| group.frames.len()).sum::<usize>();
    let Merged {
        light: mut numerator,
        weights,
        shortest,
        shortest_clipped,
    } = merge(groups, camera, stride, rendering.wb);
    // Clipped in every group: at least the shortest group's clip level.
    // The rest is lifted by the lens shading of its colour.
    let level = (camera.clip - camera.black) / shortest;
    let cell = camera.bayer.cell();
    let mut channel_of = [[1usize; 2]; 2];
    channel_of[cell[0].1][cell[0].0] = 0;
    channel_of[cell[3].1][cell[3].0] = 2;
    let mut shader = Shader::new(cells_x);
    for y in 0..height {
        if y % 2 == 0 {
            shader.row(&rendering.shading, y / 2, cells_y);
        }
        for x in 0..width {
            let weight = weights[y / 2 * cells_x + x / 2];
            let value = &mut numerator.data[y * width + x];
            *value = if weight > 0.0 {
                *value / weight * shader.at(x / 2)[channel_of[y % 2][x % 2]]
            } else {
                level
            };
        }
    }
    let rgb = demosaic(&numerator, camera.bayer.cell());
    drop(numerator);
    let merged = started.elapsed();

    // White balance, the preview's digital gain, the matrix, the tone the
    // preview shows, and light sources held white. Radiance is raw codes
    // per exposure; the tone takes light relative to clipping at the
    // preview's exposure `base`.
    let [wr, wg, wb] = rendering.wb;
    let m = rendering.ccm;
    let scale = base / (1023.0 - camera.black);
    let tone = Tone::new();
    let (out_width, out_height) = turned(width, height, camera.rotation);
    let mut pixels = vec![0u8; out_width * out_height * 3];
    for y in 0..height {
        for x in 0..width {
            let at = y * width + x;
            let [r, g, b] = [
                rgb[0].data[at] * wr,
                rgb[1].data[at] * wg,
                rgb[2].data[at] * wb,
            ]
            .map(|value| lift(value * scale, digital));
            let colour = if shortest_clipped[y / 2 * cells_x + x / 2] {
                [TONE_RANGE; 3]
            } else {
                [
                    m[0] * r + m[1] * g + m[2] * b,
                    m[3] * r + m[4] * g + m[5] * b,
                    m[6] * r + m[7] * g + m[8] * b,
                ]
            };
            // Never mirrored: the preview is, for framing, but a photo keeps
            // the scene as it is, text readable.
            let (ox, oy) = place(x, y, width, height, camera.rotation, false);
            let pixel = (oy * out_width + ox) * 3;
            pixels[pixel..pixel + 3].copy_from_slice(&tone.display(colour));
        }
    }
    drop(rgb);
    let (pixels, out_width, out_height) = crop(pixels, out_width, out_height, zoom);
    let (pixels, out_width, out_height) = match size {
        Some(size) => fit(pixels, out_width, out_height, size),
        None => (pixels, out_width, out_height),
    };
    let mut file = std::io::BufWriter::new(out);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, QUALITY)
        .encode(
            &pixels,
            out_width as u32,
            out_height as u32,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(std::io::Error::other)?;
    file.flush()?;
    eprintln!(
        "braun: {} photo ({out_width}x{out_height}) from {} frames: merged {:.1} s, done {:.1} s",
        camera.name,
        frames,
        merged.as_secs_f32(),
        started.elapsed().as_secs_f32()
    );
    Ok(())
}

/// The middle `1 / zoom` of an RGB image, as the preview showed it.
fn crop(image: Vec<u8>, width: usize, height: usize, zoom: f32) -> (Vec<u8>, usize, usize) {
    let (seen_x, seen_y) = isp::cropped(width, height, zoom);
    (middle(image, width, height, seen_x, seen_y), seen_x, seen_y)
}

/// The middle `seen_x` x `seen_y` of an RGB `image`.
fn middle(image: Vec<u8>, width: usize, height: usize, seen_x: usize, seen_y: usize) -> Vec<u8> {
    if (seen_x, seen_y) == (width, height) {
        return image;
    }
    let (first_x, first_y) = ((width - seen_x) / 2, (height - seen_y) / 2);
    let mut out = Vec::with_capacity(seen_x * seen_y * 3);
    for y in first_y..first_y + seen_y {
        out.extend_from_slice(&image[(y * width + first_x) * 3..][..seen_x * 3]);
    }
    out
}

/// The middle of an RGB `image` at the aspect ratio of `size`, scaled to it.
fn fit(image: Vec<u8>, width: usize, height: usize, size: (u32, u32)) -> (Vec<u8>, usize, usize) {
    let (out_width, out_height) = (size.0 as usize, size.1 as usize);
    let (seen_x, seen_y) = if width * out_height > height * out_width {
        (height * out_width / out_height, height)
    } else {
        (width, width * out_height / out_width)
    };
    let image = middle(image, width, height, seen_x, seen_y);
    if (seen_x, seen_y) == (out_width, out_height) {
        return (image, out_width, out_height);
    }
    let seen = image::RgbImage::from_raw(seen_x as u32, seen_y as u32, image)
        .expect("the middle is seen_x x seen_y RGB");
    let scaled =
        image::imageops::resize(&seen, size.0, size.1, image::imageops::FilterType::Triangle);
    (scaled.into_raw(), out_width, out_height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::tests::camera;

    /// An RGB image whose red is the column and green the row.
    fn ramp(width: usize, height: usize) -> Vec<u8> {
        (0..height)
            .flat_map(|y| (0..width).flat_map(move |x| [x as u8, y as u8, 0]))
            .collect()
    }

    /// A plane of `width` x `height` cells from `value(x, y)`.
    fn plane(width: usize, height: usize, value: impl Fn(usize, usize) -> f32) -> Plane {
        let mut plane = Plane::new(width, height);
        for y in 0..height {
            for x in 0..width {
                plane.data[y * width + x] = value(x, y);
            }
        }
        plane
    }

    /// Repeatable noise in 0..1.
    fn noise(seed: u64, x: usize, y: usize) -> f32 {
        let mut h = 0;
        for value in [seed, x as u64, y as u64] {
            h = (h ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            h ^= h >> 29;
            h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            h ^= h >> 32;
        }
        (h >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Detail at every scale and repeating at none, as a scene has: noise
    /// smoothed over 64, 16 and 4 cells.
    fn scene(x: usize, y: usize) -> f32 {
        [(64usize, 1.0), (16, 0.5), (4, 0.25)]
            .iter()
            .map(|&(size, weight)| {
                let (cx, cy) = (x / size, y / size);
                let (fx, fy) = (
                    (x % size) as f32 / size as f32,
                    (y % size) as f32 / size as f32,
                );
                let at = |dx, dy| noise(size as u64, cx + dx, cy + dy);
                let top = at(0, 0) * (1.0 - fx) + at(1, 0) * fx;
                let bottom = at(0, 1) * (1.0 - fx) + at(1, 1) * fx;
                weight * (top * (1.0 - fy) + bottom * fy)
            })
            .sum()
    }

    const W: usize = 640;
    const H: usize = 480;

    #[test]
    fn align_finds_a_shift_through_a_different_exposure() {
        let reference = plane(W, H, |x, y| scene(x + 20, y + 20) + 0.05 * noise(1, x, y));
        // The same scene moved by (7, -5) cells, at half the contrast and
        // brighter, as a bracket whose exposure is off.
        let frame = plane(W, H, |x, y| {
            0.5 * scene(x + 13, y + 25) + 2.0 + 0.05 * noise(2, x, y)
        });
        assert_eq!(align(&pyramid(reference, 5), &pyramid(frame, 5)), (7, -5));
    }

    #[test]
    fn align_keeps_noise_where_it_is() {
        // Nothing but noise, as a lens on the table or a short exposure in
        // the dark.
        for seed in 0..8 {
            let reference = plane(W, H, |x, y| noise(seed, x, y));
            let frame = plane(W, H, |x, y| noise(seed + 100, x, y));
            assert_eq!(align(&pyramid(reference, 5), &pyramid(frame, 5)), (0, 0));
        }
    }

    #[test]
    fn fit_takes_the_middle_at_the_aspect_ratio() {
        // Portrait 3:4 to landscape 4:3 keeps the middle rows, all columns.
        let (pixels, width, height) = fit(ramp(30, 40), 30, 40, (30, 22));
        assert_eq!((width, height), (30, 22));
        assert_eq!(pixels.len(), 30 * 22 * 3);
        assert_eq!(&pixels[..3], &[0, 9, 0]);
        // Same aspect ratio and size: unchanged.
        let image = ramp(40, 30);
        assert_eq!(fit(image.clone(), 40, 30, (40, 30)), (image, 40, 30));
        // Scaled down.
        let (pixels, width, height) = fit(ramp(40, 30), 40, 30, (20, 15));
        assert_eq!((width, height, pixels.len()), (20, 15, 20 * 15 * 3));
    }

    /// A burst as the session takes it, of `light(frame, x, y)` codes over
    /// black at the preview's exposure on each pixel, with a sensor's noise.
    fn burst(camera: &Camera, light: impl Fn(usize, usize, usize) -> f32) -> Vec<Group> {
        let (width, height) = (camera.width as usize, camera.height as usize);
        let mut taken = 0;
        [(2.0f32, 8), (0.25, 4), (1.0 / 16.0, 4)]
            .into_iter()
            .map(|(exposure, count)| Group {
                exposure,
                frames: (0..count)
                    .map(|_| {
                        let mut raw = Vec::with_capacity(width * height * 2);
                        for y in 0..height {
                            for x in 0..width {
                                let codes = light(taken, x, y) * exposure;
                                let seed = 1000 + 3 * taken as u64;
                                let bell = (0..3).map(|n| noise(seed + n, x, y)).sum::<f32>() - 1.5;
                                // Shot noise and 2 codes of the sensor's own.
                                let sigma = (codes * 0.5 + 4.0).sqrt();
                                let code = camera.black + codes + bell * 2.0 * sigma;
                                let code = code.round().clamp(0.0, 1023.0) as u16;
                                raw.extend_from_slice(&(code << 4).to_le_bytes());
                            }
                        }
                        taken += 1;
                        raw
                    })
                    .collect(),
            })
            .collect()
    }

    /// The mean of `light` over a square of 8 pixels from (`x`, `y`).
    fn seen(merged: &Merged, x: usize, y: usize) -> f32 {
        let width = merged.light.width;
        let (mut light, mut weight) = (0.0, 0.0);
        for (x, y) in (y..y + 8).flat_map(|y| (x..x + 8).map(move |x| (x, y))) {
            light += merged.light.at(x, y);
            weight += merged.weights[y / 2 * (width / 2) + x / 2];
        }
        light / weight
    }

    /// The wall behind, with detail.
    fn wall(x: usize, y: usize) -> f32 {
        60.0 + 60.0 * scene(x, y)
    }

    /// Something bright crosses the picture while the burst is taken: the
    /// photo shows it once, where it was at the shutter.
    #[test]
    fn what_moves_is_in_the_photo_once() {
        let camera = camera(W as u32, H as u32);
        let left = |frame: usize| 100 + 20 * frame;
        for bright in [300.0, 900.0, 20.0] {
            let merged = merge(
                burst(&camera, |frame, x, y| {
                    let inside =
                        (200..280).contains(&y) && (left(frame)..left(frame) + 60).contains(&x);
                    if inside { bright } else { wall(x, y) }
                }),
                &camera,
                W * 2,
                [1.0; 3],
            );
            for x in (0..W - 8).step_by(8) {
                for y in [180, 210, 240, 270, 290] {
                    let inside = (200..280).contains(&y) && (100..160).contains(&x);
                    let edge = (200 - 8..280).contains(&y)
                        && ((92..=100).contains(&x) || (152..=160).contains(&x));
                    if edge {
                        continue;
                    }
                    let mean = (0..64).map(|at| wall(x + at % 8, y + at / 8)).sum::<f32>() / 64.0;
                    let wanted = if inside { bright } else { mean };
                    let got = seen(&merged, x, y);
                    // It clipped in the frames that show it there.
                    if inside && bright > 500.0 {
                        assert!(got > 468.0 && got < 936.0, "{got} at {x}, {y}");
                        continue;
                    }
                    assert!(
                        (got - wanted).abs() < 0.06 * wanted + 4.0,
                        "{bright} at {x}, {y}: {got}, not {wanted}"
                    );
                }
            }
        }
    }

    /// A still scene keeps nearly all frames: no more noise than without
    /// telling what moved. In the dark and with light that clips, too.
    #[test]
    fn a_still_picture_keeps_its_frames() {
        let camera = camera(W as u32, H as u32);
        for brightness in [0.02, 0.2, 1.0, 5.0] {
            let merged = merge(
                burst(&camera, |_, x, y| brightness * wall(x, y)),
                &camera,
                W * 2,
                [1.0; 3],
            );
            let whole = 8.0 * 2.0 + 4.0 * 0.25 + 4.0 / 16.0;
            let clips = 2.0 * brightness * 170.0 > 800.0;
            let kept = merged.weights.iter().sum::<f32>() / merged.weights.len() as f32 / whole;
            assert!(clips || kept > 0.995, "{brightness}: {kept}");
            if clips {
                // Each cell is known from the exposures that hold it.
                for (at, &weight) in merged.weights.iter().enumerate() {
                    let light = brightness * wall(2 * (at % (W / 2)), at / (W / 2) * 2);
                    let held = if light * 2.0 < 900.0 { 17.25 } else { 1.25 };
                    let near = (light * 2.0 - 936.0).abs() < 130.0;
                    assert!(near || weight > held * 0.9, "{light}: {weight}");
                }
            }
        }
    }

    /// The hand moves the whole picture: that is no motion in it.
    #[test]
    fn a_moving_hand_is_not_motion() {
        let camera = camera(W as u32, H as u32);
        let merged = merge(
            burst(&camera, |frame, x, y| {
                wall(x + 2 * frame, y + 4 * (frame / 3))
            }),
            &camera,
            W * 2,
            [1.0; 3],
        );
        let inner: Vec<f32> = (40..H / 2 - 40)
            .flat_map(|y| (40..W / 2 - 40).map(move |x| y * (W / 2) + x))
            .map(|at| merged.weights[at] / 17.25)
            .collect();
        let kept = inner.iter().sum::<f32>() / inner.len() as f32;
        assert!(kept > 0.97, "{kept}");
    }

    /// Most of the first frame clipped: the others lie on a shorter one.
    #[test]
    fn a_bright_scene_is_laid_on_a_shorter_frame() {
        let camera = camera(W as u32, H as u32);
        let merged = merge(
            burst(&camera, |_, x, y| 6.0 * wall(x, y)),
            &camera,
            W * 2,
            [1.0; 3],
        );
        assert_eq!(merged.shortest, 1.0 / 16.0);
        for (x, y) in [(40, 40), (320, 240), (600, 400)] {
            let mean = (0..64).map(|at| wall(x + at % 8, y + at / 8)).sum::<f32>() / 64.0;
            let got = seen(&merged, x, y);
            assert!((got / (6.0 * mean) - 1.0).abs() < 0.1, "{got} {mean}");
        }
    }

    /// The whole way to a file.
    #[test]
    fn a_burst_becomes_a_photo() {
        let camera = camera(W as u32, H as u32);
        let path = std::env::temp_dir().join(format!("braun-test-{}.jpg", std::process::id()));
        develop(
            burst(&camera, |_, x, y| wall(x, y)),
            &camera,
            W * 2,
            1.0,
            1.0,
            1.0,
            None,
            &Rendering::neutral(&camera.colour),
            File::create(&path).unwrap(),
        )
        .unwrap();
        let photo = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(photo.starts_with(&[0xff, 0xd8]) && photo.len() > 10_000);
    }
}
