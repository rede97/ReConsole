use crate::credential::{self, Secret};
use crate::host::{Namespace, TIMEOUT};
use crate::{WindowsTerminal, launch, view_params};
use reconsole_tty::{Capabilities, MAX_HISTORY_BYTES, valid_grid};
use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf, absolute};
use std::sync::Arc;
use std::time::Instant;
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};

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

/// A Windows host endpoint without a registry entry. Dropping this descriptor
/// or an attached terminal does not stop a persistent host.
pub struct DirectSession {
    scope: Arc<Namespace>,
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
        let scope = Namespace::current(namespace, host)?;
        scope.validate(name)?;
        let key_file = match auth {
            DirectAuth::User => None,
            DirectAuth::KeyFile(path) => Some(absolute(path)?),
        };
        Ok(Self {
            scope: Arc::new(scope),
            name: name.into(),
            key_file,
        })
    }

    fn key(&self) -> io::Result<Option<Secret>> {
        self.key_file
            .as_deref()
            .map(|path| credential::load_host(path, self.scope.prefix.as_bytes()))
            .transpose()
    }

    /// Claim an existing host's interactive seat, negotiating scrollback and
    /// activity independently. A legacy host returns an unframed stream.
    pub fn attach_view(&self, cols: u16, rows: u16) -> io::Result<(WindowsTerminal, Capabilities)> {
        WindowsTerminal::attach(
            &self.scope,
            &self.name,
            self.key()?,
            view_params(cols, rows),
            None,
            Instant::now() + TIMEOUT,
        )
        .map_err(|error| {
            // An OS-only request sent to a keyed endpoint is closed before
            // JSON-RPC. It is indistinguishable from a host exiting mid-attach.
            if matches!(
                error.kind(),
                ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe
            ) {
                io::Error::new(
                    error.kind(),
                    "host closed during attach; check the session authentication mode and key file",
                )
            } else {
                error
            }
        })
    }

    /// Start and attach to a new persistent host in the current directory.
    /// `command` begins with the application; `history` is a byte budget from
    /// zero (disabled) through 64 MiB. No existing session is taken over.
    pub fn start_view(
        &self,
        command: &[OsString],
        history: usize,
        cols: u16,
        rows: u16,
    ) -> io::Result<(WindowsTerminal, Capabilities)> {
        if !valid_grid(cols, rows) || history > MAX_HISTORY_BYTES {
            return Err(ErrorKind::InvalidInput.into());
        }
        launch::start_direct(
            &self.scope,
            &self.name,
            command,
            history,
            (cols, rows),
            self.key_file.as_deref(),
            |pid, deadline| {
                // The host exclusively creates --key-file and marks it for
                // deletion until ConDrv starts. Only that short creation window
                // can make a pending file look locked or delete-pending.
                let key = self
                    .key()
                    .map_err(|err| match err.raw_os_error().map(|e| e as u32) {
                        Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED) => {
                            io::Error::from(ErrorKind::WouldBlock)
                        }
                        _ => err,
                    })?;
                WindowsTerminal::attach(
                    &self.scope,
                    &self.name,
                    key,
                    view_params(cols, rows),
                    Some(pid),
                    deadline,
                )
            },
        )
    }
}
