use super::Size;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::RawFd;
use std::sync::LazyLock;

pub(super) const DEFAULT_REMOTE: &str = "reconsole";

pub(super) fn system_ssh() -> io::Result<&'static str> {
    Ok("/usr/bin/ssh")
}

pub(crate) fn local_input(framed: bool, send: impl Fn(&[u8]) -> io::Result<()>) -> io::Result<()> {
    let input = io::stdin().lock();
    let terminal = input.is_terminal();
    input_bytes(input, terminal, usize::from(framed), send)
}

fn input_bytes(
    mut input: impl Read,
    terminal: bool,
    prefix: usize,
    mut send: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut frame = [0u8; 16384];
    loop {
        let count = match input.read(&mut frame[prefix..]) {
            Ok(0) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        let end = prefix + count;
        if terminal && let Some(n) = frame[prefix..end].iter().position(|&b| b == 0x1d) {
            if n != 0 {
                send(&frame[..prefix + n])?;
            }
            return Ok(());
        }
        send(&frame[..end])?;
    }
}

// No text conversion, even for a tty: a VT stream can split UTF-8 anywhere.
pub(crate) fn copy_output(mut read: impl FnMut(&mut [u8]) -> io::Result<usize>) -> io::Result<()> {
    let mut buffer = [0; 32768];
    loop {
        let count = match read(&mut buffer) {
            Ok(0) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        let mut out = io::stdout().lock();
        out.write_all(&buffer[..count])?;
        out.flush()?;
    }
}

pub(crate) fn console_size() -> Option<Size> {
    window_size(libc::STDOUT_FILENO)
}

fn window_size(fd: RawFd) -> Option<Size> {
    let mut window: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut window) } == -1
        || window.ws_col == 0
        || window.ws_row == 0
    {
        return None;
    }
    Some((window.ws_col.clamp(2, 500), window.ws_row.clamp(2, 300)))
}

pub(super) struct ConsoleMode(RawFd, libc::termios);

impl ConsoleMode {
    pub(super) fn input() -> io::Result<Option<Self>> {
        Self::set(libc::STDIN_FILENO, true)
    }

    pub(super) fn output() -> io::Result<Option<Self>> {
        Self::set(libc::STDOUT_FILENO, false)
    }

    fn set(fd: RawFd, input: bool) -> io::Result<Option<Self>> {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut saved) } == -1 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::ENOTTY) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        let mut mode = saved;
        if input {
            unsafe { libc::cfmakeraw(&mut mode) };
        } else {
            // stdout can be a different terminal. Don't disable its input echo.
            mode.c_oflag &= !libc::OPOST;
        }
        apply(fd, &mode)?;
        Ok(Some(Self(fd, saved)))
    }
}

fn apply(fd: RawFd, mode: &libc::termios) -> io::Result<()> {
    loop {
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, mode) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

impl Drop for ConsoleMode {
    fn drop(&mut self) {
        let _ = apply(self.0, &self.1);
    }
}

// Synchronous delivery keeps terminal restoration and SSH teardown on the
// main thread. No async handler, allocation or I/O runs in signal context.
pub(super) struct Signals(libc::sigset_t);

static WATCHED: LazyLock<libc::sigset_t> = LazyLock::new(|| unsafe {
    let mut set = std::mem::zeroed();
    libc::sigemptyset(&mut set);
    for sig in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGQUIT] {
        libc::sigaddset(&mut set, sig);
    }
    set
});

impl Signals {
    pub(super) fn block() -> io::Result<Self> {
        let mut previous = unsafe { std::mem::zeroed() };
        let error = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &*WATCHED, &mut previous) };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        Ok(Self(previous))
    }

    pub(super) fn check() -> io::Result<()> {
        let now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let sig = unsafe { libc::sigtimedwait(&*WATCHED, std::ptr::null_mut(), &now) };
        if sig >= 0 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let error = io::Error::last_os_error();
        if matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        ) {
            Ok(())
        } else {
            Err(error)
        }
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd};

    #[test]
    fn tty_detach_keeps_preceding_bytes_but_pipes_preserve_every_byte() {
        let bytes = b"\x03\0\xff\x1dextra";
        for (terminal, expected) in [(true, &bytes[..3]), (false, &bytes[..])] {
            let mut sent = Vec::new();
            input_bytes(&bytes[..], terminal, 1, |frame| {
                let reconsole_protocol::Input::Bytes(data) =
                    reconsole_protocol::Input::decode(frame)?
                else {
                    panic!("expected input");
                };
                sent.extend_from_slice(data);
                Ok(())
            })
            .unwrap();
            assert_eq!(sent, expected);
        }
        input_bytes(&b"\x1d"[..], true, 1, |_| panic!("empty input frame")).unwrap();
        let err = input_bytes(&bytes[..], true, 1, |_| {
            Err(io::ErrorKind::BrokenPipe.into())
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn raw_pty_preserves_control_bytes_tracks_resize_and_restores_modes() {
        let (mut master, mut slave) = (-1, -1);
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        let mut master = unsafe { File::from_raw_fd(master) };
        let mut slave = unsafe { File::from_raw_fd(slave) };
        let fd = slave.as_raw_fd();
        let flags = || {
            let mut mode = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::tcgetattr(fd, &mut mode) }, 0);
            (
                mode.c_iflag,
                mode.c_oflag,
                mode.c_lflag,
                mode.c_cflag,
                mode.c_cc,
            )
        };
        let original = flags();
        {
            let _input = ConsoleMode::set(fd, true).unwrap().unwrap();
            let _output = ConsoleMode::set(fd, false).unwrap().unwrap();
            assert_eq!(flags().2 & (libc::ECHO | libc::ICANON | libc::ISIG), 0);
            assert_eq!(flags().1 & libc::OPOST, 0);
            for (cols, rows, expected) in [(80, 25, (80, 25)), (600, 1, (500, 2))] {
                let size = libc::winsize {
                    ws_col: cols,
                    ws_row: rows,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                assert_eq!(
                    unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) },
                    0
                );
                assert_eq!(window_size(fd), Some(expected));
            }
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) },
                0
            );
            master.write_all(b"\x03\r\x1d").unwrap();
            let mut ready = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut ready, 1, 1000) }, 1);
            let mut data = [0; 3];
            slave.read_exact(&mut data).unwrap();
            assert_eq!(&data, b"\x03\r\x1d");
        }
        assert_eq!(flags(), original);
    }
}
