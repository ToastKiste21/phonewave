//! The lamp beside the back cameras: steady for a video, or as a flash, which
//! is the same lamp at its brightest while a photo is metered and taken. The
//! LED's strobe is left alone.
//!
//! Whatever ends the light, the lamp goes back to what it was: the camera
//! closing, the client dying, no client taking frames any more, and, through
//! a note beside the service, braun itself being stopped or killed. Without a
//! place for that note there is no light.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::camera::Camera;
use crate::isp::{Exposure, Rendering};
use crate::proto;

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

/// The LED, and the note of what it was before.
#[derive(Clone)]
pub struct Lamp {
    brightness: PathBuf,
    most: u32,
    note: PathBuf,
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
        fs::remove_file(&self.note)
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
}

impl Light {
    /// For a camera beside `lamp`, or one without.
    pub fn new(lamp: Option<Lamp>) -> Self {
        Self {
            lamp,
            asked: proto::LIGHT_OFF,
            lit: None,
            flash: None,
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

    /// A photo is next. If it wants a flash, lights it and returns the
    /// exposure to start metering from.
    pub fn photo(
        &mut self,
        exposure: Exposure,
        rendering: &Rendering,
        camera: &Camera,
    ) -> Option<Exposure> {
        if self.asked != proto::LIGHT_FLASH || !self.burn(|most| most) {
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
        self.flash.as_ref().is_none_or(Flash::settled)
    }

    /// The photo is taken: the flash goes out. Returns how the preview was
    /// before it.
    pub fn taken(&mut self) -> Option<(Exposure, Rendering)> {
        let flash = self.flash.take()?;
        self.steady();
        Some(flash.before)
    }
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
    use crate::proto::{LIGHT_FLASH, LIGHT_OFF, LIGHT_ON};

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
        assert!(light.photo(exposure, &rendering, &camera).is_none());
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
        let start = light.photo(dark, &rendering, &camera).expect("a flash");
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
        light.photo(Exposure::of(1e5, &camera), &rendering, &camera);
        let frames = (0..200).take_while(|_| !light.frame(true)).count();
        assert_eq!(frames + 1, SETTLES_MOST);
        // The client dies before the photo.
        drop(light);
        assert_eq!(phone.level(), 0);
    }
}
