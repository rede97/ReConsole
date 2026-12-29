use crate::history::History;
use crate::modes::Tracker;
use crate::pty::Pty;
use reconsole_tty::unix::{
    Channel, HISTORY_LIMITS_ENV, Namespace, PROOF_TIMEOUT, TIMEOUT, Timed, peer,
};
use reconsole_tty::{
    Boundary, CHUNK_LIMIT, HistoryLimits, Output as Record, authenticate_server,
    read_server_request, write_reply,
};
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
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

// Held until all listeners and the PTY have been shut down. An unlocked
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
    framed: bool,
}

struct PageRequest {
    pid: u32,
    deadline: Instant,
    generation: u64,
    before: u64,
    rows: usize,
}

struct Pages {
    id: String,
    listener: Listener,
    pending: Option<PageRequest>,
    writers: Vec<JoinHandle<()>>,
}

impl Pages {
    fn open(path: PathBuf) -> io::Result<Self> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Self {
            id: format!("{:032x}", u128::from_ne_bytes(random)),
            listener: Listener::bind(path)?,
            pending: None,
            writers: Vec::new(),
        })
    }

    fn reserve(&mut self, params: &Value, pid: u32) -> Result<(), (i64, &'static str)> {
        if params["session_id"] != self.id {
            return Err((-32005, "session changed"));
        }
        // The next page may be requested while the previous writer is
        // returning from its final write. Bound even deliberately slow peers.
        self.writers.retain(|worker| !worker.is_finished());
        if self.writers.len() >= 2
            || self
                .pending
                .as_ref()
                .is_some_and(|p| Instant::now() < p.deadline)
        {
            return Err((-32004, "history export busy"));
        }
        self.pending = Some(PageRequest {
            pid,
            deadline: Instant::now() + TIMEOUT,
            generation: params["generation"].as_u64().unwrap(),
            before: params["before"].as_u64().unwrap(),
            rows: params["rows"].as_u64().unwrap() as usize,
        });
        Ok(())
    }

    fn accept(&mut self, history: &History, key: &Zeroizing<[u8; 32]>) -> io::Result<()> {
        let (socket, _) = self.listener.socket.accept()?;
        let Some(req) = &self.pending else {
            return Ok(());
        };
        if Instant::now() >= req.deadline {
            self.pending = None;
            return Ok(());
        }
        let pid = peer(&socket, Some(req.pid))?;
        let req = self.pending.take().unwrap();
        let page = history.page(&self.id, req.generation, req.before, req.rows)?;
        let path = self.listener.path.clone();
        let key = key.clone();
        // Neither proof nor delivery to a slow page reader may stall the PTY.
        let writer = thread::Builder::new().spawn(move || {
            if authenticate_server(
                &mut Timed::new(&socket, PROOF_TIMEOUT),
                path.as_os_str().as_encoded_bytes(),
                process::id(),
                pid,
                &key,
            )
            .is_ok()
            {
                let _ = Timed::new(&socket, TIMEOUT).write_all(&page);
            }
        })?;
        self.writers.push(writer);
        Ok(())
    }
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

// A restored grid can exceed the socket's send buffer. Keep the unsent
// suffix ahead of live output and service control traffic while it drains.
struct Viewer {
    socket: UnixStream,
    framed: bool,
    pending: Vec<u8>,
    sent: usize,
}

impl Viewer {
    fn new(socket: UnixStream, framed: bool) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            framed,
            pending: Vec::new(),
            sent: 0,
        })
    }

    fn room(&mut self, n: usize) -> io::Result<()> {
        if self.pending.len() - self.sent + n > reconsole_tty::MAX_REPLY {
            return Err(ErrorKind::WouldBlock.into());
        }
        if self.sent != 0 && self.pending.len() + n > self.pending.capacity() {
            self.pending.drain(..self.sent);
            self.sent = 0;
        }
        Ok(())
    }

    // Queue a complete update in wire order, then drain as far as possible.
    // POLLOUT resumes at the first unsent byte, even in a partial header.
    fn commit(&mut self, mark: Boundary) -> io::Result<()> {
        if self.framed {
            let record = Record::Commit(mark);
            self.room(record.framed_len())?;
            record.append_frame(&mut self.pending)?;
            if let Err(e) = self.flush()
                && e.kind() != ErrorKind::WouldBlock
            {
                return Err(e);
            }
        }
        Ok(())
    }
}

impl Write for Viewer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        if self.framed {
            let record = Record::Bytes(bytes);
            self.room(record.framed_len())?;
            record.append_frame(&mut self.pending)?;
        } else {
            if self.pending.is_empty() {
                match self.socket.write(bytes) {
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    result => return result,
                }
            }
            self.room(bytes.len())?;
            self.pending.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        while self.sent < self.pending.len() {
            match self.socket.write(&self.pending[self.sent..]) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => self.sent += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        self.sent = 0;
        if self.pending.capacity() > 2 * CHUNK_LIMIT {
            self.pending = Vec::new();
        } else {
            self.pending.clear();
        }
        Ok(())
    }
}

struct Host {
    scope: Namespace,
    name: String,
    ctl: Listener,
    vt: Listener,
    pages: Option<Pages>,
    pty: Pty,
    modes: Tracker,
    startup_deadline: Instant,
    pending: Option<Reservation>,
    active: Option<Viewer>,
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
        let limits = match std::env::var_os(HISTORY_LIMITS_ENV) {
            Some(value) => serde_json::from_slice(value.as_encoded_bytes())?,
            // Previous SDKs accepted only a zero-byte budget.
            None => HistoryLimits { rows: 0, bytes: 0 },
        };
        limits.validate()?;
        let reg = Registration::create(scope.key_path(&name)?)?;
        let inode = reg.file.metadata()?.ino();
        let ctl = Listener::bind(scope.socket(inode, Channel::Control))?;
        let vt = Listener::bind(scope.socket(inode, Channel::Vt))?;
        let pages = limits
            .enabled()
            .then(|| Pages::open(scope.socket(inode, Channel::History)))
            .transpose()?;
        let pty = Pty::spawn(args)?;
        Ok(Self {
            scope,
            name,
            ctl,
            vt,
            pages,
            pty,
            modes: Tracker::new(limits),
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
            "history":self.modes.history().info(),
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

    fn resize(&mut self, cols: u16, rows: u16) -> io::Result<bool> {
        if (cols, rows) == (self.pty.cols, self.pty.rows) {
            return Ok(false);
        }
        self.pty.resize(cols, rows)?;
        self.modes.resize(cols, rows);
        Ok(true)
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
                let mut info = self.info();
                let paging = self
                    .pages
                    .as_ref()
                    .filter(|_| params.get("scrollback").is_some());
                if let Some(pages) = paging {
                    info["scrollback"] = json!({"version":1, "session_id":pages.id});
                }
                self.pending = Some(Reservation {
                    pid,
                    deadline: Instant::now() + TIMEOUT,
                    size: params.get("cols").map(|_| grid()),
                    framed: paging.is_some(),
                });
                let reply = write_reply(&mut io, id, Ok(&info));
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
                match self.resize(cols, rows) {
                    Err(e) => return write_reply(&mut io, id, Err((-32000, &e.to_string()))),
                    Ok(true) => {
                        if let Some(viewer) = &mut self.active
                            && viewer.commit(self.modes.history().boundary()).is_err()
                        {
                            self.detach();
                        }
                    }
                    Ok(false) => {}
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
            Some("session.history") if params["format"] == "lines" => {
                let info = self.info();
                let Some(pages) = &mut self.pages else {
                    return write_reply(&mut io, id, Err((-32602, "history disabled")));
                };
                if let Err(e) = pages.reserve(params, pid) {
                    return write_reply(&mut io, id, Err(e));
                }
                let reply = write_reply(&mut io, id, Ok(&info));
                if reply.is_err() {
                    pages.pending = None;
                }
                return reply;
            }
            _ => return write_reply(&mut io, id, Err((-32601, "unsupported method"))),
        }
        write_reply(&mut io, id, Ok(&Value::Bool(true)))
    }

    fn attach(&mut self, output: &mut Output) -> io::Result<()> {
        if let Some(pending) = &self.pending
            && Instant::now() < pending.deadline
        {
            let (socket, _) = self.vt.accept(Some(pending.pid), &self.reg.key)?;
            let mut stream = Viewer::new(socket, pending.framed)?;
            let resized = match pending.size {
                Some((cols, rows)) => self.resize(cols, rows)?,
                None => false,
            };
            self.pending = None;
            // After authentication, send either the intact startup prefix or
            // the current page, never both (re-entering 1049 clears the page).
            let startup = output.take_startup();
            let mark = self.modes.history().boundary();
            if !startup.is_empty() && (!stream.framed || mark.sequence == 0) {
                stream.write_all(startup)?;
            } else if self.modes.resume(&mut stream)? && !resized {
                self.pty.request_redraw();
            }
            stream.commit(mark)?;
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
                    self.active.as_ref().map_or(-1, |v| v.socket.as_raw_fd()),
                    libc::POLLIN,
                ),
                watch(
                    self.pages
                        .as_ref()
                        .map_or(-1, |p| p.listener.socket.as_raw_fd()),
                    libc::POLLIN,
                ),
            ];
            if !self.unsent.is_empty() {
                events[3].events = 0;
            }
            if self.active.as_ref().is_some_and(|v| !v.pending.is_empty()) {
                events[3].events |= libc::POLLOUT;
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
            if events[3].revents & libc::POLLOUT != 0
                && let Some(viewer) = &mut self.active
                && viewer
                    .flush()
                    .is_err_and(|e| e.kind() != ErrorKind::WouldBlock)
            {
                self.detach();
            }
            if events[3].revents & !libc::POLLOUT != 0
                && let Some(viewer) = &mut self.active
            {
                if !self.unsent.is_empty() {
                    self.detach();
                } else {
                    match viewer.socket.read(&mut input) {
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
            // Drain even while detached. A reader exceeding the bounded queue
            // loses its seat rather than stalling the shell.
            if events[2].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                match output.read(&mut self.pty.master) {
                    Ok([]) => break,
                    Ok(bytes) => {
                        if self.modes.forward(bytes, self.active.as_mut()).is_err()
                            || self.active.as_mut().is_some_and(|viewer| {
                                viewer.commit(self.modes.history().boundary()).is_err()
                            })
                        {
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
            if events[4].revents & libc::POLLIN != 0
                && let Some(pages) = &mut self.pages
            {
                let _ = pages.accept(self.modes.history(), &self.reg.key);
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
    fn large_restore_drains_before_live_output_without_blocking_the_host() -> io::Result<()> {
        let (socket, mut peer) = UnixStream::pair()?;
        peer.set_nonblocking(true)?;
        let mut viewer = Viewer::new(socket, false)?;
        let mut expected = vec![b'x'; 1024 * 1024];
        viewer.write_all(&expected)?;
        viewer.write_all(b"live")?;
        expected.extend_from_slice(b"live");
        let mut received = Vec::new();
        let mut buf = [0; 16384];
        let deadline = Instant::now() + TIMEOUT;
        while received.len() < expected.len() {
            assert!(Instant::now() < deadline);
            if let Err(e) = viewer.flush() {
                assert_eq!(e.kind(), ErrorKind::WouldBlock);
            }
            match peer.read(&mut buf) {
                Ok(n) => received.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                Err(e) => return Err(e),
            }
        }
        assert_eq!(received, expected);
        assert!(viewer.pending.is_empty());
        Ok(())
    }

    #[test]
    fn blocked_viewer_preserves_commit_boundaries_across_partial_writes() -> io::Result<()> {
        let (socket, mut peer) = UnixStream::pair()?;
        peer.set_nonblocking(true)?;
        let mut viewer = Viewer::new(socket, true)?;
        let caps = reconsole_tty::Capabilities::negotiate(&json!({
            "scrollback":{"version":1,"session_id":"00112233445566778899aabbccddeeff"}
        }))?;
        let mut decoder = reconsole_tty::OutputDecoder::new(&caps);
        let restored = vec![b'x'; 1 << 20];
        viewer.write_all(&restored)?;
        viewer.commit(Boundary::default())?;
        viewer.write_all(b"live")?;
        viewer.commit(Boundary {
            next: 2,
            sequence: 1,
            ..Boundary::default()
        })?;
        let deadline = Instant::now() + TIMEOUT;
        let mut received = 0;
        let mut commits = Vec::new();
        let mut buf = [0; 16381];
        while commits.len() < 2 {
            assert!(Instant::now() < deadline);
            if let Err(e) = viewer.flush() {
                assert_eq!(e.kind(), ErrorKind::WouldBlock);
            }
            let n = match peer.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                Err(e) => return Err(e),
            };
            decoder.feed(&buf[..n], |event| match event {
                Record::Bytes(bytes) => received += bytes.len(),
                Record::Commit(b) => commits.push((received, b.next)),
                Record::Activity(..) => unreachable!(),
            })?;
        }
        assert_eq!(commits, [(restored.len(), 0), (restored.len() + 4, 2)]);
        decoder.finish()
    }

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
