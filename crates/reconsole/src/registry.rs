//! Per-user session registry. Platform backends own process creation, identity,
//! credential storage, and the terminal stream; the registry never owns a PTY.
use crate::Backend;
use reconsole_tty::{HostInfo, MAX_HISTORY_BYTES, SessionBackend, valid_name};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

/// Interactive connection state, independent of activity inside the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// A client currently occupies the interactive seat.
    Attached,
    /// The host is alive, with no interactive client.
    Detached,
    /// The host is gone. The registration remains until explicitly forgotten.
    Exited,
    /// The registration or host could not be queried; this is not proof of exit.
    Unavailable,
}

impl Status {
    fn live(host: &HostInfo) -> Self {
        if host.attached {
            Self::Attached
        } else {
            Self::Detached
        }
    }
}

/// A point-in-time view of a registered session. Contains the original arguments;
/// do not pass secrets on the command line.
#[derive(Debug, Serialize)]
pub struct SessionInfo {
    /// Normalized session name.
    pub name: String,
    /// Last observation of the host and its interactive seat.
    pub status: Status,
    /// Launch directory, absent for unreadable registrations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Program followed by arguments, empty for unreadable registrations.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Authenticated host details for live sessions only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<HostInfo>,
    /// Diagnostic for an unavailable registration or host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Validated, normalized session name. Required before deriving paths.
pub struct Name(String);

impl Name {
    pub fn new(name: &str) -> io::Result<Self> {
        if !valid_name(name) {
            return Err(invalid("invalid session name"));
        }
        Ok(Self(name.to_ascii_lowercase()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// Only these fields are durable. Host identity, availability and attachment
// always come from a fresh backend query, never a saved PID or status.
#[derive(Deserialize)]
struct Record {
    name: String,
    cwd: PathBuf,
    command: Vec<String>,
}

#[derive(Serialize)]
struct NewRecord<'a> {
    name: &'a str,
    cwd: &'a Path,
    command: &'a [&'a str],
}

pub(super) struct Registry {
    pub backend: Backend,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn registered() -> io::Error {
    io::Error::new(
        ErrorKind::AlreadyExists,
        "name already registered; forget exited session first",
    )
}

impl Registry {
    pub fn new(backend: Backend) -> io::Result<Self> {
        fs::create_dir_all(backend.directory())?;
        Ok(Self { backend })
    }

    fn path(&self, name: &Name) -> PathBuf {
        self.backend
            .directory()
            .join(format!("session-{}.json", name.as_str()))
    }

    // Open a distinct handle on every acquisition. Threads and independent
    // processes must contend on the same file, even across a failed launch.
    // Never unlink the lock file: a waiting process may already have it open.
    fn mutation(&self) -> io::Result<File> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.backend.directory().join("registry.lock"))?;
        file.lock()?;
        Ok(file)
    }

    pub fn lookup(&self, name: &Name) -> io::Result<()> {
        if !fs::symlink_metadata(self.path(name))?.is_file() {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn record(&self, name: &Name) -> io::Result<Record> {
        let record: Record = serde_json::from_slice(&fs::read(self.path(name))?)?;
        if record.name != name.as_str() || record.command.first().is_none_or(String::is_empty) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid session record",
            ));
        }
        Ok(record)
    }

    pub fn start(
        &self,
        name: &Name,
        cwd: Option<&Path>,
        program: &str,
        args: &[&str],
        history: usize,
        reuse: bool,
    ) -> io::Result<()> {
        let _guard = self.mutation()?;
        if reuse {
            match self.lookup(name) {
                Ok(()) => {
                    self.record(name)?;
                    // Only absence of registration permits creation. In particular,
                    // a missing key is also NotFound but must never trigger startup.
                    self.backend.info(name.as_str())?.ok_or_else(registered)?;
                    return Ok(());
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        if program.is_empty() {
            return Err(invalid("missing program"));
        }
        if program.contains('\0') || args.iter().any(|arg| arg.contains('\0')) {
            return Err(invalid("invalid argument"));
        }
        if history > MAX_HISTORY_BYTES {
            return Err(invalid("expected a history budget from 0 to 64MiB"));
        }
        let current;
        let cwd = match cwd {
            Some(path) => path,
            None => {
                current = std::env::current_dir()?;
                &current
            }
        };
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(invalid(
                "expected existing absolute working directory on server",
            ));
        }
        let name_str = name.as_str();
        if self.backend.has_credential(name_str)? {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "credential already exists; forget exited session first",
            ));
        }
        let mut command = Vec::with_capacity(args.len() + 1);
        command.push(program);
        command.extend_from_slice(args);
        let data = serde_json::to_vec(&NewRecord {
            name: name_str,
            cwd,
            command: &command,
        })?;
        let record = self.path(name);
        let mut file = File::create_new(&record).map_err(|e| {
            if e.kind() == ErrorKind::AlreadyExists {
                registered()
            } else {
                e
            }
        })?;
        let save = file.write_all(&data).and_then(|_| file.sync_all());
        drop(file);
        if let Err(e) = save.and_then(|_| self.backend.start(name_str, cwd, &command, history)) {
            // A short-lived child can exit after the host commits its key but
            // before our readiness probe. Preserve the record for `forget`.
            if !self.backend.has_credential(name_str)? {
                fs::remove_file(record)?;
            }
            return Err(e);
        }
        Ok(())
    }

    pub fn forget(&self, name: &Name) -> io::Result<()> {
        let _guard = self.mutation()?;
        self.record(name)?;
        if self.backend.info(name.as_str())?.is_some() {
            return Err(invalid("only exited sessions can be forgotten"));
        }
        self.backend.forget(name.as_str())?;
        fs::remove_file(self.path(name))
    }

    pub fn info(&self, name: &Name) -> io::Result<SessionInfo> {
        let record = self.record(name)?;
        let (status, host, error) = match self.backend.info(name.as_str()) {
            Ok(Some(host)) => (Status::live(&host), Some(host), None),
            Ok(None) => (Status::Exited, None, None),
            Err(e) => (Status::Unavailable, None, Some(e.to_string())),
        };
        Ok(SessionInfo {
            name: record.name,
            cwd: Some(record.cwd),
            command: record.command,
            status,
            host,
            error,
        })
    }

    fn names(&self) -> io::Result<impl Iterator<Item = io::Result<Name>>> {
        fn registered_name(entry: fs::DirEntry) -> io::Result<Option<Name>> {
            let file = entry.file_name();
            if let Some(name) = file
                .to_str()
                .and_then(|s| s.strip_prefix("session-"))
                .and_then(|s| s.strip_suffix(".json"))
                && valid_name(name)
                && entry.file_type()?.is_file()
            {
                return Ok(Some(Name(name.to_ascii_lowercase())));
            }
            Ok(None)
        }

        Ok(fs::read_dir(self.backend.directory())?
            .filter_map(|entry| entry.and_then(registered_name).transpose()))
    }

    /// Stop at the first registration without reading records or credentials.
    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.names()?.next().transpose()?.is_none())
    }

    /// Sample only registered, requested hosts. Never load command lines or
    /// working directories, acquire the interactive seat, or read screen text.
    pub fn statuses(&self, selected: impl Fn(&str) -> bool) -> io::Result<BTreeMap<String, Value>> {
        let mut rows = BTreeMap::new();
        for name in self.names()? {
            let name = name?;
            if !selected(name.as_str()) {
                continue;
            }
            let mut row = match self.backend.info(name.as_str()) {
                Ok(Some(mut host)) => {
                    let mut row = json!({"status":Status::live(&host), "host":{
                        "pid":host.pid, "cols":host.cols, "rows":host.rows
                    }});
                    if let Some(telemetry) = host.extra.remove("telemetry") {
                        row["host"]["telemetry"] = telemetry;
                    }
                    row
                }
                Ok(None) => json!({"status":Status::Exited}),
                Err(_) => json!({"status":Status::Unavailable}),
            };
            row["name"] = Value::String(name.0.clone());
            rows.insert(name.0, row);
        }
        Ok(rows)
    }

    pub fn list(&self) -> io::Result<Vec<SessionInfo>> {
        let mut entries = Vec::new();
        for name in self.names()? {
            let name = name?;
            entries.push(self.info(&name).unwrap_or_else(|e| SessionInfo {
                name: name.0,
                status: Status::Unavailable,
                error: Some(e.to_string()),
                cwd: None,
                command: Vec::new(),
                host: None,
            }));
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }
}
