//! Current-user startup settings and one-shot windowless desktop launch.
#![windows_subsystem = "windows"]

mod runtime;
mod startup;

use reconsole_protocol::valid_name;
use runtime::Runtime;
use serde_json::{Value, json};
use startup::Startup;
use std::io::{self, Write};
use std::os::windows::io::AsRawHandle;
use std::process::ExitCode;
use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};

const HELP: &str = "luncher [--service NAME] COMMAND
  install [--disabled]    Register a startup app; do not start it
  enable | disable        Change logon startup only
  start | stop | restart  Control the registered manager
  status                  Show runtime and logon settings
  uninstall               Remove registration, not files or sessions";

#[derive(Debug, PartialEq)]
enum Action {
    Logon,
    Install { enabled: bool },
    Enable(bool),
    Start,
    Stop,
    Restart,
    Status,
    Uninstall,
}

fn parse(args: &[&str]) -> io::Result<(String, Action)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, HELP);
    let (name, command) = match args {
        ["--service", name, rest @ ..] if valid_name(name) => (*name, rest),
        _ => ("default", args),
    };
    let action = match command {
        ["logon"] if args.len() == 3 => Action::Logon,
        ["install"] => Action::Install { enabled: true },
        ["install", "--disabled"] => Action::Install { enabled: false },
        ["enable"] => Action::Enable(true),
        ["disable"] => Action::Enable(false),
        ["start"] => Action::Start,
        ["stop"] => Action::Stop,
        ["restart"] => Action::Restart,
        ["status"] => Action::Status,
        ["uninstall"] => Action::Uninstall,
        _ => return Err(invalid()),
    };
    Ok((name.to_ascii_lowercase(), action))
}

fn execute(name: &str, action: Action) -> io::Result<Value> {
    let runtime = Runtime::new(name)?;
    let startup = Startup::open(name)?;
    match action {
        Action::Logon => {
            // Windows may have queued the command before disable or uninstall.
            if startup.registration()?.is_some_and(|r| r.enabled) {
                runtime.start()?;
            }
        }
        Action::Install { enabled } => {
            runtime.status()?; // Verify the adjacent CLI before changing registration.
            startup.install(enabled)?;
        }
        Action::Enable(enabled) => startup.set_enabled(enabled)?,
        Action::Uninstall => startup.uninstall()?,
        Action::Stop => runtime.stop()?,
        Action::Start | Action::Restart => {
            startup.registration()?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "run luncher install first")
            })?;
            if action == Action::Restart {
                runtime.stop()?;
            }
            runtime.start()?;
        }
        Action::Status => {
            let mut info = runtime.status()?;
            let registration = startup.registration()?;
            info["installed"] = json!(registration.is_some());
            info["startup_entry"] =
                json!(registration.filter(|r| r.enabled).map(|_| startup.name()));
            return Ok(info);
        }
    }
    Ok(Value::Bool(true))
}

fn run() -> io::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let parsed = parse(&args);
    if let Ok((name, Action::Logon)) = parsed {
        return execute(&name, Action::Logon).map(drop);
    }
    // A sign-in launch must never allocate a console. CLI calls can borrow
    // the parent's console, but must not replace redirected output handles.
    if io::stdout().as_raw_handle().is_null() && io::stderr().as_raw_handle().is_null() {
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    if matches!(args.as_slice(), [] | ["help" | "--help" | "-h"]) {
        return writeln!(io::stdout(), "{HELP}");
    }
    let (name, action) = parsed?;
    let response = execute(&name, action)?;
    writeln!(io::stdout(), "{response}")
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr(), "luncher: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_registered_command_enters_windowless_startup() {
        assert_eq!(
            parse(&["--service", "Work", "logon"]).unwrap(),
            ("work".into(), Action::Logon)
        );
        for args in [
            &[][..],
            &["--service"],
            &["--service", "work"],
            &["logon"],
            &["--service", "work", "logon", "--disabled"],
            &["--service", "work", "supervise"],
            &["--service", "../work"],
            &["--service", "work", "--disabled"],
            &["--device", "key", "install"],
        ] {
            assert!(parse(args).is_err());
        }
    }

    #[test]
    fn installation_flags_cannot_leak_into_other_actions() {
        assert_eq!(
            parse(&["install", "--disabled"]).unwrap().1,
            Action::Install { enabled: false }
        );
        assert!(parse(&["restart", "--disabled"]).is_err());
        assert!(parse(&["install", "--disabled", "--disabled"]).is_err());
    }
}
