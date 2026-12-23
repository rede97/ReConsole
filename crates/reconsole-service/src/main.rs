mod client;
mod devices;
mod server;
mod watch;

use reconsole_protocol::valid_name;
use serde_json::{Value, json};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::ExitCode;
use std::ptr::null;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

const HELP: &str = "reconsole [--service NAME] [--ssh USER@HOST [--remote DRIVE:/path/reconsole.exe] [--ssh-config FILE]] [--device FILE] COMMAND
  service start [--allow-ssh]    Start local background service (default: local logon only)
  service run [--allow-ssh]      Run service in foreground
  service status | service stop  Stop leaves hosted programs alive
  start NAME [--cwd DIR] [--history SIZE] -- PROGRAM [ARG ...]
  list | info NAME | snapshot NAME | attach NAME | detach NAME
  watch [NAME]                   Stream status changes as JSON lines; Ctrl+C stops watching
  resize NAME COLS ROWS | stop NAME | forget NAME
  pair [--session NAME] [--control | --manage] [--json]   Show QR and 8-digit code
  pair cancel | devices | devices approve NAME CHECK | devices revoke NAME
  --device FILE pair request NAME    Read an invitation from stdin and create a device key
Ctrl+] detaches. SSH requires --allow-ssh, the same Windows user and an approved
--device FILE. Pairing defaults to observation. Command arguments are recorded.";

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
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
    let mut command: Vec<_> = format!("reconsole.exe --service {service} service run{opt}\0")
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
        match client::call(service, None, None, None, None, json!({"op":"status"})) {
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
        ["watch"] => json!({"op":"watch"}),
        ["watch", name] if valid_name(name) => json!({"op":"watch","name":name}),
        ["pair", "cancel"] => json!({"op":"pair.cancel"}),
        ["pair", "request", name] if valid_name(name) => {
            if io::stdin().is_terminal() {
                eprint!("Enter the 8-digit code or scanned invitation: ");
            }
            let mut invitation = String::new();
            io::stdin().lock().take(256).read_line(&mut invitation)?;
            let invitation = invitation.trim();
            if invitation.is_empty() || invitation.len() > 160 {
                return Err(invalid("invalid invitation"));
            }
            json!({"op":"pair.submit", "name":name, "invite":invitation})
        }
        ["pair", options @ ..] => {
            let mut role = "observe";
            let mut session = None;
            let mut flags = options.iter().copied();
            while let Some(flag) = flags.next() {
                match flag {
                    "--control" if role == "observe" => role = "control",
                    "--manage" if role == "observe" => role = "manage",
                    "--session" if session.is_none() => {
                        session = Some(
                            flags
                                .next()
                                .filter(|s| valid_name(s))
                                .ok_or_else(|| invalid("expected a session name"))?,
                        )
                    }
                    "--json" => {}
                    _ => return Err(invalid("invalid pairing option")),
                }
            }
            json!({"op":"pair","role":role,"session":session})
        }
        ["devices"] => json!({"op":"devices"}),
        ["devices", "approve", name, check] => {
            json!({"op":"devices.approve","name":name.to_ascii_lowercase(),"confirmation":check})
        }
        ["devices", "revoke", name] => {
            json!({"op":"devices.revoke","name":name.to_ascii_lowercase()})
        }
        ["stop", name] => json!({"op":"kill","name":name}),
        [
            op @ ("info" | "snapshot" | "attach" | "detach" | "forget"),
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
        _ => return Err(invalid("invalid command; see reconsole help")),
    })
}

fn run(args: &[String]) -> io::Result<()> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let mut args = args.as_slice();
    let (mut service, mut ssh, mut remote, mut config, mut device) = (None, None, None, None, None);
    while let [flag, value, rest @ ..] = args {
        let slot = match *flag {
            "--service" => &mut service,
            "--ssh" => &mut ssh,
            "--remote" => &mut remote,
            "--ssh-config" => &mut config,
            "--device" => &mut device,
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
    if (ssh.is_some() || matches!(args, ["pair", "request", _])) && device.is_none() {
        return Err(invalid(
            "expected --device FILE; enroll with pair request NAME",
        ));
    }
    let result = match args {
        [] | ["help" | "-h" | "--help"] => return writeln!(io::stdout(), "{HELP}"),
        ["bridge", name] if device.is_none() && valid_name(name) => {
            return client::bridge(&name.to_ascii_lowercase());
        }
        ["service", action @ ("start" | "run"), options @ ..] if device.is_none() => {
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
        _ => client::call(
            &service,
            ssh,
            remote,
            config,
            device,
            request(args, ssh.is_some())?,
        )?,
    };
    if let Some(payload) = result.get("qr").and_then(Value::as_str)
        && !args.contains(&"--json")
    {
        use qrcode::render::unicode::Dense1x2;
        let qr = qrcode::QrCode::new(payload).map_err(io::Error::other)?;
        let rendered = qr
            .render::<Dense1x2>()
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .build();
        return writeln!(
            io::stdout(),
            "{rendered}\nPairing code: {}  ({}s, {}, scope: {})\nConfirm with: reconsole --service {} devices approve NAME CHECK",
            result["code"].as_str().unwrap(),
            result["expires_in"],
            result["role"].as_str().unwrap(),
            result["session"].as_str().unwrap_or("all sessions"),
            service
        );
    }
    if !result.is_null() {
        writeln!(io::stdout(), "{result}")?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr(), "reconsole: {e}");
            ExitCode::FAILURE
        }
    }
}
