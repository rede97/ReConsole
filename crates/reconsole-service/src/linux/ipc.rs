//! Linux manager IPC. Only the installed client image can initiate a local
//! request. Its bridge identifies itself at both IPC and request framing layers.
use reconsole_tty::unix::{Namespace, PROOF_TIMEOUT, TIMEOUT, Timed, peer};
use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::mem::{size_of, size_of_val};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn denied() -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        "unexpected ReConsole manager endpoint or peer",
    )
}

fn timeout(error: io::Error) -> io::Error {
    if error.kind() == ErrorKind::WouldBlock {
        ErrorKind::TimedOut.into()
    } else {
        error
    }
}

pub(crate) struct Stream(UnixStream);

impl Stream {
    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    pub(crate) fn set_read_timeout(&mut self, ms: u32) -> io::Result<()> {
        self.0
            .set_read_timeout(Some(Duration::from_millis(ms.into())))
    }
}

impl AsRawFd for Stream {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).map_err(timeout)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Like the pipe transport, charge short writes to one five-second budget.
        Timed::new(&self.0, TIMEOUT).write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

// Pin the validated namespace. This short alias is used for the syscalls only:
// the node lives at <Namespace::directory()>/manager.sock even for 64-byte names.
struct Endpoint {
    _directory: File,
    path: PathBuf,
}

impl Endpoint {
    fn open(scope: &Namespace) -> io::Result<Self> {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(scope.directory())?;
        let path = PathBuf::from(format!(
            "/proc/self/fd/{}/manager.sock",
            directory.as_raw_fd()
        ));
        Ok(Self {
            _directory: directory,
            path,
        })
    }

    fn node(&self) -> io::Result<Metadata> {
        let meta = fs::symlink_metadata(&self.path)?;
        if !meta.file_type().is_socket()
            || meta.uid() != unsafe { libc::getuid() }
            || meta.nlink() != 1
        {
            return Err(denied());
        }
        Ok(meta)
    }

    fn remove(&self, original: &Metadata) -> io::Result<()> {
        let current = self.node()?;
        if (current.dev(), current.ino()) != (original.dev(), original.ino()) {
            return Err(denied());
        }
        fs::remove_file(&self.path)
    }

    // The caller holds the service lease. Only ECONNREFUSED on an owned,
    // single-link socket proves that it was left behind by a dead listener.
    fn retire(&self) -> io::Result<()> {
        let node = match self.node() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        match dial(&self.path) {
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => self.remove(&node),
            Err(e) => Err(e),
            Ok(_) => Err(ErrorKind::AddrInUse.into()),
        }
    }
}

// UnixStream::connect can block forever on a full Linux accept queue. Install
// SO_SNDTIMEO before connect, not just for the subsequent handshake writes.
fn dial(path: &Path) -> io::Result<UnixStream> {
    let mut addr = libc::sockaddr_un {
        sun_family: libc::AF_UNIX as _,
        sun_path: [0; 108],
    };
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(ErrorKind::InvalidInput.into());
    }
    for (dst, &byte) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = byte as libc::c_char;
    }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket returned a fresh owned Unix stream descriptor; the
    // pathname is NUL-terminated and the sockaddr stays live through connect.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    stream.set_write_timeout(Some(TIMEOUT))?;
    if unsafe { libc::connect(fd, (&raw const addr).cast(), size_of_val(&addr) as _) } < 0 {
        return Err(timeout(io::Error::last_os_error()));
    }
    Ok(stream)
}

fn verified_pid(stream: &UnixStream) -> io::Result<u32> {
    // SO_PEERCRED gives the effective UID and PID. Linux also checks the real,
    // saved and effective IDs when following /proc/PID/exe (PTRACE_MODE_READ_FSCREDS).
    // Compare the executable itself, never a mutable argv or a path string.
    let pid = peer(stream, None)?;
    let ours = fs::metadata("/proc/self/exe").map_err(|_| denied())?;
    let theirs = fs::metadata(format!("/proc/{pid}/exe")).map_err(|_| denied())?;
    if (ours.dev(), ours.ino()) != (theirs.dev(), theirs.ino()) {
        return Err(denied());
    }
    Ok(pid)
}

const LOCAL: u8 = 1;
const BRIDGE: u8 = 2;
// Version, ingress, manager PID, client PID, canonical zero-padded service.
type Preface = [u8; 4 + 1 + 4 + 4 + 64];

fn preface(name: &str, role: u8, manager: u32, client: u32) -> Preface {
    let mut bytes = [0; size_of::<Preface>()];
    bytes[..4].copy_from_slice(b"RCM1");
    bytes[4] = role;
    bytes[5..9].copy_from_slice(&manager.to_le_bytes());
    bytes[9..13].copy_from_slice(&client.to_le_bytes());
    bytes[13..13 + name.len()].copy_from_slice(name.as_bytes());
    bytes
}

fn open(service: &str, role: u8) -> io::Result<Stream> {
    // An unavailable runtime directory isn't evidence of a missing manager.
    let namespace_error = |e: io::Error| {
        if e.kind() == ErrorKind::NotFound {
            denied()
        } else {
            e
        }
    };
    let scope = Namespace::new(service).map_err(namespace_error)?;
    let endpoint = Endpoint::open(&scope).map_err(namespace_error)?;
    endpoint.node()?;
    let stream = dial(&endpoint.path).map_err(|e| {
        if role == LOCAL && e.kind() == ErrorKind::ConnectionRefused {
            // An explicit owner start can retire a stale node under the lease.
            // A bridge must not start a replacement for a refused endpoint.
            ErrorKind::NotFound.into()
        } else {
            e
        }
    })?;
    let pid = verified_pid(&stream)?;
    let mut hello = preface(scope.name(), role, pid, std::process::id());
    let mut io = Timed::new(&stream, TIMEOUT);
    io.write_all(&hello)?;
    let mut reply = [0; size_of::<Preface>()];
    io.read_exact(&mut reply)?;
    hello[4] |= 0x80;
    if reply != hello {
        return Err(denied());
    }
    stream.set_read_timeout(None)?;
    Ok(Stream(stream))
}

pub(crate) fn connect(service: &str) -> io::Result<Stream> {
    open(service, LOCAL)
}

pub(crate) fn connect_bridge(service: &str) -> io::Result<Stream> {
    open(service, BRIDGE)
}

pub(crate) struct Shutdown(UnixListener);

impl Shutdown {
    pub(crate) fn stop(&self) -> io::Result<()> {
        if unsafe { libc::shutdown(self.0.as_raw_fd(), libc::SHUT_RDWR) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

const MAX_PENDING: usize = 128;
struct Pending {
    stream: UnixStream,
    pid: u32,
    deadline: Instant,
    bytes: Preface,
    used: usize,
}

pub(crate) struct Listener {
    socket: UnixListener,
    endpoint: Endpoint,
    node: Metadata,
    name: String,
    pending: Vec<Pending>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.endpoint.remove(&self.node);
    }
}

impl Listener {
    pub(crate) fn new(service: &str) -> io::Result<Self> {
        if unsafe { libc::getuid() } == 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "run the service as an ordinary user",
            ));
        }
        Self::bind(&Namespace::new(service)?)
    }

    fn bind(scope: &Namespace) -> io::Result<Self> {
        let endpoint = Endpoint::open(scope)?;
        endpoint.retire()?;
        let socket = UnixListener::bind(&endpoint.path)?;
        let listener = Self {
            node: endpoint.node()?,
            socket,
            endpoint,
            name: scope.name().into(),
            pending: Vec::new(),
        };
        fs::set_permissions(&listener.endpoint.path, Permissions::from_mode(0o600))?;
        listener.socket.set_nonblocking(true)?;
        Ok(listener)
    }

    pub(crate) fn shutdown_handle(&self) -> io::Result<Shutdown> {
        self.socket.try_clone().map(Shutdown)
    }

    fn finish(&self, request: Pending) -> io::Result<(Stream, bool)> {
        let role = request.bytes[4];
        let mut expected = preface(&self.name, role, std::process::id(), request.pid);
        if !matches!(role, LOCAL | BRIDGE) || request.bytes != expected {
            return Err(denied());
        }
        expected[4] |= 0x80;
        request.stream.set_nonblocking(false)?;
        Timed::new(&request.stream, PROOF_TIMEOUT).write_all(&expected)?;
        Ok((Stream(request.stream), role == LOCAL))
    }

    // Never block the listener on a partial handshake. Its own deadline is
    // independent of the caller's idle budget and the other ready clients.
    pub(crate) fn accept(&mut self, wait_ms: Option<u32>) -> io::Result<(Stream, bool)> {
        let end = wait_ms.map(|ms| Instant::now() + Duration::from_millis(ms.into()));
        let mut fds = [libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        }; MAX_PENDING + 1];
        fds[0].fd = self.socket.as_raw_fd();
        let mut first = true;
        loop {
            let now = Instant::now();
            if !first && end.is_some_and(|deadline| now >= deadline) {
                return Err(ErrorKind::TimedOut.into());
            }
            first = false;
            self.pending.retain(|p| p.deadline > now);
            let mut next = end;
            for (fd, pending) in fds[1..].iter_mut().zip(&self.pending) {
                fd.fd = pending.stream.as_raw_fd();
                next = Some(next.map_or(pending.deadline, |time| time.min(pending.deadline)));
            }
            // Even when full, poll for POLLHUP so stop() is immediate.
            fds[0].events = if self.pending.len() < MAX_PENDING {
                libc::POLLIN
            } else {
                0
            };
            let ms = next.map_or(-1, |deadline| {
                deadline
                    .saturating_duration_since(now)
                    .as_nanos()
                    .div_ceil(1_000_000)
                    .min(i32::MAX as u128) as i32
            });
            let active = &mut fds[..=self.pending.len()];
            let n = unsafe { libc::poll(active.as_mut_ptr(), active.len() as _, ms) };
            if n < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if active[0].revents & libc::POLLHUP != 0 {
                return Err(ErrorKind::ConnectionAborted.into());
            }
            if n == 0 {
                continue;
            }
            if let Some(i) = active[1..].iter().position(|fd| fd.revents != 0) {
                let pending = &mut self.pending[i];
                match pending.stream.read(&mut pending.bytes[pending.used..]) {
                    Ok(0) => {
                        self.pending.swap_remove(i);
                    }
                    Ok(n) => {
                        pending.used += n;
                        if pending.used == pending.bytes.len() {
                            let request = self.pending.swap_remove(i);
                            return self.finish(request);
                        }
                    }
                    Err(e)
                        if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
                    Err(e) => {
                        self.pending.swap_remove(i);
                        return Err(e);
                    }
                }
                continue;
            }
            match self.socket.accept() {
                Ok((stream, _)) => {
                    let pid = verified_pid(&stream)?;
                    stream.set_nonblocking(true)?;
                    self.pending.push(Pending {
                        stream,
                        pid,
                        deadline: Instant::now() + PROOF_TIMEOUT,
                        bytes: [0; size_of::<Preface>()],
                        used: 0,
                    });
                }
                Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::thread;

    struct Scope(Namespace);

    impl Scope {
        fn new() -> Self {
            let mut random = [0; 16];
            getrandom::fill(&mut random).unwrap();
            let name = format!("{:064x}", u128::from_le_bytes(random));
            Self(Namespace::new(&name).unwrap())
        }
    }

    impl Drop for Scope {
        fn drop(&mut self) {
            let _ = fs::remove_dir(self.0.directory());
        }
    }

    #[test]
    fn partial_client_does_not_block_owner_or_promote_bridge() {
        let scope = Scope::new();
        let name = scope.0.name();
        let mut listener = Listener::bind(&scope.0).unwrap();
        let mut stalled = dial(&listener.endpoint.path).unwrap();
        stalled.write_all(b"R").unwrap();
        thread::scope(|threads| {
            for (open, owner) in [(connect_bridge as fn(&str) -> _, false), (connect, true)] {
                let client = threads.spawn(move || open(name));
                let (mut server, local) = listener.accept(Some(2000)).unwrap();
                assert_eq!(local, owner);
                let mut client = client.join().unwrap().unwrap();
                client.write_all(b"data").unwrap();
                let mut bytes = [0; 4];
                server.read_exact(&mut bytes).unwrap();
                assert_eq!(&bytes, b"data");
            }
        });
        assert_eq!(
            listener.accept(Some(5)).err().unwrap().kind(),
            ErrorKind::TimedOut
        );
        listener.shutdown_handle().unwrap().stop().unwrap();
        assert_eq!(
            listener.accept(Some(1000)).err().unwrap().kind(),
            ErrorKind::ConnectionAborted
        );
    }

    #[test]
    fn rejects_wrong_instance_pid_or_ingress_role() {
        let scope = Scope::new();
        let mut listener = Listener::bind(&scope.0).unwrap();
        let pid = std::process::id();
        for hello in [
            preface("other", LOCAL, pid, pid),
            preface(scope.0.name(), LOCAL, pid, 0),
            preface(scope.0.name(), LOCAL, 0, pid),
            preface(scope.0.name(), BRIDGE, pid, 0),
            preface(scope.0.name(), 0, pid, pid),
        ] {
            let mut client = dial(&listener.endpoint.path).unwrap();
            client.write_all(&hello).unwrap();
            assert_eq!(
                listener.accept(Some(1000)).err().unwrap().kind(),
                ErrorKind::PermissionDenied
            );
        }
    }

    #[test]
    fn retires_only_dead_sockets_and_leaves_replacements_alone() {
        let scope = Scope::new();
        let endpoint = Endpoint::open(&scope.0).unwrap();
        let path = &endpoint.path;
        assert_eq!(
            connect_bridge(scope.0.name()).err().unwrap().kind(),
            ErrorKind::NotFound
        );
        symlink("missing", path).unwrap();
        assert_eq!(
            connect_bridge(scope.0.name()).err().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            Listener::bind(&scope.0).err().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
        assert!(path.is_symlink());
        fs::remove_file(path).unwrap();
        drop(UnixListener::bind(path).unwrap());
        assert_eq!(
            connect(scope.0.name()).err().unwrap().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            connect_bridge(scope.0.name()).err().unwrap().kind(),
            ErrorKind::ConnectionRefused
        );
        let listener = Listener::bind(&scope.0).unwrap();
        assert_eq!(
            Listener::bind(&scope.0).err().unwrap().kind(),
            ErrorKind::AddrInUse
        );
        fs::remove_file(path).unwrap();
        fs::write(path, b"keep").unwrap();
        drop(listener);
        assert_eq!(
            Listener::bind(&scope.0).err().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read(path).unwrap(), b"keep");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn read_timeout_is_not_eof_and_a_clone_can_still_write() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let mut reader = Stream(a);
        let mut writer = reader.try_clone().unwrap();
        reader.set_read_timeout(5).unwrap();
        assert_eq!(
            reader.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        writer.write_all(b"x").unwrap();
        let mut byte = [0];
        b.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'x']);
    }
}
