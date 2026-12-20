#![windows_subsystem = "windows"]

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
    fn start_headless_console(command: *const u16, input: Handle, output: Handle) -> i32;
}

fn main() {
    const STD_INPUT_HANDLE: u32 = -10_i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11_i32 as u32;

    // SAFETY: the command line lives for the process lifetime. Pass the original
    // inherited handles, including absent streams, without duplicating owners.
    unsafe {
        let hr = start_headless_console(
            GetCommandLineW(),
            GetStdHandle(STD_INPUT_HANDLE),
            GetStdHandle(STD_OUTPUT_HANDLE),
        );
        if hr < 0 {
            process::exit(hr);
        }
        // Returning from main would kill the ConDrv worker and all its clients.
        SetProcessShutdownParameters(0, 0);
        ExitThread(hr as u32);
    }
}
