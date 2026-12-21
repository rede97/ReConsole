use std::ffi::{CString, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::time::Instant;

use windows_sys::Win32::Foundation::{
    ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, EqualSid, GetTokenInformation,
    InitializeAcl, InitializeSecurityDescriptor, PSID, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
    SECURITY_MAX_SID_SIZE, SetSecurityDescriptorDacl, TOKEN_GROUPS, TOKEN_INFORMATION_CLASS,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel, TokenLogonSid, TokenUser,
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
use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken, PROCESS_NAME_NATIVE,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

// GENERIC_WRITE would also grant FILE_CREATE_PIPE_INSTANCE.
const CLIENT_ACCESS: u32 = FILE_GENERIC_READ | FILE_WRITE_DATA;

pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn path(name: &str, channel: &str) -> String {
    format!(r"\\.\pipe\reconsole.{name}.{channel}")
}

fn pipe_name(name: &str, channel: &str) -> io::Result<CString> {
    if !valid_name(name) || !matches!(channel, "ctl" | "vt") {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // The complete path is ASCII, including all caller-supplied components.
    Ok(CString::new(path(name, channel))?)
}

fn check(success: i32) -> io::Result<()> {
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut handle = null_mut();
    unsafe {
        check(OpenProcessToken(process, TOKEN_QUERY, &mut handle))?;
        Ok(OwnedHandle::from_raw_handle(handle))
    }
}

// TokenLogonSid returns one TOKEN_GROUPS entry; the other two queries have
// smaller headers. The returned SID points into this aligned backing store.
#[repr(C)]
#[derive(Default)]
struct SidBuffer {
    groups: TOKEN_GROUPS,
    storage: [u32; SECURITY_MAX_SID_SIZE as usize / 4],
}

impl SidBuffer {
    fn query(&mut self, token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<PSID> {
        let buffer = std::ptr::from_mut(self);
        let mut size = 0;
        unsafe {
            check(GetTokenInformation(
                token.as_raw_handle(),
                class,
                buffer.cast(),
                size_of::<Self>() as u32,
                &mut size,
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

fn verify_peer(pid: u32) -> io::Result<OwnedHandle> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let peer = unsafe { OwnedHandle::from_raw_handle(handle) };
    let ours = token(unsafe { GetCurrentProcess() })?;
    let theirs = token(peer.as_raw_handle())?;
    let mut a = SidBuffer::default();
    let mut b = SidBuffer::default();
    for class in [TokenUser, TokenLogonSid, TokenIntegrityLevel] {
        if unsafe { EqualSid(a.query(&ours, class)?, b.query(&theirs, class)?) } == 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(peer)
}

fn image(process: HANDLE) -> io::Result<PathBuf> {
    let mut path = [0u16; 32768];
    let mut len = path.len() as u32;
    unsafe {
        check(QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_NATIVE,
            path.as_mut_ptr(),
            &mut len,
        ))?;
    }
    Ok(OsString::from_wide(&path[..len as usize]).into())
}

pub fn server_pid(file: &File) -> io::Result<u32> {
    let mut pid = 0;
    check(unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut pid) })?;
    Ok(pid)
}

pub fn open_overlapped(name: &str, channel: &str) -> io::Result<File> {
    let name = pipe_name(name, channel)?;
    let open = || unsafe {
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
    let mut handle = open();
    if handle == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if channel != "ctl" || err.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            return Err(err);
        }
        check(unsafe { WaitNamedPipeA(name.as_ptr().cast(), 250) })?;
        handle = open();
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
    }
    let file = unsafe { File::from_raw_handle(handle) };
    let server = verify_peer(server_pid(&file)?)?;
    let expected = image(unsafe { GetCurrentProcess() })?.with_file_name("OpenConsole.exe");
    let actual = image(server.as_raw_handle())?;
    if !actual
        .as_os_str()
        .eq_ignore_ascii_case(expected.as_os_str())
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "pipe server is not the adjacent OpenConsole.exe",
        ));
    }
    Ok(file)
}

// Each operation has its own event so concurrent reads and writes cannot
// satisfy one another's waits. Never release the stack or buffer while pending.
fn overlapped(
    file: &File,
    timeout_ms: u32,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
) -> io::Result<usize> {
    let handle = file.as_raw_handle();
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
            CancelIoEx(handle, ov);
            // Completion may have won the race with cancellation.
            if GetOverlappedResult(handle, ov, &mut bytes, 1) == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
    }
    Ok(bytes as usize)
}

pub fn read(file: &File, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
    let len = buf.len().min(u32::MAX as usize) as u32;
    overlapped(file, timeout_ms, |handle, ov| unsafe {
        ReadFile(handle, buf.as_mut_ptr(), len, null_mut(), ov)
    })
}

pub fn write_all(file: &File, mut buf: &[u8], timeout_ms: u32) -> io::Result<()> {
    let start = (timeout_ms != INFINITE).then(Instant::now);
    let mut remaining = timeout_ms;
    while !buf.is_empty() {
        let len = buf.len().min(u32::MAX as usize) as u32;
        let n = overlapped(file, remaining, |handle, ov| unsafe {
            WriteFile(handle, buf.as_ptr(), len, null_mut(), ov)
        })?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        if !buf.is_empty()
            && let Some(start) = start
        {
            remaining = timeout_ms.saturating_sub(start.elapsed().as_millis() as u32);
        }
    }
    Ok(())
}

pub struct Listener(File);

impl Listener {
    pub fn new(name: &str, channel: &str) -> io::Result<Self> {
        let name = pipe_name(name, channel)?;
        let ours = token(unsafe { GetCurrentProcess() })?;
        let mut sid = SidBuffer::default();
        let logon = sid.query(&ours, TokenLogonSid)?;
        const ACL_SIZE: usize =
            size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize;
        let mut storage = [0u32; ACL_SIZE / 4];
        let acl = storage.as_mut_ptr().cast();
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let sd = (&raw mut descriptor).cast();
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let capacity = if channel == "ctl" { 4096 } else { 65536 };
        // ACL, absolute security descriptor and SID stay live through creation.
        unsafe {
            check(InitializeAcl(acl, ACL_SIZE as u32, ACL_REVISION))?;
            check(AddAccessAllowedAce(acl, ACL_REVISION, CLIENT_ACCESS, logon))?;
            check(InitializeSecurityDescriptor(
                sd,
                SECURITY_DESCRIPTOR_REVISION,
            ))?;
            check(SetSecurityDescriptorDacl(sd, 1, acl, 0))?;
            let handle = CreateNamedPipeA(
                name.as_ptr().cast(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                capacity,
                capacity,
                0,
                &attributes,
            );
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(File::from_raw_handle(handle)))
        }
    }

    pub fn connect(&self, timeout_ms: u32) -> io::Result<u32> {
        let connection = overlapped(&self.0, timeout_ms, |handle, ov| unsafe {
            ConnectNamedPipe(handle, ov)
        });
        let peer = (|| {
            if let Err(err) = connection
                && err.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32)
            {
                return Err(err);
            }
            let mut pid = 0;
            check(unsafe { GetNamedPipeClientProcessId(self.0.as_raw_handle(), &mut pid) })?;
            verify_peer(pid)?;
            Ok(pid)
        })();
        if peer.is_err() {
            self.disconnect();
        }
        peer
    }

    pub fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        read(&self.0, buf, timeout_ms)
    }

    pub fn write_all(&self, buf: &[u8], timeout_ms: u32) -> io::Result<()> {
        write_all(&self.0, buf, timeout_ms)
    }

    pub fn disconnect(&self) {
        unsafe {
            CancelIoEx(self.0.as_raw_handle(), null());
            DisconnectNamedPipe(self.0.as_raw_handle());
        }
    }
}
