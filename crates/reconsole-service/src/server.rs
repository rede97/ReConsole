use reconsole_core::{Registry, Reply, SessionBackend, Terminal};
use reconsole_protocol::{Input as InputFrame, MAX_REPLY, MAX_REQUEST, read_frame, write_frame};
use reconsole_windows::{WindowsBackend, ipc};
use serde_json::{Value, json};
use std::io::{self, ErrorKind, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

struct Service<B> {
    name: String,
    allow_ssh: bool,
    registry: Registry<B>,
    workers: AtomicUsize,
}

impl<B: SessionBackend> Service<B> {
    fn handle(&self, mut stream: ipc::Stream) -> io::Result<()> {
        stream.set_read_timeout(5000);
        let req: Value = serde_json::from_slice(&read_frame(&mut stream, MAX_REQUEST)?)?;
        let op = req["op"].as_str();
        let stop = op == Some("stop");
        let result = match op {
            Some("status") => Ok(Reply::Data(
                json!({"pid":std::process::id(),"service":self.name,"allow_ssh":self.allow_ssh}),
            )),
            Some("stop") => Ok(Reply::Data(Value::Bool(true))),
            _ => self.registry.dispatch(&req),
        };
        let response = match result {
            Ok(Reply::Attached(terminal)) => {
                // After this reply only raw VT may be written, even on error.
                write_frame(&mut stream, br#"{"ok":true}"#)?;
                return relay(&mut stream, terminal);
            }
            Ok(Reply::Data(data)) => json!({"ok":data}),
            Err(e) => json!({"error":e.to_string()}),
        };
        let bytes = serde_json::to_vec(&response)?;
        if bytes.len() > MAX_REPLY {
            return write_frame(&mut stream, br#"{"error":"response exceeds 16 MiB"}"#);
        }
        write_frame(&mut stream, &bytes)?;
        if stop {
            let _ = stream.read(&mut [0]);
            std::process::exit(0);
        }
        Ok(())
    }
}

// Keep partial frame progress across timeouts; neither direction can strand
// an attached thread if the other side disappears during an idle period.
struct Input<'a> {
    stream: &'a mut ipc::Stream,
    closed: &'a AtomicBool,
}
impl Read for Input<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while !self.closed.load(Ordering::Acquire) {
            match self.stream.read(buf) {
                Err(e) if e.kind() == ErrorKind::TimedOut => continue,
                result => return result,
            }
        }
        Ok(0)
    }
}

fn relay(stream: &mut ipc::Stream, terminal: impl Terminal) -> io::Result<()> {
    let mut output = stream.try_clone()?;
    stream.set_read_timeout(150);
    let closed = AtomicBool::new(false);
    thread::scope(|scope| {
        let writer = thread::Builder::new().spawn_scoped(scope, || {
            let mut buf = [0; 16384];
            while !closed.load(Ordering::Acquire) {
                match terminal.read(&mut buf, 150) {
                    Err(e) if e.kind() == ErrorKind::TimedOut => continue,
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if output.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
            closed.store(true, Ordering::Release);
        })?;
        let mut input = Input {
            stream,
            closed: &closed,
        };
        while let Ok(frame) = read_frame(&mut input, MAX_REQUEST) {
            let result = match InputFrame::decode(&frame) {
                Ok(InputFrame::Bytes(bytes)) => terminal.input(bytes),
                Ok(InputFrame::Resize(cols, rows)) => terminal.resize(cols, rows),
                Ok(InputFrame::Detach) | Err(_) => break,
            };
            if result.is_err() {
                break;
            }
        }
        closed.store(true, Ordering::Release);
        writer
            .join()
            .map_err(|_| io::Error::other("VT relay failed"))
    })
}

pub fn serve(name: &str, allow_ssh: bool) -> io::Result<()> {
    let mut listener = ipc::Listener::new(name, allow_ssh)?;
    let service = Arc::new(Service {
        name: name.to_owned(),
        allow_ssh,
        registry: Registry::new(WindowsBackend::new(name)?)?,
        workers: AtomicUsize::new(0),
    });
    loop {
        let stream = match listener.accept() {
            Ok(stream) => stream,
            Err(e) => {
                eprintln!("accept: {e}");
                continue;
            }
        };
        if service.workers.load(Ordering::Relaxed) >= 128 {
            continue;
        }
        let owner = service.clone();
        service.workers.fetch_add(1, Ordering::Relaxed);
        if thread::Builder::new()
            .spawn(move || {
                let _ = owner.handle(stream);
                owner.workers.fetch_sub(1, Ordering::Relaxed);
            })
            .is_err()
        {
            service.workers.fetch_sub(1, Ordering::Relaxed);
        }
    }
}
