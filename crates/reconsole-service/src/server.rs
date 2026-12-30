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
    seats: access::Seats,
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
        let mut connection = None;
        let mut zstd = false;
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
            Request::Local(req) => dispatch(self, &req),
            Request::Ssh(client, req) => {
                zstd = req["compression"] == "zstd";
                let connection = connection.insert(self.clients.track(client));
                if req["op"] == "ssh.install_key" {
                    req["public_key"]
                        .as_str()
                        .ok_or_else(|| crate::invalid("expected SSH public key"))
                        .and_then(|key| crate::ssh_keys::install(key, connection.name()))
                        .and_then(Reply::data)
                } else {
                    dispatch(self, &req)
                }
            }
        };
        let bytes = match result {
            Ok(Reply::Attached(view)) => {
                let _seat = self.seats.register(view.target(), connection.as_ref());
                return self.views.serve(&mut stream, view, zstd);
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

fn attach_ack(
    stream: &mut impl Write,
    session_id: Option<&str>,
    activity: bool,
    zstd: bool,
) -> io::Result<()> {
    if session_id.is_none() && !zstd {
        return if activity {
            write_frame(stream, br#"{"ok":{"activity":1}}"#)
        } else {
            write_frame(stream, br#"{"ok":true}"#)
        };
    }
    let mut ack = json!({"ok":{}});
    if let Some(id) = session_id {
        ack["ok"]["scrollback"] = json!({"version":1,"session_id":id});
    }
    if activity {
        ack["ok"]["activity"] = 1.into();
    }
    if zstd {
        ack["ok"]["compression"] = "zstd".into();
    }
    write_frame(stream, &serde_json::to_vec(&ack)?)
}

// Only the manager knows the negotiated format. The bridge copies this
// stream verbatim, and the input thread never waits on the encoder.
fn send_output(
    output: &mut impl Write,
    zstd: bool,
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<()> {
    let mut pump = |out: &mut dyn Write| {
        let mut buf = [0; crate::OUTPUT_CHUNK];
        loop {
            match read(&mut buf) {
                Err(e) if e.kind() == ErrorKind::TimedOut => continue,
                Err(e) => return Err(e),
                Ok(0) => return Ok(()),
                Ok(n) => {
                    out.write_all(&buf[..n])?;
                    out.flush()?;
                }
            }
        }
    };
    if !zstd {
        return pump(output);
    }
    let mut encoder = zstd::stream::write::Encoder::new(output, 1)?;
    encoder.window_log(20)?;
    encoder.include_checksum(true)?;
    pump(&mut encoder)?;
    encoder.finish()?.flush()
}

fn relay(stream: &mut ipc::Stream, terminal: &View, zstd: bool) -> io::Result<()> {
    let mut output = stream.try_clone()?;
    platform::read_timeout(stream, 150)?;
    let caps = terminal.capabilities();
    attach_ack(stream, caps.session_id(), caps.activity(), zstd)?;
    let closed = AtomicBool::new(false);
    thread::scope(|scope| {
        let writer = thread::Builder::new().spawn_scoped(scope, || {
            let result = send_output(&mut output, zstd, |buf| {
                if closed.load(Ordering::Acquire) {
                    Ok(0)
                } else {
                    terminal.read_chunk(buf, 150)
                }
            });
            closed.store(true, Ordering::Release);
            result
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
            .map_err(|_| io::Error::other("VT relay failed"))?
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
        seats: access::Seats::default(),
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
    fn attach_ack_preserves_legacy_vt_and_view_formats_and_adds_only_selected_options() {
        for (id, activity, plain) in [
            (None, false, json!(true)),
            (None, true, json!({"activity":1})),
            (
                Some("id"),
                false,
                json!({"scrollback":{"version":1,"session_id":"id"}}),
            ),
            (
                Some("id"),
                true,
                json!({"scrollback":{"version":1,"session_id":"id"},"activity":1}),
            ),
        ] {
            for zstd in [false, true] {
                let mut bytes = Vec::new();
                attach_ack(&mut bytes, id, activity, zstd).unwrap();
                let mut expected = plain.clone();
                if zstd {
                    if expected == true {
                        expected = json!({});
                    }
                    expected["compression"] = "zstd".into();
                }
                let mut input = bytes.as_slice();
                let reply = crate::test_wire::json_frame(&mut input);
                assert_eq!(reply, json!({"ok":expected}));
                assert!(input.is_empty());
            }
        }
    }

    #[derive(Default)]
    struct Capture {
        bytes: Vec<u8>,
        flushes: Vec<usize>,
    }

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes.push(self.bytes.len());
            Ok(())
        }
    }

    fn decode_one_frame(bytes: &[u8]) -> io::Result<Vec<u8>> {
        let mut decoder = zstd::stream::read::Decoder::with_buffer(bytes)?.single_frame();
        decoder.window_log_max(20)?;
        let mut plain = Vec::new();
        decoder.read_to_end(&mut plain)?;
        assert!(decoder.into_inner().is_empty());
        Ok(plain)
    }

    #[test]
    fn zstd_flushes_every_read_without_ending_the_frame() {
        let chunks: &[&[u8]] = &[
            b"\x1b",
            b"[2J\xff\0",
            &[0x80; 16384],
            &[0x81; crate::OUTPUT_CHUNK],
            b"x",
        ];
        let mut reads = chunks.iter();
        let mut idle = false;
        let mut capture = Capture::default();
        send_output(&mut capture, true, |buf| {
            idle = !idle;
            if idle {
                return Err(ErrorKind::TimedOut.into());
            }
            let Some(chunk) = reads.next() else {
                return Ok(0);
            };
            buf[..chunk.len()].copy_from_slice(chunk);
            Ok(chunk.len())
        })
        .unwrap();

        let bytes = &capture.bytes;
        assert_eq!(&bytes[..4], b"\x28\xb5\x2f\xfd");
        assert_eq!(bytes[4] & 7, 4); // checksum, no dictionary ID
        let mut expected = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            expected.extend_from_slice(chunk);
            let end = capture.flushes[i];
            let mut decoder = zstd::stream::read::Decoder::with_buffer(&bytes[..end]).unwrap();
            let mut plain = Vec::new();
            let error = decoder.read_to_end(&mut plain).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
            assert_eq!(plain, expected);
        }
        assert_eq!(decode_one_frame(bytes).unwrap(), expected);
        *capture.bytes.last_mut().unwrap() ^= 1;
        assert!(decode_one_frame(&capture.bytes).is_err());
    }

    #[test]
    fn zstd_finishes_empty_streams_but_not_failed_reads_and_plain_output_stays_raw() {
        let mut bytes = Vec::new();
        send_output(&mut bytes, true, |_| Ok(0)).unwrap();
        assert!(decode_one_frame(&bytes).unwrap().is_empty());

        let mut vt = b"\x28\xb5\x2f\xfd\0\x1b[31m".as_slice();
        let raw = vt;
        bytes.clear();
        send_output(&mut bytes, false, |buf| vt.read(buf)).unwrap();
        assert_eq!(bytes, raw);

        bytes.clear();
        vt = raw;
        let error = send_output(&mut bytes, true, |buf| {
            if vt.is_empty() {
                Err(ErrorKind::BrokenPipe.into())
            } else {
                vt.read(buf)
            }
        })
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
        let error = decode_one_frame(&bytes).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn zstd_stops_on_short_writes_during_flush_or_finish() {
        for chunk in [b"".as_slice(), b"x"] {
            let mut prefix = [0; 4];
            let mut once = Some(chunk);
            let error = send_output(&mut prefix.as_mut_slice(), true, |buf| {
                let chunk = once.take().expect("read after output failure");
                buf[..chunk.len()].copy_from_slice(chunk);
                Ok(chunk.len())
            })
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::WriteZero);
            assert_eq!(&prefix, b"\x28\xb5\x2f\xfd");
        }
    }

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
