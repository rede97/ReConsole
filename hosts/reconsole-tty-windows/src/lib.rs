//! Persistent Windows terminal server and standalone OpenConsole entry point.

mod history;
mod serial;
mod session;

use reconsole_platform_windows::credential::{self, Secret, generate_key};
use reconsole_platform_windows::host::{Listener, Namespace, receive};
use reconsole_tty::{HistoryLimits, parse_history};
use std::ffi::OsStr;
use std::io;
use std::process;

struct Persistent {
    scope: Namespace,
    name: String,
    key: Option<Secret>,
    credential: Option<credential::PendingFile>,
    listener: Listener,
    first_console_arg: i32,
    history: HistoryLimits,
    serial: Option<serial::Startup>,
}

fn history_limits(bytes: usize, inherited_key: bool) -> io::Result<HistoryLimits> {
    const NAME: &str = "RECONSOLE_TTY_HISTORY_LIMITS";
    let fallback = HistoryLimits {
        bytes,
        ..Default::default()
    };
    let Some(value) = std::env::var_os(NAME) else {
        return Ok(fallback);
    };
    // SAFETY: Windows permits environment mutation; consume this launch-only
    // override before ConDrv copies the environment to the application.
    unsafe { std::env::remove_var(NAME) };
    if !inherited_key {
        return Ok(fallback);
    }
    let text = value.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    let limits: HistoryLimits = serde_json::from_str(text)?;
    limits.validate()?;
    if bytes != if limits.enabled() { limits.bytes } else { 0 } {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(limits)
}

fn persistent() -> io::Result<Option<Persistent>> {
    let mut args = std::env::args_os().skip(1).peekable();
    match args.next().as_deref().and_then(OsStr::to_str) {
        Some("--persistent") => {}
        Some("--serial-client") if args.next().is_none() => {
            serial::client()?;
            process::exit(0);
        }
        _ => return Ok(None),
    }
    let invalid = || io::Error::from_raw_os_error(87);
    let name = args
        .next()
        .and_then(|s| s.into_string().ok())
        .ok_or_else(invalid)?;
    let mut first_console_arg = 3;
    let mut namespace = None;
    let mut history = None;
    let mut auth = None;
    let mut key_path = None;
    let mut handle = None;
    let mut serial = None;
    while let Some(arg) = args.peek() {
        if matches!(
            arg.to_str(),
            Some("--" | "--headless" | "--width" | "--height")
        ) {
            break;
        }
        let option = args.next().unwrap();
        let value = args
            .next()
            .filter(|s| !s.is_empty() && !s.as_encoded_bytes().starts_with(b"--"))
            .ok_or_else(invalid)?;
        let text = || value.to_str().ok_or_else(invalid);
        match option.to_str() {
            Some("--namespace") if namespace.is_none() => {
                namespace = Some(value.into_string().map_err(|_| invalid())?)
            }
            Some("--history") if history.is_none() => history = Some(parse_history(text()?)?),
            Some("--serial") if serial.is_none() => {
                serial = Some(serde_json::from_str(text()?).map_err(|_| invalid())?)
            }
            Some("--auth") if auth.is_none() => auth = Some(value),
            Some("--key-file") if key_path.is_none() => {
                key_path = Some(std::path::PathBuf::from(value))
            }
            Some("--auth-handle") if handle.is_none() => {
                handle = Some(text()?.parse().map_err(|_| invalid())?)
            }
            _ => return Err(invalid()),
        }
        first_console_arg += 2;
    }
    // Do not let an unknown or misplaced option become the client command
    // through the upstream parser's implicit command-line fallback.
    if args.next_if(|s| s == "--headless").is_some() {
        first_console_arg += 1;
    }
    loop {
        match args.next().as_deref().and_then(OsStr::to_str) {
            Some("--") => {
                let program = args.next().filter(|v| !v.is_empty()).ok_or_else(invalid)?;
                if serial.is_some()
                    && (program != std::env::current_exe()?.as_os_str()
                        || program.as_encoded_bytes().contains(&b'%')
                        || args.next().as_deref() != Some(OsStr::new("--serial-client"))
                        || args.next().is_some())
                {
                    return Err(invalid());
                }
                break;
            }
            Some("--width" | "--height" | "--textMeasurement" | "--feature") => {
                args.next()
                    .filter(|s| !s.as_encoded_bytes().starts_with(b"--"))
                    .ok_or_else(invalid)?;
            }
            Some("--ambiguousIsWide") => {}
            _ => return Err(invalid()),
        }
    }
    let history = history_limits(history.unwrap_or_default(), handle.is_some())?;
    let scope = Namespace::current(namespace.as_deref().unwrap_or("default"))?;
    let key = match (auth.as_deref(), key_path.as_deref(), handle) {
        (None, None, Some(handle)) => {
            // SAFETY: consume the launcher's private pipe before ConDrv starts.
            Some(unsafe { receive(handle)? })
        }
        (mode, Some(_), None) if mode.is_none_or(|s| s == "key") => Some(generate_key()?),
        (mode, None, None) if mode.is_none_or(|s| s == "user") => None,
        _ => return Err(invalid()),
    };
    let listener = Listener::new(scope.session(&name, key.as_ref())?, "ctl")?;
    if serial.is_some() && key.is_none() {
        return Err(invalid());
    }
    let credential = key_path
        .map(|path| credential::save(&path, key.as_ref().unwrap(), scope.prefix().as_bytes()))
        .transpose()?;
    Ok(Some(Persistent {
        scope,
        name,
        key,
        credential,
        listener,
        first_console_arg,
        history,
        serial: serial.map(serial::Startup::prepare).transpose()?,
    }))
}

/// Run the headless or persistent host using the process command line.
pub fn run() -> ! {
    // Reserve the exclusive control pipe before any program can be launched.
    let Some(s) = persistent().unwrap_or_else(|e| process::exit(e.raw_os_error().unwrap_or(1)))
    else {
        openconsole_rs_core::run_headless();
    };
    history::init(s.history);
    let recorder =
        history::enabled().then_some(&history::Recorder as &dyn openconsole_rs_core::History);
    openconsole_rs_core::run_persistent(s.first_console_arg, &session::Sink, recorder, |console| {
        if let Some(file) = s.credential {
            file.persist()
                .unwrap_or_else(|e| process::exit(e.raw_os_error().unwrap_or(1)));
        }
        let endpoint = s
            .scope
            .session(&s.name, s.key.as_ref())
            .expect("validated before startup");
        let serial = s.serial.map(|startup| {
            startup
                .connect()
                .unwrap_or_else(|e| process::exit(e.raw_os_error().unwrap_or(1)))
        });
        session::serve(console, endpoint, s.listener, serial);
    })
}
