use reconsole_pipe as pipe;

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED, HANDLE,
};
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, INFINITE, TerminateProcess, WaitForSingleObject,
};

const HELP: &str = "\
reconsole start NAME [--cols N --rows N] -- PROGRAM [ARGS...]
reconsole list
reconsole info NAME
reconsole attach NAME [--size-policy fit|preserve] [--cols N --rows N]
reconsole detach NAME
reconsole resize NAME COLS ROWS
reconsole kill NAME
reconsole help

Session options (before -- PROGRAM):
  --namespace NAME  Select a namespace (default: default)
  --auth user       Windows identity checks only (default)
  --auth key        Require --key-file PATH
  --key-file PATH   Implies --auth key. Start creates a new per-session
                    DPAPI file. Reuse it with info, attach, list, resize,
                    detach or kill. Never supply a plaintext key.
Names: 1-64 ASCII letters, digits, '-' or '_'. Sizes: 2-500 columns, 2-300 rows.
Start defaults to 120x30. Attach defaults to fit: follow the local console,
optionally overriding its initial size. Preserve never resizes the session
and cannot be combined with --cols or --rows.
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
    session: pipe::Session<'_>,
    method: &str,
    params: Value,
    expected_pid: Option<u32>,
    deadline: Instant,
) -> io::Result<Value> {
    remaining(deadline)?;
    let file = pipe::open_overlapped(session, "ctl", expected_pid)?;
    let pid = pipe::server_pid(&file)?;
    let mut message =
        serde_json::to_vec(&json!({"jsonrpc":"2.0", "method":method, "params":params, "id":1}))?;
    message.push(b'\n');
    let closed = |e: io::Error| {
        if matches!(
            e.raw_os_error().map(|v| v as u32),
            Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
        ) {
            io::Error::new(
                ErrorKind::PermissionDenied,
                "control connection closed; check session access and --key-file",
            )
        } else {
            e
        }
    };
    pipe::write_all(&file, &message, remaining(deadline)?).map_err(closed)?;

    let mut buf = [0; 4096];
    let mut used = 0;
    let malformed = || io::Error::new(ErrorKind::InvalidData, "invalid session response");
    while used < buf.len() {
        let count = pipe::read(&file, &mut buf[used..], remaining(deadline)?).map_err(closed)?;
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
            || result["namespace"] != session.scope.name()
            || result["owner"] != session.scope.owner()
            || result["auth"] != session.auth_mode()
            || !result["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(session.name))
        {
            return Err(malformed());
        }
    } else if result != true {
        return Err(malformed());
    }
    Ok(result)
}

fn control(session: pipe::Session<'_>, method: &str, params: Value) -> io::Result<Value> {
    request(session, method, params, None, Instant::now() + TIMEOUT)
}

fn wait_ready(process: &OwnedHandle, pid: u32, session: pipe::Session<'_>) -> io::Result<Value> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == 0 {
            let mut status = 0;
            unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut status) };
            return Err(io::Error::other(format!(
                "OpenConsole exited during startup: {status}"
            )));
        }
        match request(session, "session.info", json!({}), Some(pid), deadline) {
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::WouldBlock) => {
                thread::sleep(RETRY.min(deadline.saturating_duration_since(Instant::now())));
            }
            result => return result,
        }
    }
}

fn start(
    scope: &pipe::Namespace,
    name: &str,
    args: &[OsString],
    key_path: Option<&Path>,
) -> io::Result<()> {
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
    let key = key_path.map(|_| pipe::generate_key()).transpose()?;
    let session = scope.session(name, key.as_ref())?;
    let credential = if let (Some(path), Some(secret)) = (key_path, key.as_ref()) {
        Some(pipe::credential::save(
            path,
            secret,
            scope.prefix().as_bytes(),
        )?)
    } else {
        None
    };
    let (process, pid) = pipe::launch::spawn(&host, session, size.cols, size.rows, program)?;
    let result =
        wait_ready(&process, pid, session).and_then(|info| writeln!(io::stdout(), "{info}"));
    if result.is_err() {
        // This handle refers to our new process, never an existing namesake.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
    } else if let Some(file) = credential {
        file.persist();
    }
    result
}

fn list(scope: &pipe::Namespace, key: Option<&pipe::Secret>) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    for entry in fs::read_dir(r"\\.\pipe\")? {
        let file = entry?.file_name();
        if let Some(name) = file.to_str().and_then(|s| s.strip_prefix(scope.prefix())).and_then(|s| s.strip_suffix(".ctl"))
            && let Ok(session) = scope.session(name, key)
            // Do not disclose metadata for peers that failed authorization.
            && let Ok(info) = control(session, "session.info", json!({}))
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
    session: pipe::Session<'_>,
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
                    session,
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

enum SizePolicy {
    Fit(Option<Size>),
    Preserve,
}

fn attach(session: pipe::Session<'_>, policy: SizePolicy) -> io::Result<()> {
    let _input = ConsoleMode::enter(io::stdin().as_raw_handle(), true)?;
    let output = ConsoleMode::enter(io::stdout().as_raw_handle(), false)?;
    let (follow, initial) = match policy {
        SizePolicy::Fit(size) => (output.as_ref(), size),
        SizePolicy::Preserve => (None, None),
    };
    let window = follow.and_then(ConsoleMode::size);
    let params = initial.or(window).map_or_else(|| json!({}), Size::params);
    let info = control(session, "session.attach", params)?;
    let pid = info["pid"].as_u64().expect("verified host PID") as u32;
    let vt = pipe::open_overlapped(session, "vt", Some(pid))?;
    let result = relay(session, pid, Arc::new(vt), follow, window);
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
    if matches!(command, "help" | "--help" | "-h") && args.is_empty() {
        return writeln!(io::stdout(), "{HELP}");
    }

    let (mut namespace, mut auth, mut key_path, mut size_policy) = (None, None, None, None);
    let mut rest = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            rest.push(arg.clone());
            rest.extend(iter.cloned());
            break;
        }
        let slot = match arg.to_str() {
            Some("--namespace") => &mut namespace,
            Some("--auth") => &mut auth,
            Some("--key-file") => &mut key_path,
            Some("--size-policy") if command == "attach" => &mut size_policy,
            _ => {
                rest.push(arg.clone());
                continue;
            }
        };
        let value = iter
            .next()
            .filter(|v| !v.is_empty() && !v.as_encoded_bytes().starts_with(b"--"))
            .ok_or_else(|| invalid("missing option value"))?;
        if slot.replace(value.as_os_str()).is_some() {
            return Err(invalid("duplicate session option"));
        }
    }
    let key_path = key_path.map(Path::new);
    match auth {
        None => {}
        Some(a) if a == "key" && key_path.is_some() => {}
        Some(a) if a == "user" && key_path.is_none() => {}
        _ => return Err(invalid("use --auth user or --auth key --key-file PATH")),
    }
    let namespace = namespace.unwrap_or(OsStr::new(pipe::DEFAULT_NAMESPACE));
    let scope = pipe::Namespace::current(
        namespace
            .to_str()
            .ok_or_else(|| invalid("invalid namespace"))?,
    )?;
    if let ("start", [name, args @ ..]) = (command, rest.as_slice()) {
        return start(
            &scope,
            name.to_str()
                .ok_or_else(|| invalid("invalid session name"))?,
            args,
            key_path,
        );
    }
    let key = key_path
        .map(|path| pipe::credential::load(path, scope.prefix().as_bytes()))
        .transpose()?;
    if command == "list" && rest.is_empty() {
        return list(&scope, key.as_ref());
    }
    let Some((name, args)) = rest.split_first() else {
        return Err(invalid("missing session name; see reconsole help"));
    };
    let session = scope.session(
        name.to_str()
            .ok_or_else(|| invalid("invalid session name"))?,
        key.as_ref(),
    )?;
    match (command, args) {
        ("info", []) => writeln!(
            io::stdout(),
            "{}",
            control(session, "session.info", json!({}))?
        ),
        ("attach", args) => {
            let policy = match size_policy.unwrap_or(OsStr::new("fit")).to_str() {
                Some("fit") => SizePolicy::Fit(Size::options(args)?),
                Some("preserve") if args.is_empty() => SizePolicy::Preserve,
                Some("preserve") => return Err(invalid("preserve does not accept dimensions")),
                _ => return Err(invalid("expected --size-policy fit or preserve")),
            };
            attach(session, policy)
        }
        ("detach", []) => control(session, "session.detach", json!({})).map(drop),
        ("resize", [cols, rows]) => {
            control(session, "session.resize", Size::parse(cols, rows)?.params()).map(drop)
        }
        ("kill", []) => control(session, "session.terminate", json!({})).map(drop),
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
