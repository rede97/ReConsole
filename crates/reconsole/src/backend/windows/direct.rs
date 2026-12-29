use super::credential::{self, Secret};
use super::host::{Session, TIMEOUT};
use super::{WindowsTerminal, ipc, launch, raw_params, view_params};
use crate::{Terminal, View, grid};
use reconsole_platform_windows::host::Namespace;
use reconsole_tty::HistoryLimits;
use serde_json::Value;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf, absolute};
use std::sync::Arc;
use std::time::Instant;

/// Access policy for one unregistered session. No mode is tried implicitly.
#[derive(Clone, Copy, Debug)]
pub enum DirectAuth<'a> {
    /// Trust processes of the same Windows user, logon and integrity level.
    User,
    /// Additionally prove possession of the host key on every channel. Use a
    /// private local directory. Starting creates a new file; attaching reads it.
    KeyFile(&'a Path),
}

/// Permitted native host images for unregistered sessions.
#[derive(Clone, Copy, Debug)]
pub enum DirectHost {
    /// Start or attach only to the adjacent persistent `OpenConsole.exe`.
    Adjacent,
    /// For the combined `openconsole-cpui.exe` client only. Start this exact
    /// image and allow attachment to it or the adjacent `OpenConsole.exe`.
    Embedded,
}

impl DirectHost {
    fn namespace(self, name: &str) -> io::Result<Namespace> {
        match self {
            Self::Adjacent => Namespace::current(name),
            Self::Embedded => {
                Namespace::with_identity(name, ipc::Identity::current()?.with_embedded_host()?)
            }
        }
    }
}

/// A Windows host endpoint without a registry entry. Dropping this descriptor
/// or an attached terminal does not stop a persistent host.
pub struct DirectSession {
    scope: Arc<Namespace>,
    host: DirectHost,
    name: String,
    key_file: Option<PathBuf>,
}

impl DirectSession {
    /// Validate the endpoint and resolve any relative credential path now.
    /// This neither creates the file nor connects to a host.
    pub fn new(
        namespace: &str,
        name: &str,
        auth: DirectAuth<'_>,
        host: DirectHost,
    ) -> io::Result<Self> {
        let scope = host.namespace(namespace)?;
        scope.validate(name)?;
        let key_file = match auth {
            DirectAuth::User => None,
            DirectAuth::KeyFile(path) => Some(absolute(path)?),
        };
        Ok(Self {
            scope: Arc::new(scope),
            host,
            name: name.into(),
            key_file,
        })
    }

    fn key(&self) -> io::Result<Option<Secret>> {
        self.key_file
            .as_deref()
            .map(|path| credential::load_host(path, self.scope.prefix().as_bytes()))
            .transpose()
    }

    /// Visit each verified host in this namespace with its v1 metadata. A host
    /// that has exited or rejects the selected credentials is not disclosed.
    /// A missing or unreadable key file fails the entire operation.
    pub fn list(
        namespace: &str,
        auth: DirectAuth<'_>,
        host: DirectHost,
        mut visit: impl FnMut(Value) -> io::Result<()>,
    ) -> io::Result<()> {
        let scope = host.namespace(namespace)?;
        let key = match auth {
            DirectAuth::User => None,
            DirectAuth::KeyFile(path) => {
                Some(credential::load_host(path, scope.prefix().as_bytes())?)
            }
        };
        for entry in fs::read_dir(r"\\.\pipe\")? {
            let file = entry?.file_name();
            if let Some(name) = file
                .to_str()
                .and_then(|s| s.strip_prefix(scope.prefix()))
                .and_then(|s| s.strip_suffix(".ctl"))
                && let Ok(info) =
                    Session::new(&scope, name, key.as_ref()).info(None, Instant::now() + TIMEOUT)
            {
                visit(info)?;
            }
        }
        Ok(())
    }

    /// Read the verified v1 host metadata without claiming the interactive seat.
    pub fn info(&self) -> io::Result<Value> {
        Session::new(&self.scope, &self.name, self.key()?.as_ref())
            .info(None, Instant::now() + TIMEOUT)
    }

    /// Stream a UTF-8 screen snapshot in `text` or `json` format without attaching.
    pub fn snapshot(&self, format: &str, out: impl Write) -> io::Result<()> {
        Session::new(&self.scope, &self.name, self.key()?.as_ref()).write_snapshot(format, out)
    }

    /// Stream retained scrollback as `text` or styled `json` lines without
    /// attaching. An optional positive byte limit selects the newest whole
    /// rows by storage cost, not encoded output bytes.
    pub fn history(&self, format: &str, limit: Option<usize>, out: impl Write) -> io::Result<()> {
        Session::new(&self.scope, &self.name, self.key()?.as_ref())
            .write_history(format, limit, out)
    }

    /// Resize the terminal even when no client is attached.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        grid(cols, rows)?;
        Session::new(&self.scope, &self.name, self.key()?.as_ref()).resize(cols, rows, None)
    }

    /// Release the interactive seat without terminating the session.
    pub fn detach(&self) -> io::Result<()> {
        Session::new(&self.scope, &self.name, self.key()?.as_ref()).detach()
    }

    /// Request termination. Caller-owned key files are never deleted.
    pub fn terminate(&self) -> io::Result<()> {
        Session::new(&self.scope, &self.name, self.key()?.as_ref()).terminate(None, None)
    }

    /// Claim the interactive seat with raw VT in both directions. Pass
    /// `(columns, rows)` to resize on attach, or `None` to retain the grid.
    pub fn attach(&self, size: Option<(u16, u16)>) -> io::Result<Terminal> {
        if let Some((cols, rows)) = size {
            grid(cols, rows)?;
        }
        WindowsTerminal::attach(&self.scope, &self.name, self.key()?, raw_params(size), None)
            .map(Terminal)
    }

    /// Claim an existing host's interactive seat, negotiating scrollback and
    /// activity independently. A legacy host returns an unframed stream.
    pub fn attach_view(&self, cols: u16, rows: u16) -> io::Result<View> {
        grid(cols, rows)?;
        let terminal = WindowsTerminal::attach(
            &self.scope,
            &self.name,
            self.key()?,
            view_params(cols, rows),
            None,
        )?;
        Ok(View::new(terminal.into_view()))
    }

    /// Start a persistent host in the current directory without attaching and
    /// return its verified v1 metadata. `command` begins with the executable;
    /// `history` is a byte budget (zero disables history). A key file must be
    /// new and is retained for later connections only on successful startup.
    pub fn start(
        &self,
        command: &[OsString],
        history: usize,
        cols: u16,
        rows: u16,
    ) -> io::Result<Value> {
        let (info, _) = self.launch(command, history, cols, rows, |session, pid, deadline| {
            session.info(Some(pid), deadline)
        })?;
        Ok(info)
    }

    /// Like [`Self::start`], but acquire the interactive seat on the newly
    /// launched process. An existing namesake is never attached or terminated.
    pub fn start_view(
        &self,
        command: &[OsString],
        history: usize,
        cols: u16,
        rows: u16,
    ) -> io::Result<View> {
        let (attachment, key) =
            self.launch(command, history, cols, rows, |session, pid, deadline| {
                session.attach(view_params(cols, rows), Some(pid), deadline)
            })?;
        let terminal = WindowsTerminal::new(&self.scope, &self.name, key, attachment);
        Ok(View::new(terminal.into_view()))
    }

    fn launch<T>(
        &self,
        command: &[OsString],
        history: usize,
        cols: u16,
        rows: u16,
        connect: impl Fn(&Session<'_>, u32, Instant) -> io::Result<T>,
    ) -> io::Result<(T, Option<Secret>)> {
        grid(cols, rows)?;
        let limits = HistoryLimits {
            bytes: history,
            ..Default::default()
        };
        limits.validate()?;
        // Reserve the key file exclusively before launching. The host receives
        // only an inherited reader; rollback never removes a file by name.
        let (key, pending) = if let Some(path) = &self.key_file {
            let key = credential::generate_key()?;
            let file = credential::save(path, &key, self.scope.prefix().as_bytes())?;
            (Some(key), Some(file))
        } else {
            (None, None)
        };
        let session = Session::new(&self.scope, &self.name, key.as_ref());
        let launch = launch::Launch {
            host: self.host,
            cwd: None,
            size: Some((cols, rows)),
            pending,
        };
        let result = launch.start(&session, command, limits, |pid, deadline| {
            connect(&session, pid, deadline)
        })?;
        Ok((result, key))
    }
}
