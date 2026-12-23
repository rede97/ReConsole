//! v1 --auth-handle: only the reader of a one-shot anonymous pipe is inherited.
use crate::{
    credential::Secret,
    host::{Namespace, TIMEOUT},
    ipc::check,
};
use std::{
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
    Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0},
    System::{Pipes::CreatePipe, Threading::*},
};

// Windows CRT quoting. Do not quote switches or plain words unnecessarily:
// the host passes the client command line through to ConDrv verbatim.
fn argument(line: &mut String, arg: &str) -> io::Result<()> {
    if arg.contains('\0') {
        return Err(ErrorKind::InvalidInput.into());
    }
    line.push(' ');
    let quote = arg.is_empty() || arg.contains([' ', '\t']);
    if quote {
        line.push('"');
    }
    let mut slashes = 0;
    for ch in arg.chars() {
        if ch == '"' {
            line.extend(std::iter::repeat_n('\\', slashes + 1));
        }
        line.push(ch);
        slashes = if ch == '\\' { slashes + 1 } else { 0 };
    }
    if quote {
        line.extend(std::iter::repeat_n('\\', slashes));
        line.push('"');
    }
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

fn spawn(cwd: &Path, mut line: Vec<u16>, reader: OwnedHandle) -> io::Result<(u32, OwnedHandle)> {
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let exe = wide(&std::env::current_exe()?.with_file_name("OpenConsole.exe"));
    let cwd = wide(cwd);
    let read = reader.as_raw_handle();
    // SAFETY: the attribute list is pointer-aligned; the handle slot, backing
    // buffer, and nul-terminated strings outlive the synchronous CreateProcessW.
    unsafe {
        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        check(InitializeProcThreadAttributeList(list, 1, 0, &mut size))?;
        let mut process = PROCESS_INFORMATION::default();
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
            check(CreateProcessW(
                exe.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | DETACHED_PROCESS,
                null(),
                cwd.as_ptr(),
                &startup.StartupInfo,
                &mut process,
            ))
        })();
        drop(reader);
        DeleteProcThreadAttributeList(list);
        result?;
        drop(OwnedHandle::from_raw_handle(process.hThread));
        Ok((
            process.dwProcessId,
            OwnedHandle::from_raw_handle(process.hProcess),
        ))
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
    let mut line = format!(
        "OpenConsole.exe --persistent {name} --namespace {} --history {history} --auth-handle {} --",
        scope.name,
        reader.as_raw_handle() as usize
    );
    for arg in args {
        argument(&mut line, arg)?;
    }
    let (pid, process) = spawn(cwd, line.encode_utf16().chain([0]).collect(), reader)?;
    let handle = process.as_raw_handle();
    let deadline = Instant::now() + TIMEOUT;
    let session = scope.session(name, key);
    loop {
        if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
            let mut code = 0;
            check(unsafe { GetExitCodeProcess(handle, &mut code) })?;
            return Err(io::Error::other(format!(
                "OpenConsole exited during startup: exit code: {code}"
            )));
        }
        match session.info(Some(pid), deadline) {
            Ok(_) => return Ok(()),
            Err(e)
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::NotFound)
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(20))
            }
            Err(e) => {
                // The handle still identifies the child even if its PID was recycled.
                unsafe {
                    if TerminateProcess(handle, 1) != 0 {
                        WaitForSingleObject(handle, 5000);
                    }
                }
                return Err(e);
            }
        }
    }
}
