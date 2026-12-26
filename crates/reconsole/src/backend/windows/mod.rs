//! Windows session adapter. OpenConsole owns ConDrv, the screen and the history.
//!
//! Use a **persistent** v1 host from the [ReConsole releases](https://github.com/rede97/ReConsole/releases).
//! The standard headless ConPTY binary does not accept `--persistent`.
mod direct;
mod host;
mod launch;
pub use direct::{DirectAuth, DirectHost, DirectSession};
use reconsole_platform_windows::{credential, ipc};

use credential::Secret;
use host::{Session, TIMEOUT};
use reconsole_platform_windows::host::Namespace;
use reconsole_tty::{Capabilities, HistoryPage, HostInfo, SessionBackend, Snapshot, Terminal};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Native Windows sessions scoped to a user, logon and namespace.
pub struct WindowsBackend {
    scope: Arc<Namespace>,
    directory: PathBuf,
}

impl WindowsBackend {
    /// Resolve the current identity and registry path without starting a host.
    pub fn new(service: &str) -> io::Result<Self> {
        Self::from_scope(Namespace::current(service)?)
    }

    /// Share a trusted ReConsole installation with a separately installed app.
    /// All launches and pipe peer checks use only that directory's OpenConsole.exe.
    pub fn with_host_directory(service: &str, directory: &Path) -> io::Result<Self> {
        let identity = ipc::Identity::current()?.with_host_directory(directory)?;
        Self::from_scope(Namespace::with_identity(service, identity)?)
    }

    fn from_scope(scope: Namespace) -> io::Result<Self> {
        let local = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| io::Error::other("LOCALAPPDATA unavailable"))?;
        let directory = Path::new(&local)
            .join("ReConsole-Service")
            .join(scope.prefix().trim_end_matches('.'));
        Ok(Self {
            scope: Arc::new(scope),
            directory,
        })
    }

    // Launches, unlike host credentials, survive another logon by the same user.
    pub(crate) fn recent_dir(&self) -> io::Result<PathBuf> {
        let dir = self.directory.with_file_name(format!(
            "recent.{}.{}",
            self.scope.owner(),
            self.scope.name()
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn key_path(&self, name: &str) -> io::Result<PathBuf> {
        self.scope.validate(name)?;
        Ok(self.directory.join(format!("session-{name}.rckey")))
    }

    fn key(&self, name: &str) -> io::Result<Secret> {
        credential::load_host(&self.key_path(name)?, self.scope.prefix().as_bytes())
    }

    pub(crate) fn terminate_expected(
        &self,
        name: &str,
        expected: Option<u32>,
        attached: Option<bool>,
    ) -> io::Result<()> {
        Session::new(&self.scope, name, Some(&self.key(name)?)).terminate(expected, attached)
    }

    pub(crate) fn snapshot_expected(
        &self,
        name: &str,
        expected: Option<u32>,
    ) -> io::Result<Snapshot> {
        let key = self.key(name)?;
        Ok(serde_json::from_value(
            Session::new(&self.scope, name, Some(&key)).snapshot(expected)?,
        )?)
    }

    pub(crate) fn attach_expected(
        &self,
        name: &str,
        expected: Option<u32>,
        size: Option<(u16, u16)>,
    ) -> io::Result<WindowsTerminal> {
        WindowsTerminal::attach(
            &self.scope,
            name,
            Some(self.key(name)?),
            raw_params(size),
            expected,
        )
    }

    pub(crate) fn attach_view_expected(
        &self,
        name: &str,
        expected: Option<u32>,
        cols: u16,
        rows: u16,
    ) -> io::Result<(WindowsTerminal, Capabilities)> {
        WindowsTerminal::attach(
            &self.scope,
            name,
            Some(self.key(name)?),
            view_params(cols, rows),
            expected,
        )
        .map(WindowsTerminal::into_view)
    }

    pub(crate) fn serial_settings(&self, name: &str) -> io::Result<crate::serial::Settings> {
        let mut info = Session::new(&self.scope, name, Some(&self.key(name)?))
            .info(None, Instant::now() + TIMEOUT)?;
        let value = info.get_mut("serial").ok_or(ErrorKind::Unsupported)?;
        let settings: crate::serial::Settings = serde_json::from_value(value.take())?;
        settings.validate()?;
        Ok(settings)
    }

    pub(crate) fn configure_serial(
        &self,
        name: &str,
        settings: &crate::serial::Settings,
    ) -> io::Result<()> {
        Session::new(&self.scope, name, Some(&self.key(name)?)).configure_serial(settings)
    }

    fn launch(
        &self,
        name: &str,
        cwd: &Path,
        args: &[&str],
        history: usize,
        key: &Secret,
    ) -> io::Result<()> {
        let session = Session::new(&self.scope, name, Some(key));
        launch::Launch {
            host: DirectHost::Adjacent,
            cwd: Some(cwd),
            size: None,
            pending: None,
        }
        .start(&session, args, history, |pid, deadline| {
            session.info(Some(pid), deadline).map(drop)
        })
    }

    // The registry holds the mutation lock and has authenticated the old
    // credential. Replace it atomically before spawning, so even a failed
    // launch leaves an inspectable, restartable registration.
    pub(crate) fn restart(
        &self,
        name: &str,
        cwd: &Path,
        args: &[&str],
        history: usize,
    ) -> io::Result<()> {
        let path = self.key_path(name)?;
        let next = path.with_extension("rckey.next");
        if next.try_exists()? {
            fs::remove_file(&next)?;
        }
        let key = credential::generate_key()?;
        credential::save_host(&next, &key, self.scope.prefix().as_bytes())?;
        if let Err(err) = fs::rename(&next, path) {
            fs::remove_file(next)?;
            return Err(err);
        }
        self.launch(name, cwd, args, history, &key)
    }
}

impl SessionBackend for WindowsBackend {
    type Stream = WindowsTerminal;
    fn directory(&self) -> &Path {
        &self.directory
    }
    fn has_credential(&self, name: &str) -> io::Result<bool> {
        self.key_path(name)?.try_exists()
    }

    fn start(&self, name: &str, cwd: &Path, args: &[&str], history: usize) -> io::Result<()> {
        let key_path = self.key_path(name)?;
        // Commit the capability before starting the host. A manager crash
        // after CreateProcess must not leave a running, unreachable session.
        let key = credential::generate_key()?;
        credential::save_host(&key_path, &key, self.scope.prefix().as_bytes())?;
        let result = self.launch(name, cwd, args, history, &key);
        if result.is_err() {
            fs::remove_file(key_path)?;
        }
        result
    }

    fn info(&self, name: &str) -> io::Result<Option<HostInfo>> {
        let key = self.key(name)?;
        match Session::new(&self.scope, name, Some(&key)).info(None, Instant::now() + TIMEOUT) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            result => Ok(Some(serde_json::from_value(result?)?)),
        }
    }

    fn forget(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.key_path(name)?)
    }
    fn snapshot(&self, name: &str) -> io::Result<Snapshot> {
        self.snapshot_expected(name, None)
    }
    fn resize(&self, name: &str, cols: u16, rows: u16) -> io::Result<()> {
        Session::new(&self.scope, name, Some(&self.key(name)?)).resize(cols, rows, None)
    }
    fn detach(&self, name: &str) -> io::Result<()> {
        Session::new(&self.scope, name, Some(&self.key(name)?)).detach()
    }
    fn terminate(&self, name: &str) -> io::Result<()> {
        self.terminate_expected(name, None, None)
    }
    fn attach(&self, name: &str, size: Option<(u16, u16)>) -> io::Result<Self::Stream> {
        self.attach_expected(name, None, size)
    }

    fn attach_view(
        &self,
        name: &str,
        cols: u16,
        rows: u16,
    ) -> io::Result<(Self::Stream, Capabilities)> {
        self.attach_view_expected(name, None, cols, rows)
    }
}

fn raw_params(size: Option<(u16, u16)>) -> Value {
    size.map_or_else(
        || json!({}),
        |(cols, rows)| json!({"cols":cols,"rows":rows}),
    )
}

fn view_params(cols: u16, rows: u16) -> Value {
    json!({"cols":cols,"rows":rows,"scrollback":1,"activity":1})
}

/// An authenticated VT pipe bound to one host process. Drop to release the seat.
/// After a view attach, decode output according to the returned [`Capabilities`].
pub struct WindowsTerminal {
    host: ipc::HostProcess,
    vt: ipc::Stream,
    scope: Arc<Namespace>,
    name: String,
    key: Option<Secret>,
    caps: Capabilities,
}

impl WindowsTerminal {
    fn attach(
        scope: &Arc<Namespace>,
        name: &str,
        key: Option<Secret>,
        params: Value,
        expected: Option<u32>,
    ) -> io::Result<Self> {
        let attachment = Session::new(scope, name, key.as_ref()).attach(
            params,
            expected,
            Instant::now() + TIMEOUT,
        )?;
        Ok(Self::new(scope, name, key, attachment))
    }

    fn new(
        scope: &Arc<Namespace>,
        name: &str,
        key: Option<Secret>,
        (host, vt, caps): host::Attachment,
    ) -> Self {
        Self {
            host,
            vt,
            scope: Arc::clone(scope),
            name: name.into(),
            key,
            caps,
        }
    }

    fn into_view(self) -> (Self, Capabilities) {
        let caps = self.caps.clone();
        (self, caps)
    }

    fn session(&self) -> Session<'_> {
        Session::new(&self.scope, &self.name, self.key.as_ref())
    }
}

impl Terminal for WindowsTerminal {
    fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        self.vt.read_for(buf, timeout_ms)
    }
    fn input(&self, bytes: &[u8]) -> io::Result<()> {
        self.vt.send(bytes, Instant::now() + Duration::from_secs(3))
    }
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.session().resize(cols, rows, Some(self.host.id()))
    }
    fn history_page(&self, generation: u64, before: u64, rows: usize) -> io::Result<HistoryPage> {
        let id = self.caps.session_id().ok_or(ErrorKind::Unsupported)?;
        self.session()
            .history_page(self.host.id(), id, generation, before, rows)
    }
}
