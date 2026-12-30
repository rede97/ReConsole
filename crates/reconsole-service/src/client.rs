use crate::platform::{self, ipc};
use crate::{check_ssh_request, invalid, read_ssh_hello, read_ssh_request, reject};
use reconsole_protocol::{
    Input, MAX_REPLY, MAX_REQUEST, SSH_HELLO, ZSTD_FRAME_FLAG, ZSTD_FRAME_MIN, hello, read_frame,
    valid_name, write_frame,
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
    Status,
}

impl Mode {
    fn for_request(request: &Value) -> Self {
        match request["op"].as_str() {
            Some("attach" | "attach_for" | "open" | "run" | "recent.run" | "profile.run") => {
                Self::Attach
            }
            Some("watch" | "observe") => Self::Subscription,
            Some("status.watch") => Self::Status,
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
        let mut reader = child.stdout.take().unwrap();
        let mut writer = child.stdin.take().unwrap();
        let result = ssh_handshake(&mut reader, &mut writer, ssh.client, &request)
            .and_then(|()| exchange(reader, writer, &bytes, mode, size));
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait();
        if let (Err(error), Ok(status)) = (&result, &status)
            && status.code() == Some(255)
            && matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
            )
        {
            return Err(io::Error::other("SSH connection failed"));
        }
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

fn parse_hello(frame: &[u8]) -> Result<hello::Negotiated, hello::Error> {
    let reply = serde_json::from_slice(frame).map_err(|_| hello::Error::Invalid)?;
    hello::negotiate(&reply)
}

fn ssh_handshake(
    reader: &mut impl Read,
    writer: &mut impl Write,
    name: Option<&str>,
    request: &Value,
) -> io::Result<()> {
    let greeting = hello::request(client_identity(name))?;
    write_frame(writer, &serde_json::to_vec(&greeting)?)?;
    let reply = read_frame(reader, hello::MAX_HELLO).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => io::Error::new(e.kind(), hello::Error::Legacy),
        io::ErrorKind::InvalidData => io::Error::new(e.kind(), hello::Error::Invalid),
        _ => e,
    })?;
    let mut manager =
        parse_hello(&reply).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    manager.capabilities.observe &= manager.platform == "windows";
    check_ssh_request(request, manager.capabilities)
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
    if mode == Mode::Status {
        use reconsole_protocol::status;
        if result != true {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid status acknowledgement",
            ));
        }
        let mut output = io::stdout().lock();
        loop {
            let snapshot = status::read_event(&mut reader)?;
            output.write_all(&status::encode(&snapshot)?)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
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

// Only the manager on this pipe can grant capabilities. In particular, a
// legacy ACK or a success for another major must never reach SSH as success.
fn bridge_hello<P: Read + Write>(
    input: &mut impl Read,
    connect: impl FnOnce() -> io::Result<P>,
) -> Result<(P, Vec<u8>, hello::Features), Value> {
    let greeting = read_ssh_hello(input)?;
    let unavailable =
        |_| json!({"error":"ReConsole manager unavailable","code":"manager_unavailable"});
    let mut pipe = connect().map_err(unavailable)?;
    write_frame(&mut pipe, SSH_HELLO).map_err(unavailable)?;
    write_frame(&mut pipe, &greeting.frame).map_err(unavailable)?;
    let reply = read_frame(&mut pipe, hello::MAX_HELLO).map_err(unavailable)?;
    match parse_hello(&reply) {
        Ok(manager)
            if manager
                .capabilities
                .is_subset_of(greeting.offer.selected(&manager.platform)) =>
        {
            Ok((pipe, reply, manager.capabilities))
        }
        Err(hello::Error::Incompatible(version)) => {
            let mut refusal = hello::rejection("protocol_mismatch");
            refusal["protocol"] = json!({"major":version.major,"minor":version.minor});
            Err(refusal)
        }
        _ => Err(json!({"error":"Invalid ReConsole manager handshake; upgrade the service"})),
    }
}

// Native page JSON plus the manager's {"ok":...} envelope.
const MAX_HISTORY_REPLY: usize = (4 << 20) + 7;

fn bridge_request<P: Read + Write>(
    input: &mut impl Read,
    out: &mut impl Write,
    connect: impl FnOnce() -> io::Result<P>,
) -> io::Result<Option<(P, Mode, bool)>> {
    let (mut pipe, greeting, features) = match bridge_hello(input, connect) {
        Ok(accepted) => accepted,
        Err(reply) => return reject(out, reply),
    };
    write_frame(out, &greeting)?;
    let (frame, request) = match read_ssh_request(input, features) {
        Ok(request) => request,
        // A client may close here if a required capability was unavailable.
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return reject(out, json!({"error":e.to_string()})),
    };
    let mode = Mode::for_request(&request);
    let accept_zstd = request["accept_zstd"] == true;
    let limit = if request["op"] == "history.page" {
        MAX_HISTORY_REPLY
    } else {
        MAX_REPLY
    };
    // Never retry: the manager may already have acted if the reply is lost.
    let result = write_frame(&mut pipe, &frame).and_then(|()| read_frame(&mut pipe, limit));
    let response = match result {
        Ok(response) => response,
        Err(e) => return reject(out, json!({"error":e.to_string()})),
    };
    // All stream handshakes (including a first-frame refusal) stay plain.
    FrameEncoder::default().write(out, &response, mode == Mode::Call && accept_zstd)?;
    if mode != Mode::Call
        && serde_json::from_slice::<Value>(&response)?
            .get("ok")
            .is_none()
    {
        return Ok(None);
    }
    Ok(Some((pipe, mode, accept_zstd)))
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
    let Some((pipe, mode, accept_zstd)) = bridge_request(&mut io::stdin(), &mut out, connect)?
    else {
        return Ok(());
    };
    match mode {
        Mode::Call => Ok(()),
        Mode::Attach => relay(pipe.try_clone()?, pipe, true, None),
        Mode::Subscription => forward_frames(pipe, &mut out, MAX_REPLY, accept_zstd),
        Mode::Status => {
            // A channel can close its input while stdout is blocked or still open.
            // The bridge is a single-use process: drop both IPC handles on either EOF.
            let (done, events) = mpsc::channel();
            let closed = done.clone();
            thread::Builder::new().spawn(move || {
                let _ = io::stdin().read(&mut [0]);
                let _ = closed.send(Ok(()));
            })?;
            thread::Builder::new().spawn(move || {
                let result = forward_frames(
                    pipe,
                    &mut io::stdout(),
                    reconsole_protocol::status::MAX_FRAME,
                    false,
                );
                let _ = done.send(result);
            })?;
            events.recv().map_err(io::Error::other)?
        }
    }
}

// Only the SSH bridge encodes manager frames. Reuse the scratch space and
// context across events, but start a new, independent Zstd frame every time.
#[derive(Default)]
struct FrameEncoder {
    compressor: Option<zstd::bulk::Compressor<'static>>,
    encoded: Vec<u8>,
}

impl FrameEncoder {
    fn write(&mut self, out: &mut impl Write, body: &[u8], accept_zstd: bool) -> io::Result<()> {
        if !accept_zstd || body.len() < ZSTD_FRAME_MIN {
            return write_frame(out, body);
        }
        let compressor = match &mut self.compressor {
            Some(compressor) => compressor,
            slot @ None => {
                let mut compressor = zstd::bulk::Compressor::new(1)?;
                compressor.window_log(20)?;
                compressor.include_checksum(true)?;
                slot.insert(compressor)
            }
        };
        // read_frame already bounded the body by this operation's reply limit.
        self.encoded.clear();
        self.encoded
            .try_reserve_exact(zstd::compress_bound(body.len()))
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        compressor.compress_to_buffer(body, &mut self.encoded)?;
        let size = 4 + self.encoded.len();
        if size >= body.len() {
            return write_frame(out, body);
        }
        out.write_all(&(ZSTD_FRAME_FLAG | size as u32).to_le_bytes())?;
        out.write_all(&(body.len() as u32).to_le_bytes())?;
        out.write_all(&self.encoded)?;
        out.flush()
    }
}

// Read only the service side. SSH stdin has no meaning after a subscription, not
// even an empty detach or resize frame. EOF between frames is a clean close.
fn forward_frames(
    input: impl Read,
    out: &mut impl Write,
    limit: usize,
    accept_zstd: bool,
) -> io::Result<()> {
    let mut reader = io::BufReader::new(input);
    let mut encoder = FrameEncoder::default();
    while !reader.fill_buf()?.is_empty() {
        let frame = read_frame(&mut reader, limit)?;
        encoder.write(out, &frame, accept_zstd)?;
    }
    Ok(())
}

// The attach ACK has already been flushed. The remaining stream is binary:
// a newline in VT or Zstd must not split a ready chunk into two stdout writes.
fn bridge_output(mut input: impl Read) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    use std::os::fd::AsFd;
    #[cfg(windows)]
    use std::os::windows::io::AsHandle;

    #[cfg(windows)]
    let handle = io::stdout().as_handle().try_clone_to_owned()?;
    #[cfg(target_os = "linux")]
    let handle = io::stdout().as_fd().try_clone_to_owned()?;
    let mut out = std::fs::File::from(handle);
    let mut buf = [0; crate::OUTPUT_CHUNK];
    loop {
        match input.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => out.write_all(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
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
        let result = if bridge {
            bridge_output(reader)
        } else {
            copy_output(|buf| reader.read(buf))
        };
        let _ = output_done.send(Event::Output(result));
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
    use crate::test_wire::{Wire, json_frame};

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
        forward_frames(&input[..], &mut out, MAX_REPLY, false).unwrap();
        assert_eq!(out, input);
        input.pop();
        assert_eq!(
            forward_frames(&input[..], &mut io::sink(), MAX_REPLY, true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        let oversized = ((MAX_REPLY + 1) as u32).to_le_bytes();
        assert_eq!(
            forward_frames(&oversized[..], &mut io::sink(), MAX_REPLY, true)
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

    fn greeting() -> Value {
        hello::request(client_identity(Some("Laptop_1"))).unwrap()
    }

    fn manager_reply(hello: &Value) -> Value {
        hello::offer(hello).unwrap().reply("8.0.1-rc1", "linux")
    }

    fn expect_compressed(input: &mut &[u8], expected: &[u8]) {
        let length = u32::from_le_bytes(input[..4].try_into().unwrap());
        assert_ne!(length & ZSTD_FRAME_FLAG, 0);
        let size = (length & !ZSTD_FRAME_FLAG) as usize;
        assert!(size > 4 && size < expected.len());
        assert_eq!(input[4..8], (expected.len() as u32).to_le_bytes());
        let frame = &input[8..4 + size];
        assert_eq!(&frame[..4], b"\x28\xb5\x2f\xfd");
        assert_eq!(frame[4] & 7, 4); // checksum, no dictionary ID
        let mut decoder = zstd::Decoder::with_buffer(frame).unwrap().single_frame();
        decoder.window_log_max(20).unwrap();
        let mut decoded = Vec::new();
        decoder.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, expected);
        assert!(decoder.finish().is_empty());
        *input = &input[4 + size..];
    }

    #[test]
    fn bridge_compresses_only_opted_in_large_replies_without_rewriting_json() {
        let hello = greeting();
        let reply = hello::offer(&hello).unwrap().reply("1.0", "windows");
        for op in ["history.page", "list", "snapshot"] {
            for (opt_in, size) in [(false, 4096), (true, 1023), (true, 1024), (true, 1048577)] {
                let mut request = json!({"op":op});
                if opt_in {
                    request["accept_zstd"] = true.into();
                }
                let mut wire =
                    Wire::new(&[hello.to_string().as_bytes(), request.to_string().as_bytes()]);
                let mut body = br#"{ "ok" : [] }"#.to_vec();
                body.resize(size, b' ');
                let manager = Wire::new(&[reply.to_string().as_bytes(), &body]);
                let (pipe, mode, _) =
                    bridge_request(&mut wire.input, &mut wire.output, || Ok(manager))
                        .unwrap()
                        .unwrap();
                assert!(mode == Mode::Call);
                let mut ipc = pipe.output.as_slice();
                assert_eq!(read_frame(&mut ipc, MAX_REQUEST).unwrap(), SSH_HELLO);
                assert_eq!(json_frame(&mut ipc), hello);
                assert_eq!(json_frame(&mut ipc), request);
                assert!(ipc.is_empty());
                let mut out = wire.output.as_slice();
                assert_eq!(json_frame(&mut out), reply);
                if opt_in && size >= 1024 {
                    expect_compressed(&mut out, &body);
                } else {
                    assert_eq!(read_frame(&mut out, MAX_REPLY).unwrap(), body);
                }
                assert!(out.is_empty());
            }
        }
    }

    #[test]
    fn old_manager_or_client_keeps_large_replies_plain() {
        let mut old = greeting();
        old["capabilities"] = json!(["zstd"]);
        let reply = manager_reply(&old).to_string();
        let body = json!({"ok":["entry".repeat(512)]}).to_string();
        for client in [old, greeting()] {
            let mut wire = Wire::new(&[client.to_string().as_bytes(), br#"{"op":"list"}"#]);
            let manager = Wire::new(&[reply.as_bytes(), body.as_bytes()]);
            bridge_request(&mut wire.input, &mut wire.output, || Ok(manager))
                .unwrap()
                .unwrap();
            let mut out = wire.output.as_slice();
            assert_eq!(
                read_frame(&mut out, hello::MAX_HELLO).unwrap(),
                reply.as_bytes()
            );
            assert_eq!(read_frame(&mut out, MAX_REPLY).unwrap(), body.as_bytes());
            assert!(out.is_empty());
        }
    }

    #[test]
    fn oversized_or_already_flagged_manager_page_is_rejected_before_the_body() {
        let hello = greeting();
        let reply = manager_reply(&hello);
        for size in [(4 << 20) + 8, ZSTD_FRAME_FLAG | 128] {
            let mut wire = Wire::new(&[
                hello.to_string().as_bytes(),
                br#"{"op":"history.page","accept_zstd":true}"#,
            ]);
            let mut manager = Wire::new(&[reply.to_string().as_bytes()]);
            manager
                .input
                .get_mut()
                .extend_from_slice(&size.to_le_bytes());
            manager.input.get_mut().extend_from_slice(b"unread");
            assert!(
                bridge_request(&mut wire.input, &mut wire.output, || Ok(&mut manager))
                    .unwrap()
                    .is_none()
            );
            let mut out = wire.output.as_slice();
            assert_eq!(json_frame(&mut out), reply);
            assert!(json_frame(&mut out)["error"].is_string());
            assert!(out.is_empty());
            let mut remaining = Vec::new();
            manager.read_to_end(&mut remaining).unwrap();
            assert_eq!(remaining, b"unread");
        }
    }

    #[test]
    fn incompressible_frames_keep_the_original_length_and_bytes() {
        let mut seed = 42u32;
        let mut bytes = [0; 4096];
        for byte in &mut bytes {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *byte = seed as u8;
        }
        let mut out = Vec::new();
        FrameEncoder::default()
            .write(&mut out, &bytes, true)
            .unwrap();
        assert_eq!(read_frame(&mut out.as_slice(), MAX_REPLY).unwrap(), bytes);
    }

    #[test]
    fn subscribed_events_are_independent_and_never_compress_the_initial_reply() {
        let hello = greeting();
        let reply = hello::offer(&hello).unwrap().reply("1.0", "windows");
        let first = json!({"text":"first".repeat(400)}).to_string();
        let second = json!({"text":"second".repeat(900)}).to_string();
        let small = br#"{"text":"next"}"#;
        for op in ["observe", "watch"] {
            let request = json!({"op":op,"accept_zstd":true}).to_string();
            for ok in [true, false] {
                let mut ack = if ok {
                    json!({"ok":true})
                } else {
                    json!({"error":"busy"})
                }
                .to_string();
                ack.push_str(&" ".repeat(1200));
                let mut wire = Wire::new(&[hello.to_string().as_bytes(), request.as_bytes()]);
                let manager = Wire::new(&[
                    reply.to_string().as_bytes(),
                    ack.as_bytes(),
                    first.as_bytes(),
                    b"",
                    small,
                    second.as_bytes(),
                ]);
                let result =
                    bridge_request(&mut wire.input, &mut wire.output, || Ok(manager)).unwrap();
                if ok {
                    let (pipe, mode, accept_zstd) = result.unwrap();
                    assert!(mode == Mode::Subscription);
                    forward_frames(pipe, &mut wire.output, MAX_REPLY, accept_zstd).unwrap();
                } else {
                    assert!(result.is_none());
                }
                let mut out = wire.output.as_slice();
                assert_eq!(json_frame(&mut out), reply);
                assert_eq!(read_frame(&mut out, MAX_REPLY).unwrap(), ack.as_bytes());
                if ok {
                    expect_compressed(&mut out, first.as_bytes());
                    assert!(read_frame(&mut out, MAX_REPLY).unwrap().is_empty());
                    assert_eq!(read_frame(&mut out, MAX_REPLY).unwrap(), small);
                    expect_compressed(&mut out, second.as_bytes());
                }
                assert!(out.is_empty());
            }
        }
    }

    #[test]
    fn legacy_malformed_or_incompatible_first_frame_cannot_wake_the_manager() {
        let mut incompatible = greeting();
        incompatible["protocol"]["major"] = json!(hello::CURRENT.major + 1);
        let mut bad_name = greeting();
        bad_name["client"]["name"] = json!("x.y");
        let mut premature = greeting();
        premature["compression"] = json!("zstd");
        let mut premature_frame = greeting();
        premature_frame["accept_zstd"] = true.into();
        for frame in [
            json!({"op":"stop"}).to_string(),
            json!({"op":"list","client":client_identity(Some("Laptop_1"))}).to_string(),
            json!({"op":"hello","client":{"name":"x"}}).to_string(),
            bad_name.to_string(),
            premature.to_string(),
            premature_frame.to_string(),
            incompatible.to_string(),
            "x".repeat(hello::MAX_HELLO + 1),
            "ReConsole/ssh/v1".into(),
        ] {
            let mut wire = Wire::new(&[frame.as_bytes(), br#"{"op":"list"}"#]);
            let result = bridge_request::<Wire>(&mut wire.input, &mut wire.output, || {
                panic!("unexpected wake")
            });
            assert!(result.unwrap().is_none());
            let mut out = wire.output.as_slice();
            let reply = json_frame(&mut out);
            let code = if frame == incompatible.to_string() {
                "protocol_mismatch"
            } else {
                "protocol_required"
            };
            assert_eq!(reply, hello::rejection(code));
            assert!(out.is_empty());
        }
    }

    #[test]
    fn bridge_relays_one_greeting_and_one_request_without_consuming_stream_bytes() {
        let hello = greeting();
        let reply = manager_reply(&hello).to_string();
        for (op, mode) in [
            ("list", Mode::Call),
            ("ssh.install_key", Mode::Call),
            ("watch", Mode::Subscription),
            ("status.watch", Mode::Status),
            ("profile.run", Mode::Attach),
        ] {
            let frame = format!(r#"{{ "op":"{op}" }}"#);
            let mut wire = Wire::new(&[hello.to_string().as_bytes(), frame.as_bytes(), b"\0\xff"]);
            let ack = br#"{"ok":true}"#;
            let mut manager = Wire::new(&[reply.as_bytes(), ack]);
            let trailing = b"\x1b[2J\xff";
            manager.input.get_mut().extend_from_slice(trailing);
            let (mut pipe, actual, accept_zstd) =
                bridge_request(&mut wire.input, &mut wire.output, || Ok(manager))
                    .unwrap()
                    .unwrap();
            assert!(mode == actual);
            assert!(!accept_zstd);
            let mut output = pipe.output.as_slice();
            assert_eq!(read_frame(&mut output, MAX_REQUEST).unwrap(), SSH_HELLO);
            assert_eq!(json_frame(&mut output), hello);
            assert_eq!(
                read_frame(&mut output, MAX_REQUEST).unwrap(),
                frame.as_bytes()
            );
            assert!(output.is_empty());
            let mut out = wire.output.as_slice();
            assert_eq!(
                read_frame(&mut out, hello::MAX_HELLO).unwrap(),
                reply.as_bytes()
            );
            assert_eq!(read_frame(&mut out, MAX_REPLY).unwrap(), ack);
            assert!(out.is_empty());
            assert_eq!(read_frame(&mut wire, MAX_REQUEST).unwrap(), b"\0\xff");
            let mut raw = Vec::new();
            pipe.read_to_end(&mut raw).unwrap();
            assert_eq!(raw, trailing);
        }
    }

    #[test]
    fn lost_or_failed_attach_ack_never_replays_the_operation_or_opens_the_stream() {
        let hello = greeting();
        let reply = manager_reply(&hello);
        let hello_bytes = serde_json::to_vec(&hello).unwrap();
        let reply_bytes = serde_json::to_vec(&reply).unwrap();
        let attach = br#"{"op":"attach","name":"work"}"#;
        for response in [None, Some(br#"{"error":"busy"}"#.as_slice())] {
            let mut manager = Wire::new(&[&reply_bytes]);
            if let Some(response) = response {
                write_frame(manager.input.get_mut(), response).unwrap();
            }
            let mut wire = Wire::new(&[&hello_bytes, attach, b"\0\xff"]);
            let result = bridge_request(&mut wire.input, &mut wire.output, || Ok(&mut manager));
            assert!(result.unwrap().is_none());
            let mut out = wire.output.as_slice();
            assert_eq!(json_frame(&mut out), reply);
            assert!(json_frame(&mut out)["error"].is_string());
            assert!(out.is_empty());
            let mut ipc = manager.output.as_slice();
            assert_eq!(read_frame(&mut ipc, MAX_REQUEST).unwrap(), SSH_HELLO);
            assert_eq!(json_frame(&mut ipc), hello);
            assert_eq!(read_frame(&mut ipc, MAX_REQUEST).unwrap(), attach);
            assert!(ipc.is_empty());
            assert_eq!(read_frame(&mut wire, MAX_REQUEST).unwrap(), b"\0\xff");
        }
    }

    #[test]
    fn bridge_rejects_bad_manager_replies_before_reading_an_operation() {
        let mut hello = greeting();
        hello["capabilities"] = json!([]);
        let overclaim = manager_reply(&greeting());
        let mut incompatible = manager_reply(&hello);
        incompatible["ok"]["protocol"]["major"] = json!(hello::CURRENT.major + 1);
        for reply in [
            r#"{"ok":true}"#.into(),
            r#"{"error":"untrusted message"}"#.into(),
            r#"{"ok":false}"#.into(),
            "x".repeat(hello::MAX_HELLO + 1),
            overclaim.to_string(),
            incompatible.to_string(),
        ] {
            let mut wire = Wire::new(&[hello.to_string().as_bytes(), br#"{"op":"list"}"#]);
            let mut manager = Wire::new(&[reply.as_bytes()]);
            let result = bridge_request(&mut wire.input, &mut wire.output, || Ok(&mut manager));
            assert!(result.unwrap().is_none());
            let mut out = wire.output.as_slice();
            let refusal = json_frame(&mut out);
            assert!(refusal.get("ok").is_none());
            assert!(!refusal["error"].as_str().unwrap().contains("untrusted"));
            if reply == incompatible.to_string() {
                assert_eq!(refusal["code"], "protocol_mismatch");
                assert_eq!(refusal["protocol"], incompatible["ok"]["protocol"]);
            }
            assert!(out.is_empty());
            assert_eq!(json_frame(&mut wire)["op"], "list");
            let mut ipc = manager.output.as_slice();
            assert_eq!(read_frame(&mut ipc, MAX_REQUEST).unwrap(), SSH_HELLO);
            assert_eq!(json_frame(&mut ipc), hello);
            assert!(ipc.is_empty());
        }
    }

    #[test]
    fn startup_denial_is_not_a_legacy_protocol_or_a_reason_to_send_work() {
        let mut wire = Wire::new(&[greeting().to_string().as_bytes(), br#"{"op":"list"}"#]);
        let result = bridge_request::<Wire>(&mut wire.input, &mut wire.output, || {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert!(result.unwrap().is_none());
        assert_eq!(
            hello::negotiate(&json_frame(&mut wire.output.as_slice())),
            Err(hello::Error::ManagerUnavailable)
        );
        assert_eq!(json_frame(&mut wire)["op"], "list");
    }

    #[test]
    fn bridge_never_forwards_owner_identity_or_unnegotiated_operations() {
        let hello = greeting();
        let mut reply = manager_reply(&hello);
        reply["ok"]["capabilities"] = json!([]);
        for request in [
            json!({"op":"stop"}),
            json!({"op":"clients"}),
            json!({"op":"status"}),
            json!({"op":"status.watch"}),
            json!({"op":"hello"}),
            json!({"op":"list","client":hello["client"]}),
            json!({"op":"list","accept_zstd":true}),
            json!({"op":"watch","accept_zstd":null}),
            json!({"op":"status.watch","accept_zstd":true}),
            json!({"op":"recent.run"}),
            json!({"op":"history.page"}),
            json!({"op":"attach_for","view":1}),
            json!({"op":"attach_for","compression":"zstd"}),
            json!({"op":"ssh.install_key"}),
        ] {
            let mut wire =
                Wire::new(&[hello.to_string().as_bytes(), request.to_string().as_bytes()]);
            let mut manager = Wire::new(&[reply.to_string().as_bytes()]);
            let result = bridge_request(&mut wire.input, &mut wire.output, || Ok(&mut manager));
            assert!(result.unwrap().is_none());
            let mut ipc = manager.output.as_slice();
            assert_eq!(read_frame(&mut ipc, MAX_REQUEST).unwrap(), SSH_HELLO);
            assert_eq!(json_frame(&mut ipc), hello);
            assert!(ipc.is_empty());
            let mut out = wire.output.as_slice();
            assert_eq!(json_frame(&mut out), reply);
            assert!(json_frame(&mut out)["error"].is_string());
            assert!(out.is_empty());
        }
    }

    #[test]
    fn ssh_cli_checks_service_and_capabilities_before_sending_an_operation() {
        let mut reply = manager_reply(&greeting());
        reply["ok"]["capabilities"] = json!([]);
        reply["ok"]["protocol"]["minor"] = json!(hello::CURRENT.minor + 1);
        let mut wire = Wire::new(&[reply.to_string().as_bytes(), br#"{"ok":[]}"#]);
        let request = json!({"op":"list"});
        ssh_handshake(
            &mut wire.input,
            &mut wire.output,
            Some("Laptop_1"),
            &request,
        )
        .unwrap();
        let result = begin(
            &mut wire.input,
            &mut wire.output,
            request.to_string().as_bytes(),
        )
        .unwrap();
        assert_eq!(result, json!([]));
        let mut out = wire.output.as_slice();
        assert_eq!(json_frame(&mut out), greeting());
        assert_eq!(json_frame(&mut out), request);
        assert!(out.is_empty());

        let mut mismatch = hello::rejection("protocol_mismatch");
        mismatch["protocol"]["major"] = json!(hello::CURRENT.major + 1);
        for (frame, hint) in [
            (reply.to_string(), "scrollback"),
            (mismatch.to_string(), "Upgrade the client"),
            (r#"{"error":"untrusted message"}"#.into(), "upgrade"),
            (r#"{"ok":true}"#.into(), "upgrade"),
            (String::new(), "upgrade"),
        ] {
            let mut wire = if frame.is_empty() {
                Wire::default()
            } else {
                Wire::new(&[frame.as_bytes()])
            };
            let error = ssh_handshake(
                &mut wire.input,
                &mut wire.output,
                Some("Laptop_1"),
                &json!({"op":"history.set","rows":200}),
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(hint) && !error.contains("untrusted"));
            let mut out = wire.output.as_slice();
            assert_eq!(json_frame(&mut out), greeting());
            assert!(out.is_empty());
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
