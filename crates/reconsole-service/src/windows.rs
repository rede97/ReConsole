//! Windows manager process lifetime and named-pipe transport.
use crate::client;
pub(crate) use ipc::connect as connect_bridge;
pub(crate) use reconsole_platform_windows::{account, device, ipc};
use serde_json::{Value, json};
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS,
    OpenProcess, PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};

pub(crate) fn read_timeout(stream: &mut ipc::Stream, ms: u32) -> io::Result<()> {
    stream.set_read_timeout(ms);
    Ok(())
}

fn detached(service: &str, args: &str, flags: u32) -> io::Result<(OwnedHandle, u32)> {
    // Never retain an SSH channel or the launcher's redirected streams.
    let path = std::env::current_exe()?;
    let wide = |p: &std::path::Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    // A cold manager uses the installation directory, not the bridge's SSH cwd.
    let cwd = (flags & CREATE_BREAKAWAY_FROM_JOB != 0).then(|| wide(path.parent().unwrap()));
    let exe = wide(&path);
    let mut command: Vec<_> = format!("reconsole.exe --service {service} {args}\0")
        .encode_utf16()
        .collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    if unsafe {
        CreateProcessW(
            exe.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | flags,
            null(),
            cwd.as_ref().map_or(null(), |path| path.as_ptr()),
            &startup,
            &mut process,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let child = unsafe {
        drop(OwnedHandle::from_raw_handle(process.hThread));
        OwnedHandle::from_raw_handle(process.hProcess)
    };
    Ok((child, process.dwProcessId))
}

pub(crate) fn launch_on_demand(service: &str) -> io::Result<()> {
    // Refuse to start if OpenSSH policy forbids leaving its connection job.
    detached(service, "service on-demand", CREATE_BREAKAWAY_FROM_JOB).map(drop)
}

pub(crate) fn background(service: &str, allow_ssh: bool) -> io::Result<Value> {
    let args = if allow_ssh {
        "service run --allow-ssh"
    } else {
        "service run"
    };
    let (child, pid) = detached(service, args, 0)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } == 0 {
            return Err(io::Error::other(
                "service failed to start; use service run to see the error",
            ));
        }
        match client::call(service, None, None, None, None, json!({"op":"status"})) {
            Ok(info) if info["pid"] == pid => return Ok(info),
            Err(e) if e.kind() == io::ErrorKind::NotFound && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(30))
            }
            result => {
                unsafe {
                    TerminateProcess(child.as_raw_handle(), 1);
                }
                return Err(result.err().unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::AlreadyExists, "service already running")
                }));
            }
        }
    }
}

pub(crate) fn stop(service: &str, info: &Value) -> io::Result<()> {
    // Wait on the old manager's kernel object, not disappearance of a pipe
    // name that another process could already have bound. Never kill by PID.
    let pid = info["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or(ErrorKind::InvalidData)?;
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    client::call(service, None, None, None, None, json!({"op":"stop"}))?;
    match unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(io::Error::new(ErrorKind::TimedOut, "service did not stop")),
        _ => Err(io::Error::last_os_error()),
    }
}
