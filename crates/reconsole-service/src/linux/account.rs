//! Persistent per-account policy, separate from the runtime socket directory.
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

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

// Do not select an account or its device grants from an SSH-supplied HOME.
pub(crate) fn home() -> io::Result<PathBuf> {
    uid()?;
    reconsole::unix::account_home()
}

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    uid()?;
    reconsole::unix::private_dir(path)
}

fn private_file(path: &Path, options: &mut OpenOptions, exclusive: bool) -> io::Result<File> {
    let uid = uid()?;
    let file = options
        .mode(0o600)
        .create_new(exclusive)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != uid || m.nlink() != 1 || m.mode() & 0o7777 != 0o600 {
        if exclusive {
            fs::remove_file(path)?;
        }
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "expected a private user-owned file (0600)",
        ));
    }
    Ok(file)
}

pub(crate) fn open_private(path: &Path) -> io::Result<File> {
    private_file(path, File::options().read(true), false)
}

pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    private_file(path, File::options().read(true).write(true), true)
}

pub(crate) fn directory(service: &str) -> io::Result<PathBuf> {
    uid()?;
    reconsole::unix::account_directory(service)
}

pub(crate) fn lease(service: &str) -> io::Result<File> {
    let path = directory(service)?.join("manager.lock");
    let file = private_file(
        &path,
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
        false,
    )?;
    file.try_lock()?;
    Ok(file)
}

pub(crate) fn on_demand(service: &str) -> io::Result<bool> {
    let file = match open_private(&directory(service)?.join("ssh-launch.json")) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let exe: PathBuf = serde_json::from_reader(file)?;
    Ok(exe == std::env::current_exe()?)
}

pub(crate) fn set_on_demand(service: &str, enable: bool) -> io::Result<()> {
    let dir = directory(service)?;
    let path = dir.join("ssh-launch.json");
    if on_demand(service)? == enable {
        return Ok(());
    }
    if !enable {
        return fs::remove_file(path);
    }
    let exe = std::env::current_exe()?;
    if !exe.is_file() || exe.as_os_str().as_bytes().contains(&b'$') {
        return Err(crate::invalid(
            "expected an installed executable without $ in its path",
        ));
    }
    let data = serde_json::to_vec(&exe)?;
    let temp = dir.join(format!("ssh-launch-{}.tmp", std::process::id()));
    let mut file = create_private(&temp)?;
    let saved = (|| {
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        // Never overwrite an opt-in belonging to another installation.
        fs::hard_link(&temp, &path)
    })();
    fs::remove_file(temp)?;
    saved
}
