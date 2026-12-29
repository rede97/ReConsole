//! Unix client for the v1 terminal protocol. A separate host process owns
//! the PTY and application independently of the SDK.
use reconsole_tty::unix::{
    Channel, HISTORY_LIMITS_ENV, Namespace, PROOF_TIMEOUT, TIMEOUT, Timed, peer,
};
use reconsole_tty::{
    Capabilities, HistoryLimits, HistoryPage, HostInfo, SessionBackend, Snapshot, Terminal,
    authenticate_client, read_page, read_reply, valid_grid, write_request,
};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use zeroize::Zeroizing;

/// Unix session client used by [`crate::Runtime::open`]. Ship `reconsole-pty`
/// beside the application executable. Keep the UID and `XDG_RUNTIME_DIR`
/// stable across restarts; when unset, rendezvous and records live under
/// `/tmp/reconsole-UID` on Linux or `/private/tmp/reconsole-UID` on macOS.
pub struct UnixBackend {
    scope: Arc<Namespace>,
    #[cfg(target_os = "linux")]
    systemd: Option<SystemdScope>,
    #[cfg(target_os = "linux")]
    host_subcommand: Option<&'static str>,
}

#[cfg(target_os = "linux")]
struct SystemdScope {
    disable_expansion: bool,
}

#[cfg(target_os = "linux")]
const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";

#[cfg(target_os = "linux")]
impl SystemdScope {
    fn command(&self, host: impl AsRef<std::ffi::OsStr>) -> Command {
        // --scope moves this process before exec, preserving its PID,
        // cwd and bootstrap fd. A transient service would change all three.
        let mut cmd = Command::new(SYSTEMD_RUN);
        cmd.args([
            "--user",
            "--quiet",
            "--scope",
            "--collect",
            "--description=ReConsole PTY",
        ]);
        if self.disable_expansion {
            cmd.arg("--expand-environment=no");
        }
        cmd.arg("--").arg(host).env_remove("RECONSOLE_SYSTEMD");
        cmd
    }
}

struct Session {
    scope: Arc<Namespace>,
    name: String,
    inode: u64,
    pid: u32,
    key: Zeroizing<[u8; 32]>,
}

fn locked_by_host(file: &File) -> io::Result<bool> {
    // Multiple readers must be able to observe an exited host concurrently.
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

// Called in the single-threaded child after fork. Do not close Command's
// exec-error pipe early: mark it and all non-stdio FDs close-on-exec.
fn isolate_descriptors() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } == 0
    {
        return Ok(());
    }
    // macOS, kernels without CLOSE_RANGE_CLOEXEC, or a blocked syscall.
    for fd in close_fds::iter_open_fds(3) {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn grid(cols: u16, rows: u16) -> io::Result<Value> {
    if !valid_grid(cols, rows) {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(json!({"cols":cols,"rows":rows}))
}

/// Resolve the current account's home independently of an SSH-supplied HOME.
pub fn account_home() -> io::Result<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    let uid = unsafe { libc::geteuid() };
    let mut buf = vec![0u8; 4096];
    loop {
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        // SAFETY: pwd and result point to writable storage and the strings
        // returned by getpwuid_r remain valid until buf is dropped or resized.
        let err = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if err == libc::ERANGE && buf.len() < 1024 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err));
        }
        if result.is_null() || unsafe { (*result).pw_dir.is_null() } {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "cannot resolve user home directory",
            ));
        }
        let dir = unsafe { CStr::from_ptr((*result).pw_dir) };
        let path = Path::new(OsStr::from_bytes(dir.to_bytes()));
        if !path.is_absolute() {
            return Err(ErrorKind::InvalidData.into());
        }
        return Ok(path.to_owned());
    }
}

/// Create a private account directory, rejecting links and foreign owners.
pub fn private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let m = path.symlink_metadata()?;
    if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "expected a private user-owned directory (0700): {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// Persistent state outside the runtime directory containing the PTY sockets.
pub fn account_directory(service: &str) -> io::Result<PathBuf> {
    if !reconsole_tty::valid_name(service) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut path = account_home()?.join(".reconsole");
    private_dir(&path)?;
    path.push("services");
    private_dir(&path)?;
    path.push(format!("service-{}", service.to_ascii_lowercase()));
    private_dir(&path)?;
    Ok(path)
}

impl UnixBackend {
    pub(crate) fn recent_dir(&self) -> io::Result<PathBuf> {
        account_directory(self.scope.name())
    }

    /// Open a private namespace without creating a host or listening socket.
    pub fn new(service: &str) -> io::Result<Self> {
        Ok(Self {
            scope: Arc::new(Namespace::new(service)?),
            #[cfg(target_os = "linux")]
            systemd: None,
            #[cfg(target_os = "linux")]
            host_subcommand: None,
        })
    }

    /// Start a separate copy of this executable instead of an adjacent
    /// `reconsole-pty`. The application must dispatch this first argument to
    /// a compatible host, preserving stdin and all remaining arguments.
    #[cfg(target_os = "linux")]
    pub fn with_host_subcommand(mut self, subcommand: &'static str) -> Self {
        self.host_subcommand = Some(subcommand);
        self
    }

    /// Launch each PTY in its own systemd user scope, outside the embedding
    /// service's cgroup. Requires a running systemd user manager. Never falls
    /// back to a host that would be killed with the service.
    #[cfg(target_os = "linux")]
    pub fn with_systemd_scopes(mut self) -> io::Result<Self> {
        // New systemd releases expand $VAR even for scope commands. Older
        // releases pass argv through literally and lack this option.
        let help = Command::new(SYSTEMD_RUN).arg("--help").output()?;
        if !help.status.success() {
            return Err(io::Error::other("cannot query systemd-run options"));
        }
        self.systemd = Some(SystemdScope {
            disable_expansion: String::from_utf8_lossy(&help.stdout)
                .contains("--expand-environment="),
        });
        Ok(self)
    }

    fn host_command(&self) -> io::Result<Command> {
        #[cfg(target_os = "linux")]
        if let Some(subcommand) = self.host_subcommand {
            // Pin the running image even if the installation is replaced.
            // Inside systemd-run, /proc/self/exe would be systemd-run itself.
            let mut cmd = match &self.systemd {
                Some(scope) => scope.command(format!("/proc/{}/exe", process::id())),
                None => Command::new("/proc/self/exe"),
            };
            cmd.arg(subcommand);
            return Ok(cmd);
        }
        let host = std::env::current_exe()?.with_file_name("reconsole-pty");
        #[cfg(target_os = "linux")]
        if let Some(scope) = &self.systemd {
            return Ok(scope.command(host));
        }
        Ok(Command::new(host))
    }

    fn credential(&self, name: &str) -> io::Result<(File, u64)> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.scope.key_path(name)?)?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.nlink() != 1
            || meta.mode() & 0o777 != 0o600
            || meta.len() != 4 + 32
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "unsafe session credential",
            ));
        }
        Ok((file, meta.ino()))
    }

    fn live(&self, name: &str) -> io::Result<Option<Session>> {
        let (mut file, inode) = self.credential(name)?;
        if !locked_by_host(&file)? {
            return Ok(None);
        }
        let mut pid = [0; 4];
        let mut key = Zeroizing::new([0; 32]);
        file.read_exact(&mut pid)?;
        file.read_exact(key.as_mut())?;
        if file.read(&mut [0])? != 0 {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(Some(Session {
            scope: Arc::clone(&self.scope),
            name: name.into(),
            inode,
            pid: u32::from_le_bytes(pid),
            key,
        }))
    }

    fn session(&self, name: &str) -> io::Result<Session> {
        self.live(name)?
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "session exited"))
    }

    fn session_expected(&self, name: &str, expected: Option<u32>) -> io::Result<Session> {
        let session = self.session(name)?;
        // connect() verifies this credential's PID independently on every channel.
        if expected.is_some_and(|pid| pid != session.pid) {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "session belongs to another host",
            ));
        }
        Ok(session)
    }

    pub(crate) fn terminate_expected(
        &self,
        name: &str,
        expected: Option<u32>,
        attached: Option<bool>,
    ) -> io::Result<()> {
        let (method, params) = super::termination(attached);
        self.session_expected(name, expected)?
            .request(method, params)
            .map(drop)
    }

    pub(crate) fn snapshot_expected(
        &self,
        name: &str,
        expected: Option<u32>,
    ) -> io::Result<Snapshot> {
        let value = self
            .session_expected(name, expected)?
            .request("session.snapshot", json!({"format":"json"}))?;
        Ok(serde_json::from_value(value)?)
    }

    pub(crate) fn attach_expected(
        &self,
        name: &str,
        expected: Option<u32>,
        size: Option<(u16, u16)>,
    ) -> io::Result<UnixTerminal> {
        let session = self.session_expected(name, expected)?;
        let params = match size {
            Some((cols, rows)) => grid(cols, rows)?,
            None => json!({}),
        };
        session.attach(params).map(|(stream, _)| stream)
    }

    pub(crate) fn attach_view_expected(
        &self,
        name: &str,
        expected: Option<u32>,
        cols: u16,
        rows: u16,
    ) -> io::Result<(UnixTerminal, Capabilities)> {
        let mut params = grid(cols, rows)?;
        params["scrollback"] = 1.into();
        params["activity"] = 1.into();
        self.session_expected(name, expected)?.attach(params)
    }

    // Keep the exclusive lock until the old inode has been unlinked or
    // retired. A killed host may have left this generation's sockets behind.
    fn retired(&self, name: &str) -> io::Result<File> {
        let (file, inode) = self.credential(name)?;
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    ErrorKind::WouldBlock,
                    "session is still running",
                ));
            }
            Err(TryLockError::Error(e)) => return Err(e),
            Ok(()) => {}
        }
        if file.metadata()?.nlink() != 1 {
            return Err(ErrorKind::NotFound.into());
        }
        for channel in [Channel::Control, Channel::Vt, Channel::History] {
            if let Err(e) = fs::remove_file(self.scope.socket(inode, channel))
                && e.kind() != ErrorKind::NotFound
            {
                return Err(e);
            }
        }
        Ok(file)
    }

    pub(crate) fn restart(
        &self,
        name: &str,
        cwd: &Path,
        args: &[&str],
        limits: HistoryLimits,
    ) -> io::Result<()> {
        let path = self.scope.key_path(name)?;
        let previous = path.with_extension("rckey.previous");
        let _retired = self.retired(name)?;
        // The Unix host exclusively creates and locks a fresh inode. Keep
        // the old one for rollback until the startup handshake completes.
        fs::rename(&path, &previous)?;
        let result = self.start_with_limits(name, cwd, args, limits);
        if result.is_err() && !self.has_credential(name)? {
            fs::rename(previous, path)?;
        } else {
            fs::remove_file(previous)?;
        }
        result
    }
}

// Linux exports starttime in USER_HZ since boot (proc_pid_stat(5), field 22).
// Read it while the credential-verified control connection is still live. An
// unavailable procfs is not an error for the session, nor is it a start time of 0.
#[cfg(target_os = "linux")]
fn started_at_ms(pid: u32) -> Option<u64> {
    static CLOCK: std::sync::LazyLock<Option<(u64, u64)>> = std::sync::LazyLock::new(|| {
        // SAFETY: sysconf with _SC_CLK_TCK has no pointer arguments.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz <= 0 {
            return None;
        }
        let stat = fs::read_to_string("/proc/stat").ok()?;
        let boot = stat
            .lines()
            .find_map(|line| line.strip_prefix("btime "))?
            .parse()
            .ok()?;
        Some((boot, hz as u64))
    });
    let (boot, hz) = (*CLOCK)?;
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    linux_start(&stat, boot, hz)
}

#[cfg(target_os = "linux")]
fn linux_start(stat: &[u8], boot: u64, hz: u64) -> Option<u64> {
    // comm can include whitespace, invalid UTF-8, and parentheses.
    let tail = &stat[stat.iter().rposition(|&c| c == b')')? + 1..];
    let ticks = std::str::from_utf8(tail)
        .ok()?
        .split_ascii_whitespace()
        .nth(19)?
        .parse::<u64>()
        .ok()?;
    boot.checked_mul(1000)?
        .checked_add(ticks.checked_mul(1000)?.checked_div(hz)?)
}

impl Session {
    fn connect(&self, channel: Channel) -> io::Result<UnixStream> {
        let path = self.scope.socket(self.inode, channel);
        let stream = UnixStream::connect(&path)?;
        peer(&stream, Some(self.pid))?;
        authenticate_client(
            &mut Timed::new(&stream, PROOF_TIMEOUT),
            path.as_os_str().as_encoded_bytes(),
            self.pid,
            process::id(),
            &self.key,
        )?;
        Ok(stream)
    }

    fn request(&self, method: &str, params: Value) -> io::Result<Value> {
        let stream = self.connect(Channel::Control)?;
        let mut io = Timed::new(&stream, TIMEOUT);
        write_request(&mut io, method, &params)?;
        #[cfg(target_os = "linux")]
        let start = (method == "session.info")
            .then(|| started_at_ms(self.pid))
            .flatten();
        let value = read_reply(
            &mut io,
            method,
            self.pid,
            self.scope.name(),
            self.scope.owner(),
            &self.name,
        )?;
        for extension in ["scrollback", "activity"] {
            if value.get(extension).is_some() && params.get(extension).is_none() {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "unsolicited terminal framing",
                ));
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(start) = start {
            let mut value = value;
            value["started_at_ms"] = start.into();
            return Ok(value);
        }
        Ok(value)
    }

    fn attach(self, params: Value) -> io::Result<(UnixTerminal, Capabilities)> {
        let caps = Capabilities::negotiate(&self.request("session.attach", params)?)?;
        let vt = self.connect(Channel::Vt)?;
        let terminal = UnixTerminal {
            session: self,
            vt,
            caps: caps.clone(),
        };
        Ok((terminal, caps))
    }
}

impl UnixBackend {
    pub(crate) fn start_with_limits(
        &self,
        name: &str,
        cwd: &Path,
        args: &[&str],
        limits: HistoryLimits,
    ) -> io::Result<()> {
        limits.validate()?;
        if args.first().is_none_or(|arg| arg.is_empty()) || !cwd.is_absolute() {
            return Err(ErrorKind::InvalidInput.into());
        }
        if self.has_credential(name)? {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let key_path = self.scope.key_path(name)?;
        let (startup, child_io) = UnixStream::pair()?;
        let mut command = self.host_command()?;
        command
            .env(HISTORY_LIMITS_ENV, serde_json::to_string(&limits)?)
            .args([self.scope.name(), name])
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::from(OwnedFd::from(child_io)))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe syscalls between fork and exec. Detach
        // from the caller's terminal and don't inherit any SDK user's open FDs.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                isolate_descriptors()
            });
        }
        let mut child = command.spawn()?;
        drop(command);
        let pid = child.id();
        // The host commits only on successful mutual proof over the inherited
        // bootstrap socket. EOF (including SDK death) rolls the launch back.
        let ready = (|| -> io::Result<_> {
            let mut io = Timed::new(&startup, TIMEOUT);
            read_reply(
                &mut io,
                "session.info",
                pid,
                self.scope.name(),
                self.scope.owner(),
                name,
            )?;
            let session = self.session(name)?;
            if session.pid != pid {
                return Err(ErrorKind::PermissionDenied.into());
            }
            // Keep the Child recoverable until the reaper thread exists. A
            // long-lived embedding process must not accumulate zombie hosts.
            let (send, recv) = std::sync::mpsc::sync_channel::<process::Child>(0);
            thread::Builder::new().spawn(move || {
                if let Ok(mut child) = recv.recv() {
                    let _ = child.wait();
                }
            })?;
            io.begin_proof();
            authenticate_client(
                &mut io,
                key_path.as_os_str().as_encoded_bytes(),
                pid,
                process::id(),
                &session.key,
            )?;
            Ok(send)
        })();
        match ready {
            Ok(send) => {
                let _ = send.send(child);
                Ok(())
            }
            Err(e) => {
                let _ = startup.shutdown(Shutdown::Both);
                if e.kind() == ErrorKind::TimedOut {
                    let _ = child.kill();
                }
                let _ = child.wait();
                Err(e)
            }
        }
    }
}

#[cfg(all(target_os = "linux", test))]
#[test]
fn proc_starttime_uses_field_22_not_a_parenthesis_in_the_process_name() {
    let row = b"12 (sh) 42 (\xff) R 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 2345 19";
    assert_eq!(linux_start(row, 1700000000, 100), Some(1700000023450));
    assert_eq!(linux_start(b"13 (exited) Z 1", 1700000000, 100), None);
    assert_eq!(linux_start(row, u64::MAX, 100), None);
}
impl SessionBackend for UnixBackend {
    type Stream = UnixTerminal;

    fn directory(&self) -> &Path {
        self.scope.directory()
    }

    fn has_credential(&self, name: &str) -> io::Result<bool> {
        match fs::symlink_metadata(self.scope.key_path(name)?) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn start(&self, name: &str, cwd: &Path, args: &[&str], history: usize) -> io::Result<()> {
        self.start_with_limits(
            name,
            cwd,
            args,
            HistoryLimits {
                bytes: history,
                ..HistoryLimits::default()
            },
        )
    }

    fn info(&self, name: &str) -> io::Result<Option<HostInfo>> {
        let Some(session) = self.live(name)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_value(
            session.request("session.info", json!({}))?,
        )?))
    }

    fn forget(&self, name: &str) -> io::Result<()> {
        let _retired = self.retired(name)?;
        fs::remove_file(self.scope.key_path(name)?)
    }

    fn snapshot(&self, name: &str) -> io::Result<Snapshot> {
        self.snapshot_expected(name, None)
    }
    fn terminate(&self, name: &str) -> io::Result<()> {
        self.terminate_expected(name, None, None)
    }
    fn detach(&self, name: &str) -> io::Result<()> {
        self.session(name)?
            .request("session.detach", json!({}))
            .map(drop)
    }
    fn resize(&self, name: &str, cols: u16, rows: u16) -> io::Result<()> {
        self.session(name)?
            .request("session.resize", grid(cols, rows)?)
            .map(drop)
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

/// The single interactive seat. Dropping it closes only the VT connection.
pub struct UnixTerminal {
    session: Session,
    vt: UnixStream,
    caps: Capabilities,
}

impl UnixTerminal {
    pub(crate) fn target(&self) -> (&str, u32) {
        (&self.session.name, self.session.pid)
    }
}

impl Terminal for UnixTerminal {
    fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        Timed::new(&self.vt, Duration::from_millis(timeout_ms.max(1).into())).read(buf)
    }
    fn input(&self, bytes: &[u8]) -> io::Result<()> {
        Timed::new(&self.vt, Duration::from_secs(3)).write_all(bytes)
    }
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.session
            .request("session.resize", grid(cols, rows)?)
            .map(drop)
    }

    fn history_page(&self, generation: u64, before: u64, rows: usize) -> io::Result<HistoryPage> {
        let session_id = self.caps.session_id().ok_or(ErrorKind::Unsupported)?;
        self.session.request(
            "session.history",
            json!({
                "format":"lines", "session_id":session_id,
                "generation":generation, "before":before, "rows":rows
            }),
        )?;
        let stream = self.session.connect(Channel::History)?;
        read_page(
            &mut Timed::new(&stream, TIMEOUT),
            session_id,
            generation,
            before,
            rows,
        )
    }
}
