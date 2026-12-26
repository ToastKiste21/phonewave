//! Room for photos being developed. A burst is some hundred megabytes, and
//! the shutter is free again long before its photo is done: without a limit a
//! few quick photos take all the memory, and with it every one of them.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Photos in development at once, however much memory there is: they share
/// the processor too.
const MOST: usize = 2;
/// Memory a further photo leaves to everything else.
const SPARE: u64 = 300 << 20;

pub struct Darkroom {
    developing: Mutex<usize>,
}

/// A place for one photo, free again when dropped, however that ended.
pub struct Place<'a>(&'a Darkroom);

impl Darkroom {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Self {
            developing: Mutex::new(0),
        }
    }

    fn developing(&self) -> MutexGuard<'_, usize> {
        self.developing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// A place for a photo that takes `needed` bytes, if there is one now.
    /// The only photo always has one; for another, that much has to be
    /// `free`, and some more.
    pub fn enter(&self, needed: u64, free: impl Fn() -> Option<u64>) -> Option<Place<'_>> {
        let mut developing = self.developing();
        let room = match *developing {
            0 => true,
            MOST.. => false,
            _ => free().is_some_and(|free| free >= needed + SPARE),
        };
        room.then(|| {
            *developing += 1;
            Place(self)
        })
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        *self.0.developing() -= 1;
    }
}

/// Memory that can be taken without swapping, in bytes.
pub fn free() -> Option<u64> {
    available(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

fn available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kilobytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kilobytes << 10)
}

#[cfg(test)]
mod tests {
    use super::{Darkroom, available, free};

    const PHOTO: u64 = 600 << 20;
    const PLENTY: fn() -> Option<u64> = || Some(8 << 30);

    #[test]
    fn a_third_photo_waits_until_another_is_done() {
        let room = Darkroom::new();
        let first = room.enter(PHOTO, PLENTY);
        let second = room.enter(PHOTO, PLENTY);
        assert!(first.is_some() && second.is_some());
        assert!(room.enter(PHOTO, PLENTY).is_none());
        drop(first);
        assert!(room.enter(PHOTO, PLENTY).is_some());
    }

    #[test]
    fn little_memory_is_for_one_photo() {
        let room = Darkroom::new();
        let first = room.enter(PHOTO, || Some(0));
        assert!(first.is_some());
        assert!(room.enter(PHOTO, || Some(800 << 20)).is_none());
        assert!(room.enter(PHOTO, || None).is_none());
        assert!(room.enter(PHOTO, || Some(1000 << 20)).is_some());
        drop(first);
        assert!(room.enter(PHOTO, || Some(0)).is_some());
    }

    /// Developing that fails, or even panics, does not keep its place.
    #[test]
    fn a_place_is_free_after_a_panic() {
        static ROOM: Darkroom = Darkroom::new();
        for _ in 0..3 {
            let place = ROOM.enter(PHOTO, || None).expect("a place");
            let developing = std::thread::spawn(move || {
                let _place = place;
                panic!("no photo");
            });
            assert!(developing.join().is_err());
        }
    }

    #[test]
    fn free_memory_is_read() {
        let text = "MemTotal:  3529000 kB\nMemFree:  100 kB\nMemAvailable:    1636000 kB\n";
        assert_eq!(available(text), Some(1_636_000 << 10));
        assert_eq!(available("MemTotal: 1 kB\n"), None);
        assert!(free().is_some_and(|free| free > 0));
    }
}
