use super::discipline::Discipline;
use super::port::Port;
use reconsole_platform_windows::ipc::{Stream, check};
use reconsole_tty::serial::Settings;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Console::*;

const RETRY: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(10);
const MAX_PENDING: usize = 1024 * 1024;

enum Event {
    Key(char),
    Configure(Settings),
    Stop,
}

// ReadConsoleW in VT mode preserves Ctrl+C, Ctrl+Z, escape sequences and CR.
fn keyboard(events: &SyncSender<Event>) -> io::Result<()> {
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let mut units = [0u16; 256];
    let mut carry = 0;
    loop {
        let mut count = 0;
        let free = &mut units[carry..];
        // SAFETY: the synchronous read is bounded by the UTF-16 buffer.
        check(unsafe {
            ReadConsoleW(
                handle,
                free.as_mut_ptr().cast(),
                free.len() as u32,
                &mut count,
                std::ptr::null(),
            )
        })?;
        if count == 0 {
            return Ok(());
        }
        let end = carry + count as usize;
        carry = usize::from((0xd800..=0xdbff).contains(&units[end - 1]));
        for ch in char::decode_utf16(units[..end - carry].iter().copied()) {
            let key = Event::Key(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
            if events.send(key).is_err() {
                return Ok(());
            }
        }
        if carry != 0 {
            units[0] = units[end - 1];
        }
    }
}

struct Link {
    port: Port,
    terminal: Discipline,
    tx: VecDeque<u8>,
    full: bool,
}

impl Link {
    fn open(s: &Settings) -> io::Result<Self> {
        Ok(Self {
            port: Port::open(s)?,
            terminal: Discipline::new(s.mode),
            tx: VecDeque::new(),
            full: false,
        })
    }
}

fn link_changed(old: &Settings, new: &Settings) -> bool {
    old.baud != new.baud
        || old.bits != new.bits
        || old.stops != new.stops
        || old.parity != new.parity
        || old.flow != new.flow
}

fn ack(stream: &Stream, ok: bool) -> io::Result<()> {
    stream.send(&[u8::from(ok)], Instant::now() + Duration::from_secs(1))
}

pub(super) fn run(mut settings: Settings, stream: Stream) -> io::Result<()> {
    // The client has its own console for its whole lifetime. No cooked input,
    // quick edit, local echo or implicit newline conversion by the console.
    unsafe {
        check(SetConsoleMode(
            GetStdHandle(STD_INPUT_HANDLE),
            ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_EXTENDED_FLAGS,
        ))?;
        check(SetConsoleMode(
            GetStdHandle(STD_OUTPUT_HANDLE),
            ENABLE_PROCESSED_OUTPUT
                | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                | ENABLE_WRAP_AT_EOL_OUTPUT
                | DISABLE_NEWLINE_AUTO_RETURN,
        ))?;
    }
    let (tx, events) = mpsc::sync_channel(512);
    let keys = tx.clone();
    thread::Builder::new().spawn(move || {
        let _ = keyboard(&keys);
        let _ = keys.send(Event::Stop);
    })?;
    let stream = Arc::new(stream);
    let control = stream.clone();
    thread::Builder::new().spawn(move || {
        while let Ok(Some(next)) = super::receive(&control) {
            if tx.send(Event::Configure(next)).is_err() {
                return;
            }
        }
        // An unexpected host exit is also a request to relinquish the COM port.
        let _ = tx.send(Event::Stop);
    })?;
    ack(&stream, true)?;
    let mut output = io::stdout().lock();
    let mut link = None;
    let mut next_open = Instant::now();
    let mut report = true;
    loop {
        if link.is_none() && Instant::now() >= next_open {
            match Link::open(&settings) {
                Ok(connected) => {
                    link = Some(connected);
                    write!(
                        output,
                        "[{} connected, {} baud, {}]\r\n",
                        settings.port, settings.baud, settings.mode
                    )?;
                }
                Err(e) => {
                    if report {
                        write!(
                            output,
                            "[{} unavailable: {e}; retrying every 2s]\r\n",
                            settings.port
                        )?;
                        report = false;
                    }
                    next_open = Instant::now() + RETRY;
                }
            }
        }
        let wait = if let Some(active) = &mut link {
            match active.port.poll(&mut active.tx, active.terminal.buffer()) {
                Ok(0) => POLL,
                Ok(n) => {
                    active.terminal.render(n, &mut output)?;
                    Duration::ZERO
                }
                Err(e) => {
                    // Drop queued writes, partial line input and decoder state
                    // before retrying: the next USB device can be different.
                    link = None;
                    if settings.mode.vt {
                        output.write_all(b"\x18")?;
                    }
                    write!(
                        output,
                        "\r\n[{} disconnected: {e}; retrying every 2s]\r\n",
                        settings.port
                    )?;
                    report = false;
                    next_open = Instant::now() + RETRY;
                    RETRY
                }
            }
        } else {
            next_open.saturating_duration_since(Instant::now())
        };
        output.flush()?;
        let first = match events.recv_timeout(wait) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        // A continuous paste cannot starve RX; a continuous RX stream cannot
        // starve controls. Only this thread ever accesses the synchronous port.
        for event in std::iter::once(first).chain(events.try_iter()).take(256) {
            match event {
                Event::Stop => {
                    drop(link);
                    return ack(&stream, true);
                }
                Event::Configure(next) => {
                    if let Some(active) = &mut link {
                        if link_changed(&settings, &next)
                            && let Err(e) = active.port.configure(&next)
                        {
                            ack(&stream, false)?;
                            write!(
                                output,
                                "\r\n[{} configuration rejected: {e}]\r\n",
                                settings.port
                            )?;
                            continue;
                        }
                        active.terminal.select(next.mode, &mut output)?;
                    }
                    settings = next;
                    ack(&stream, true)?;
                }
                Event::Key(key) => {
                    let Some(active) = &mut link else { continue };
                    if active.tx.len() >= MAX_PENDING {
                        if !active.full {
                            active.full = true;
                            output.write_all(
                                b"\r\n[Serial transmit queue full; input discarded]\r\n",
                            )?;
                        }
                        continue;
                    }
                    active.full = false;
                    active.terminal.key(key, &mut active.tx, &mut output)?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reconsole_tty::serial::{Flow, Mode};

    #[test]
    fn profile_switches_leave_the_link_alone() {
        let old = Settings {
            flow: Flow::Hardware,
            ..Settings::default()
        };
        let mut new = old.clone();
        new.mode = Mode::AT;
        assert!(!link_changed(&old, &new));
        new.mode = Mode::LOG;
        assert!(!link_changed(&old, &new));
        new.mode.vt = true;
        assert!(!link_changed(&old, &new));
        new.flow = Flow::Software;
        assert!(link_changed(&old, &new));
        new.flow = old.flow;
        new.baud = 9600;
        assert!(link_changed(&old, &new));
    }
}
