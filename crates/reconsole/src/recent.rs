//! Launch recipes belong to the account and service, not to a live host or
//! its credential. The lock file stays put across atomic catalog replacements.
use crate::{Backend, valid_name};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const LIMIT: usize = 100;
// Leave room for the service reply envelope, including for large SDK launches.
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// A previously successful launch. IDs are scoped to this account and
/// namespace. A recipe never identifies a running process or conveys access.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LaunchInfo {
    /// Opaque ID, stable until removal or eviction.
    pub id: String,
    /// Initial absolute working directory on the host.
    pub cwd: PathBuf,
    /// Program and exact argument vector, not a shell command string.
    pub command: Vec<String>,
    /// Most recent scrollback budget in bytes, not part of the identity.
    pub history: usize,
    /// Unix timestamp of the latest launch, in milliseconds.
    pub last_used_ms: u64,
}

pub(crate) fn unique_id() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

fn same_directory(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(windows)]
    {
        // Compare components so slash direction and trailing separators do
        // not split a Windows path. Never fold executable names or arguments.
        let mut b = b.components();
        return a.components().all(|c| {
            b.next().is_some_and(|d| {
                c.as_os_str()
                    .as_encoded_bytes()
                    .eq_ignore_ascii_case(d.as_os_str().as_encoded_bytes())
            })
        }) && b.next().is_none();
    }
    #[cfg(unix)]
    false
}

pub(crate) struct Recent {
    _lock: File,
    path: PathBuf,
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl Recent {
    pub fn lock(backend: &Backend) -> io::Result<Self> {
        let dir = backend.recent_dir()?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("recent.lock"))?;
        lock.lock()?;
        let path = dir.join("recent.json");
        // Interrupted writers may have left a private staging file. It never
        // constitutes a committed launch, even if the host is now alive.
        remove(&path.with_extension("tmp"))?;
        Ok(Self { _lock: lock, path })
    }

    pub fn read(&self) -> io::Result<Vec<LaunchInfo>> {
        let bytes = match fs::read(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            result => result?,
        };
        let entries: Vec<LaunchInfo> = serde_json::from_slice(&bytes)?;
        if entries.iter().any(|e| {
            !valid_name(&e.id)
                || !e.cwd.is_absolute()
                || e.command.first().is_none_or(String::is_empty)
        }) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid launch history",
            ));
        }
        Ok(entries)
    }

    pub fn clear(&self) -> io::Result<()> {
        remove(&self.path)
    }

    pub fn forget(&self, id: &str) -> io::Result<()> {
        let mut entries = self.read()?;
        entries.remove(index(&entries, id)?);
        if entries.is_empty() {
            return self.clear();
        }
        self.save(&entries, || Ok(()))
    }

    pub fn record(
        &self,
        cwd: &Path,
        command: &[&str],
        history: usize,
        launch: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut entries = self.read()?;
        let mut entry = if let Some(i) = entries
            .iter()
            .position(|e| same_directory(&e.cwd, cwd) && e.command == command)
        {
            entries.remove(i)
        } else {
            LaunchInfo {
                id: unique_id()?,
                cwd: cwd.to_owned(),
                command: command.iter().map(|s| (*s).to_owned()).collect(),
                history,
                last_used_ms: 0,
            }
        };
        entry.history = history;
        entries.insert(0, entry);
        entries.truncate(LIMIT);
        self.launch(entries, |_| launch())
    }

    pub fn replay(
        &self,
        id: &str,
        launch: impl FnOnce(&LaunchInfo) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut entries = self.read()?;
        let i = index(&entries, id)?;
        entries[..=i].rotate_right(1);
        self.launch(entries, launch)
    }

    fn launch(
        &self,
        mut entries: Vec<LaunchInfo>,
        launch: impl FnOnce(&LaunchInfo) -> io::Result<()>,
    ) -> io::Result<()> {
        entries[0].last_used_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis() as u64;
        let mut started = false;
        let result = self.save(&entries, || {
            launch(&entries[0])?;
            started = true;
            Ok(())
        });
        // A failed final rename cannot roll back a running program. Never tell
        // the caller to retry a launch that already took effect.
        if started && let Err(error) = &result {
            eprintln!("ReConsole: host started but launch history was not updated: {error}");
            return Ok(());
        }
        result
    }

    fn save(
        &self,
        entries: &[LaunchInfo],
        commit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut bytes = vec![b'['];
        for entry in entries {
            let previous = bytes.len();
            if previous > 1 {
                bytes.push(b',');
            }
            serde_json::to_writer(&mut bytes, entry)?;
            if bytes.len() >= MAX_BYTES {
                if previous == 1 {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "launch too large for recent history",
                    ));
                }
                bytes.truncate(previous);
                break;
            }
        }
        bytes.push(b']');
        let temp = self.path.with_extension("tmp");
        let mut options = File::options();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.write(true).create_new(true).open(&temp)?;
        let result = (|| {
            file.write_all(&bytes)?;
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

fn index(entries: &[LaunchInfo], id: &str) -> io::Result<usize> {
    entries
        .iter()
        .position(|e| e.id == id)
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "launch history entry not found"))
}
