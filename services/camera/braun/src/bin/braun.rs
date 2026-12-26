//! braun: the camera service. `braun --cpu` previews without Vulkan, and
//! `braun --no-video` offers no video; `--cpu` implies it. `braun --light-off`
//! only puts out the lamp a braun that was killed left burning.

use std::process::ExitCode;

use braun::{bus, light, session};

fn main() -> ExitCode {
    for argument in std::env::args().skip(1) {
        match argument.as_str() {
            "--cpu" => session::cpu_only(),
            "--no-video" => session::no_video(),
            "--light-off" => {
                light::put_out();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!(
                    "braun: unknown argument {other}; usage: braun [--cpu] [--no-video] | --light-off"
                );
                return ExitCode::from(2);
            }
        }
    }
    // SAFETY: before any thread; it only sets an allocator parameter.
    #[cfg(target_env = "gnu")]
    unsafe {
        // Raw frames go back to the system once freed. Left to itself, glibc
        // starts to keep blocks of that size after the first.
        libc::mallopt(libc::M_MMAP_THRESHOLD, 8 << 20);
    }
    light::put_out();
    let _connection = match bus::serve() {
        Ok(connection) => connection,
        Err(error) => {
            eprintln!("braun: D-Bus: {error}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("braun: on the system bus");
    // Find the cameras now, so the first client does not wait for it.
    session::cameras(false);
    loop {
        std::thread::park();
    }
}
