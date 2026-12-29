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
use reconsole_tty::{
    Capabilities, HistoryLimits, HistoryPage, HostInfo, SessionBackend, Snapshot, Terminal,
};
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
        limits: HistoryLimits,
        key: &Secret,
    ) -> io::Result<()> {
        let session = Session::new(&self.scope, name, Some(key));
        launch::Launch {
            host: DirectHost::Adjacent,
            cwd: Some(cwd),
            size: None,
            pending: None,
        }
        .start(&session, args, limits, |pid, deadline| {
            session.info(Some(pid), deadline).map(drop)
        })
    }

    pub(crate) fn start_with_limits(
        &self,
        name: &str,
        cwd: &Path,
        args: &[&str],
        limits: HistoryLimits,
    ) -> io::Result<()> {
        limits.validate()?;
        let key_path = self.key_path(name)?;
        // Commit the capability before starting the host. A manager crash
        // after CreateProcess must not leave a running, unreachable session.
        let key = credential::generate_key()?;
        credential::save_host(&key_path, &key, self.scope.prefix().as_bytes())?;
        let result = self.launch(name, cwd, args, limits, &key);
        if result.is_err() {
            fs::remove_file(key_path)?;
        }
        result
    }

    // The registry holds the mutation lock and has authenticated the old
    // credential. Replace it atomically before spawning, so even a failed
    // launch leaves an inspectable, restartable registration.
    pub(crate) fn restart(
        &self,
        name: &str,
        cwd: &Path,
        args: &[&str],
        limits: HistoryLimits,
    ) -> io::Result<()> {
        limits.validate()?;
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
        self.launch(name, cwd, args, limits, &key)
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
        self.start_with_limits(
            name,
            cwd,
            args,
            HistoryLimits {
                bytes: history,
                ..Default::default()
            },
        )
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
    pub(crate) fn target(&self) -> (&str, u32) {
        (&self.name, self.host.id())
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    struct Host(WindowsBackend);

    impl Drop for Host {
        fn drop(&mut self) {
            let _ = self.0.terminate("shell");
            let _ = self.0.forget("shell");
            let _ = fs::remove_dir(self.0.directory());
        }
    }

    #[test]
    #[ignore = "set RECONSOLE_TEST_HOST to a freshly built persistent OpenConsole.exe"]
    fn history_limits_survive_host_restart() -> io::Result<()> {
        let path = std::env::var_os("RECONSOLE_TEST_HOST").expect("set RECONSOLE_TEST_HOST");
        let exe = std::path::absolute(path)?;
        let namespace = format!("hist-{:016x}", getrandom::u64().unwrap());
        let host = Host(WindowsBackend::with_host_directory(
            &namespace,
            exe.parent().unwrap(),
        )?);
        let backend = &host.0;
        fs::create_dir_all(backend.directory())?;
        let cwd = std::env::current_dir()?;
        let args = ["cmd.exe", "/d", "/q"];
        let mut previous = None;
        for (i, (rows, bytes)) in [(3, 65536), (3, 65536), (0, 65536), (7, 0)]
            .into_iter()
            .enumerate()
        {
            let limits = HistoryLimits { rows, bytes };
            if i == 0 {
                backend.start_with_limits("shell", &cwd, &args, limits)?;
            } else {
                backend.restart("shell", &cwd, &args, limits)?;
            }
            let info = backend.info("shell")?.unwrap();
            assert_eq!(info.extra["history"]["budget_rows"], rows);
            assert_eq!(info.extra["history"]["budget_bytes"], bytes);
            let view = crate::View::new(backend.attach_view("shell", 80, 8)?);
            let id = view.capabilities().session_id();
            if limits.enabled() {
                assert_ne!(id, previous.as_deref());
                previous = Some(id.unwrap().to_owned());
                // The launch override must never reach the hosted shell.
                view.input(b"if not defined RECONSOLE_TTY_HISTORY_LIMITS (for /l %i in (1,1,40) do @echo line_%i)\r")?;
                let mut decoder = view.decoder();
                let mut buf = [0; 4096];
                let mut mark = crate::Boundary::default();
                let deadline = Instant::now() + TIMEOUT;
                while mark.next < 24 {
                    if Instant::now() >= deadline {
                        return Err(ErrorKind::TimedOut.into());
                    }
                    let n = view.read_chunk(&mut buf, 2000)?;
                    if n == 0 {
                        return Err(ErrorKind::UnexpectedEof.into());
                    }
                    decoder.feed(&buf[..n], |event| {
                        if let crate::Output::Commit(boundary) = event {
                            mark = boundary;
                        }
                    })?;
                }
                assert_eq!(mark.next - mark.first, u64::from(rows));
            } else {
                assert_eq!(id, None);
                assert_eq!(
                    view.history_page(0, 1, 128).unwrap_err().kind(),
                    ErrorKind::Unsupported
                );
            }
            drop(view);
            backend.terminate_expected("shell", Some(info.pid), None)?;
            let deadline = Instant::now() + TIMEOUT;
            while backend.info("shell")?.is_some() {
                if Instant::now() >= deadline {
                    return Err(ErrorKind::TimedOut.into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(())
    }
}
