//! Live watch stream with an explicit handoff to the interactive client.
mod view;

use super::{ConsoleMode, begin, console_size, next_event, ssh_command};
use crate::invalid;
use reconsole_platform_windows::{device::Identity, ipc};
use serde_json::Value;
use std::io::{self, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::process::{Child, Command};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};
use view::Board;
use windows_sys::Win32::System::Console::*;

enum Message {
    Update(Value, Instant),
    Offline(io::Error),
    Key(char),
    Enter(SyncSender<Command>),
    Returned(bool),
    Resize,
    InputFailed(io::Error),
}

// A dashboard can quit while OpenSSH is still connecting or reading an idle
// channel. Closing our handles alone would leave ssh waiting on the bridge.
struct Transport(Option<Child>);

impl Drop for Transport {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn subscribe(
    service: &str,
    ssh: Option<&mut Command>,
    device: Option<&str>,
    request: &Value,
    tx: SyncSender<Message>,
) -> io::Result<Transport> {
    let identity = device
        .map(|path| Identity::open(path.as_ref(), service, false))
        .transpose()?;
    let service = service.to_owned();
    let bytes = serde_json::to_vec(request)?;
    let mut transport = Transport(ssh.map(Command::spawn).transpose()?);
    let pipes = transport
        .0
        .as_mut()
        .map(|child| (child.stdout.take().unwrap(), child.stdin.take().unwrap()));
    thread::Builder::new()
        .name("dashboard-watch".into())
        .spawn(move || {
            let watch = |reader: &mut dyn Read, writer: &mut dyn Write| -> io::Result<()> {
                let auth = identity.as_ref().map(|id| (service.as_str(), id));
                begin(&mut *reader, writer, &bytes, auth)?;
                drop(identity);
                loop {
                    let event = next_event(&mut *reader)?;
                    if tx.send(Message::Update(event, Instant::now())).is_err() {
                        return Ok(());
                    }
                }
            };
            let result = match pipes {
                Some((mut reader, mut writer)) => watch(&mut reader, &mut writer),
                None => ipc::connect(&service)
                    .and_then(|mut pipe| watch(&mut pipe.try_clone()?, &mut pipe)),
            };
            if let Err(error) = result {
                let _ = tx.send(Message::Offline(error));
            }
        })?;
    Ok(transport)
}

fn input(tx: &SyncSender<Message>) -> io::Result<()> {
    let mut record = INPUT_RECORD::default();
    let mut count = 0;
    loop {
        if unsafe { ReadConsoleInputW(io::stdin().as_raw_handle(), &mut record, 1, &mut count) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        let event = match record.EventType as u32 {
            WINDOW_BUFFER_SIZE_EVENT => Message::Resize,
            KEY_EVENT => {
                // SAFETY: EventType selects the key member of the union.
                let key = unsafe { record.Event.KeyEvent };
                if key.bKeyDown == 0 {
                    continue;
                }
                let ch = unsafe { key.uChar.UnicodeChar };
                // Keep virtual-key codes distinct from text (e.g. VK_F2 and 'q').
                match (ch, key.wVirtualKeyCode) {
                    (13, _) | (0, 0x0d) => {
                        // Do not issue another console read until the single-use
                        // attach process (including its stdin pump) has exited.
                        let (handoff, command) = mpsc::sync_channel(0);
                        if tx.send(Message::Enter(handoff)).is_err() {
                            return Ok(());
                        }
                        let Ok(mut command) = command.recv() else {
                            continue; // The selected row isn't attachable.
                        };
                        Message::Returned(command.status().is_ok_and(|s| s.success()))
                    }
                    (0, 0x26) => Message::Key('k'), // Up
                    (0, 0x28) => Message::Key('j'), // Down
                    (0, 0x21) => Message::Key('b'), // Page Up
                    (0, 0x22) => Message::Key(' '), // Page Down
                    (0, 0x24) => Message::Key('g'), // Home
                    (0, 0x23) => Message::Key('G'), // End
                    (3 | 27, _) => Message::Key('q'),
                    _ => Message::Key(match char::from_u32(ch.into()) {
                        Some('Q' | 'q') => 'q',
                        Some('R' | 'r') => 'r',
                        Some('F' | 'f') => 'f',
                        Some(c @ ('j' | 'k' | 'b' | ' ' | 'g' | 'G')) => c,
                        _ => continue,
                    }),
                }
            }
            _ => continue,
        };
        let quit = matches!(event, Message::Key('q'));
        if tx.send(event).is_err() || quit {
            return Ok(());
        }
    }
}

struct Screen;

impl Screen {
    fn enter() -> io::Result<Self> {
        let mut out = io::stdout().lock();
        out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J")?;
        out.flush()?;
        Ok(Self)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
    }
}

pub(crate) fn run(
    service: &str,
    ssh: Option<&str>,
    remote: Option<&str>,
    config: Option<&str>,
    device: Option<&str>,
    request: Value,
) -> io::Result<()> {
    let mut command = ssh
        .map(|host| ssh_command(host, remote.unwrap_or("reconsole.exe"), service, config))
        .transpose()?;
    let terminal = || invalid("dashboard needs an interactive console; use watch for JSON lines");
    let _input = ConsoleMode::set(io::stdin().as_raw_handle(), |mode| {
        (mode | ENABLE_EXTENDED_FLAGS | ENABLE_WINDOW_INPUT)
            & !(ENABLE_ECHO_INPUT
                | ENABLE_LINE_INPUT
                | ENABLE_PROCESSED_INPUT
                | ENABLE_QUICK_EDIT_MODE
                | ENABLE_MOUSE_INPUT
                | ENABLE_VIRTUAL_TERMINAL_INPUT)
    })?
    .ok_or_else(terminal)?;
    let _output = ConsoleMode::output()?.ok_or_else(terminal)?;
    let (tx, rx) = mpsc::sync_channel(2);
    let keys = tx.clone();
    thread::Builder::new().spawn(move || {
        if let Err(e) = input(&keys) {
            let _ = keys.send(Message::InputFailed(e));
        }
    })?;
    let mut connect = || subscribe(service, command.as_mut(), device, &request, tx.clone());
    let mut transport = Some(connect()?);
    let mut board = Board::default();
    let title = format!(
        "{} / {} / {}",
        ssh.unwrap_or("local"),
        service,
        request["name"].as_str().unwrap_or("all")
    );
    let exe = std::env::current_exe()?;
    let mut screen = Some(Screen::enter()?);
    let mut frame = String::new();
    let mut failure = None;
    loop {
        // Keep draining watch deltas during interaction, but only the attach
        // client may write to the console or change its size in that interval.
        if screen.is_some() {
            let size = console_size().ok_or_else(terminal)?;
            board.draw(&mut frame, size, &title);
            let mut out = io::stdout().lock();
            out.write_all(frame.as_bytes())?;
            out.flush()?;
        }
        let message = if screen.is_some() && board.ages_visible() {
            rx.recv_timeout(Duration::from_secs(1))
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        match message {
            Ok(Message::Update(event, at)) => {
                if let Err(error) = board.apply(event, at) {
                    if screen.is_some() {
                        return Err(error);
                    }
                    failure = Some(error);
                }
            }
            Ok(Message::Offline(error)) => {
                transport.take();
                // Service errors (including access revocation) are terminal.
                if matches!(
                    error.kind(),
                    io::ErrorKind::Other
                        | io::ErrorKind::InvalidData
                        | io::ErrorKind::PermissionDenied
                ) {
                    if screen.is_some() {
                        return Err(error);
                    }
                    // Don't let the caller's shell start reading alongside attach.
                    failure = Some(error);
                }
                board.offline();
            }
            Ok(Message::Enter(handoff)) => {
                let name = match board.attach_target() {
                    Ok(name) => name,
                    Err(reason) => {
                        board.notice = reason;
                        continue;
                    }
                };
                // Reuse the normal attach handshake, authorization, VT pump
                // and Ctrl+] handling. Pass argv directly, never via a shell.
                let mut attach = Command::new(&exe);
                attach.args(["--service", service]);
                for (flag, value) in [
                    ("--ssh", ssh),
                    ("--remote", remote),
                    ("--ssh-config", config),
                    ("--device", device),
                ] {
                    if let Some(value) = value {
                        attach.args([flag, value]);
                    }
                }
                attach
                    .args(["attach", name])
                    .stderr(std::process::Stdio::null());
                screen.take();
                handoff
                    .send(attach)
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
            }
            Ok(Message::Returned(success)) => {
                if let Some(error) = failure {
                    return Err(error);
                }
                board.notice = if success {
                    ""
                } else {
                    "Attach failed: check control access and session availability"
                };
                screen = Some(Screen::enter()?);
            }
            Ok(Message::InputFailed(error)) => return Err(error),
            Ok(Message::Key('q')) => return Ok(()),
            Ok(Message::Key('r')) if transport.is_none() => {
                board = Board::default();
                transport = Some(connect()?);
            }
            Ok(Message::Key(key)) => board.key(key),
            Ok(Message::Resize) | Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
        }
    }
}
