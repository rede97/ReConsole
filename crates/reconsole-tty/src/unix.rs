//! Unix rendezvous, peer verification and socket deadlines for protocol v1.
//! Available with the `unix` feature. Both ends must use the same runtime
//! directory, independent of the hosted program's working directory.
use crate::valid_name;
use nix::sys::socket::{getsockopt, sockopt};
use nix::unistd::{geteuid, getuid};
use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Budget for session startup, control requests and pending VT reservations.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum duration of one mutual authentication exchange.
pub const PROOF_TIMEOUT: Duration = Duration::from_millis(1500);

/// Per-session Unix socket endpoints.
#[derive(Clone, Copy)]
pub enum Channel {
    /// A single authenticated control request and reply.
    Control,
    /// The interactive terminal byte stream.
    Vt,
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
    /// Start a budget on a blocking stream. Each operation sets the socket's
    /// corresponding timeout to the remaining budget.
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
}

fn timeout(e: io::Error) -> io::Error {
    if e.kind() == ErrorKind::WouldBlock {
        ErrorKind::TimedOut.into()
    } else {
        e
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(buf).map_err(timeout)
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(buf).map_err(timeout)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}
