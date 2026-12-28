use super::unsafe_path;
use crate::platform::account;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

pub(super) fn open() -> io::Result<File> {
    open_at(&account::home()?, account::uid()?)
}

fn child(parent: &File, name: &CStr, flags: i32) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::mode_t,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_at(home: &Path, uid: u32) -> io::Result<File> {
    // Pin every directory before descending, including parents of the home.
    const DIR: i32 = libc::O_PATH | libc::O_DIRECTORY;
    if !home.is_absolute() || home.parent().is_none() {
        return Err(unsafe_path());
    }
    let mut dir = File::open("/")?;
    for component in home.components().skip(1) {
        let Component::Normal(name) = component else {
            return Err(unsafe_path());
        };
        dir = child(&dir, &CString::new(name.as_bytes())?, DIR)?;
        let m = dir.metadata()?;
        if (m.uid() != 0 && m.uid() != uid)
            || (m.mode() & 0o022 != 0 && m.mode() & libc::S_ISVTX == 0)
        {
            return Err(unsafe_path());
        }
    }
    let m = dir.metadata()?;
    if m.uid() != uid || m.mode() & 0o022 != 0 {
        return Err(unsafe_path());
    }
    if unsafe { libc::mkdirat(dir.as_raw_fd(), c".ssh".as_ptr(), 0o700) } != 0 {
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::AlreadyExists {
            return Err(err);
        }
    }
    let ssh = child(&dir, c".ssh", DIR)?;
    let m = ssh.metadata()?;
    if m.uid() != uid || m.mode() & 0o7777 != 0o700 {
        return Err(unsafe_path());
    }
    let file = child(
        &ssh,
        c"authorized_keys",
        libc::O_CREAT | libc::O_RDWR | libc::O_APPEND | libc::O_NONBLOCK | libc::O_NOCTTY,
    )?;
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != uid || m.nlink() != 1 || m.mode() & 0o7777 != 0o600 {
        return Err(unsafe_path());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::super::tests::Temp;
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn refuses_redirects_shared_inodes_and_unsafe_permissions() {
        let temp = Temp::new();
        let uid = unsafe { libc::getuid() };
        let open = || open_at(&temp.0, uid);
        let ssh = temp.0.join(".ssh");
        let keys = ssh.join("authorized_keys");
        let target = temp.0.join("target");
        symlink(&temp.0, &ssh).unwrap();
        assert!(open().is_err());
        fs::remove_file(&ssh).unwrap();
        let file = open().unwrap();
        assert_eq!(ssh.metadata().unwrap().mode() & 0o777, 0o700);
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        drop(file);
        fs::rename(&keys, &target).unwrap();
        symlink(&target, &keys).unwrap();
        assert!(open().is_err());
        fs::remove_file(&keys).unwrap();
        fs::hard_link(&target, &keys).unwrap();
        assert!(open().is_err());
        fs::remove_file(&target).unwrap();
        fs::set_permissions(&keys, Permissions::from_mode(0o660)).unwrap();
        assert!(open().is_err());
        fs::remove_file(&keys).unwrap();
        fs::set_permissions(&ssh, Permissions::from_mode(0o770)).unwrap();
        assert!(open().is_err());
        assert!(!keys.exists());
    }
}
