//! Unix rendezvous, peer verification and socket deadlines for protocol v1.
//! Available with the `unix` feature. Both ends must use the same runtime
//! directory, independent of the hosted program's working directory.
use crate::valid_name;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{MsgFlags, getsockopt, recv, send, sockopt};
use nix::unistd::{geteuid, getuid};
use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Budget for session startup, control requests and pending VT reservations.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum duration of one mutual authentication exchange.
pub const PROOF_TIMEOUT: Duration = Duration::from_millis(1500);
/// Private SDK-to-host startup setting, removed before launching the PTY child.
/// Keeping argv unchanged lets older hosts continue to launch the same program.
pub const HISTORY_LIMITS_ENV: &str = "RECONSOLE_PTY_HISTORY_LIMITS";

/// Per-session Unix socket endpoints.
#[derive(Clone, Copy)]
pub enum Channel {
    /// A single authenticated control request and reply.
    Control,
    /// The interactive terminal byte stream.
    Vt,
    /// One independently authenticated history export.
    History,
}

/// Private rendezvous paths and identity shared by the SDK and Unix PTY host.
pub struct Namespace {
    name: String,
    owner: String,
    directory: PathBuf,
    root: PathBuf,
}

fn denied() -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        "unsafe ReConsole runtime directory",
    )
}

fn private(path: &Path, uid: u32) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o777 != 0o700 {
        return Err(denied());
    }
    Ok(())
}

fn ensure_private(path: &Path, uid: u32) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    private(path, uid)
}

impl Namespace {
    /// Validate the UID and create or open a private namespace under
    /// `XDG_RUNTIME_DIR`, or a private `reconsole-UID` under the system temp root.
    pub fn new(name: &str) -> io::Result<Self> {
        if !valid_name(name) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let uid = geteuid().as_raw();
        if uid != getuid().as_raw() {
            return Err(denied());
        }
        let root = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(path) => {
                let base = PathBuf::from(path);
                if !base.is_absolute() {
                    return Err(denied());
                }
                private(&base, uid)?;
                base.join("reconsole")
            }
            #[cfg(target_os = "linux")]
            None => PathBuf::from(format!("/tmp/reconsole-{uid}")),
            // /tmp is a symlink on macOS. Keep the no-symlink rule below.
            #[cfg(target_os = "macos")]
            None => PathBuf::from(format!("/private/tmp/reconsole-{uid}")),
        };
        // A private leaf is not enough when another user can rename its parent.
        // Accept sticky /tmp, but never traverse symlinks or foreign directories.
        for parent in root.ancestors().skip(1) {
            let meta = fs::symlink_metadata(parent)?;
            let mode = meta.mode();
            if !meta.is_dir()
                || (meta.uid() != uid && meta.uid() != 0)
                || (mode & 0o022 != 0 && mode & 0o1000 == 0)
                || parent.ends_with("..")
            {
                return Err(denied());
            }
        }
        ensure_private(&root, uid)?;
        let name = name.to_ascii_lowercase();
        let directory = root.join(&name);
        ensure_private(&directory, uid)?;
        Ok(Self {
            name,
            owner: uid.to_string(),
            directory,
            root,
        })
    }

    /// Canonical lowercase namespace used in host replies.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Owner's decimal UID as used in host replies.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Private directory containing this namespace's records and credentials.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Credential path for a validated session name, also used for launch proof.
    pub fn key_path(&self, name: &str) -> io::Result<PathBuf> {
        if !valid_name(name) {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(self.directory.join(format!("session-{name}.rckey")))
    }

    /// Derive the socket path from the locked credential's inode. This binds
    /// it to one session generation and keeps long names out of `sun_path`.
    pub fn socket(&self, inode: u64, channel: Channel) -> PathBuf {
        let suffix = match channel {
            Channel::Control => "ctl",
            Channel::Vt => "vt",
            Channel::History => "hist",
        };
        self.root.join(format!("{inode:x}.{suffix}"))
    }
}

/// Return the kernel-reported peer PID after checking its UID and, when
/// supplied, the expected process. This does not replace the session key proof.
pub fn peer(stream: &UnixStream, expected: Option<u32>) -> io::Result<u32> {
    #[cfg(target_os = "linux")]
    let (uid, pid) = {
        let cred = getsockopt(stream, sockopt::PeerCredentials)?;
        (cred.uid(), cred.pid())
    };
    #[cfg(target_os = "macos")]
    let (uid, pid) = (
        getsockopt(stream, sockopt::LocalPeerCred)?.uid(),
        getsockopt(stream, sockopt::LocalPeerPid)?,
    );
    if uid != geteuid().as_raw() || pid <= 0 || expected.is_some_and(|id| id != pid as u32) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "unexpected Unix peer",
        ));
    }
    Ok(pid as u32)
}

/// Socket reader and writer with one deadline across all short reads and
/// writes. A partial frame cannot extend the exchange indefinitely.
pub struct Timed<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl<'a> Timed<'a> {
    /// Start one budget for a blocking or nonblocking stream. Neither the
    /// socket timeouts nor the blocking mode of other descriptors are changed.
    pub fn new(stream: &'a UnixStream, timeout: Duration) -> Self {
        Self {
            stream,
            deadline: Instant::now() + timeout,
        }
    }

    /// Cap a bootstrap proof at [`PROOF_TIMEOUT`] without extending startup.
    pub fn begin_proof(&mut self) {
        self.deadline = self.deadline.min(Instant::now() + PROOF_TIMEOUT);
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| ErrorKind::TimedOut.into())
    }

    // BSD accept can inherit O_NONBLOCK, and Darwin rejects setsockopt after
    // peer shutdown even when a final reply is buffered. Attempt I/O first;
    // only wait for readiness if the operation would actually block.
    fn transfer(
        &self,
        events: PollFlags,
        mut operation: impl FnMut(RawFd) -> nix::Result<usize>,
    ) -> io::Result<usize> {
        let fd = self.stream.as_fd();
        loop {
            self.remaining()?;
            match operation(fd.as_raw_fd()) {
                Err(Errno::EINTR) => continue,
                Err(Errno::EAGAIN) => {}
                result => return Ok(result?),
            }
            let millis = self.remaining()?.as_nanos().div_ceil(1_000_000);
            let timeout = PollTimeout::try_from(millis).unwrap_or(PollTimeout::MAX);
            // On hangup the next recv drains remaining bytes or returns EOF.
            match poll(&mut [PollFd::new(fd, events)], timeout) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.transfer(PollFlags::POLLIN, |fd| {
            recv(fd, buf, MsgFlags::MSG_DONTWAIT)
        })
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // nix exposes the MSG_NOSIGNAL constant on Linux but not Darwin.
        let flags = MsgFlags::MSG_DONTWAIT | MsgFlags::from_bits_retain(nix::libc::MSG_NOSIGNAL);
        self.transfer(PollFlags::POLLOUT, |fd| send(fd, buf, flags))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_reply_survives_peer_close_then_reports_eof() -> io::Result<()> {
        let (reader, mut writer) = UnixStream::pair()?;
        writer.write_all(b"done")?;
        drop(writer);
        let mut stream = Timed::new(&reader, TIMEOUT);
        let mut reply = [0; 4];
        stream.read_exact(&mut reply)?;
        assert_eq!(&reply, b"done");
        assert_eq!(stream.read(&mut reply)?, 0);
        Ok(())
    }

    #[test]
    fn nonblocking_stream_waits_until_the_original_deadline() -> io::Result<()> {
        let (reader, _writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        let mut stream = Timed::new(&reader, Duration::from_millis(20));
        let error = stream.read(&mut [0]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(Instant::now() >= stream.deadline);
        assert_eq!(reader.read_timeout()?, None);
        Ok(())
    }
}
