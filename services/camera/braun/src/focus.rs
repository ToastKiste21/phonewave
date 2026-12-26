//! Focus by contrast: the lens moves, the preview's sharpness is measured, and
//! the lens goes back to the sharpest position. A search over the whole travel
//! runs when the camera opens and on a focus request; afterwards the picture is
//! watched, and once it shows something else, or has gone soft, a shorter climb
//! from where the lens stands follows. Only decisions are made here: the
//! session hands in the frames and moves the lens.

use std::ops::RangeInclusive;

/// Steps of the whole search over the travel.
const STEPS: u32 = 12;
/// Steps the best one is divided into afterwards.
const FINE: u32 = 3;
/// Frames that pass unmeasured after a move: the one being exposed is soft.
const WAIT: usize = 1;
/// And after a move over more than two steps, which takes the motor longer.
const WAIT_FAR: usize = 2;
/// Sharpest over softest below this is noise, not an edge coming into focus.
const EDGE: f32 = 1.15;
/// A climb goes on until the sharpness is this much below its best.
const OVER_THE_TOP: f32 = 0.85;
/// Frames auto exposure may take to come to rest before the first search.
const REST_AT_MOST: usize = 24;
/// Frames without an exposure change that count as rest.
const REST: usize = 4;
/// Frames the picture to compare with is averaged over.
const REFERENCE: usize = 5;
/// How far the picture's coarse brightness pattern moves, as a share of its
/// mean, for it to show something else; and at most between two frames of a
/// phone held still.
const CHANGED: f32 = 0.10;
const STILL: f32 = 0.025;
/// Sharpness against the reference that means the subject left the focus.
const SOFTER: f32 = 0.6;
const SHARPER: f32 = 1.9;
/// Frames a change has to last, and frames the phone has to be still after it.
/// A picture that never comes to rest is focused after `RESTLESS`.
const LASTS: usize = 5;
const RESTLESS: usize = 45;
/// While recording, a search shows in the video: only a longer change counts.
const LASTS_RECORDING: usize = 15;
/// Frames between two climbs, doubled up to `PAUSE_MOST` while they find the
/// lens where it was.
const PAUSE: usize = 20;
const PAUSE_MOST: usize = 160;

/// The coarse brightness pattern: cells across and down.
const ACROSS: usize = 8;
const DOWN: usize = 8;
type Pattern = [f32; ACROSS * DOWN];

/// A preview frame, as far as focus is concerned.
pub struct View<'a> {
    pub bgra: &'a [u8],
    pub width: usize,
    pub height: usize,
}

/// How a search picks its next position.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    /// Every step of the travel.
    Whole,
    /// Uphill from where the lens is; true once it has turned round.
    Climb { up: bool, turned: bool },
    /// Around the best position.
    Fine,
}

#[derive(Debug, Clone)]
struct Search {
    way: Way,
    /// Positions still to measure, the next one last.
    ahead: Vec<u32>,
    /// Where the lens stands, to be measured after `wait` more frames.
    at: u32,
    wait: usize,
    scores: Vec<(u32, f32)>,
    /// Where the lens was before.
    before: u32,
}

#[derive(Debug, Clone)]
struct Watch {
    frames: usize,
    /// Frames the exposure took to come to rest before.
    unrest: usize,
    score: f32,
    pattern: Pattern,
    last: Option<Pattern>,
    changed: usize,
    still: usize,
}

#[derive(Debug, Clone)]
enum Phase {
    /// Auto exposure comes to rest first: frames so far, and quiet ones.
    Rest(usize, usize),
    Search(Search),
    Watch(Box<Watch>),
}

pub struct Focus {
    travel: RangeInclusive<u32>,
    step: u32,
    /// Where the lens rests when nothing in the picture can be focused on.
    start: u32,
    at: u32,
    point: (f32, f32),
    phase: Phase,
    pause: usize,
    /// No search has found an edge yet.
    lost: bool,
    /// The last search, for the log.
    scores: Vec<(u32, f32)>,
}

impl Focus {
    pub fn new(travel: RangeInclusive<u32>, start: u32) -> Self {
        let step = ((travel.end() - travel.start()) / STEPS).max(1);
        Self {
            travel,
            step,
            start,
            at: start,
            point: (0.5, 0.5),
            phase: Phase::Rest(0, 0),
            pause: PAUSE,
            lost: true,
            scores: Vec::new(),
        }
    }

    /// Focuses on this point of the preview, until it shows something else.
    /// Its light is metered too, so the search waits for the exposure to
    /// rest: otherwise that would change afterwards and look like another
    /// picture.
    pub fn aim(&mut self, x: f32, y: f32) {
        self.point = (x, y);
        self.pause = PAUSE;
        self.phase = Phase::Rest(0, 0);
    }

    /// The picture is not in focus yet: a photo should wait.
    pub fn searching(&self) -> bool {
        !matches!(self.phase, Phase::Watch(_))
    }

    /// Frames are being compared: the exposure must stay as it is.
    pub fn measuring(&self) -> bool {
        matches!(self.phase, Phase::Search(_))
    }

    /// A photo is asked for. If the picture has changed since it was focused,
    /// this does not wait for the phone to be still: returns where the lens
    /// goes.
    pub fn hurry(&mut self) -> Option<u32> {
        match &self.phase {
            Phase::Watch(watch) if watch.changed > 0 => Some(self.climb()),
            _ => None,
        }
    }

    /// The picture has shown something else for a while. Shorter may be only
    /// the finger on the shutter.
    pub fn elsewhere(&self) -> bool {
        matches!(&self.phase, Phase::Watch(watch) if watch.changed >= LASTS)
    }

    /// The light or the exposure is about to be another. What a search has
    /// measured so far cannot be compared with what comes: it starts again
    /// once the exposure rests. Returns where the lens goes until then.
    pub fn restart(&mut self) -> Option<u32> {
        let back = match &self.phase {
            Phase::Watch(_) => return None,
            Phase::Rest(..) => None,
            Phase::Search(search) => Some(search.before),
        };
        self.phase = Phase::Rest(0, 0);
        self.at = back.unwrap_or(self.at);
        back
    }

    /// What the search that just ended measured, and where the lens went.
    pub fn found(&self) -> Option<String> {
        let Phase::Watch(_) = self.phase else {
            return None;
        };
        let mut scores = self.scores.clone();
        scores.sort_unstable_by_key(|score| score.0);
        let scores: Vec<String> = scores
            .iter()
            .map(|(at, score)| format!("{at}={score:.2}"))
            .collect();
        Some(format!("at {}: {}", self.at, scores.join(" ")))
    }

    /// Frames were taken with another exposure: they say nothing about the
    /// picture. Returns where the lens has to go, if anywhere.
    pub fn interrupted(&mut self) -> Option<u32> {
        if let Phase::Watch(watch) = &mut self.phase {
            watch.last = None;
            watch.changed = 0;
            watch.still = 0;
        }
        self.restart()
    }

    /// Looks at the next frame. `exposing` says the exposure was changed for
    /// it or just before. Returns where the lens has to go, if anywhere.
    pub fn frame(&mut self, view: &View, exposing: bool, recording: bool) -> Option<u32> {
        match &mut self.phase {
            Phase::Rest(frames, quiet) => {
                *frames += 1;
                *quiet = if exposing { 0 } else { *quiet + 1 };
                (*quiet >= REST || *frames >= REST_AT_MOST).then(|| self.whole())
            }
            Phase::Search(search) => {
                if search.wait > 0 {
                    search.wait -= 1;
                    return None;
                }
                let score = sharpness(view, self.point.0, self.point.1);
                self.measured(score, recording)
            }
            Phase::Watch(_) => {
                let score = sharpness(view, self.point.0, self.point.1);
                self.watch(score, pattern(view), exposing, recording)
            }
        }
    }

    fn go(&mut self, way: Way, mut ahead: Vec<u32>, scores: Vec<(u32, f32)>, before: u32) -> u32 {
        let at = ahead.pop().unwrap_or(self.at);
        self.phase = Phase::Search(Search {
            way,
            ahead,
            at,
            wait: wait(self.at, at, self.step),
            scores,
            before,
        });
        self.at = at;
        at
    }

    fn whole(&mut self) -> u32 {
        let (from, to) = (*self.travel.start(), *self.travel.end());
        let mut ahead: Vec<u32> = (from..=to).step_by(self.step as usize).collect();
        if ahead.last() != Some(&to) {
            ahead.push(to);
        }
        // The next is last: from the end that is nearer.
        if self.at - from <= to - self.at {
            ahead.reverse();
        }
        let before = self.at;
        self.go(Way::Whole, ahead, Vec::new(), before)
    }

    fn climb(&mut self) -> u32 {
        // Toward the longer way first; the first measurement is where it is.
        let up = self.at - self.travel.start() <= self.travel.end() - self.at;
        let before = self.at;
        self.go(
            Way::Climb { up, turned: false },
            vec![self.at],
            Vec::new(),
            before,
        )
    }

    fn measured(&mut self, score: f32, recording: bool) -> Option<u32> {
        let Phase::Search(search) = &mut self.phase else {
            return None;
        };
        search.scores.push((search.at, score));
        if let Some(next) = search.ahead.pop() {
            search.wait = wait(search.at, next, self.step);
            search.at = next;
            self.at = next;
            return Some(next);
        }
        let (way, before) = (search.way, search.before);
        let scores = std::mem::take(&mut search.scores);
        let best = peak(&scores);
        if let Way::Climb { up, turned } = way {
            let here = *scores.last().unwrap_or(&best);
            let step = |from: u32, up: bool| {
                let next = if up {
                    (from + self.step).min(*self.travel.end())
                } else {
                    from.saturating_sub(self.step).max(*self.travel.start())
                };
                (next != from).then_some(next)
            };
            let over = here.1 < best.1 * OVER_THE_TOP;
            if !over && let Some(next) = step(here.0, up) {
                return Some(self.go(way, vec![next], scores, before));
            }
            // Over the top or at the end: the other side, unless uphill was
            // this way.
            if !turned
                && best.0 == before
                && let Some(next) = step(before, !up)
            {
                let back = Way::Climb {
                    up: !up,
                    turned: true,
                };
                return Some(self.go(back, vec![next], scores, before));
            }
        }
        self.scores.clone_from(&scores);
        let softest = scores.iter().map(|&(_, s)| s).fold(f32::MAX, f32::min);
        match way {
            Way::Fine => {}
            _ if best.1 >= softest * EDGE => {
                let fine = (self.step / FINE).max(1);
                let ahead: Vec<u32> = (1..FINE)
                    .flat_map(|n| [best.0.checked_sub(n * fine), Some(best.0 + n * fine)])
                    .flatten()
                    .filter(|at| self.travel.contains(at))
                    .collect();
                let mut ahead: Vec<u32> = ahead
                    .into_iter()
                    .filter(|at| !scores.iter().any(|(have, _)| have == at))
                    .collect();
                ahead.sort_unstable_by(|a, b| b.cmp(a));
                if !ahead.is_empty() {
                    return Some(self.go(Way::Fine, ahead, scores, before));
                }
            }
            // Nothing to climb: look everywhere, but not in a video.
            Way::Climb { .. } if !recording => return Some(self.whole()),
            // Nothing to focus on at all.
            _ => {
                let rest = if self.lost { self.start } else { before };
                return Some(self.done(rest, before));
            }
        }
        self.lost = false;
        let at = between(&scores, best);
        Some(self.done(at, before))
    }

    fn done(&mut self, at: u32, before: u32) -> u32 {
        // Found where it was: whatever keeps changing, it is not the distance.
        self.pause = if at.abs_diff(before) <= self.step / 2 {
            (self.pause * 2).min(PAUSE_MOST)
        } else {
            PAUSE
        };
        self.phase = Phase::Watch(Box::new(Watch {
            frames: 0,
            unrest: 0,
            score: 0.0,
            pattern: [0.0; ACROSS * DOWN],
            last: None,
            changed: 0,
            still: 0,
        }));
        self.at = at.clamp(*self.travel.start(), *self.travel.end());
        self.at
    }

    fn watch(
        &mut self,
        score: f32,
        pattern: Pattern,
        exposing: bool,
        recording: bool,
    ) -> Option<u32> {
        let Phase::Watch(watch) = &mut self.phase else {
            return None;
        };
        watch.frames += 1;
        // The picture to compare with is one at rest.
        if exposing && watch.frames <= WAIT_FAR + REFERENCE && watch.unrest < REST_AT_MOST {
            watch.unrest += watch.frames;
            watch.frames = 0;
            watch.score = 0.0;
            watch.pattern = [0.0; ACROSS * DOWN];
            return None;
        }
        if watch.frames <= WAIT_FAR {
            return None;
        }
        if watch.frames <= WAIT_FAR + REFERENCE {
            watch.score += score / REFERENCE as f32;
            for (sum, now) in watch.pattern.iter_mut().zip(&pattern) {
                *sum += now / REFERENCE as f32;
            }
            return None;
        }
        let moved = watch.last.map_or(f32::MAX, |last| apart(&last, &pattern));
        watch.last = Some(pattern);
        let other = apart(&watch.pattern, &pattern) > CHANGED
            || score < watch.score * SOFTER
            || score > watch.score * SHARPER;
        watch.changed = if other { watch.changed + 1 } else { 0 };
        watch.still = if moved < STILL && !exposing {
            watch.still + 1
        } else {
            0
        };
        let lasts = if recording { LASTS_RECORDING } else { LASTS };
        let due = watch.changed >= lasts && (watch.still >= LASTS || watch.changed >= RESTLESS);
        if !due || watch.frames < self.pause {
            return None;
        }
        // What was tapped is gone: back to the middle.
        self.point = (0.5, 0.5);
        Some(self.climb())
    }
}

fn wait(from: u32, to: u32, step: u32) -> usize {
    if from.abs_diff(to) > 2 * step {
        WAIT_FAR
    } else {
        WAIT
    }
}

fn peak(scores: &[(u32, f32)]) -> (u32, f32) {
    let first = scores.first().copied().unwrap_or((0, 0.0));
    scores
        .iter()
        .fold(first, |a, &b| if b.1 > a.1 { b } else { a })
}

/// The top of the parabola through the best position and its neighbours.
fn between(scores: &[(u32, f32)], best: (u32, f32)) -> u32 {
    let below = scores.iter().filter(|s| s.0 < best.0).max_by_key(|s| s.0);
    let above = scores.iter().filter(|s| s.0 > best.0).min_by_key(|s| s.0);
    let (Some(a), Some(c)) = (below, above) else {
        return best.0;
    };
    let (left, right) = ((best.0 - a.0) as f32, (c.0 - best.0) as f32);
    let (down, up) = ((best.1 - a.1) / left, (best.1 - c.1) / right);
    if down + up <= 0.0 {
        return best.0;
    }
    let shift = (down * right - up * left) / (2.0 * (down + up));
    (best.0 as f32 + shift.clamp(-left, right)).round() as u32
}

/// Pixels across and down a block of the sharpness measure. Smaller ones see a
/// dark room's noise instead of its edges.
const BLOCK: usize = 4;

/// How sharp the preview is around (`x`, `y`), 0 to 1 across it: the gradient
/// between blocks of green over their mean, so exposure changes do not move it.
fn sharpness(view: &View, x: f32, y: f32) -> f32 {
    let (width, height) = (view.width, view.height);
    let cells = width.min(height) / 4 / BLOCK;
    let size = cells * BLOCK;
    if cells < 2 {
        return 0.0;
    }
    let corner = |at: f32, across: usize| {
        ((at * across as f32) as usize)
            .saturating_sub(size / 2)
            .min(across - size)
    };
    let (left, top) = (corner(x, width), corner(y, height));
    let mut above = vec![0u32; cells];
    let mut row = vec![0u32; cells];
    let (mut gradient, mut sum) = (0f64, 0f64);
    for down in 0..cells {
        row.fill(0);
        for y in top + down * BLOCK..top + (down + 1) * BLOCK {
            let line = &view.bgra[(y * width + left) * 4..][..size * 4];
            for (cell, pixels) in row.iter_mut().zip(line.as_chunks::<{ BLOCK * 4 }>().0) {
                *cell += pixels
                    .iter()
                    .skip(1)
                    .step_by(4)
                    .map(|&g| g as u32)
                    .sum::<u32>();
            }
        }
        for across in 0..cells {
            let here = row[across] as f64;
            sum += here;
            if across > 0 {
                gradient += (here - row[across - 1] as f64).powi(2);
            }
            if down > 0 {
                gradient += (here - above[across] as f64).powi(2);
            }
        }
        std::mem::swap(&mut above, &mut row);
    }
    let count = (cells * cells) as f64;
    let mean = sum / count;
    (1e4 * gradient / count / (mean * mean).max(256.0)) as f32
}

/// The coarse brightness pattern over the preview's mean, from every fourth
/// pixel.
fn pattern(view: &View) -> Pattern {
    let mut cells = [0f32; ACROSS * DOWN];
    let (wide, high) = (view.width / ACROSS, view.height / DOWN);
    if wide < 4 || high < 4 {
        return cells;
    }
    for (index, cell) in cells.iter_mut().enumerate() {
        let (left, top) = (index % ACROSS * wide, index / ACROSS * high);
        let (mut sum, mut count) = (0u32, 0u32);
        for y in (top..top + high).step_by(4) {
            for x in (left..left + wide).step_by(4) {
                sum += view.bgra[(y * view.width + x) * 4 + 1] as u32;
                count += 1;
            }
        }
        *cell = sum as f32 / count as f32;
    }
    let mean = (cells.iter().sum::<f32>() / cells.len() as f32).max(4.0);
    cells.map(|cell| cell / mean)
}

fn apart(a: &Pattern, b: &Pattern) -> f32 {
    a.iter().zip(b).map(|(a, b)| (a - b).abs()).sum::<f32>() / a.len() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 160;
    const H: usize = 120;
    const FROM: u32 = 473;
    const TO: u32 = 758;

    /// A camera before a striped wall: the stripes blur with the lens's
    /// distance from `sharp`, the frame lags one move behind, and the sensor
    /// adds noise.
    struct Room {
        sharp: f32,
        contrast: f32,
        light: i32,
        noise: i32,
        shift: usize,
        lens: u32,
        seen: u32,
        seed: u32,
        moves: usize,
    }

    impl Room {
        fn new(sharp: f32) -> Self {
            Self {
                sharp,
                contrast: 60.0,
                light: 90,
                noise: 3,
                shift: 0,
                lens: 494,
                seen: 494,
                seed: 7,
                moves: 0,
            }
        }

        fn picture(&mut self) -> Vec<u8> {
            let off = (self.seen as f32 - self.sharp) / 40.0;
            let edge = self.contrast / (1.0 + off * off);
            let mut bgra = vec![0u8; W * H * 4];
            for y in 0..H {
                for x in 0..W {
                    self.seed = self.seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    let noise = (self.seed >> 16) as i32 % (2 * self.noise + 1) - self.noise;
                    let stripe = if ((x + y + self.shift) / 10).is_multiple_of(2) {
                        edge
                    } else {
                        -edge
                    };
                    let wide = if ((x + self.shift) / 40).is_multiple_of(2) {
                        25
                    } else {
                        0
                    };
                    let light = self.light + stripe as i32 + noise + wide;
                    bgra[(y * W + x) * 4 + 1] = light.clamp(0, 255) as u8;
                }
            }
            // The next frame was exposed while the lens went there.
            self.seen = self.lens;
            bgra
        }

        /// Frames until the lens rests, at most `most`.
        fn run(&mut self, focus: &mut Focus, most: usize, recording: bool) -> usize {
            for n in 0..most {
                self.step(focus, recording);
                if !focus.searching() {
                    return n;
                }
            }
            most
        }

        fn step(&mut self, focus: &mut Focus, recording: bool) {
            let bgra = self.picture();
            let view = View {
                bgra: &bgra,
                width: W,
                height: H,
            };
            if let Some(at) = focus.frame(&view, false, recording) {
                assert!((FROM..=TO).contains(&at), "{at}");
                self.lens = at;
                self.moves += 1;
            }
        }
    }

    fn near(room: &Room) -> bool {
        (room.lens as f32 - room.sharp).abs() <= 8.0
    }

    #[test]
    fn opening_finds_the_wall_wherever_it_is() {
        for sharp in [473.0, 480.0, 511.0, 600.0, 688.0, 745.0, 758.0] {
            let (mut room, mut focus) = (Room::new(sharp), Focus::new(FROM..=TO, 494));
            let frames = room.run(&mut focus, 100, false);
            assert!(frames < 50, "{sharp}: {frames} frames");
            assert!(near(&room), "{sharp}: {}", room.lens);
        }
    }

    #[test]
    fn a_dark_room_with_noise_is_still_focused() {
        let mut room = Room::new(640.0);
        (room.contrast, room.noise) = (14.0, 12);
        let mut focus = Focus::new(FROM..=TO, 494);
        room.run(&mut focus, 100, false);
        assert!((room.lens as f32 - 640.0).abs() <= 20.0, "{}", room.lens);
    }

    #[test]
    fn nothing_to_see_leaves_the_lens_at_its_start() {
        let mut room = Room::new(640.0);
        room.contrast = 0.0;
        let mut focus = Focus::new(FROM..=TO, 494);
        assert!(room.run(&mut focus, 100, false) < 50);
        assert_eq!(room.lens, 494);
    }

    #[test]
    fn a_still_picture_is_left_alone() {
        let (mut room, mut focus) = (Room::new(600.0), Focus::new(FROM..=TO, 494));
        room.run(&mut focus, 100, false);
        room.moves = 0;
        for _ in 0..600 {
            room.step(&mut focus, false);
        }
        assert_eq!(room.moves, 0);
    }

    #[test]
    fn another_distance_is_followed() {
        for (from, to) in [(520.0, 700.0), (700.0, 520.0), (600.0, 640.0)] {
            for recording in [false, true] {
                let (mut room, mut focus) = (Room::new(from), Focus::new(FROM..=TO, 494));
                room.run(&mut focus, 100, false);
                for _ in 0..30 {
                    room.step(&mut focus, recording);
                }
                (room.sharp, room.shift) = (to, 21);
                for _ in 0..120 {
                    room.step(&mut focus, recording);
                }
                assert!(
                    !focus.searching() && near(&room),
                    "{from} {to} {}",
                    room.lens
                );
            }
        }
    }

    #[test]
    fn a_photo_does_not_wait_for_a_still_phone() {
        let (mut room, mut focus) = (Room::new(520.0), Focus::new(FROM..=TO, 494));
        room.run(&mut focus, 100, false);
        for _ in 0..30 {
            room.step(&mut focus, false);
        }
        assert_eq!(focus.hurry(), None);
        (room.sharp, room.shift) = (640.0, 21);
        room.step(&mut focus, false);
        room.step(&mut focus, false);
        room.lens = focus.hurry().expect("the picture has changed");
        assert!(room.run(&mut focus, 100, false) < 40);
        assert!(near(&room), "{}", room.lens);
    }

    /// A photo is taken, or the flash's lamp lit, in the middle of a search:
    /// the frames after it are nearly black, or in another light.
    #[test]
    fn a_search_broken_off_starts_again() {
        for broken in [6, 12, 20, 30] {
            let (mut room, mut focus) = (Room::new(640.0), Focus::new(FROM..=TO, 494));
            for _ in 0..broken {
                room.step(&mut focus, false);
            }
            assert!(focus.measuring());
            room.lens = focus.interrupted().expect("the lens goes back");
            assert_eq!(room.lens, 494);
            assert!(focus.searching() && !focus.measuring());
            let (light, contrast) = (room.light, room.contrast);
            (room.light, room.contrast) = (4, 0.0);
            for _ in 0..3 {
                room.step(&mut focus, false);
            }
            (room.light, room.contrast) = (light, contrast);
            assert!(room.run(&mut focus, 100, false) < 50);
            assert!(near(&room), "{broken}: {}", room.lens);
            // At rest there is nothing to start again.
            assert_eq!(focus.interrupted(), None);
            assert!(!focus.searching());
        }
    }

    #[test]
    fn a_tap_searches_the_whole_travel() {
        let (mut room, mut focus) = (Room::new(520.0), Focus::new(FROM..=TO, 494));
        room.run(&mut focus, 100, false);
        room.sharp = 730.0;
        focus.aim(0.1, 0.9);
        room.run(&mut focus, 100, false);
        assert!(near(&room), "{}", room.lens);
    }

    /// The tapped spot is metered: the exposure moves before the search and,
    /// held during it, may move on after it. That is no other picture.
    #[test]
    fn the_exposure_a_tap_asks_for_does_not_undo_it() {
        let (mut room, mut focus) = (Room::new(520.0), Focus::new(FROM..=TO, 494));
        room.run(&mut focus, 100, false);
        room.light = 60;
        focus.aim(0.3, 0.6);
        assert!(focus.searching() && !focus.measuring());
        let mut searches = 0;
        for n in 0..300 {
            // Every third frame, until frame 90, unless frames are compared.
            let exposing = n % 3 == 0 && n < 90 && !focus.measuring();
            if exposing {
                room.light += 6;
            }
            let before = focus.measuring();
            let bgra = room.picture();
            let view = View {
                bgra: &bgra,
                width: W,
                height: H,
            };
            if let Some(at) = focus.frame(&view, exposing, false) {
                room.lens = at;
            }
            searches += usize::from(!before && focus.measuring());
        }
        assert_eq!((searches, focus.point), (1, (0.3, 0.6)));
        assert!(near(&room), "{}", room.lens);
    }

    #[test]
    fn a_flicker_at_the_same_distance_searches_ever_less() {
        let (mut room, mut focus) = (Room::new(600.0), Focus::new(FROM..=TO, 494));
        room.run(&mut focus, 100, false);
        let mut searches = 0;
        for n in 0..1800 {
            room.shift = if n / 30 % 2 == 0 { 0 } else { 21 };
            let before = focus.searching();
            room.step(&mut focus, false);
            searches += usize::from(!before && focus.searching());
        }
        assert!(searches <= 14, "{searches}");
    }

    #[test]
    fn a_travel_of_one_position_ends() {
        let mut room = Room::new(500.0);
        let mut focus = Focus::new(500..=500, 500);
        for _ in 0..100 {
            let bgra = room.picture();
            let view = View {
                bgra: &bgra,
                width: W,
                height: H,
            };
            focus.frame(&view, false, false);
        }
        assert!(!focus.searching());
    }
}
