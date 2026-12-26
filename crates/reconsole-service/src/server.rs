mod dispatch;
mod fs;
#[cfg(windows)]
mod observe;

use crate::devices::{self, Devices, Grant};
use crate::platform::{self, account, ipc};
use crate::watch::Hub;
use dispatch::{Reply, dispatch};
use reconsole::{Runtime, Terminal};
use reconsole_protocol::device;
use reconsole_protocol::{Input as InputFrame, MAX_REPLY, MAX_REQUEST, read_frame, write_frame};
use serde_json::{Value, json};
use std::io::{self, ErrorKind, Read, Write};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

struct Service {
    name: String,
    allow_ssh: bool,
    runtime: Runtime,
    watches: Arc<Hub>,
    #[cfg(windows)]
    observers: observe::Hub,
    devices: Mutex<Devices>,
    workers: AtomicUsize,
    #[cfg(target_os = "linux")]
    shutdown: ipc::Shutdown,
    #[cfg(target_os = "linux")]
    stopping: AtomicBool,
}

impl Service {
    fn device_request(
        &self,
        stream: &mut ipc::Stream,
        access: &mut Option<Arc<Grant>>,
    ) -> io::Result<Reply> {
        if !self.allow_ssh {
            return Err(devices::denied());
        }
        let challenge = devices::random()?;
        write_frame(stream, &challenge)?;
        let packet = read_frame(stream, MAX_REQUEST + device::HEADER)?;
        let (key, bytes) = device::verify(&self.name, &challenge, &packet)?;
        let req: Value = serde_json::from_slice(bytes)?;
        let mut devices = self.devices.lock().unwrap();
        if req["op"] == "pair.submit" {
            return devices.submit(key, &req).and_then(Reply::data);
        }
        let grant = devices.grant(&key)?;
        drop(devices);
        grant.authorize(&req)?;
        *access = Some(grant);
        dispatch(&self.runtime, &req)
    }

    fn handle(&self, mut stream: ipc::Stream, owner: bool) -> io::Result<()> {
        platform::read_timeout(&mut stream, 5000)?;
        let first = read_frame(&mut stream, MAX_REQUEST)?;
        let mut stop = false;
        let mut access = None;
        let result = if first == device::HELLO {
            self.device_request(&mut stream, &mut access)
        } else if !owner {
            Err(devices::denied())
        } else {
            let req: Value = serde_json::from_slice(&first)?;
            match req["op"].as_str() {
                Some("status") => Reply::data(
                    json!({"pid":std::process::id(),"service":self.name,"allow_ssh":self.allow_ssh}),
                ),
                Some("stop") => {
                    stop = true;
                    Reply::data(true)
                }
                Some("pair") if !self.allow_ssh => Err(crate::invalid(
                    "start service with --allow-ssh before pairing",
                )),
                Some("pair" | "pair.cancel" | "devices" | "devices.approve" | "devices.revoke") => {
                    let result = self.devices.lock().unwrap().local(&self.name, &req);
                    #[cfg(windows)]
                    if result.is_ok() && req["op"] == "devices.revoke" {
                        self.observers.disconnect_revoked();
                    }
                    result.and_then(Reply::data)
                }
                _ => dispatch(&self.runtime, &req),
            }
        };
        if access.as_deref().is_some_and(Grant::revoked) {
            return Err(devices::denied());
        }
        let bytes = match result {
            Ok(Reply::Attached(terminal)) => {
                // After this reply only raw VT may be written, even on error.
                write_frame(&mut stream, br#"{"ok":true}"#)?;
                return relay(&mut stream, terminal, access.as_deref());
            }
            Ok(Reply::Watch(name)) => match self.watches.subscribe(&self.runtime, name) {
                Ok(subscription) => {
                    write_frame(&mut stream, br#"{"ok":true}"#)?;
                    return subscription.stream(&mut stream, access.as_deref());
                }
                Err(e) => serde_json::to_vec(&json!({"error":e.to_string()}))?,
            },
            #[cfg(windows)]
            Ok(Reply::Observe(session, pid)) => {
                match self
                    .observers
                    .subscribe(session, pid, &stream, access.as_ref())
                {
                    Ok(subscription) => return subscription.stream(&mut stream),
                    Err(e) => serde_json::to_vec(&json!({"error":e.to_string()}))?,
                }
            }
            Ok(Reply::Data(data)) => data,
            Err(e) if reconsole::is_session_exited(&e) => {
                serde_json::to_vec(&json!({"error":e.to_string(),"code":"session_exited"}))?
            }
            Err(e) => serde_json::to_vec(&json!({"error":e.to_string()}))?,
        };
        if bytes.len() > MAX_REPLY {
            return write_frame(&mut stream, br#"{"error":"response exceeds 16 MiB"}"#);
        }
        write_frame(&mut stream, &bytes)?;
        if stop {
            let _ = stream.read(&mut [0]);
            #[cfg(windows)]
            std::process::exit(0);
            #[cfg(target_os = "linux")]
            {
                // Wake the acceptor so it can remove its own socket before
                // the manager drops the instance lease.
                self.stopping.store(true, Ordering::Release);
                self.shutdown.stop()?;
            }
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

fn relay(stream: &mut ipc::Stream, terminal: Terminal, access: Option<&Grant>) -> io::Result<()> {
    let revoked = || access.is_some_and(Grant::revoked);
    let mut output = stream.try_clone()?;
    platform::read_timeout(stream, 150)?;
    let closed = AtomicBool::new(false);
    thread::scope(|scope| {
        let writer = thread::Builder::new().spawn_scoped(scope, || {
            let mut buf = [0; 16384];
            while !closed.load(Ordering::Acquire) && !revoked() {
                match terminal.read(&mut buf, 150) {
                    Err(e) if e.kind() == ErrorKind::TimedOut => continue,
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if revoked() || output.write_all(&buf[..n]).is_err() {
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
            if revoked() {
                break;
            }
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

pub fn serve(name: &str, allow_ssh: bool, on_demand: bool) -> io::Result<()> {
    let mut listener = ipc::Listener::new(name, allow_ssh)?;
    #[cfg(windows)]
    let runtime = Runtime::open(name)?;
    #[cfg(target_os = "linux")]
    let runtime = {
        let mut backend = reconsole::unix::UnixBackend::new(name)?;
        #[cfg(feature = "single-binary")]
        {
            backend = backend.with_host_subcommand(crate::PTY_HOST);
        }
        if std::env::var_os("RECONSOLE_SYSTEMD").as_deref() == Some("1".as_ref()) {
            backend = backend.with_systemd_scopes()?;
        }
        Runtime::from_backend(backend)?
    };
    let service = Arc::new(Service {
        name: name.to_owned(),
        allow_ssh,
        devices: Mutex::new(Devices::load(&account::directory(name)?)?),
        runtime,
        watches: Arc::default(),
        #[cfg(windows)]
        observers: observe::Hub::default(),
        workers: AtomicUsize::new(0),
        #[cfg(target_os = "linux")]
        shutdown: listener.shutdown_handle()?,
        #[cfg(target_os = "linux")]
        stopping: AtomicBool::new(false),
    });
    loop {
        let (stream, local) = match listener.accept(on_demand.then_some(30_000)) {
            Ok(stream) => stream,
            #[cfg(target_os = "linux")]
            Err(_) if service.stopping.load(Ordering::Acquire) => return Ok(()),
            Err(e) if on_demand && e.kind() == ErrorKind::TimedOut => {
                // Retain the manager while any registrations remain, even
                // when a host is temporarily unavailable.
                if service.workers.load(Ordering::Acquire) == 0 && service.runtime.is_empty()? {
                    return Ok(());
                }
                continue;
            }
            Err(e) => {
                eprintln!("accept: {e}");
                continue;
            }
        };
        #[cfg(target_os = "linux")]
        if service.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        if service.workers.load(Ordering::Relaxed) >= 128 {
            continue;
        }
        let owner = service.clone();
        service.workers.fetch_add(1, Ordering::Relaxed);
        if thread::Builder::new()
            .spawn(move || {
                let _ = owner.handle(stream, local);
                owner.workers.fetch_sub(1, Ordering::Release);
            })
            .is_err()
        {
            service.workers.fetch_sub(1, Ordering::Relaxed);
        }
    }
}
