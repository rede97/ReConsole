use crate::invalid;
use crate::platform::{self, ipc};
use reconsole_protocol::{
    Input, MAX_REPLY, MAX_REQUEST, SSH_HELLO, read_frame, valid_name, write_frame,
};
use serde_json::{Value, json};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
#[path = "client/windows.rs"]
mod console;
#[cfg(target_os = "linux")]
#[path = "client/linux.rs"]
mod console;
use console::{ConsoleMode, DEFAULT_REMOTE, system_ssh};
pub(super) use console::{console_size, copy_output, local_input};

type Size = (u16, u16);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Call,
    Attach,
    Subscription,
}

impl Mode {
    fn for_request(request: &Value) -> Self {
        match request["op"].as_str() {
            Some("attach" | "attach_for" | "open" | "run" | "recent.run" | "profile.run") => {
                Self::Attach
            }
            Some("watch" | "observe") => Self::Subscription,
            _ => Self::Call,
        }
    }
}

fn check_service(service: &str) -> io::Result<()> {
    if !valid_name(service) {
        return Err(invalid("invalid service name"));
    }
    Ok(())
}

pub(super) struct Ssh<'a> {
    pub host: &'a str,
    pub remote: Option<&'a str>,
    pub config: Option<&'a str>,
    pub client: Option<&'a str>,
}

fn client_identity(name: Option<&str>) -> Value {
    let hostname;
    let name = match name {
        Some(name) => name,
        None => {
            #[cfg(windows)]
            let host = std::env::var("COMPUTERNAME");
            #[cfg(target_os = "linux")]
            let host = std::fs::read_to_string("/proc/sys/kernel/hostname");
            hostname = host.unwrap_or_default();
            hostname
                .trim()
                .split('.')
                .next()
                .filter(|s| valid_name(s))
                .unwrap_or("client")
        }
    };
    json!({"name":name,"app":"reconsole","platform":std::env::consts::OS})
}

pub(super) fn call(service: &str, ssh: Option<&Ssh<'_>>, mut request: Value) -> io::Result<Value> {
    check_service(service)?;
    if let Some(ssh) = ssh {
        request["client"] = client_identity(ssh.client);
    }
    let mode = Mode::for_request(&request);
    let size = if mode == Mode::Attach && io::stdin().is_terminal() && io::stdout().is_terminal() {
        console_size()
    } else {
        None
    };
    if let Some((cols, rows)) = size {
        let object = request.as_object_mut().unwrap();
        object.entry("cols").or_insert(cols.into());
        object.entry("rows").or_insert(rows.into());
    }
    let bytes = serde_json::to_vec(&request)?;
    if bytes.len() > MAX_REQUEST {
        return Err(invalid("request exceeds 65536 bytes"));
    }
    if let Some(ssh) = ssh {
        let mut child = ssh_command(
            ssh.host,
            ssh.remote.unwrap_or(DEFAULT_REMOTE),
            service,
            ssh.config,
        )?
        .spawn()?;
        let result = exchange(
            child.stdout.take().unwrap(),
            child.stdin.take().unwrap(),
            &bytes,
            mode,
            size,
        );
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait();
        let value = result?;
        let status = status?;
        if !status.success() {
            return Err(io::Error::other(format!("SSH exited with {status}")));
        }
        Ok(value)
    } else {
        let pipe = ipc::connect(service).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                io::Error::new(error.kind(), format!(
                    "service '{service}' is not running. Start it with: reconsole --service {service} service start"
                ))
            } else {
                error
            }
        })?;
        exchange(pipe.try_clone()?, pipe, &bytes, mode, size)
    }
}

// Only an explicit service response, never a disconnected transport, signals
// that it is safe to suggest launching the program again.
#[derive(Debug)]
pub(super) struct SessionExited(String);

impl std::fmt::Display for SessionExited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SessionExited {}

fn begin(mut reader: impl Read, mut writer: impl Write, request: &[u8]) -> io::Result<Value> {
    write_frame(&mut writer, request)?;
    let mut response: Value = serde_json::from_slice(&read_frame(&mut reader, MAX_REPLY)?)?;
    if let Some(message) = response["error"].as_str() {
        let message = message.replace(char::is_control, " ");
        if response["code"] == "session_exited" {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                SessionExited(message),
            ));
        }
        return Err(io::Error::other(message));
    }
    let Some(result) = response.get_mut("ok") else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid service reply",
        ));
    };
    Ok(result.take())
}

fn exchange(
    mut reader: impl Read + Send + 'static,
    mut writer: impl Write + Send + 'static,
    request: &[u8],
    mode: Mode,
    size: Option<Size>,
) -> io::Result<Value> {
    let result = begin(&mut reader, &mut writer, request)?;
    if mode == Mode::Subscription {
        let mut output = io::stdout().lock();
        loop {
            writeln!(
                output,
                "{}",
                reconsole_protocol::watch::read_event(&mut reader)?
            )?;
            output.flush()?;
        }
    }
    if mode == Mode::Call {
        return Ok(result);
    }
    interactive(|| relay(reader, writer, false, size))?;
    Ok(Value::Null)
}

pub(super) fn interactive(relay: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    // Block termination before changing termios. Worker threads inherit the
    // mask; restoring it must be the last step, *after* both terminal guards.
    #[cfg(target_os = "linux")]
    let _signals = console::Signals::block()?;
    let _input = ConsoleMode::input()?;
    let output = ConsoleMode::output()?;
    let result = relay();
    // The application may remain in its alternate page after we detach.
    // Never append cleanup bytes to redirected output or the SSH bridge.
    if output.is_some() {
        let mut out = io::stdout().lock();
        let _ = out.write_all(
            b"\x1b[?1049l\x1b[?1;9;1000;1002;1003;1004;1005;1006;1015;1016;2004l\x1b>\x1b[20l\x1b[0m\x1b[?7;25h",
        );
        let _ = out.flush();
    }
    result
}

fn valid_target(target: &str) -> bool {
    let host = if let Some((user, host)) = target.split_once('@') {
        if user.is_empty() || !user.bytes().all(safe_character) {
            return false;
        }
        host
    } else {
        target
    };
    !target.starts_with('-')
        && !host.is_empty()
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|b| safe_character(b) || matches!(b, b':' | b'[' | b']'))
}

fn safe_character(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

fn valid_remote(path: &str) -> bool {
    let component = |s: &str| !s.is_empty() && !s.ends_with('.') && s.bytes().all(safe_character);
    if path == "reconsole" || path.eq_ignore_ascii_case("reconsole.exe") {
        return true;
    }
    if let Some(absolute) = path.strip_prefix('/') {
        let mut parts = absolute.rsplit('/');
        return parts.next() == Some("reconsole") && parts.all(component);
    }
    let [drive, b':', b'/' | b'\\', ..] = path.as_bytes() else {
        return false;
    };
    let mut parts = path[3..].rsplit(['/', '\\']);
    drive.is_ascii_alphabetic()
        && parts
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("reconsole.exe"))
        && parts.all(component)
}

fn ssh_command(
    host: &str,
    remote: &str,
    service: &str,
    config: Option<&str>,
) -> io::Result<Command> {
    check_service(service)?;
    if !valid_target(host) {
        return Err(invalid("expected SSH host or user@host"));
    }
    // OpenSSH transmits a shell command, not an argv. Only the validated service
    // identifier and executable belong there. All RPC arguments travel on stdin.
    if !valid_remote(remote) {
        return Err(invalid(
            "expected reconsole, reconsole.exe, or an absolute path to either without spaces or shell metacharacters",
        ));
    }
    let mut ssh = Command::new(system_ssh()?);
    ssh.args([
        "-T",
        "-a",
        "-x",
        "-e",
        "none",
        "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes",
        "-oTunnel=no",
        "-oPermitLocalCommand=no",
        "-oControlPath=none",
        "-oServerAliveInterval=15",
        "-oServerAliveCountMax=3",
    ]);
    // OpenSSH prompts on the controlling terminal, never on the RPC pipes.
    // Keep unattended invocations non-interactive even with an askpass helper.
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        ssh.arg("-oBatchMode=yes");
    }
    if let Some(config) = config {
        ssh.args(["-F", config]);
    }
    ssh.args(["--", host]);
    if !remote.starts_with('/') && remote.contains('/') {
        ssh.arg(remote.replace('/', "\\"));
    } else {
        ssh.arg(remote);
    }
    ssh.args(["bridge", service])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    Ok(ssh)
}

fn connect_or_wake<T>(
    mut connect: impl FnMut() -> io::Result<T>,
    launch: impl FnOnce() -> io::Result<()>,
) -> io::Result<T> {
    match connect() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => launch()?,
        result => return result,
    }
    // Another bridge's manager may have won the lease. Wait for the verified
    // endpoint, never a particular PID, and never retry a rejected handshake.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match connect() {
            Err(e) if e.kind() == io::ErrorKind::NotFound && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

fn bridge_request<W: Write>(
    input: &mut impl Read,
    connect: impl FnOnce() -> io::Result<W>,
) -> io::Result<(W, Mode)> {
    let frame = read_frame(input, MAX_REQUEST)?;
    let request: Value = serde_json::from_slice(&frame)?;
    crate::check_ssh_request(&request)?;
    let mode = Mode::for_request(&request);
    // Validate before any cold start. Once connected, never retry a write:
    // the manager may already have acted even if the reply is lost.
    let mut pipe = connect()?;
    write_frame(&mut pipe, SSH_HELLO)?;
    write_frame(&mut pipe, &frame)?;
    Ok((pipe, mode))
}

/// The SSH bridge never forwards a local-owner request, even on loopback.
pub fn bridge(service: &str) -> io::Result<()> {
    check_service(service)?;
    if io::stdin().is_terminal() || io::stdout().is_terminal() {
        return Err(invalid("bridge requires binary stdin and stdout (ssh -T)"));
    }
    let mut out = io::stdout();
    let connect = || {
        connect_or_wake(
            || platform::connect_bridge(service),
            || platform::launch_on_demand(service),
        )
    };
    let result = bridge_request(&mut io::stdin(), connect).and_then(|(mut pipe, mode)| {
        let response = read_frame(&mut pipe, MAX_REPLY)?;
        Ok((pipe, response, mode))
    });
    let (mut pipe, response, mode) = match result {
        Ok(reply) => reply,
        Err(error) => {
            let reply = json!({"error":error.to_string()});
            return write_frame(&mut out, &serde_json::to_vec(&reply)?);
        }
    };
    write_frame(&mut out, &response)?;
    if serde_json::from_slice::<Value>(&response)?
        .get("ok")
        .is_none()
    {
        return Ok(());
    }
    match mode {
        Mode::Call => Ok(()),
        Mode::Attach => relay(pipe.try_clone()?, pipe, true, None),
        Mode::Subscription => forward_frames(&mut pipe, &mut out),
    }
}

// Read only the service side. SSH stdin has no meaning after a subscription, not
// even an empty detach or resize frame. EOF between frames is a clean close.
fn forward_frames(input: impl Read, out: &mut impl Write) -> io::Result<()> {
    let mut reader = io::BufReader::new(input);
    while !reader.fill_buf()?.is_empty() {
        let frame = read_frame(&mut reader, MAX_REPLY)?;
        write_frame(out, &frame)?;
    }
    Ok(())
}

fn relay(
    mut reader: impl Read + Send + 'static,
    writer: impl Write + Send + 'static,
    bridge: bool,
    mut size: Option<Size>,
) -> io::Result<()> {
    // Both programs are single-use. Never join a thread blocked on stdin when
    // the peer closes its stream. On detach, drain output until the peer closes.
    enum Event {
        Input(io::Result<()>),
        Output(io::Result<()>),
    }
    // A newly opened PTY can initially report 0x0. Leave the service's grid
    // untouched until the first real size, then follow the terminal as usual.
    let mut resize =
        size.is_some() || (!bridge && io::stdin().is_terminal() && io::stdout().is_terminal());
    let (done, events) = mpsc::channel();
    let output_done = done.clone();
    thread::Builder::new().spawn(move || {
        let _ = output_done.send(Event::Output(copy_output(|buf| reader.read(buf))));
    })?;
    let writer = Arc::new(Mutex::new(writer));
    let input = Arc::clone(&writer);
    thread::Builder::new().spawn(move || {
        let result = copy_input(bridge, |frame| {
            write_frame(&mut *input.lock().unwrap(), frame)
        });
        let _ = done.send(Event::Input(result));
    })?;
    loop {
        let event = if resize || (cfg!(target_os = "linux") && !bridge) {
            match events.recv_timeout(Duration::from_millis(100)) {
                Ok(event) => event,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("stream closed"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    #[cfg(target_os = "linux")]
                    console::Signals::check()?;
                    if resize
                        && let Some(current @ (cols, rows)) = console_size()
                        && Some(current) != size
                        && let Ok(mut stream) = writer.try_lock()
                    {
                        let [cl, ch] = cols.to_le_bytes();
                        let [rl, rh] = rows.to_le_bytes();
                        write_frame(&mut *stream, &[1, cl, ch, rl, rh])?;
                        size = Some(current);
                    }
                    continue;
                }
            }
        } else {
            events.recv().map_err(io::Error::other)?
        };
        match event {
            Event::Input(result) => {
                result?;
                write_frame(&mut *writer.lock().unwrap(), &[])?;
                resize = false;
            }
            Event::Output(result) => return result,
        }
    }
}

fn copy_input(bridge: bool, send: impl Fn(&[u8]) -> io::Result<()>) -> io::Result<()> {
    if bridge {
        let mut input = io::stdin().lock();
        loop {
            let frame = read_frame(&mut input, MAX_REQUEST)?;
            if Input::decode(&frame)? == Input::Detach {
                return Ok(());
            }
            send(&frame)?;
        }
    }
    local_input(true, send)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observation_preserves_heartbeats_and_stops_only_at_a_frame_boundary() {
        let req = json!({"op":"observe","name":"work","pid":123});
        assert!(Mode::for_request(&req) == Mode::Subscription);
        let mut input = Vec::new();
        write_frame(&mut input, br#"{"text":"line 1"}"#).unwrap();
        write_frame(&mut input, &[]).unwrap();
        write_frame(&mut input, br#"{"text":"line 2"}"#).unwrap();
        write_frame(&mut input, br#"{"error":"session exited"}"#).unwrap();
        let mut out = Vec::new();
        forward_frames(&input[..], &mut out).unwrap();
        assert_eq!(out, input);
        input.pop();
        assert_eq!(
            forward_frames(&input[..], &mut io::sink())
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        let oversized = ((MAX_REPLY + 1) as u32).to_le_bytes();
        assert_eq!(
            forward_frames(&oversized[..], &mut io::sink())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn only_confirmed_exits_offer_a_scoped_recovery_command() {
        use clap::Parser;
        let error = |response: &[u8]| {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, response).unwrap();
            begin(&bytes[..], io::sink(), b"{}").unwrap_err()
        };
        let exited = br#"{"error":"session 'work' has exited","code":"session_exited"}"#;
        let cli = crate::Cli::try_parse_from(["reconsole", "attach", "work"]).unwrap();
        let hint = crate::display::request_error(&cli, error(exited)).to_string();
        assert!(hint.contains("has exited") && hint.contains("reconsole open work"));
        for other in [
            error(br#"{"error":"host exited unexpectedly"}"#),
            io::ErrorKind::NotConnected.into(),
        ] {
            let message = crate::display::request_error(&cli, other).to_string();
            assert!(!message.contains("open work"));
        }
        let cli = crate::Cli::try_parse_from([
            "reconsole",
            "--service",
            "dev",
            "--ssh",
            "me@host",
            "--remote",
            "D:/reconsole.exe",
            "--ssh-config",
            "my config",
            "--client",
            "Laptop_1",
            "detach",
            "work",
        ])
        .unwrap();
        let hint = crate::display::request_error(&cli, error(exited)).to_string();
        assert!(hint.contains("Nothing to detach"));
        assert!(
            hint.contains(
                r#"reconsole --service dev --ssh me@host --remote D:/reconsole.exe --ssh-config "my config" --client Laptop_1 start work"#
            )
        );
    }

    #[test]
    fn only_a_missing_endpoint_can_trigger_a_cold_start() {
        use io::ErrorKind::*;
        for kind in [ConnectionRefused, PermissionDenied, TimedOut, UnexpectedEof] {
            let result = connect_or_wake::<()>(|| Err(kind.into()), || panic!("unexpected wake"));
            assert_eq!(result.unwrap_err().kind(), kind);

            let mut attempts = [NotFound, kind].into_iter();
            let result = connect_or_wake::<()>(|| Err(attempts.next().unwrap().into()), || Ok(()));
            assert_eq!(result.unwrap_err().kind(), kind);
        }
        let mut attempts = [Err(NotFound.into()), Ok(42)].into_iter();
        let mut launched = false;
        let connected = connect_or_wake(
            || attempts.next().unwrap(),
            || {
                launched = true;
                Ok(())
            },
        );
        assert!(launched);
        assert_eq!(connected.unwrap(), 42);
        assert_eq!(
            connect_or_wake(|| Ok(7), || panic!("already running")).unwrap(),
            7
        );
    }

    #[test]
    fn invalid_ssh_request_cannot_wake_the_manager() {
        for frame in [
            &br#"{"op":"stop"}"#[..],
            br#"{"op":"stop","client":{"name":"x","app":"test","platform":"linux"}}"#,
            br#"{"op":"status","client":{"name":"x","app":"test","platform":"linux"}}"#,
            br#"{"op":"clients","client":{"name":"x","app":"test","platform":"linux"}}"#,
            br#"{"client":{"name":"x","app":"test","platform":"linux"}}"#,
            br#"{"op":"list","client":{"name":"x","app":"test"}}"#,
            br#"{"op":"attach","client":{"name":"x.y","app":"test","platform":"linux"}}"#,
            SSH_HELLO,
        ] {
            let mut input = Vec::new();
            write_frame(&mut input, frame).unwrap();
            assert!(
                bridge_request::<Vec<u8>>(&mut &input[..], || panic!("unexpected wake")).is_err()
            );
        }
    }

    #[test]
    fn bridge_marks_one_exact_request_and_leaves_stream_input_unread() {
        for (op, mode) in [
            ("list", Mode::Call),
            ("ssh.install_key", Mode::Call),
            ("watch", Mode::Subscription),
            ("profile.run", Mode::Attach),
        ] {
            let client = client_identity(Some("Laptop_1"));
            let frame = format!(r#"{{ "op":"{op}", "client":{client} }}"#);
            let mut input = Vec::new();
            write_frame(&mut input, frame.as_bytes()).unwrap();
            let trailing = b"\0\xff\x1d";
            write_frame(&mut input, trailing).unwrap();
            let mut input = &input[..];
            let (output, actual) = bridge_request(&mut input, || Ok(Vec::new())).unwrap();
            assert!(mode == actual);
            let mut output = &output[..];
            assert_eq!(read_frame(&mut output, MAX_REQUEST).unwrap(), SSH_HELLO);
            assert_eq!(
                read_frame(&mut output, MAX_REQUEST).unwrap(),
                frame.as_bytes()
            );
            assert!(output.is_empty());
            assert_eq!(read_frame(&mut input, MAX_REQUEST).unwrap(), trailing);
        }
    }

    #[test]
    fn remote_executable_is_one_unquoted_shell_token() {
        assert!(valid_remote("reconsole"));
        assert!(valid_remote("/usr/local/bin/reconsole"));
        assert!(valid_remote("/home/me/.local/bin/reconsole"));
        assert!(valid_remote("reconsole.exe"));
        assert!(valid_remote("D:/ReConsole/target/release/reconsole.exe"));
        assert!(valid_remote(r"C:\Tools\reconsole.exe"));
        for path in [
            "reconsole --flag",
            "/tmp/bin/reconsole;id",
            "/tmp/$(id)/reconsole",
            "~/bin/reconsole",
            "../bin/reconsole",
            "/tmp/../reconsole",
            "/tmp/./reconsole",
            "//tmp/reconsole",
            "/tmp\\bin/reconsole",
            "/tmp/\n/reconsole",
            "/tmp/other",
            "/tmp/reconsole.exe",
            "C:reconsole.exe",
            "reconsole.exe & whoami",
            "C:/%PATH%/reconsole.exe",
            "C:/a!b/reconsole.exe",
            "C:/../reconsole.exe",
            "C:/other.exe",
            "C:/a\nb/reconsole.exe",
            r"\\server\bin\reconsole.exe",
        ] {
            assert!(!valid_remote(path), "{path:?}");
        }
    }

    #[test]
    fn remote_platform_controls_separators_and_only_bridge_arguments_are_sent() {
        for (path, program) in [
            (
                "/home/me/.local/bin/reconsole",
                "/home/me/.local/bin/reconsole",
            ),
            ("D:/tools/reconsole.exe", r"D:\tools\reconsole.exe"),
            ("reconsole", "reconsole"),
            ("reconsole.exe", "reconsole.exe"),
        ] {
            let ssh = ssh_command("me@host", path, "dev", Some("my config")).unwrap();
            let args: Vec<_> = ssh.get_args().map(|a| a.to_str().unwrap()).collect();
            assert!(args.contains(&"-T"));
            assert!(args.contains(&"-oStrictHostKeyChecking=yes"));
            assert!(args.ends_with(&[
                "-F",
                "my config",
                "--",
                "me@host",
                program,
                "bridge",
                "dev"
            ]));
        }
        assert!(ssh_command("host", "reconsole", "dev;id", None).is_err());
    }

    #[test]
    fn ssh_target_cannot_supply_options_or_credentials() {
        assert!(valid_target("demo@dev-host"));
        assert!(valid_target("::1"));
        for target in [
            "-v",
            "user@-o",
            "a@b@c",
            "name:password@host",
            "host & whoami",
            "name@",
        ] {
            assert!(!valid_target(target), "{target:?}");
        }
    }
}
