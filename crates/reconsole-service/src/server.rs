mod access;
mod dispatch;
mod fs;
mod history;
mod launchers;
#[cfg(windows)]
mod observe;

use crate::platform::{self, ipc};
use crate::watch::Hub;
use access::{Clients, Request};
use dispatch::{Reply, dispatch};
use reconsole::{Runtime, View};
use reconsole_protocol::{Input as InputFrame, MAX_REPLY, MAX_REQUEST, read_frame, write_frame};
use serde_json::json;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

struct Service {
    name: String,
    runtime: Runtime,
    watches: Arc<Hub>,
    status: crate::status::Hub,
    views: history::Views,
    #[cfg(windows)]
    observers: observe::Hub,
    clients: Clients,
    #[cfg(target_os = "linux")]
    shutdown: ipc::Shutdown,
    #[cfg(target_os = "linux")]
    stopping: AtomicBool,
}

impl Service {
    fn handle(&self, mut stream: ipc::Stream, owner: bool) -> io::Result<()> {
        platform::read_timeout(&mut stream, 5000)?;
        let mut stop = false;
        // Hold the registration until the final write or streaming relay ends,
        // including early returns on busy subscriptions and broken pipes.
        let connection;
        let Some(request) = Request::read(&mut stream, owner)? else {
            return Ok(());
        };
        let result = match request {
            Request::Status => {
                Reply::data(json!({"pid":std::process::id(),"service":self.name,"running":true}))
            }
            Request::Stop => {
                stop = true;
                Reply::data(true)
            }
            Request::Clients => Reply::data(&self.clients),
            Request::Local(req) => dispatch(&self.runtime, &self.views, &req),
            Request::Ssh(client, req) => {
                connection = self.clients.track(client);
                if req["op"] == "ssh.install_key" {
                    req["public_key"]
                        .as_str()
                        .ok_or_else(|| crate::invalid("expected SSH public key"))
                        .and_then(|key| crate::ssh_keys::install(key, connection.name()))
                        .and_then(Reply::data)
                } else {
                    dispatch(&self.runtime, &self.views, &req)
                }
            }
        };
        let bytes = match result {
            Ok(Reply::Attached(terminal)) => {
                // After this reply only raw VT may be written, even on error.
                write_frame(&mut stream, br#"{"ok":true}"#)?;
                return relay(&mut stream, &terminal.into());
            }
            Ok(Reply::View { name, pid, view }) => {
                return self.views.serve(&mut stream, name, pid, view);
            }
            Ok(Reply::HostStatus) => match self.status.subscribe(&self.runtime, &self.name) {
                Ok(subscription) => {
                    write_frame(&mut stream, br#"{"ok":true}"#)?;
                    return subscription.stream(&mut stream);
                }
                Err(e) => serde_json::to_vec(&json!({"error":e.to_string()}))?,
            },
            Ok(Reply::Watch(name)) => match self.watches.subscribe(&self.runtime, name) {
                Ok(subscription) => {
                    write_frame(&mut stream, br#"{"ok":true}"#)?;
                    return subscription.stream(&mut stream);
                }
                Err(e) => serde_json::to_vec(&json!({"error":e.to_string()}))?,
            },
            #[cfg(windows)]
            Ok(Reply::Observe(session, pid)) => match self.observers.subscribe(session, pid) {
                Ok(subscription) => return subscription.stream(&mut stream),
                Err(e) => serde_json::to_vec(&json!({"error":e.to_string()}))?,
            },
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

fn relay(stream: &mut ipc::Stream, terminal: &View) -> io::Result<()> {
    let mut output = stream.try_clone()?;
    platform::read_timeout(stream, 150)?;
    let closed = AtomicBool::new(false);
    thread::scope(|scope| {
        let writer = thread::Builder::new().spawn_scoped(scope, || {
            let mut buf = [0; 16384];
            while !closed.load(Ordering::Acquire) {
                match terminal.read_chunk(&mut buf, 150) {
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

const MAX_WORKERS: usize = 128;

// Only the listener admits workers. One reference belongs to it and one to
// each worker, so a failed spawn or any early return releases the slot.
fn try_worker<T>(service: &Arc<T>) -> Option<Arc<T>> {
    (Arc::strong_count(service) <= MAX_WORKERS).then(|| service.clone())
}

pub fn serve(name: &str, on_demand: bool) -> io::Result<()> {
    let mut listener = ipc::Listener::new(name)?;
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
        clients: Clients::default(),
        runtime,
        watches: Arc::default(),
        status: crate::status::Hub::new(),
        views: history::Views::default(),
        #[cfg(windows)]
        observers: observe::Hub::default(),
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
                if Arc::strong_count(&service) == 1 && service.runtime.is_empty()? {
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
        let Some(worker) = try_worker(&service) else {
            continue;
        };
        let _ = thread::Builder::new().spawn(move || {
            let _ = worker.handle(stream, local);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_manager_recovers_one_slot_per_disconnected_worker() {
        let clients = Arc::new(Clients::default());
        let mut workers: Vec<_> = (0..MAX_WORKERS)
            .map(|_| try_worker(&clients).unwrap())
            .collect();
        assert!(try_worker(&clients).is_none());
        drop(workers.pop());
        let replacement = try_worker(&clients).unwrap();
        assert!(try_worker(&clients).is_none());
        drop(replacement);
        drop(workers);
        assert_eq!(Arc::strong_count(&clients), 1);
    }
}
