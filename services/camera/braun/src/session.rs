//! One client's session, on a thread of its own: the camera it has open,
//! the preview rendered from every frame, auto exposure, white balance and
//! the focus sweep on it, and the bursts its photos are developed from.
//!
//! One camera streams at a time. The session that opens one last takes it:
//! the one streaming hears `Failed(0, ..)` and closes.

use std::fs::File;
use std::io::Write;
use std::ops::RangeInclusive;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::camera::{self, Camera, Lens};
use crate::device::Device;
use crate::gpu::Gpu;
use crate::isp::{self, Exposure, Rendering, Tone};
use crate::photo::{self, Group};
use crate::proto::{self, Reply, Request, Shared};

/// Frames the sensor takes to apply new exposure controls, plus one.
const SETTLE: usize = 3;
/// Auto exposure looks again after this many frames, once the last change
/// has landed.
const AE_EVERY: usize = 3;
/// The burst, relative to the exposure auto exposure chose: a group longer
/// for the shadows, a shorter one, and a much shorter one for the lights.
const BRACKET: [(f32, usize); 3] = [(2.0, 8), (0.25, 4), (1.0 / 16.0, 4)];
/// The focus sweep: coarse over the whole travel, then fine around the
/// best coarse position. The steps are for a travel of `TRAVEL` positions
/// and scale with the lens's.
const COARSE: u32 = 80;
const FINE: u32 = 16;
const TRAVEL: u32 = 1023;
/// Preview slots: one being written, one with the client, one spare.
const SLOTS: usize = 3;

/// Held by the session streaming.
static HARDWARE: Mutex<()> = Mutex::new(());
/// The session that should be streaming.
static WANTED: AtomicU64 = AtomicU64::new(0);
static SESSIONS: AtomicU64 = AtomicU64::new(1);
/// The cameras last found.
static FOUND: Mutex<Option<Arc<Vec<Arc<Camera>>>>> = Mutex::new(None);
/// Shared Vulkan compute context, initialized once on first camera open.
static GPU: OnceLock<Option<Arc<Gpu>>> = OnceLock::new();

/// Previews on the CPU only, never on Vulkan (braun --cpu); before any
/// camera opens.
pub fn cpu_only() {
    let _ = GPU.set(None);
}

fn gpu() -> Option<Arc<Gpu>> {
    GPU.get_or_init(|| match Gpu::new() {
        Ok(gpu) => {
            eprintln!(
                "braun: Vulkan compute ready on {} (dmabuf={})",
                gpu.device_name(),
                gpu.supports_dmabuf()
            );
            Some(gpu)
        }
        Err(reason) => {
            eprintln!("braun: Vulkan compute unavailable ({reason}); using CPU preview");
            None
        }
    })
    .clone()
}

/// The cameras there are. They are found once, and again when asked to
/// `refresh` or when none were: the camera drivers may load after braun.
pub fn cameras(refresh: bool) -> Arc<Vec<Arc<Camera>>> {
    let mut found = FOUND
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cameras) = found
        .as_ref()
        .filter(|cameras| !refresh && !cameras.is_empty())
    {
        return cameras.clone();
    }
    let discovery = camera::discover();
    for camera in &discovery.cameras {
        eprintln!(
            "braun: {} ({}, {}): {}x{} {:?}, {:.3} us lines, {}..{} lines, gain to {}x{}{}",
            camera.id,
            camera.facing.name(),
            camera.role.map_or("no role", |role| role.name()),
            camera.width,
            camera.height,
            camera.bayer,
            camera.line_us,
            camera.min_lines,
            camera.max_lines,
            camera.max_gain,
            if camera.lens.is_some() { ", focus" } else { "" },
            if camera.tuned { ", tuned" } else { "" },
        );
        for note in &camera.notes {
            eprintln!("braun: {}: {note}", camera.id);
        }
    }
    for skipped in &discovery.skipped {
        eprintln!("braun: skipped {skipped}");
    }
    let cameras = Arc::new(
        discovery
            .cameras
            .into_iter()
            .map(Arc::new)
            .collect::<Vec<_>>(),
    );
    *found = Some(cameras.clone());
    cameras
}

fn find(id: &str) -> Option<Arc<Camera>> {
    let have = |cameras: &[Arc<Camera>]| cameras.iter().find(|camera| camera.id == id).cloned();
    have(&cameras(false)).or_else(|| have(&cameras(true)))
}

/// Serves the client at the other end of `socket` until it leaves.
pub fn start(socket: OwnedFd) -> std::io::Result<()> {
    let session = Session {
        id: SESSIONS.fetch_add(1, Ordering::Relaxed),
        socket: Arc::new(socket),
        zoom: 1.0,
    };
    std::thread::Builder::new()
        .name(format!("session {}", session.id))
        .spawn(move || session.run())
        .map(drop)
}

struct Sweep {
    x: f32,
    y: f32,
    positions: Vec<u32>,
    next: usize,
    /// Frames to skip before the next measurement.
    wait: usize,
    scores: Vec<(u32, f32)>,
    fine: bool,
    travel: RangeInclusive<u32>,
    coarse_step: u32,
    fine_step: u32,
}

impl Sweep {
    fn coarse(x: f32, y: f32, lens: &Lens) -> Self {
        let span = lens.travel.end() - lens.travel.start();
        let coarse_step = (COARSE * span / TRAVEL).max(1);
        Self {
            x,
            y,
            positions: lens.travel.clone().step_by(coarse_step as usize).collect(),
            next: 0,
            wait: 0,
            scores: Vec::new(),
            fine: false,
            travel: lens.travel.clone(),
            coarse_step,
            fine_step: (FINE * span / TRAVEL).max(1),
        }
    }
}

/// Why streaming stopped.
enum Stop {
    Open(String),
    Close,
    Gone,
}

struct Session {
    id: u64,
    socket: Arc<OwnedFd>,
    zoom: f32,
}

/// Sends `reply` on `socket`; a client that left hears nothing.
fn tell(socket: &OwnedFd, reply: &Reply) {
    let _ = proto::send(socket.as_fd(), &reply.encode(), &[]);
}

impl Session {
    /// The client's next request, or `None` once it has left. Without
    /// `wait`, `Ok(None)` when it has said nothing.
    fn next(&self, wait: bool) -> Result<Option<(Request, Vec<OwnedFd>)>, ()> {
        loop {
            match proto::recv(self.socket.as_fd(), wait) {
                Ok(Some((bytes, fds))) => match Request::decode(&bytes) {
                    Some(request) => return Ok(Some((request, fds))),
                    None => eprintln!("braun: session {}: a message braun does not know", self.id),
                },
                Ok(None) => return Ok(None),
                Err(_) => return Err(()),
            }
        }
    }

    fn run(mut self) {
        let mut open = None;
        loop {
            let request = match open.take() {
                Some(id) => Request::Open(id),
                None => match self.next(true) {
                    Ok(Some((request, _))) => request,
                    Ok(None) => continue,
                    Err(()) => return,
                },
            };
            match request {
                Request::Open(id) => match self.stream(&id) {
                    Ok(Stop::Open(next)) => open = Some(next),
                    Ok(Stop::Close) => {}
                    Ok(Stop::Gone) => return,
                    Err(error) => {
                        eprintln!("braun: session {}: {error}", self.id);
                        tell(&self.socket, &Reply::Failed(0, error));
                    }
                },
                Request::Zoom(zoom) => self.zoom = zoom,
                Request::Shoot(shot, _) => tell(
                    &self.socket,
                    &Reply::Failed(shot, "no camera is open".into()),
                ),
                Request::Close | Request::Focus(..) | Request::Release(_) => {}
            }
        }
    }

    /// Streams camera `id` until the client asks for another, closes it or
    /// leaves, or another session takes the camera.
    fn stream(&mut self, id: &str) -> Result<Stop, String> {
        WANTED.store(self.id, Ordering::SeqCst);
        let _hardware = HARDWARE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let camera = find(id).ok_or_else(|| format!("no camera {id}"))?;
        let failed = |error: std::io::Error| format!("{}: {error}", camera.name);
        let gpu = gpu();
        let gpu_dmabuf = gpu.as_ref().is_some_and(|gpu| gpu.supports_dmabuf());
        let mut device = Device::open(camera.clone(), gpu_dmabuf).map_err(failed)?;
        let mut gpu_session = gpu.as_ref().and_then(|gpu| {
            match gpu.open_session(
                &camera,
                device.stride(),
                &device.dmabufs(),
                device.max_frame_bytes(),
            ) {
                Ok(session) => Some(session),
                Err(error) => {
                    eprintln!(
                        "braun: {}: GPU session failed ({error}); using CPU",
                        camera.id
                    );
                    None
                }
            }
        });
        let mut exposure = Exposure::of(20_000.0, &camera);
        device
            .expose(exposure.lines, exposure.gain)
            .map_err(failed)?;
        let mut rendering = Rendering::neutral(&camera.colour);
        let mut sweep = camera
            .lens
            .as_ref()
            .map(|lens| Sweep::coarse(0.5, 0.5, lens));
        let mut focus = camera.lens.as_ref().map_or(0, |lens| lens.start);
        device.focus(focus).map_err(failed)?;

        let slot_bytes = isp::largest_preview(&camera);
        let mut shared = Shared::create(SLOTS * slot_bytes).map_err(failed)?;
        let mut held = [false; SLOTS];
        let (width, height) = camera.upright();
        let opened = Reply::Opened {
            width,
            height,
            lens: camera.lens.is_some(),
            slots: SLOTS as u32,
            slot_bytes: slot_bytes as u32,
        };
        if proto::send(self.socket.as_fd(), &opened.encode(), &[shared.fd()]).is_err() {
            return Ok(Stop::Gone);
        }
        let tone = Tone::new();
        let mut since_exposure = 0;
        let mut sequence = 0u64;
        loop {
            if WANTED.load(Ordering::SeqCst) != self.id {
                tell(
                    &self.socket,
                    &Reply::Failed(0, "another app took the camera".into()),
                );
                return Ok(Stop::Close);
            }
            loop {
                let (request, fds) = match self.next(false) {
                    Ok(Some(next)) => next,
                    Ok(None) => break,
                    Err(()) => return Ok(Stop::Gone),
                };
                match request {
                    Request::Open(next) if next != id => return Ok(Stop::Open(next)),
                    Request::Open(_) => {}
                    Request::Close => return Ok(Stop::Close),
                    Request::Zoom(zoom) => self.zoom = zoom,
                    Request::Focus(x, y) => {
                        if let Some(lens) = &camera.lens {
                            sweep = Some(Sweep::coarse(x, y, lens));
                        }
                    }
                    Request::Release(slot) => {
                        if let Some(held) = held.get_mut(slot as usize) {
                            *held = false;
                        }
                    }
                    Request::Shoot(shot, size) => {
                        self.shoot(shot, size, fds, &mut device, exposure, &rendering)
                            .map_err(failed)?;
                        // Back to the preview's exposure.
                        settle(&mut device, exposure).map_err(failed)?;
                        since_exposure = 0;
                    }
                }
            }

            let frame = device.latest_frame().map_err(failed)?;
            let mut cpu_preview = None;
            let (bgra, pw, ph, stats) = if let Some(gs) = &mut gpu_session {
                match gs.preview(
                    frame.index,
                    frame.data,
                    &camera,
                    &rendering,
                    exposure.digital,
                    self.zoom,
                ) {
                    Ok(result) => result,
                    Err(error) => {
                        eprintln!(
                            "braun: {}: GPU preview failed ({error}); falling back to CPU",
                            camera.id
                        );
                        gpu_session = None;
                        let (preview, stats) = isp::preview(
                            frame.data,
                            frame.stride,
                            &camera,
                            &rendering,
                            exposure.digital,
                            self.zoom,
                            &tone,
                        );
                        let (w, h) = (preview.width, preview.height);
                        let preview = cpu_preview.insert(preview);
                        (preview.bgra.as_slice(), w, h, stats)
                    }
                }
            } else {
                let (preview, stats) = isp::preview(
                    frame.data,
                    frame.stride,
                    &camera,
                    &rendering,
                    exposure.digital,
                    self.zoom,
                    &tone,
                );
                let (w, h) = (preview.width, preview.height);
                let preview = cpu_preview.insert(preview);
                (preview.bgra.as_slice(), w, h, stats)
            };
            since_exposure += 1;
            if since_exposure >= AE_EVERY
                && let Some(next) = isp::meter(&stats, exposure, &camera)
            {
                exposure = next;
                device
                    .expose(exposure.lines, exposure.gain)
                    .map_err(failed)?;
                since_exposure = 0;
            }
            isp::balance(&stats, &mut rendering, &camera.colour, exposure.digital);
            if let Some(active) = &mut sweep
                && step_sweep(active, bgra, pw, ph, &device, &mut focus).map_err(failed)?
            {
                sweep = None;
            }
            // A client still reading every slot misses this frame.
            if let Some(slot) = held.iter().position(|held| !held)
                && shared.write(slot * slot_bytes, bgra)
            {
                held[slot] = true;
                sequence += 1;
                let frame = Reply::Frame {
                    slot: slot as u32,
                    width: pw as u32,
                    height: ph as u32,
                    sequence,
                };
                if proto::send(self.socket.as_fd(), &frame.encode(), &[]).is_err() {
                    return Ok(Stop::Gone);
                }
            }
        }
    }

    /// Takes photo `shot`: keeps the raw frame if asked, takes the burst,
    /// and develops it on a thread of its own into the client's file.
    fn shoot(
        &self,
        shot: u32,
        size: Option<(u32, u32)>,
        fds: Vec<OwnedFd>,
        device: &mut Device,
        exposure: Exposure,
        rendering: &Rendering,
    ) -> std::io::Result<()> {
        let mut files = fds.into_iter().map(File::from);
        let Some(jpeg) = files.next() else {
            tell(
                &self.socket,
                &Reply::Failed(shot, "no file for the photo".into()),
            );
            return Ok(());
        };
        if let (Some(raw), Some(notes)) = (files.next(), files.next()) {
            keep_raw(device, raw, notes, exposure, rendering)?;
        }
        let camera = device.camera.clone();
        let groups = burst(device, &camera, exposure)?;
        tell(&self.socket, &Reply::Captured(shot));
        let stride = device.stride();
        let socket = self.socket.clone();
        let rendering = *rendering;
        let base = exposure.on_sensor(&camera);
        let zoom = self.zoom;
        std::thread::spawn(move || {
            let reply = match photo::develop(
                &groups,
                &camera,
                stride,
                base,
                exposure.digital,
                zoom,
                size,
                &rendering,
                jpeg,
            ) {
                Ok(()) => Reply::Saved(shot),
                Err(error) => Reply::Failed(shot, format!("developing the photo: {error}")),
            };
            tell(&socket, &reply);
        });
        Ok(())
    }
}

/// Measures the frame for the sweep and moves the lens on; true once the
/// lens is at the sharpest position found.
fn step_sweep(
    sweep: &mut Sweep,
    bgra: &[u8],
    width: usize,
    height: usize,
    device: &Device,
    focus: &mut u32,
) -> std::io::Result<bool> {
    if sweep.wait > 0 {
        sweep.wait -= 1;
        return Ok(false);
    }
    if sweep.next > 0 {
        let at = sweep.positions[sweep.next - 1];
        sweep.scores.push((
            at,
            isp::sharpness_slice(bgra, width, height, sweep.x, sweep.y),
        ));
    }
    if sweep.next == sweep.positions.len() {
        let best = sweep
            .scores
            .iter()
            .fold((sweep.positions[0], f32::MIN), |a, &b| {
                if b.1 > a.1 { b } else { a }
            })
            .0;
        if sweep.fine {
            *focus = best;
            device.focus(best)?;
            return Ok(true);
        }
        sweep.fine = true;
        let start = best
            .saturating_sub(sweep.coarse_step / 2)
            .max(*sweep.travel.start());
        let end = (best + sweep.coarse_step / 2).min(*sweep.travel.end());
        sweep.positions = (start..=end).step_by(sweep.fine_step as usize).collect();
        sweep.scores.clear();
        sweep.next = 0;
    }
    let at = sweep.positions[sweep.next];
    device.focus(at)?;
    sweep.next += 1;
    // The frame being exposed while the lens moves is soft; measure the next.
    sweep.wait = 1;
    Ok(false)
}

/// What a burst asks of the device; the tests stand in for it.
trait Shutter {
    fn expose(&mut self, lines: u32, gain: f32) -> std::io::Result<()>;
    /// Gives back the frames already finished, without waiting.
    fn drain(&mut self) -> std::io::Result<()>;
    /// Waits for the next frame and lets it go.
    fn skip(&mut self) -> std::io::Result<()>;
    /// Waits for the next frame and copies it.
    fn take(&mut self) -> std::io::Result<Vec<u8>>;
}

impl Shutter for Device {
    fn expose(&mut self, lines: u32, gain: f32) -> std::io::Result<()> {
        Device::expose(self, lines, gain)
    }

    fn drain(&mut self) -> std::io::Result<()> {
        Device::drain(self)
    }

    fn skip(&mut self) -> std::io::Result<()> {
        self.frame().map(drop)
    }

    fn take(&mut self) -> std::io::Result<Vec<u8>> {
        Ok(self.frame()?.data.to_vec())
    }
}

/// Sets `exposure` and waits until the next frame has it. Frames that were
/// finished before do not count toward `SETTLE`: they pile up at the driver
/// when a burst copies slower than the sensor sends, and skipping them in
/// place of the sensor's would let a frame of the last exposure through.
fn settle(device: &mut impl Shutter, exposure: Exposure) -> std::io::Result<()> {
    device.expose(exposure.lines, exposure.gain)?;
    device.drain()?;
    for _ in 0..SETTLE {
        device.skip()?;
    }
    Ok(())
}

/// Takes the bracketed burst around `exposure`.
fn burst(
    device: &mut impl Shutter,
    camera: &Camera,
    exposure: Exposure,
) -> std::io::Result<Vec<Group>> {
    let mut groups = Vec::new();
    for (factor, count) in BRACKET {
        let group_exposure = Exposure::of(exposure.on_sensor(camera) * factor, camera);
        settle(device, group_exposure)?;
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            frames.push(device.take()?);
        }
        groups.push(Group {
            exposure: group_exposure.on_sensor(camera),
            frames,
        });
    }
    Ok(groups)
}

/// Writes the raw frame the preview shows to `raw` (packed RAW10 as the
/// sensor sends it) and how it was exposed and rendered to `notes`.
fn keep_raw(
    device: &mut Device,
    mut raw: File,
    mut notes: File,
    exposure: Exposure,
    rendering: &Rendering,
) -> std::io::Result<()> {
    let camera = device.camera.clone();
    let stride = device.stride();
    let frame = device.frame()?;
    raw.write_all(frame.data)?;
    let text = format!(
        "sensor {}\nwidth {}\nheight {}\nstride {}\nbayer {:?}\nblack {}\nlines {}\ngain {}\ndigital {}\nexposure_us {}\nwb {} {} {}\nlight {}\nct {}\nccm {}\n",
        camera.name,
        camera.width,
        camera.height,
        stride,
        camera.bayer,
        camera.black,
        exposure.lines,
        exposure.gain,
        exposure.digital,
        exposure.lines as f32 * camera.line_us,
        rendering.wb[0],
        rendering.wb[1],
        rendering.wb[2],
        rendering.light,
        rendering.ct,
        rendering.ccm.map(|value| value.to_string()).join(" "),
    );
    notes.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::{BRACKET, Shutter, burst, settle};
    use crate::camera::{Bayer, Camera, Colour, Facing, Pipeline};
    use crate::isp::Exposure;
    use crate::profile::GainModel;

    /// Microseconds from frame to frame, and the part of it a frame takes
    /// to arrive.
    const PERIOD: u64 = 33_343;
    const READOUT: u64 = 32_333;
    /// Microseconds one control takes to write.
    const WRITE: u64 = 400;
    /// A control written while frame n arrives is in frame n + LATENCY.
    const LATENCY: u64 = 2;

    /// A sensor that never waits, and a driver with four buffers: a frame
    /// that finds none is lost. A frame's data is how it was exposed.
    struct Sensor {
        now: u64,
        /// The frame arriving, and whether it has a buffer.
        frame: u64,
        stored: bool,
        ready: VecDeque<(u32, f32)>,
        free: usize,
        held: bool,
        lines: Vec<(u64, u32)>,
        gain: Vec<(u64, f32)>,
        /// Microseconds one copy takes.
        copy: u64,
        lost: usize,
    }

    /// The value in frame `frame` of those set from a frame on.
    fn at<T: Copy>(set: &[(u64, T)], frame: u64) -> T {
        set.iter().rfind(|(from, _)| *from <= frame).unwrap().1
    }

    impl Sensor {
        fn new(exposure: Exposure, copy: u64) -> Self {
            Self {
                now: 0,
                frame: 0,
                stored: true,
                ready: VecDeque::new(),
                free: 3,
                held: false,
                lines: vec![(0, exposure.lines)],
                gain: vec![(0, exposure.gain)],
                copy,
                lost: 0,
            }
        }

        fn arrival(&self) -> u64 {
            self.frame * PERIOD + READOUT
        }

        /// Time passes to `to`.
        fn run(&mut self, to: u64) {
            while self.arrival() <= to {
                if self.stored {
                    let exposed = (at(&self.lines, self.frame), at(&self.gain, self.frame));
                    self.ready.push_back(exposed);
                } else {
                    self.lost += 1;
                }
                self.stored = self.free > 0;
                self.free -= usize::from(self.stored);
                self.frame += 1;
            }
            self.now = self.now.max(to);
        }

        fn release(&mut self) {
            self.free += usize::from(std::mem::take(&mut self.held));
        }

        fn next(&mut self) -> (u32, f32) {
            self.release();
            while self.ready.is_empty() {
                self.run(self.arrival());
            }
            self.held = true;
            self.ready.pop_front().unwrap()
        }
    }

    impl Shutter for Sensor {
        fn expose(&mut self, lines: u32, gain: f32) -> std::io::Result<()> {
            self.run(self.now + WRITE);
            self.lines.push((self.now / PERIOD + LATENCY, lines));
            self.run(self.now + WRITE);
            self.gain.push((self.now / PERIOD + LATENCY, gain));
            Ok(())
        }

        fn drain(&mut self) -> std::io::Result<()> {
            self.release();
            self.free += self.ready.len();
            self.ready.clear();
            Ok(())
        }

        fn skip(&mut self) -> std::io::Result<()> {
            self.next();
            Ok(())
        }

        fn take(&mut self) -> std::io::Result<Vec<u8>> {
            let (lines, gain) = self.next();
            self.run(self.now + self.copy);
            Ok([lines.to_le_bytes(), gain.to_le_bytes()].concat())
        }
    }

    fn camera() -> Camera {
        Camera {
            id: "test".into(),
            model: "test".into(),
            name: "TEST".into(),
            entity: String::new(),
            media: Default::default(),
            phy: String::new(),
            pipeline: Pipeline::QcomCamss,
            facing: Facing::Back,
            role: None,
            zoom: None,
            width: 4080,
            height: 3072,
            bayer: Bayer::Grbg,
            black: 64.0,
            clip: 1000.0,
            line_us: 10.525,
            min_lines: 1,
            max_lines: 3146,
            line_step: 1,
            gain: Some(GainModel {
                m0: 1.0,
                c0: 0.0,
                m1: 0.0,
                c1: 32.0,
            }),
            gain_codes: 32..=2048,
            max_gain: 16.0,
            rotation: 0,
            mirror: false,
            lens: None,
            colour: Colour::untuned(),
            tuned: false,
            notes: Vec::new(),
        }
    }

    /// Every frame of a burst has its group's exposure, however long a copy
    /// takes, whenever in a frame the shutter is pressed and whatever waits
    /// at the driver by then; and so has the preview after it.
    #[test]
    fn burst_frames_have_their_groups_exposure() {
        let camera = camera();
        let exposed = |data: &[u8]| {
            let lines = u32::from_le_bytes(data[..4].try_into().unwrap());
            let gain = f32::from_le_bytes(data[4..].try_into().unwrap());
            lines as f32 * camera.line_us * gain
        };
        let preview = Exposure::of(60_000.0, &camera);
        let mut lost = 0;
        for copy in (4_000..=120_000).step_by(2_000) {
            for start in (0..4 * PERIOD).step_by(1_111) {
                let mut sensor = Sensor::new(preview, copy);
                sensor.next();
                sensor.run(sensor.now + start);
                let groups = burst(&mut sensor, &camera, preview).unwrap();
                for (group, (factor, count)) in groups.iter().zip(BRACKET) {
                    let asked = preview.on_sensor(&camera) * factor;
                    assert!((group.exposure / asked - 1.0).abs() < 0.03);
                    assert_eq!(group.frames.len(), count);
                    for (index, frame) in group.frames.iter().enumerate() {
                        assert_eq!(
                            exposed(frame),
                            group.exposure,
                            "frame {index} of group {factor}, copies of {copy} us, start {start}"
                        );
                    }
                }
                settle(&mut sensor, preview).unwrap();
                let next = sensor.take().unwrap();
                assert_eq!(exposed(&next), preview.on_sensor(&camera));
                lost += sensor.lost;
            }
        }
        // Copies slower than the sensor did lose frames.
        assert!(lost > 0);
    }
}
