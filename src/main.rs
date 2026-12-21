#![windows_subsystem = "windows"]

use reconsole_pipe as pipe;
mod session;
use std::ffi::c_void;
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
        persistent: bool,
    ) -> i32;
}

fn main() {
    const STD_INPUT_HANDLE: u32 = -10_i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11_i32 as u32;

    // Reserve the endpoint before creating any client process. A duplicate
    // name must fail without running the requested command even briefly.
    let mut args = std::env::args_os().skip(1);
    let server = if args.next().as_deref() == Some(std::ffi::OsStr::new("--persistent")) {
        let Some(name) = args
            .next()
            .and_then(|s| s.into_string().ok())
            .filter(|s| pipe::valid_name(s))
        else {
            process::exit(87);
        };
        let listener = pipe::Listener::new(&name, "ctl")
            .unwrap_or_else(|e| process::exit(e.raw_os_error().unwrap_or(1)));
        Some((name, listener))
    } else {
        None
    };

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
            server.is_some(),
        );
        if hr < 0 {
            process::exit(hr);
        }
        // Returning from main would kill the ConDrv worker and all its clients.
        SetProcessShutdownParameters(0, 0);
        if let Some((name, listener)) = server {
            session::serve(&name, listener);
        }
        ExitThread(hr as u32);
    }
}
