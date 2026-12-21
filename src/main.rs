#![windows_subsystem = "windows"]

use reconsole_pipe as pipe;
mod session;
use std::ffi::{OsStr, c_void};
use std::io;
use std::process;

type Handle = *mut c_void;

unsafe extern "system" {
    fn GetCommandLineW() -> *const u16;
    fn GetStdHandle(which: u32) -> Handle;
    fn SetProcessShutdownParameters(level: u32, flags: u32) -> i32;
    fn ExitThread(code: u32) -> !;
}

unsafe extern "C" {
    fn start_headless_console(
        command: *const u16,
        input: Handle,
        output: Handle,
        first_console_arg: i32,
    ) -> i32;
}

struct Persistent {
    scope: pipe::Namespace,
    name: String,
    key: Option<pipe::Secret>,
    listener: pipe::Listener,
    first_console_arg: i32,
}

fn persistent() -> io::Result<Option<Persistent>> {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.next().as_deref() != Some(OsStr::new("--persistent")) {
        return Ok(None);
    }
    let invalid = || io::Error::from_raw_os_error(87);
    let name = args
        .next()
        .and_then(|s| s.into_string().ok())
        .ok_or_else(invalid)?;
    let mut first_console_arg = 3;
    let mut namespace = None;
    let mut key = None;
    while let Some(arg) = args.peek() {
        if arg == "--headless" {
            break;
        }
        match args.next().and_then(|s| s.into_string().ok()).as_deref() {
            Some("--namespace") if namespace.is_none() => {
                namespace = Some(
                    args.next()
                        .and_then(|s| s.into_string().ok())
                        .ok_or_else(invalid)?,
                );
            }
            Some("--auth-handle") if key.is_none() => {
                let handle = args
                    .next()
                    .and_then(|s| s.to_str()?.parse().ok())
                    .ok_or_else(invalid)?;
                // SAFETY: the one-shot inherited key pipe is consumed before
                // any ConDrv worker starts or any client can inherit it.
                key = Some(unsafe { pipe::launch::receive(handle)? });
            }
            _ => return Err(invalid()),
        }
        first_console_arg += 2;
    }
    if args.next().as_deref() != Some(OsStr::new("--headless"))
        || args.take_while(|s| s != "--").any(|s| {
            matches!(
                s.to_str(),
                Some("--namespace" | "--auth" | "--auth-handle" | "--key-file")
            )
        })
    {
        return Err(invalid());
    }
    let scope = pipe::Namespace::current(namespace.as_deref().unwrap_or(pipe::DEFAULT_NAMESPACE))?;
    let listener = pipe::Listener::new(scope.session(&name, key.as_ref())?, "ctl")?;
    Ok(Some(Persistent {
        scope,
        name,
        key,
        listener,
        first_console_arg,
    }))
}

fn main() {
    const STD_INPUT_HANDLE: u32 = -10_i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11_i32 as u32;

    // Reserve the endpoint before creating any client process. A duplicate
    // name must fail without running the requested command even briefly.
    let server = persistent().unwrap_or_else(|e| process::exit(e.raw_os_error().unwrap_or(1)));

    // SAFETY: the command line lives for the process lifetime. A persistent
    // host has no upstream terminal or signal channel to inherit.
    unsafe {
        let std_handle = |which| {
            if server.is_some() {
                std::ptr::null_mut()
            } else {
                GetStdHandle(which)
            }
        };
        let hr = start_headless_console(
            GetCommandLineW(),
            std_handle(STD_INPUT_HANDLE),
            std_handle(STD_OUTPUT_HANDLE),
            server.as_ref().map_or(1, |s| s.first_console_arg),
        );
        if hr < 0 {
            process::exit(hr);
        }
        // Returning from main would kill the ConDrv worker and all its clients.
        SetProcessShutdownParameters(0, 0);
        if let Some(s) = server {
            let endpoint = s
                .scope
                .session(&s.name, s.key.as_ref())
                .expect("validated before startup");
            session::serve(endpoint, s.listener);
        }
        ExitThread(hr as u32);
    }
}
