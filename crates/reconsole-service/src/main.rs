mod cli;
mod client;
mod devices;
mod direct;
mod display;
mod manage;
mod server;
mod watch;

use clap::{CommandFactory, Parser};
use cli::{Cli, Command, DeviceAction, PairAction, Scope};
use serde_json::{Value, json};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::ExitCode;
use std::ptr::null;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn detached(service: &str, args: &str, flags: u32) -> io::Result<(OwnedHandle, u32)> {
    // Never retain an SSH channel or the launcher's redirected streams.
    let path = std::env::current_exe()?;
    let wide = |p: &std::path::Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    // A cold manager uses the installation directory, not the bridge's SSH cwd.
    let cwd = (flags & CREATE_BREAKAWAY_FROM_JOB != 0).then(|| wide(path.parent().unwrap()));
    let exe = wide(&path);
    let mut command: Vec<_> = format!("reconsole.exe --service {service} {args}\0")
        .encode_utf16()
        .collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    if unsafe {
        CreateProcessW(
            exe.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | flags,
            null(),
            cwd.as_ref().map_or(null(), |path| path.as_ptr()),
            &startup,
            &mut process,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let child = unsafe {
        drop(OwnedHandle::from_raw_handle(process.hThread));
        OwnedHandle::from_raw_handle(process.hProcess)
    };
    Ok((child, process.dwProcessId))
}

fn wake(service: &str) -> io::Result<reconsole_platform_windows::ipc::Stream> {
    // Win32-OpenSSH permits a child to opt out of its connection job.
    // If local policy forbids this, fail rather than claim persistence.
    detached(service, "service on-demand", CREATE_BREAKAWAY_FROM_JOB)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match reconsole_platform_windows::ipc::connect(service) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && Instant::now() < deadline => {
                // Another bridge's manager may have won the lease. Wait for
                // the authenticated endpoint rather than one particular PID.
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

fn background(service: &str, allow_ssh: bool) -> io::Result<Value> {
    let args = if allow_ssh {
        "service run --allow-ssh"
    } else {
        "service run"
    };
    let (child, pid) = detached(service, args, 0)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } == 0 {
            return Err(io::Error::other(
                "service failed to start; use service run to see the error",
            ));
        }
        match client::call(service, None, None, None, None, json!({"op":"status"})) {
            Ok(info) if info["pid"] == pid => return Ok(info),
            Err(e) if e.kind() == io::ErrorKind::NotFound && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(30))
            }
            result => {
                unsafe {
                    TerminateProcess(child.as_raw_handle(), 1);
                }
                return Err(result.err().unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::AlreadyExists, "service already running")
                }));
            }
        }
    }
}

fn invitation() -> io::Result<String> {
    if io::stdin().is_terminal() {
        eprint!("Enter the 8-digit code or scanned invitation: ");
    }
    let mut input = String::new();
    io::stdin().lock().take(256).read_line(&mut input)?;
    let code = input.trim();
    if code.is_empty() || code.len() > 160 {
        return Err(invalid("invalid invitation"));
    }
    Ok(code.into())
}

fn watch_request(scope: &Scope) -> Value {
    match &scope.name {
        Some(name) => json!({"op":"watch","name":name}),
        None => json!({"op":"watch"}),
    }
}

fn run(cli: &Cli) -> io::Result<()> {
    use Command::*;
    let service = cli.service();
    let ssh = cli.ssh.as_deref();
    let remote = cli.remote.as_deref();
    let config = cli.ssh_config.as_deref();
    let device = cli.device.as_deref();

    let request = match &cli.command {
        Direct(action) => return action.run(),
        Service(action) => return display::response(cli, &manage::run(service, action)?),
        Bridge { instance } => return client::bridge(instance),
        Watch(scope) => watch_request(scope),
        List | Ps { .. } => json!({"op":"list"}),
        Run {
            name,
            cwd,
            history,
            command,
            detach,
            ..
        } => {
            let cwd = if ssh.is_some() {
                cwd.as_deref().map(std::borrow::Cow::Borrowed)
            } else {
                Some(std::borrow::Cow::Owned(std::path::absolute(
                    cwd.as_deref().unwrap_or_else(|| std::path::Path::new(".")),
                )?))
            };
            // Service v1's start operation already means detached creation.
            let op = if *detach { "start" } else { "run" };
            json!({"op":op,"name":name,"cwd":cwd,"history":history,"command":command})
        }
        Restart(s) => json!({"op":"restart","name":s.name}),
        Info(s) | Inspect(s) => json!({"op":"info","name":s.name}),
        Attach(s) => json!({"op":"attach","name":s.name}),
        Open(s) => json!({"op":"open","name":s.name}),
        Snapshot(s) => json!({"op":"snapshot","name":s.name}),
        Detach(s) => json!({"op":"detach","name":s.name}),
        Stop(s) => json!({"op":"kill","name":s.name}),
        Forget(s) => json!({"op":"forget","name":s.name}),
        Resize { name, cols, rows } => json!({"op":"resize","name":name,"cols":cols,"rows":rows}),
        Pair(options) => match &options.action {
            Some(PairAction::Cancel) => json!({"op":"pair.cancel"}),
            Some(PairAction::Request { name }) => {
                json!({"op":"pair.submit","name":name,"invite":invitation()?})
            }
            None => {
                let role = if options.manage {
                    "manage"
                } else if options.control {
                    "control"
                } else {
                    "observe"
                };
                json!({"op":"pair","role":role,"session":options.session})
            }
        },
        Devices { action: None } => json!({"op":"devices"}),
        Devices {
            action: Some(DeviceAction::Approve { name, check }),
        } => {
            json!({"op":"devices.approve","name":name,"confirmation":check})
        }
        Devices {
            action: Some(DeviceAction::Revoke { name }),
        } => {
            json!({"op":"devices.revoke","name":name})
        }
    };
    let mut result = client::call(service, ssh, remote, config, device, request)
        .map_err(|error| display::request_error(cli, error))?;
    if let Ps { all: false, .. } = cli.command {
        result
            .as_array_mut()
            .ok_or(io::ErrorKind::InvalidData)?
            .retain(|s| matches!(s["status"].as_str(), Some("attached" | "detached")));
    }
    display::response(cli, &result)
}

fn main() -> ExitCode {
    let result = if std::env::args_os().len() == 1 {
        Cli::command().print_help()
    } else {
        let cli = Cli::parse();
        if let Err(error) = cli.validate() {
            error.exit();
        }
        run(&cli)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "error: {error}");
            ExitCode::FAILURE
        }
    }
}
