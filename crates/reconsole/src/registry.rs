//! Per-user session registry. Platform backends own process creation, identity,
//! credential storage, and the terminal stream; the registry never owns a PTY.
use crate::{
    Backend, HistoryLimits, Runtime, SessionBuilder,
    catalog::Catalog,
    recent::{self, Recent},
};
use reconsole_tty::{HostInfo, SessionBackend, valid_name};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Interactive connection state, independent of activity inside the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// A client currently occupies the interactive seat.
    Attached,
    /// The host is alive, with no interactive client.
    Detached,
    /// The host is gone. Its saved launch can be restarted or forgotten.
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
    /// True for generated instances which are reclaimed on confirmed exit.
    pub auto_remove: bool,
    /// Whether launches of this registration participate in recent history.
    /// This is independent of whether the user has since removed that entry.
    pub remember: bool,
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
    fn instance() -> io::Result<Self> {
        Ok(Self(format!("run-{}", recent::unique_id()?)))
    }

    // A fast directory filter only. The registration, not its spelling,
    // authorizes cleanup; a legacy named session may share the prefix.
    fn candidate(&self) -> bool {
        self.0.len() == 36 && self.0.starts_with("run-")
    }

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
    // Registrations created before restart support did not store this budget.
    #[serde(default)]
    history: usize,
    #[serde(default = "default_rows")]
    history_rows: u32,
    // Missing in old records; explicitly false always means a persistent name.
    auto_remove: Option<bool>,
    // Old registrations never opted in to storing commands outside the registry.
    #[serde(default)]
    remember: bool,
}

#[derive(Serialize)]
struct NewRecord<'a> {
    name: &'a str,
    cwd: &'a Path,
    command: &'a [&'a str],
    history: usize,
    history_rows: u32,
    auto_remove: bool,
    remember: bool,
}

fn default_rows() -> u32 {
    HistoryLimits::default().rows
}

#[derive(Serialize, Deserialize)]
struct Scrollback {
    rows: u32,
}

impl Default for Scrollback {
    fn default() -> Self {
        Self {
            rows: default_rows(),
        }
    }
}

impl NewRecord<'_> {
    fn limits(&self) -> HistoryLimits {
        HistoryLimits {
            rows: self.history_rows,
            bytes: self.history,
        }
    }

    fn validate(&self) -> io::Result<()> {
        if self.command.first().is_none_or(|arg| arg.is_empty()) {
            return Err(invalid("missing program"));
        }
        if self.command.iter().any(|arg| arg.contains('\0')) {
            return Err(invalid("invalid argument"));
        }
        self.limits().validate()?;
        if !self.cwd.is_absolute() || !self.cwd.is_dir() {
            return Err(invalid(
                "expected existing absolute working directory on server",
            ));
        }
        Ok(())
    }
}

pub(super) struct Registry {
    pub backend: Backend,
    reaping: Mutex<bool>,
    legacy_instance: fn(&str) -> bool,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn registered() -> io::Error {
    io::Error::new(
        ErrorKind::AlreadyExists,
        "name already registered; use open to reconnect or restart an exited session",
    )
}

impl Runtime {
    /// Main-screen scrollback shared by launchers in this user namespace.
    pub fn history_rows(&self) -> io::Result<u32> {
        Ok(self.registry.history_limits()?.rows)
    }

    /// Set the row limit for future launches. Pass the previously displayed
    /// value to reject concurrent changes, or `None` to set it unconditionally.
    pub fn set_history_rows(&self, rows: u32, expected: Option<u32>) -> io::Result<()> {
        HistoryLimits {
            rows,
            ..Default::default()
        }
        .validate()?;
        let catalog = Catalog::lock(&self.registry.backend, "history")?;
        if let Some(old) = expected
            && old != catalog.read::<Scrollback>()?.rows
        {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "history settings changed",
            ));
        }
        if rows == default_rows() {
            return catalog.clear();
        }
        catalog.replace(&serde_json::to_vec(&Scrollback { rows })?, || Ok(()))
    }
}

impl Registry {
    fn history_limits(&self) -> io::Result<HistoryLimits> {
        let config: Scrollback = Catalog::lock(&self.backend, "history")?.read()?;
        let limits = HistoryLimits {
            rows: config.rows,
            ..Default::default()
        };
        limits.validate()?;
        Ok(limits)
    }

    pub fn new(backend: Backend, legacy_instance: fn(&str) -> bool) -> io::Result<Self> {
        fs::create_dir_all(backend.directory())?;
        Ok(Self {
            backend,
            reaping: Mutex::new(false),
            legacy_instance,
        })
    }

    fn candidate(&self, name: &Name) -> bool {
        name.candidate() || (self.legacy_instance)(name.as_str())
    }

    fn automatic(&self, record: &Record) -> bool {
        record
            .auto_remove
            .unwrap_or_else(|| (self.legacy_instance)(&record.name))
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
        let metadata = fs::symlink_metadata(self.path(name)).map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                io::Error::new(
                    err.kind(),
                    format!("session '{}' is not registered", name.as_str()),
                )
            } else {
                err
            }
        })?;
        if !metadata.is_file() {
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
        self: &Arc<Self>,
        builder: &SessionBuilder<'_>,
        program: &str,
        args: &[&str],
        reuse: bool,
    ) -> io::Result<Name> {
        let name = match builder.name {
            Some(name) => Name::new(name)?,
            None => Name::instance()?,
        };
        let _guard = self.mutation()?;
        if reuse && builder.name.is_some() {
            match self.lookup(&name) {
                Ok(()) => {
                    self.record(&name)?;
                    // Only absence of registration permits creation. A missing
                    // credential is not evidence of a vacant name.
                    self.backend.info(name.as_str())?.ok_or_else(registered)?;
                    return Ok(name);
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        let current;
        let cwd = match builder.cwd.as_deref() {
            Some(path) => path,
            None => {
                current = std::env::current_dir()?;
                &current
            }
        };
        let mut command = Vec::with_capacity(args.len() + 1);
        command.push(program);
        command.extend_from_slice(args);
        let limits = self.history_limits()?;
        let launch = NewRecord {
            name: name.as_str(),
            cwd,
            command: &command,
            history: builder.history.unwrap_or(limits.bytes),
            history_rows: limits.rows,
            auto_remove: builder.name.is_none(),
            remember: builder.remember,
        };
        launch.validate()?;
        if launch.auto_remove {
            self.ensure_cleanup()?;
        }
        self.remember(&launch, || self.create(&name, &launch))?;
        Ok(name)
    }

    // Lock order: runtime registry, then the account-wide recent list.
    // Resolve and replay under the same locks as removal and clear.
    pub fn replay(self: &Arc<Self>, id: &str) -> io::Result<Name> {
        let name = Name::instance()?;
        let _guard = self.mutation()?;
        let limits = self.history_limits()?;
        let recent = Recent::lock(&self.backend)?;
        self.ensure_cleanup()?;
        recent.replay(id, self.backend.directory(), limits.bytes, |entry| {
            let command: Vec<_> = entry.command.iter().map(String::as_str).collect();
            let launch = NewRecord {
                name: name.as_str(),
                cwd: &entry.cwd,
                command: &command,
                history: entry.history,
                history_rows: limits.rows,
                auto_remove: true,
                remember: true,
            };
            launch.validate()?;
            self.create(&name, &launch)
        })?;
        Ok(name)
    }

    fn remember(
        &self,
        launch: &NewRecord<'_>,
        start: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        if !launch.remember {
            return start();
        }
        Recent::lock(&self.backend)?.record(launch.cwd, launch.command, launch.history, start)
    }

    fn create(&self, name: &Name, launch: &NewRecord<'_>) -> io::Result<()> {
        let name_str = name.as_str();
        if self.backend.has_credential(name_str)? {
            return Err(registered());
        }
        let data = serde_json::to_vec(launch)?;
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
        if let Err(e) = save.and_then(|_| {
            self.backend
                .start_with_limits(name_str, launch.cwd, launch.command, launch.limits())
        }) {
            // A short-lived child can exit after the host commits its key but
            // before our readiness probe. Preserve the record for `forget`.
            if !self.backend.has_credential(name_str)? {
                fs::remove_file(record)?;
            }
            return Err(e);
        }
        Ok(())
    }

    // An embedding application may run with no manager. One weak worker is
    // sufficient while this runtime has generated instances. If the owner
    // exits first, the next SDK/manager open resumes collection.
    pub fn resume_cleanup(self: &Arc<Self>) -> io::Result<()> {
        for name in self.names()? {
            if self.candidate(&name?) {
                self.ensure_cleanup()?;
                break;
            }
        }
        Ok(())
    }

    fn ensure_cleanup(self: &Arc<Self>) -> io::Result<()> {
        let mut running = self.reaping.lock().unwrap();
        if *running {
            return Ok(());
        }
        let registry = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("session-cleanup".into())
            .spawn(move || {
                while let Some(registry) = registry.upgrade() {
                    match registry.sweep() {
                        Ok(false) => return,
                        Ok(true) => {}
                        Err(error) => eprintln!("ReConsole: session cleanup failed: {error}"),
                    }
                    drop(registry);
                    std::thread::sleep(Duration::from_secs(2));
                }
            })?;
        *running = true;
        Ok(())
    }

    fn sweep(&self) -> io::Result<bool> {
        let mut pending = Vec::new();
        {
            // Serialize the decision to stop with ensure_cleanup + registration.
            // Never hold this lock while sampling potentially slow live hosts.
            let _guard = self.mutation()?;
            for name in self.names()? {
                let name = name?;
                if self.candidate(&name) {
                    pending.push(name);
                }
            }
            if pending.is_empty() {
                *self.reaping.lock().unwrap() = false;
                return Ok(false);
            }
        }
        for name in pending {
            if matches!(self.backend.info(name.as_str()), Ok(None)) {
                self.collect(&name)?;
            }
        }
        Ok(true)
    }

    // Only called after observing a confirmed exit. Another process might have
    // collected it or registered the name again before we acquired the lock.
    fn collect(&self, name: &Name) -> io::Result<bool> {
        let _guard = self.mutation()?;
        let record = match self.record(name) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
            result => result?,
        };
        if !self.automatic(&record) || !matches!(self.backend.info(name.as_str()), Ok(None)) {
            return Ok(false);
        }
        self.backend.forget(name.as_str())?;
        fs::remove_file(self.path(name))?;
        Ok(true)
    }

    // Serialize the exit check, relaunch and seat acquisition with start and
    // forget, even when different SDK processes race to open the same name.
    pub fn open<T>(&self, name: &Name, attach: impl Fn() -> io::Result<T>) -> io::Result<T> {
        let _guard = self.mutation()?;
        match attach() {
            Err(e) if crate::is_session_exited(&e) => {
                self.relaunch(name)?;
                attach()
            }
            result => result,
        }
    }

    pub fn restart(&self, name: &Name) -> io::Result<()> {
        let _guard = self.mutation()?;
        if self.backend.info(name.as_str())?.is_some() {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "session '{}' is still running; restart only works after exit",
                    name.as_str()
                ),
            ));
        }
        self.relaunch(name)
    }

    // Called only with the mutation lock held and a confirmed exit. The
    // original registration stays in place even if the program cannot start.
    fn relaunch(&self, name: &Name) -> io::Result<()> {
        self.lookup(name)?;
        let record = self.record(name)?;
        if self.automatic(&record) {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "instance exited; launch a new instance from recent history",
            ));
        }
        let command: Vec<_> = record.command.iter().map(String::as_str).collect();
        let launch = NewRecord {
            name: name.as_str(),
            cwd: &record.cwd,
            command: &command,
            history: record.history,
            history_rows: record.history_rows,
            auto_remove: false,
            remember: record.remember,
        };
        launch.validate()?;
        self.remember(&launch, || {
            self.backend
                .restart(launch.name, launch.cwd, launch.command, launch.limits())
        })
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
        #[cfg(windows)]
        let record = {
            let mut record = record;
            crate::serial::normalize_registration(&mut record.command);
            record
        };
        let (status, host, error) = match self.backend.info(name.as_str()) {
            Ok(Some(host)) => (Status::live(&host), Some(host), None),
            Ok(None) => (Status::Exited, None, None),
            Err(e) => {
                // A collector may have unlinked the credential between reading
                // the record and probing the host. Don't publish a phantom row.
                if e.kind() == ErrorKind::NotFound && self.automatic(&record) {
                    let _guard = self.mutation()?;
                    self.lookup(name)?;
                }
                (Status::Unavailable, None, Some(e.to_string()))
            }
        };
        Ok(SessionInfo {
            auto_remove: self.automatic(&record),
            name: record.name,
            remember: record.remember,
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

    pub(crate) fn session_counts(&self) -> io::Result<(u32, u32)> {
        let mut attached = 0;
        let mut detached = 0;
        for name in self.names()? {
            if let Some(host) = self.backend.info(name?.as_str())? {
                if host.attached {
                    attached += 1;
                } else {
                    detached += 1;
                }
            }
        }
        Ok((attached, detached))
    }

    /// Sample only registered, requested hosts. Never load launch records,
    /// acquire the interactive seat, or read screen text.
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
                    for key in ["telemetry", "title", "cwd", "started_at_ms"] {
                        if let Some(value) = host.extra.remove(key) {
                            row["host"][key] = value;
                        }
                    }
                    row
                }
                Ok(None) if self.candidate(&name) && self.collect(&name)? => continue,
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
            match self.info(&name) {
                Ok(info)
                    if info.auto_remove
                        && info.status == Status::Exited
                        && self.collect(&name)? =>
                {
                    continue;
                }
                Ok(info) => entries.push(info),
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => entries.push(SessionInfo {
                    name: name.0,
                    status: Status::Unavailable,
                    auto_remove: false,
                    remember: false,
                    error: Some(e.to_string()),
                    cwd: None,
                    command: Vec::new(),
                    host: None,
                }),
            }
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }
}
