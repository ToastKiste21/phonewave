//! A photo from a bracketed raw burst at the sensor's full output: every
//! frame aligned to one reference, merged by exposure in linear radiance on
//! the raw mosaic with clipped cells left out, lens shading undone,
//! demosaiced, white balanced and colour corrected, turned upright, and shown through the preview's tone (`isp::Tone`) at the
//! preview's exposure, so the photo looks like the preview with less noise
//! and more detail.

use std::fs::File;
use std::io::Write;
use std::ops::Range;

use crate::bands::each;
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
/// Rows of cells one thread takes at a time, and rows of the photo.
const BAND: usize = 16;
const PHOTO_BAND: usize = 128;
/// One more than the sum of two raw samples can be: they have 12 bits at most.
const GREENS: usize = 2 * 4095 + 1;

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

/// A frame's green per cell over black, which frames are aligned on, and
/// the cells where any sample clipped.
fn green(data: &[u8], stride: usize, camera: &Camera) -> (Plane, Vec<bool>) {
    let (width, height) = (camera.width as usize / 2, camera.height as usize / 2);
    let mut plane = Plane::new(width, height);
    let mut clipped = vec![false; width * height];
    // The green of a cell's upper row; the lower row's is beside it.
    let cell = camera.bayer.cell();
    let upper = if cell[1].1 == 0 { cell[1].0 } else { cell[2].0 };
    let bands = plane.data.chunks_mut(BAND * width);
    let bands = bands.zip(clipped.chunks_mut(BAND * width)).enumerate();
    each(bands, |(nth, (greens, clipped))| {
        let mut rows = [vec![0u16; 2 * width], vec![0u16; 2 * width]];
        let lines = greens.chunks_mut(width).zip(clipped.chunks_mut(width));
        for (y, (greens, clipped)) in lines.enumerate() {
            let y = 2 * (nth * BAND + y);
            for (row, samples) in rows.iter_mut().enumerate() {
                camera.samples(&data[(y + row) * stride..][..stride], samples);
            }
            let pairs = rows[0]
                .as_chunks::<2>()
                .0
                .iter()
                .zip(rows[1].as_chunks::<2>().0);
            let out = greens.iter_mut().zip(clipped);
            for ((above, below), (green, clipped)) in pairs.zip(out) {
                let most = above[0].max(above[1]).max(below[0]).max(below[1]);
                *clipped = f32::from(most) >= camera.clip;
                *green = green_of(above[upper] + below[1 - upper], camera.black);
            }
        }
    });
    (plane, clipped)
}

/// The green over black of a cell whose two greens sum up to `sum`.
fn green_of(sum: u16, black: f32) -> f32 {
    f32::from(sum) * 0.5 - black
}

/// Log radiance of the green. There are only so many greens, so the logarithm
/// of each is taken once.
fn guide(green: &Plane, exposure: f32, black: f32) -> Plane {
    let logs: Vec<f32> = (0..GREENS as u16)
        .map(|sum| (1.0 + green_of(sum, black).max(0.0) / exposure * 1e4).ln())
        .collect();
    let mut plane = Plane::new(green.width, green.height);
    let size = BAND * green.width;
    let bands = plane.data.chunks_mut(size).zip(green.data.chunks(size));
    each(bands, |(out, greens)| {
        for (out, &value) in out.iter_mut().zip(greens) {
            let sum = ((value + black) * 2.0 + 0.5) as usize;
            *out = logs[sum.min(GREENS - 1)];
        }
    });
    plane
}

fn halve(plane: &Plane) -> Plane {
    let mut out = Plane::new(plane.width / 2, plane.height / 2);
    let width = out.width;
    each(
        out.data.chunks_mut(BAND * width).enumerate(),
        |(nth, out)| {
            for (y, out) in out.chunks_mut(width).enumerate() {
                let y = 2 * (nth * BAND + y);
                let row = |y: usize| {
                    plane.data[y * plane.width..][..plane.width]
                        .as_chunks::<2>()
                        .0
                };
                for ((out, above), below) in out.iter_mut().zip(row(y)).zip(row(y + 1)) {
                    *out = 0.25 * (above[0] + above[1] + below[0] + below[1]);
                }
            }
        },
    );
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
        let mut shifts: Vec<(f32, i32, i32)> = (-search..=search)
            .flat_map(|oy| (-search..=search).map(move |ox| (f32::MAX, dx + ox, dy + oy)))
            .filter(|&(_, cx, cy)| {
                (cx.unsigned_abs() as usize) < margin && (cy.unsigned_abs() as usize) < margin
            })
            .collect();
        each(shifts.iter_mut(), |(score, cx, cy)| {
            *score = unlikeness(a, b, *cx, *cy, margin);
        });
        // The first of the most alike.
        let mut best = (f32::MAX, dx, dy);
        for shift in shifts {
            if shift.0 < best.0 {
                best = shift;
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
        let width = light.width;
        let bands = light.data.chunks_mut(BAND * width);
        let bands = bands.zip(held.chunks_mut(BAND * width)).enumerate();
        each(bands, |(nth, (light, held))| {
            let mut greens = vec![0.0; 2 * width];
            let mut clips = vec![false; 2 * width];
            let lines = light.chunks_mut(width).zip(held.chunks_mut(width));
            for (y, (light, held)) in lines.enumerate() {
                for row in 0..2 {
                    let y = (2 * (nth * BAND + y) + row) as i32 + dy;
                    let start = y.clamp(0, green.height as i32 - 1) as usize * green.width;
                    moved(
                        &green.data[start..][..green.width],
                        dx,
                        held_to,
                        &mut greens,
                    );
                    moved(&clipped[start..][..green.width], dx, held_to, &mut clips);
                    for (light, pair) in light.iter_mut().zip(greens.as_chunks::<2>().0) {
                        *light += pair[0] * 0.25 / exposure;
                        *light += pair[1] * 0.25 / exposure;
                    }
                    for (held, pair) in held.iter_mut().zip(clips.as_chunks::<2>().0) {
                        *held &= !(pair[0] | pair[1]);
                    }
                }
            }
        });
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
        let blocks = |(left, top): (usize, usize)| {
            (top..(top + TILE).min(height)).flat_map(move |y| {
                (left..(left + TILE).min(width)).map(move |x| (x, y, y * width + x))
            })
        };
        let tile_at = |at: usize| (at % across * TILE, at / across * TILE);
        let mut ratios = vec![None; across * down];
        each(ratios.chunks_mut(across).enumerate(), |(row, ratios)| {
            for (column, ratio) in ratios.iter_mut().enumerate() {
                let tile = tile_at(row * across + column);
                let (mut ours, mut theirs, mut n) = (0.0, 0.0, 0);
                for (.., at) in blocks(tile).filter(|&(.., at)| self.held[at] && other.held[at]) {
                    ours += self.light.data[at];
                    theirs += other.light.data[at];
                    n += 1;
                }
                // Not from the dark, where black decides.
                let floor = 16.0 * n as f32 * self.grain.max(other.grain);
                *ratio = (n > 0 && ours > floor && theirs > floor).then(|| ours / theirs);
            }
        });
        let mut ratios: Vec<f32> = ratios.into_iter().flatten().collect();
        if !ratios.is_empty() {
            let middle = ratios.len() / 2;
            let ratio = *ratios.select_nth_unstable_by(middle, f32::total_cmp).1;
            let ratio = ratio.clamp(1.0 / BRACKET_OFF, BRACKET_OFF);
            for value in &mut other.light.data {
                *value *= ratio;
            }
        }

        let (a, b) = (&self.light.data, &other.light.data);
        let other = &*other;
        let share_of = |tile| {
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
                    for ((sum, pairs), frame) in uneven.iter_mut().zip([self, other]) {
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
        };
        let mut rough = vec![0.0; across * down];
        each(rough.chunks_mut(across).enumerate(), |(row, shares)| {
            for (column, share) in shares.iter_mut().enumerate() {
                *share = share_of(tile_at(row * across + column));
            }
        });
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

/// Samples `by` further along a row than the nearest one it has: that one.
fn held_to(index: isize, length: usize) -> usize {
    index.clamp(0, length as isize - 1) as usize
}

/// `row` moved by `by`: each of `out` is the one that far along from it, and
/// past the ends the one `outside` says, of an index and the row's length.
fn moved<T: Copy>(row: &[T], by: i32, outside: impl Fn(isize, usize) -> usize, out: &mut [T]) {
    let (length, by) = (row.len() as isize, by as isize);
    // Of `out`, what lies inside the row.
    let end = (length - by).clamp(0, out.len() as isize);
    let start = (-by).clamp(0, end);
    let from = (start + by).max(0) as usize;
    let (start, end) = (start as usize, end as usize);
    if start < end {
        out[start..end].copy_from_slice(&row[from..from + end - start]);
    }
    for x in (0..start).chain(end..out.len()) {
        out[x] = row[outside(x as isize + by, row.len())];
    }
}

/// Malvar-He-Cutler demosaicing of a linear mosaic whose cells are laid
/// out in one way, a piece of a row at a time.
struct Demosaic<'a> {
    mosaic: &'a Plane,
    colour_of: [[usize; 2]; 2],
    /// The row of the cell red is on.
    red_row: usize,
}

impl<'a> Demosaic<'a> {
    /// Of a `mosaic` with cells laid out as `cell` (red, two greens, blue).
    fn new(mosaic: &'a Plane, cell: [(usize, usize); 4]) -> Self {
        let mut colour_of = [[1usize; 2]; 2];
        colour_of[cell[0].1][cell[0].0] = 0;
        colour_of[cell[3].1][cell[3].0] = 2;
        Self {
            mosaic,
            colour_of,
            red_row: cell[0].1,
        }
    }

    /// The colours of row `y` from column `left` on, as many as fit `out`.
    fn row(&self, y: usize, left: usize, out: &mut [[f32; 3]]) {
        let (width, height) = (self.mosaic.width, self.mosaic.height);
        let rows: [&[f32]; 5] = std::array::from_fn(|tap| {
            let y = fold(y as isize + tap as isize - 2, height);
            &self.mosaic.data[y * width..][..width]
        });
        // Two samples to either side, folded back at the edges only.
        let right = left + out.len();
        let start = left.max(2).min(right) - left;
        let end = right.min(width.saturating_sub(2)).max(left + start) - left;
        for x in (0..start).chain(end..out.len()) {
            let columns: [usize; 5] =
                std::array::from_fn(|tap| fold((left + x) as isize + tap as isize - 2, width));
            let taps = rows.map(|row| columns.map(|column| row[column]));
            out[x] = self.colour(y, left + x, &taps);
        }
        if start < end {
            let windows = rows.map(|row| &row[left + start - 2..left + end + 2]);
            for (x, out) in out[start..end].iter_mut().enumerate() {
                let taps = windows.map(|row| *row[x..].first_chunk::<5>().unwrap());
                *out = self.colour(y, left + start + x, &taps);
            }
        }
    }

    /// The colour at (`x`, `y`), from the samples two around it.
    #[inline(always)]
    fn colour(&self, y: usize, x: usize, taps: &[[f32; 5]; 5]) -> [f32; 3] {
        let p = |dx: usize, dy: usize| taps[dy][dx];
        let c = p(2, 2);
        let cross = p(2, 1) + p(2, 3) + p(1, 2) + p(3, 2);
        let far = p(2, 0) + p(2, 4) + p(0, 2) + p(4, 2);
        let diagonal = p(1, 1) + p(3, 1) + p(1, 3) + p(3, 3);
        let across = p(1, 2) + p(3, 2);
        let down = p(2, 1) + p(2, 3);
        let far_across = p(0, 2) + p(4, 2);
        let far_down = p(2, 0) + p(2, 4);
        match self.colour_of[y % 2][x % 2] {
            colour @ (0 | 2) => {
                let green = (4.0 * c + 2.0 * cross - far) / 8.0;
                let other = (6.0 * c + 2.0 * diagonal - 1.5 * far) / 8.0;
                if colour == 0 {
                    [c, green, other]
                } else {
                    [other, green, c]
                }
            }
            _ => {
                // Green: the colour of the row's neighbours, and the
                // colour of the column's.
                let by_row =
                    (5.0 * c + 4.0 * across - diagonal - far_across + 0.5 * far_down) / 8.0;
                let by_column =
                    (5.0 * c + 4.0 * down - diagonal - far_down + 0.5 * far_across) / 8.0;
                if y % 2 == self.red_row {
                    [by_row, c, by_column]
                } else {
                    [by_column, c, by_row]
                }
            }
        }
    }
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
    let reference = pyramid(guide(&first.0, kept_at, camera.black), levels);
    // The first frame's green is needed again right away; the middle group's
    // would only take room until then.
    let mut first = (chosen == 0).then_some(first);
    let mut kept = Vec::new();

    for (nth, group) in groups.into_iter().enumerate() {
        let exposure = group.exposure;
        let mut sum = Plane::new(width, height);
        let mut taken = vec![0f32; cells_x * cells_y];
        let mut clipped = vec![false; cells_x * cells_y];
        for (index, frame) in group.frames.into_iter().enumerate() {
            let seen = first
                .take()
                .unwrap_or_else(|| green(&frame, stride, camera));
            let (dx, dy) = if (nth, index) == (chosen, 0) {
                (0, 0)
            } else {
                align(
                    &reference,
                    &pyramid(guide(&seen.0, exposure, camera.black), levels),
                )
            };
            let mut other = Still::of(&seen, exposure, (dx, dy));
            let shares = still.shares(&mut other);
            if index == 0 {
                still.fill(&other);
            }
            drop(other);
            let clip = seen.1;
            let bands = sum.data.chunks_mut(2 * BAND * width);
            let bands = bands.zip(taken.chunks_mut(BAND * cells_x));
            let bands = bands.zip(clipped.chunks_mut(BAND * cells_x)).enumerate();
            each(bands, |(nth, ((sum, taken), clipped))| {
                let mut share = vec![1f32; cells_x];
                let mut clips = vec![false; cells_x];
                let mut samples = vec![0u16; width];
                let mut laid = vec![0u16; width];
                let lines = taken.chunks_mut(cells_x).zip(clipped.chunks_mut(cells_x));
                for (y, ((taken, clipped), sum)) in lines.zip(sum.chunks_mut(2 * width)).enumerate()
                {
                    let y = nth * BAND + y;
                    if let Some(shares) = &shares {
                        shares.row(y, &mut share);
                    }
                    let sy = (y as i32 + dy).clamp(0, cells_y as i32 - 1) as usize;
                    moved(&clip[sy * cells_x..][..cells_x], dx, held_to, &mut clips);
                    for ((clipped, &clip), &share) in clipped.iter_mut().zip(&clips).zip(&share) {
                        *clipped |= (share > 0.0) & clip;
                    }
                    for (taken, &share) in taken.iter_mut().zip(&share) {
                        *taken += share;
                    }
                    for (y, out) in (2 * y..).zip(sum.chunks_mut(width)) {
                        let sy = fold(y as isize + 2 * dy as isize, height);
                        camera.samples(&frame[sy * stride..][..stride], &mut samples);
                        moved(&samples, 2 * dx, fold, &mut laid);
                        let pairs = out.as_chunks_mut::<2>().0.iter_mut();
                        for ((out, laid), &share) in pairs.zip(laid.as_chunks::<2>().0).zip(&share)
                        {
                            // A share of nothing adds nothing.
                            out[0] += share * (f32::from(laid[0]) - camera.black);
                            out[1] += share * (f32::from(laid[1]) - camera.black);
                        }
                    }
                }
            });
            if (nth, index) == (chosen, 0) {
                kept = frame;
            }
        }
        let bands = numerator.data.chunks_mut(2 * BAND * width);
        let bands = bands.zip(weights.chunks_mut(BAND * cells_x)).enumerate();
        each(bands, |(nth, (numerator, weights))| {
            let first = nth * BAND;
            for (y, out) in numerator.chunks_mut(width).enumerate() {
                let sum = &sum.data[(2 * first + y) * width..][..width];
                let clipped = &clipped[(first + y / 2) * cells_x..][..cells_x];
                let pairs = out.as_chunks_mut::<2>().0.iter_mut();
                for ((out, sum), &clip) in pairs.zip(sum.as_chunks::<2>().0).zip(clipped) {
                    if !clip {
                        out[0] += sum[0];
                        out[1] += sum[1];
                    }
                }
            }
            let cells = first * cells_x..;
            let seen = taken[cells.clone()].iter().zip(&clipped[cells]);
            for (weight, (&taken, &clip)) in weights.iter_mut().zip(seen) {
                if !clip {
                    *weight += taken * exposure;
                }
            }
        });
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
    let bands = numerator.data.chunks_mut(2 * BAND * width).enumerate();
    each(bands, |(nth, rows)| {
        let mut shader = Shader::new(cells_x);
        for (y, row) in rows.chunks_mut(width).enumerate() {
            let y = 2 * BAND * nth + y;
            if y % 2 == 0 {
                shader.row(&rendering.shading, y / 2, cells_y);
            }
            let weights = &weights[y / 2 * cells_x..][..cells_x];
            let [even, odd] = channel_of[y % 2];
            for (x, (pair, &weight)) in row
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(weights)
                .enumerate()
            {
                *pair = if weight > 0.0 {
                    let gains = shader.at(x);
                    [
                        pair[0] / weight * gains[even],
                        pair[1] / weight * gains[odd],
                    ]
                } else {
                    [level; 2]
                };
            }
        }
    });
    drop(weights);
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
    let demosaic = Demosaic::new(&numerator, cell);
    let bands = pixels.chunks_mut(PHOTO_BAND * out_width * 3).enumerate();
    each(bands, |(nth, pixels)| {
        let top = nth * PHOTO_BAND;
        // The part of the frame that these rows of the photo show.
        let shown = top..top + pixels.len() / (out_width * 3);
        let (columns, rows) = shown_in(shown, width, height, camera.rotation);
        let mut colours = vec![[0f32; 3]; columns.len()];
        for y in rows {
            demosaic.row(y, columns.start, &mut colours);
            for (x, colour) in columns.clone().zip(&colours) {
                let [r, g, b] = [colour[0] * wr, colour[1] * wg, colour[2] * wb]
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
                let pixel = ((oy - top) * out_width + ox) * 3;
                pixels[pixel..pixel + 3].copy_from_slice(&tone.display(colour));
            }
        }
    });
    drop(numerator);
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
        "braun: {} photo ({out_width}x{out_height}) from {} frames: merged {:.2} s, done {:.2} s",
        camera.name,
        frames,
        merged.as_secs_f32(),
        started.elapsed().as_secs_f32()
    );
    Ok(())
}

/// The columns and rows of a `width` x `height` frame that the rows `shown` of
/// it lie in once it is turned `rotation` degrees clockwise.
fn shown_in(
    shown: Range<usize>,
    width: usize,
    height: usize,
    rotation: u32,
) -> (Range<usize>, Range<usize>) {
    match rotation {
        90 => (shown, 0..height),
        180 => (0..width, height - shown.end..height - shown.start),
        270 => (width - shown.end..width - shown.start, 0..height),
        _ => (0..width, shown),
    }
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
    use crate::bands::tests::THREADS;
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
    fn a_row_is_moved_as_each_of_its_samples_is() {
        let row: Vec<u16> = (0..40).collect();
        let outside: [fn(isize, usize) -> usize; 2] = [fold, held_to];
        for outside in outside {
            for by in -50..=50 {
                let mut laid = vec![0; row.len()];
                moved(&row, by, outside, &mut laid);
                for (x, &got) in laid.iter().enumerate() {
                    assert_eq!(
                        got,
                        row[outside(x as isize + by as isize, row.len())],
                        "{x} {by}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_logarithms_taken_once_are_the_same() {
        for (black, exposure) in [
            (64.0f32, 2.0f32),
            (63.7, 1234.5),
            (0.0, 0.0625),
            (256.0, 9e4),
        ] {
            let greens = plane(91, 90, |x, y| ((y * 91 + x) as f32) * 0.5 - black);
            let logs = guide(&greens, exposure, black);
            for (&green, &log) in greens.data.iter().zip(&logs.data) {
                assert_eq!(log, (1.0 + green.max(0.0) / exposure * 1e4).ln());
            }
        }
    }

    /// Whatever cores there are, a photo is the same to the last bit.
    #[test]
    fn a_photo_does_not_depend_on_the_threads() {
        // Not a whole number of bands or tiles.
        let camera = camera(214, 150);
        let merged = [1, 2, 7].map(|threads| {
            THREADS.set(Some(threads));
            let frames = burst(&camera, |frame, x, y| match x / 32 {
                at if at == frame / 3 => 700.0,
                _ => wall(x + 2 * (frame % 3), y),
            });
            let merged = merge(frames, &camera, 214 * 2, [1.9, 1.0, 1.6]);
            let bits = merged.light.data.iter().chain(&merged.weights);
            bits.map(|value| value.to_bits()).collect::<Vec<_>>()
        });
        THREADS.set(None);
        assert!(merged[0] == merged[1] && merged[0] == merged[2]);
    }

    #[test]
    fn colours_are_the_same_in_pieces_and_right_at_the_edges() {
        let cell = camera(W as u32, H as u32).bayer.cell();
        // Light of one colour is that colour everywhere, up to the edges.
        let colour = [0.75f32, 0.5, 0.25];
        let mut channel = [[1; 2]; 2];
        channel[cell[0].1][cell[0].0] = 0;
        channel[cell[3].1][cell[3].0] = 2;
        let flat = plane(20, 12, |x, y| colour[channel[y % 2][x % 2]]);
        let mut row = vec![[0.0; 3]; 20];
        for y in 0..12 {
            Demosaic::new(&flat, cell).row(y, 0, &mut row);
            assert!(row.iter().all(|&got| got == colour), "{y}: {row:?}");
        }
        let mosaic = plane(20, 12, |x, y| noise(5, x, y));
        let demosaic = Demosaic::new(&mosaic, cell);
        for y in 0..12 {
            demosaic.row(y, 0, &mut row);
            for (left, right) in [(0, 1), (1, 3), (2, 18), (5, 9), (17, 20), (19, 20)] {
                let mut piece = vec![[0.0; 3]; right - left];
                demosaic.row(y, left, &mut piece);
                assert_eq!(piece, row[left..right]);
            }
        }
    }

    #[test]
    fn a_band_of_the_photo_shows_its_part_of_the_frame() {
        for rotation in [0, 90, 180, 270] {
            let (width, height) = turned(30, 20, rotation);
            let mut seen = vec![0; width * height];
            for top in (0..height).step_by(8) {
                let shown = top..(top + 8).min(height);
                let (columns, rows) = shown_in(shown.clone(), 30, 20, rotation);
                for (x, y) in rows.flat_map(|y| columns.clone().map(move |x| (x, y))) {
                    let (ox, oy) = place(x, y, 30, 20, rotation, false);
                    assert!(shown.contains(&oy));
                    seen[oy * width + ox] += 1;
                }
            }
            assert!(seen.iter().all(|&times| times == 1), "{rotation}");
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

    /// Not a test but a measurement: a photo at a phone's full size, handheld,
    /// with something moving and lights that clip.
    /// `cargo test --release -- --ignored --nocapture how_long`, with a folder
    /// in `BRAUN_PHOTOS` to keep the photos in and the threads to use in
    /// `BRAUN_THREADS`: the photos have to stay the same,
    /// byte for byte, when only the speed changes.
    #[test]
    #[ignore = "a measurement"]
    fn how_long_a_photo_takes() {
        let folder = std::env::var_os("BRAUN_PHOTOS").map(std::path::PathBuf::from);
        let threads = std::env::var("BRAUN_THREADS").ok();
        THREADS.set(threads.and_then(|threads| threads.parse().ok()));
        let shoot = |name: &str, camera: &Camera, zoom: f32, size, times: usize| {
            let light = |frame: usize, x: usize, y: usize| {
                let (x, y) = (x + 2 * (frame % 5), y + 4 * (frame / 3));
                match (x / 64, y / 64) {
                    (3, 2) => 3000.0,
                    (from, 4) if from == 2 + frame / 4 => 500.0,
                    _ => wall(x, y),
                }
            };
            let groups = burst(camera, light);
            let copy = |groups: &[Group]| {
                let copied = groups.iter().map(|group| Group {
                    exposure: group.exposure,
                    frames: group.frames.clone(),
                });
                copied.collect::<Vec<_>>()
            };
            let stride = camera.width as usize * 2;
            // Rounding shows here first.
            let merged = merge(copy(&groups), camera, stride, [1.9, 1.0, 1.6]);
            let bits = merged.light.data.iter().chain(&merged.weights);
            let sum = bits.fold(0u64, |sum, value| {
                (sum ^ value.to_bits() as u64)
                    .wrapping_mul(0x100_0000_01b3)
                    .rotate_left(5)
            });
            eprintln!("{name}: {sum:016x}");
            for _ in 0..times {
                let path = folder
                    .as_ref()
                    .map(|folder| folder.join(format!("{name}.jpg")));
                let path = path.unwrap_or_else(|| "/dev/null".into());
                let rendering = Rendering {
                    wb: [1.9, 1.0, 1.6],
                    ..Rendering::neutral(&camera.colour)
                };
                let file = File::create(path).unwrap();
                develop(
                    copy(&groups),
                    camera,
                    stride,
                    1.0,
                    1.7,
                    zoom,
                    size,
                    &rendering,
                    file,
                )
                .unwrap();
            }
        };
        for rotation in [0, 90, 180, 270] {
            let mut camera = camera(W as u32, H as u32);
            camera.rotation = rotation;
            shoot(&format!("small-{rotation}"), &camera, 1.0, None, 1);
            shoot(
                &format!("part-{rotation}"),
                &camera,
                1.7,
                Some((320, 200)),
                1,
            );
        }
        // Not a whole number of tiles, blocks or bands.
        shoot("odd", &camera(650, 486), 1.0, None, 1);
        let mut camera = camera(4080, 3072);
        camera.rotation = 90;
        shoot("whole", &camera, 1.0, None, 3);
    }
}
