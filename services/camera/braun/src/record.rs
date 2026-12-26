//! Writes a video: braun's frames and the microphone, through ffmpeg into
//! an MP4. For clients, beside `client`.
//!
//! Three threads and two programs, so that neither the caller nor the
//! camera ever waits for the encoder:
//!
//! - `parec` gives the microphone from the sound server, and a thread reads
//!   it, so that each block's time of arrival is known.
//! - ffmpeg encodes. It reads one stream from a pipe: a Matroska file of raw
//!   frames and samples with their times, written here (`Matroska`).
//! - A thread puts both on one clock, the monotonic one the frames' times
//!   are of (`Sound`), and writes them.
//!
//! The file is a fragmented MP4 until ffmpeg closes it, so what was recorded
//! can be played, but for the last two seconds, even when ffmpeg dies; if only the
//! app goes, ffmpeg sees the end of the pipe and closes the file by itself.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

/// Samples a second, and bytes of one (16 bits, two channels).
const RATE: u64 = 48_000;
const SAMPLE: usize = 4;
/// The microphone is read in blocks of 20 ms.
const BLOCK: usize = RATE as usize / 50 * SAMPLE;
/// Frames that may wait for the encoder; the next ones are left out.
const WAITING: usize = 8;
/// Microseconds from the first frame to the second.
const STEP: u64 = 33_333;
/// The sound follows the frames' clock only when it is off by more: smaller
/// steps would be heard and are not seen.
const OFF: i64 = 80_000;
/// How far back the arrival of blocks says when the sound was: longer than
/// a block is ever held up. Lost sound is seen after this long.
const WINDOW: u64 = 1_000_000;
/// Without sound for this long, silence is written, so that ffmpeg goes on.
const SILENT: i64 = 700_000;
/// A recording ends when the disk has less room than this.
pub const LEAST_ROOM: u64 = 500 << 20;

/// Microseconds of the monotonic clock.
pub fn now() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: fills `time`.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
    time.tv_sec as u64 * 1_000_000 + time.tv_nsec as u64 / 1000
}

/// What to record.
#[derive(Clone, Debug)]
pub struct Options {
    pub path: PathBuf,
    /// The frames', as braun's `Recording` gives them.
    pub width: u32,
    pub height: u32,
    /// Degrees clockwise a player turns the video.
    pub rotation: u32,
    pub sound: bool,
}

/// What came of a recording.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Summary {
    pub frames: u64,
    /// Frames left out because the encoder was behind.
    pub dropped: u64,
    /// From the first frame to the last, in seconds.
    pub seconds: f32,
    /// The microphone was heard.
    pub sound: bool,
}

enum Message {
    Frame(u64, Vec<u8>),
    /// Samples that had arrived at this time.
    Sound(u64, Vec<u8>),
    Stop,
}

/// A recording that runs.
pub struct Recorder {
    sender: Sender<Message>,
    /// Frames read, to use again.
    spare: Receiver<Vec<u8>>,
    waiting: Arc<AtomicUsize>,
    /// The encoder has read a frame.
    ready: Arc<AtomicBool>,
    asked: bool,
    dropped: u64,
    path: PathBuf,
    thread: JoinHandle<Result<Summary, String>>,
    microphone: Option<Microphone>,
}

/// The program that records. It ends with this, however a recording ends:
/// then its thread ends too, and lets go of the writer.
struct Microphone(Child);

impl Drop for Microphone {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A recording that has stopped and is being written.
pub struct Finishing {
    dropped: u64,
    path: PathBuf,
    thread: JoinHandle<Result<Summary, String>>,
}

impl Recorder {
    /// Starts ffmpeg and the microphone. Without a microphone, the video is
    /// silent.
    pub fn start(options: &Options) -> io::Result<Self> {
        let mut encoder = encoder(options).spawn().map_err(|error| {
            io::Error::new(error.kind(), format!("ffmpeg does not start: {error}"))
        })?;
        let pipe = encoder.stdin.take().expect("ffmpeg's pipe");
        let errors = encoder.stderr.take().expect("ffmpeg's errors");
        let errors = std::thread::Builder::new()
            .name("ffmpeg's errors".into())
            .spawn(move || last_line(errors))?;
        let (sender, messages) = channel();
        let (spares, spare) = channel();
        let mut microphone = if options.sound {
            microphone().spawn().ok().map(Microphone)
        } else {
            None
        };
        if let Some(output) = microphone.as_mut().and_then(|child| child.0.stdout.take()) {
            let sender = sender.clone();
            std::thread::Builder::new()
                .name("microphone".into())
                .spawn(move || listen(output, &sender))?;
        }
        let waiting = Arc::new(AtomicUsize::new(0));
        let writer = Writer {
            matroska: Matroska::new(
                io::BufWriter::with_capacity(64 << 10, pipe),
                options.width,
                options.height,
                microphone.is_some(),
            ),
            sound: Sound::default(),
            from: 0,
            start: None,
            last: 0,
            frames: 0,
        };
        let ready = Arc::new(AtomicBool::new(false));
        let shared = (waiting.clone(), ready.clone());
        let thread = std::thread::Builder::new()
            .name("video".into())
            .spawn(move || {
                write(
                    writer, encoder, errors, &messages, &spares, &shared.0, &shared.1,
                )
            })?;
        Ok(Self {
            sender,
            spare,
            waiting,
            ready,
            asked: false,
            dropped: 0,
            path: options.path.clone(),
            thread,
            microphone,
        })
    }

    /// Takes a frame, by copying it; false when it is left out because the
    /// encoder is behind. Until `started`, only the first one goes to the
    /// encoder, and the video starts there.
    pub fn frame(&mut self, time: u64, nv12: &[u8]) -> bool {
        if !self.started() && std::mem::replace(&mut self.asked, true) {
            return true;
        }
        if self.waiting.load(Ordering::Acquire) >= WAITING {
            self.dropped += 1;
            return false;
        }
        let mut frame = self.spare.try_recv().unwrap_or_default();
        frame.clear();
        frame.extend_from_slice(nv12);
        self.waiting.fetch_add(1, Ordering::AcqRel);
        self.sender.send(Message::Frame(time, frame)).is_ok()
    }

    /// The encoder takes frames, some tenths of a second after the first.
    pub fn started(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// The encoder has gone: `stop` says why.
    pub fn failed(&self) -> bool {
        self.thread.is_finished()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stops; `Finishing::wait` writes the rest.
    pub fn stop(mut self) -> Finishing {
        drop(self.microphone.take());
        let _ = self.sender.send(Message::Stop);
        Finishing {
            dropped: self.dropped,
            path: self.path,
            thread: self.thread,
        }
    }
}

impl Finishing {
    /// Waits until the file is whole. A video without a frame leaves no
    /// file, and is a failure.
    pub fn wait(self) -> Result<Summary, String> {
        let result = self
            .thread
            .join()
            .unwrap_or_else(|_| Err("the recording broke off".into()));
        let empty = std::fs::metadata(&self.path).is_ok_and(|file| file.len() == 0);
        match result {
            Ok(summary) if summary.frames > 0 => Ok(Summary {
                dropped: self.dropped,
                ..summary
            }),
            other => {
                // What an encoder that failed on the way had written stays.
                if empty || other.is_ok() {
                    let _ = std::fs::remove_file(&self.path);
                }
                Err(other
                    .err()
                    .unwrap_or_else(|| "the camera sent no video".into()))
            }
        }
    }
}

/// The bytes free for this user where `path` will be.
pub fn room(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let folder = std::ffi::CString::new(path.parent()?.as_os_str().as_bytes()).ok()?;
    // SAFETY: an all-zero statvfs is valid and statvfs fills it.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a C string and the struct above.
    (unsafe { libc::statvfs(folder.as_ptr(), &mut stat) } == 0)
        .then(|| stat.f_bavail as u64 * stat.f_frsize as u64)
}

/// How `width` x `height` is encoded: x264's preset, its threads and the
/// most kilobits a second.
///
/// Measured on opal (two A76 at 2.2 GHz, six A55 at 2.0): 1280x720 takes
/// `superfast` 27 ms of an A76 a frame on hard, noisy pictures, so 30 frames
/// a second take about one core; 1920x1080 takes `ultrafast` 33 ms, and
/// `superfast` 80, more than both A76 have.
fn quality(width: u32, height: u32) -> (&'static str, u32, u32) {
    if width * height > 1280 * 720 {
        ("ultrafast", 3, 20_000)
    } else {
        ("superfast", 2, 10_000)
    }
}

fn encoder(options: &Options) -> Command {
    let (preset, threads, most) = quality(options.width, options.height);
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        // The stream says all there is to know: look at no more of it.
        .args(["-probesize", "32", "-analyzeduration", "0"])
        // A player turns the video; ffmpeg would do it on the CPU.
        .arg("-noautorotate")
        .args(["-display_rotation:v:0", &format!("-{}", options.rotation)])
        .args(["-f", "matroska", "-i", "pipe:0"])
        .args(["-map", "0:v:0", "-map", "0:a:0?"])
        .args(["-fps_mode", "passthrough", "-c:v", "libx264"])
        .args(["-preset", preset, "-threads", &threads.to_string()])
        .args(["-crf", "23", "-maxrate", &format!("{most}k")])
        .args(["-bufsize", &format!("{}k", 2 * most), "-g", "60"])
        .args(["-colorspace", "bt709", "-color_primaries", "bt709"])
        .args(["-color_trc", "bt709", "-color_range", "tv"])
        .args(["-video_track_timescale", "90000"])
        .args(["-c:a", "aac", "-b:a", "128k"])
        // Without delay_moov, B-frames put the picture 50 ms after the sound.
        .args(["-movflags", "+hybrid_fragmented+delay_moov", "-f", "mp4"])
        // Each fragment, two seconds, goes to the file at once.
        .args(["-flush_packets", "1"])
        .arg(&options.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    ffmpeg
}

fn microphone() -> Command {
    let mut parec = Command::new("parec");
    parec
        .args(["--raw", "--format=s16le", "--channels=2"])
        .arg(format!("--rate={RATE}"))
        .arg("--latency-msec=20")
        .args(["--client-name=Camera", "--stream-name=Video"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    parec
}

/// Passes on what the microphone gives until it ends.
fn listen(mut output: impl Read, sender: &Sender<Message>) {
    let mut block = vec![0; BLOCK];
    let mut held = 0;
    while let Ok(read @ 1..) = output.read(&mut block[held..]) {
        held += read;
        let whole = held / SAMPLE * SAMPLE;
        if whole == 0 {
            continue;
        }
        let samples = block[..whole].to_vec();
        block.copy_within(whole..held, 0);
        held -= whole;
        if sender.send(Message::Sound(now(), samples)).is_err() {
            return;
        }
    }
}

struct Writer<W: Write> {
    matroska: Matroska<W>,
    sound: Sound,
    /// When the encoder had read the first frame. It takes a while to
    /// start, so the video goes on with the first frame after that, as if
    /// it had followed at once.
    from: u64,
    /// The time the video starts, once a second frame has said so.
    start: Option<u64>,
    /// The last frame's, from the start.
    last: u64,
    frames: u64,
}

impl<W: Write> Writer<W> {
    fn frame(&mut self, time: u64, nv12: &[u8]) -> io::Result<()> {
        if self.frames == 0 {
            self.matroska.block(1, 0, nv12)?;
            self.matroska.out.flush()?;
            self.frames = 1;
            self.from = now();
            return Ok(());
        }
        if self.start.is_none() && time < self.from {
            return Ok(());
        }
        let start = *self.start.get_or_insert(time - STEP.min(time));
        // Times go up, by at least the 10 us the stream counts in.
        let at = time.saturating_sub(start).max(self.last + TICK);
        self.matroska.block(1, at, nv12)?;
        self.last = at;
        self.frames += 1;
        if self.matroska.sound
            && let Some(silence) = self.sound.missing(at as i64)
        {
            self.samples(&vec![0; silence * SAMPLE])?;
        }
        Ok(())
    }

    fn sound(&mut self, arrived: u64, samples: &[u8]) -> io::Result<()> {
        // What came before the first frame only says when the sound is.
        let (silence, skip) = self
            .sound
            .arrived(arrived, samples.len() / SAMPLE, self.start);
        if silence > 0 {
            self.samples(&vec![0; silence * SAMPLE])?;
        }
        self.samples(&samples[(skip * SAMPLE).min(samples.len())..])
    }

    fn samples(&mut self, samples: &[u8]) -> io::Result<()> {
        // No more than a second a block: silence can be long.
        for block in samples.chunks(RATE as usize * SAMPLE) {
            let at = self.sound.written * 1_000_000 / RATE;
            self.matroska.block(2, at, block)?;
            self.sound.written += (block.len() / SAMPLE) as u64;
        }
        Ok(())
    }
}

/// When the microphone's samples are on the frames' clock.
///
/// The samples come without a time. That of the first follows from every
/// block that arrives: its arrival less the samples so far. Blocks arrive
/// late, never early, so the least over a few seconds is the best guess. It
/// moves when samples were lost, and slowly as the two clocks drift.
#[derive(Default)]
struct Sound {
    /// Samples arrived.
    arrived: u64,
    /// For the last blocks: their arrival, and when the first sample would
    /// have been.
    firsts: std::collections::VecDeque<(u64, i64)>,
    /// Samples written, from the video's start.
    written: u64,
    /// Samples of the microphone were written.
    heard: bool,
}

impl Sound {
    /// A block of `samples` arrived at `time`, in a video that starts at
    /// `start`. How many samples of silence to write before it, and how many
    /// of its own to leave out.
    fn arrived(&mut self, time: u64, samples: usize, start: Option<u64>) -> (usize, usize) {
        let before = self.arrived;
        self.arrived += samples as u64;
        let first = time as i64 - (self.arrived * 1_000_000 / RATE) as i64;
        self.firsts.push_back((time, first));
        while self
            .firsts
            .front()
            .is_some_and(|&(at, _)| at + WINDOW < time)
        {
            self.firsts.pop_front();
        }
        let first = self
            .firsts
            .iter()
            .map(|&(_, first)| first)
            .min()
            .unwrap_or(first);
        let Some(start) = start else {
            return (0, samples);
        };
        // Where the block belongs, from the video's start, in samples.
        let place = (first - start as i64) * RATE as i64 / 1_000_000 + before as i64;
        let off = place - self.written as i64;
        if self.heard && off.abs() <= OFF * RATE as i64 / 1_000_000 {
            return (0, 0);
        }
        self.heard |= off + samples as i64 > 0;
        if off >= 0 {
            (off as usize, 0)
        } else {
            (0, (-off as usize).min(samples))
        }
    }

    /// The samples of silence to write at `at` microseconds into the video
    /// because the microphone says nothing.
    fn missing(&self, at: i64) -> Option<usize> {
        let behind = at - (self.written * 1_000_000 / RATE) as i64;
        (behind > SILENT).then(|| ((behind - SILENT / 2) * RATE as i64 / 1_000_000) as usize)
    }
}

/// The last line of what a program says that is not empty. Reads on until it
/// ends: a program whose pipe is full would wait for ever.
fn last_line(said: impl Read) -> Option<String> {
    let mut last = None;
    for line in BufReader::new(said).split(b'\n').map_while(Result::ok) {
        let line = String::from_utf8_lossy(&line);
        if !line.trim().is_empty() {
            last = Some(line.trim().to_string());
        }
    }
    last
}

/// Writes messages to the encoder until `Stop`, then waits for it. `errors`
/// gives the last one it told of.
fn write<W: Write>(
    mut writer: Writer<W>,
    mut encoder: Child,
    errors: JoinHandle<Option<String>>,
    messages: &Receiver<Message>,
    spares: &Sender<Vec<u8>>,
    waiting: &AtomicUsize,
    ready: &AtomicBool,
) -> Result<Summary, String> {
    let mut result = writer.matroska.begin();
    while result.is_ok() {
        result = match messages.recv() {
            Ok(Message::Frame(time, nv12)) => {
                let written = writer.frame(time, &nv12);
                waiting.fetch_sub(1, Ordering::AcqRel);
                ready.store(true, Ordering::Release);
                let _ = spares.send(nv12);
                written
            }
            Ok(Message::Sound(arrived, samples)) => writer.sound(arrived, &samples),
            Ok(Message::Stop) | Err(_) => break,
        };
    }
    let result = result.and_then(|()| writer.matroska.out.flush());
    let summary = Summary {
        frames: writer.frames,
        dropped: 0,
        seconds: writer.last as f32 / 1e6,
        sound: writer.sound.heard,
    };
    // Closing the pipe ends the video.
    drop(writer);
    let last = errors.join().ok().flatten();
    let status = encoder.wait().map_err(|error| error.to_string())?;
    match result {
        Ok(()) if status.success() => Ok(summary),
        result => Err(match (last, result) {
            (Some(line), _) => format!("ffmpeg: {line}"),
            (None, Err(error)) => format!("ffmpeg: {error}"),
            (None, Ok(())) => format!("ffmpeg: {status}"),
        }),
    }
}

/// A Matroska stream of raw NV12 and 16-bit samples, as a program reads it
/// from a pipe: nothing in it says how long it is.
struct Matroska<W: Write> {
    out: W,
    width: u32,
    height: u32,
    sound: bool,
}

/// The stream counts time in 10 us.
const TICK: u64 = 10;

/// An element: its id, its size in 8 bytes and its body.
fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(id.len() + 8 + body.len());
    out.extend_from_slice(id);
    out.extend_from_slice(&size(body.len() as u64));
    out.extend_from_slice(body);
    out
}

/// A size in 8 bytes.
fn size(length: u64) -> [u8; 8] {
    (length | 1 << 56).to_be_bytes()
}

fn number(id: &[u8], value: u64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}

impl<W: Write> Matroska<W> {
    fn new(out: W, width: u32, height: u32, sound: bool) -> Self {
        Self {
            out,
            width,
            height,
            sound,
        }
    }

    /// The header.
    fn begin(&mut self) -> io::Result<()> {
        let head = [
            element(&[0x42, 0x82], b"matroska"),
            number(&[0x42, 0x87], 4),
            number(&[0x42, 0x85], 2),
        ]
        .concat();
        self.out
            .write_all(&element(&[0x1a, 0x45, 0xdf, 0xa3], &head))?;
        // A segment that goes on for as long as it does.
        self.out.write_all(&[0x18, 0x53, 0x80, 0x67])?;
        self.out
            .write_all(&[0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff])?;
        self.out.write_all(&element(
            &[0x15, 0x49, 0xa9, 0x66],
            &number(&[0x2a, 0xd7, 0xb1], TICK * 1000),
        ))?;
        let picture = [
            number(&[0xb0], self.width.into()),
            number(&[0xba], self.height.into()),
            element(&[0x2e, 0xb5, 0x24], b"NV12"),
        ]
        .concat();
        let mut tracks = element(
            &[0xae],
            &[
                number(&[0xd7], 1),
                number(&[0x73, 0xc5], 1),
                number(&[0x83], 1),
                number(&[0x9c], 0),
                element(&[0x86], b"V_UNCOMPRESSED"),
                // 30 frames a second, for the encoder's rate control.
                number(&[0x23, 0xe3, 0x83], 33_333_333),
                element(&[0xe0], &picture),
            ]
            .concat(),
        );
        if self.sound {
            let format = [
                element(&[0xb5], &(RATE as f64).to_be_bytes()),
                number(&[0x9f], 2),
                number(&[0x62, 0x64], 16),
            ]
            .concat();
            tracks.extend(element(
                &[0xae],
                &[
                    number(&[0xd7], 2),
                    number(&[0x73, 0xc5], 2),
                    number(&[0x83], 2),
                    number(&[0x9c], 0),
                    element(&[0x86], b"A_PCM/INT/LIT"),
                    element(&[0xe1], &format),
                ]
                .concat(),
            ));
        }
        self.out
            .write_all(&element(&[0x16, 0x54, 0xae, 0x6b], &tracks))
    }

    /// One frame or some samples of `track` at `at` microseconds: a cluster
    /// of their own, as a block's time within one has only 16 bits.
    fn block(&mut self, track: u8, at: u64, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let time = number(&[0xe7], at / TICK);
        let head = [0x80 | track, 0, 0, 0x80];
        let block = (head.len() + data.len()) as u64;
        self.out.write_all(&[0x1f, 0x43, 0xb6, 0x75])?;
        self.out.write_all(&size(time.len() as u64 + 9 + block))?;
        self.out.write_all(&time)?;
        self.out.write_all(&[0xa3])?;
        self.out.write_all(&size(block))?;
        self.out.write_all(&head)?;
        self.out.write_all(data)
    }
}

/// The degrees clockwise a video of a camera mounted at `mounted` is turned
/// when it is taken with the phone's `up` edge up, as steinerd names them.
/// The front camera sees the phone turn the other way round.
pub fn rotation(mounted: u32, up: &str, front: bool) -> u32 {
    let turned = match up {
        "left-up" => 90,
        "bottom-up" => 180,
        "right-up" => 270,
        _ => 0,
    };
    let turned = if front { 360 - turned } else { turned };
    (mounted + turned) % 360
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const START: u64 = 5_000_000;
    /// Samples of a 20 ms block.
    const N: usize = BLOCK / SAMPLE;

    #[test]
    fn sound_before_the_video_is_left_out_and_later_blocks_follow() {
        let mut sound = Sound::default();
        // Blocks from 100 ms before the video on, each 5 ms late, one 60.
        let mut written = 0;
        for block in 0..50u64 {
            let end = START - 100_000 + (block + 1) * 20_000;
            let late = if block == 20 { 60_000 } else { 5_000 };
            let started = (end + late > START).then_some(START);
            let (silence, skip) = sound.arrived(end + late, N, started);
            sound.written += (silence + N - skip) as u64;
            written += silence + N - skip;
            if block > 6 {
                assert_eq!((silence, skip), (0, 0), "block {block}");
            }
        }
        // 900 ms of the 1000 are in the video, 5 ms off for the delay.
        let expected = (RATE * 905 / 1000) as i64;
        assert!((written as i64 - expected).abs() < 100, "{written}");
    }

    #[test]
    fn sound_that_starts_after_the_video_comes_after_silence() {
        let mut sound = Sound::default();
        assert_eq!(sound.missing(0), None);
        let (silence, skip) = sound.arrived(START + 320_000, N, Some(START));
        assert_eq!((silence, skip), (RATE as usize * 300 / 1000, 0));
    }

    #[test]
    fn lost_samples_become_silence() {
        let mut sound = Sound::default();
        let mut silences = 0;
        for block in 0..400u64 {
            // From block 100 on, half a second is missing.
            let gap = if block >= 100 { 500_000 } else { 0 };
            let (silence, skip) = sound.arrived(START + (block + 1) * 20_000 + gap, N, Some(START));
            sound.written += (silence + N - skip) as u64;
            silences += silence;
            assert_eq!(skip, 0);
        }
        assert_eq!(silences, RATE as usize / 2);
    }

    #[test]
    fn a_microphone_that_says_nothing_does_not_stop_the_video() {
        let mut sound = Sound::default();
        assert_eq!(sound.missing(600_000), None);
        let silence = sound.missing(800_000).unwrap();
        assert_eq!(silence, RATE as usize * 450 / 1000);
        sound.written += silence as u64;
        assert_eq!(sound.missing(900_000), None);
        // It speaks late: what the silence took is left out.
        let (silence, skip) = sound.arrived(START + 460_000, N, Some(START));
        assert_eq!((silence, skip), (0, RATE as usize / 100));
    }

    /// An app drops its recording without stopping it.
    #[test]
    fn the_microphone_ends_with_the_recording() {
        let mut child = Command::new("cat")
            .arg("/dev/zero")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.stdout.take().unwrap();
        let microphone = Microphone(child);
        let (sender, messages) = channel();
        let listens = std::thread::spawn(move || listen(output, &sender));
        assert!(matches!(messages.recv(), Ok(Message::Sound(..))));
        drop(microphone);
        // Nothing holds the channel any more: the writer would end.
        while messages.recv_timeout(Duration::from_secs(10)).is_ok() {}
        listens.join().unwrap();
        assert!(messages.try_recv().is_err());
    }

    /// More errors than the pipe holds, before anything is read.
    #[test]
    fn an_encoder_that_says_a_lot_does_not_hang() {
        let mut encoder = Command::new("sh")
            .arg("-c")
            .arg("yes error | head -c 300000 >&2; echo the last >&2; cat > /dev/null; exit 1")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pipe = encoder.stdin.take().unwrap();
        let said = encoder.stderr.take().unwrap();
        let errors = std::thread::spawn(move || last_line(said));
        let writer = Writer {
            matroska: Matroska::new(pipe, 640, 480, false),
            sound: Sound::default(),
            from: 0,
            start: None,
            last: 0,
            frames: 0,
        };
        let (sender, messages) = channel();
        let (spares, _spare) = channel();
        for n in 0..4 {
            let frame = vec![0; 640 * 480 * 3 / 2];
            sender.send(Message::Frame(n * STEP, frame)).unwrap();
        }
        sender.send(Message::Stop).unwrap();
        let (done, result) = channel();
        std::thread::spawn(move || {
            let (waiting, ready) = (AtomicUsize::new(4), AtomicBool::new(false));
            let _ = done.send(write(
                writer, encoder, errors, &messages, &spares, &waiting, &ready,
            ));
        });
        let result = result.recv_timeout(Duration::from_secs(20));
        assert_eq!(result.unwrap(), Err("ffmpeg: the last".into()));
    }

    #[test]
    fn a_phone_on_its_side_films_upright() {
        for (up, back, front) in [
            ("normal", 90, 270),
            ("undefined", 90, 270),
            ("left-up", 180, 180),
            ("bottom-up", 270, 90),
            ("right-up", 0, 0),
        ] {
            assert_eq!(rotation(90, up, false), back, "{up}");
            assert_eq!(rotation(270, up, true), front, "{up}");
        }
    }

    #[test]
    fn sizes_take_eight_bytes() {
        assert_eq!(size(0), [1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(size(0x1234), [1, 0, 0, 0, 0, 0, 0x12, 0x34]);
    }
}
