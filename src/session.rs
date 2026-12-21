use reconsole_pipe::Listener;
use serde_json::{Value, json};
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn rc_size(cols: *mut i32, rows: *mut i32) -> i32;
    fn rc_resize(cols: i32, rows: i32) -> i32;
    fn rc_attach() -> i32;
    fn rc_snapshot_timeout();
    fn rc_input(data: *const u8, len: usize) -> i32;
    fn rc_detach();
    fn rc_terminate();
}

// There is exactly one data connection per process. Lock order: console ->
// OUTPUT. Never call the host or do pipe I/O while holding this queue lock.
#[derive(Default)]
struct Queue {
    bytes: Vec<u8>,
    live_bytes: usize,
    sending: bool,
    closed: bool,
}

static OUTPUT: Mutex<Queue> = Mutex::new(Queue {
    bytes: Vec::new(),
    live_bytes: 0,
    sending: false,
    closed: true,
});
static CHANGED: Condvar = Condvar::new();

#[unsafe(no_mangle)]
unsafe extern "C" fn rc_enqueue(data: *const u8, len: usize, snapshot: bool) -> bool {
    let mut q = OUTPUT.lock().unwrap();
    if q.closed {
        return false;
    }
    // A pathological client must not stall a shell or grow an unbounded log.
    // On overflow disconnect it: the next attach always gets a new snapshot.
    // The first live write may arrive before the writer has taken a large
    // snapshot. Its 2 MiB budget must not include that snapshot.
    let remaining = if snapshot {
        (16_usize << 20).saturating_sub(q.bytes.len())
    } else {
        (2 << 20) - q.live_bytes
    };
    if len > remaining {
        q.closed = true;
    } else {
        if !snapshot {
            q.live_bytes += len;
        }
        // SAFETY: the native writer keeps the string alive for this call only.
        q.bytes
            .extend_from_slice(unsafe { std::slice::from_raw_parts(data, len) });
    }
    CHANGED.notify_one();
    !q.closed
}

#[unsafe(no_mangle)]
extern "C" fn rc_abort_stream() {
    OUTPUT.lock().unwrap().closed = true;
    CHANGED.notify_all();
}

#[unsafe(no_mangle)]
extern "C" fn rc_drain() {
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

fn write_stream(stream: &Listener) {
    let mut buf = Vec::new();
    loop {
        let mut q = OUTPUT.lock().unwrap();
        q.sending = false;
        CHANGED.notify_all();
        q = CHANGED
            .wait_while(q, |q| !q.closed && q.bytes.is_empty())
            .unwrap();
        if q.closed {
            break;
        }
        std::mem::swap(&mut buf, &mut q.bytes);
        q.live_bytes = 0;
        q.sending = true;
        drop(q);
        if stream.write_all(&buf, 3000).is_err() {
            break;
        }
        if buf.capacity() > 256 * 1024 {
            buf = Vec::new();
        } else {
            buf.clear();
        }
    }
    stream.disconnect();
}

fn read_stream(stream: &Listener, mut deadline: Option<Instant>) {
    // Only the reader ever calls back into the console. During final teardown
    // the host can hold LockConsole while waiting for the writer to drain.
    let mut buf = [0u8; 4096];
    loop {
        let timeout = if let Some(end) = deadline {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Rechecked under LockConsole in case a frame just committed.
                unsafe { rc_snapshot_timeout() };
                deadline = None;
                continue;
            }
            remaining.as_millis().max(1) as u32
        } else {
            u32::MAX
        };
        match stream.read(&mut buf, timeout) {
            Ok(0) => break,
            Ok(n) => {
                // SAFETY: rc_input consumes the borrowed bytes synchronously.
                if unsafe { rc_input(buf.as_ptr(), n) } < 0 {
                    break;
                }
            }
            Err(e) if deadline.is_some() && e.kind() == io::ErrorKind::TimedOut => continue,
            Err(_) => break,
        }
    }
}

struct Connection {
    stream: Arc<Listener>,
    pump: JoinHandle<()>,
}

impl Connection {
    fn start(stream: Listener) -> io::Result<Self> {
        let stream = Arc::new(stream);
        let reader = stream.clone();
        let pump = thread::Builder::new().spawn(move || {
            *OUTPUT.lock().unwrap() = Queue::default();
            // SAFETY: control loop grants one attachment, joins before reuse,
            // and checks that ConDrv has initialized the console first.
            if unsafe { rc_attach() } >= 0 {
                // Before the writer starts, an empty queue means the kernel
                // deferred the initial snapshot. No timer in detached mode.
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
                    read_stream(&reader, deadline);
                    rc_abort_stream();
                });
                unsafe { rc_detach() };
            } else {
                reader.disconnect();
            }
            *OUTPUT.lock().unwrap() = Queue {
                closed: true,
                ..Queue::default()
            };
        })?;
        Ok(Self { stream, pump })
    }

    fn stop(self) {
        self.stream.disconnect();
        let _ = self.pump.join();
    }
}

const CONTROL_MS: u32 = 1500;
type RpcError = (i32, &'static str);
const INVALID: RpcError = (-32602, "invalid params");
const NOT_READY: RpcError = (-32002, "console not ready");

fn request(pipe: &Listener) -> Result<Value, RpcError> {
    let deadline = Instant::now() + Duration::from_millis(CONTROL_MS.into());
    let mut buf = [0; 4096];
    let mut used = 0;
    while used < buf.len() {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        if left == 0 {
            break;
        }
        let n = pipe
            .read(&mut buf[used..], left)
            .map_err(|_| (-32700, "read failed"))?;
        if n == 0 {
            break;
        }
        used += n;
        if buf[used - n..used].contains(&b'\n') {
            return serde_json::from_slice(&buf[..used]).map_err(|_| (-32700, "invalid JSON"));
        }
    }
    Err((-32600, "expected one request of at most 4096 bytes"))
}

fn resize(params: &Value) -> Result<(), RpcError> {
    let cols = params["cols"]
        .as_u64()
        .filter(|n| (2..=500).contains(n))
        .ok_or(INVALID)?;
    let rows = params["rows"]
        .as_u64()
        .filter(|n| (2..=300).contains(n))
        .ok_or(INVALID)?;
    if unsafe { rc_resize(cols as i32, rows as i32) } < 0 {
        return Err((-32003, "resize failed"));
    }
    Ok(())
}

enum Action {
    None,
    Attach(Listener),
    Terminate,
}

fn handle(
    name: &str,
    active: &mut Option<Connection>,
    req: &Value,
) -> Result<(Value, Action), RpcError> {
    let params = &req["params"];
    if req["jsonrpc"] != "2.0" || !req["id"].is_number() || !req["method"].is_string() {
        return Err((-32600, "expected JSON-RPC 2.0 request with numeric id"));
    }
    if !params.is_null() && !params.is_object() {
        return Err(INVALID);
    }
    if active.as_ref().is_some_and(|c| c.pump.is_finished()) {
        active.take().unwrap().stop();
    }
    let size = || {
        let (mut cols, mut rows) = (0, 0);
        if unsafe { rc_size(&mut cols, &mut rows) } < 0 {
            return Err(NOT_READY);
        }
        Ok((cols, rows))
    };
    let mut action = Action::None;
    let result = match req["method"].as_str().unwrap() {
        "session.info" | "session.attach" => {
            if req["method"] == "session.attach" {
                if active.is_some() {
                    return Err((-32001, "session already attached"));
                }
                size()?;
                let stream =
                    Listener::new(name, "vt").map_err(|_| (-32000, "cannot reserve VT pipe"))?;
                if params.get("cols").is_some() || params.get("rows").is_some() {
                    resize(params)?;
                }
                action = Action::Attach(stream);
            }
            let (cols, rows) = size()?;
            json!({"name":name,"pid":std::process::id(),"cols":cols,"rows":rows,"attached":active.is_some()})
        }
        "session.resize" => {
            resize(params)?;
            Value::Bool(true)
        }
        "session.detach" => {
            if let Some(c) = active.take() {
                c.stop();
            }
            Value::Bool(true)
        }
        "session.terminate" => {
            action = Action::Terminate;
            Value::Bool(true)
        }
        _ => return Err((-32601, "unknown session method")),
    };
    Ok((result, action))
}

pub fn serve(name: &str, ctl: Listener) -> ! {
    let mut active = None;
    loop {
        let Ok(pid) = ctl.connect(u32::MAX) else {
            ctl.disconnect();
            continue;
        };
        let mut id = Value::Null;
        let response = request(&ctl).and_then(|req| {
            if req["id"].is_number() {
                id = req["id"].clone();
            }
            handle(name, &mut active, &req)
        });
        let (reply, action) = match response {
            Ok((result, action)) => (json!({"jsonrpc":"2.0","id":id,"result":result}), action),
            Err((code, message)) => (
                json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}),
                Action::None,
            ),
        };
        let sent = ctl
            .write_all(format!("{reply}\n").as_bytes(), CONTROL_MS)
            .is_ok();
        if sent {
            // DisconnectNamedPipe discards unread data. Wait for the peer to
            // close after its single reply, bounded even for a stalled peer.
            let _ = ctl.read(&mut [0], CONTROL_MS);
        }
        ctl.disconnect();
        match action {
            Action::Attach(stream) if sent => {
                if stream.connect(5000).is_ok_and(|peer| peer == pid) {
                    active = Connection::start(stream).ok();
                }
            }
            Action::Terminate => unsafe { rc_terminate() },
            _ => {}
        }
    }
}
