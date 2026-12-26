//! The lamp beside the back cameras: steady for a video, or as a flash. For
//! that it burns at its brightest while a photo is metered, and then the LED's
//! strobe gives a short and much brighter pulse, in which the photo is taken
//! (`pulse`). Where braun may not use the strobe, or it fails, the photo is
//! taken in the lamp's light.
//!
//! Whatever ends the light, the lamp goes back to what it was: the camera
//! closing, the client dying, no client taking frames any more, and, through
//! a note beside the service, braun itself being stopped or killed. Without a
//! place for that note there is no light.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::camera::Camera;
use crate::isp::{Exposure, Rendering};
use crate::proto;
use crate::pulse::{self, Plan};
use crate::record::now;

const LEDS: &str = "/sys/class/leds";
/// The kernel's name for a white flash LED, maybe with a number after it.
const FLASH: &str = "white:flash";
/// The longest the lamp burns while no client takes the camera's frames.
const ALONE: Duration = Duration::from_secs(15);
/// Before a flash photo, the frames exposure and white balance have at least
/// and at most to settle in the light, and those without a change that count
/// as settled.
const SETTLES: usize = 10;
const SETTLES_MOST: usize = 45;
const REST: usize = 4;
/// Microseconds x gain to start from in the light: coming down from a dark
/// room's would take too long.
const LIT_AT_MOST: f32 = 100_000.0;
/// The automatic flash burns when the scene as metered takes more
/// microseconds x gain than this. For a lens around f/1.8 that is some 25 lux,
/// a room with one dim lamp: 30 ms at ten times the gain, where hands blur a
/// photo and noise eats the detail.
const DARK: f32 = 300_000.0;
/// So many frames after the camera opened, exposure has found out how dark it
/// is: until then a photo with the automatic flash waits for it to rest.
const OPENING: usize = 30;
/// The time between two pulses. Then the LED gets no more over time than the
/// 0.4 A it is made to burn at steadily: 1 A for 0.4 s in each second.
const COOL: Duration = Duration::from_secs(1);
/// How long the strobe may stay busy with the lamp, which the kernel puts out
/// a little after it was told to.
const BUSY: Duration = Duration::from_millis(50);
/// The one fault that is none: the last pulse was ended by its timeout.
const TIMED_OUT: &str = "flash-timeout-exceeded";

/// When each LED last gave a pulse.
static PULSED: Mutex<BTreeMap<PathBuf, Instant>> = Mutex::new(BTreeMap::new());

/// The LED, and the note of what it was before.
#[derive(Clone)]
pub struct Lamp {
    brightness: PathBuf,
    most: u32,
    note: PathBuf,
    strobe: Option<Strobe>,
}

/// The LED's strobe, if braun may use it.
#[derive(Clone)]
struct Strobe {
    led: PathBuf,
    /// The most the kernel allows, in microamperes and microseconds.
    brightness: u32,
    timeout: u32,
}

impl Strobe {
    fn find(led: &Path) -> Option<Self> {
        let ours = |name: &str| OpenOptions::new().write(true).open(led.join(name)).is_ok();
        let strobe = Self {
            led: led.to_path_buf(),
            brightness: number(&led.join("max_flash_brightness")).ok()?,
            timeout: number(&led.join("max_flash_timeout")).ok()?,
        };
        (strobe.brightness > 0
            && strobe.timeout > 0
            && ["flash_brightness", "flash_timeout", "flash_strobe"]
                .into_iter()
                .all(ours))
        .then_some(strobe)
    }

    fn set(&self, name: &str, value: u32) -> io::Result<()> {
        fs::write(self.led.join(name), value.to_string())
    }

    /// What is wrong with the LED, if anything.
    fn fault(&self) -> Option<String> {
        let faults = match fs::read_to_string(self.led.join("flash_fault")) {
            Ok(faults) => faults,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => return Some(error.to_string()),
        };
        let faults: Vec<&str> = faults
            .split_whitespace()
            .filter(|&fault| fault != TIMED_OUT)
            .collect();
        (!faults.is_empty()).then(|| faults.join(" "))
    }

    /// Starts the pulse. The lamp has just been put out; the kernel refuses
    /// while it still burns.
    fn on(&self) -> io::Result<()> {
        let until = Instant::now() + BUSY;
        loop {
            match self.set("flash_strobe", 1) {
                Err(error)
                    if error.kind() == io::ErrorKind::ResourceBusy && Instant::now() < until =>
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
                done => return done,
            }
        }
    }

    /// Ends the pulse, also one its timeout has ended: until then the kernel
    /// lights no lamp.
    fn off(&self) -> io::Result<()> {
        match number(&self.led.join("flash_strobe")) {
            Ok(0) => Ok(()),
            _ => self.set("flash_strobe", 0),
        }
    }

    fn cool(&self) -> bool {
        PULSED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&self.led)
            .is_none_or(|last| last.elapsed() >= COOL)
    }

    /// The LED is on, or was until now.
    fn warm(&self) {
        PULSED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.led.clone(), Instant::now());
    }
}

fn number(path: &Path) -> io::Result<u32> {
    fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(io::Error::other)
}

impl Lamp {
    /// The phone's lamp, if braun may switch it and can be sure to switch it
    /// off again.
    pub fn find() -> Option<Self> {
        // As systemd gives it for the service's RuntimeDirectory.
        let run = std::env::var_os("RUNTIME_DIRECTORY")?;
        let run = std::env::split_paths(&run).next()?;
        Self::find_in(Path::new(LEDS), &run)
    }

    fn find_in(leds: &Path, run: &Path) -> Option<Self> {
        let mut names: Vec<PathBuf> = fs::read_dir(leds)
            .ok()?
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(FLASH))
            })
            .collect();
        names.sort_unstable();
        names.into_iter().find_map(|led| {
            let lamp = Self {
                brightness: led.join("brightness"),
                most: number(&led.join("max_brightness")).ok()?,
                note: run.join("lamp"),
                strobe: Strobe::find(&led),
            };
            let ours = OpenOptions::new().write(true).open(&lamp.brightness);
            (lamp.most > 0 && ours.is_ok() && run.is_dir()).then_some(lamp)
        })
    }

    fn set(&self, level: u32) -> io::Result<()> {
        fs::write(&self.brightness, level.to_string())
    }

    /// Lights the lamp at `level` until the `Lit` is dropped.
    fn light(&self, level: u32, alone: Duration) -> io::Result<Lit> {
        self.restore()?;
        let before = number(&self.brightness)?;
        fs::write(&self.note, format!("{before} {level}"))?;
        self.set(level)?;
        let lit = Lit {
            lamp: self.clone(),
            level,
            burning: Arc::new((Mutex::new(Some(Instant::now())), Condvar::new())),
        };
        // What the driver made of it.
        let ours = number(&self.brightness)?;
        fs::write(&self.note, format!("{before} {ours}"))?;
        let (lamp, burning) = (self.clone(), lit.burning.clone());
        std::thread::Builder::new()
            .name("lamp".into())
            .spawn(move || lamp.watch(&burning, alone))?;
        Ok(lit)
    }

    /// Puts the lamp back to what it was before braun lit it, unless someone
    /// else has set it since.
    pub fn restore(&self) -> io::Result<()> {
        let note = match fs::read_to_string(&self.note) {
            Ok(note) => note,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        // First: while it is on, the lamp cannot be set.
        let strobe = self.strobe.as_ref().map_or(Ok(()), Strobe::off);
        let mut levels = note
            .split(' ')
            .map(|level| level.trim().parse::<u32>().ok());
        // A note cut short was written just before the lamp was lit.
        let before = levels.next().flatten().unwrap_or(0);
        let ours = levels.next().flatten();
        match (ours, number(&self.brightness)) {
            (Some(ours), Ok(now)) if now != ours => {}
            _ => self.set(before)?,
        }
        fs::remove_file(&self.note)?;
        strobe
    }

    /// Puts the lamp out for a pulse of `strobe` and starts it. Returns from
    /// when until when it surely burns, in microseconds of `now`. What the
    /// lamp was before stays noted: `restore` ends the pulse too.
    fn pulse(&self, strobe: &Strobe) -> io::Result<(u64, u64)> {
        let note = fs::read_to_string(&self.note)?;
        let before = note.split(' ').next().unwrap_or("0");
        strobe.set("flash_brightness", strobe.brightness)?;
        strobe.set("flash_timeout", strobe.timeout)?;
        fs::write(&self.note, format!("{before} 0"))?;
        self.set(0)?;
        let started = now();
        strobe.warm();
        strobe.on()?;
        // The kernel returns once the LED is at its brightness. Its timer may
        // be a little fast.
        Ok((now(), started + u64::from(strobe.timeout) * 95 / 100))
    }

    fn out(&self) {
        if let Err(error) = self.restore() {
            eprintln!("braun: the lamp does not go off: {error}");
        }
    }

    /// Puts the lamp out once it burned for `alone` with no one there.
    fn watch(&self, (burning, change): &Burning, alone: Duration) {
        let mut burning = burning.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some(seen) = *burning {
            let left = (seen + alone).saturating_duration_since(Instant::now());
            if left == Duration::ZERO {
                eprintln!("braun: no one takes the frames: the lamp goes off");
                self.out();
                *burning = None;
                return;
            }
            burning = change
                .wait_timeout(burning, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// When the client was last there; none once the lamp is out.
type Burning = (Mutex<Option<Instant>>, Condvar);

/// The lamp burns as long as this lives.
struct Lit {
    lamp: Lamp,
    level: u32,
    burning: Arc<Burning>,
}

impl Lit {
    fn burning(&self) -> MutexGuard<'_, Option<Instant>> {
        self.burning
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The client is there. Whether the lamp still burns.
    fn seen(&self) -> bool {
        let mut burning = self.burning();
        if let Some(seen) = burning.as_mut() {
            *seen = Instant::now();
        }
        burning.is_some()
    }
}

impl Drop for Lit {
    fn drop(&mut self) {
        if self.burning().take().is_some() {
            self.lamp.out();
        }
        self.burning.1.notify_all();
    }
}

/// A flash photo on its way.
struct Flash {
    frames: usize,
    quiet: usize,
    /// How the preview was exposed and rendered without the light.
    before: (Exposure, Rendering),
}

impl Flash {
    fn settled(&self) -> bool {
        (self.frames >= SETTLES && self.quiet >= REST) || self.frames >= SETTLES_MOST
    }
}

/// The light of an open camera, as its client asks for it. Dropped with the
/// camera, and with it the lamp goes out.
pub struct Light {
    lamp: Option<Lamp>,
    asked: u8,
    lit: Option<Lit>,
    flash: Option<Flash>,
    /// Frames since the exposure last changed.
    rest: usize,
    /// Frames since the camera opened, up to `OPENING`.
    opened: usize,
    /// The strobe failed: this camera's other photos do without.
    failed: bool,
}

impl Light {
    /// For a camera beside `lamp`, or one without.
    pub fn new(lamp: Option<Lamp>) -> Self {
        Self {
            lamp,
            asked: proto::LIGHT_OFF,
            lit: None,
            flash: None,
            rest: 0,
            opened: 0,
            failed: false,
        }
    }

    /// The client asks for `light`; one braun does not know is none.
    pub fn ask(&mut self, light: u8) {
        self.asked = light;
        if self.flash.is_none() {
            self.steady();
        }
    }

    /// Lights the lamp or puts it out, as asked for between photos.
    fn steady(&mut self) {
        if self.asked == proto::LIGHT_ON {
            // Half its brightness, as a torch: it may burn for minutes.
            self.burn(|most| most.div_ceil(2));
        } else {
            self.lit = None;
        }
    }

    /// The lamp burns at the `level` for its most, if there is one.
    fn burn(&mut self, level: impl Fn(u32) -> u32) -> bool {
        let Some(lamp) = &self.lamp else {
            return false;
        };
        let level = level(lamp.most);
        if self
            .lit
            .as_ref()
            .is_some_and(|lit| lit.level == level && lit.seen())
        {
            return true;
        }
        self.lit = None;
        match lamp.light(level, ALONE) {
            Ok(lit) => self.lit = Some(lit),
            Err(error) => {
                eprintln!("braun: the lamp does not light: {error}");
                lamp.out();
            }
        }
        self.lit.is_some()
    }

    /// The client takes frames: the lamp may go on burning, and burns again
    /// if it went out meanwhile.
    pub fn seen(&mut self) {
        if self.lit.as_ref().is_some_and(|lit| !lit.seen()) {
            self.steady();
        }
    }

    /// Whether the next photo has to wait until it is known if it needs the
    /// automatic flash: exposure, `stops` of it the user's, is on its way up.
    pub fn undecided(&self, exposure: Exposure, stops: f32, camera: &Camera) -> bool {
        self.asked == proto::LIGHT_AUTO
            && self.lamp.is_some()
            && self.rest < REST
            && self.opened < OPENING
            && !dark(exposure, stops, camera)
    }

    /// A photo is next. If it wants a flash, or the automatic one and it is
    /// dark, lights it and returns the exposure to start metering from.
    /// `stops` of the `exposure` are the user's.
    pub fn photo(
        &mut self,
        exposure: Exposure,
        stops: f32,
        rendering: &Rendering,
        camera: &Camera,
    ) -> Option<Exposure> {
        let wanted = match self.asked {
            proto::LIGHT_FLASH => true,
            proto::LIGHT_AUTO => dark(exposure, stops, camera),
            _ => false,
        };
        if *pulse::LOG {
            eprintln!(
                "braun: flash: asked for {}, metered {:.0} us x gain with {stops:+.1} stops, dark over {DARK:.0}: {}",
                self.asked,
                exposure.total(camera),
                if wanted { "flash" } else { "none" }
            );
        }
        if !wanted || !self.burn(|most| most) {
            return None;
        }
        self.flash = Some(Flash {
            frames: 0,
            quiet: 0,
            before: (exposure, *rendering),
        });
        Some(Exposure::of(
            exposure.total(camera).min(LIT_AT_MOST),
            camera,
        ))
    }

    /// Another frame, with or without its exposure `changing`. Whether the
    /// flash's light has just been settled in.
    pub fn frame(&mut self, changing: bool) -> bool {
        self.rest = if changing { 0 } else { self.rest + 1 };
        self.opened = (self.opened + 1).min(OPENING);
        let Some(flash) = &mut self.flash else {
            return false;
        };
        let before = flash.settled();
        flash.frames += 1;
        flash.quiet = if changing { 0 } else { flash.quiet + 1 };
        !before && flash.settled()
    }

    /// Whether a photo can be taken as far as the light goes.
    pub fn settled(&self) -> bool {
        self.flash.as_ref().is_none_or(Flash::settled) && self.strobe().is_none_or(Strobe::cool)
    }

    /// The strobe, if the photo on its way is to be taken in its light.
    fn strobe(&self) -> Option<&Strobe> {
        self.flash.as_ref()?;
        let lamp = self.lamp.as_ref().filter(|_| !self.failed)?;
        lamp.strobe.as_ref()
    }

    /// How the photo on its way is exposed in a pulse, metered as `exposure`
    /// in the lamp's light; `None` when it is taken in that.
    pub fn plan(&mut self, exposure: Exposure, camera: &Camera) -> Option<Plan> {
        if self.refused() {
            return None;
        }
        let flash = self.flash.as_ref()?;
        if *pulse::LOG {
            eprintln!(
                "braun: flash: metered {:.0} us x gain in the lamp's light after {} frames",
                exposure.total(camera),
                flash.frames
            );
        }
        Some(Plan::new(flash.before.0, exposure, camera))
    }

    /// Whether there is no strobe to use, or it says something is wrong.
    fn refused(&mut self) -> bool {
        let Some(strobe) = self.strobe() else {
            return true;
        };
        let fault = strobe.fault();
        if let Some(fault) = &fault {
            eprintln!("braun: the flash's strobe is not used: {fault}");
            self.failed = true;
        }
        fault.is_some()
    }

    /// Starts the pulse; from when until when it burns.
    pub fn fire(&mut self) -> Option<(u64, u64)> {
        let strobe = self.strobe()?;
        match self.lamp.as_ref()?.pulse(strobe) {
            Ok(burns) => Some(burns),
            Err(error) => {
                eprintln!("braun: the flash gives no pulse: {error}");
                self.failed = true;
                None
            }
        }
    }

    /// The frames of the pulse are in: it ends.
    pub fn fired(&mut self) {
        if let Some(strobe) = self.strobe() {
            strobe.warm();
        }
        self.lit = None;
        // For the next photo; whether this one is any good its frames say.
        self.refused();
    }

    /// The pulse gave no photo: the lamp lights it after all.
    pub fn relight(&mut self) {
        self.failed = true;
        self.lit = None;
        self.burn(|most| most);
    }

    /// The photo is taken: the flash goes out. Returns how the preview was
    /// before it.
    pub fn taken(&mut self) -> Option<(Exposure, Rendering)> {
        let flash = self.flash.take()?;
        self.steady();
        Some(flash.before)
    }
}

/// Whether a scene metered as `exposure`, `stops` of it the user's, is dark.
/// A camera with little gain never gets to `DARK`: for it, dark is where it
/// can do no more.
fn dark(exposure: Exposure, stops: f32, camera: &Camera) -> bool {
    exposure.total(camera) / stops.exp2() > DARK || exposure.spent(camera)
}

/// Puts the lamp back if a braun before this one could not.
pub fn put_out() {
    if let Some(lamp) = Lamp::find() {
        lamp.out();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::tests::camera;
    use crate::proto::{LIGHT_AUTO, LIGHT_FLASH, LIGHT_OFF, LIGHT_ON};

    /// Directories that stand in for the LEDs and the service's own.
    struct Phone(PathBuf);

    impl Phone {
        fn new(name: &str, level: u32) -> Self {
            let phone = Self(
                std::env::temp_dir().join(format!("braun-lamp-{name}-{}", std::process::id())),
            );
            let _ = fs::remove_dir_all(&phone.0);
            for led in ["leds/lcd-backlight", "leds/white:flash", "run"] {
                fs::create_dir_all(phone.0.join(led)).unwrap();
            }
            for led in ["lcd-backlight", "white:flash"] {
                let led = phone.0.join("leds").join(led);
                fs::write(led.join("max_brightness"), "7\n").unwrap();
                fs::write(led.join("brightness"), format!("{level}\n")).unwrap();
            }
            phone
        }

        fn lamp(&self) -> Lamp {
            Lamp::find_in(&self.0.join("leds"), &self.0.join("run")).expect("a lamp")
        }

        /// Adds a strobe, as the kernel shows one.
        fn strobe(&self) {
            for (name, value) in [
                ("max_flash_brightness", "1000000"),
                ("max_flash_timeout", "384000"),
                ("flash_brightness", "50000"),
                ("flash_timeout", "64000"),
                ("flash_strobe", "0"),
                ("flash_fault", ""),
            ] {
                fs::write(self.led().join(name), format!("{value}\n")).unwrap();
            }
        }

        fn led(&self) -> PathBuf {
            self.0.join("leds/white:flash")
        }

        /// The lamp, and the strobe's brightness, timeout and state.
        fn led_is(&self) -> (u32, [u32; 3]) {
            let strobe = ["flash_brightness", "flash_timeout", "flash_strobe"]
                .map(|name| number(&self.led().join(name)).unwrap());
            (self.level(), strobe)
        }

        fn level(&self) -> u32 {
            number(&self.0.join("leds/white:flash/brightness")).unwrap()
        }

        fn noted(&self) -> bool {
            self.0.join("run/lamp").exists()
        }
    }

    impl Drop for Phone {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_lamp_goes_back_to_what_it_was_with_the_camera() {
        for before in [0, 2] {
            let phone = Phone::new("back", before);
            let mut light = Light::new(Some(phone.lamp()));
            assert_eq!(phone.level(), before);
            light.ask(LIGHT_ON);
            assert_eq!((phone.level(), phone.noted()), (4, true));
            light.ask(LIGHT_ON);
            assert_eq!(phone.level(), 4);
            light.ask(LIGHT_OFF);
            assert_eq!((phone.level(), phone.noted()), (before, false));
            light.ask(LIGHT_ON);
            // The client crashes, the camera fails: the session ends.
            drop(light);
            assert_eq!((phone.level(), phone.noted()), (before, false));
        }
    }

    #[test]
    fn a_light_braun_does_not_know_is_none() {
        let phone = Phone::new("unknown", 0);
        let mut light = Light::new(Some(phone.lamp()));
        light.ask(LIGHT_ON);
        light.ask(9);
        assert_eq!(phone.level(), 0);
    }

    /// The user switches the torch meanwhile: that stays.
    #[test]
    fn what_others_set_is_left_alone() {
        let phone = Phone::new("others", 3);
        let mut light = Light::new(Some(phone.lamp()));
        light.ask(LIGHT_ON);
        phone.lamp().set(0).unwrap();
        drop(light);
        assert_eq!((phone.level(), phone.noted()), (0, false));
    }

    /// braun is killed: nothing is dropped, and the service's last command or
    /// the next braun puts the lamp back.
    #[test]
    fn the_lamp_goes_out_after_a_killed_braun() {
        for before in [0, 1] {
            let phone = Phone::new("killed", before);
            let mut light = Light::new(Some(phone.lamp()));
            light.ask(LIGHT_ON);
            std::mem::forget(light);
            assert_eq!(phone.level(), 4);
            phone.lamp().restore().unwrap();
            assert_eq!((phone.level(), phone.noted()), (before, false));
            // And only once.
            phone.lamp().set(5).unwrap();
            phone.lamp().restore().unwrap();
            assert_eq!(phone.level(), 5);
        }
    }

    #[test]
    fn without_anyone_there_the_lamp_goes_out() {
        let phone = Phone::new("alone", 0);
        let lit = phone.lamp().light(4, Duration::from_millis(200)).unwrap();
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(100));
            assert!(lit.seen());
        }
        assert_eq!(phone.level(), 4);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!((phone.level(), phone.noted()), (0, false));
        assert!(!lit.seen());
        // It is not braun's any more.
        phone.lamp().set(2).unwrap();
        drop(lit);
        assert_eq!(phone.level(), 2);
    }

    #[test]
    fn without_a_lamp_or_a_place_for_the_note_there_is_no_light() {
        let phone = Phone::new("none", 0);
        let (leds, run) = (phone.0.join("leds"), phone.0.join("run"));
        assert!(Lamp::find_in(&leds, &phone.0.join("gone")).is_none());
        fs::remove_dir_all(leds.join("white:flash")).unwrap();
        assert!(Lamp::find_in(&leds, &run).is_none());
        let mut light = Light::new(None);
        light.ask(LIGHT_FLASH);
        let camera = camera(320, 240);
        let rendering = Rendering::neutral(&camera.colour);
        let exposure = Exposure::of(50_000.0, &camera);
        assert!(light.photo(exposure, 0.0, &rendering, &camera).is_none());
        assert!(light.settled() && light.taken().is_none());
    }

    #[test]
    fn a_flash_burns_for_its_photo_only() {
        let phone = Phone::new("flash", 0);
        let camera = camera(320, 240);
        let rendering = Rendering::neutral(&camera.colour);
        let dark = Exposure::of(3e6, &camera);
        let mut light = Light::new(Some(phone.lamp()));
        light.ask(LIGHT_FLASH);
        assert_eq!(phone.level(), 0);
        let start = light
            .photo(dark, 0.0, &rendering, &camera)
            .expect("a flash");
        assert_eq!(phone.level(), 7);
        assert!(start.total(&camera) < 101_000.0);
        // The exposure changes for a while, then rests.
        let mut frames = 0;
        while !light.frame(frames < 20 && frames % 3 == 0) {
            assert!(!light.settled());
            frames += 1;
        }
        assert!((20..26).contains(&frames), "{frames}");
        assert!(light.settled());
        // Asked for meanwhile, it counts after the photo.
        light.ask(LIGHT_ON);
        assert_eq!(phone.level(), 7);
        let (before, _) = light.taken().unwrap();
        assert_eq!(before.total(&camera), dark.total(&camera));
        assert_eq!(phone.level(), 4);
        light.ask(LIGHT_OFF);
        assert_eq!(phone.level(), 0);
    }

    #[test]
    fn a_flash_does_not_wait_for_ever() {
        let phone = Phone::new("restless", 0);
        let camera = camera(320, 240);
        let rendering = Rendering::neutral(&camera.colour);
        let mut light = Light::new(Some(phone.lamp()));
        light.ask(LIGHT_FLASH);
        light.photo(Exposure::of(1e5, &camera), 0.0, &rendering, &camera);
        let frames = (0..200).take_while(|_| !light.frame(true)).count();
        assert_eq!(frames + 1, SETTLES_MOST);
        // The client dies before the photo.
        drop(light);
        assert_eq!(phone.level(), 0);
    }

    /// A flash photo on its way whose lamp has settled.
    fn flashing(phone: &Phone, camera: &Camera) -> Light {
        let mut light = Light::new(Some(phone.lamp()));
        light.ask(LIGHT_FLASH);
        let rendering = Rendering::neutral(&camera.colour);
        light
            .photo(Exposure::of(3e6, camera), 0.0, &rendering, camera)
            .expect("a flash");
        while !light.frame(false) {}
        light
    }

    #[test]
    fn the_pulse_takes_over_from_the_lamp_and_ends() {
        let phone = Phone::new("pulse", 2);
        phone.strobe();
        let camera = camera(320, 240);
        let mut light = flashing(&phone, &camera);
        assert_eq!(phone.led_is(), (7, [50_000, 64_000, 0]));
        assert!(light.settled());
        assert!(light.plan(Exposure::of(4e5, &camera), &camera).is_some());
        let called = now();
        let (on, off) = light.fire().expect("a pulse");
        // Never with the lamp, and never over what the kernel allows.
        assert_eq!(phone.led_is(), (0, [1_000_000, 384_000, 1]));
        assert!(on >= called && off > on && off < called + 384_000);
        light.fired();
        assert_eq!(phone.led_is(), (2, [1_000_000, 384_000, 0]));
        assert!(!phone.noted());
        light.taken().unwrap();
        // The next one lets the LED cool, however soon the light settles.
        let rendering = Rendering::neutral(&camera.colour);
        light.photo(Exposure::of(3e6, &camera), 0.0, &rendering, &camera);
        while !light.frame(false) {}
        assert!(!light.settled());
        std::thread::sleep(COOL);
        assert!(light.settled());
    }

    /// braun is killed in the pulse: the kernel lights no lamp before the
    /// strobe is off, and does not count its timeout as that.
    #[test]
    fn the_pulse_ends_after_a_killed_braun() {
        let phone = Phone::new("killed-pulse", 3);
        phone.strobe();
        let camera = camera(320, 240);
        let mut light = flashing(&phone, &camera);
        light.fire().unwrap();
        std::mem::forget(light);
        phone.lamp().restore().unwrap();
        assert_eq!((phone.led_is().1[2], phone.level()), (0, 3));
        assert!(!phone.noted());
        // And when only the session ends.
        let mut light = flashing(&phone, &camera);
        light.fire().unwrap();
        drop(light);
        assert_eq!((phone.led_is().1[2], phone.level()), (0, 3));
    }

    #[test]
    fn without_a_working_strobe_the_lamp_is_the_flash() {
        let camera = camera(320, 240);
        let metered = Exposure::of(4e5, &camera);
        // The kernel has none, or braun may not use it.
        let phone = Phone::new("strobeless", 0);
        assert!(flashing(&phone, &camera).plan(metered, &camera).is_none());
        phone.strobe();
        fs::remove_file(phone.led().join("flash_strobe")).unwrap();
        fs::create_dir(phone.led().join("flash_strobe")).unwrap();
        assert!(flashing(&phone, &camera).plan(metered, &camera).is_none());

        // The LED says something is wrong; that a pulse timed out is not.
        let phone = Phone::new("faulty", 0);
        phone.strobe();
        let fault = phone.led().join("flash_fault");
        fs::write(&fault, "flash-timeout-exceeded \n").unwrap();
        let mut light = flashing(&phone, &camera);
        assert!(light.plan(metered, &camera).is_some());
        fs::write(&fault, "controller-short-circuit \n").unwrap();
        assert!(light.plan(metered, &camera).is_none());
        assert_eq!(phone.led_is(), (7, [50_000, 64_000, 0]));
        assert!(light.fire().is_none());

        // The pulse gave no photo: the lamp burns for it, and for the next.
        let phone = Phone::new("relit", 0);
        phone.strobe();
        let mut light = flashing(&phone, &camera);
        light.fire().unwrap();
        light.fired();
        light.relight();
        assert_eq!((phone.level(), phone.led_is().1[2]), (7, 0));
        assert!(light.settled() && light.plan(metered, &camera).is_none());
        light.taken().unwrap();
        assert_eq!(phone.level(), 0);
    }

    #[test]
    fn the_automatic_flash_burns_in_the_dark_only() {
        let phone = Phone::new("auto", 0);
        let camera = camera(320, 240);
        let rendering = Rendering::neutral(&camera.colour);
        let mut light = Light::new(Some(phone.lamp()));
        light.ask(LIGHT_AUTO);
        assert_eq!(phone.level(), 0);
        // Two stops more or less are the user's, not the dark.
        for (total, stops, flash) in [
            (2e5, 0.0, false),
            (4e5, 0.0, true),
            (8e5, 2.0, false),
            (1.6e5, -2.0, true),
        ] {
            let metered = Exposure::of(total, &camera);
            let lit = light.photo(metered, stops, &rendering, &camera);
            assert_eq!(lit.is_some(), flash, "{total} {stops}");
            assert_eq!(phone.level(), if flash { 7 } else { 0 });
            light.taken();
            assert_eq!(phone.level(), 0);
        }
    }

    /// All the light such a camera can make of a scene is less than `DARK`.
    #[test]
    fn a_camera_with_little_gain_flashes_in_the_dark_too() {
        let phone = Phone::new("gainless", 0);
        let mut unknown = camera(320, 240);
        unknown.gain = None;
        let mut little = camera(320, 240);
        little.max_gain = 4.0;
        for (camera, stops) in [(unknown, 0.0f32), (little, 2.0)] {
            let rendering = Rendering::neutral(&camera.colour);
            let most = Exposure::of(f32::MAX, &camera);
            assert!(most.total(&camera) / stops.exp2() < DARK);
            let mut light = Light::new(Some(phone.lamp()));
            light.ask(LIGHT_AUTO);
            let bright = Exposure::of(5e4, &camera);
            assert!(light.photo(bright, stops, &rendering, &camera).is_none());
            assert!(light.photo(most, stops, &rendering, &camera).is_some());
        }
    }

    /// Pressed as the camera opens: exposure starts bright and is on its way.
    #[test]
    fn the_automatic_flash_waits_until_it_is_known_how_dark_it_is() {
        let phone = Phone::new("decides", 0);
        let camera = camera(320, 240);
        let (bright, dark) = (Exposure::of(2e4, &camera), Exposure::of(4e5, &camera));
        let mut light = Light::new(Some(phone.lamp()));
        assert!(!light.undecided(bright, 0.0, &camera));
        light.ask(LIGHT_AUTO);
        light.frame(true);
        assert!(light.undecided(bright, 0.0, &camera));
        assert!(!light.undecided(dark, 0.0, &camera));
        for _ in 0..REST {
            light.frame(false);
        }
        assert!(!light.undecided(bright, 0.0, &camera));
        // Not for long, and only then.
        for _ in 0..OPENING {
            light.frame(true);
        }
        assert!(!light.undecided(bright, 0.0, &camera));
    }
}
