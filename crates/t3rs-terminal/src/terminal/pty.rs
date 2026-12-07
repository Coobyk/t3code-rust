//! PTY abstraction and the native POSIX implementation.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtySignal {
    Hup,
    Term,
    Kill,
}

impl PtySignal {
    pub fn name(self) -> &'static str {
        match self {
            Self::Hup => "SIGHUP",
            Self::Term => "SIGTERM",
            Self::Kill => "SIGKILL",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtyExit {
    pub exit_code: i32,
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    /// Decoded output. Chunks always end on a code point boundary.
    Data(String),
    /// Sent once, after all output.
    Exit(PtyExit),
}

/// Events of one PTY process, in order. Bounded so a slow consumer applies backpressure to the
/// reader instead of buffering without limit.
pub type PtyEvents = mpsc::Receiver<PtyEvent>;

pub const PTY_EVENT_CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtySpawnInput {
    pub shell: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    /// The complete child environment; nothing is inherited implicitly.
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.describe())]
pub struct PtySpawnError {
    pub adapter: String,
    pub shell: Option<String>,
    pub attempted_shells: Vec<String>,
    pub cause: Option<String>,
}

impl PtySpawnError {
    pub fn new(adapter: &str, shell: &str, cause: impl ToString) -> Self {
        Self {
            adapter: adapter.to_string(),
            shell: Some(shell.to_string()),
            attempted_shells: Vec::new(),
            cause: Some(cause.to_string()),
        }
    }

    fn describe(&self) -> String {
        let mut message = format!("Failed to spawn PTY process with {}", self.adapter);
        if let Some(shell) = &self.shell {
            message.push_str(&format!(" (shell: {shell})"));
        }
        if !self.attempted_shells.is_empty() {
            message.push_str(&format!(
                " (attempted: {})",
                self.attempted_shells.join(", ")
            ));
        }
        if let Some(cause) = &self.cause {
            message.push_str(&format!(": {cause}"));
        }
        message
    }

    /// A missing executable; the caller should try the next shell candidate.
    pub fn is_retryable(&self) -> bool {
        let message = self.cause.as_deref().unwrap_or_default().to_lowercase();
        ["posix_spawnp failed", "enoent", "not found", "no such file"]
            .iter()
            .any(|needle| message.contains(needle))
    }
}

pub trait PtyProcess: Send + Sync {
    fn pid(&self) -> u32;
    /// The slave device path (e.g. `/dev/pts/3`), when the platform exposes one.
    fn device(&self) -> Option<String>;
    /// Queues input. Never blocks on the child.
    fn write(&self, data: &[u8]) -> io::Result<()>;
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
    fn kill(&self, signal: PtySignal) -> io::Result<()>;
}

pub trait PtyAdapter: Send + Sync {
    fn spawn(
        &self,
        input: PtySpawnInput,
    ) -> Result<(Arc<dyn PtyProcess>, PtyEvents), PtySpawnError>;
}

/// Encodes terminal input for the PTY. Binary input carries one byte per char (latin-1), as
/// mouse reports with coordinates above 127 are not valid UTF-8.
pub fn pty_input(data: &str, binary: bool) -> Vec<u8> {
    if binary {
        data.chars().map(|c| c as u32 as u8).collect()
    } else {
        data.as_bytes().to_vec()
    }
}

/// Incremental UTF-8 decoder that holds back an incomplete trailing code point.
#[derive(Debug, Default)]
pub struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub fn decode(&mut self, bytes: &[u8]) -> String {
        let joined;
        let mut input: &[u8] = if self.pending.is_empty() {
            bytes
        } else {
            self.pending.extend_from_slice(bytes);
            joined = std::mem::take(&mut self.pending);
            &joined
        };
        let mut out = String::with_capacity(input.len());
        loop {
            match std::str::from_utf8(input) {
                Ok(text) => {
                    out.push_str(text);
                    break;
                }
                Err(error) => {
                    let (valid, rest) = input.split_at(error.valid_up_to());
                    out.push_str(std::str::from_utf8(valid).unwrap_or_default());
                    match error.error_len() {
                        Some(len) => {
                            out.push('\u{fffd}');
                            input = &rest[len..];
                        }
                        None => {
                            self.pending = rest.to_vec();
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// Flushes an incomplete trailing sequence as a replacement character.
    pub fn finish(&mut self) -> String {
        if std::mem::take(&mut self.pending).is_empty() {
            String::new()
        } else {
            "\u{fffd}".to_string()
        }
    }
}

#[cfg(unix)]
pub use unix::NativePtyAdapter;

#[cfg(not(unix))]
pub use unsupported::NativePtyAdapter;

#[cfg(not(unix))]
mod unsupported {
    use super::*;

    /// Native PTYs are only implemented for POSIX hosts so far.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct NativePtyAdapter;

    impl PtyAdapter for NativePtyAdapter {
        fn spawn(
            &self,
            input: PtySpawnInput,
        ) -> Result<(Arc<dyn PtyProcess>, PtyEvents), PtySpawnError> {
            Err(PtySpawnError::new(
                "native-pty",
                &input.shell,
                "PTYs are not supported on this platform",
            ))
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};
    use std::sync::mpsc as std_mpsc;
    use std::time::Duration;

    /// Spawns shells on a kernel PTY with the child as session leader and the PTY as its
    /// controlling terminal.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct NativePtyAdapter;

    struct NativePtyProcess {
        pid: u32,
        device: Option<String>,
        master: File,
        writer: std_mpsc::Sender<Vec<u8>>,
    }

    fn winsize(cols: u16, rows: u16) -> libc::winsize {
        libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }

    fn open_pty(cols: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
        let mut master = -1;
        let mut slave = -1;
        let size = winsize(cols, rows);
        // SAFETY: openpty writes two valid descriptors on success; all pointers are valid.
        let result = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &size as *const _ as *mut _,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both descriptors were just returned by openpty and are owned here.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        for fd in [&master, &slave] {
            // SAFETY: fcntl on an owned descriptor.
            unsafe {
                let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFD);
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
        Ok((master, slave))
    }

    fn device_name(slave: &OwnedFd) -> Option<String> {
        let mut buffer = [0 as libc::c_char; 256];
        // SAFETY: the buffer outlives the call and its length is passed.
        let result =
            unsafe { libc::ttyname_r(slave.as_raw_fd(), buffer.as_mut_ptr(), buffer.len()) };
        if result != 0 {
            return None;
        }
        // SAFETY: ttyname_r wrote a NUL-terminated string on success.
        let name = unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr()) };
        name.to_str().ok().map(str::to_string)
    }

    impl PtyAdapter for NativePtyAdapter {
        fn spawn(
            &self,
            input: PtySpawnInput,
        ) -> Result<(Arc<dyn PtyProcess>, PtyEvents), PtySpawnError> {
            let fail = |cause: io::Error| PtySpawnError::new("native-pty", &input.shell, cause);
            let (master, slave) = open_pty(input.cols, input.rows).map_err(fail)?;
            let device = device_name(&slave);
            let stdio = || slave.try_clone().map(Stdio::from);
            let mut command = Command::new(&input.shell);
            command
                .args(&input.args)
                .current_dir(&input.cwd)
                .env_clear()
                .envs(&input.env)
                .stdin(stdio().map_err(fail)?)
                .stdout(stdio().map_err(fail)?)
                .stderr(stdio().map_err(fail)?);
            if !input.env.contains_key("TERM") {
                command.env("TERM", "xterm-256color");
            }
            // SAFETY: only async-signal-safe calls run between fork and exec.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    // The server may ignore or block signals a shell expects to handle.
                    for signal in [
                        libc::SIGCHLD,
                        libc::SIGHUP,
                        libc::SIGINT,
                        libc::SIGQUIT,
                        libc::SIGTERM,
                        libc::SIGALRM,
                        libc::SIGPIPE,
                        libc::SIGTSTP,
                        libc::SIGTTIN,
                        libc::SIGTTOU,
                    ] {
                        libc::signal(signal, libc::SIG_DFL);
                    }
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut set);
                    libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                    Ok(())
                });
            }
            let mut child = command.spawn().map_err(fail)?;
            drop(command);
            drop(slave);
            let pid = child.id();
            let master = File::from(master);
            let mut reader = master.try_clone().map_err(fail)?;
            let mut writer_file = master.try_clone().map_err(fail)?;

            let (events_tx, events_rx) = mpsc::channel(PTY_EVENT_CAPACITY);
            let (writer_tx, writer_rx) = std_mpsc::channel::<Vec<u8>>();
            let (drained_tx, drained_rx) = std_mpsc::channel::<()>();

            let data_tx = events_tx.clone();
            std::thread::Builder::new()
                .name(format!("pty-read-{pid}"))
                .spawn(move || {
                    let mut decoder = Utf8StreamDecoder::default();
                    let mut buffer = vec![0u8; 64 * 1024];
                    loop {
                        match reader.read(&mut buffer) {
                            Ok(0) => break,
                            Ok(read) => {
                                let text = decoder.decode(&buffer[..read]);
                                if !text.is_empty()
                                    && data_tx.blocking_send(PtyEvent::Data(text)).is_err()
                                {
                                    return;
                                }
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                            // EIO: every slave descriptor is closed.
                            Err(_) => break,
                        }
                    }
                    let rest = decoder.finish();
                    if !rest.is_empty() {
                        let _ = data_tx.blocking_send(PtyEvent::Data(rest));
                    }
                    let _ = drained_tx.send(());
                })
                .map_err(fail)?;

            std::thread::Builder::new()
                .name(format!("pty-write-{pid}"))
                .spawn(move || {
                    while let Ok(data) = writer_rx.recv() {
                        if writer_file.write_all(&data).is_err() {
                            break;
                        }
                    }
                })
                .map_err(fail)?;

            std::thread::Builder::new()
                .name(format!("pty-wait-{pid}"))
                .spawn(move || {
                    let status = child.wait();
                    // Output written just before exit is still in the PTY buffer. A background
                    // job can hold the slave open indefinitely, so the wait is bounded.
                    let _ = drained_rx.recv_timeout(Duration::from_millis(250));
                    let exit = match status {
                        Ok(status) => PtyExit {
                            exit_code: status.code().unwrap_or(0),
                            signal: status.signal(),
                        },
                        Err(_) => PtyExit {
                            exit_code: 0,
                            signal: None,
                        },
                    };
                    let _ = events_tx.blocking_send(PtyEvent::Exit(exit));
                })
                .map_err(fail)?;

            Ok((
                Arc::new(NativePtyProcess {
                    pid,
                    device,
                    master,
                    writer: writer_tx,
                }),
                events_rx,
            ))
        }
    }

    impl PtyProcess for NativePtyProcess {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn device(&self) -> Option<String> {
            self.device.clone()
        }

        fn write(&self, data: &[u8]) -> io::Result<()> {
            self.writer
                .send(data.to_vec())
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "terminal input is closed"))
        }

        fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
            let size = winsize(cols, rows);
            // SAFETY: TIOCSWINSZ reads a winsize from a valid pointer.
            let result =
                unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
            if result == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }

        fn kill(&self, signal: PtySignal) -> io::Result<()> {
            let signal = match signal {
                PtySignal::Hup => libc::SIGHUP,
                PtySignal::Term => libc::SIGTERM,
                PtySignal::Kill => libc::SIGKILL,
            };
            // SAFETY: kill with a pid captured at spawn.
            let result = unsafe { libc::kill(self.pid as libc::pid_t, signal) };
            if result == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_split_code_points() {
        let mut decoder = Utf8StreamDecoder::default();
        let bytes = "a€😀".as_bytes();
        assert_eq!(decoder.decode(&bytes[..2]), "a");
        assert_eq!(decoder.decode(&bytes[2..5]), "€");
        assert_eq!(decoder.decode(&bytes[5..]), "😀");
        assert_eq!(decoder.decode(&[b'x', 0xff, b'y']), "x\u{fffd}y");
        assert_eq!(decoder.decode(&[0xe2]), "");
        assert_eq!(decoder.finish(), "\u{fffd}");
    }

    #[test]
    fn binary_input_is_latin1() {
        assert_eq!(
            pty_input("\u{1b}[M\u{ff}", true),
            vec![0x1b, b'[', b'M', 0xff]
        );
        assert_eq!(pty_input("é", false), "é".as_bytes());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn spawns_a_real_shell_and_reports_exit() {
        let input = PtySpawnInput {
            shell: "/bin/sh".into(),
            args: vec!["-c".into(), "printf 'hi-%s' \"$MARK\"; exit 3".into()],
            cwd: "/".into(),
            cols: 80,
            rows: 24,
            env: BTreeMap::from([("MARK".to_string(), "pty".to_string())]),
        };
        let (process, mut events) = NativePtyAdapter.spawn(input).unwrap();
        assert!(process.pid() > 0);
        assert!(process.device().is_some());
        let mut output = String::new();
        let exit = loop {
            match events.recv().await.unwrap() {
                PtyEvent::Data(data) => output.push_str(&data),
                PtyEvent::Exit(exit) => break exit,
            }
        };
        assert_eq!(output, "hi-pty");
        assert_eq!(
            exit,
            PtyExit {
                exit_code: 3,
                signal: None
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn echoes_input_resizes_and_dies_by_signal() {
        let input = PtySpawnInput {
            shell: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "stty size; read line; echo got:$line; sleep 30".into(),
            ],
            cwd: "/".into(),
            cols: 91,
            rows: 17,
            env: BTreeMap::new(),
        };
        let (process, mut events) = NativePtyAdapter.spawn(input).unwrap();
        process.resize(100, 40).unwrap();
        process.write(b"ping\n").unwrap();
        let mut output = String::new();
        while !output.contains("got:ping") {
            match events.recv().await.unwrap() {
                PtyEvent::Data(data) => output.push_str(&data),
                PtyEvent::Exit(exit) => panic!("early exit {exit:?}: {output}"),
            }
        }
        assert!(
            output.contains("17 91") || output.contains("40 100"),
            "{output}"
        );
        process.kill(PtySignal::Kill).unwrap();
        let exit = loop {
            if let PtyEvent::Exit(exit) = events.recv().await.unwrap() {
                break exit;
            }
        };
        assert_eq!(exit.signal, Some(libc::SIGKILL));
    }

    #[cfg(unix)]
    #[test]
    fn missing_shell_is_retryable() {
        let error = NativePtyAdapter
            .spawn(PtySpawnInput {
                shell: "/definitely/not/a/shell".into(),
                args: vec![],
                cwd: "/".into(),
                cols: 80,
                rows: 24,
                env: BTreeMap::new(),
            })
            .err()
            .unwrap();
        assert!(error.is_retryable(), "{error}");
    }
}
