//! Windows session adapter. OpenConsole owns ConDrv, the screen and the history.
//!
//! Use a **persistent** v1 host from the [ReConsole releases](https://github.com/rede97/ReConsole/releases).
//! The standard headless ConPTY binary does not accept `--persistent`.
#![cfg(windows)]
mod host;
mod launch;
use reconsole_platform_windows::{credential, ipc};

use credential::Secret;
use host::{Namespace, TIMEOUT};
use reconsole_tty::{HostInfo, SessionBackend, Snapshot, Terminal};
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
        let scope = Namespace::current(service)?;
        let local = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| io::Error::other("LOCALAPPDATA unavailable"))?;
        let directory = Path::new(&local)
            .join("ReConsole-Service")
            .join(scope.prefix.trim_end_matches('.'));
        Ok(Self {
            scope: Arc::new(scope),
            directory,
        })
    }

    fn key_path(&self, name: &str) -> io::Result<PathBuf> {
        self.scope.validate(name)?;
        Ok(self.directory.join(format!("session-{name}.rckey")))
    }

    fn key(&self, name: &str) -> io::Result<Secret> {
        credential::load_host(&self.key_path(name)?, self.scope.prefix.as_bytes())
    }

    fn action(&self, name: &str, method: &str, params: Value) -> io::Result<()> {
        let key = self.key(name)?;
        self.scope.session(name, &key).action(method, params, None)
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
        credential::save_host(&key_path, &key, self.scope.prefix.as_bytes())?;
        let result = launch::start(&self.scope, name, cwd, args, history, &key);
        if result.is_err() {
            fs::remove_file(key_path)?;
        }
        result
    }

    fn info(&self, name: &str) -> io::Result<Option<HostInfo>> {
        let key = self.key(name)?;
        match self
            .scope
            .session(name, &key)
            .info(None, Instant::now() + TIMEOUT)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            result => Ok(Some(serde_json::from_value(result?)?)),
        }
    }

    fn forget(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.key_path(name)?)
    }
    fn snapshot(&self, name: &str) -> io::Result<Snapshot> {
        let key = self.key(name)?;
        Ok(serde_json::from_value(
            self.scope.session(name, &key).snapshot()?,
        )?)
    }
    fn resize(&self, name: &str, cols: u16, rows: u16) -> io::Result<()> {
        self.action(name, "session.resize", json!({"cols":cols,"rows":rows}))
    }
    fn detach(&self, name: &str) -> io::Result<()> {
        self.action(name, "session.detach", json!({}))
    }
    fn terminate(&self, name: &str) -> io::Result<()> {
        self.action(name, "session.terminate", json!({}))
    }
    fn attach(&self, name: &str, size: Option<(u16, u16)>) -> io::Result<Self::Stream> {
        let key = self.key(name)?;
        let params = size.map_or_else(
            || json!({}),
            |(cols, rows)| json!({"cols":cols,"rows":rows}),
        );
        let (pid, vt) = self.scope.session(name, &key).attach(params)?;
        Ok(WindowsTerminal {
            pid,
            vt,
            scope: Arc::clone(&self.scope),
            name: name.into(),
            key,
        })
    }
}

/// An authenticated VT pipe bound to one host PID. Drop to release the seat.
pub struct WindowsTerminal {
    pid: u32,
    vt: ipc::Stream,
    scope: Arc<Namespace>,
    name: String,
    key: Secret,
}

impl Terminal for WindowsTerminal {
    fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        self.vt.read_for(buf, timeout_ms)
    }
    fn input(&self, bytes: &[u8]) -> io::Result<()> {
        self.vt.send(bytes, Instant::now() + Duration::from_secs(3))
    }
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.scope.session(&self.name, &self.key).action(
            "session.resize",
            json!({"cols":cols,"rows":rows}),
            Some(self.pid),
        )
    }
}
