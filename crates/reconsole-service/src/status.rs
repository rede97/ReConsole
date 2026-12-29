//! Status is demand driven. The manager owns only a weak reference. Each stream
//! waits for its peer to close until the next deadline, then asks the shared
//! sampler for a frame. A slow writer cannot stall other clients or queue frames.
#[cfg(target_os = "linux")]
#[path = "status/linux.rs"]
mod platform;
#[cfg(windows)]
#[path = "status/windows.rs"]
mod platform;

use crate::platform::{ipc, read_timeout};
use reconsole::Runtime;
use reconsole_protocol::{
    status::{self, HostStatus, ManagerStatus},
    write_frame,
};
use std::io::{self, Read};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PERIOD: Duration = Duration::from_secs(1);
const MAX_SUBSCRIBERS: usize = 64;

struct Snapshot {
    body: Vec<u8>,
    next: Instant,
}

type Reply = mpsc::SyncSender<io::Result<Arc<Snapshot>>>;
type Requests = mpsc::Sender<Reply>;

pub(super) struct Hub {
    started: Instant,
    active: Mutex<Weak<Requests>>,
}

impl Hub {
    pub(super) fn new() -> Self {
        Self {
            started: Instant::now(),
            active: Mutex::default(),
        }
    }

    pub(super) fn subscribe(&self, runtime: &Runtime, name: &str) -> io::Result<Subscription> {
        let mut active = self.active.lock().unwrap();
        if active.strong_count() >= MAX_SUBSCRIBERS {
            return Err(io::Error::other("too many status watchers"));
        }
        let requests = match active.upgrade() {
            Some(tx) => tx,
            None => {
                let (tx, rx) = mpsc::channel();
                let runtime = runtime.clone();
                let name = name.to_owned();
                let started = self.started;
                // Keep native GPU handles on a single thread. The worker has no
                // sender of its own: the last stream dropping wakes recv() and exits.
                thread::Builder::new()
                    .name("status-watch".into())
                    .spawn(move || {
                        let mut sampler = None;
                        serve(rx, || {
                            let sampler =
                                sampler.get_or_insert_with(|| Sampler::new(name.as_str(), started));
                            sampler.frame(&runtime)
                        });
                    })?;
                let tx = Arc::new(tx);
                *active = Arc::downgrade(&tx);
                tx
            }
        };
        let (reply, rx) = mpsc::sync_channel(1);
        Ok(Subscription {
            requests,
            reply,
            rx,
        })
    }
}

fn serve(rx: mpsc::Receiver<Reply>, mut sample: impl FnMut() -> io::Result<Vec<u8>>) {
    let mut last: Option<Arc<Snapshot>> = None;
    while let Ok(reply) = rx.recv() {
        if last.as_ref().is_none_or(|s| Instant::now() >= s.next) {
            match sample() {
                Ok(body) => {
                    last = Some(Arc::new(Snapshot {
                        body,
                        // Driver discovery can take most of a second. Do not count
                        // initialization time toward a utilization interval or issue
                        // a second sample as soon as the first one becomes available.
                        next: Instant::now() + PERIOD,
                    }))
                }
                Err(error) => {
                    let _ = reply.try_send(Err(error));
                    continue;
                }
            }
        }
        let _ = reply.try_send(Ok(Arc::clone(last.as_ref().unwrap())));
    }
}

pub(super) struct Subscription {
    requests: Arc<Requests>,
    reply: Reply,
    rx: mpsc::Receiver<io::Result<Arc<Snapshot>>>,
}

impl Subscription {
    pub(super) fn stream(self, stream: &mut ipc::Stream) -> io::Result<()> {
        loop {
            self.requests
                .send(self.reply.clone())
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            let sample = self.rx.recv().map_err(|_| io::ErrorKind::BrokenPipe)??;
            write_frame(stream, &sample.body)?;
            // No input frames are defined. A read waits on the OS instead of
            // sleeping through EOF and triggering another now-unwanted sample.
            let wait = sample.next.saturating_duration_since(Instant::now());
            read_timeout(stream, wait.as_millis() as u32 + 1)?;
            match stream.read(&mut [0]) {
                Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
                Err(e) => return Err(e),
                Ok(_) => return Ok(()),
            }
        }
    }
}

struct Sampler {
    host: platform::Sampler,
    started: Instant,
    frame: HostStatus,
}

impl Sampler {
    fn new(name: &str, started: Instant) -> Self {
        Self {
            host: platform::Sampler::new(),
            started,
            frame: HostStatus {
                manager: ManagerStatus {
                    namespace: name.to_owned(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    pid: std::process::id(),
                    ..Default::default()
                },
                ..Default::default()
            },
        }
    }

    fn frame(&mut self, runtime: &Runtime) -> io::Result<Vec<u8>> {
        let f = &mut self.frame;
        self.host.sample(f);
        for label in [&mut f.hostname, &mut f.os, &mut f.arch, &mut f.cpu.model] {
            if let Some(value) = label {
                clean(value);
                if value.trim().is_empty() {
                    *label = None;
                }
            }
        }
        for gpu in &mut f.gpus {
            clean(&mut gpu.name);
            // The capacity and usage may come from different driver APIs. If their
            // scopes disagree (e.g. a linked adapter), omit the inconsistent counter.
            if gpu
                .used_bytes
                .zip(gpu.total_bytes)
                .is_some_and(|(used, total)| used > total)
            {
                gpu.used_bytes = None;
            }
        }
        f.sampled_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis() as u64;
        let m = &mut f.manager;
        m.uptime_seconds = self.started.elapsed().as_secs();
        let counts = runtime.session_counts().ok();
        m.attached = counts.map(|(n, _)| n);
        m.detached = counts.map(|(_, n)| n);
        m.sessions = counts.map(|(a, d)| a + d);
        status::encode(f)
    }
}

// Bound strings in bytes too: even sixty-four quoted GPU names fit the frame.
fn clean(text: &mut String) {
    text.retain(|c| !c.is_control() && !matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'));
    if text.len() > 256 {
        let mut n = 256;
        while !text.is_char_boundary(n) {
            n -= 1;
        }
        text.truncate(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demand_shares_a_frame_and_last_disconnect_stops_without_an_idle_tick() {
        let (tx, requests) = mpsc::channel();
        let (a, one) = mpsc::sync_channel(1);
        let (b, two) = mpsc::sync_channel(1);
        let mut samples = 0;
        for reply in [a, b] {
            tx.send(reply).unwrap();
        }
        drop(tx);
        serve(requests, || {
            samples += 1;
            Ok(vec![1])
        });
        assert_eq!(samples, 1);
        assert!(Arc::ptr_eq(
            &one.recv().unwrap().unwrap(),
            &two.recv().unwrap().unwrap()
        ));
        let (tx, idle) = mpsc::channel();
        drop(tx);
        serve(idle, || panic!("idle status must not open a device"));
    }
}
