//! Work on a picture spread over the processor's cores, band by band: each
//! core takes the next band once it is done with one, so fast and slow cores
//! end together. A band's result does not depend on who works it out.

use std::sync::{Mutex, OnceLock, PoisonError};

/// Cores left to the preview, the app and the shell, and the most used: more
/// wait for memory only.
const LEFT: usize = 2;
const MOST: usize = 6;
/// The niceness of the work: the preview goes on meanwhile.
const NICE: libc::c_int = 5;

fn threads() -> usize {
    #[cfg(test)]
    if let Some(threads) = tests::THREADS.get() {
        return threads;
    }
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        cores.saturating_sub(LEFT).clamp(1, MOST)
    })
}

/// Does `work` on each of `bands`, in any order and several at once, and
/// returns when all are done.
pub fn each<T: Send>(bands: impl Iterator<Item = T> + Send, work: impl Fn(T) + Sync) {
    let threads = threads();
    if threads == 1 {
        return bands.for_each(work);
    }
    let bands = Mutex::new(bands);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                // SAFETY: no pointers; on Linux this is the calling thread's
                // niceness alone. That it may fail does not matter.
                unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, NICE) };
                loop {
                    let band = bands.lock().unwrap_or_else(PoisonError::into_inner).next();
                    match band {
                        Some(band) => work(band),
                        None => return,
                    }
                }
            });
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::each;

    thread_local! {
        /// The threads work started from this one is spread over, for tests.
        pub(crate) static THREADS: Cell<Option<usize>> = const { Cell::new(None) };
    }

    #[test]
    fn every_band_is_done_once_and_several_at_a_time() {
        THREADS.set(Some(3));
        let mut done = [0; 100];
        each(done.chunks_mut(7).enumerate(), |(nth, band)| {
            for value in band {
                *value += nth + 1;
            }
        });
        assert!(
            done.iter()
                .enumerate()
                .all(|(at, &value)| value == at / 7 + 1)
        );
        // Passes only once three are here together.
        let (together, passed) = (Barrier::new(3), AtomicUsize::new(0));
        each(0..3, |_| {
            together.wait();
            passed.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(passed.into_inner(), 3);
    }
}
