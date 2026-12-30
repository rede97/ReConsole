mod cli;
mod client;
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
mod ssh_keys;
mod status;
mod watch;

use clap::{CommandFactory, Parser};
use cli::{Cli, Command, FsAction, RecentAction, Scope, SshKeyAction};
use reconsole_protocol::{MAX_REQUEST, hello, read_frame, supports_zstd_frame, write_frame};
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::process::ExitCode;

#[cfg(all(target_os = "linux", feature = "single-binary"))]
const PTY_HOST: &str = "__pty-host";

// Drain up to one bridge buffer of already available output. Never wait to fill it.
const OUTPUT_CHUNK: usize = 32 << 10;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

// Validate before waking a manager, and independently at the IPC boundary.
// The bridge forwards the original frame; the manager retains only the labels.
struct SshHello {
    frame: Vec<u8>,
    client: Value,
    offer: hello::Offer,
}

fn read_ssh_hello(input: &mut impl Read) -> Result<SshHello, Value> {
    let required = || hello::rejection("protocol_required");
    let frame = read_frame(input, hello::MAX_HELLO).map_err(|_| required())?;
    let mut body: Value = serde_json::from_slice(&frame).map_err(|_| required())?;
    let offer = hello::offer(&body).map_err(|_| required())?;
    if offer.protocol.major != hello::CURRENT.major {
        return Err(hello::rejection("protocol_mismatch"));
    }
    Ok(SshHello {
        frame,
        client: body["client"].take(),
        offer,
    })
}

// A bridge can share the owner's logon but must never exercise local rights
// or change identity after the greeting.
fn check_ssh_request(request: &Value, features: hello::Features) -> io::Result<()> {
    if request.get("client").is_some() {
        return Err(invalid("SSH client identity belongs only in hello"));
    }
    let op = match request["op"].as_str() {
        None | Some("") => return Err(invalid("missing operation")),
        Some("hello") => return Err(invalid("unexpected second hello")),
        Some("status" | "stop" | "clients") => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "local owner only",
            ));
        }
        Some(op) => op,
    };
    if let Some(accept) = request.get("accept_zstd")
        && (accept != true || !supports_zstd_frame(op))
    {
        return Err(invalid(
            "expected accept_zstd: true on an eligible SSH operation",
        ));
    }
    if let Some(compression) = request.get("compression")
        && (op != "attach_for" || compression != "zstd")
    {
        return Err(invalid(
            "expected compression 'zstd' on SSH attach_for only",
        ));
    }
    if let Some(feature) = features.missing(request) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("ReConsole capability '{feature}' was not negotiated"),
        ));
    }
    Ok(())
}

fn read_ssh_request(
    input: &mut impl Read,
    features: hello::Features,
) -> io::Result<(Vec<u8>, Value)> {
    let frame = read_frame(input, MAX_REQUEST)?;
    // An incomplete JSON body in a complete frame is not transport EOF.
    let request = serde_json::from_slice(&frame).map_err(|_| invalid("invalid SSH request"))?;
    check_ssh_request(&request, features)?;
    Ok((frame, request))
}

fn reject<T>(out: &mut impl Write, reply: Value) -> io::Result<Option<T>> {
    write_frame(out, &serde_json::to_vec(&reply)?)?;
    Ok(None)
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

fn launch_budget(req: &mut Value, budget: Option<&str>) {
    req["history"] = budget.unwrap_or("0").into();
    if budget.is_none() {
        req["history_default"] = true.into();
    }
}

fn run(cli: &Cli) -> io::Result<()> {
    use Command::*;
    let service = cli.service();
    let ssh = cli.ssh.as_deref().map(|host| client::Ssh {
        host,
        remote: cli.remote.as_deref(),
        config: cli.ssh_config.as_deref(),
        client: cli.client.as_deref(),
    });
    let call = |request| {
        client::call(service, ssh.as_ref(), request)
            .map_err(|error| display::request_error(cli, error))
    };

    let request = match &cli.command {
        #[cfg(windows)]
        Direct(action) => return action.run(),
        Service(action) => return display::response(cli, &manage::run(service, action)?),
        Bridge { instance } => return client::bridge(instance),
        Watch(scope) => watch_request(scope),
        StatusWatch => reconsole_protocol::status::request(),
        List | Ps { .. } => json!({"op":"list"}),
        History { rows: Some(rows) } => json!({"op":"history.set","rows":rows}),
        History { rows: None } => json!({"op":"history.get"}),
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
            let op = if mode.detach { "start" } else { "run" };
            let mut req = json!({"op":op,"command":command});
            launch_budget(&mut req, history.as_deref());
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
        Clients => json!({"op":"clients"}),
        SshKey(SshKeyAction::Install { file }) => {
            let mut input = String::new();
            std::fs::File::open(file)?
                .take(ssh_keys::MAX_PUBLIC_LINE as u64 + 1)
                .read_to_string(&mut input)?;
            let public_key = ssh_keys::public_line(&input)?;
            json!({"op":"ssh.install_key","public_key":public_key})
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

#[cfg(test)]
mod test_wire {
    use super::*;

    // Separate queues let tests check exactly which bytes each peer consumed.
    #[derive(Default)]
    pub struct Wire {
        pub input: io::Cursor<Vec<u8>>,
        pub output: Vec<u8>,
    }

    impl Wire {
        pub fn new(frames: &[&[u8]]) -> Self {
            let mut wire = Self::default();
            for frame in frames {
                write_frame(wire.input.get_mut(), frame).unwrap();
            }
            wire
        }
    }

    impl Read for Wire {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for Wire {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.output.flush()
        }
    }

    pub fn json_frame(input: &mut impl Read) -> Value {
        serde_json::from_slice(&read_frame(input, hello::MAX_HELLO).unwrap()).unwrap()
    }
}
