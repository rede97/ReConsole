mod client;
mod ipc;
mod server;

use reconsole_protocol::pipe::valid_name;
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::ExitCode;
use std::ptr::null;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

const HELP: &str = "rcs [--service NAME] [--ssh USER@HOST [--remote DRIVE:/path/rcs.exe] [--ssh-config FILE]] COMMAND
  service start [--allow-ssh]    Start local background service (default: local logon only)
  service run [--allow-ssh]      Run service in foreground
  service status | service stop  Stop leaves hosted programs alive
  start NAME [--cwd DIR] [--history SIZE] -- PROGRAM [ARG ...]
  list | info NAME | snapshot NAME | attach NAME | detach NAME
  resize NAME COLS ROWS | kill NAME | forget NAME
Ctrl+] detaches. The service controls only sessions it started. --allow-ssh trusts other
logons of the same Windows user. Use trusted programs; command arguments are recorded.";

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn write_frame(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let size = u32::try_from(bytes.len()).map_err(|_| invalid("frame too large"))?;
    out.write_all(&size.to_le_bytes())?;
    out.write_all(bytes)?;
    out.flush()
}

fn read_frame(input: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if size > max {
        return Err(invalid("frame too large"));
    }
    let mut bytes = vec![0; size];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn background(service: &str, allow_ssh: bool) -> io::Result<Value> {
    // Do not inherit even the launcher's original redirected stdout/stderr:
    // leaving a writer in this process prevents its parent from observing EOF.
    let exe: Vec<_> = std::env::current_exe()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let opt = if allow_ssh { " --allow-ssh" } else { "" };
    let mut command: Vec<_> = format!("rcs.exe --service {service} service run{opt}\0")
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
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            null(),
            null(),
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
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } == 0 {
            return Err(io::Error::other(
                "service failed to start; use service run to see the error",
            ));
        }
        match client::call(service, None, None, None, json!({"op":"status"})) {
            Ok(info) if info["pid"] == process.dwProcessId => return Ok(info),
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

fn request(args: &[&str], remote: bool) -> io::Result<Value> {
    Ok(match args {
        ["service", op @ ("status" | "stop")] => json!({"op":op}),
        ["list"] => json!({"op":"list"}),
        [
            op @ ("info" | "snapshot" | "attach" | "detach" | "kill" | "forget"),
            name,
        ] => json!({"op":op, "name":name}),
        ["resize", name, cols, rows] => {
            let n = |s: &str| s.parse::<u16>().map_err(|_| invalid("invalid size"));
            json!({"op":"resize", "name":name,"cols":n(cols)?,"rows":n(rows)?})
        }
        ["start", name, rest @ ..] => {
            let split = rest
                .iter()
                .position(|s| *s == "--")
                .ok_or_else(|| invalid("expected -- PROGRAM"))?;
            let mut opts = &rest[..split];
            let mut cwd = None;
            let mut history = None;
            while let [flag, value, tail @ ..] = opts {
                match *flag {
                    "--cwd" if cwd.is_none() => cwd = Some(*value),
                    "--history" if history.is_none() => history = Some(*value),
                    _ => return Err(invalid("invalid start option")),
                }
                opts = tail;
            }
            if !opts.is_empty() {
                return Err(invalid("missing option value"));
            }
            let path = if remote {
                cwd.map(std::path::PathBuf::from)
            } else {
                Some(std::path::absolute(cwd.unwrap_or("."))?)
            };
            json!({"op":"start", "name":name,"cwd":path,"command":&rest[split+1..],"history":history.unwrap_or("0")})
        }
        _ => return Err(invalid("invalid command; see rcs help")),
    })
}

fn run(args: &[String]) -> io::Result<()> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let mut args = args.as_slice();
    let (mut service, mut ssh, mut remote, mut config) = (None, None, None, None);
    while let [flag, value, rest @ ..] = args {
        let slot = match *flag {
            "--service" => &mut service,
            "--ssh" => &mut ssh,
            "--remote" => &mut remote,
            "--ssh-config" => &mut config,
            _ => break,
        };
        if value.is_empty() || slot.replace(*value).is_some() {
            return Err(invalid("invalid connection option"));
        }
        args = rest;
    }
    if ssh.is_none() && (remote.is_some() || config.is_some()) {
        return Err(invalid("--remote and --ssh-config require --ssh"));
    }
    let service = service.unwrap_or("default").to_ascii_lowercase();
    if !valid_name(&service) {
        return Err(invalid("invalid service name"));
    }
    let result = match args {
        [] | ["help" | "-h" | "--help"] => return writeln!(io::stdout(), "{HELP}"),
        ["bridge", name] if ssh.is_none() && valid_name(name) => {
            return client::bridge(&name.to_ascii_lowercase());
        }
        ["service", action @ ("start" | "run"), options @ ..] if ssh.is_none() => {
            let allow = match options {
                [] => false,
                ["--allow-ssh"] => true,
                _ => return Err(invalid("expected --allow-ssh")),
            };
            if *action == "run" {
                return server::serve(&service, allow);
            }
            background(&service, allow)?
        }
        _ => client::call(&service, ssh, remote, config, request(args, ssh.is_some())?)?,
    };
    if !result.is_null() {
        writeln!(io::stdout(), "{result}")?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr(), "rcs: {e}");
            ExitCode::FAILURE
        }
    }
}
