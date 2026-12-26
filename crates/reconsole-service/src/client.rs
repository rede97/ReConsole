use crate::invalid;
use crate::platform::{account, device::Identity, ipc};
use reconsole_protocol::device;
use reconsole_protocol::{Input, MAX_REPLY, MAX_REQUEST, read_frame, valid_name, write_frame};
use serde_json::{Value, json};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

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

pub fn call(
    service: &str,
    ssh: Option<&str>,
    remote: Option<&str>,
    config: Option<&str>,
    device_path: Option<&str>,
    mut request: Value,
) -> io::Result<Value> {
    check_service(service)?;
    if ssh.is_none() && (remote.is_some() || config.is_some()) {
        return Err(invalid("--remote and --ssh-config require --ssh"));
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
    let enroll = request["op"] == "pair.submit";
    let identity = device_path
        .map(|path| Identity::open(path.as_ref(), service, enroll))
        .transpose()?;
    let auth = identity.as_ref().map(|key| (service, key));
    let response = if let Some(host) = ssh {
        let mut child =
            ssh_command(host, remote.unwrap_or(DEFAULT_REMOTE), service, config)?.spawn()?;
        let result = exchange(
            child.stdout.take().unwrap(),
            child.stdin.take().unwrap(),
            &bytes,
            mode,
            size,
            auth,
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
        value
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
        exchange(pipe.try_clone()?, pipe, &bytes, mode, size, auth)?
    };
    if let Some(key) = identity {
        key.persist()?;
    }
    Ok(response)
}

fn device_challenge(frame: &[u8]) -> io::Result<&[u8; 32]> {
    // A v1 JSON denial can be exactly 32 bytes, just like a nonce. Don't
    // sign the error and then report the resulting EOF as a transport fault.
    if frame.first() == Some(&b'{')
        && let Ok(reply) = serde_json::from_slice::<Value>(frame)
        && let Some(error) = reply["error"].as_str()
    {
        return Err(io::Error::other(error.replace(char::is_control, " ")));
    }
    frame
        .try_into()
        .map_err(|_| invalid("device handshake rejected; check --allow-ssh"))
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

fn begin(
    mut reader: impl Read,
    mut writer: impl Write,
    request: &[u8],
    auth: Option<(&str, &Identity)>,
) -> io::Result<Value> {
    let mut confirmation = None;
    if let Some((service, key)) = auth {
        write_frame(&mut writer, device::HELLO)?;
        let mut nonce = read_frame(&mut reader, MAX_REPLY)?;
        if let Some(bytes) = nonce.strip_prefix(device::WAKE) {
            let challenge = bytes
                .try_into()
                .map_err(|_| invalid("invalid launch challenge"))?;
            write_frame(
                &mut writer,
                &key.sign(&device::wake_scope(service), challenge, request),
            )?;
            nonce = read_frame(&mut reader, MAX_REPLY)?;
        }
        let packet = key.sign(service, device_challenge(&nonce)?, request);
        // Derive the displayed fingerprint from our own signing key, not
        // from a name or fingerprint asserted by the remote endpoint.
        confirmation = Some((
            device::confirmation(&packet),
            <[u8; 32]>::try_from(&packet[..32]).unwrap(),
        ));
        write_frame(&mut writer, &packet)?;
    } else {
        write_frame(&mut writer, request)?;
    }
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
    if result.get("pending").is_some()
        && let Some((check, public)) = confirmation
    {
        result["confirmation"] = json!(check);
        result["fingerprint"] = json!(device::fingerprint(&public));
    }
    Ok(result.take())
}

fn exchange(
    mut reader: impl Read + Send + 'static,
    mut writer: impl Write + Send + 'static,
    request: &[u8],
    mode: Mode,
    size: Option<Size>,
    auth: Option<(&str, &Identity)>,
) -> io::Result<Value> {
    let result = begin(&mut reader, &mut writer, request, auth)?;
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
        let _ = out.write_all(b"\x1b[?1049l\x1b[?1;1000;1002;1003;1004;1006;2004l\x1b[0m\x1b[?25h");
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
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes",
        "-oTunnel=no",
        "-oPermitLocalCommand=no",
        "-oControlPath=none",
        "-oServerAliveInterval=15",
        "-oServerAliveCountMax=3",
    ]);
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

fn upstream(service: &str, out: &mut impl Write) -> io::Result<ipc::Stream> {
    use crate::devices::{self, Devices};
    match crate::connect_bridge(service) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && account::on_demand(service)? => {}
        result => return result,
    }

    // Don't let a HELLO or even a valid but out-of-scope device boot
    // a persistent process. The manager independently checks a fresh proof.
    let challenge = devices::random::<32>()?;
    write_frame(out, &[device::WAKE, &challenge].concat())?;
    let packet = read_frame(&mut io::stdin(), MAX_REQUEST + device::HEADER)?;
    let (public, request) = device::verify(&device::wake_scope(service), &challenge, &packet)?;
    let grants = Devices::load(&account::directory(service)?)?;
    grants
        .grant(&public)?
        .authorize(&serde_json::from_slice(request)?)?;
    crate::wake(service)
}

/// The SSH bridge never forwards a local-owner request, even on loopback.
pub fn bridge(service: &str) -> io::Result<()> {
    check_service(service)?;
    if io::stdin().is_terminal() || io::stdout().is_terminal() {
        return Err(invalid("bridge requires binary stdin and stdout (ssh -T)"));
    }
    if read_frame(&mut io::stdin(), MAX_REQUEST)? != device::HELLO {
        return Err(invalid("expected a device handshake"));
    }
    let mut out = io::stdout();
    let upstream = (|| -> io::Result<_> {
        let mut pipe = upstream(service, &mut out)?;
        write_frame(&mut pipe, device::HELLO)?;
        let challenge = read_frame(&mut pipe, MAX_REPLY)?;
        write_frame(&mut out, device_challenge(&challenge)?)?;
        let packet = read_frame(&mut io::stdin(), MAX_REQUEST + device::HEADER)?;
        let request = packet
            .get(device::HEADER..)
            .ok_or_else(|| invalid("invalid proof"))?;
        let mode = Mode::for_request(&serde_json::from_slice(request)?);
        write_frame(&mut pipe, &packet)?;
        let response = read_frame(&mut pipe, MAX_REPLY)?;
        Ok((pipe, response, mode))
    })();
    let (mut pipe, response, mode) = match upstream {
        Ok(pair) => pair,
        Err(error) => {
            return write_frame(
                &mut out,
                &serde_json::to_vec(
                    &json!({"stage":"device-handshake","error": error.to_string()}),
                )?,
            );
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

// Read only the service side. SSH stdin has no meaning after the proof, not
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
            begin(&bytes[..], io::sink(), b"{}", None).unwrap_err()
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
            "--device",
            "phone.key",
            "detach",
            "work",
        ])
        .unwrap();
        let hint = crate::display::request_error(&cli, error(exited)).to_string();
        assert!(hint.contains("Nothing to detach") && hint.contains("manage"));
        assert!(
            hint.contains(
                r#"reconsole --service dev --ssh me@host --remote D:/reconsole.exe --ssh-config "my config" --device phone.key start work"#
            )
        );
    }

    #[test]
    fn denial_the_size_of_a_nonce_is_not_signed() {
        let denied = br#"{"error":"device access denied"}"#;
        assert_eq!(
            device_challenge(denied).unwrap_err().to_string(),
            "device access denied"
        );
        let mut nonce = [0xff; 32];
        nonce[0] = b'{';
        assert_eq!(device_challenge(&nonce).unwrap(), &nonce);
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
