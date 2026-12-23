//! Current-user startup settings and windowless desktop / SSH supervision.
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
  install [--allow-ssh] [--disabled]  Register a startup app; do not start it
  enable | disable                    Change logon startup only
  ssh-enable | ssh-disable            Allow or prevent future SSH cold starts
  ssh-status                          Show SSH cold-start policy for this directory
  start | stop | restart              Control the registered manager
  status                              Show runtime and logon settings
  uninstall                           Remove registration, not files or sessions";

#[derive(Debug, PartialEq)]
enum Action {
    Supervise,
    SuperviseSsh,
    Ssh(Option<bool>),
    Install { ssh: bool, enabled: bool },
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
        ["supervise"] if args.len() == 3 => Action::Supervise,
        ["supervise-ssh"] if args.len() == 3 => Action::SuperviseSsh,
        ["ssh-enable"] => Action::Ssh(Some(true)),
        ["ssh-disable"] => Action::Ssh(Some(false)),
        ["ssh-status"] => Action::Ssh(None),
        ["install", flags @ ..] => {
            let (mut ssh, mut enabled) = (false, true);
            for flag in flags {
                match *flag {
                    "--allow-ssh" if !ssh => ssh = true,
                    "--disabled" if enabled => enabled = false,
                    _ => return Err(invalid()),
                }
            }
            Action::Install { ssh, enabled }
        }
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
    use reconsole_platform_windows::account;
    let runtime = Runtime::new(name)?;
    // SSH cold starts do not require a desktop registration or a sign-in.
    match action {
        Action::Ssh(change) => {
            if let Some(enable) = change {
                account::set_on_demand(name, enable)?;
            }
            return Ok(json!({"service":name,"ssh_on_demand":account::on_demand(name)?}));
        }
        Action::SuperviseSsh => {
            let _lease = account::lease(name)?;
            return runtime.supervise(None).map(|()| Value::Null);
        }
        _ => {}
    }
    let startup = Startup::open(name)?;
    match action {
        Action::Ssh(_) | Action::SuperviseSsh => unreachable!(),
        Action::Supervise => {
            let _lease = startup.lease()?;
            runtime.supervise(Some(&startup))?;
        }
        Action::Install { ssh, enabled } => {
            runtime.status()?; // Verify the adjacent CLI before changing registration.
            startup.install(ssh, enabled)?;
        }
        Action::Enable(enabled) => startup.set_enabled(enabled)?,
        Action::Uninstall => startup.uninstall()?,
        Action::Stop => runtime.stop(&startup)?,
        Action::Start | Action::Restart => {
            let registration = startup.registration()?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "run luncher install first")
            })?;
            if action == Action::Restart {
                runtime.stop(&startup)?;
            }
            runtime.start(&registration)?;
        }
        Action::Status => {
            let mut info = runtime.status()?;
            let registration = startup.registration()?;
            info["installed"] = json!(registration.is_some());
            info["config"] = json!(startup.config_path());
            info["startup_entry"] = json!(
                registration
                    .as_ref()
                    .filter(|r| r.enabled)
                    .map(|_| startup.name())
            );
            info["startup_allow_ssh"] = json!(registration.map(|r| r.allow_ssh));
            info["supervisor_running"] = json!(startup.running()?);
            info["ssh_on_demand"] = json!(account::on_demand(name)?);
            return Ok(info);
        }
    }
    Ok(Value::Bool(true))
}

fn run() -> io::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let parsed = parse(&args);
    if let Ok((name, action @ (Action::Supervise | Action::SuperviseSsh))) = parsed {
        return execute(&name, action).map(drop);
    }
    // The supervisor must never allocate a console. CLI calls can borrow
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
    fn only_explicit_instance_commands_enter_supervision() {
        assert_eq!(
            parse(&["--service", "Work", "supervise"]).unwrap(),
            ("work".into(), Action::Supervise)
        );
        assert_eq!(
            parse(&["--service", "Work", "supervise-ssh"]).unwrap(),
            ("work".into(), Action::SuperviseSsh)
        );
        for args in [
            &[][..],
            &["--service"],
            &["--service", "work"],
            &["supervise"],
            &["supervise-ssh"],
            &["--service", "../work"],
            &["--service", "work", "--allow-ssh"],
            &["--device", "key", "install"],
        ] {
            assert!(parse(args).is_err());
        }
    }

    #[test]
    fn installation_flags_cannot_leak_into_other_actions() {
        assert_eq!(
            parse(&["install", "--disabled", "--allow-ssh"]).unwrap().1,
            Action::Install {
                ssh: true,
                enabled: false
            }
        );
        assert!(parse(&["restart", "--allow-ssh"]).is_err());
        assert!(parse(&["install", "--allow-ssh", "--allow-ssh"]).is_err());
    }
}
