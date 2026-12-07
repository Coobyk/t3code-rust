//! Reads the one-line JSON bootstrap envelope a launcher passes on an inherited file descriptor.

use std::{io::BufRead, time::Duration};

use serde::de::DeserializeOwned;

pub const DEFAULT_BOOTSTRAP_TIMEOUT: Duration = Duration::from_millis(1000);

#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    #[error("Failed to stat bootstrap file descriptor {fd}.")]
    FdStat {
        fd: i32,
        #[source]
        cause: std::io::Error,
    },
    #[error("Failed to open bootstrap input stream for file descriptor {fd}{} on '{platform}'.",
        .fd_path.as_ref().map(|path| format!(" via '{path}'")).unwrap_or_default())]
    InputStreamOpen {
        fd: i32,
        platform: &'static str,
        fd_path: Option<String>,
        #[source]
        cause: std::io::Error,
    },
    #[error("Failed to read bootstrap envelope from file descriptor {fd}.")]
    EnvelopeRead {
        fd: i32,
        #[source]
        cause: std::io::Error,
    },
    #[error("Failed to decode bootstrap envelope from file descriptor {fd}.")]
    EnvelopeDecode {
        fd: i32,
        #[source]
        cause: serde_json::Error,
    },
}

/// The path that reopens `fd`, where the platform has one.
pub fn resolve_fd_path(fd: i32, platform: &str) -> Option<String> {
    match platform {
        "linux" => Some(format!("/proc/self/fd/{fd}")),
        "windows" => None,
        _ => Some(format!("/dev/fd/{fd}")),
    }
}

/// Decodes the first line of `reader`. End of input before a line is `None`.
pub fn read_envelope_line<T: DeserializeOwned>(
    fd: i32,
    reader: &mut impl BufRead,
) -> Result<Option<T>, BootstrapError> {
    let mut line = Vec::new();
    match reader.read_until(b'\n', &mut line) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(cause) if is_unavailable_fd_error(&cause) => return Ok(None),
        Err(cause) => return Err(BootstrapError::EnvelopeRead { fd, cause }),
    }
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    serde_json::from_slice(&line)
        .map(Some)
        .map_err(|cause| BootstrapError::EnvelopeDecode { fd, cause })
}

#[cfg(unix)]
fn is_unavailable_fd_error(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EBADF | libc::ENOENT))
}

#[cfg(not(unix))]
fn is_unavailable_fd_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::{fs::File, os::fd::FromRawFd};

    fn is_fd_ready(fd: i32) -> Result<bool, BootstrapError> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `stat` is a valid out-pointer; fstat only writes to it.
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == 0 {
            return Ok(true);
        }
        let cause = std::io::Error::last_os_error();
        if is_unavailable_fd_error(&cause) {
            Ok(false)
        } else {
            Err(BootstrapError::FdStat { fd, cause })
        }
    }

    fn duplicate(fd: i32) -> std::io::Result<File> {
        // SAFETY: dup returns a new descriptor we exclusively own, or -1.
        let duplicated = unsafe { libc::dup(fd) };
        if duplicated < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `duplicated` is open and owned by nothing else.
        Ok(unsafe { File::from_raw_fd(duplicated) })
    }

    // WSL-inherited stdin pipes cannot be reopened via /proc/self/fd/0
    // (EACCES), so they must be read directly.
    fn is_fd_path_duplication_error(error: &std::io::Error) -> bool {
        matches!(
            error.raw_os_error(),
            Some(libc::ENXIO | libc::EINVAL | libc::EPERM | libc::EACCES)
        )
    }

    fn open_stream(fd: i32) -> Result<File, BootstrapError> {
        let platform = std::env::consts::OS;
        let fd_path = resolve_fd_path(fd, platform);
        let opened = match &fd_path {
            None => duplicate(fd),
            Some(path) => match File::open(path) {
                Err(error) if is_fd_path_duplication_error(&error) => duplicate(fd),
                other => other,
            },
        };
        opened.map_err(|cause| BootstrapError::InputStreamOpen {
            fd,
            platform,
            fd_path,
            cause,
        })
    }

    pub(super) fn read_blocking<T: DeserializeOwned>(fd: i32) -> Result<Option<T>, BootstrapError> {
        if !is_fd_ready(fd)? {
            return Ok(None);
        }
        let stream = match open_stream(fd) {
            Ok(stream) => stream,
            Err(BootstrapError::InputStreamOpen { cause, .. })
                if is_unavailable_fd_error(&cause) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        read_envelope_line(fd, &mut std::io::BufReader::new(stream))
    }
}

/// Reads and decodes the bootstrap envelope from `fd`.
///
/// `None` when the descriptor is not open, closes before a line arrives, or
/// stays silent past `timeout` (a launcher that passes no envelope).
pub async fn read_bootstrap_envelope<T>(
    fd: i32,
    timeout: Option<Duration>,
) -> Result<Option<T>, BootstrapError>
where
    T: DeserializeOwned + Send + 'static,
{
    #[cfg(unix)]
    {
        // The read blocks on a pipe nobody writes; on timeout the blocking
        // task is left to finish when the writer closes.
        let read = tokio::task::spawn_blocking(move || unix::read_blocking::<T>(fd));
        match tokio::time::timeout(timeout.unwrap_or(DEFAULT_BOOTSTRAP_TIMEOUT), read).await {
            Err(_elapsed) => Ok(None),
            Ok(Ok(result)) => result,
            Ok(Err(join)) => Err(BootstrapError::EnvelopeRead {
                fd,
                cause: std::io::Error::other(join),
            }),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (fd, timeout);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Envelope {
        mode: String,
    }

    #[test]
    fn fd_paths_per_platform() {
        assert_eq!(
            resolve_fd_path(3, "linux").as_deref(),
            Some("/proc/self/fd/3")
        );
        assert_eq!(resolve_fd_path(3, "macos").as_deref(), Some("/dev/fd/3"));
        assert_eq!(resolve_fd_path(3, "windows"), None);
    }

    #[test]
    fn decodes_only_the_first_line() {
        let mut input =
            std::io::Cursor::new(b"{\"mode\":\"desktop\"}\r\n{\"mode\":\"web\"}\n".to_vec());
        let envelope: Option<Envelope> = read_envelope_line(3, &mut input).unwrap();
        assert_eq!(
            envelope,
            Some(Envelope {
                mode: "desktop".into()
            })
        );
    }

    #[test]
    fn empty_input_is_none_and_garbage_is_a_decode_error() {
        let none: Option<Envelope> =
            read_envelope_line(3, &mut std::io::Cursor::new(Vec::new())).unwrap();
        assert_eq!(none, None);
        let error =
            read_envelope_line::<Envelope>(3, &mut std::io::Cursor::new(b"nope\n".to_vec()))
                .unwrap_err();
        assert!(matches!(
            error,
            BootstrapError::EnvelopeDecode { fd: 3, .. }
        ));
        assert_eq!(
            error.to_string(),
            "Failed to decode bootstrap envelope from file descriptor 3."
        );
    }

    #[cfg(unix)]
    mod fd {
        use super::*;
        use std::{
            io::Write,
            os::fd::{AsRawFd, FromRawFd},
        };

        fn pipe() -> (std::fs::File, std::fs::File) {
            let mut fds = [0; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            unsafe {
                (
                    std::fs::File::from_raw_fd(fds[0]),
                    std::fs::File::from_raw_fd(fds[1]),
                )
            }
        }

        #[tokio::test]
        async fn reads_from_an_inherited_pipe() {
            let (read, mut write) = pipe();
            write.write_all(b"{\"mode\":\"web\"}\n").unwrap();
            let envelope: Option<Envelope> = read_bootstrap_envelope(read.as_raw_fd(), None)
                .await
                .unwrap();
            assert_eq!(envelope, Some(Envelope { mode: "web".into() }));
        }

        #[tokio::test]
        async fn closed_writer_without_a_line_is_none() {
            let (read, write) = pipe();
            drop(write);
            let envelope: Option<Envelope> = read_bootstrap_envelope(read.as_raw_fd(), None)
                .await
                .unwrap();
            assert_eq!(envelope, None);
        }

        #[tokio::test]
        async fn silent_writer_times_out_as_none() {
            let (read, write) = pipe();
            let envelope: Option<Envelope> =
                read_bootstrap_envelope(read.as_raw_fd(), Some(Duration::from_millis(50)))
                    .await
                    .unwrap();
            assert_eq!(envelope, None);
            drop(write);
        }

        #[tokio::test]
        async fn unopened_descriptor_is_none() {
            let envelope: Option<Envelope> = read_bootstrap_envelope(987_654, None).await.unwrap();
            assert_eq!(envelope, None);
        }
    }
}
