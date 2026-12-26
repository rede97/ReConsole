mod cli;
mod client;
mod devices;
#[cfg(windows)]
mod direct;
mod display;
mod manage;
#[cfg(target_os = "linux")]
#[path = "linux/mod.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;
mod profiles;
mod server;
mod watch;

use clap::{CommandFactory, Parser};
use cli::{Cli, Command, DeviceAction, FsAction, PairAction, RecentAction, Scope};
use platform::connect_bridge;
use serde_json::{Value, json};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};

#[cfg(all(target_os = "linux", feature = "single-binary"))]
const PTY_HOST: &str = "__pty-host";

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn wake(service: &str) -> io::Result<platform::ipc::Stream> {
    platform::launch_on_demand(service)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match connect_bridge(service) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && Instant::now() < deadline => {
                // Another bridge's manager may have won the lease. Wait for
                // the authenticated endpoint rather than one particular PID.
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

fn invitation(service: &str) -> io::Result<String> {
    if io::stdin().is_terminal() {
        eprint!("Enter the pairing key or eight-digit code: ");
    }
    let mut input = String::new();
    io::stdin().lock().take(256).read_line(&mut input)?;
    let key = input.trim();
    let digits = key.len() == 8 && key.bytes().all(|b| b.is_ascii_digit());
    if !digits
        && !key
            .strip_prefix("reconsole:pair:v1:")
            .and_then(|s| s.split_once(':'))
            .is_some_and(|(name, token)| {
                name == service && token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit())
            })
    {
        return Err(invalid(
            "invalid pairing key for this service; check --service",
        ));
    }
    Ok(key.into())
}

fn watch_request(scope: &Scope) -> Value {
    match &scope.name {
        Some(name) => json!({"op":"watch","name":name}),
        None => json!({"op":"watch"}),
    }
}

fn working_directory(cwd: Option<&std::path::Path>, remote: bool) -> io::Result<Value> {
    let absolute;
    let path = if remote {
        let Some(path) = cwd else {
            return Ok(Value::Null);
        };
        path
    } else {
        absolute = std::path::absolute(cwd.unwrap_or_else(|| std::path::Path::new(".")))?;
        &absolute
    };
    let text = path
        .to_str()
        .ok_or_else(|| invalid("working directory must be valid UTF-8"))?;
    Ok(Value::String(text.into()))
}

fn run(cli: &Cli) -> io::Result<()> {
    use Command::*;
    let service = cli.service();
    let ssh = cli.ssh.as_deref();
    let remote = cli.remote.as_deref();
    let config = cli.ssh_config.as_deref();
    let device = cli.device.as_deref();
    let call = |request| {
        client::call(service, ssh, remote, config, device, request)
            .map_err(|error| display::request_error(cli, error))
    };

    let request = match &cli.command {
        #[cfg(windows)]
        Direct(action) => return action.run(),
        Service(action) => return display::response(cli, &manage::run(service, action)?),
        Bridge { instance } => return client::bridge(instance),
        Watch(scope) => watch_request(scope),
        List | Ps { .. } => json!({"op":"list"}),
        Fs(action) => match action {
            FsAction::Roots => json!({"op":"fs.roots"}),
            FsAction::Home => json!({"op":"fs.home"}),
            FsAction::Stat { path } => json!({"op":"fs.stat","path":path}),
            FsAction::Ls { path, limit, after } => {
                let mut req = json!({"op":"fs.list","path":path});
                if let Some(limit) = limit {
                    req["limit"] = json!(limit);
                }
                if let Some(after) = after {
                    req["after"] = json!(after);
                }
                req
            }
        },
        Profile { action } => profiles::request(action.as_ref(), ssh.is_some(), call)?,
        Recent { action } => match action {
            None | Some(RecentAction::List) => json!({"op":"recent.list"}),
            Some(RecentAction::Run { mode, id }) => {
                let op = if mode.detach {
                    "recent.start"
                } else {
                    "recent.run"
                };
                json!({"op":op,"id":id})
            }
            Some(RecentAction::Rm { id }) => json!({"op":"recent.remove","id":id}),
            Some(RecentAction::Clear) => json!({"op":"recent.clear"}),
        },
        Run {
            name,
            cwd,
            history,
            command,
            mode,
            no_recent,
        } => {
            let cwd = working_directory(cwd.as_deref(), ssh.is_some())?;
            // Service v1's start operation already means detached creation.
            let op = if mode.detach { "start" } else { "run" };
            let mut req = json!({"op":op,"history":history,"command":command});
            req["cwd"] = cwd;
            if let Some(name) = name {
                req["name"] = json!(name);
            }
            if *no_recent {
                req["remember"] = Value::Bool(false);
            }
            req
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
        Pair { action, digits } => match action {
            Some(PairAction::Cancel) => json!({"op":"pair.cancel"}),
            Some(PairAction::Request { name }) => {
                json!({"op":"pair.submit","name":name,"invite":invitation(service)?})
            }
            None => json!({"op":"pair","digits":digits}),
        },
        Devices { action: None } => json!({"op":"devices"}),
        Devices {
            action: Some(DeviceAction::Approve { name, fingerprint }),
        } => {
            json!({"op":"devices.approve","name":name,"fingerprint":fingerprint})
        }
        Devices {
            action: Some(DeviceAction::Revoke { name }),
        } => {
            json!({"op":"devices.revoke","name":name})
        }
    };
    let mut result = call(request)?;
    if let Ps { all: false, .. } = cli.command {
        result
            .as_array_mut()
            .ok_or(io::ErrorKind::InvalidData)?
            .retain(|s| matches!(s["status"].as_str(), Some("attached" | "detached")));
    }
    display::response(cli, &result)
}

fn dispatch() -> io::Result<()> {
    let mut args = std::env::args_os();
    let exe = args.next();
    let Some(first) = args.next() else {
        return Cli::command().print_help();
    };
    // Host argv belongs to the PTY, not clap. Keep the launcher's namespace
    // and inherited bootstrap socket intact, just like standalone reconsole-pty.
    #[cfg(all(target_os = "linux", feature = "single-binary"))]
    if first == PTY_HOST {
        return reconsole_tty_unix::run(args);
    }
    #[cfg(target_os = "linux")]
    platform::init();
    let cli = Cli::parse_from(exe.into_iter().chain([first]).chain(args));
    if let Err(error) = cli.validate() {
        error.exit();
    }
    run(&cli)
}

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "error: {error}");
            ExitCode::FAILURE
        }
    }
}
