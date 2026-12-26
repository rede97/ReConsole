//! Local Windows named pipes and kernel-verified peer identities.
//!
//! A service connection is not proof of local ownership. Check the flag
//! returned by [`Listener::accept`] before accepting an unsigned operation.
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, FILETIME, HANDLE, INVALID_HANDLE_VALUE,
    LocalFree, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidA, ConvertStringSecurityDescriptorToSecurityDescriptorA, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    EqualSid, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, TOKEN_ELEVATION,
    TOKEN_GROUPS, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
    TokenElevation, TokenIntegrityLevel, TokenLogonSid, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileA, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
    FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeA, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, WaitNamedPipeA,
};
use windows_sys::Win32::System::SystemServices::SECURITY_MANDATORY_MEDIUM_RID;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetProcessTimes, INFINITE, OpenProcess, OpenProcessToken,
    PROCESS_NAME_NATIVE, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

const TIMEOUT_MS: u32 = 5000;
const MEDIUM: u32 = SECURITY_MANDATORY_MEDIUM_RID as u32;
// FILE_GENERIC_WRITE includes FILE_APPEND_DATA, aliased to FILE_CREATE_PIPE_INSTANCE.
const CLIENT_ACCESS: u32 = FILE_GENERIC_READ | FILE_WRITE_DATA;

/// Convert a Win32 `BOOL` result, capturing the last error on failure.
pub fn check(success: i32) -> io::Result<()> {
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn require(condition: bool, reason: &'static str) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, reason))
    }
}

fn token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut handle = null_mut();
    unsafe {
        check(OpenProcessToken(process, TOKEN_QUERY, &mut handle))?;
        Ok(OwnedHandle::from_raw_handle(handle))
    }
}

// TokenLogonSid has one TOKEN_GROUPS entry; the other SID queries use smaller
// headers. The returned SID points into this aligned buffer until the next query.
#[derive(Default)]
#[repr(C)]
struct SidBuffer {
    groups: TOKEN_GROUPS,
    storage: [u32; SECURITY_MAX_SID_SIZE as usize / 4],
}

impl SidBuffer {
    fn query(&mut self, token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<PSID> {
        let buffer = std::ptr::from_mut(self);
        let mut len = 0;
        unsafe {
            check(GetTokenInformation(
                token.as_raw_handle(),
                class,
                buffer.cast(),
                size_of::<Self>() as u32,
                &mut len,
            ))?;
            if class == TokenUser {
                Ok((*buffer.cast::<TOKEN_USER>()).User.Sid)
            } else if class == TokenIntegrityLevel {
                Ok((*buffer.cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid)
            } else if class == TokenLogonSid && self.groups.GroupCount == 1 {
                Ok(self.groups.Groups[0].Sid)
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        }
    }
}

fn sid_text(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<String> {
    let mut buffer = SidBuffer::default();
    let sid = buffer.query(token, class)?;
    let mut text = null_mut();
    unsafe {
        check(ConvertSidToStringSidA(sid, &mut text))?;
        let sid = CStr::from_ptr(text.cast()).to_string_lossy().into_owned();
        LocalFree(text.cast());
        Ok(sid)
    }
}

fn integrity(token: &OwnedHandle) -> io::Result<u32> {
    let mut buffer = SidBuffer::default();
    let sid = buffer.query(token, TokenIntegrityLevel)?;
    unsafe {
        require(*GetSidSubAuthorityCount(sid) == 1, "invalid integrity SID")?;
        Ok(*GetSidSubAuthority(sid, 0))
    }
}

fn require_service_token(token: &OwnedHandle) -> io::Result<()> {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0;
    unsafe {
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        ))?;
    }
    require(
        elevation.TokenIsElevated == 0 && integrity(token)? == MEDIUM,
        "reconsole service requires a non-elevated, medium-integrity Windows token",
    )?;
    let mut sid = SidBuffer::default();
    let user = sid.query(token, TokenUser)?;
    use windows_sys::Win32::Security::{
        IsWellKnownSid, WinLocalServiceSid, WinLocalSystemSid, WinNetworkServiceSid,
    };
    require(
        ![WinLocalSystemSid, WinLocalServiceSid, WinNetworkServiceSid]
            .into_iter()
            .any(|kind| unsafe { IsWellKnownSid(user, kind) } != 0),
        "Windows system identities cannot run the user service",
    )
}

/// SID and profile directory for the current, non-elevated service owner.
pub fn service_user() -> io::Result<(String, std::path::PathBuf)> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::UI::Shell::GetUserProfileDirectoryW;

    let token = token(unsafe { GetCurrentProcess() })?;
    require_service_token(&token)?;
    // Resolve the account's profile from the token, not client-provided paths.
    let mut path = [0u16; 32768];
    let mut len = path.len() as u32;
    check(unsafe { GetUserProfileDirectoryW(token.as_raw_handle(), path.as_mut_ptr(), &mut len) })?;
    let profile = std::ffi::OsString::from_wide(&path[..len as usize - 1]);
    Ok((sid_text(&token, TokenUser)?, profile.into()))
}

fn image(process: HANDLE, buffer: &mut [u16]) -> io::Result<&[u16]> {
    let mut len = buffer.len() as u32;
    check(unsafe {
        QueryFullProcessImageNameW(process, PROCESS_NAME_NATIVE, buffer.as_mut_ptr(), &mut len)
    })?;
    Ok(&buffer[..len as usize])
}

enum Peer {
    Host,
    HostClient,
    Service,
    Client { allow_ssh: bool },
}

struct Endpoint {
    name: CString,
    identity: Identity,
}

/// The calling process's access token and executable image path.
pub struct Identity {
    token: OwnedHandle,
    image: Vec<u16>,
    embedded_host: bool,
    installed_host: Option<(PathBuf, Vec<u16>)>,
}

/// A verified server process. Keep it alive across pipe handoffs to prevent
/// the system from recycling its PID while a client still relies on it.
pub struct HostProcess {
    pid: u32,
    process: OwnedHandle,
}

impl HostProcess {
    /// The server PID supplied by the Windows named pipe, not by a message.
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// Creation time of the verified host in milliseconds since the Unix epoch.
    pub fn started_at_ms(&self) -> io::Result<u64> {
        let mut created = FILETIME::default();
        // SAFETY: this is the still-open, queryable pipe peer, not a PID lookup.
        check(unsafe {
            GetProcessTimes(
                self.process.as_raw_handle(),
                &mut created,
                &mut FILETIME::default(),
                &mut FILETIME::default(),
                &mut FILETIME::default(),
            )
        })?;
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        // FILETIME counts 100 ns intervals from 1601-01-01 UTC.
        (ticks / 10_000)
            .checked_sub(11_644_473_600_000)
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }
}

impl Endpoint {
    fn current(service: &str) -> io::Result<Self> {
        if !reconsole_tty::valid_name(service) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid service name",
            ));
        }
        let identity = Identity::current()?;
        let user = identity.user()?;
        // SSH logons must be able to find the same endpoint. The DACL and
        // peer policy, not a logon-dependent name, control cross-logon access.
        let name = CString::new(format!(r"\\.\pipe\reconsole-service.v1.{user}.{service}"))?;
        Ok(Self { name, identity })
    }
}

impl Identity {
    /// Capture the process identity used to authenticate pipe peers.
    pub fn current() -> io::Result<Self> {
        let process = unsafe { GetCurrentProcess() };
        Ok(Self {
            token: token(process)?,
            image: image(process, &mut [0; 32768])?.to_vec(),
            embedded_host: false,
            installed_host: None,
        })
    }

    /// Stable Windows account SID in string form.
    pub fn user(&self) -> io::Result<String> {
        sid_text(&self.token, TokenUser)
    }

    /// Logon SID, which may change across SSH connections for the same account.
    pub fn logon(&self) -> io::Result<String> {
        sid_text(&self.token, TokenLogonSid)
    }

    /// Allow a combined `openconsole-cpui.exe` client to also use its **own**
    /// native image as a host. Other clients cannot opt in.
    pub fn with_embedded_host(mut self) -> io::Result<Self> {
        let name = self.image.rsplit(|&ch| ch == b'\\' as u16).next();
        require(
            name.is_some_and(|name| {
                name.iter()
                    .copied()
                    .eq("openconsole-cpui.exe".encode_utf16())
            }),
            "embedded host requires openconsole-cpui.exe",
        )?;
        self.embedded_host = true;
        Ok(self)
    }

    /// Select one trusted local installation instead of the adjacent image.
    /// The caller must choose this directory, never a session or a pipe peer.
    /// Query the same native path representation used for the peer check.
    pub fn with_host_directory(mut self, directory: &Path) -> io::Result<Self> {
        use windows_sys::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, VOLUME_NAME_NT};
        if !directory.is_absolute() || self.embedded_host {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let exe = std::path::absolute(directory.join("OpenConsole.exe"))?;
        let file = crate::credential::open_local_image(&exe)?;
        let mut path = vec![0u16; 32768];
        // SAFETY: file stays open; the supplied length is in UTF-16 units.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                path.as_mut_ptr(),
                path.len() as u32,
                VOLUME_NAME_NT,
            )
        } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n >= path.len() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        path.truncate(n);
        self.installed_host = Some((exe, path));
        Ok(self)
    }

    /// The only host to launch when an installation has been explicitly selected.
    pub fn installed_host(&self) -> Option<&Path> {
        self.installed_host.as_ref().map(|(exe, _)| exe.as_path())
    }

    /// Verify the server's token, host image and optional expected PID.
    /// Only an adjacent `OpenConsole.exe` is accepted by default. The caller
    /// must still authenticate each key-protected channel with the session key.
    pub fn open_host(
        &self,
        path: &CStr,
        expected: Option<u32>,
        deadline: Instant,
    ) -> io::Result<(Stream, u32)> {
        let (stream, host) = self.open_host_process(path, expected, deadline)?;
        Ok((stream, host.id()))
    }

    /// Like [`Self::open_host`], retaining a process handle for multi-channel
    /// clients. Bind each later connection to the returned [`HostProcess::id`].
    pub fn open_host_process(
        &self,
        path: &CStr,
        expected: Option<u32>,
        deadline: Instant,
    ) -> io::Result<(Stream, HostProcess)> {
        let stream = open(path, deadline)?;
        let pid = stream.server_pid()?;
        if expected.is_some_and(|p| p != pid) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "session belongs to another host",
            ));
        }
        let (process, _) = self.verify(pid, Peer::Host)?;
        Ok((stream, HostProcess { pid, process }))
    }

    pub(super) fn host_pipe(&self, name: &CStr, capacity: u32) -> io::Result<Stream> {
        Security::new(&self.token, false)?.create(name, capacity)
    }

    pub(super) fn host_client(
        &self,
        stream: &Stream,
        expected_pid: Option<u32>,
    ) -> io::Result<(u32, OwnedHandle)> {
        let pid = stream.client_pid()?;
        require(
            expected_pid.is_none_or(|expected| expected == pid),
            "unexpected terminal client",
        )?;
        let (process, _) = self.verify(pid, Peer::HostClient)?;
        Ok((pid, process))
    }

    // Hold the process open across the handoff so the PID cannot be recycled
    // between checking these credentials and binding the second pipe to it.
    fn verify(&self, pid: u32, peer: Peer) -> io::Result<(OwnedHandle, bool)> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        let theirs = token(process.as_raw_handle())?;
        let same_sid = |class| -> io::Result<bool> {
            let mut ours = SidBuffer::default();
            let mut other = SidBuffer::default();
            Ok(unsafe {
                EqualSid(
                    ours.query(&self.token, class)?,
                    other.query(&theirs, class)?,
                )
            } != 0)
        };
        require(same_sid(TokenUser)?, "different Windows user")?;
        let local = same_sid(TokenLogonSid)?
            && match peer {
                Peer::Host | Peer::HostClient => same_sid(TokenIntegrityLevel)?,
                _ => integrity(&theirs)? == MEDIUM,
            };
        match peer {
            Peer::Host | Peer::HostClient => {
                require(local, "different host logon or integrity level")?;
                // A desktop client need not be the host or service executable.
                if matches!(peer, Peer::HostClient) {
                    return Ok((process, local));
                }
                let mut buffer = [0; 32768];
                let actual = image(process.as_raw_handle(), &mut buffer)?;
                if let Some((_, trusted)) = &self.installed_host {
                    require(
                        actual == trusted.as_slice(),
                        "pipe server is not the selected OpenConsole.exe",
                    )?;
                    return Ok((process, local));
                }
                if self.embedded_host && actual == self.image {
                    return Ok((process, local));
                }
                let end = self
                    .image
                    .iter()
                    .rposition(|&ch| ch == b'\\' as u16)
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?
                    + 1;
                let expected = b"OpenConsole.exe";
                let adjacent = actual.strip_prefix(&self.image[..end]).is_some_and(|name| {
                    name.len() == expected.len()
                        && name.iter().zip(expected).all(|(&unit, ch)| {
                            u8::try_from(unit).is_ok_and(|b| b.eq_ignore_ascii_case(ch))
                        })
                });
                require(adjacent, "pipe server is not the adjacent OpenConsole.exe")?;
                return Ok((process, local));
            }
            Peer::Service => require_service_token(&theirs)?,
            Peer::Client { allow_ssh: false } => {
                require(local, "different Windows logon or integrity level")?
            }
            Peer::Client { allow_ssh: true } => require(
                integrity(&theirs)? >= MEDIUM,
                "reconsole client must have at least medium integrity",
            )?,
        }
        require(
            image(process.as_raw_handle(), &mut [0; 32768])? == self.image,
            "pipe peer must run the same reconsole executable path",
        )?;
        Ok((process, local))
    }
}

pub(super) struct Security(PSECURITY_DESCRIPTOR);

// The self-relative descriptor owns no external pointers and is freed via
// LocalFree, which has no thread affinity.
unsafe impl Send for Security {}

impl Drop for Security {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

impl Security {
    fn new(token: &OwnedHandle, allow_ssh: bool) -> io::Result<Self> {
        let sid = sid_text(token, if allow_ssh { TokenUser } else { TokenLogonSid })?;
        // OWNER RIGHTS limits the implicit owner grant to READ_CONTROL, not
        // WRITE_DAC. Neither ACE grants permission to create a pipe instance.
        Self::from_sddl(format!("D:P(A;;RC;;;OW)(A;;0x{CLIENT_ACCESS:x};;;{sid})"))
    }

    pub(super) fn owner_only() -> io::Result<Self> {
        let user = sid_text(&token(unsafe { GetCurrentProcess() })?, TokenUser)?;
        Self::from_sddl(format!("O:{user}D:P(A;;FA;;;{user})"))
    }

    fn from_sddl(value: String) -> io::Result<Self> {
        let sddl = CString::new(value)?;
        let mut sd = null_mut();
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorA(
                sddl.as_ptr().cast(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        })?;
        Ok(Self(sd))
    }

    pub(super) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }

    fn create(&self, name: &CStr, capacity: u32) -> io::Result<Stream> {
        let attributes = self.attributes();
        let handle = unsafe {
            CreateNamedPipeA(
                name.as_ptr().cast(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                capacity,
                capacity,
                0,
                &attributes,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this is the fresh, exclusively owned overlapped server end.
        Ok(unsafe { Stream::from_overlapped_pipe(File::from_raw_handle(handle)) })
    }
}

// Synchronous interface over overlapped I/O: a blocked reader must not hold
// the Windows file object's lock and prevent concurrent terminal output.
/// A local duplex pipe with independent reads and writes using overlapped I/O.
pub struct Stream {
    file: File,
    read_ms: u32,
}

impl AsRawHandle for Stream {
    fn as_raw_handle(&self) -> RawHandle {
        self.file.as_raw_handle()
    }
}

impl Stream {
    /// Adopt a local named pipe for overlapped I/O without verifying its peer.
    /// Terminal clients should normally use [`Identity::open_host_process`].
    ///
    /// # Safety
    /// `file` must exclusively own a local pipe opened with `FILE_FLAG_OVERLAPPED`.
    /// It must have no pending operations and must not be associated with an I/O
    /// completion port: this stream uses stack-resident operation descriptors.
    pub unsafe fn from_overlapped_pipe(file: File) -> Self {
        Self {
            file,
            read_ms: INFINITE,
        }
    }

    /// Duplicate the handle for concurrent input and output.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            read_ms: self.read_ms,
        })
    }

    /// Set the timeout in milliseconds for subsequent `Read` calls on this handle.
    pub fn set_read_timeout(&mut self, ms: u32) {
        self.read_ms = ms;
    }

    /// Abort the server side, discarding queued output. For normal EOF, close
    /// the last handle instead so the peer can drain the queue.
    pub fn disconnect(&self) {
        unsafe {
            DisconnectNamedPipe(self.as_raw_handle());
        }
    }

    pub(super) fn abort(&self) {
        // Disconnect alone does not wake an outstanding ConnectNamedPipe.
        unsafe { CancelIoEx(self.as_raw_handle(), null()) };
        self.disconnect();
    }

    /// Borrow this pipe for a complete exchange sharing one absolute deadline.
    pub fn deadline(&self, end: Instant) -> Deadline<'_> {
        Deadline { stream: self, end }
    }

    fn client_pid(&self) -> io::Result<u32> {
        let mut pid = 0;
        check(unsafe { GetNamedPipeClientProcessId(self.as_raw_handle(), &mut pid) })?;
        Ok(pid)
    }

    /// Kernel-reported PID of the connected server. This alone does not verify
    /// the server's access token, executable image or session capability.
    pub fn server_pid(&self) -> io::Result<u32> {
        let mut pid = 0;
        check(unsafe { GetNamedPipeServerProcessId(self.as_raw_handle(), &mut pid) })?;
        Ok(pid)
    }

    fn listen(&self, timeout_ms: u32) -> io::Result<()> {
        self.listen_unless(timeout_ms, || false)
    }

    pub(super) fn listen_unless(
        &self,
        timeout_ms: u32,
        cancelled: impl FnOnce() -> bool,
    ) -> io::Result<()> {
        let result = self.operation(timeout_ms, cancelled, |handle, ov| unsafe {
            ConnectNamedPipe(handle, ov)
        });
        match result {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) => Ok(()),
            other => other.map(drop),
        }
    }

    /// Read once with a per-call timeout in milliseconds. A closed pipe
    /// returns zero bytes, just like [`Read::read`].
    pub fn read_for(&self, buf: &mut [u8], ms: u32) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self.operation(
            ms,
            || false,
            |handle, ov| unsafe {
                ReadFile(
                    handle,
                    buf.as_mut_ptr(),
                    buf.len().min(u32::MAX as usize) as u32,
                    null_mut(),
                    ov,
                )
            },
        ) {
            Err(e)
                if matches!(
                    e.raw_os_error().map(|v| v as u32),
                    Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA)
                ) =>
            {
                Ok(0)
            }
            result => result,
        }
    }

    /// Send all bytes before an absolute deadline shared by partial writes.
    pub fn send(&self, buf: &[u8], deadline: Instant) -> io::Result<()> {
        self.send_with(buf, || remaining(deadline))
    }

    pub(super) fn send_with(
        &self,
        mut buf: &[u8],
        timeout: impl Fn() -> io::Result<u32>,
    ) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.operation(
                timeout()?,
                || false,
                |handle, ov| unsafe {
                    WriteFile(
                        handle,
                        buf.as_ptr(),
                        buf.len().min(u32::MAX as usize) as u32,
                        null_mut(),
                        ov,
                    )
                },
            )?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            buf = &buf[n..];
        }
        Ok(())
    }

    // Each concurrent operation needs its own event. On timeout, drain this
    // operation (not the other direction) before releasing its stack and buffer.
    fn operation(
        &self,
        timeout_ms: u32,
        cancelled: impl FnOnce() -> bool,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
    ) -> io::Result<usize> {
        let handle = self.as_raw_handle();
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let mut operation = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        let ov = &raw mut operation;
        if start(handle, ov) == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(err);
            }
            // A disconnect just before submission could not cancel this I/O.
            // Recheck after submission and drain even if the callback unwinds.
            struct Pending(HANDLE, *mut OVERLAPPED);
            impl Drop for Pending {
                fn drop(&mut self) {
                    let _ = unsafe { cancel_and_drain(self.0, self.1) };
                }
            }
            let pending = Pending(handle, ov);
            if cancelled() {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            std::mem::forget(pending);
        }
        let mut bytes = 0;
        unsafe {
            if GetOverlappedResultEx(handle, ov, &mut bytes, timeout_ms, 0) == 0 {
                let err = io::Error::last_os_error();
                if !matches!(
                    err.raw_os_error().map(|v| v as u32),
                    Some(WAIT_TIMEOUT | ERROR_IO_INCOMPLETE)
                ) {
                    return Err(err);
                }
                return cancel_and_drain(handle, ov).map_err(|err| {
                    if err.raw_os_error()
                        == Some(windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED as i32)
                    {
                        io::ErrorKind::TimedOut.into()
                    } else {
                        err
                    }
                });
            }
        }
        Ok(bytes as usize)
    }
}

// The handle, event, OVERLAPPED and buffer must remain live until this returns.
// Completion can race cancellation; preserve the byte count if it wins.
unsafe fn cancel_and_drain(handle: HANDLE, ov: *mut OVERLAPPED) -> io::Result<usize> {
    let mut bytes = 0;
    unsafe {
        CancelIoEx(handle, ov);
        check(GetOverlappedResult(handle, ov, &mut bytes, 1))?;
    }
    Ok(bytes as usize)
}

/// A borrowed stream with a single time budget for all reads and writes.
/// Obtain one from [`Stream::deadline`]; partial I/O never resets the clock.
pub struct Deadline<'a> {
    stream: &'a Stream,
    end: Instant,
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read_for(buf, remaining(self.end)?)
    }
}

impl Write for Deadline<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.send(buf, self.end)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // send waits for completion; no userspace buffer to flush.
        Ok(())
    }
}

/// Remaining whole milliseconds for a short IPC deadline, or `TimedOut`.
pub fn remaining(deadline: Instant) -> io::Result<u32> {
    let ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    if ms == 0 {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(ms as u32)
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_for(buf, self.read_ms)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.send(
            buf,
            Instant::now() + Duration::from_millis(TIMEOUT_MS as u64),
        )?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn data_name(id: [u8; 16]) -> io::Result<CString> {
    Ok(CString::new(format!(
        r"\\.\pipe\reconsole-service.v1.data.{:032x}",
        u128::from_le_bytes(id)
    ))?)
}

// A second CreateNamedPipe on the same name would need FILE_CREATE_PIPE_INSTANCE
// in the DACL for our own identity, which is also a client's identity. Keep a
// single permanent rendezvous instance and hand out single-use data pipes.
/// Single-instance rendezvous that hands each client a separate data pipe.
pub struct Listener {
    endpoint: Endpoint,
    security: Security,
    rendezvous: Stream,
    allow_ssh: bool,
}

impl Listener {
    /// Bind a service for a non-elevated user. `allow_ssh` admits other logons
    /// of that account for device authentication, never remote pipe clients.
    pub fn new(service: &str, allow_ssh: bool) -> io::Result<Self> {
        let endpoint = Endpoint::current(service)?;
        require_service_token(&endpoint.identity.token)?;
        let security = Security::new(&endpoint.identity.token, allow_ssh)?;
        let rendezvous = security.create(&endpoint.name, 4096)?;
        Ok(Self {
            endpoint,
            security,
            rendezvous,
            allow_ssh,
        })
    }

    /// The second value is true only for a verified local owner logon.
    pub fn accept(&mut self, wait_ms: Option<u32>) -> io::Result<(Stream, bool)> {
        let result = self.handoff(wait_ms.unwrap_or(INFINITE));
        self.rendezvous.disconnect();
        result
    }

    fn handoff(&mut self, wait_ms: u32) -> io::Result<(Stream, bool)> {
        self.rendezvous.listen(wait_ms)?;
        let pid = self.rendezvous.client_pid()?;
        let (_peer, local) = self.endpoint.identity.verify(
            pid,
            Peer::Client {
                allow_ssh: self.allow_ssh,
            },
        )?;
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|e| io::Error::other(e.to_string()))?;
        let stream = self.security.create(&data_name(id)?, 65536)?;
        self.rendezvous.write_all(&id)?;
        stream.listen(TIMEOUT_MS)?;
        require(stream.client_pid()? == pid, "unexpected data pipe client")?;
        Ok((stream, local))
    }
}

fn open(name: &CStr, deadline: Instant) -> io::Result<Stream> {
    loop {
        remaining(deadline)?;
        let handle = unsafe {
            CreateFileA(
                name.as_ptr().cast(),
                CLIENT_ACCESS,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            // SAFETY: CreateFileA returned a new overlapped pipe end.
            return Ok(unsafe { Stream::from_overlapped_pipe(File::from_raw_handle(handle)) });
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            return Err(err);
        }
        check(unsafe { WaitNamedPipeA(name.as_ptr().cast(), remaining(deadline)?) })?;
    }
}

/// Connect to a manager running the same executable as the current user.
pub fn connect(service: &str) -> io::Result<Stream> {
    let endpoint = Endpoint::current(service)?;
    let deadline = Instant::now() + Duration::from_millis(TIMEOUT_MS as u64);
    let rendezvous = open(&endpoint.name, deadline)?;
    let pid = rendezvous.server_pid()?;
    let _peer = endpoint.identity.verify(pid, Peer::Service)?;
    let mut id = [0; 16];
    rendezvous.deadline(deadline).read_exact(&mut id)?;
    let stream = open(&data_name(id)?, deadline)?;
    require(stream.server_pid()? == pid, "unexpected data pipe server")?;
    Ok(stream)
}
