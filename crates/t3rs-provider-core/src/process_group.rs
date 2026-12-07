//! Signalling a spawned process group. Port of upstream `processGroup.ts`.

use std::io;

/// Signals the process group led by `pid`. Signal 0 only probes for existence.
///
/// `kill(0)` signals this server's own group and `kill(-1)` every process the user owns,
/// so a pid that is not a spawned group leader is refused with `ESRCH`.
#[cfg(unix)]
pub fn signal_process_group(pid: i64, signal: i32) -> io::Result<()> {
    if pid <= 1 || pid > i64::from(i32::MAX) {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }
    // SAFETY: `kill` has no memory-safety preconditions; the pid is a checked positive group id.
    let result = unsafe { libc::kill(-(pid as libc::pid_t), signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
pub fn signal_process_group(pid: i64, _signal: i32) -> io::Result<()> {
    let _ = pid;
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process groups are not signalled on this platform",
    ))
}

#[cfg(unix)]
pub const SIGTERM: i32 = libc::SIGTERM;
#[cfg(unix)]
pub const SIGKILL: i32 = libc::SIGKILL;
#[cfg(unix)]
pub const SIGINT: i32 = libc::SIGINT;
#[cfg(not(unix))]
pub const SIGTERM: i32 = 15;
#[cfg(not(unix))]
pub const SIGKILL: i32 = 9;
#[cfg(not(unix))]
pub const SIGINT: i32 = 2;

/// True while any process of the group is alive.
pub fn process_group_alive(pid: i64) -> bool {
    match signal_process_group(pid, 0) {
        Ok(()) => true,
        // EPERM means the group exists but belongs to someone else.
        Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn refuses_pids_that_are_not_a_spawned_group() {
        for pid in [0, 1, -1, -4321, i64::MAX] {
            let error = signal_process_group(pid, 0).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ESRCH), "{pid}");
            assert!(!process_group_alive(pid));
        }
    }
}
