//! Account-wide launch catalogs. Each stable lock file survives replacement
//! of its JSON file and serializes SDK and service processes across logons.
use crate::Backend;
use serde::de::DeserializeOwned;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

// Leave space in the service reply for its JSON envelope.
pub(crate) const MAX_BYTES: usize = 8 * 1024 * 1024;

pub(crate) struct Catalog {
    _lock: File,
    path: PathBuf,
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl Catalog {
    pub fn lock(backend: &Backend, name: &str) -> io::Result<Self> {
        let path = backend.recent_dir()?.join(name);
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        // Interrupted staging never constitutes a committed write.
        remove(&path.with_extension("tmp"))?;
        Ok(Self {
            _lock: lock,
            path: path.with_extension("json"),
        })
    }

    pub fn read<T: DeserializeOwned + Default>(&self) -> io::Result<T> {
        match fs::read(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(T::default()),
            bytes => Ok(serde_json::from_slice(&bytes?)?),
        }
    }

    pub fn clear(&self) -> io::Result<()> {
        remove(&self.path)
    }

    pub fn replace(&self, bytes: &[u8], commit: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let temp = self.path.with_extension("tmp");
        let mut options = File::options();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.write(true).create_new(true).open(&temp)?;
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            commit()?;
            fs::rename(&temp, &self.path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}
