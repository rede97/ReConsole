use crate::modes::Tracker;
use crate::pty::Pty;
use reconsole_tty::unix::{Channel, Namespace, TIMEOUT, Timed, peer};
use reconsole_tty::{CHUNK_LIMIT, authenticate_server, read_server_request, write_reply};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::ops::Range;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

// Held until both listeners and the PTY have been shut down. An unlocked
// credential is an exited session, not permission to reuse the name.
struct Registration {
    file: File,
    path: PathBuf,
    key: Zeroizing<[u8; 32]>,
    committed: bool,
}

impl Registration {
    fn create(path: PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        let mut reg = Self {
            file,
            path,
            key: Zeroizing::new([0; 32]),
            committed: false,
        };
        reg.file.lock()?;
        reg.file.set_permissions(Permissions::from_mode(0o600))?;
        getrandom::fill(reg.key.as_mut()).map_err(|e| io::Error::other(e.to_string()))?;
        reg.file.write_all(&process::id().to_le_bytes())?;
        reg.file.write_all(reg.key.as_ref())?;
        reg.file.sync_all()?;
        Ok(reg)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct Listener {
    socket: UnixListener,
    path: PathBuf,
}

impl Listener {
    fn bind(path: PathBuf) -> io::Result<Self> {
        // Do not unlink a pre-existing node to make bind succeed.
        let socket = UnixListener::bind(&path)?;
        let bound = Self { socket, path };
        bound.socket.set_nonblocking(true)?;
        fs::set_permissions(&bound.path, Permissions::from_mode(0o600))?;
        Ok(bound)
    }

    fn accept(&self, expected: Option<u32>, key: &[u8; 32]) -> io::Result<(UnixStream, u32)> {
        let (stream, _) = self.socket.accept()?;
        let pid = peer(&stream, expected)?;
        authenticate_server(
            &mut Timed::new(&stream, Duration::from_secs(1)),
            self.path.as_os_str().as_encoded_bytes(),
            process::id(),
            pid,
            key,
        )?;
        Ok((stream, pid))
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct Reservation {
    pid: u32,
    deadline: Instant,
    size: Option<(u16, u16)>,
}

// A new shell can write its prompt before the launcher has even received
// the PID. Keep only an intact prefix, never a rolling suffix of VT data.
const STARTUP_WINDOW: Duration = Duration::from_secs(5);
const STARTUP_LIMIT: usize = 16 * 1024;
const _: () = assert!(STARTUP_LIMIT < CHUNK_LIMIT);

struct Startup {
    deadline: Instant,
    len: usize,
}

struct Output {
    bytes: [u8; CHUNK_LIMIT],
    startup: Option<Startup>,
}

impl Output {
    fn new(deadline: Instant) -> Self {
        Self {
            bytes: [0; CHUNK_LIMIT],
            startup: Some(Startup { deadline, len: 0 }),
        }
    }

    fn expire(&mut self) {
        if self
            .startup
            .as_ref()
            .is_some_and(|s| Instant::now() >= s.deadline)
        {
            self.startup = None;
        }
    }

    fn read(&mut self, master: &mut impl Read) -> io::Result<&[u8]> {
        // Share the normal read buffer. Even at the limit there is room
        // to keep draining the PTY and detect overflow without waiting.
        let start = self.startup.as_ref().map_or(0, |s| s.len);
        let n = master.read(&mut self.bytes[start..])?;
        if let Some(startup) = &mut self.startup {
            startup.len += n;
            if startup.len > STARTUP_LIMIT {
                self.startup = None;
            }
        }
        Ok(&self.bytes[start..start + n])
    }

    fn take_startup(&mut self) -> &[u8] {
        self.expire();
        let len = self.startup.take().map_or(0, |s| s.len);
        &self.bytes[..len]
    }
}

struct Host {
    scope: Namespace,
    name: String,
    ctl: Listener,
    vt: Listener,
    pty: Pty,
    modes: Tracker,
    startup_deadline: Instant,
    pending: Option<Reservation>,
    active: Option<UnixStream>,
    unsent: Range<usize>,
    shutdown_reply: Option<(UnixStream, Value)>,
    reg: Registration,
}

impl Host {
    fn open(mut args: impl Iterator<Item = OsString>) -> io::Result<Self> {
        let mut next_name = || {
            args.next()
                .and_then(|arg| arg.into_string().ok())
                .ok_or(ErrorKind::InvalidInput)
        };
        let scope = Namespace::new(&next_name()?)?;
        let name = next_name()?;
        let reg = Registration::create(scope.key_path(&name)?)?;
        let inode = reg.file.metadata()?.ino();
        let ctl = Listener::bind(scope.socket(inode, Channel::Control))?;
        let vt = Listener::bind(scope.socket(inode, Channel::Vt))?;
        let pty = Pty::spawn(args)?;
        Ok(Self {
            scope,
            name,
            ctl,
            vt,
            pty,
            modes: Tracker::new(),
            startup_deadline: Instant::now() + STARTUP_WINDOW,
            pending: None,
            active: None,
            unsent: 0..0,
            shutdown_reply: None,
            reg,
        })
    }

    fn info(&self) -> Value {
        json!({
            "pid":process::id(), "owner":self.scope.owner(), "auth":"key",
            "name":self.name, "namespace":self.scope.name(),
            "attached":self.active.is_some(),
            "cols":self.pty.cols, "rows":self.pty.rows
        })
    }

    fn session_info(&self) -> Value {
        let mut info = self.info();
        let display = &self.modes.display;
        if !display.title.is_empty() {
            info["title"] = Value::from(display.title.as_str());
        }
        let cwd = display.cwd.as_str();
        // A previous OSC 7 may be stale after cd or a foreground job change.
        #[cfg(target_os = "linux")]
        let mut buf = [0; crate::modes::CWD_LIMIT + 1];
        #[cfg(target_os = "linux")]
        let cwd = self
            .pty
            .cwd(&mut buf)
            .and_then(crate::modes::directory)
            .unwrap_or(cwd);
        if !cwd.is_empty() {
            info["cwd"] = Value::from(cwd);
        }
        info
    }

    fn detach(&mut self) {
        self.active = None;
        self.pending = None;
        self.unsent = 0..0;
    }

    fn control(&mut self) -> io::Result<()> {
        let (stream, pid) = self.ctl.accept(None, &self.reg.key)?;
        let mut io = Timed::new(&stream, Duration::from_secs(1));
        let mut req = match read_server_request(&mut io) {
            Ok(req) => req,
            Err((id, code, message)) => return write_reply(&mut io, &id, Err((code, message))),
        };
        let id = &req["id"];
        let params = &req["params"];
        // The codec validates dimensions as a pair. A reservation by
        // itself must not resize the PTY or advertise an attached client.
        let grid = || {
            (
                params["cols"].as_u64().unwrap() as u16,
                params["rows"].as_u64().unwrap() as u16,
            )
        };
        match req["method"].as_str() {
            Some("session.info") => return write_reply(&mut io, id, Ok(&self.session_info())),
            Some("session.attach") => {
                if self.pending.is_some() || self.active.is_some() {
                    return write_reply(&mut io, id, Err((-32001, "terminal already attached")));
                }
                self.pending = Some(Reservation {
                    pid,
                    deadline: Instant::now() + TIMEOUT,
                    size: params.get("cols").map(|_| grid()),
                });
                let reply = write_reply(&mut io, id, Ok(&self.info()));
                if reply.is_err() {
                    self.pending = None;
                }
                return reply;
            }
            Some("session.resize") => {
                if self.pending.is_some() {
                    return write_reply(&mut io, id, Err((-32001, "terminal attachment pending")));
                }
                let (cols, rows) = grid();
                if let Err(e) = self.pty.resize(cols, rows) {
                    return write_reply(&mut io, id, Err((-32000, &e.to_string())));
                }
            }
            Some("session.detach") => self.detach(),
            Some("session.terminate" | "session.terminate_if") => {
                if req["method"] == "session.terminate_if"
                    && (self.pending.is_some() || params["attached"] != self.active.is_some())
                {
                    return write_reply(&mut io, id, Err((-32001, "session attachment changed")));
                }
                self.shutdown_reply = Some((stream, req["id"].take()));
                return Ok(());
            }
            Some("session.snapshot" | "session.history") => {
                return write_reply(
                    &mut io,
                    id,
                    Err((-32601, "Unix PTY has no screen or history readback")),
                );
            }
            _ => return write_reply(&mut io, id, Err((-32601, "unsupported method"))),
        }
        write_reply(&mut io, id, Ok(&Value::Bool(true)))
    }

    fn attach(&mut self, output: &mut Output) -> io::Result<()> {
        if let Some(pending) = &self.pending
            && Instant::now() < pending.deadline
        {
            let (mut stream, _) = self.vt.accept(Some(pending.pid), &self.reg.key)?;
            stream.set_nonblocking(true)?;
            let resized = pending
                .size
                .is_some_and(|size| size != (self.pty.cols, self.pty.rows));
            if let Some((cols, rows)) = pending.size {
                self.pty.resize(cols, rows)?;
            }
            self.pending = None;
            // After authentication, send either the intact startup prefix or
            // the current modes, never both (re-entering 1049 clears the page).
            let startup = output.take_startup();
            if !startup.is_empty() {
                stream.write_all(startup)?;
            } else if self.modes.resume(&mut stream)? && !resized {
                self.pty.request_redraw();
            }
            self.active = Some(stream);
        } else {
            // No successful session.attach from this peer: no VT handshake.
            drop(self.vt.socket.accept()?);
        }
        Ok(())
    }

    fn serve(mut self) -> io::Result<()> {
        let mut input = [0u8; CHUNK_LIMIT];
        let mut output = Output::new(self.startup_deadline);
        loop {
            let master = self.pty.master.as_raw_fd();
            let mut events = [
                watch(self.ctl.socket.as_raw_fd(), libc::POLLIN),
                watch(self.vt.socket.as_raw_fd(), libc::POLLIN),
                watch(
                    master,
                    if self.unsent.is_empty() {
                        libc::POLLIN
                    } else {
                        libc::POLLIN | libc::POLLOUT
                    },
                ),
                watch(
                    self.active.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                    libc::POLLIN,
                ),
            ];
            if !self.unsent.is_empty() {
                events[3].events = 0;
            }
            // Check for a reaped shell even if descendants retain a slave.
            let n = unsafe { libc::poll(events.as_mut_ptr(), events.len() as _, 250) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            output.expire();
            if self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.deadline <= Instant::now())
            {
                self.pending = None;
            }
            // Only one input chunk is in flight. Stop reading the VT until the
            // master accepts it; a blocked application must not block control.
            if events[3].revents != 0
                && let Some(stream) = &mut self.active
            {
                if !self.unsent.is_empty() {
                    self.detach();
                } else {
                    match stream.read(&mut input) {
                        Ok(0) => self.detach(),
                        Ok(n) => self.unsent = 0..n,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                        Err(_) => self.detach(),
                    }
                }
            }
            if !self.unsent.is_empty() {
                match self.pty.master.write(&input[self.unsent.clone()]) {
                    Ok(n) => self.unsent.start += n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                    Err(e) => return Err(e),
                }
            }
            // Drain output even while detached. A full VT send buffer drops a
            // slow reader rather than stalling the shell or growing a log.
            if events[2].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                match output.read(&mut self.pty.master) {
                    Ok([]) => break,
                    Ok(bytes) => {
                        if self.modes.forward(bytes, self.active.as_mut()).is_err() {
                            self.detach();
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                    Err(e) => return Err(e),
                }
            } else if self.pty.exited()? {
                break;
            }
            // Reject a bad connection without taking down the session.
            if events[0].revents & libc::POLLIN != 0 {
                let _ = self.control();
                if let Some((stream, id)) = self.shutdown_reply.take() {
                    // A client may query or forget immediately after the ACK.
                    // Reap the shell and release the credential lock first.
                    drop(self);
                    return write_reply(
                        &mut Timed::new(&stream, TIMEOUT),
                        &id,
                        Ok(&Value::Bool(true)),
                    );
                }
            }
            if events[1].revents & libc::POLLIN != 0 {
                let _ = self.attach(&mut output);
            }
        }
        Ok(())
    }
}

fn watch(fd: i32, events: i16) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

/// Serve one session using the inherited bootstrap socket on stdin.
/// Arguments start with the namespace and session name, then the program and its argv.
pub fn run(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let startup = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let pid = peer(&startup, Some(unsafe { libc::getppid() } as u32))?;
    // Keep fd 0 occupied, but don't retain a duplicate of the bootstrap socket
    // throughout the session. The launcher supplied /dev/null on stdout.
    if unsafe { libc::dup2(libc::STDOUT_FILENO, libc::STDIN_FILENO) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut io = Timed::new(&startup, TIMEOUT);
    let id = Value::from(1);
    let mut host = match Host::open(args) {
        Ok(host) => host,
        Err(e) => {
            write_reply(&mut io, &id, Err((-32000, &e.to_string())))?;
            return Err(e);
        }
    };
    write_reply(&mut io, &id, Ok(&host.info()))?;
    io.begin_proof();
    authenticate_server(
        &mut io,
        host.reg.path.as_os_str().as_encoded_bytes(),
        process::id(),
        pid,
        &host.reg.key,
    )?;
    host.reg.committed = true;
    drop(startup);
    host.serve()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_overflow_discards_the_whole_stream() -> io::Result<()> {
        let mut output = Output::new(Instant::now() + STARTUP_WINDOW);
        let prefix = [b'x'; STARTUP_LIMIT];
        output.read(&mut &prefix[..])?;
        output.read(&mut &b"\x1b["[..])?;
        output.read(&mut &b"31mred"[..])?;
        assert!(output.take_startup().is_empty());
        Ok(())
    }

    #[test]
    fn startup_expires_even_during_authentication() -> io::Result<()> {
        let mut output = Output::new(Instant::now());
        output.read(&mut &b"old prompt"[..])?;
        assert!(output.take_startup().is_empty());
        Ok(())
    }
}
