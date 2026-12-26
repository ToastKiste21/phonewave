//! braun: the camera service. `braun --cpu` previews without Vulkan, and
//! `braun --no-video` offers no video; `--cpu` implies it.

use std::process::ExitCode;

use braun::{bus, session};

fn main() -> ExitCode {
    for argument in std::env::args().skip(1) {
        match argument.as_str() {
            "--cpu" => session::cpu_only(),
            "--no-video" => session::no_video(),
            other => {
                eprintln!("braun: unknown argument {other}; usage: braun [--cpu] [--no-video]");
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
