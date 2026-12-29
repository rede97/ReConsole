use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{self, Child, Command};
use std::ptr;

pub struct Pty {
    pub master: File,
    pub cols: u16,
    pub rows: u16,
    child: Child,
}

fn window(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

impl Pty {
    pub fn spawn(mut args: impl Iterator<Item = OsString>) -> io::Result<Self> {
        let program = args.next().ok_or(ErrorKind::InvalidInput)?;
        let (cols, rows) = (80, 24);
        let (mut master, mut slave) = (-1, -1);
        let mut initial = window(cols, rows);
        // SAFETY: openpty returns two fresh descriptors on success; use the
        // system's default terminal line discipline and no pathname buffer.
        let (master, slave) = unsafe {
            if libc::openpty(
                &mut master,
                &mut slave,
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut initial,
            ) < 0
            {
                return Err(io::Error::last_os_error());
            }
            (File::from_raw_fd(master), File::from_raw_fd(slave))
        };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let parent = process::id() as libc::pid_t;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_remove(reconsole_tty::unix::HISTORY_LIMITS_ENV)
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        if std::env::var_os("TERM").is_none() {
            cmd.env("TERM", "xterm-256color");
        }
        // SAFETY: no allocation or application locks after fork. fd 0 has
        // already been redirected to the slave. On Linux, arm the death signal
        // before checking the parent to close the fork/prctl race.
        unsafe {
            cmd.pre_exec(move || {
                #[cfg(target_os = "linux")]
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(ErrorKind::BrokenPipe.into());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        Ok(Self {
            master,
            cols,
            rows,
            child,
        })
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        // TIOCSWINSZ notifies the controlling terminal's foreground group.
        if unsafe {
            libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ,
                &window(cols, rows),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        self.cols = cols;
        self.rows = rows;
        Ok(())
    }

    // TIOCSWINSZ does not notify on an unchanged grid. Ask the foreground
    // job, not necessarily our shell, to repaint for the new VT consumer.
    pub fn request_redraw(&self) {
        // SAFETY: use the live master and only a positive foreground group
        // in this PTY's session. The job may exit during the handoff.
        unsafe {
            let fg = libc::tcgetpgrp(self.master.as_raw_fd());
            if fg > 0 && libc::getsid(fg) == self.child.id() as libc::pid_t {
                libc::killpg(fg, libc::SIGWINCH);
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn cwd<'a>(&self, buf: &'a mut [u8]) -> Option<&'a [u8]> {
        use std::os::unix::fs::MetadataExt;

        // A container can inherit a procfs mounted for a different PID namespace.
        let this = std::fs::read_link("/proc/self").ok()?;
        if this.to_str()?.parse::<u32>().ok()? != process::id() {
            return None;
        }
        let master = self.master.as_raw_fd();
        let shell = self.child.id() as libc::pid_t;
        // This single-threaded host never serves a request after reaping the
        // session leader. Only consider it and the PTY's foreground leader.
        let fg = unsafe { libc::tcgetpgrp(master) };
        let read = |pid, buf: &mut [u8]| {
            // Pin the proc directory *before* checking membership. readlinkat
            // cannot switch to a recycled PID if the job exits under us.
            let proc = File::open(format!("/proc/{pid}")).ok()?;
            if proc.metadata().ok()?.uid() != unsafe { libc::geteuid() }
                || unsafe { libc::getsid(pid) } != shell
                || unsafe { libc::tcgetsid(master) } != shell
            {
                return None;
            }
            // SAFETY: the descriptor is live and buf is writable for its
            // full length. A full buffer may be truncated, so reject it.
            let n = unsafe {
                libc::readlinkat(
                    proc.as_raw_fd(),
                    c"cwd".as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            (n > 0 && (n as usize) < buf.len()).then_some(n as usize)
        };
        let size = if fg > 0 && fg != shell {
            read(fg, buf).or_else(|| read(shell, buf))?
        } else {
            read(shell, buf)?
        };
        Some(&buf[..size])
    }

    pub fn exited(&mut self) -> io::Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Never signal a cached PID after reaping it. The foreground job can
        // have a different process group from the interactive shell.
        if matches!(self.child.try_wait(), Ok(None)) {
            let leader = self.child.id() as libc::pid_t;
            unsafe {
                let fg = libc::tcgetpgrp(self.master.as_raw_fd());
                if fg > 0 && fg != leader && libc::getsid(fg) == leader {
                    libc::killpg(fg, libc::SIGKILL);
                }
                libc::killpg(leader, libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
    }
}
