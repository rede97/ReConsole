//! Direct hosts inherit nothing. Managed hosts inherit only a one-shot key reader.
use crate::{
    DirectHost,
    credential::Secret,
    host::{Namespace, TIMEOUT},
    ipc::check,
};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, ErrorKind, Write},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_INVALID_PARAMETER, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_FAILED,
        WAIT_OBJECT_0,
    },
    System::{Pipes::CreatePipe, Threading::*},
};

// Windows CRT quoting. Do not quote switches or plain words unnecessarily:
// the host passes the client command line through to ConDrv verbatim.
fn argument(line: &mut Vec<u16>, arg: &OsStr) -> io::Result<()> {
    const BACKSLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    let quote = arg.is_empty()
        || arg
            .as_encoded_bytes()
            .iter()
            .any(|&b| matches!(b, b' ' | b'\t'));
    line.push(b' ' as u16);
    if quote {
        line.push(QUOTE);
    }
    let mut slashes = 0;
    for ch in arg.encode_wide() {
        if ch == 0 {
            return Err(ErrorKind::InvalidInput.into());
        }
        if ch == QUOTE {
            line.extend(std::iter::repeat_n(BACKSLASH, slashes + 1));
        }
        line.push(ch);
        slashes = if ch == BACKSLASH { slashes + 1 } else { 0 };
    }
    if quote {
        line.extend(std::iter::repeat_n(BACKSLASH, slashes));
        line.push(QUOTE);
    }
    Ok(())
}

fn command(scope: &Namespace, name: &str, history: usize) -> Vec<u16> {
    let image = match scope.host {
        DirectHost::Adjacent => "OpenConsole.exe",
        DirectHost::Embedded => "openconsole-cpui.exe",
    };
    format!(
        "{image} --persistent {name} --namespace {} --history {history}",
        scope.name
    )
    .encode_utf16()
    .collect()
}

fn application(line: &mut Vec<u16>, args: &[impl AsRef<OsStr>]) -> io::Result<()> {
    if args.first().is_none_or(|arg| arg.as_ref().is_empty()) {
        return Err(ErrorKind::InvalidInput.into());
    }
    line.extend(" --".encode_utf16());
    for arg in args {
        argument(line, arg.as_ref())?;
    }
    line.push(0);
    Ok(())
}

fn key_pipe(key: &Secret) -> io::Result<OwnedHandle> {
    let (mut read, mut write) = (null_mut(), null_mut());
    // SAFETY: valid output slots. The two fresh handles have distinct owners.
    let (reader, mut writer) = unsafe {
        check(CreatePipe(&mut read, &mut write, null(), key.len() as u32))?;
        (
            OwnedHandle::from_raw_handle(read),
            File::from_raw_handle(write),
        )
    };
    writer.write_all(&key[..])?;
    Ok(reader)
}

fn spawn(
    exe: &Path,
    cwd: Option<&Path>,
    mut line: Vec<u16>,
    reader: Option<OwnedHandle>,
) -> io::Result<(u32, OwnedHandle)> {
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let exe = wide(exe);
    let cwd = cwd.map(wide);
    let mut create = |startup: &STARTUPINFOW, inherit: bool| {
        let mut process = PROCESS_INFORMATION::default();
        let flags = if inherit {
            EXTENDED_STARTUPINFO_PRESENT
        } else {
            0
        };
        // SAFETY: the startup structure, command and optional working directory
        // remain valid until CreateProcessW has copied them.
        unsafe {
            check(CreateProcessW(
                exe.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                i32::from(inherit),
                DETACHED_PROCESS | flags,
                null(),
                cwd.as_ref().map_or(null(), |p| p.as_ptr()),
                startup,
                &mut process,
            ))?;
            drop(OwnedHandle::from_raw_handle(process.hThread));
            Ok((
                process.dwProcessId,
                OwnedHandle::from_raw_handle(process.hProcess),
            ))
        }
    };
    let Some(reader) = reader else {
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        return create(&startup, false);
    };
    let read = reader.as_raw_handle();
    // SAFETY: the attribute list is pointer-aligned; the handle slot, backing
    // buffer, and nul-terminated strings outlive the synchronous CreateProcessW.
    unsafe {
        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        check(InitializeProcThreadAttributeList(list, 1, 0, &mut size))?;
        let result = (|| {
            check(UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                (&raw const read).cast(),
                size_of_val(&read),
                null_mut(),
                null(),
            ))?;
            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup.lpAttributeList = list;
            check(SetHandleInformation(
                read,
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            ))?;
            create(&startup.StartupInfo, true)
        })();
        drop(reader);
        DeleteProcThreadAttributeList(list);
        result
    }
}

pub(super) fn start(
    scope: &Namespace,
    name: &str,
    cwd: &Path,
    args: &[&str],
    history: usize,
    key: &Secret,
) -> io::Result<()> {
    let reader = key_pipe(key)?;
    let mut line = command(scope, name, history);
    line.extend(format!(" --auth-handle {}", reader.as_raw_handle() as usize).encode_utf16());
    application(&mut line, args)?;
    let session = scope.session(name, Some(key));
    run(scope, Some(cwd), line, Some(reader), |pid, deadline| {
        session.info(Some(pid), deadline).map(drop)
    })
}

pub(super) fn start_direct<T>(
    scope: &Namespace,
    name: &str,
    args: &[OsString],
    history: usize,
    (cols, rows): (u16, u16),
    key_file: Option<&Path>,
    attach: impl FnMut(u32, Instant) -> io::Result<T>,
) -> io::Result<T> {
    let mut line = command(scope, name, history);
    if let Some(path) = key_file {
        line.extend(" --key-file".encode_utf16());
        argument(&mut line, path.as_os_str())?;
    } else {
        line.extend(" --auth user".encode_utf16());
    }
    line.extend(format!(" --width {cols} --height {rows}").encode_utf16());
    application(&mut line, args)?;
    run(scope, None, line, None, attach)
}

fn run<T>(
    scope: &Namespace,
    cwd: Option<&Path>,
    line: Vec<u16>,
    reader: Option<OwnedHandle>,
    mut connect: impl FnMut(u32, Instant) -> io::Result<T>,
) -> io::Result<T> {
    let mut exe = std::env::current_exe()?;
    if matches!(scope.host, DirectHost::Adjacent) {
        exe.set_file_name("OpenConsole.exe");
    }
    let (pid, process) = spawn(&exe, cwd, line, reader).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            io::Error::new(
                err.kind(),
                format!(
                    "cannot start {}: {err}; install the persistent host from reconsole-tty-windows",
                    exe.display()
                ),
            )
        } else {
            err
        }
    })?;
    let handle = process.as_raw_handle();
    let deadline = Instant::now() + TIMEOUT;
    let error = loop {
        match unsafe { WaitForSingleObject(handle, 0) } {
            WAIT_OBJECT_0 => {
                let mut code = 0;
                check(unsafe { GetExitCodeProcess(handle, &mut code) })?;
                let hint = if code == ERROR_INVALID_PARAMETER {
                    "; check the arguments and use the persistent reconsole-tty-windows host, not a headless-only OpenConsole.exe"
                } else {
                    ""
                };
                return Err(io::Error::other(format!(
                    "OpenConsole exited during startup: exit code: {code}{hint}"
                )));
            }
            WAIT_FAILED => break io::Error::last_os_error(),
            _ => {}
        }
        match connect(pid, deadline) {
            Ok(result) => return Ok(result),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::NotFound) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break ErrorKind::TimedOut.into();
                }
                thread::sleep(left.min(Duration::from_millis(20)));
            }
            Err(e) => break e,
        }
    };
    // Never terminate by name or by a peer-supplied PID, even on a collision.
    unsafe {
        if TerminateProcess(handle, 1) != 0 {
            WaitForSingleObject(handle, 5000);
        }
    }
    Err(error)
}
