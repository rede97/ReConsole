//! Persistent native terminal sessions, without a management service.
//!
//! Ship the per-session host next to your executable: `OpenConsole.exe` on
//! Windows or `reconsole-pty` on Linux and macOS. Use the same user and namespace on
//! subsequent launches. Dropping SDK handles never terminates the program.
//!
//! ```no_run
//! use reconsole::Runtime;
//! use std::io::{self, Write};
//!
//! fn main() -> io::Result<()> {
//!     let runtime = Runtime::open("my-editor")?;
//!     let builder = runtime.session("build").cwd(std::env::current_dir()?);
//!     #[cfg(windows)]
//!     let session = builder.history(256 * 1024).get_or_start("cmd.exe", &["/d"])?;
//!     #[cfg(unix)]
//!     let session = builder.get_or_start("/bin/sh", &[])?;
//!     let mut terminal = session.attach_sized(100, 30)?;
//!     terminal.write_all(b"echo hello\r")?;
//!     let mut output = [0; 4096];
//!     let n = terminal.read(&mut output, 3000)?;
//!     // Feed output[..n] to your VT renderer. Drop the stream to disconnect.
//!     io::stdout().write_all(&output[..n])?;
//!     Ok(())
//! }
//! ```
//!
//! [`Session::open`] attaches to a live host or starts a fresh process from
//! an exited registration. [`Session::attach`] never launches a program.
//! After exit, [`Session::restart`] relaunches without attaching and
//! [`Session::forget`] deletes the registration.
//!
//! Use [`Session::attach_view`] for a renderer that also understands scrollback
//! and application activity. [`Session::attach`] always returns unframed VT.

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
compile_error!("reconsole requires Windows, Linux or macOS");

mod backend;
mod registry;
mod view;
#[cfg(windows)]
pub mod windows;

use backend::Backend;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use backend::unix;
pub use reconsole_tty::{
    Activity, ActivityKind, Boundary, Capabilities, HistoryLine, HistoryPage, HostInfo, Output,
    OutputDecoder, Snapshot, StyleRun, parse_history, valid_grid, valid_name,
};
use reconsole_tty::{SessionBackend, Terminal as NativeTerminal};
use registry::{Name, Registry};
pub use registry::{SessionInfo, Status};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
pub use view::View;

/// A per-user namespace. Clones and session handles share the same local backend.
#[derive(Clone)]
pub struct Runtime {
    registry: Arc<Registry>,
}

impl Runtime {
    /// Open or create a namespace. Namespace and session names are case-insensitive
    /// and consist of 1–64 ASCII letters, digits, hyphens or underscores.
    pub fn open(namespace: &str) -> io::Result<Self> {
        if !reconsole_tty::valid_name(namespace) {
            return Err(io::Error::new(ErrorKind::InvalidInput, "invalid namespace"));
        }
        Self::from_backend(Backend::new(namespace)?)
    }

    /// Open a namespace with an explicitly configured native backend.
    pub fn from_backend(backend: Backend) -> io::Result<Self> {
        Ok(Self {
            registry: Arc::new(Registry::new(backend)?),
        })
    }

    /// Directory containing this namespace's registrations and credentials.
    /// Do not copy, edit or delete these files while the namespace is in use.
    pub fn directory(&self) -> &Path {
        self.registry.backend.directory()
    }

    /// Configure a launch. No registration is made until `start` or `get_or_start`.
    pub fn session<'a>(&'a self, name: &'a str) -> SessionBuilder<'a> {
        SessionBuilder {
            runtime: self,
            name,
            cwd: None,
            history: 0,
        }
    }

    /// Look up a registration without starting or attaching. Exited sessions are
    /// still registered and may be inspected, restarted or forgotten.
    pub fn get(&self, name: &str) -> io::Result<Session> {
        let name = Name::new(name)?;
        self.registry.lookup(&name)?;
        Ok(Session {
            runtime: self.clone(),
            name,
        })
    }

    /// Check for registrations without reading credentials or contacting hosts.
    /// Exited and unavailable registrations still count.
    pub fn is_empty(&self) -> io::Result<bool> {
        self.registry.is_empty()
    }

    /// Query registrations in name order, including exited and unavailable hosts.
    pub fn sessions(&self) -> io::Result<Vec<SessionInfo>> {
        self.registry.list()
    }

    /// Sample only the selected names, before accessing any credentials. These
    /// compact v1 rows omit working directories, arguments and screen contents.
    pub fn statuses(
        &self,
        selected: impl Fn(&str) -> bool,
    ) -> io::Result<BTreeMap<String, serde_json::Value>> {
        self.registry.statuses(selected)
    }
}

/// Launch options for a new registration. Arguments are passed directly to the
/// program and stored with the working directory; do not put secrets in them.
#[must_use]
pub struct SessionBuilder<'a> {
    runtime: &'a Runtime,
    name: &'a str,
    cwd: Option<PathBuf>,
    history: usize,
}

impl SessionBuilder<'_> {
    /// Set an existing absolute directory. Defaults to the caller's current directory.
    pub fn cwd(mut self, path: impl AsRef<Path>) -> Self {
        self.cwd = Some(path.as_ref().to_owned());
        self
    }

    /// Set the host's scrollback budget in bytes (0 through 64 MiB; default 0).
    /// Hosts without history support reject a nonzero budget.
    pub fn history(mut self, bytes: usize) -> Self {
        self.history = bytes;
        self
    }

    /// Start a new host. Returns [`ErrorKind::AlreadyExists`] if the name is taken.
    pub fn start(self, program: &str, args: &[&str]) -> io::Result<Session> {
        self.launch(program, args, false)
    }

    /// Reuse a live session, applying the launch options only if unregistered.
    /// Concurrent launches in this namespace are coordinated across processes.
    /// An exited session returns [`ErrorKind::AlreadyExists`]; an unavailable
    /// registration returns its error. Neither is replaced or forgotten.
    pub fn get_or_start(self, program: &str, args: &[&str]) -> io::Result<Session> {
        self.launch(program, args, true)
    }

    fn launch(self, program: &str, args: &[&str], reuse: bool) -> io::Result<Session> {
        let name = Name::new(self.name)?;
        self.runtime.registry.start(
            &name,
            self.cwd.as_deref(),
            program,
            args,
            self.history,
            reuse,
        )?;
        Ok(Session {
            runtime: self.runtime.clone(),
            name,
        })
    }
}

#[derive(Debug)]
struct SessionExited(String);

impl std::fmt::Display for SessionExited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session '{}' has exited", self.0)
    }
}

impl std::error::Error for SessionExited {}

/// True only when a registered session operation confirmed that its host
/// exited. A missing credential or a transport error is not proof of exit.
pub fn is_session_exited(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<SessionExited>())
}

/// A handle to a registered name, not a lock on a particular host process.
/// Do not reuse a handle after forgetting the registration.
pub struct Session {
    runtime: Runtime,
    name: Name,
}

impl Session {
    /// Normalized name of the registration.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    fn backend(&self) -> &Backend {
        &self.runtime.registry.backend
    }

    /// Refresh the metadata and authenticated host status without attaching.
    pub fn info(&self) -> io::Result<SessionInfo> {
        self.runtime.registry.info(&self.name)
    }

    /// Read the current screen without taking the interactive seat.
    /// Returns [`ErrorKind::Unsupported`] on hosts without screen readback.
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        self.backend().snapshot(self.name())
    }

    /// Start a fresh process from the saved program, arguments, working
    /// directory and history budget. Never stops or attaches to a live host.
    pub fn restart(&self) -> io::Result<()> {
        self.runtime.registry.restart(&self.name)
    }

    /// Attach to this registration, restarting only a confirmed exited host.
    /// An occupied seat is never taken over. No previous shell state is restored.
    pub fn open(&self) -> io::Result<Terminal> {
        self.runtime.registry.open(&self.name, || self.attach())
    }

    /// Like [`Self::open`], setting the initial terminal grid.
    pub fn open_sized(&self, cols: u16, rows: u16) -> io::Result<Terminal> {
        self.runtime
            .registry
            .open(&self.name, || self.attach_sized(cols, rows))
    }

    /// Like [`Self::open`], negotiating display extensions as in [`Self::attach_view`].
    pub fn open_view(&self, cols: u16, rows: u16) -> io::Result<View> {
        self.runtime
            .registry
            .open(&self.name, || self.attach_view(cols, rows))
    }

    // A missing endpoint can also mean a missing credential. Probe only on
    // connection failure, not on the normal attach path.
    fn connection_error(&self, error: io::Error) -> io::Error {
        if matches!(
            error.kind(),
            ErrorKind::NotFound | ErrorKind::NotConnected | ErrorKind::BrokenPipe
        ) && matches!(self.backend().info(self.name()), Ok(None))
        {
            io::Error::new(ErrorKind::NotConnected, SessionExited(self.name().into()))
        } else {
            error
        }
    }

    /// Acquire the interactive seat at the current size. Never restarts a host.
    pub fn attach(&self) -> io::Result<Terminal> {
        self.backend()
            .attach(self.name(), None)
            .map(Terminal)
            .map_err(|e| self.connection_error(e))
    }

    /// Acquire the interactive seat and set the initial grid in character cells.
    pub fn attach_sized(&self, cols: u16, rows: u16) -> io::Result<Terminal> {
        grid(cols, rows)?;
        self.backend()
            .attach(self.name(), Some((cols, rows)))
            .map(Terminal)
            .map_err(|e| self.connection_error(e))
    }

    /// Acquire the interactive seat and request typed display events.
    ///
    /// Only capabilities explicitly acknowledged by the host are used.
    /// An older host or Unix PTY can still supply raw terminal bytes
    /// through the same [`View::decoder`] interface.
    pub fn attach_view(&self, cols: u16, rows: u16) -> io::Result<View> {
        grid(cols, rows)?;
        self.backend()
            .attach_view(self.name(), cols, rows)
            .map(View::new)
            .map_err(|e| self.connection_error(e))
    }

    /// Set the grid (2–500 columns, 2–300 rows) even when detached.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        grid(cols, rows)?;
        self.backend().resize(self.name(), cols, rows)
    }

    /// Disconnect the current interactive client, which may be another process.
    pub fn detach(&self) -> io::Result<()> {
        self.backend()
            .detach(self.name())
            .map_err(|e| self.connection_error(e))
    }

    /// Request host termination. This does not forget the registration.
    pub fn terminate(&self) -> io::Result<()> {
        self.backend().terminate(self.name())
    }

    /// Remove a confirmed exited session and its credential. Fails for live or
    /// unavailable hosts. A subsequent launch can then reuse this name.
    pub fn forget(&self) -> io::Result<()> {
        self.runtime.registry.forget(&self.name)
    }
}

fn grid(cols: u16, rows: u16) -> io::Result<()> {
    if !reconsole_tty::valid_grid(cols, rows) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid terminal grid",
        ));
    }
    Ok(())
}

/// Attached duplex VT stream. One thread may read while another supplies input
/// or resizes. Dropping the stream disconnects it without killing the program.
pub struct Terminal(<Backend as SessionBackend>::Stream);

impl Terminal {
    /// Read raw VT output. A timeout yields [`ErrorKind::TimedOut`]; a zero-byte
    /// read into a nonempty buffer indicates end of stream.
    pub fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        self.0.read(buf, timeout_ms)
    }

    /// Send all bytes as terminal input without adding a newline.
    pub fn input(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.0.input(bytes)
    }

    /// Resize the attached host in character cells.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        grid(cols, rows)?;
        self.0.resize(cols, rows)
    }
}

impl Write for Terminal {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.input(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // `input` sends immediately; there is no SDK-side write buffer.
        Ok(())
    }
}
