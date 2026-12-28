//! Account identity and the manager lease, shared across login sessions.
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

pub(crate) fn uid() -> io::Result<u32> {
    let uid = unsafe { libc::getuid() };
    if uid == 0 || uid != unsafe { libc::geteuid() } || unsafe { libc::getgid() != libc::getegid() }
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "run ReConsole as an unprivileged user, without sudo",
        ));
    }
    Ok(uid)
}

// Never select the account's home from an SSH-supplied environment variable.
pub(crate) fn home() -> io::Result<PathBuf> {
    uid()?;
    reconsole::unix::account_home()
}

pub(crate) fn lease(service: &str) -> io::Result<File> {
    let uid = uid()?;
    let path = reconsole::unix::account_directory(service)?.join("manager.lock");
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != uid || m.nlink() != 1 || m.mode() & 0o7777 != 0o600 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "expected a private user-owned manager lock (0600)",
        ));
    }
    file.try_lock()?;
    Ok(file)
}
