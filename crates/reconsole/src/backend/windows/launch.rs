//! Only a one-shot key reader may be inherited, and only for a keyed launch.
use super::{
    DirectHost,
    credential::{PendingFile, Secret},
    host::{Session, TIMEOUT},
    ipc::check,
};
use reconsole_tty::HistoryLimits;
use std::{
    ffi::OsStr,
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

// A v1 host rejects unknown arguments. Pass non-default limits only to the
// new process; never change the calling application's environment, even
// briefly. Windows supplies a sorted UTF-16 environment block, including
// drive-specific working directories; keep its order and replace stale keys.
fn environment(limits: HistoryLimits) -> io::Result<Option<Vec<u16>>> {
    const NAME: &str = "RECONSOLE_TTY_HISTORY_LIMITS";
    let custom = limits.rows != HistoryLimits::default().rows;
    if !custom && std::env::var_os(NAME).is_none() {
        return Ok(None);
    }
    let mut entry = custom.then(|| serde_json::to_string(&limits)).transpose()?;
    let mut block = Vec::new();
    let insert = |block: &mut Vec<u16>, value: String| {
        block.extend(NAME.encode_utf16());
        block.push(b'=' as u16);
        block.extend(value.encode_utf16());
        block.push(0);
    };
    for (key, value) in std::env::vars_os() {
        let order = key
            .as_encoded_bytes()
            .iter()
            .map(u8::to_ascii_uppercase)
            .cmp(NAME.bytes());
        if order.is_eq() {
            continue;
        }
        if order.is_gt()
            && let Some(value) = entry.take()
        {
            insert(&mut block, value);
        }
        block.extend(key.encode_wide());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }
    if let Some(value) = entry {
        insert(&mut block, value);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(Some(block))
}

fn spawn(
    exe: &Path,
    cwd: Option<&Path>,
    mut line: Vec<u16>,
    reader: Option<OwnedHandle>,
    limits: HistoryLimits,
) -> io::Result<(u32, OwnedHandle)> {
    let env = environment(limits)?;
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
                DETACHED_PROCESS | CREATE_UNICODE_ENVIRONMENT | flags,
                env.as_ref().map_or(null(), |v| v.as_ptr().cast()),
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

pub(super) struct Launch<'a> {
    pub host: DirectHost,
    pub cwd: Option<&'a Path>,
    pub size: Option<(u16, u16)>,
    pub pending: Option<PendingFile>,
}

impl Launch<'_> {
    pub fn start<T>(
        self,
        session: &Session<'_>,
        args: &[impl AsRef<OsStr>],
        limits: HistoryLimits,
        mut connect: impl FnMut(u32, Instant) -> io::Result<T>,
    ) -> io::Result<T> {
        let (exe, image) = match self.host {
            DirectHost::Adjacent => {
                let exe = match session.scope.identity().installed_host() {
                    Some(path) => path.to_owned(),
                    None => std::env::current_exe()?.with_file_name("OpenConsole.exe"),
                };
                (exe, "OpenConsole.exe")
            }
            DirectHost::Embedded => (std::env::current_exe()?, "openconsole-cpui.exe"),
        };
        // A legacy host enforces only --history. Zero rows must disable it too.
        let history = if limits.enabled() { limits.bytes } else { 0 };
        let mut line: Vec<_> = format!(
            "{image} --persistent {} --namespace {} --history {history}",
            session.name,
            session.scope.name()
        )
        .encode_utf16()
        .collect();
        let reader = session.key.map(key_pipe).transpose()?;
        if let Some(handle) = &reader {
            line.extend(
                format!(" --auth-handle {}", handle.as_raw_handle() as usize).encode_utf16(),
            );
        } else {
            line.extend(" --auth user".encode_utf16());
        }
        if let Some((cols, rows)) = self.size {
            line.extend(format!(" --width {cols} --height {rows}").encode_utf16());
        }
        if let [program, settings] = args
            && program.as_ref() == crate::serial::MARKER
        {
            // The native parser expands environment variables. A serial
            // launch must run only this exact trusted image, never a saved
            // program path or anything obtained from the caller's PATH.
            if session.key.is_none() || exe.as_os_str().as_encoded_bytes().contains(&b'%') {
                return Err(ErrorKind::InvalidInput.into());
            }
            line.extend(" --serial".encode_utf16());
            argument(&mut line, settings.as_ref())?;
            application(&mut line, &[exe.as_os_str(), OsStr::new("--serial-client")])?;
        } else {
            application(&mut line, args)?;
        }
        let (pid, process) = spawn(&exe, self.cwd, line, reader, limits).map_err(|err| {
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
                Ok(result) => {
                    if let Some(file) = self.pending
                        && let Err(error) = file.persist()
                    {
                        break error;
                    }
                    return Ok(result);
                }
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
}
