//! What a server does when the process has no files left: macOS starts a process with room for 256, and each client
//! takes one or more (a TDS client takes two). The programs raise their limit when they start, and a server that can
//! accept no more connections waits instead of taking a whole core.
use std::io;
use std::time::Duration;

/// Let a program open as many files as the system allows it (up to 10,240).
#[cfg(target_os = "macos")]
pub fn raise_open_files() {
    #[repr(C)]
    struct Rlimit {
        soft: u64,
        hard: u64,
    }
    extern "C" {
        fn getrlimit(resource: i32, limit: *mut Rlimit) -> i32;
        fn setrlimit(resource: i32, limit: *const Rlimit) -> i32;
    }
    const RLIMIT_NOFILE: i32 = 8;
    let mut limit = Rlimit { soft: 0, hard: 0 };
    // SAFETY: `limit` is what the calls read and write; a refusal leaves the limit as it was
    unsafe {
        if getrlimit(RLIMIT_NOFILE, &mut limit) == 0 && limit.soft < limit.hard.min(10_240) {
            limit.soft = limit.hard.min(10_240);
            setrlimit(RLIMIT_NOFILE, &limit);
        }
    }
}

/// Elsewhere the limit is the user's to set (`ulimit -n`).
#[cfg(not(target_os = "macos"))]
pub fn raise_open_files() {}

/// How long a server waits before it accepts again after `error`. When the process is out of file descriptors (or the
/// system of memory) the connection stays waiting, and asking again at once would take a whole core until another one
/// closes. An error that concerns only the connection that was to be accepted needs no wait.
pub fn accept_pause(error: &io::Error) -> Duration {
    use io::ErrorKind::{ConnectionAborted, ConnectionReset, Interrupted};
    Duration::from_millis(if matches!(error.kind(), ConnectionAborted | ConnectionReset | Interrupted) { 0 } else { 50 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_waits_only_after_an_error_that_would_come_straight_back() {
        let pause = |kind: io::ErrorKind| accept_pause(&kind.into());
        assert!(pause(io::ErrorKind::ConnectionAborted).is_zero());
        // as for too many open files, which has no kind of its own
        assert!(!pause(io::ErrorKind::Other).is_zero());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_program_raises_its_limit_of_open_files() {
        raise_open_files();
        // (a shell started now inherits the limit)
        let out = std::process::Command::new("sh").args(["-c", "ulimit -S -n"]).output().unwrap();
        let soft: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        assert!(soft >= 4096, "{soft}");
    }
}
