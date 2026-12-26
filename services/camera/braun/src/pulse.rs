//! The burst of a flash photo in the LED's pulse, its strobe: many times
//! brighter than the lamp, for a third of a second. The lamp has metered the
//! scene by then; what the pulse adds to that is planned for, not metered.
//!
//! A frame counts only if every row of it was exposed within the pulse and
//! with its group's exposure. The frames' times say so, and since a pulse may
//! end early, their brightness has to agree, band by band.

use std::io;
use std::sync::LazyLock;

use crate::camera::{Camera, Pipeline};
use crate::device::Device;
use crate::isp::Exposure;
use crate::photo::Group;

/// How much brighter the pulse lights the scene than the lamp at its most:
/// opal's LED gets 1 A instead of 0.1 A, and gives less light per ampere the
/// more it gets. Too much here costs a little noise, too little the lights;
/// how bright the photo is shown is metered on its own frames.
const PULSE_OVER_LAMP: f32 = 8.0;
/// The most frames of each group. The second is exposed for the lights,
/// `SHORT` as long, as something near the phone needs.
const FRAMES: [usize; 2] = [4, 4];
const SHORT: f32 = 1.0 / 8.0;
/// Fewer frames than this of the first group are no photo.
const FEWEST: usize = 2;
/// The part of the pulse after which the second group is asked for, whether
/// the first one is full or not.
const SHIFT: f32 = 0.4;
/// Frame periods after which a frame surely has the exposure asked for.
const LANDS: f32 = 2.0;
/// Frame periods to wait for that before the pulse.
const PATIENCE: f32 = 10.0;
/// Rows are compared in this many bands, each exposed at a time of its own.
const BANDS: usize = 8;
/// A band this much darker than in the first group's brightest frame was not
/// lit all the time.
const LIT: f32 = 0.7;
/// Raw codes over black a band should have, to be judged at all.
const JUDGED: f32 = 6.0;
/// Where the lamp gave this share of the light, a pulse makes the picture at
/// least this much brighter.
const SHARE: f32 = 0.5;
const BRIGHTER: f32 = 1.3;

/// Say how each flash photo was lit (BRAUN_LOG_FLASH=1).
pub static LOG: LazyLock<bool> = LazyLock::new(|| std::env::var_os("BRAUN_LOG_FLASH").is_some());

/// Where the frames come from; the tests stand in for the device.
pub trait Source {
    fn expose(&mut self, exposure: Exposure) -> io::Result<()>;
    /// The next frame and the driver's time for it.
    fn frame(&mut self) -> io::Result<(u64, &[u8])>;
    /// Microseconds of the clock the frames' times are on.
    fn now(&self) -> u64;
}

impl Source for Device {
    fn expose(&mut self, exposure: Exposure) -> io::Result<()> {
        Device::expose(self, exposure.lines, exposure.gain)
    }

    fn frame(&mut self) -> io::Result<(u64, &[u8])> {
        Device::frame(self).map(|frame| (frame.time, frame.data))
    }

    fn now(&self) -> u64 {
        crate::record::now()
    }
}

/// How the groups are exposed.
pub struct Plan {
    long: Exposure,
    short: Exposure,
    /// The part of the light that is the lamp's.
    share: f32,
}

impl Plan {
    /// For a scene metered as `dark` without the lamp and as `lit` with it.
    pub fn new(dark: Exposure, lit: Exposure, camera: &Camera) -> Self {
        // A meter at its end says only that there is less light still.
        let end = 0.9 * Exposure::of(f32::MAX, camera).total(camera);
        let (dark, lit) = (dark.total(camera), lit.total(camera));
        let share = if dark >= end || lit >= end {
            1.0
        } else {
            (1.0 - lit / dark).clamp(0.0, 1.0)
        };
        let brighter = 1.0 + share * (PULSE_OVER_LAMP - 1.0);
        let long = Exposure::of(lit / brighter, camera);
        Self {
            long,
            short: Exposure::of(long.on_sensor(camera) * SHORT, camera),
            share,
        }
    }

    fn groups(&self) -> [Exposure; 2] {
        [self.long, self.short]
    }
}

/// How a camera's frames lie in time, microseconds.
struct Timing {
    period: u64,
    /// From a frame's first row to its last.
    readout: u64,
    /// From the first row to the time the driver gives the frame.
    stamp: u64,
}

impl Timing {
    fn of(camera: &Camera) -> Self {
        let period = (camera.max_lines as f32 * camera.line_us) as u64;
        let readout = ((camera.height as f32 * camera.line_us) as u64).min(period);
        Self {
            period,
            readout,
            stamp: match camera.pipeline {
                // CAMSV gives the frame's start, CAMSS the time it was done.
                Pipeline::MtkSeninf { .. } => 0,
                Pipeline::QcomCamss => readout,
            },
        }
    }

    fn periods(&self, count: f32) -> u64 {
        (self.period as f32 * count) as u64
    }
}

struct Frame {
    group: usize,
    data: Vec<u8>,
}

/// The frames of a pulse.
pub struct Taken {
    frames: Vec<Frame>,
    /// The bands of a frame in the lamp's light, exposed as the first group.
    lamp: [f32; BANDS],
}

/// Takes the frames of `plan`. `fire` starts the pulse and returns from when
/// until when it burns, or `None` if it does not: then so does this.
pub fn take<S: Source>(
    source: &mut S,
    camera: &Camera,
    stride: usize,
    plan: &Plan,
    fire: impl FnOnce(&mut S) -> Option<(u64, u64)>,
) -> io::Result<Option<Taken>> {
    let timing = Timing::of(camera);
    source.expose(plan.long)?;
    let set = source.now();
    // Frames that were waiting go by here too.
    let lamp = loop {
        let (time, data) = source.frame()?;
        if time.saturating_sub(timing.stamp) >= set + timing.periods(LANDS) {
            break bands(data, stride, camera);
        }
        if source.now() > set + timing.periods(PATIENCE) {
            return Ok(None);
        }
    };
    let Some((on, off)) = fire(source) else {
        return Ok(None);
    };
    let exposed = plan
        .groups()
        .map(|exposure| (exposure.lines as f32 * camera.line_us) as u64);
    let mut frames: Vec<Frame> = Vec::new();
    let mut counts = [0; 2];
    // When the second group was asked for: before the first control was
    // written, and after the last.
    let mut asked: Option<(u64, u64)> = None;
    while counts[1] < FRAMES[1] && source.now() < off + timing.periods(PATIENCE) {
        let (time, data) = source.frame()?;
        let start = time.saturating_sub(timing.stamp);
        if start + timing.readout > off {
            break;
        }
        let group = match asked {
            None => Some(0),
            Some((before, _)) if start <= before => Some(0),
            Some((_, after)) if start >= after + timing.periods(LANDS) => Some(1),
            Some(_) => None,
        };
        if let Some(group) = group
            && counts[group] < FRAMES[group]
            && start >= on + exposed[group]
        {
            if *LOG {
                eprintln!(
                    "braun: flash: frame of group {group} at {:.1} ms",
                    (start - on) as f32 / 1e3
                );
            }
            counts[group] += 1;
            frames.push(Frame {
                group,
                data: data.to_vec(),
            });
        }
        let shift = on + ((off - on) as f32 * SHIFT) as u64;
        if asked.is_none() && (counts[0] == FRAMES[0] || source.now() >= shift) {
            let before = source.now();
            source.expose(plan.short)?;
            asked = Some((before, source.now()));
        }
    }
    Ok(Some(Taken { frames, lamp }))
}

impl Taken {
    /// The groups of a photo, without the frames that were not lit all the
    /// time; `None` when too few are left.
    pub fn groups(self, camera: &Camera, stride: usize, plan: &Plan) -> Option<Vec<Group>> {
        let exposures = plan.groups().map(|exposure| exposure.on_sensor(camera));
        let light: Vec<[f32; BANDS]> = self
            .frames
            .iter()
            .map(|frame| {
                bands(&frame.data, stride, camera).map(|level| level / exposures[frame.group])
            })
            .collect();
        let first = || {
            self.frames
                .iter()
                .zip(&light)
                .filter(|(frame, _)| frame.group == 0)
                .map(|(_, light)| light)
        };
        if first().count() < FEWEST {
            eprintln!("braun: the flash's pulse was too short for a photo");
            return None;
        }
        // Lit all the time, a band is as bright as in the brightest frame.
        let full: [f32; BANDS] =
            std::array::from_fn(|band| first().map(|light| light[band]).fold(0.0, f32::max));
        let brighter = full.iter().sum::<f32>() * exposures[0]
            / self.lamp.iter().map(|level| level.max(0.1)).sum::<f32>();
        if *LOG {
            eprintln!(
                "braun: flash: exposed {:.0} and {:.0} us x gain, lamp's share {:.2}, {brighter:.2} times the lamp's picture: the pulse is {:.1} times the lamp ({PULSE_OVER_LAMP} planned)",
                exposures[0],
                exposures[1],
                plan.share,
                1.0 + (brighter - 1.0) / plan.share.max(0.01),
            );
        }
        if plan.share >= SHARE && brighter < BRIGHTER {
            eprintln!("braun: the flash's pulse gave no light");
            return None;
        }
        let mut groups = exposures.map(|exposure| Group {
            exposure,
            frames: Vec::new(),
        });
        let mut dropped = 0;
        for (frame, light) in self.frames.into_iter().zip(light) {
            let lit = light.iter().zip(full).all(|(&level, full)| {
                full * exposures[frame.group] < JUDGED || level >= LIT * full
            });
            if lit {
                groups[frame.group].frames.push(frame.data);
            } else {
                dropped += 1;
            }
        }
        if *LOG {
            eprintln!(
                "braun: flash: {} and {} frames, {dropped} left out",
                groups[0].frames.len(),
                groups[1].frames.len()
            );
        }
        if groups[0].frames.len() < FEWEST {
            eprintln!("braun: the flash's pulse ended early");
            return None;
        }
        Some(
            groups
                .into_iter()
                .filter(|group| !group.frames.is_empty())
                .collect(),
        )
    }
}

/// The mean green of each band of rows, in codes over black, from some
/// samples all over it.
fn bands(data: &[u8], stride: usize, camera: &Camera) -> [f32; BANDS] {
    let (cells_x, cells_y) = (camera.width as usize / 2, camera.height as usize / 2);
    let (x, y) = camera.bayer.cell()[1];
    let down = (cells_y / 128).max(1);
    let across = (cells_x / 256).max(1);
    let mut bands = [(0f32, 0f32); BANDS];
    for cell_y in (0..cells_y).step_by(down) {
        let row = &data[(2 * cell_y + y) * stride..][..stride];
        let (sum, count) = &mut bands[cell_y * BANDS / cells_y];
        for cell_x in (0..cells_x).step_by(across) {
            *sum += camera.sample(row, 2 * cell_x + x) - camera.black;
            *count += 1.0;
        }
    }
    bands.map(|(sum, count)| sum / count.max(1.0))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use super::*;
    use crate::camera::tests::camera;

    /// How much light a row gets a microsecond: the room's, the lamp's and
    /// the pulse's, in codes at gain 1.
    const ROOM: f32 = 0.0002;
    const LAMP: f32 = 0.0008;

    /// A sensor that never waits, and a driver with four buffers: a frame
    /// that finds none is lost. A control written while frame n arrives is in
    /// frame n + 2.
    struct Sensor {
        camera: Arc<Camera>,
        now: u64,
        /// The frame arriving, and whether it has a buffer.
        frame: u64,
        stored: bool,
        ready: VecDeque<u64>,
        free: usize,
        held: bool,
        set: Vec<(u64, Exposure)>,
        /// Microseconds one copy takes.
        copy: u64,
        /// The pulse is this many times the lamp, from and until when.
        pulse: f32,
        burns: Option<(u64, u64)>,
        data: Vec<u8>,
    }

    impl Sensor {
        fn new(camera: &Arc<Camera>, metered: Exposure, copy: u64, start: u64) -> Self {
            let mut sensor = Self {
                camera: camera.clone(),
                now: 0,
                frame: 3,
                stored: true,
                ready: VecDeque::new(),
                free: 3,
                held: false,
                set: vec![(0, metered)],
                copy,
                pulse: PULSE_OVER_LAMP,
                burns: None,
                data: Vec::new(),
            };
            sensor.run(4 * sensor.period() + start);
            sensor
        }

        /// A little longer than the longest exposure.
        fn period(&self) -> u64 {
            Timing::of(&self.camera).period + 200
        }

        fn readout(&self) -> u64 {
            Timing::of(&self.camera).readout
        }

        fn arrival(&self) -> u64 {
            self.frame * self.period() + self.readout()
        }

        /// Time passes to `to`.
        fn run(&mut self, to: u64) {
            while self.arrival() <= to {
                if self.stored {
                    self.ready.push_back(self.frame);
                }
                self.stored = self.free > 0;
                self.free -= usize::from(self.stored);
                self.frame += 1;
            }
            self.now = self.now.max(to);
        }

        fn exposure(&self, frame: u64) -> Exposure {
            self.set.iter().rfind(|(from, _)| *from <= frame).unwrap().1
        }

        /// The light a row that ends at `end` collects in `time`.
        fn light(&self, end: u64, time: f32) -> f32 {
            let from = end as f32 - time;
            let (on, off) = self
                .burns
                .map_or((f32::MAX, f32::MAX), |(on, off)| (on as f32, off as f32));
            let end = end as f32;
            let pulsed = (end.min(off) - from.max(on)).max(0.0);
            // The lamp goes out for good with the pulse.
            let lamp = (end.min(on) - from).clamp(0.0, time);
            ROOM * time + LAMP * lamp + LAMP * self.pulse * pulsed
        }
    }

    impl Source for Sensor {
        fn expose(&mut self, exposure: Exposure) -> io::Result<()> {
            self.run(self.now + 800);
            self.set.push((self.now / self.period() + 2, exposure));
            Ok(())
        }

        fn frame(&mut self) -> io::Result<(u64, &[u8])> {
            self.free += usize::from(std::mem::take(&mut self.held));
            while self.ready.is_empty() {
                self.run(self.arrival());
            }
            self.held = true;
            let frame = self.ready.pop_front().unwrap();
            let exposure = self.exposure(frame);
            let start = frame * self.period();
            let time = exposure.lines as f32 * self.camera.line_us;
            let (width, height) = (self.camera.width as usize, self.camera.height as usize);
            let mut data = Vec::with_capacity(width * height * 2);
            for row in 0..height {
                let end = start + (row as f32 * self.camera.line_us) as u64;
                let code = self.camera.black + self.light(end, time) * exposure.gain;
                let raw = ((code.round() as u16).min(1023) << 4).to_le_bytes();
                data.extend(raw.into_iter().cycle().take(width * 2));
            }
            self.data = data;
            // Copied before the next is asked for.
            self.run(self.now + self.copy);
            let time = start + Timing::of(&self.camera).stamp;
            Ok((time, &self.data))
        }

        fn now(&self) -> u64 {
            self.now
        }
    }

    /// 30 frames a second, 24 ms of them to read a frame out.
    fn slow(pipeline: Pipeline) -> Arc<Camera> {
        let mut camera = camera(64, 240);
        (camera.line_us, camera.max_lines) = (100.0, 331);
        camera.pipeline = pipeline;
        Arc::new(camera)
    }

    fn camsv() -> Pipeline {
        Pipeline::MtkSeninf {
            camsv: String::new(),
            video: String::new(),
        }
    }

    const PULSE: u64 = 384_000;

    /// The burst of a pulse that is told to burn for `PULSE` and does for
    /// `burns`.
    fn shoot(sensor: &mut Sensor, plan: &Plan, burns: u64) -> Option<Vec<Group>> {
        let camera = sensor.camera.clone();
        let stride = camera.width as usize * 2;
        take(sensor, &camera, stride, plan, |sensor| {
            let on = sensor.now + 6_000;
            sensor.burns = Some((on, sensor.now + burns));
            let off = sensor.now + PULSE * 95 / 100;
            sensor.run(on);
            Some((on, off))
        })
        .unwrap()?
        .groups(&camera, stride, plan)
    }

    fn plan(camera: &Camera) -> Plan {
        // 0.18 of full scale in the room's light, and with the lamp's.
        let metered = |light: f32| Exposure::of(0.18 * 959.0 / light, camera);
        Plan::new(metered(ROOM), metered(ROOM + LAMP), camera)
    }

    /// Whatever the shutter's place in a frame, and however long a copy
    /// takes, every row of every frame has the whole pulse's light and its
    /// group's exposure.
    #[test]
    fn every_frame_is_lit_from_top_to_bottom() {
        // The sensor above writes CAMSV's samples; only the times differ.
        for camera in [camsv(), Pipeline::QcomCamss].map(slow) {
            let timing = Timing::of(&camera);
            let plan = plan(&camera);
            let mut fewest = [usize::MAX; 2];
            for copy in [0, 4_000, 15_000, 30_000, 45_000, 70_000] {
                for start in (0..40_000).step_by(1_700) {
                    let mut sensor = Sensor::new(&camera, plan.long, copy, start);
                    let mut seen = Vec::new();
                    let taken = take(
                        &mut Spy(&mut sensor, &mut seen),
                        &camera,
                        128,
                        &plan,
                        |spy| {
                            let on = spy.0.now + 6_000;
                            let off = spy.0.now + PULSE * 95 / 100;
                            spy.0.burns = Some((on, spy.0.now + PULSE));
                            spy.0.run(on);
                            Some((on, off))
                        },
                    )
                    .unwrap()
                    .unwrap();
                    let (on, off) = sensor.burns.unwrap();
                    let mut counts = [0; 2];
                    for frame in &taken.frames {
                        let (time, exposure, _) = seen
                            .iter()
                            .rfind(|(.., data)| *data == frame.data)
                            .expect("a frame of the sensor's");
                        let asked = plan.groups()[frame.group];
                        assert_eq!((exposure.lines, exposure.gain), (asked.lines, asked.gain));
                        let first = time - timing.stamp;
                        let took = (exposure.lines as f32 * camera.line_us) as u64;
                        assert!(first - took >= on && first + timing.readout <= off);
                        counts[frame.group] += 1;
                    }
                    if copy <= 30_000 {
                        fewest = std::array::from_fn(|group| fewest[group].min(counts[group]));
                    }
                    assert!(
                        counts[0] >= FEWEST && counts[1] >= 1,
                        "{copy} {start} {counts:?}"
                    );
                }
            }
            assert!(fewest[0] >= 3 && fewest[1] >= 2, "{fewest:?}");
        }
    }

    /// Notes the time and the exposure of the frames that pass.
    struct Spy<'a>(&'a mut Sensor, &'a mut Vec<(u64, Exposure, Vec<u8>)>);

    impl Source for Spy<'_> {
        fn expose(&mut self, exposure: Exposure) -> io::Result<()> {
            self.0.expose(exposure)
        }

        fn frame(&mut self) -> io::Result<(u64, &[u8])> {
            let period = self.0.period();
            let stamp = Timing::of(&self.0.camera).stamp;
            let time = self.0.frame()?.0;
            let exposure = self.0.exposure((time - stamp) / period);
            // No two alike, so that each is known again.
            let nth = self.1.len() as u8;
            self.0.data[0] = nth;
            self.1.push((time, exposure, self.0.data.clone()));
            Ok((time, &self.0.data))
        }

        fn now(&self) -> u64 {
            self.0.now
        }
    }

    /// The LED gives up before the time it was given: no frame it left dark,
    /// or dark at the bottom, is in the photo.
    #[test]
    fn a_pulse_that_ends_early_leaves_no_dark_frame() {
        let camera = slow(camsv());
        let plan = plan(&camera);
        let (mut photos, mut none) = (0, 0);
        for burns in (10_000..PULSE).step_by(3_000) {
            let mut sensor = Sensor::new(&camera, plan.long, 5_000, burns % 33_000);
            let Some(groups) = shoot(&mut sensor, &plan, burns) else {
                none += 1;
                continue;
            };
            photos += 1;
            assert!(groups[0].frames.len() >= FEWEST);
            let whole = ROOM + LAMP * PULSE_OVER_LAMP;
            for group in &groups {
                for frame in &group.frames {
                    for level in bands(frame, 128, &camera) {
                        let light = level / group.exposure / whole;
                        assert!((0.65..1.1).contains(&light), "{burns}: {light}");
                    }
                }
            }
        }
        assert!(photos > 50 && none > 5, "{photos} {none}");
        // Nor is there a photo in no light at all.
        let mut sensor = Sensor::new(&camera, plan.long, 5_000, 0);
        sensor.pulse = 0.0;
        assert!(shoot(&mut sensor, &plan, PULSE).is_none());
        let mut sensor = Sensor::new(&camera, plan.long, 5_000, 0);
        sensor.pulse = 1.0;
        assert!(shoot(&mut sensor, &plan, PULSE).is_none());
    }

    #[test]
    fn the_pulse_is_exposed_for_what_it_adds() {
        let camera = slow(camsv());
        let of = |total| Exposure::of(total, &camera);
        let long = |dark: f32, lit: f32| Plan::new(of(dark), of(lit), &camera).long.total(&camera);
        let near = |a: f32, b: f32| assert!((a / b - 1.0).abs() < 0.05, "{a} {b}");
        // Nearly all light is the lamp's; half of it; none, by day.
        near(long(3e6, 3e4), 3e4 / 7.93);
        near(long(4e5, 2e5), 2e5 / 4.5);
        near(long(5e3, 5e3), 5e3);
        // Too dark to meter even in the lamp's light.
        near(long(1e9, 1e9), of(1e9).total(&camera) / PULSE_OVER_LAMP);
        let plan = plan(&camera);
        near(plan.short.total(&camera), plan.long.total(&camera) * SHORT);
    }
}
