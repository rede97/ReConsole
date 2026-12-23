//! Shared by the local client and the standalone host. Never use the process
//! working directory (which belongs to the application) for rendezvous.
use reconsole_tty::valid_name;
use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind, Read, Write};
use std::mem::{MaybeUninit, size_of};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Namespace {
    pub name: String,
    pub owner: String,
    pub directory: PathBuf,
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
    pub fn new(name: &str) -> io::Result<Self> {
        if !valid_name(name) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let uid = unsafe { libc::geteuid() };
        if uid != unsafe { libc::getuid() } {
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
            None => PathBuf::from(format!("/tmp/reconsole-{uid}")),
        };
        // A private leaf is not enough when another user can rename its parent.
        // Accept sticky /tmp, but never traverse symlinks or foreign directories.
        for parent in root.ancestors().skip(1) {
            let meta = fs::symlink_metadata(parent)?;
            let mode = meta.mode();
            if !meta.is_dir()
                || (meta.uid() != uid && meta.uid() != 0)
                || (mode & 0o022 != 0 && mode & libc::S_ISVTX == 0)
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

    pub fn key_path(&self, name: &str) -> io::Result<PathBuf> {
        if !valid_name(name) {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(self.directory.join(format!("session-{name}.rckey")))
    }

    // Keep sun_path independent of both (up to 64 byte) user-supplied names.
    // The locked key inode identifies a particular generation, not just a PID.
    pub fn socket(&self, inode: u64, channel: &str) -> PathBuf {
        self.root.join(format!("{inode:x}.{channel}"))
    }
}

pub fn peer(stream: &UnixStream, expected: Option<u32>) -> io::Result<u32> {
    let mut cred = MaybeUninit::<libc::ucred>::uninit();
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt initializes at most `len` bytes; check the returned
    // length before reading the kernel's credentials for this connection.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != size_of::<libc::ucred>() {
        return Err(ErrorKind::InvalidData.into());
    }
    let cred = unsafe { cred.assume_init() };
    if cred.uid != unsafe { libc::geteuid() }
        || cred.pid <= 0
        || expected.is_some_and(|pid| pid != cred.pid as u32)
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "unexpected Unix peer",
        ));
    }
    Ok(cred.pid as u32)
}

// Recompute the remaining budget on short reads/writes, including during the
// proof. A partial frame cannot extend a control connection indefinitely.
pub struct Timed<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl<'a> Timed<'a> {
    pub fn new(stream: &'a UnixStream, timeout: Duration) -> Self {
        Self {
            stream,
            deadline: Instant::now() + timeout,
        }
    }
    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| ErrorKind::TimedOut.into())
    }
}

pub fn timeout(e: io::Error) -> io::Error {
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
