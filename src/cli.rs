use reconsole_pipe as pipe;

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::ExitCode;
use std::ptr::null;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED, HANDLE,
};
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DETACHED_PROCESS, GetExitCodeProcess, INFINITE, PROCESS_INFORMATION,
    STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

const HELP: &str = "\
reconsole start NAME [--cols N --rows N] -- PROGRAM [ARGS...]
reconsole list
reconsole info NAME
reconsole attach NAME [--cols N --rows N]
reconsole detach NAME
reconsole resize NAME COLS ROWS
reconsole kill NAME
reconsole help

Names: 1-64 ASCII letters, digits, '-' or '_'. Sizes: 2-500 columns, 2-300 rows.
Start defaults to 120x30. Attach follows the console size when available.
Press Ctrl+] to detach without stopping the session. Kill terminates it.";

const TIMEOUT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(25);
const RESIZE_INTERVAL: Duration = Duration::from_millis(120);

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Size {
    cols: u16,
    rows: u16,
}

impl Size {
    fn parse(cols: &OsStr, rows: &OsStr) -> io::Result<Self> {
        let number = |s: &OsStr| s.to_str().and_then(|n| n.parse::<u16>().ok());
        let cols = number(cols)
            .filter(|n| (2..=500).contains(n))
            .ok_or_else(|| invalid("columns must be in 2..=500"))?;
        let rows = number(rows)
            .filter(|n| (2..=300).contains(n))
            .ok_or_else(|| invalid("rows must be in 2..=300"))?;
        Ok(Self { cols, rows })
    }

    fn options(args: &[OsString]) -> io::Result<Option<Self>> {
        match args {
            [] => Ok(None),
            [a, cols, b, rows] if a == "--cols" && b == "--rows" => {
                Self::parse(cols, rows).map(Some)
            }
            [a, rows, b, cols] if a == "--rows" && b == "--cols" => {
                Self::parse(cols, rows).map(Some)
            }
            _ => Err(invalid("expected --cols N --rows N or neither")),
        }
    }

    fn params(self) -> Value {
        json!({"cols": self.cols, "rows": self.rows})
    }
}

fn remaining(deadline: Instant) -> io::Result<u32> {
    let ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    if ms == 0 {
        return Err(io::Error::new(ErrorKind::TimedOut, "session timed out"));
    }
    Ok(ms as u32)
}

// The PID comes from the kernel, never just from a JSON response. In particular,
// don't resize a replacement session if the original host disappeared.
fn request(
    name: &str,
    method: &str,
    params: Value,
    expected_pid: Option<u32>,
    deadline: Instant,
) -> io::Result<Value> {
    remaining(deadline)?;
    let file = pipe::open_overlapped(name, "ctl")?;
    let pid = pipe::server_pid(&file)?;
    if expected_pid.is_some_and(|expected| pid != expected) {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "session name belongs to another host",
        ));
    }
    let mut message =
        serde_json::to_vec(&json!({"jsonrpc":"2.0", "method":method, "params":params, "id":1}))?;
    message.push(b'\n');
    pipe::write_all(&file, &message, remaining(deadline)?)?;

    let mut buf = [0; 4096];
    let mut used = 0;
    let malformed = || io::Error::new(ErrorKind::InvalidData, "invalid session response");
    while used < buf.len() {
        let count = pipe::read(&file, &mut buf[used..], remaining(deadline)?)?;
        if count == 0 {
            return Err(io::Error::from(ErrorKind::UnexpectedEof));
        }
        let start = used;
        used += count;
        if buf[start..used].contains(&b'\n') {
            break;
        }
    }
    drop(file);
    if buf[used - 1] != b'\n' {
        return Err(malformed());
    }
    let mut response: Value = serde_json::from_slice(&buf[..used])?;
    if response["jsonrpc"] != "2.0" || response["id"] != 1 {
        return Err(malformed());
    }
    if let Some(error) = response.get("error") {
        let kind = if error["code"] == -32002 {
            ErrorKind::WouldBlock
        } else {
            ErrorKind::Other
        };
        return Err(io::Error::new(
            kind,
            error["message"].as_str().ok_or_else(malformed)?.to_owned(),
        ));
    }
    let result = response["result"].take();
    if matches!(method, "session.info" | "session.attach") {
        if result["pid"] != pid
            || !result["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        {
            return Err(malformed());
        }
    } else if result != true {
        return Err(malformed());
    }
    Ok(result)
}

fn control(name: &str, method: &str, params: Value) -> io::Result<Value> {
    request(name, method, params, None, Instant::now() + TIMEOUT)
}

fn wait_ready(process: &OwnedHandle, pid: u32, name: &str) -> io::Result<Value> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == 0 {
            let mut status = 0;
            unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut status) };
            return Err(io::Error::other(format!(
                "OpenConsole exited during startup: {status}"
            )));
        }
        match request(name, "session.info", json!({}), Some(pid), deadline) {
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::WouldBlock) => {
                thread::sleep(RETRY.min(deadline.saturating_duration_since(Instant::now())));
            }
            result => return result,
        }
    }
}

// Quote an argv element for CommandLineToArgvW, including empty arguments
// and literal backslashes immediately before quotes or the closing quote.
fn append_arg(command: &mut Vec<u16>, arg: &OsStr) {
    command.extend([32, 34]);
    let mut slashes = 0;
    for ch in arg.encode_wide() {
        if ch == 34 {
            command.extend(std::iter::repeat_n(92, slashes + 1));
        }
        command.push(ch);
        slashes = if ch == 92 { slashes + 1 } else { 0 };
    }
    command.extend(std::iter::repeat_n(92, slashes));
    command.push(34);
}

fn start(name: &str, args: &[OsString]) -> io::Result<()> {
    let split = args
        .iter()
        .position(|arg| arg == "--")
        .ok_or_else(|| invalid("expected -- PROGRAM [ARGS...]"))?;
    let program = &args[split + 1..];
    if program.first().is_none_or(|arg| arg.is_empty()) {
        return Err(invalid("missing program after --"));
    }
    let size = Size::options(&args[..split])?.unwrap_or(Size {
        cols: 120,
        rows: 30,
    });
    let host = std::env::current_exe()?.with_file_name("OpenConsole.exe");
    let mut command: Vec<u16> = format!(
        "OpenConsole.exe --persistent {name} --headless --width {} --height {} --",
        size.cols, size.rows
    )
    .encode_utf16()
    .collect();
    for arg in program {
        append_arg(&mut command, arg);
    }
    command.push(0);
    let image: Vec<_> = host.as_os_str().encode_wide().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut child = PROCESS_INFORMATION::default();
    // Do not inherit *any* handles. Redirecting stdio to NUL via Command
    // still leaks the launcher's inheritable pipes, preventing EOF on start.
    // SAFETY: both strings are NUL terminated, command is mutable, and the
    // two new kernel handles are uniquely owned on success.
    let process = unsafe {
        if CreateProcessW(
            image.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            DETACHED_PROCESS,
            null(),
            null(),
            &startup,
            &mut child,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        drop(OwnedHandle::from_raw_handle(child.hThread));
        OwnedHandle::from_raw_handle(child.hProcess)
    };
    let result = wait_ready(&process, child.dwProcessId, name)
        .and_then(|info| writeln!(io::stdout(), "{info}"));
    if result.is_err() {
        // This handle refers to our new process, never an existing namesake.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
    }
    result
}

fn list() -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    for entry in fs::read_dir(r"\\.\pipe\")? {
        let file = entry?.file_name();
        if let Some(name) = file.to_str().and_then(|s| s.strip_prefix("reconsole.")).and_then(|s| s.strip_suffix(".ctl"))
            && pipe::valid_name(name)
            // The namespace includes other logons, lookalikes and exiting hosts.
            && let Ok(info) = control(name, "session.info", json!({}))
        {
            writeln!(stdout, "{info}")?;
        }
    }
    Ok(())
}

struct ConsoleMode {
    handle: HANDLE,
    mode: u32,
    code_page: u32,
    input: bool,
}

impl ConsoleMode {
    fn enter(handle: HANDLE, input: bool) -> io::Result<Option<Self>> {
        const UTF8: u32 = 65001;
        let mut mode = 0;
        // SAFETY: the standard handles remain borrowed for the duration of attach.
        unsafe {
            if GetConsoleMode(handle, &mut mode) == 0 {
                return Ok(None); // Redirected stream; leave its bytes untouched.
            }
            let code_page = if input {
                GetConsoleCP()
            } else {
                GetConsoleOutputCP()
            };
            if code_page == 0 {
                return Err(io::Error::last_os_error());
            }
            let saved = Self {
                handle,
                mode,
                code_page,
                input,
            };
            let new_mode = if input {
                (mode | ENABLE_EXTENDED_FLAGS | ENABLE_VIRTUAL_TERMINAL_INPUT)
                    & !(ENABLE_PROCESSED_INPUT
                        | ENABLE_LINE_INPUT
                        | ENABLE_ECHO_INPUT
                        | ENABLE_QUICK_EDIT_MODE)
            } else {
                mode | ENABLE_PROCESSED_OUTPUT
                    | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                    | DISABLE_NEWLINE_AUTO_RETURN
            };
            if SetConsoleMode(handle, new_mode) == 0 {
                return Err(io::Error::last_os_error());
            }
            let changed = if input {
                SetConsoleCP(UTF8)
            } else {
                SetConsoleOutputCP(UTF8)
            };
            if changed == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Some(saved))
        }
    }

    fn size(&self) -> Option<Size> {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: this is the borrowed console output handle and a writable struct.
        if unsafe { GetConsoleScreenBufferInfo(self.handle, &mut info) } == 0 {
            return None;
        }
        let window = info.srWindow;
        Some(Size {
            cols: (window.Right - window.Left + 1).clamp(2, 500) as u16,
            rows: (window.Bottom - window.Top + 1).clamp(2, 300) as u16,
        })
    }
}

impl Drop for ConsoleMode {
    fn drop(&mut self) {
        // SAFETY: restore even after partial initialization or a broken VT pipe.
        unsafe {
            SetConsoleMode(self.handle, self.mode);
            if self.input {
                SetConsoleCP(self.code_page);
            } else {
                SetConsoleOutputCP(self.code_page);
            }
        }
    }
}

fn send_input(mut stdin: File, vt: Arc<File>) -> io::Result<()> {
    let mut buf = [0; 8192];
    loop {
        let n = stdin.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        let end = buf[..n].iter().position(|&byte| byte == 0x1d).unwrap_or(n);
        if end != 0 {
            pipe::write_all(&vt, &buf[..end], INFINITE)?;
        }
        if end != n {
            return Ok(()); // Ctrl+]
        }
    }
}

fn relay(
    name: &str,
    pid: u32,
    vt: Arc<File>,
    console: Option<&ConsoleMode>,
    mut window: Option<Size>,
) -> io::Result<()> {
    // Use byte I/O rather than Rust's line-buffered console streams. With UTF-8
    // set, ConHost handles split code points and leaves Ctrl+Z as input data.
    let stdin = File::from(io::stdin().as_handle().try_clone_to_owned()?);
    let mut stdout = File::from(io::stdout().as_handle().try_clone_to_owned()?);
    let input_vt = Arc::clone(&vt);
    let input = thread::Builder::new().spawn(move || send_input(stdin, input_vt))?;
    let mut buf = [0; 16384];
    let mut next_resize = Instant::now() + RESIZE_INTERVAL;
    // A blocking stdin read must not keep this one-shot process alive after
    // remote detach. Only join the input thread if it finished first.
    loop {
        if input.is_finished() {
            return input
                .join()
                .map_err(|_| io::Error::other("input thread failed"))?;
        }
        if let Some(console) = console
            && Instant::now() >= next_resize
        {
            next_resize = Instant::now() + RESIZE_INTERVAL;
            if let Some(size) = console.size()
                && Some(size) != window
            {
                request(
                    name,
                    "session.resize",
                    size.params(),
                    Some(pid),
                    Instant::now() + TIMEOUT,
                )?;
                window = Some(size);
            }
        }
        match pipe::read(&vt, &mut buf, RESIZE_INTERVAL.as_millis() as u32) {
            Ok(0) => return Ok(()),
            Ok(n) => stdout.write_all(&buf[..n])?,
            Err(e) if e.kind() == ErrorKind::TimedOut => continue,
            Err(e) => return Err(e),
        }
    }
}

fn attach(name: &str, size: Option<Size>) -> io::Result<()> {
    let _input = ConsoleMode::enter(io::stdin().as_raw_handle(), true)?;
    let output = ConsoleMode::enter(io::stdout().as_raw_handle(), false)?;
    let window = output.as_ref().and_then(ConsoleMode::size);
    let params = size.or(window).map_or_else(|| json!({}), Size::params);
    let info = control(name, "session.attach", params)?;
    let vt = pipe::open_overlapped(name, "vt")?;
    let pid = pipe::server_pid(&vt)?;
    if info["pid"] != pid {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "VT and control pipes belong to different hosts",
        ));
    }
    let result = relay(name, pid, Arc::new(vt), output.as_ref(), window);
    if output.is_some() {
        // A detached TUI can't send its usual cleanup to the local shell.
        let mut stdout = io::stdout().lock();
        let _ =
            stdout.write_all(b"\x1b[?1049l\x1b[?1;1000;1002;1003;1004;1006;2004l\x1b[0m\x1b[?25h");
        let _ = stdout.flush();
    }
    match result {
        Err(e)
            if matches!(
                e.raw_os_error().map(|code| code as u32),
                Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

fn run(args: &[OsString]) -> io::Result<()> {
    let Some((command, args)) = args.split_first() else {
        return writeln!(io::stdout(), "{HELP}");
    };
    let command = command.to_str().unwrap_or_default();
    match (command, args) {
        ("help" | "--help" | "-h", []) => writeln!(io::stdout(), "{HELP}"),
        ("list", []) => list(),
        (_, [name, args @ ..]) => {
            let name = name
                .to_str()
                .filter(|name| pipe::valid_name(name))
                .ok_or_else(|| invalid("invalid session name; see reconsole help"))?;
            match (command, args) {
                ("start", args) => start(name, args),
                ("info", []) => writeln!(
                    io::stdout(),
                    "{}",
                    control(name, "session.info", json!({}))?
                ),
                ("attach", args) => attach(name, Size::options(args)?),
                ("detach", []) => control(name, "session.detach", json!({})).map(drop),
                ("resize", [cols, rows]) => {
                    control(name, "session.resize", Size::parse(cols, rows)?.params()).map(drop)
                }
                ("kill", []) => control(name, "session.terminate", json!({})).map(drop),
                _ => Err(invalid("invalid command or arguments; see reconsole help")),
            }
        }
        _ => Err(invalid("invalid command or arguments; see reconsole help")),
    }
}

fn main() -> ExitCode {
    match run(&std::env::args_os().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr(), "reconsole: {e}");
            ExitCode::FAILURE
        }
    }
}
