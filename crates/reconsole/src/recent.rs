//! Launch recipes belong to the account and service, not to a live host or
//! its credential. The lock file stays put across atomic catalog replacements.
use crate::catalog::{Catalog, MAX_BYTES};
use crate::{Backend, valid_name};
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const LIMIT: usize = 100;

/// A previously successful launch. IDs are scoped to this account and
/// namespace. A recipe never identifies a running process or conveys access.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LaunchInfo {
    /// Opaque ID, stable until removal or eviction.
    pub id: String,
    /// Initial absolute working directory on the host.
    pub cwd: PathBuf,
    /// Program and arguments or a serial recipe, not a shell command string.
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

pub(crate) struct Recent(Catalog);

impl Recent {
    pub fn lock(backend: &Backend) -> io::Result<Self> {
        Catalog::lock(backend, "recent").map(Self)
    }

    pub fn read(&self) -> io::Result<Vec<LaunchInfo>> {
        self.load(None)
    }

    fn load(&self, selected: Option<&str>) -> io::Result<Vec<LaunchInfo>> {
        Self::resolve(self.0.read()?, selected)
    }

    fn resolve(
        mut entries: Vec<LaunchInfo>,
        selected: Option<&str>,
    ) -> io::Result<Vec<LaunchInfo>> {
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
        // Resolve a previously issued ID before merging equivalent old VT
        // recipes. Otherwise retain the newest row and its history budget.
        if let Some(id) = selected {
            let i = index(&entries, id)?;
            entries[..=i].rotate_right(1);
        }
        #[cfg(windows)]
        {
            let mut seen = std::collections::HashSet::new();
            entries.retain_mut(|entry| {
                crate::serial::normalize_registration(&mut entry.command)
                    .is_none_or(|settings| seen.insert(settings))
            });
        }
        Ok(entries)
    }

    pub fn clear(&self) -> io::Result<()> {
        self.0.clear()
    }

    pub fn forget(&self, id: &str) -> io::Result<()> {
        let mut entries = self.load(Some(id))?;
        entries.remove(0);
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
        #[cfg(windows)]
        let serial = match command {
            [crate::serial::MARKER, json] => Some(serde_json::from_str(json)?),
            _ => None,
        };
        let same = |e: &LaunchInfo| {
            #[cfg(windows)]
            if let Some(settings) = &serial {
                return e.command == command
                    || crate::serial::from_command(&e.command).as_ref() == Some(settings);
            }
            same_directory(&e.cwd, cwd) && e.command == command
        };
        let mut entry = if let Some(i) = entries.iter().position(same) {
            #[cfg(windows)]
            if serial.is_some() {
                let entry = &mut entries[i];
                if entry.cwd != cwd {
                    entry.cwd = cwd.to_owned();
                }
                if entry.command != command {
                    entry.command = command.iter().map(|s| (*s).to_owned()).collect();
                }
            }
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
        _directory: &Path,
        history: usize,
        launch: impl FnOnce(&LaunchInfo) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut entries = self.load(Some(id))?;
        entries[0].history = history;
        #[cfg(windows)]
        if let Some(settings) = crate::serial::recipe(&entries[0].command)? {
            // Never execute a legacy helper, even if its path still exists.
            let entry = &mut entries[0];
            if entry.command[0] != crate::serial::MARKER {
                entry.command = vec![
                    crate::serial::MARKER.into(),
                    serde_json::to_string(&settings)?,
                ];
            }
            if entry.cwd != _directory {
                entry.cwd = _directory.to_owned();
            }
        }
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
        self.0.replace(&bytes, commit)
    }
}

fn index(entries: &[LaunchInfo], id: &str) -> io::Result<usize> {
    entries
        .iter()
        .position(|e| e.id == id)
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "launch history entry not found"))
}

#[cfg(all(test, windows))]
#[test]
fn equivalent_vt_recipes_merge_without_breaking_old_selected_ids() {
    let settings = crate::serial::Settings::default();
    let canonical = serde_json::to_string(&settings).unwrap();
    let entry = |id: &str, mode: &str, history: usize| LaunchInfo {
        id: id.into(),
        cwd: PathBuf::from(r"C:\workspace").join(id),
        command: vec![
            crate::serial::MARKER.into(),
            canonical.replace("\"Terminal\"", mode),
        ],
        history,
        last_used_ms: 0,
    };
    let rows = vec![
        entry(
            "latest",
            r#"{"input":"Line","enter":"CrLf","newline":"Strip","vt":true}"#,
            2048,
        ),
        entry("older", "\"Terminal\"", 1024),
        entry("text", "\"Log\"", 0),
    ];
    let merged = Recent::resolve(rows.clone(), None).unwrap();
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].id, "latest");
    assert_eq!(merged[0].command[1], canonical);
    assert_eq!(merged[0].history, 2048);
    assert_eq!(merged[1].id, "text");
    let selected = Recent::resolve(rows, Some("older")).unwrap();
    assert_eq!(selected[0].id, "older");
    assert_eq!(selected[0].history, 1024);
    assert_eq!(selected[1].id, "text");
}
