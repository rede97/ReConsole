use crate::{
    history,
    serial::{Controller, Keys},
};
use openconsole_rs_core::{Activity, Attachment, CommandState, Console, Output, Status};
use reconsole_platform_windows::credential::generate_key;
use reconsole_platform_windows::host::{Listener, Session};
use reconsole_tty::{Boundary, ExportWriter, Output as Record, read_server_request, write_reply};
use serde_json::{Value, json};
use std::borrow::Borrow;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::thread::{self, ScopedJoinHandle};
use std::time::{Duration, Instant};

pub(crate) struct Sink;

#[derive(Default)]
struct Framing {
    scrollback: bool,
    activity: bool,
}

const LIVE_LIMIT: usize = 2 << 20;
const PIPE_CHUNK: usize = 64 << 10;
// A burst may fill the queue in a fraction of a UI frame. Wait for the
// independent writer to return space, not for the entire backlog to empty.
// A stalled reader must never keep the native console locked indefinitely.
const STALL: Duration = Duration::from_millis(500);

static PRESSURE_WAITS: AtomicU64 = AtomicU64::new(0);
static STALL_DISCONNECTS: AtomicU64 = AtomicU64::new(0);
static WRITE_TIMEOUTS: AtomicU64 = AtomicU64::new(0);

// There is exactly one data connection per process. Lock order: console ->
// OUTPUT. Never call the host or do pipe I/O while holding this queue lock.
#[derive(Default)]
struct Queue {
    bytes: Vec<u8>,
    // Includes live bytes already taken by the writer but not yet written.
    live_bytes: usize,
    sending: bool,
    closed: bool,
    framing: Framing,
    pending: bool,
    last: Option<Boundary>,
}

// The native callbacks are serialized by the console lock. The writer never
// takes that lock. Releasing OUTPUT here lets it make progress without ever
// doing pipe I/O on a native callback thread.
fn enqueue(mut q: MutexGuard<'_, Queue>, record: Record<'_>, snapshot: bool) -> bool {
    if q.closed {
        return false;
    }
    let raw = !q.framing.scrollback && !q.framing.activity;
    let cost = match record {
        Record::Bytes(bytes) if raw => bytes.len(),
        _ => record.framed_len(),
    };
    if snapshot {
        // An initial snapshot can precede the writer thread. Never wait for it.
        q.closed = cost > (16_usize << 20).saturating_sub(q.bytes.len());
    } else {
        let full = |q: &Queue| cost > LIVE_LIMIT - q.live_bytes;
        if full(&q) {
            PRESSURE_WAITS.fetch_add(1, Ordering::Relaxed);
            q = CHANGED
                .wait_timeout_while(q, STALL, |q| !q.closed && full(q))
                .unwrap()
                .0;
            if !q.closed && full(&q) {
                STALL_DISCONNECTS.fetch_add(1, Ordering::Relaxed);
                q.closed = true;
            }
        }
        if !q.closed {
            q.live_bytes += cost;
        }
    }
    if !q.closed {
        if let Record::Bytes(data) = record
            && raw
        {
            q.bytes.extend_from_slice(data);
        } else {
            q.closed = record.append_frame(&mut q.bytes).is_err();
        }
    }
    CHANGED.notify_all();
    !q.closed
}

static OUTPUT: Mutex<Queue> = Mutex::new(Queue {
    bytes: Vec::new(),
    live_bytes: 0,
    sending: false,
    closed: true,
    framing: Framing {
        scrollback: false,
        activity: false,
    },
    pending: false,
    last: None,
});
static CHANGED: Condvar = Condvar::new();

impl Output for Sink {
    fn enqueue(&self, data: &[u8], snapshot: bool) -> bool {
        if data.is_empty() {
            return !OUTPUT.lock().unwrap().closed;
        }
        // VT payloads may split anywhere; commits stay after all their bytes.
        // Leave room for the length field so a single large repaint always fits.
        let part = if snapshot { data.len() } else { PIPE_CHUNK - 4 };
        data.chunks(part).all(|bytes| {
            let mut q = OUTPUT.lock().unwrap();
            q.pending = q.framing.scrollback;
            enqueue(q, Record::Bytes(bytes), snapshot)
        })
    }

    fn activity(&self, kind: u8, percent: u8, initial: bool) -> bool {
        let mut q = OUTPUT.lock().unwrap();
        if !q.framing.activity || q.closed {
            return !q.closed;
        }
        match reconsole_tty::Activity::from_wire(kind, percent) {
            Ok(hint) => enqueue(q, Record::Activity(hint, initial), false),
            Err(_) => {
                q.closed = true;
                CHANGED.notify_all();
                false
            }
        }
    }

    // Called with LockConsole held after native capture, before the next writer.
    // The stream writer can split a record anywhere, but cannot reorder records.
    fn boundary(&self) {
        let mut q = OUTPUT.lock().unwrap();
        if !q.framing.scrollback || q.closed {
            return;
        }
        let mark = history::boundary();
        // A quiet ED 3 or recorder gap can advance the history boundary
        // without producing any display bytes.
        if !q.pending && q.last == Some(mark) {
            return;
        }
        q.pending = false;
        q.last = Some(mark);
        enqueue(q, Record::Commit(mark), false);
    }

    fn abort(&self) {
        OUTPUT.lock().unwrap().closed = true;
        CHANGED.notify_all();
    }

    fn drain(&self) {
        // Final ConDrv teardown only. The writer does not require the console lock.
        let mut q = OUTPUT.lock().unwrap();
        CHANGED.notify_all();
        let deadline = Instant::now() + Duration::from_millis(500);
        while !q.closed && (q.sending || !q.bytes.is_empty()) {
            let (next, timeout) = CHANGED
                .wait_timeout(q, deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            q = next;
            if timeout.timed_out() {
                break;
            }
        }
    }
}

fn write_stream(stream: &Listener) {
    let mut buf = Vec::new();
    let mut q = OUTPUT.lock().unwrap();
    'writer: loop {
        q.sending = false;
        CHANGED.notify_all();
        q = CHANGED
            .wait_while(q, |q| !q.closed && q.bytes.is_empty())
            .unwrap();
        if q.closed {
            break;
        }
        std::mem::swap(&mut buf, &mut q.bytes);
        q.sending = true;
        // Treat any uncharged snapshot as the prefix of this batch. This
        // releases live credit conservatively even across a preview/resync.
        let mut uncharged = buf.len() - q.live_bytes;
        for part in buf.chunks(PIPE_CHUNK) {
            drop(q);
            let result = stream.write_all(part, 3000);
            q = OUTPUT.lock().unwrap();
            if let Err(e) = result {
                if e.kind() == io::ErrorKind::TimedOut {
                    WRITE_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
                }
                q.closed = true;
                break 'writer;
            }
            if q.closed {
                break 'writer;
            }
            q.live_bytes -= part.len().saturating_sub(uncharged);
            uncharged = uncharged.saturating_sub(part.len());
            CHANGED.notify_all();
        }
        if buf.capacity() > 256 * 1024 {
            buf = Vec::new();
        } else {
            buf.clear();
        }
    }
    q.sending = false;
    CHANGED.notify_all();
    drop(q);
    stream.disconnect();
}

fn read_stream(
    stream: &Listener,
    attachment: &Attachment<'_>,
    mut deadline: Option<Instant>,
    mut keys: Option<Keys>,
) {
    // Only the reader ever calls back into the console. During final teardown
    // the host can hold LockConsole while waiting for the writer to drain.
    let mut buf = [0u8; 4096];
    loop {
        let timeout = if let Some(end) = deadline {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Rechecked under LockConsole in case a frame just committed.
                attachment.snapshot_timeout();
                deadline = None;
                continue;
            }
            remaining.as_millis().max(1) as u32
        } else {
            u32::MAX
        };
        // An isolated Escape is a key, not an indefinitely incomplete Win32
        // keyboard record. Keep partial record state local to this attachment.
        let pending = keys.as_ref().is_some_and(Keys::pending);
        let timeout = if pending { timeout.min(20) } else { timeout };
        let (n, eof) = match stream.read(&mut buf, timeout) {
            Ok(n) => (n, n == 0),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                if !pending || timeout < 20 {
                    continue;
                }
                (0, false)
            }
            Err(_) => break,
        };
        let bytes = match &mut keys {
            Some(encoder) => encoder.encode(&buf[..n]),
            None => &buf[..n],
        };
        if (!bytes.is_empty() && attachment.input(bytes).is_err()) || eof {
            break;
        }
    }
}

#[derive(PartialEq)]
enum Seat {
    Reserved,
    Attached,
    Cancelled,
}

struct Connection<'s> {
    stream: Arc<Listener>,
    seat: Arc<Mutex<Seat>>,
    pump: ScopedJoinHandle<'s, ()>,
}

// Owned by the pump until both directions have stopped, including spawn errors.
struct ResetQueue;

impl Drop for ResetQueue {
    fn drop(&mut self) {
        *OUTPUT.lock().unwrap() = Queue {
            closed: true,
            ..Queue::default()
        };
    }
}

impl<'s> Connection<'s> {
    fn start<'env: 's>(
        scope: &'s thread::Scope<'s, 'env>,
        console: &'static Console,
        session: Session<'s>,
        pid: u32,
        attach: Attach,
        serial: bool,
    ) -> io::Result<Self> {
        let Attach {
            stream,
            size,
            framing,
        } = attach;
        let stream = Arc::new(stream);
        let reader = stream.clone();
        let seat = Arc::new(Mutex::new(Seat::Reserved));
        let state = seat.clone();
        let pump = thread::Builder::new().spawn_scoped(scope, move || {
            if reader
                .connect_unless(session, Some(pid), 5000, || {
                    *state.lock().unwrap() == Seat::Cancelled
                })
                .is_err()
            {
                return;
            }
            // Serialize the initial grid commit with explicit resize and detach.
            let mut phase = state.lock().unwrap();
            if *phase == Seat::Cancelled {
                return;
            }
            *OUTPUT.lock().unwrap() = Queue {
                framing,
                ..Queue::default()
            };
            // Drop the native seat before discarding its queue.
            let _reset = ResetQueue;
            let Ok(attachment) = console.attach(size.map(|s| (s.cols, s.rows))) else {
                reader.disconnect();
                return;
            };
            *phase = Seat::Attached;
            drop(phase);
            // The kernel can defer the snapshot across a partial frame.
            let deadline = OUTPUT
                .lock()
                .unwrap()
                .bytes
                .is_empty()
                .then(|| Instant::now() + Duration::from_millis(250));
            thread::scope(|scope| {
                let Ok(_writer) =
                    thread::Builder::new().spawn_scoped(scope, || write_stream(&reader))
                else {
                    reader.disconnect();
                    return;
                };
                read_stream(&reader, &attachment, deadline, serial.then(Keys::default));
                Sink.abort();
            });
        })?;
        Ok(Self { stream, seat, pump })
    }

    fn attached(&self) -> bool {
        *self.seat.lock().unwrap() == Seat::Attached
    }

    fn stop(self) {
        *self.seat.lock().unwrap() = Seat::Cancelled;
        self.stream.disconnect();
        let _ = self.pump.join();
    }
}

const CONTROL_MS: u32 = 1500;
type RpcError = (i64, &'static str);
const INVALID: RpcError = (-32602, "invalid params");
const NOT_READY: RpcError = (-32002, "console not ready");

// Control reads share a deadline even if a peer sends the line byte by byte.
struct ControlReader<'a> {
    pipe: &'a Listener,
    deadline: Instant,
}

impl Read for ControlReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.pipe.read(buf, left.as_millis().max(1) as u32)
    }
}

// Control borrows its long-lived listener; each export owns its pipe until
// the final chunk is sent. Listener::write_all completes synchronously.
struct PipeWriter<P> {
    pipe: P,
    timeout: u32,
}

impl<P: Borrow<Listener>> Write for PipeWriter<P> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.pipe.borrow().write_all(bytes, self.timeout)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Grid {
    cols: i32,
    rows: i32,
}

// read_server_request validates both dimensions together and bounds each.
fn grid(params: &Value) -> Grid {
    Grid {
        cols: params["cols"].as_u64().unwrap() as i32,
        rows: params["rows"].as_u64().unwrap() as i32,
    }
}

// A PID or pipe name can be reused after exit. This public identifier is
// scoped to one host lifetime; it does not replace pipe authentication.
fn session_id() -> Result<&'static str, RpcError> {
    static ID: LazyLock<Option<String>> = LazyLock::new(|| {
        let random = generate_key().ok()?;
        let id = u128::from_le_bytes(random[..16].try_into().unwrap());
        Some(format!("{id:032x}"))
    });
    ID.as_deref()
        .ok_or((-32000, "session identity unavailable"))
}

// Read-only transfers never acquire the interactive seat.
enum Source {
    History(Option<usize>),
    Page {
        id: &'static str,
        generation: u64,
        before: u64,
        rows: usize,
    },
    Snapshot,
}

// A reader can issue its next page as soon as it sees the zero-length
// terminator, before the previous worker has closed the single pipe instance.
// Synchronize that last handoff only, never the export or the console lock.
struct Closing {
    active: Mutex<bool>,
    done: Condvar,
}

impl Closing {
    const fn new() -> Self {
        Self {
            active: Mutex::new(false),
            done: Condvar::new(),
        }
    }

    fn reserve(&self, session: Session<'_>, channel: &str) -> Result<Listener, RpcError> {
        let (active, _) = self
            .done
            .wait_timeout_while(
                self.active.lock().unwrap(),
                Duration::from_millis(100),
                |active| *active,
            )
            .unwrap();
        if *active {
            return Err((-32004, "export busy"));
        }
        Listener::new(session, channel).map_err(|_| (-32004, "export busy"))
    }

    fn finish(&self, mut out: ExportWriter<PipeWriter<Listener>>) -> io::Result<()> {
        // Only the terminator needs to be serialized with the next reservation.
        out.flush()?;
        *self.active.lock().unwrap() = true;
        // finish consumes the writer and closes the handle. DisconnectNamedPipe
        // would discard unread data; waiting for EOF would delay the next page.
        let result = out.finish();
        *self.active.lock().unwrap() = false;
        self.done.notify_one();
        result
    }
}

struct Export {
    stream: Listener,
    closing: &'static Closing,
    source: Source,
    json: bool,
}

impl Export {
    fn reserve(session: Session<'_>, params: &Value, snapshot: bool) -> Result<Self, RpcError> {
        let json = params["format"] == "json";
        let (channel, source) = if params["format"] == "lines" {
            if !history::enabled() {
                return Err(INVALID);
            }
            let id = session_id()?;
            if params["session_id"] != id {
                return Err((-32005, "session changed"));
            }
            (
                "hist",
                Source::Page {
                    id,
                    generation: params["generation"].as_u64().unwrap(),
                    before: params["before"].as_u64().unwrap(),
                    rows: params["rows"].as_u64().unwrap() as usize,
                },
            )
        } else if snapshot {
            ("snap", Source::Snapshot)
        } else {
            let limit = params["limit"].as_u64().map(|n| n as usize);
            ("hist", Source::History(limit))
        };
        static HISTORY: Closing = Closing::new();
        static SNAPSHOT: Closing = Closing::new();
        let closing = if snapshot { &SNAPSHOT } else { &HISTORY };
        let stream = closing.reserve(session, channel)?;
        Ok(Self {
            stream,
            closing,
            source,
            json,
        })
    }

    fn send(self, console: &Console, session: Session<'_>, pid: u32) -> io::Result<()> {
        self.stream.connect(session, Some(pid), 5000)?;
        let pipe = PipeWriter {
            pipe: self.stream,
            timeout: 3000,
        };
        let mut out = match self.source {
            Source::History(_) => ExportWriter::history(pipe),
            Source::Page { .. } => ExportWriter::page(pipe),
            Source::Snapshot => ExportWriter::snapshot(pipe),
        };
        match self.source {
            Source::History(limit) => history::view(limit).write(&mut out, self.json)?,
            Source::Page {
                id,
                generation,
                before,
                rows,
            } => history::write_page(&mut out, id, generation, before, rows)?,
            Source::Snapshot => {
                let screen = console.snapshot()?;
                if self.json {
                    let (cols, rows) = screen.size();
                    let (x, y, visible) = screen.cursor();
                    let page = if screen.alternate() {
                        "alternate"
                    } else {
                        "main"
                    };
                    write!(
                        out,
                        r#"{{"cols":{cols},"rows":{rows},"page":"{page}","cursor":{{"x":{x},"y":{y},"visible":{visible}}},"text":"#
                    )?;
                    serde_json::to_writer(&mut out, screen.text())?;
                    out.write_all(b"}\n")?;
                } else {
                    out.write_all(screen.text().as_bytes())?;
                }
            }
        }
        self.closing.finish(out)
    }
}

struct Attach {
    stream: Listener,
    size: Option<Grid>,
    framing: Framing,
}

enum Action {
    None,
    Attach(Attach),
    Export(Export),
    Terminate,
}

fn telemetry(status: &Status) -> Value {
    let kind = match status.activity {
        Activity::Idle => "idle",
        Activity::Progress => "progress",
        Activity::Error => "error",
        Activity::Indeterminate => "busy",
        Activity::Paused => "paused",
        Activity::Succeeded => "success",
        Activity::Failed => "failure",
        Activity::Finished => "finished",
    };
    let state = match status.command {
        CommandState::Unknown => "unknown",
        CommandState::Running => "running",
        CommandState::Succeeded => "success",
        CommandState::Failed => "failure",
        CommandState::Finished => "finished",
    };
    json!({
        "activity": {"kind": kind, "percent": status.percent()},
        "command": {"state": state, "exit_code": status.exit_code()},
        "vt": {
            "bytes_total": status.vt_bytes,
            "bytes_per_second": status.vt_bytes_per_second,
            "last_output_ms_ago": status.last_output_ms_ago(),
            "pressure_waits": PRESSURE_WAITS.load(Ordering::Relaxed),
            "stall_disconnects": STALL_DISCONNECTS.load(Ordering::Relaxed),
            "write_timeouts": WRITE_TIMEOUTS.load(Ordering::Relaxed),
        }
    })
}

fn handle(
    console: &Console,
    session: Session<'_>,
    active: &mut Option<Connection>,
    serial: Option<&mut Controller>,
    req: &mut Value,
) -> Result<(Value, Action), RpcError> {
    let params = &req["params"];
    if active.as_ref().is_some_and(|c| c.pump.is_finished()) {
        active.take().unwrap().stop();
    }
    let mut action = Action::None;
    let result = match req["method"].as_str().unwrap() {
        "session.info" | "session.attach" | "session.history" | "session.snapshot" => {
            // Observe attachment and grid on the same side of the resize commit.
            let phase = active.as_ref().map(|c| c.seat.lock().unwrap());
            let status = console.status().map_err(|_| NOT_READY)?;
            let mut scrollback = None;
            let mut activity = false;
            if req["method"] == "session.history" || req["method"] == "session.snapshot" {
                action = Action::Export(Export::reserve(
                    session,
                    params,
                    req["method"] == "session.snapshot",
                )?);
            } else if req["method"] == "session.attach" {
                if active.is_some() {
                    return Err((-32001, "session already attached"));
                }
                let requested = params.get("cols").map(|_| grid(params));
                if params.get("scrollback").is_some() && history::enabled() {
                    scrollback = Some(session_id()?);
                }
                activity = params.get("activity").is_some();
                let stream =
                    Listener::new(session, "vt").map_err(|_| (-32000, "cannot reserve VT pipe"))?;
                let framing = Framing {
                    scrollback: scrollback.is_some(),
                    activity,
                };
                action = Action::Attach(Attach {
                    stream,
                    size: requested,
                    framing,
                });
            }
            let mut info = json!({
                "name":session.name, "namespace":session.scope.name(), "owner":session.scope.owner(),
                "auth":session.auth_mode(), "pid":std::process::id(),
                "cols":status.cols, "rows":status.rows, "attached":phase.as_deref() == Some(&Seat::Attached),
                "history":history::info()
            });
            if req["method"] == "session.info" {
                info["telemetry"] = telemetry(&status);
                #[cfg(core_title)]
                if let Ok(mut title) = console.title() {
                    // Reserve room for the rest of the 4096-byte control line.
                    // Each printable scalar costs at most four JSON bytes.
                    title.retain(|c| !c.is_control());
                    if let Some((end, _)) = title.char_indices().nth(512) {
                        title.truncate(end);
                    }
                    if !title.is_empty() {
                        info["title"] = Value::String(title);
                    }
                }
                if let Some(serial) = serial {
                    info["serial"] = json!(serial.settings);
                }
            }
            if let Some(id) = scrollback {
                info["scrollback"] = json!({"version":1, "session_id":id});
            }
            if activity {
                info["activity"] = json!(1);
            }
            info
        }
        "session.configure_serial" => {
            let serial = serial.ok_or((-32601, "not a serial session"))?;
            let settings = serde_json::from_value(req["params"].take()).map_err(|_| INVALID)?;
            serial
                .configure(settings)
                .map_err(|error| match error.kind() {
                    io::ErrorKind::InvalidInput => INVALID,
                    _ => (-32006, "serial configuration failed"),
                })?;
            Value::Bool(true)
        }
        "session.resize" => {
            let size = grid(params);
            if active.as_ref().is_some_and(|c| !c.attached()) {
                return Err((-32001, "attach in progress"));
            }
            if console.resize(size.cols, size.rows).is_err() {
                return Err((-32003, "resize failed"));
            }
            Value::Bool(true)
        }
        "session.detach" => {
            if let Some(c) = active.take() {
                c.stop();
            }
            Value::Bool(true)
        }
        "session.terminate" | "session.terminate_if" => {
            // Only this control loop can grant a new reservation. Reject an
            // in-flight attach even though session.info still reports detached.
            if req["method"] == "session.terminate_if"
                && (params["attached"] != active.is_some()
                    || active.as_ref().is_some_and(|c| !c.attached()))
            {
                return Err((-32001, "session attachment changed"));
            }
            action = Action::Terminate;
            Value::Bool(true)
        }
        _ => return Err((-32601, "unknown session method")),
    };
    Ok((result, action))
}

pub fn serve(
    console: &'static Console,
    session: Session<'_>,
    ctl: Listener,
    serial: Option<Controller>,
) -> ! {
    thread::scope(|scope| serve_control(scope, console, session, ctl, serial))
}

fn serve_control<'s, 'env: 's>(
    scope: &'s thread::Scope<'s, 'env>,
    console: &'static Console,
    session: Session<'s>,
    ctl: Listener,
    mut serial: Option<Controller>,
) -> ! {
    let mut active = None;
    loop {
        let Ok(pid) = ctl.connect(session, None, u32::MAX) else {
            continue;
        };
        let mut input = ControlReader {
            pipe: &ctl,
            deadline: Instant::now() + Duration::from_millis(CONTROL_MS.into()),
        };
        let mut out = PipeWriter {
            pipe: &ctl,
            timeout: CONTROL_MS,
        };
        let (id, response) = match read_server_request(&mut input) {
            Ok(mut req) => (
                req["id"].take(),
                handle(console, session, &mut active, serial.as_mut(), &mut req),
            ),
            Err((id, code, message)) => (id, Err((code, message))),
        };
        let (sent, action) = match response {
            Ok((result, action)) => (write_reply(&mut out, &id, Ok(&result)), action),
            Err(error) => (write_reply(&mut out, &id, Err(error)), Action::None),
        };
        let sent = sent.is_ok();
        if sent {
            // DisconnectNamedPipe discards unread data. Wait for the peer to
            // close after its single reply, bounded even for a stalled peer.
            let _ = ctl.read(&mut [0], CONTROL_MS);
        }
        ctl.disconnect();
        match action {
            Action::Attach(attach) if sent => {
                active =
                    Connection::start(scope, console, session, pid, attach, serial.is_some()).ok();
            }
            Action::Export(export) if sent => {
                // The named pipe permits only one outstanding transfer.
                // On failure the reader sees EOF without the final marker.
                let _ = thread::Builder::new().spawn_scoped(scope, move || {
                    let _ = export.send(console, session, pid);
                });
            }
            Action::Terminate => {
                if let Some(serial) = &serial {
                    serial.stop();
                }
                console.terminate()
            }
            _ => {}
        }
    }
}
