use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use openconsole_protocol::pipe;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    WAIT_TIMEOUT,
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
    FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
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
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken, PROCESS_NAME_NATIVE,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

const TIMEOUT_MS: u32 = 5000;
const MEDIUM: u32 = SECURITY_MANDATORY_MEDIUM_RID as u32;
// FILE_GENERIC_WRITE includes FILE_APPEND_DATA, aliased to FILE_CREATE_PIPE_INSTANCE.
const CLIENT_ACCESS: u32 = FILE_GENERIC_READ | FILE_WRITE_DATA;

fn check(success: i32) -> io::Result<()> {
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
    )
}

fn image(process: HANDLE, buffer: &mut [u16]) -> io::Result<&[u16]> {
    let mut len = buffer.len() as u32;
    check(unsafe {
        QueryFullProcessImageNameW(process, PROCESS_NAME_NATIVE, buffer.as_mut_ptr(), &mut len)
    })?;
    Ok(&buffer[..len as usize])
}

enum Peer {
    Service,
    Client { allow_ssh: bool },
}

struct Endpoint {
    name: CString,
    token: OwnedHandle,
    image: Vec<u16>,
}

impl Endpoint {
    fn current(service: &str) -> io::Result<Self> {
        if !reconsole_protocol::valid_name(service) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid service name",
            ));
        }
        let process = unsafe { GetCurrentProcess() };
        let token = token(process)?;
        let user = sid_text(&token, TokenUser)?;
        // SSH logons must be able to find the same endpoint. The DACL and
        // peer policy, not a logon-dependent name, control cross-logon access.
        let name = CString::new(format!(r"\\.\pipe\reconsole-service.v1.{user}.{service}"))?;
        let image = image(process, &mut [0; 32768])?.to_vec();
        Ok(Self { name, token, image })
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
        let local = same_sid(TokenLogonSid)? && integrity(&theirs)? == MEDIUM;
        match peer {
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

struct Security(PSECURITY_DESCRIPTOR);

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
        let sddl = CString::new(format!("D:P(A;;RC;;;OW)(A;;0x{CLIENT_ACCESS:x};;;{sid})"))?;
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

    fn create(&self, name: &CStr, capacity: u32) -> io::Result<Stream> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        };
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
        Ok(Stream {
            file: unsafe { File::from_raw_handle(handle) },
            read_ms: INFINITE,
        })
    }
}

// Synchronous interface over overlapped I/O: a blocked reader must not hold
// the Windows file object's lock and prevent concurrent terminal output.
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
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            read_ms: self.read_ms,
        })
    }

    pub fn set_read_timeout(&mut self, ms: u32) {
        self.read_ms = ms;
    }

    // Server-side abort only. Normal EOF is closing the last handle, which
    // lets the peer drain queued output; DisconnectNamedPipe discards it.
    pub fn disconnect(&self) {
        unsafe {
            DisconnectNamedPipe(self.as_raw_handle());
        }
    }

    fn client_pid(&self) -> io::Result<u32> {
        let mut pid = 0;
        check(unsafe { GetNamedPipeClientProcessId(self.as_raw_handle(), &mut pid) })?;
        Ok(pid)
    }

    fn server_pid(&self) -> io::Result<u32> {
        let mut pid = 0;
        check(unsafe { GetNamedPipeServerProcessId(self.as_raw_handle(), &mut pid) })?;
        Ok(pid)
    }

    fn listen(&self, timeout_ms: u32) -> io::Result<()> {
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
        if unsafe { ConnectNamedPipe(handle, ov) } != 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error().map(|v| v as u32) {
            Some(ERROR_PIPE_CONNECTED) => return Ok(()),
            Some(ERROR_IO_PENDING) => (),
            _ => return Err(err),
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
                // Drain even if completion raced cancellation: Windows must
                // stop using the stack-resident OVERLAPPED before we return.
                CancelIoEx(handle, ov);
                if GetOverlappedResult(handle, ov, &mut bytes, 1) == 0 {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
        }
        Ok(())
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match pipe::read(&self.file, buf, self.read_ms) {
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
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        pipe::write_all(&self.file, buf, TIMEOUT_MS)?;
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
pub struct Listener {
    endpoint: Endpoint,
    security: Security,
    rendezvous: Stream,
    allow_ssh: bool,
}

impl Listener {
    pub fn new(service: &str, allow_ssh: bool) -> io::Result<Self> {
        let endpoint = Endpoint::current(service)?;
        require_service_token(&endpoint.token)?;
        let security = Security::new(&endpoint.token, allow_ssh)?;
        let rendezvous = security.create(&endpoint.name, 4096)?;
        Ok(Self {
            endpoint,
            security,
            rendezvous,
            allow_ssh,
        })
    }

    /// The second value is true only for a verified local owner logon.
    pub fn accept(&mut self) -> io::Result<(Stream, bool)> {
        let result = self.handoff();
        self.rendezvous.disconnect();
        result
    }

    fn handoff(&mut self) -> io::Result<(Stream, bool)> {
        self.rendezvous.listen(INFINITE)?;
        let pid = self.rendezvous.client_pid()?;
        let (_peer, local) = self.endpoint.verify(
            pid,
            Peer::Client {
                allow_ssh: self.allow_ssh,
            },
        )?;
        let mut id = [0u8; 16];
        id.copy_from_slice(&openconsole_protocol::generate_key()?[..16]);
        let stream = self.security.create(&data_name(id)?, 65536)?;
        self.rendezvous.write_all(&id)?;
        stream.listen(TIMEOUT_MS)?;
        require(stream.client_pid()? == pid, "unexpected data pipe client")?;
        Ok((stream, local))
    }
}

fn open(name: &CStr) -> io::Result<Stream> {
    let start = Instant::now();
    loop {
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
            return Ok(Stream {
                file: unsafe { File::from_raw_handle(handle) },
                read_ms: INFINITE,
            });
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            return Err(err);
        }
        let remaining = Duration::from_millis(TIMEOUT_MS as u64).saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        check(unsafe {
            WaitNamedPipeA(name.as_ptr().cast(), remaining.as_millis().max(1) as u32)
        })?;
    }
}

pub fn connect(service: &str) -> io::Result<Stream> {
    let endpoint = Endpoint::current(service)?;
    let mut rendezvous = open(&endpoint.name)?;
    let pid = rendezvous.server_pid()?;
    let _peer = endpoint.verify(pid, Peer::Service)?;
    rendezvous.set_read_timeout(TIMEOUT_MS);
    let mut id = [0; 16];
    rendezvous.read_exact(&mut id)?;
    let stream = open(&data_name(id)?)?;
    require(stream.server_pid()? == pid, "unexpected data pipe server")?;
    Ok(stream)
}
