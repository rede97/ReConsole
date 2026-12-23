//! Local v1 terminal namespaces and host-side named pipes.
//!
//! The SDK and host must use the same canonical channel path for both the
//! kernel connection and the key proof. These pipes are separate from service
//! IPC: only the host's own user, logon and integrity level may connect.

use crate::credential::Secret;
use crate::ipc::{Identity, Stream, check};
use reconsole_tty::{authenticate_server, valid_name};
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::windows::io::FromRawHandle;
use std::ptr::null_mut;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::Threading::INFINITE;

/// Total budget for the v1 proof on a connected channel.
pub const AUTH_TIMEOUT: Duration = Duration::from_millis(1500);

const PIPE_ROOT: &str = r"\\.\pipe\";

/// A named group of local sessions scoped to a Windows account and logon.
pub struct Namespace {
    identity: Identity,
    owner: String,
    name: String,
    prefix: String,
}

impl Namespace {
    /// Resolve a namespace for the calling process.
    pub fn current(name: &str) -> io::Result<Self> {
        Self::with_identity(name, Identity::current()?)
    }

    /// Bind a namespace to a captured identity, retaining its host image policy.
    pub fn with_identity(name: &str, identity: Identity) -> io::Result<Self> {
        if !valid_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid namespace",
            ));
        }
        let owner = identity.user()?;
        let logon = identity.logon()?;
        let name = name.to_ascii_lowercase();
        let prefix = format!("reconsole.v1.{owner}.{logon}.{name}.");
        Ok(Self {
            identity,
            owner,
            name,
            prefix,
        })
    }

    /// The process identity used for pipe peer verification.
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The account SID reported in control replies.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// The canonical lowercase namespace name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Prefix of local pipe names, also used as the session credential context.
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Check a session name and the Windows pipe length limit, including the
    /// local pipe introducer and longest channel suffix (`.hist` or `.snap`).
    pub fn validate(&self, name: &str) -> io::Result<()> {
        if !valid_name(name)
            || PIPE_ROOT.len() + self.prefix.len() + name.len() + ".hist".len() > 256
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid session name",
            ));
        }
        Ok(())
    }

    /// Canonical local path for a session's `ctl`, `vt`, `hist` or `snap` pipe.
    /// The proof transcript uses these bytes **without** the trailing NUL.
    pub fn pipe_name(&self, name: &str, channel: &str) -> io::Result<CString> {
        self.validate(name)?;
        if !matches!(channel, "ctl" | "vt" | "hist" | "snap") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut path = format!("{PIPE_ROOT}{}{name}.{channel}", self.prefix);
        // Fold the session name without changing the SID spelling.
        path[PIPE_ROOT.len() + self.prefix.len()..].make_ascii_lowercase();
        Ok(CString::new(path)?)
    }

    /// Bind a validated session name to the host's optional capability.
    pub fn session<'a>(
        &'a self,
        name: &'a str,
        key: Option<&'a Secret>,
    ) -> io::Result<Session<'a>> {
        self.validate(name)?;
        Ok(Session {
            scope: self,
            name,
            key,
        })
    }
}

/// A borrowed session identity and authentication policy for all its channels.
#[derive(Clone, Copy)]
pub struct Session<'a> {
    /// Windows account, logon and namespace of the host.
    pub scope: &'a Namespace,
    /// The session name as supplied at startup.
    pub name: &'a str,
    key: Option<&'a Secret>,
}

impl Session<'_> {
    /// Wire name of the required authentication mode (`user` or `key`).
    pub fn auth_mode(&self) -> &'static str {
        if self.key.is_some() { "key" } else { "user" }
    }
}

/// A single-instance local pipe for one terminal channel. Reuse a control
/// listener only after disconnecting the previous peer.
pub struct Listener {
    stream: Stream,
    name: CString,
    keyed: bool,
}

impl Listener {
    /// Reserve a channel exclusively, restricting its DACL to the host logon.
    pub fn new(session: Session<'_>, channel: &str) -> io::Result<Self> {
        let name = session.scope.pipe_name(session.name, channel)?;
        let capacity = if channel == "ctl" { 4096 } else { 65536 };
        let stream = session.scope.identity.host_pipe(&name, capacity)?;
        Ok(Self {
            stream,
            name,
            keyed: session.key.is_some(),
        })
    }

    /// Await a client and return its kernel-reported PID after verification.
    /// Use the control client's PID for a reserved data channel. `timeout_ms`
    /// bounds the connection wait; a key proof then has its own [`AUTH_TIMEOUT`].
    pub fn connect(
        &self,
        session: Session<'_>,
        expected_pid: Option<u32>,
        timeout_ms: u32,
    ) -> io::Result<u32> {
        self.connect_unless(session, expected_pid, timeout_ms, || false)
    }

    /// Like [`Self::connect`], checking for cancellation after submitting a
    /// pending connection. To cancel, set the flag consulted by `cancelled`
    /// **before** calling [`Self::disconnect`] from the other thread.
    pub fn connect_unless(
        &self,
        session: Session<'_>,
        expected_pid: Option<u32>,
        timeout_ms: u32,
        cancelled: impl FnOnce() -> bool,
    ) -> io::Result<u32> {
        let result = (|| {
            self.stream.listen_unless(timeout_ms, cancelled)?;
            let (pid, _peer) = session
                .scope
                .identity
                .host_client(&self.stream, expected_pid)?;
            if self.keyed != session.key.is_some() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if let Some(key) = session.key {
                authenticate_server(
                    &mut self.stream.deadline(Instant::now() + AUTH_TIMEOUT),
                    self.name.as_bytes(),
                    std::process::id(),
                    pid,
                    key,
                )?;
            }
            Ok(pid)
        })();
        if result.is_err() {
            self.disconnect();
        }
        result
    }

    /// Read once within the supplied timeout. A closed channel returns zero.
    pub fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        self.stream.read_for(buf, timeout_ms)
    }

    /// Write the whole buffer within one timeout, independently of pending reads.
    pub fn write_all(&self, buf: &[u8], timeout_ms: u32) -> io::Result<()> {
        let start = (timeout_ms != INFINITE).then(Instant::now);
        self.stream.send_with(buf, || {
            Ok(start.map_or(INFINITE, |t| {
                timeout_ms.saturating_sub(t.elapsed().as_millis() as u32)
            }))
        })
    }

    /// Cancel outstanding operations and discard unread data from this client.
    pub fn disconnect(&self) {
        self.stream.abort();
    }
}

/// Consume a one-shot key pipe inherited from the launcher. Call before
/// starting any console client so the handle cannot be passed on to it.
///
/// # Safety
/// The caller must exclusively own this inherited synchronous pipe handle and
/// must not use it after the call. No other reads may be pending.
pub unsafe fn receive(handle: usize) -> io::Result<Secret> {
    // Reject null, pseudo handles and tagged aliases before taking ownership.
    if handle == 0 || handle > u32::MAX as usize || handle & 3 != 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let handle = handle as HANDLE;
    let mut flags = 0;
    unsafe { check(GetHandleInformation(handle, &mut flags))? };
    // A protected handle cannot safely be closed by File.
    if flags != HANDLE_FLAG_INHERIT || unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut reader = unsafe { File::from_raw_handle(handle) };
    let mut available = 0;
    unsafe {
        check(SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0))?;
        check(PeekNamedPipe(
            handle,
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        ))?;
    }
    let mut key = Secret::default();
    if available as usize != key.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    reader.read_exact(&mut key[..])?;
    Ok(key)
}
