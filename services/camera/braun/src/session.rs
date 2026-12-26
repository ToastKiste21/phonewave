//! One client's session, on a thread of its own: the camera it has open,
//! the preview rendered from every frame, auto exposure, white balance and
//! the focus sweep on it, and the bursts its photos are developed from.
//!
//! One camera streams at a time. The session that opens one last takes it:
//! the one streaming hears `Failed(0, ..)` and closes.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::camera::{self, Camera, Facing};
use crate::darkroom::{self, Darkroom, Place};
use crate::device::Device;
use crate::focus::{Focus, View};
use crate::gpu::{Gpu, GpuSession};
use crate::isp::{self, Exposure, Metering, Rendering, Tone};
use crate::light::{Lamp, Light};
use crate::photo::{self, Group};
use crate::proto::{self, Reply, Request, Shared};
use crate::pulse;

/// Frames the sensor takes to apply new exposure controls, plus one.
const SETTLE: usize = 3;
/// Auto exposure looks again after this many frames, once the last change
/// has landed.
const AE_EVERY: usize = 3;
/// The burst, relative to the exposure auto exposure chose: a group longer
/// for the shadows, a shorter one, and a much shorter one for the lights.
const BRACKET: [(f32, usize); 3] = [(2.0, 8), (0.25, 4), (1.0 / 16.0, 4)];
/// Frames a photo waits for the focus at most: under two seconds.
const SHOT_WAITS: usize = 50;
/// The longest a camera stays open for the photos asked for before the
/// client closed it.
const LAST_PHOTOS: Duration = Duration::from_secs(15);
/// Preview slots: one being written, one with the client, one spare.
const SLOTS: usize = 3;
/// Video slots: a fifth of a second for a client that is held up.
const VIDEO_SLOTS: usize = 6;

/// Held by the session streaming.
static HARDWARE: Mutex<()> = Mutex::new(());
/// The session that should be streaming.
static WANTED: AtomicU64 = AtomicU64::new(0);
static SESSIONS: AtomicU64 = AtomicU64::new(1);
/// The cameras last found.
static FOUND: Mutex<Option<Arc<Vec<Arc<Camera>>>>> = Mutex::new(None);
/// Where all sessions' photos are developed.
static DARKROOM: Darkroom = Darkroom::new();
/// Shared Vulkan compute context, initialized once on first camera open.
static GPU: OnceLock<Option<Arc<Gpu>>> = OnceLock::new();
/// Say what each focus search found (BRAUN_LOG_FOCUS=1).
static LOG_FOCUS: LazyLock<bool> = LazyLock::new(|| std::env::var_os("BRAUN_LOG_FOCUS").is_some());
/// No video is offered (braun --no-video).
static NO_VIDEO: AtomicBool = AtomicBool::new(false);

/// Previews on the CPU only, never on Vulkan (braun --cpu); before any
/// camera opens.
pub fn cpu_only() {
    let _ = GPU.set(None);
}

/// Offers no video (braun --no-video); before any client asks.
pub fn no_video() {
    NO_VIDEO.store(true, Ordering::Relaxed);
}

/// Whether clients can record: only the GPU renders video. Until a camera
/// has opened, no one knows whether there is one, and asking for the cameras
/// is no reason to wake it: then recording may still fail.
pub fn records() -> bool {
    !NO_VIDEO.load(Ordering::Relaxed) && !matches!(GPU.get(), Some(None))
}

/// The lamp that lights what `camera` sees.
pub fn lamp(camera: &Camera) -> Option<Lamp> {
    (camera.facing == Facing::Back).then(Lamp::find).flatten()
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

/// Why streaming stopped.
#[derive(Clone, Debug, PartialEq)]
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

/// What auto exposure is told, and how long the tapped spot counts: as long
/// as the focus stays there.
#[derive(Default)]
struct Aim {
    metering: Metering,
    /// Watches the picture for a camera without a lens to focus.
    watch: Option<Focus>,
}

impl Aim {
    /// (`x`, `y`) of the preview was tapped.
    fn tap(&mut self, x: f32, y: f32, focus: Option<&mut Focus>) {
        if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
            return;
        }
        self.metering.spot = Some((x, y));
        let focus = match focus {
            Some(focus) => focus,
            None => self.watch.insert(Focus::new(0..=0, 0)),
        };
        focus.aim(x, y);
    }

    /// Exposes this many stops more than metered.
    fn correct(&mut self, stops: f32) {
        if stops.is_finite() {
            let most = proto::EXPOSURE_MOST;
            self.metering.stops = stops.clamp(-most, most);
        }
    }

    /// A photo is asked for. If the picture has left what was tapped, the
    /// spot is no more, though the phone is not still yet: focus and exposure
    /// go back to the middle first.
    fn pressed(&mut self, focus: Option<&mut Focus>) {
        if self.metering.spot.is_none() {
            return;
        }
        match focus {
            Some(focus) if focus.elsewhere() => focus.aim(0.5, 0.5),
            None if self.watch.as_ref().is_some_and(Focus::elsewhere) => self.watch = None,
            _ => return,
        }
        self.metering.spot = None;
    }

    /// Hands `focus` the next frame; returns where the lens has to go. When
    /// it follows the picture elsewhere, the spot is no more.
    fn frame(
        &mut self,
        focus: Option<&mut Focus>,
        view: &View,
        exposing: bool,
        recording: bool,
    ) -> Option<u32> {
        let lens = focus.is_some();
        let focus = focus.or(self.watch.as_mut())?;
        let resting = !focus.searching();
        let at = focus.frame(view, exposing, recording);
        if resting && focus.searching() {
            self.metering.spot = None;
            self.watch = None;
        }
        at.filter(|_| lens)
    }
}

/// A video being recorded: the frames' slots, and which the client has.
struct Recording {
    shared: Shared,
    held: [bool; VIDEO_SLOTS],
    slot_bytes: usize,
}

/// A photo asked for: its number, its size and the files it goes to.
type Shot = (u32, Option<(u32, u32)>, Vec<OwnedFd>);

/// Photos waiting for memory and for the focus. The client hears of those that are not taken.
struct Waiting {
    socket: Arc<OwnedFd>,
    shots: VecDeque<Shot>,
    /// The first one's place in the darkroom. Until it has one it is not
    /// taken, and the shutter of a client that waits for `Captured` stays
    /// shut.
    place: Option<Place<'static>>,
    /// Frames since then.
    frames: usize,
}

impl Waiting {
    fn new(socket: Arc<OwnedFd>) -> Self {
        Self {
            socket,
            shots: VecDeque::new(),
            place: None,
            frames: 0,
        }
    }

    /// Another frame passes. Whether the first photo just got its place, by
    /// `enter`.
    fn frame(&mut self, enter: impl FnOnce() -> Option<Place<'static>>) -> bool {
        if self.shots.is_empty() {
            return false;
        }
        self.frames += 1;
        if self.place.is_some() {
            return false;
        }
        self.place = enter();
        self.frames = 0;
        self.place.is_some()
    }

    /// The first photo and its place, to be taken now if `sharp`, or once it
    /// has waited long enough.
    fn due(&mut self, sharp: bool) -> Option<(Shot, Place<'static>)> {
        if self.place.is_none() || !(sharp || self.frames > SHOT_WAITS) {
            return None;
        }
        self.shots.pop_front().zip(self.place.take())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        for (shot, ..) in &self.shots {
            tell(
                &self.socket,
                &Reply::Failed(*shot, "the camera closed".into()),
            );
        }
    }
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
                other => self.closed(other),
            }
        }
    }

    /// Answers a `request` made while no camera is open.
    fn closed(&mut self, request: Request) {
        match request {
            Request::Zoom(zoom) => self.zoom = zoom,
            Request::Shoot(shot, _) => tell(
                &self.socket,
                &Reply::Failed(shot, "no camera is open".into()),
            ),
            Request::Record(Some(_)) => tell(
                &self.socket,
                &Reply::RecordFailed("no camera is open".into()),
            ),
            Request::Open(_)
            | Request::Close
            | Request::Focus(..)
            | Request::Exposure(_)
            | Request::Light(_)
            | Request::Release(_)
            | Request::Record(None)
            | Request::ReleaseVideo(_) => {}
        }
    }

    /// Hears a client that closed the camera while its last photos are
    /// taken: the camera it opens next follows them. It counts as asked for
    /// now, not once they are done: another app may take the camera until
    /// then. A client that left still gets its photos.
    fn reopened(&mut self, stop: &mut Stop) {
        while *stop == Stop::Close {
            match self.next(false) {
                Ok(Some((Request::Open(next), _))) => *stop = Stop::Open(next),
                Ok(Some((request, _))) => self.closed(request),
                Ok(None) | Err(()) => return,
            }
        }
    }

    /// Whether streaming ends here, and why: another session took the
    /// camera, or the client is `leaving` and no photo is `waiting` any more.
    fn ends(&self, leaving: &mut Option<(Stop, Instant)>, waiting: bool) -> Option<Stop> {
        if WANTED.load(Ordering::SeqCst) != self.id {
            // Not even for the camera the client asked for next: the other
            // session asked later. Who closed the camera does not miss it.
            if !matches!(leaving, Some((Stop::Close, _))) {
                tell(
                    &self.socket,
                    &Reply::Failed(0, "another app took the camera".into()),
                );
            }
            return Some(Stop::Close);
        }
        leaving
            .take_if(|(_, until)| !waiting || Instant::now() > *until)
            .map(|(stop, _)| stop)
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
        let mut focus = camera
            .lens
            .as_ref()
            .map(|lens| Focus::new(lens.travel.clone(), lens.start));
        if let Some(lens) = &camera.lens {
            device.focus(lens.start).map_err(failed)?;
        }
        let mut waiting = Waiting::new(self.socket.clone());
        let mut aim = Aim::default();
        // Goes out on every way out of here.
        let mut light = Light::new(lamp(&camera));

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
        let mut recording: Option<Recording> = None;
        // The client is done with the camera, but not yet its photos.
        let mut leaving: Option<(Stop, Instant)> = None;
        // Nothing can be sent to the client any more.
        let mut gone = false;
        let memory = photo::memory(
            &camera,
            device.stride(),
            BRACKET.iter().map(|group| group.1).sum(),
        );
        loop {
            if let Some(stop) = self.ends(&mut leaving, !waiting.shots.is_empty()) {
                return Ok(stop);
            }
            while leaving.is_none() {
                let (request, fds) = match self.next(false) {
                    Ok(Some(next)) => next,
                    Ok(None) if !gone => break,
                    // It left, and all it had said is heard. Its photos are
                    // taken, as after `Close`.
                    Ok(None) | Err(()) => {
                        if waiting.shots.is_empty() {
                            return Ok(Stop::Gone);
                        }
                        leaving = Some((Stop::Gone, Instant::now() + LAST_PHOTOS));
                        break;
                    }
                };
                match request {
                    Request::Open(next) if next != id => {
                        leaving = Some((Stop::Open(next), Instant::now() + LAST_PHOTOS));
                    }
                    Request::Open(_) => {}
                    Request::Close => {
                        leaving = Some((Stop::Close, Instant::now() + LAST_PHOTOS));
                    }
                    Request::Zoom(zoom) => self.zoom = zoom,
                    Request::Exposure(stops) => aim.correct(stops),
                    Request::Light(asked) => light.ask(asked),
                    Request::Focus(x, y) => aim.tap(x, y, focus.as_mut()),
                    Request::Release(slot) => {
                        if let Some(held) = held.get_mut(slot as usize) {
                            *held = false;
                        }
                    }
                    // A photo still waiting for the focus comes first.
                    Request::Record(Some(_)) if !waiting.shots.is_empty() => tell(
                        &self.socket,
                        &Reply::RecordFailed("a photo is being taken".into()),
                    ),
                    Request::Record(size) => {
                        recording = None;
                        if let Some(gpu) = &mut gpu_session {
                            gpu.stop_recording();
                        }
                        if let Some(size) = size {
                            match self.record(size, &camera, gpu_session.as_mut()) {
                                Ok(started) => recording = Some(started),
                                Err(error) => tell(&self.socket, &Reply::RecordFailed(error)),
                            }
                        }
                    }
                    Request::ReleaseVideo(slot) => {
                        if let Some(recording) = &mut recording
                            && let Some(held) = recording.held.get_mut(slot as usize)
                        {
                            *held = false;
                        }
                    }
                    // The burst would stop the video for a second.
                    Request::Shoot(shot, _) if recording.is_some() => tell(
                        &self.socket,
                        &Reply::Failed(shot, "a video is being recorded".into()),
                    ),
                    Request::Shoot(shot, size) => waiting.shots.push_back((shot, size, fds)),
                }
            }
            if let Some((stop, _)) = &mut leaving {
                self.reopened(stop);
            }
            if leaving.is_some() && waiting.shots.is_empty() {
                continue;
            }

            let measuring = focus.as_ref().is_some_and(Focus::measuring);
            let mut ready = light.frame(since_exposure == 0 || measuring);
            let stops = aim.metering.stops;
            if waiting.frame(|| {
                // Pressed as the camera opened: is it dark?
                (!light.undecided(exposure, stops, &camera))
                    .then(|| DARKROOM.enter(memory, darkroom::free))
                    .flatten()
            }) {
                if leaving.is_none() {
                    aim.pressed(focus.as_mut());
                }
                if let Some(lit) = light.photo(exposure, stops, &rendering, &camera) {
                    exposure = lit;
                    device
                        .expose(exposure.lines, exposure.gain)
                        .map_err(failed)?;
                    since_exposure = 0;
                    // A search goes on in the lamp's light only.
                    if let Some(at) = focus.as_mut().and_then(Focus::restart) {
                        device.focus(at).map_err(failed)?;
                    }
                }
                ready = light.settled();
            }
            // Sharp first, if the picture has changed. The phone may be on
            // its way into the pocket once the client is leaving.
            if ready
                && leaving.is_none()
                && let Some(at) = focus.as_mut().and_then(Focus::hurry)
            {
                device.focus(at).map_err(failed)?;
            }
            if !light.settled() {
                // The time to get sharp starts in the light.
                waiting.frames = 0;
            }
            let sharp = leaving.is_some() || !focus.as_ref().is_some_and(Focus::searching);
            if light.settled()
                && let Some((shot, place)) = waiting.due(sharp)
            {
                let how = (exposure, &rendering, &aim.metering);
                self.shoot(shot, place, &mut device, how, &mut light)
                    .map_err(failed)?;
                // Back to the preview's exposure.
                if let Some(before) = light.taken() {
                    (exposure, rendering) = before;
                }
                device
                    .expose(exposure.lines, exposure.gain)
                    .map_err(failed)?;
                since_exposure = 0;
                if let Some(at) = focus.as_mut().and_then(Focus::interrupted) {
                    device.focus(at).map_err(failed)?;
                }
            }

            let frame = device.latest_frame().map_err(failed)?;
            let (frame_index, frame_time) = (frame.index, frame.time);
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
            // How the preview was rendered, for the video of the same frame.
            let shown = (rendering, exposure.digital);
            since_exposure += 1;
            // A search compares frames: the exposure stays as it is.
            let measuring = focus.as_ref().is_some_and(Focus::measuring);
            if since_exposure >= AE_EVERY
                && !measuring
                && let Some(next) =
                    isp::meter(&stats, exposure, &camera, rendering.wb, &aim.metering)
            {
                exposure = next;
                device
                    .expose(exposure.lines, exposure.gain)
                    .map_err(failed)?;
                since_exposure = 0;
            }
            isp::balance(&stats, &mut rendering, &camera.colour, exposure.digital);
            let view = View {
                bgra,
                width: pw,
                height: ph,
            };
            let exposing = since_exposure == 0;
            if let Some(at) = aim.frame(focus.as_mut(), &view, exposing, recording.is_some()) {
                device.focus(at).map_err(failed)?;
                if *LOG_FOCUS && let Some(found) = focus.as_ref().and_then(Focus::found) {
                    eprintln!("braun: {}: focus {found}", camera.id);
                }
            }
            if leaving.is_some() {
                continue;
            }
            // A client still reading every slot misses this frame.
            if let Some(slot) = held.iter().position(|held| !held)
                && shared.write(slot * slot_bytes, bgra)
            {
                held[slot] = true;
                light.seen();
                sequence += 1;
                let frame = Reply::Frame {
                    slot: slot as u32,
                    width: pw as u32,
                    height: ph as u32,
                    sequence,
                };
                if proto::send(self.socket.as_fd(), &frame.encode(), &[]).is_err() {
                    // It may have asked for a photo before.
                    gone = true;
                    continue;
                }
            }
            // After the preview, so recording never holds that up. The raw
            // frame is still ours: it goes back with the next `latest_frame`.
            if let Some(active) = &mut recording
                && let Some(slot) = active.held.iter().position(|held| !held)
            {
                let frame = gpu_session
                    .as_mut()
                    .ok_or_else(|| "the GPU failed".to_string())
                    .and_then(|gpu| gpu.video(frame_index, &camera, &shown.0, shown.1, self.zoom));
                match frame {
                    Ok(nv12) => {
                        if active.shared.write(slot * active.slot_bytes, nv12) {
                            active.held[slot] = true;
                            let video = Reply::Video {
                                slot: slot as u32,
                                time: frame_time,
                            };
                            if proto::send(self.socket.as_fd(), &video.encode(), &[]).is_err() {
                                gone = true;
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("braun: {}: recording failed ({error})", camera.id);
                        tell(&self.socket, &Reply::RecordFailed(error));
                        recording = None;
                        // Its job may still run, so the next preview cannot
                        // use it: that goes on on the CPU.
                        gpu_session = None;
                    }
                }
            }
        }
    }

    /// Starts a video of `size` and tells the client where its frames come.
    fn record(
        &self,
        (width, height): (u32, u32),
        camera: &Camera,
        gpu: Option<&mut GpuSession>,
    ) -> Result<Recording, String> {
        if !records() {
            return Err("this braun records no video".into());
        }
        let gpu = gpu.ok_or("no GPU to render the video")?;
        gpu.record(width, height)?;
        let slot_bytes = proto::nv12_bytes(width, height);
        let shared = Shared::create(VIDEO_SLOTS * slot_bytes)
            .map_err(|error| format!("memory for the video: {error}"))?;
        let reply = Reply::Recording {
            width,
            height,
            rotation: camera.rotation,
            slots: VIDEO_SLOTS as u32,
            slot_bytes: slot_bytes as u32,
        };
        proto::send(self.socket.as_fd(), &reply.encode(), &[shared.fd()])
            .map_err(|error| error.to_string())?;
        eprintln!("braun: {}: recording {width}x{height}", camera.id);
        Ok(Recording {
            shared,
            held: [false; VIDEO_SLOTS],
            slot_bytes,
        })
    }

    /// Takes photo `shot`: keeps the raw frame if asked, takes the burst,
    /// and develops it on a thread of its own into the client's file. Its
    /// `place` in the darkroom is free once that is done.
    fn shoot(
        &self,
        (shot, size, fds): Shot,
        place: Place<'static>,
        device: &mut Device,
        (exposure, rendering, metering): (Exposure, &Rendering, &Metering),
        light: &mut Light,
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
        let flashed = flashed(device, exposure, light)?;
        let pulsed = flashed.is_some();
        let groups = match flashed {
            Some(groups) => groups,
            None => burst(device, exposure)?,
        };
        tell(&self.socket, &Reply::Captured(shot));
        let camera = device.camera.clone();
        let stride = device.stride();
        let socket = self.socket.clone();
        let rendering = *rendering;
        let base = exposure.on_sensor(&camera);
        let zoom = self.zoom;
        let metering = *metering;
        std::thread::spawn(move || {
            let _place = place;
            let (base, digital, rendering) = if pulsed {
                let (first, exposure) = (&groups[0].frames[0], groups[0].exposure);
                isp::develop_as(
                    first, stride, &camera, &rendering, exposure, zoom, &metering,
                )
            } else {
                (base, exposure.digital, rendering)
            };
            let reply = match photo::develop(
                groups, &camera, stride, base, digital, zoom, size, &rendering, jpeg,
            ) {
                Ok(()) => Reply::Saved(shot),
                Err(error) => Reply::Failed(shot, format!("developing the photo: {error}")),
            };
            tell(&socket, &reply);
        });
        Ok(())
    }
}

/// Takes the bracketed burst around `exposure`.
fn burst(device: &mut Device, exposure: Exposure) -> std::io::Result<Vec<Group>> {
    let camera = device.camera.clone();
    let mut groups = Vec::new();
    for (factor, count) in BRACKET {
        let group_exposure = Exposure::of(exposure.on_sensor(&camera) * factor, &camera);
        device.expose(group_exposure.lines, group_exposure.gain)?;
        for _ in 0..SETTLE {
            device.frame()?;
        }
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            frames.push(device.frame()?.data.to_vec());
        }
        groups.push(Group {
            exposure: group_exposure.on_sensor(&camera),
            frames,
        });
    }
    Ok(groups)
}

/// Takes the burst in the flash's pulse. `None` when this photo gets none, or
/// it failed: then the lamp burns again.
fn flashed(
    device: &mut Device,
    exposure: Exposure,
    light: &mut Light,
) -> std::io::Result<Option<Vec<Group>>> {
    let camera = device.camera.clone();
    let stride = device.stride();
    let Some(plan) = light.plan(exposure, &camera) else {
        return Ok(None);
    };
    let taken = pulse::take(device, &camera, stride, &plan, |_| light.fire())?;
    light.fired();
    let groups = taken.and_then(|taken| taken.groups(&camera, stride, &plan));
    if groups.is_none() {
        light.relight();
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
    use std::os::fd::{AsFd, OwnedFd};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use super::{
        Aim, Darkroom, Focus, LAST_PHOTOS, SHOT_WAITS, Session, Stop, View, WANTED, Waiting, proto,
    };
    use crate::proto::{Reply, Request};

    const SIDE: usize = 160;

    /// Runs `aim` on `frames` frames of stripes `wide` pixels wide.
    fn watch(aim: &mut Aim, focus: &mut Option<Focus>, wide: usize, frames: usize) {
        let bgra: Vec<u8> = (0..SIDE * SIDE)
            .flat_map(|at| [60 + (at % SIDE / wide % 2) as u8 * 60; 4])
            .collect();
        for _ in 0..frames {
            let view = View {
                bgra: &bgra,
                width: SIDE,
                height: SIDE,
            };
            aim.frame(focus.as_mut(), &view, false, false);
        }
    }

    #[test]
    fn the_tapped_spot_is_metered_until_the_picture_is_another() {
        for lens in [false, true] {
            let mut focus = lens.then(|| Focus::new(400..=700, 500));
            let mut aim = Aim::default();
            watch(&mut aim, &mut focus, 12, 100);
            aim.correct(1.0);
            aim.tap(0.2, 0.7, focus.as_mut());
            watch(&mut aim, &mut focus, 12, 300);
            assert_eq!(aim.metering.spot, Some((0.2, 0.7)));
            watch(&mut aim, &mut focus, 50, 60);
            assert_eq!(aim.metering.spot, None);
            // The correction is the user's.
            assert_eq!(aim.metering.stops, 1.0);
            assert!(aim.watch.is_none());
        }
    }

    /// The phone is on its way elsewhere when the shutter is pressed: the
    /// photo is not metered and focused where the last subject was tapped.
    #[test]
    fn a_photo_of_something_else_forgets_the_tapped_spot() {
        for lens in [false, true] {
            let mut focus = lens.then(|| Focus::new(400..=700, 500));
            let mut aim = Aim::default();
            watch(&mut aim, &mut focus, 12, 100);
            aim.tap(0.2, 0.7, focus.as_mut());
            watch(&mut aim, &mut focus, 12, 300);
            aim.pressed(focus.as_mut());
            assert_eq!(aim.metering.spot, Some((0.2, 0.7)));
            // The finger shakes the phone.
            watch(&mut aim, &mut focus, 50, 2);
            aim.pressed(focus.as_mut());
            assert_eq!(aim.metering.spot, Some((0.2, 0.7)));
            // Another subject, but the phone is not still yet.
            watch(&mut aim, &mut focus, 50, 2);
            watch(&mut aim, &mut focus, 25, 1);
            assert_eq!(aim.metering.spot, Some((0.2, 0.7)));
            aim.pressed(focus.as_mut());
            assert_eq!(aim.metering.spot, None);
            assert!(aim.watch.is_none());
            // The exposure rests before the search.
            assert!(focus.is_none_or(|focus| focus.searching() && !focus.measuring()));
        }
    }

    /// The shutter is pressed and the app ends, with frames it never read.
    #[test]
    fn a_client_that_left_is_heard_to_the_end() {
        let (ours, theirs) = proto::pair().unwrap();
        let session = Session {
            id: 0,
            socket: Arc::new(ours),
            zoom: 1.0,
        };
        let frame = Reply::Captured(1);
        proto::send(session.socket.as_fd(), &frame.encode(), &[]).unwrap();
        proto::send(theirs.as_fd(), &Request::Shoot(7, None).encode(), &[]).unwrap();
        drop(theirs);
        assert!(matches!(
            session.next(false),
            Ok(Some((Request::Shoot(7, None), _)))
        ));
        assert!(session.next(false).is_err());
    }

    /// Three photos pressed at once, two of them in development: the third
    /// waits for its place, not for the focus meanwhile, and is taken then.
    #[test]
    fn a_photo_without_a_place_waits_and_is_taken_later() {
        static ROOM: Darkroom = Darkroom::new();
        let enter = || ROOM.enter(0, || Some(u64::MAX));
        let (ours, theirs) = proto::pair().unwrap();
        let mut waiting = Waiting::new(Arc::new(ours));
        for shot in 1..=3 {
            waiting.shots.push_back((shot, None, Vec::new()));
        }
        let mut developing = Vec::new();
        for shot in 1..=2 {
            assert!(waiting.frame(enter));
            // Not sharp yet.
            assert!(waiting.due(false).is_none());
            assert!(!waiting.frame(enter));
            let ((taken, ..), place) = waiting.due(true).unwrap();
            assert_eq!(taken, shot);
            developing.push(place);
        }
        for _ in 0..2 * SHOT_WAITS {
            assert!(!waiting.frame(enter));
            assert!(waiting.due(true).is_none());
        }
        developing.pop();
        assert!(waiting.frame(enter));
        // Its time to get sharp starts only now.
        for _ in 0..=SHOT_WAITS {
            assert!(waiting.due(false).is_none());
            waiting.frame(enter);
        }
        assert_eq!(waiting.due(false).unwrap().0.0, 3);
        // One that cannot be taken is told of.
        waiting.shots.push_back((4, None, Vec::new()));
        drop(waiting);
        let (bytes, _) = proto::recv(theirs.as_fd(), true).unwrap().unwrap();
        assert!(matches!(Reply::decode(&bytes), Some(Reply::Failed(4, _))));
    }

    /// What braun has told the client at `socket`.
    fn told(socket: &OwnedFd) -> Vec<Reply> {
        std::iter::from_fn(|| proto::recv(socket.as_fd(), false).ok().flatten())
            .filter_map(|(bytes, _)| Reply::decode(&bytes))
            .collect()
    }

    /// Another app opens the camera while a photo of a client on its way
    /// out still waits: the camera is the other's, whatever this client
    /// wanted next, and it hears so unless it is done anyway.
    #[test]
    fn a_camera_taken_is_not_taken_back() {
        let (ours, theirs) = proto::pair().unwrap();
        let mut session = Session {
            id: u64::MAX,
            socket: Arc::new(ours),
            zoom: 1.0,
        };
        let says = |request: Request| {
            proto::send(theirs.as_fd(), &request.encode(), &[]).unwrap();
        };
        let later = Instant::now() + LAST_PHOTOS;
        let front = || Stop::Open("front".into());

        // The client has the camera: its photos are taken, then it goes on.
        WANTED.store(session.id, Ordering::SeqCst);
        assert_eq!(session.ends(&mut None, false), None);
        let mut leaving = Some((front(), later));
        assert_eq!(session.ends(&mut leaving, true), None);
        assert_eq!(session.ends(&mut leaving, false), Some(front()));
        let mut leaving = Some((front(), Instant::now() - LAST_PHOTOS));
        assert_eq!(session.ends(&mut leaving, true), Some(front()));

        // Closed and opened again meanwhile: known before the photos are
        // done, and what is meant for the next camera is left for it.
        let mut stop = Stop::Close;
        session.reopened(&mut stop);
        assert_eq!(stop, Stop::Close);
        says(Request::Zoom(2.0));
        says(Request::Shoot(7, None));
        says(Request::Open("front".into()));
        says(Request::Zoom(3.0));
        session.reopened(&mut stop);
        assert_eq!(stop, front());
        assert_eq!(session.zoom, 2.0);
        assert!(matches!(told(&theirs)[..], [Reply::Failed(7, _)]));

        // Another session opens a camera.
        WANTED.store(1, Ordering::SeqCst);
        for next in [None, Some(front())] {
            for waiting in [true, false] {
                let mut leaving = next.clone().map(|stop| (stop, later));
                assert_eq!(session.ends(&mut leaving, waiting), Some(Stop::Close));
                assert!(matches!(told(&theirs)[..], [Reply::Failed(0, _)]));
            }
        }
        let mut leaving = Some((Stop::Close, later));
        assert_eq!(session.ends(&mut leaving, true), Some(Stop::Close));
        assert!(told(&theirs).is_empty());

        // The client is gone, its photos are not.
        drop(theirs);
        let mut stop = Stop::Close;
        session.reopened(&mut stop);
        assert_eq!(stop, Stop::Close);
    }

    #[test]
    fn a_client_cannot_ask_for_nonsense() {
        let mut aim = Aim::default();
        aim.correct(9.0);
        assert_eq!(aim.metering.stops, 2.0);
        aim.correct(f32::NAN);
        assert_eq!(aim.metering.stops, 2.0);
        aim.tap(f32::NAN, 0.5, None);
        aim.tap(0.5, 1.5, None);
        assert_eq!(aim.metering.spot, None);
    }
}
