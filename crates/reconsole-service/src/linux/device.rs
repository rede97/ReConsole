//! Service-scoped Ed25519 seeds. Linux protects the file with owner permissions,
//! not DPAPI. Never follow a caller-supplied link while opening a credential.
use super::account;
use crate::invalid;
use reconsole_protocol::device;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use zeroize::Zeroizing;

// Pin the parent even across an SSH exchange. The only link followed by the
// private-file helpers is the kernel's reference to our own live directory fd.
struct Location {
    _directory: File,
    path: PathBuf,
}

impl Location {
    fn new(path: &Path) -> io::Result<Self> {
        let uid = account::uid()?;
        let name = path
            .file_name()
            .filter(|name| path.as_os_str().as_bytes().ends_with(name.as_bytes()))
            .ok_or_else(|| invalid("expected a device file name"))?;
        const FLAGS: i32 = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let mut dir = File::options()
            .read(true)
            .custom_flags(FLAGS)
            .open(if path.is_absolute() { "/" } else { "." })?;
        for part in path.parent().unwrap().components() {
            if matches!(part, Component::RootDir | Component::CurDir) {
                continue;
            }
            let part = CString::new(part.as_os_str().as_bytes())?;
            let fd = unsafe { libc::openat(dir.as_raw_fd(), part.as_ptr(), FLAGS) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            dir = unsafe { File::from_raw_fd(fd) };
        }
        let m = dir.metadata()?;
        // A sticky directory such as /tmp also protects an owned entry from
        // replacement, provided its directory owner is trusted.
        if (m.uid() != uid && m.uid() != 0) || (m.mode() & 0o022 != 0 && m.mode() & 0o1000 == 0) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "choose a device directory other users cannot modify (e.g. mode 0700)",
            ));
        }
        let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name);
        Ok(Self {
            _directory: dir,
            path,
        })
    }
}

struct Pending {
    location: Location,
    file: File,
    committed: bool,
}

impl Pending {
    fn same_file(&self, entry: &fs::Metadata) -> io::Result<bool> {
        let opened = self.file.metadata()?;
        Ok(opened.dev() == entry.dev() && opened.ino() == entry.ino())
    }

    fn persist(mut self) -> io::Result<()> {
        let current = account::open_private(&self.location.path)?;
        if !self.same_file(&current.metadata()?)? {
            return Err(io::Error::other("device file replaced during enrollment"));
        }
        self.committed = true;
        Ok(())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.committed
            && let Ok(entry) = self.location.path.symlink_metadata()
            && self.same_file(&entry).unwrap_or(false)
        {
            let _ = fs::remove_file(&self.location.path);
        }
    }
}

pub(crate) struct Identity {
    seed: Zeroizing<[u8; 32]>,
    pending: Option<Pending>,
}

impl Identity {
    pub(crate) fn open(path: &Path, service: &str, enroll: bool) -> io::Result<Self> {
        if !reconsole_protocol::valid_name(service) {
            return Err(invalid("invalid service name"));
        }
        let location = Location::new(path)?;
        const PREFIX: &[u8] = b"ReConsole/device/v1/";
        let mut seed = Zeroizing::new([0; 32]);
        let pending = if enroll {
            getrandom::fill(&mut seed[..]).map_err(|e| io::Error::other(e.to_string()))?;
            let file = account::create_private(&location.path)?;
            let mut pending = Pending {
                location,
                file,
                committed: false,
            };
            pending.file.write_all(PREFIX)?;
            pending.file.write_all(service.as_bytes())?;
            pending.file.write_all(&seed[..])?;
            pending.file.sync_all()?;
            Some(pending)
        } else {
            let mut file = account::open_private(&location.path)?;
            let mut header = Zeroizing::new([0; PREFIX.len() + 64]);
            let len = PREFIX.len() + service.len();
            if file.metadata()?.len() != (len + seed.len()) as u64 {
                return Err(invalid("invalid device key or wrong service"));
            }
            file.read_exact(&mut header[..len])?;
            if header[..len].strip_prefix(PREFIX) != Some(service.as_bytes()) {
                return Err(invalid("invalid device key or wrong service"));
            }
            file.read_exact(&mut seed[..])?;
            None
        };
        Ok(Self { seed, pending })
    }

    pub(crate) fn sign(&self, service: &str, challenge: &[u8; 32], request: &[u8]) -> Vec<u8> {
        device::sign(&self.seed, service, challenge, request)
    }

    pub(crate) fn persist(self) -> io::Result<()> {
        if let Some(pending) = self.pending {
            pending.persist()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            let id = u64::from_ne_bytes(crate::devices::random().unwrap());
            let path = std::env::temp_dir().join(format!("reconsole-key-{id:x}"));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn failed_enrollment_rolls_back_only_its_own_file() {
        let dir = Directory::new();
        let path = dir.0.join("desktop.key");
        let pending = Identity::open(&path, "desktop", true).unwrap();
        assert!(Identity::open(&path, "desktop", true).is_err());
        drop(pending);
        assert!(!path.exists());
        let pending = Identity::open(&path, "desktop", true).unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"replacement").unwrap();
        assert!(pending.persist().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
    }

    #[test]
    fn enrollment_survives_reopen_only_for_the_bound_service() {
        let dir = Directory::new();
        let path = dir.0.join("desktop.key");
        let pending = Identity::open(&path, "desktop", true).unwrap();
        assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o600);
        let challenge = [37; 32];
        let request = br#"{"op":"list"}"#;
        let proof = pending.sign("desktop", &challenge, request);
        pending.persist().unwrap();
        assert!(Identity::open(&path, "another", false).is_err());
        let key = Identity::open(&path, "desktop", false).unwrap();
        assert_eq!(key.sign("desktop", &challenge, request), proof);
        let scope = device::wake_scope("desktop");
        let wake = key.sign(&scope, &challenge, request);
        assert_eq!(
            device::verify(&scope, &challenge, &wake).unwrap().1,
            request
        );
        assert!(device::verify("desktop", &challenge, &wake).is_err());
        File::options()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&[0])
            .unwrap();
        assert!(Identity::open(&path, "desktop", false).is_err());
    }

    #[test]
    fn refuses_shared_permissions_and_linked_keys() {
        let dir = Directory::new();
        let path = dir.0.join("key");
        Identity::open(&path, "dev", true)
            .unwrap()
            .persist()
            .unwrap();
        let link = dir.0.join("link");
        symlink(&path, &link).unwrap();
        assert!(Identity::open(&link, "dev", false).is_err());
        assert!(Identity::open(&link, "dev", true).is_err());
        let parent = dir.0.join("alias");
        symlink(&dir.0, &parent).unwrap();
        assert!(Identity::open(&parent.join("key"), "dev", false).is_err());
        fs::remove_file(&link).unwrap();
        fs::hard_link(&path, &link).unwrap();
        assert!(Identity::open(&path, "dev", false).is_err());
        fs::remove_file(link).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(Identity::open(&path, "dev", false).is_err());
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(Identity::open(&dir.0.join("new"), "dev", true).is_err());
    }
}
