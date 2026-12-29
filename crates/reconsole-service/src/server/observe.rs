//! Sample the active Windows console page without acquiring a VT connection.
use crate::platform::ipc;
use reconsole::{Session, Snapshot};
use reconsole_protocol::{MAX_REPLY, write_frame};
use serde_json::json;
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const LIMIT: usize = 16;
const PERIOD: Duration = Duration::from_millis(250);
const HEARTBEAT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Hub {
    subscriptions: Mutex<Vec<Weak<Subscription>>>,
}

pub(super) struct Subscription {
    source: Arc<Source>,
    established: AtomicBool,
}

// A host has only one snapshot export pipe. Serialize capture for this host,
// never the writes to subscribers, and share one latest page without a queue.
struct Source {
    session: Session,
    pid: u32,
    latest: Mutex<Option<Sample>>,
}

struct Sample {
    at: Instant,
    snapshot: Snapshot,
    frame: Arc<Vec<u8>>,
}

impl Hub {
    pub(super) fn count(&self, name: &str, pid: u32) -> usize {
        self.subscriptions
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|s| {
                s.established.load(Ordering::Relaxed)
                    && s.source.pid == pid
                    && s.source.session.name() == name
            })
            .count()
    }

    pub(super) fn subscribe(&self, session: Session, pid: u32) -> io::Result<Arc<Subscription>> {
        let mut subscriptions = self.subscriptions.lock().unwrap();
        subscriptions.retain(|sub| sub.strong_count() != 0);
        if subscriptions.len() >= LIMIT {
            return Err(io::Error::other("too many screen observers"));
        }
        let source = subscriptions
            .iter()
            .filter_map(Weak::upgrade)
            .find(|sub| sub.source.pid == pid && sub.source.session.name() == session.name())
            .map(|sub| sub.source.clone())
            .unwrap_or_else(|| {
                Arc::new(Source {
                    session,
                    pid,
                    latest: Mutex::default(),
                })
            });
        let sub = Arc::new(Subscription {
            source,
            established: AtomicBool::new(false),
        });
        subscriptions.push(Arc::downgrade(&sub));
        Ok(sub)
    }
}

impl Subscription {
    fn capture(&self, initial: bool) -> io::Result<Arc<Vec<u8>>> {
        let mut latest = self.source.latest.lock().unwrap();
        // Never acknowledge a new subscription from cache: the selected PID
        // must still own the authenticated control pipe on the first request.
        if !initial
            && let Some(sample) = &*latest
            && sample.at.elapsed() < PERIOD
        {
            return Ok(sample.frame.clone());
        }
        let snapshot = self.source.session.snapshot_for(self.source.pid)?;
        update(&mut latest, snapshot)
    }

    pub(super) fn stream(&self, out: &mut ipc::Stream) -> io::Result<()> {
        let mut previous: Option<Weak<Vec<u8>>> = None;
        let mut sent = Instant::now();
        loop {
            let frame = match self.capture(previous.is_none()) {
                Ok(frame) => frame,
                Err(error) => {
                    let error = json!({"error":error.to_string()});
                    return write_frame(out, &serde_json::to_vec(&error)?);
                }
            };
            if previous.is_none() {
                // Only count a reader after the host accepted its PID-bound first capture.
                self.established.store(true, Ordering::Relaxed);
                write_frame(out, br#"{"ok":true}"#)?;
            }
            let current = Arc::downgrade(&frame);
            if !previous.as_ref().is_some_and(|old| old.ptr_eq(&current)) {
                write_frame(out, &frame)?;
                previous = Some(current);
                sent = Instant::now();
            } else if sent.elapsed() >= HEARTBEAT {
                write_frame(out, &[])?;
                sent = Instant::now();
            }
            // No requests follow authentication. EOF or *any* inbound byte
            // ends this connection; no input/resize decoder is involved.
            match out.read_for(&mut [0], PERIOD.as_millis() as u32) {
                Err(e) if e.kind() == ErrorKind::TimedOut => {}
                Ok(_) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }
}

fn update(latest: &mut Option<Sample>, snapshot: Snapshot) -> io::Result<Arc<Vec<u8>>> {
    if let Some(sample) = latest
        && sample.snapshot.text == snapshot.text
        && sample.snapshot.extra == snapshot.extra
    {
        sample.at = Instant::now();
        return Ok(sample.frame.clone());
    }
    let bytes = serde_json::to_vec(&snapshot)?;
    if bytes.len() > MAX_REPLY {
        return Err(io::Error::other("screen snapshot exceeds 16 MiB"));
    }
    let frame = Arc::new(bytes);
    *latest = Some(Sample {
        at: Instant::now(),
        snapshot,
        frame: frame.clone(),
    });
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_pages_are_idle_but_cursor_only_changes_replace_the_whole_page() {
        let mut latest = None;
        let page = |x| Snapshot {
            text: "hello\n".into(),
            extra: [("cursor".into(), json!({"x":x,"y":0}))]
                .into_iter()
                .collect(),
        };
        let first = update(&mut latest, page(0)).unwrap();
        assert!(Arc::ptr_eq(&first, &update(&mut latest, page(0)).unwrap()));
        let moved = update(&mut latest, page(2)).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&moved).unwrap(),
            json!({"text":"hello\n","cursor":{"x":2,"y":0}})
        );
    }
}
