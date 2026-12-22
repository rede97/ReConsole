//! Windows session adapter. OpenConsole owns ConDrv, the screen and the history.
pub mod device;
pub mod ipc;

use openconsole_protocol::{Secret, client, credential, pipe};
use reconsole_core::{SessionBackend, Terminal};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
use windows_sys::Win32::System::Threading::DETACHED_PROCESS;

pub struct WindowsBackend {
    scope: Arc<pipe::Namespace>,
    directory: PathBuf,
}

impl WindowsBackend {
    pub fn new(service: &str) -> io::Result<Self> {
        let scope = pipe::Namespace::current(service)?;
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

    fn key_path(&self, name: &str) -> io::Result<PathBuf> {
        self.scope.session(name, None)?;
        Ok(self.directory.join(format!("session-{name}.rckey")))
    }

    fn key(&self, name: &str) -> io::Result<Secret> {
        credential::load(&self.key_path(name)?, self.scope.prefix().as_bytes())
    }

    fn action(&self, name: &str, method: &str, params: Value) -> io::Result<()> {
        let key = self.key(name)?;
        client::control(self.scope.session(name, Some(&key))?, method, params).map(drop)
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

    fn start(&self, name: &str, cwd: &Path, args: &[&str], history: &str) -> io::Result<()> {
        pipe::history_bytes(history)?;
        let key_path = self.key_path(name)?;
        // The host creates the DPAPI file exclusively and commits it after spawn.
        // It never inherits the service's input, output or IPC streams.
        let mut child = Command::new(std::env::current_exe()?.with_file_name("OpenConsole.exe"))
            .args([
                "--persistent",
                name,
                "--namespace",
                self.scope.name(),
                "--history",
                history,
                "--key-file",
            ])
            .arg(&key_path)
            .arg("--")
            .args(args)
            .current_dir(cwd)
            .creation_flags(DETACHED_PROCESS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + client::TIMEOUT;
        let mut key = None;
        let ready = (|| loop {
            if let Some(status) = child.try_wait()? {
                return Err(io::Error::other(format!(
                    "OpenConsole exited during startup: {status}"
                )));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(ErrorKind::TimedOut, "OpenConsole not ready"));
            }
            if key.is_none() {
                match credential::load(&key_path, self.scope.prefix().as_bytes()) {
                    Ok(secret) => key = Some(secret),
                    Err(e)
                        if e.kind() == ErrorKind::NotFound
                            || matches!(
                                e.raw_os_error().map(|v| v as u32),
                                Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED)
                            ) =>
                    {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            let session = self.scope.session(name, key.as_ref())?;
            match client::request(
                session,
                "session.info",
                json!({}),
                Some(child.id()),
                deadline,
            ) {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::NotFound) => {
                    thread::sleep(Duration::from_millis(20))
                }
                result => return result.map(drop),
            }
        })();
        if ready.is_err() && child.kill().is_ok() {
            let _ = child.wait();
        }
        ready
    }

    fn info(&self, name: &str) -> io::Result<Option<Value>> {
        let key = self.key(name)?;
        let session = self.scope.session(name, Some(&key))?;
        match client::control(session, "session.info", json!({})) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            result => result.map(Some),
        }
    }

    fn forget(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.key_path(name)?)
    }
    fn snapshot(&self, name: &str) -> io::Result<Value> {
        let key = self.key(name)?;
        let mut data = Vec::new();
        client::snapshot(&mut data, self.scope.session(name, Some(&key))?, "json")?;
        Ok(serde_json::from_slice(&data)?)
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
        let (pid, vt) = client::attach(self.scope.session(name, Some(&key))?, params)?;
        Ok(WindowsTerminal {
            pid,
            vt,
            scope: Arc::clone(&self.scope),
            name: name.into(),
            key,
        })
    }
}

pub struct WindowsTerminal {
    pid: u32,
    vt: File,
    scope: Arc<pipe::Namespace>,
    name: String,
    key: Secret,
}

impl Terminal for WindowsTerminal {
    fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        pipe::read(&self.vt, buf, timeout_ms)
    }
    fn input(&self, bytes: &[u8]) -> io::Result<()> {
        pipe::write_all(&self.vt, bytes, 3000)
    }
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let session = self.scope.session(&self.name, Some(&self.key))?;
        client::request(
            session,
            "session.resize",
            json!({"cols":cols,"rows":rows}),
            Some(self.pid),
            Instant::now() + client::TIMEOUT,
        )
        .map(drop)
    }
}
