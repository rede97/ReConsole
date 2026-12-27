//! One metadata sampler per active service, not one VT reader per session.
use crate::devices::Grant;
use reconsole::Runtime;
use reconsole_protocol::{MAX_REPLY, write_frame};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::sync::mpsc::{self, RecvTimeoutError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const PERIOD: Duration = Duration::from_secs(1);
const HEARTBEAT: Duration = Duration::from_secs(2);
const CHECK_ACCESS: Duration = Duration::from_millis(200);

type Rows = BTreeMap<String, Value>;
type Sample = Arc<io::Result<Rows>>;

struct Subscriber {
    name: Option<Arc<str>>,
    tx: mpsc::SyncSender<Sample>,
}

#[derive(Default)]
pub(super) struct Hub {
    subscribers: Mutex<Vec<Subscriber>>,
}

impl Hub {
    pub(super) fn subscribe(
        self: &Arc<Self>,
        runtime: &Runtime,
        name: Option<String>,
    ) -> io::Result<Subscription> {
        let (tx, rx) = mpsc::sync_channel(1);
        let name = name.map(Arc::<str>::from);
        let mut subscribers = self.subscribers.lock().unwrap();
        if subscribers.len() >= 64 {
            return Err(io::Error::other("too many watchers"));
        }
        if subscribers.is_empty() {
            let hub = self.clone();
            let runtime = runtime.clone();
            thread::Builder::new()
                .name("session-watch".into())
                .spawn(move || hub.sample(&runtime))?;
        }
        subscribers.push(Subscriber {
            name: name.clone(),
            tx,
        });
        Ok(Subscription { name, rx })
    }

    fn sample(&self, runtime: &Runtime) {
        loop {
            let start = Instant::now();
            // Do not touch credentials outside the union of requested scopes.
            // Subscribers arriving during I/O join the next complete sample.
            let (count, names) = {
                let subs = self.subscribers.lock().unwrap();
                let names: Option<BTreeSet<_>> = subs.iter().map(|s| s.name.clone()).collect();
                (subs.len(), names)
            };
            let rows = Arc::new(
                runtime.statuses(|name| names.as_ref().is_none_or(|set| set.contains(name))),
            );
            let mut subs = self.subscribers.lock().unwrap();
            let mut index = 0;
            subs.retain(|sub| {
                index += 1;
                // Never wait for a reader. Each holds at most one queued sample;
                // its next delta is computed against its own last delivered state.
                index > count
                    || !matches!(
                        sub.tx.try_send(rows.clone()),
                        Err(TrySendError::Disconnected(_))
                    )
            });
            if subs.is_empty() {
                return;
            }
            drop(subs);
            thread::sleep(PERIOD.saturating_sub(start.elapsed()));
        }
    }
}

pub(super) struct Subscription {
    name: Option<Arc<str>>,
    rx: mpsc::Receiver<Sample>,
}

impl Subscription {
    pub(super) fn stream(self, out: &mut impl Write, grant: Option<&Grant>) -> io::Result<()> {
        let mut previous: Option<Sample> = None;
        let mut sent = Instant::now();
        loop {
            let sample = self.rx.recv_timeout(CHECK_ACCESS);
            if grant.is_some_and(Grant::revoked) {
                return write_frame(out, br#"{"error":"device access revoked"}"#);
            }
            match sample {
                Ok(sample) => {
                    let Ok(current) = &*sample else {
                        return write_frame(out, br#"{"error":"cannot query session registry"}"#);
                    };
                    let last = previous.as_deref().and_then(|r| r.as_ref().ok());
                    if let Some(event) = changes(last, current, self.name.as_deref()) {
                        let bytes = serde_json::to_vec(&event)?;
                        if bytes.len() > MAX_REPLY {
                            return write_frame(out, br#"{"error":"watch event exceeds 16 MiB"}"#);
                        }
                        write_frame(out, &bytes)?;
                        sent = Instant::now();
                    }
                    previous = Some(sample);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(io::ErrorKind::BrokenPipe.into()),
            }
            // An idle receiver may disappear without sending a final request.
            if sent.elapsed() >= HEARTBEAT {
                write_frame(out, &[])?;
                sent = Instant::now();
            }
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn distribution_id(release: &str) -> Option<&str> {
    let value = release
        .lines()
        .find_map(|line| line.trim().strip_prefix("ID="))?;
    let id = value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'')?.strip_suffix('\''))
        .unwrap_or(value);
    (!id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)))
    .then_some(id)
}

#[cfg(target_os = "linux")]
fn distribution() -> Option<&'static str> {
    static ID: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
        let release = std::fs::read_to_string("/etc/os-release")
            .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
            .ok()?;
        distribution_id(&release).map(str::to_owned)
    });
    ID.as_deref()
}

#[derive(Serialize)]
struct Event<'a> {
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform: Option<&'static str>,
    #[cfg(target_os = "linux")]
    #[serde(skip_serializing_if = "Option::is_none")]
    distro: Option<&'static str>,
    sessions: Vec<&'a Value>,
    removed: Vec<&'a str>,
}

fn changes<'a>(
    previous: Option<&'a Rows>,
    current: &'a Rows,
    scope: Option<&str>,
) -> Option<Event<'a>> {
    let visible = |name: &str| scope.is_none_or(|s| s == name);
    let mut sessions = Vec::new();
    let mut removed = Vec::new();
    for (name, row) in current {
        if visible(name)
            && !previous
                .and_then(|p| p.get(name))
                .is_some_and(|old| same(old, row))
        {
            sessions.push(row);
        }
    }
    if let Some(previous) = previous {
        for name in previous.keys() {
            if visible(name) && !current.contains_key(name) {
                removed.push(name.as_str());
            }
        }
        if sessions.is_empty() && removed.is_empty() {
            return None;
        }
    }
    Some(Event {
        event: if previous.is_none() {
            "initial"
        } else {
            "change"
        },
        platform: previous.is_none().then_some(std::env::consts::OS),
        #[cfg(target_os = "linux")]
        distro: previous.is_none().then(distribution).flatten(),
        sessions,
        removed,
    })
}

// Age advances even while quiet. Compare the fixed creation time, not uptime.
fn same(a: &Value, b: &Value) -> bool {
    if a["status"] != b["status"] {
        return false;
    }
    let (a, b) = (&a["host"], &b["host"]);
    if ["pid", "cols", "rows", "title", "cwd", "started_at_ms"]
        .iter()
        .any(|&key| a[key] != b[key])
    {
        return false;
    }
    let (a, b) = (&a["telemetry"], &b["telemetry"]);
    a["activity"] == b["activity"]
        && a["command"] == b["command"]
        && a["vt"]["bytes_total"] == b["vt"]["bytes_total"]
        && a["vt"]["bytes_per_second"] == b["vt"]["bytes_per_second"]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn os_release_uses_the_distribution_not_its_parent_or_shell_expressions() {
        assert_eq!(
            distribution_id("ID_LIKE=debian\nID=\"ubuntu\"\n"),
            Some("ubuntu")
        );
        assert_eq!(distribution_id("ID='opensuse-leap'"), Some("opensuse-leap"));
        assert_eq!(distribution_id("ID=arch"), Some("arch"));
        for invalid in ["ID_LIKE=fedora", "ID=", "ID=$(uname)", "ID=foo/bar"] {
            assert_eq!(distribution_id(invalid), None);
        }
    }

    #[test]
    fn empty_baseline_identifies_the_server_without_repeating_it_in_deltas() {
        let empty = Rows::new();
        let initial = serde_json::to_value(changes(None, &empty, None)).unwrap();
        assert_eq!(initial["platform"], std::env::consts::OS);
        #[cfg(target_os = "linux")]
        assert_eq!(initial["distro"].as_str(), distribution());
        let rows = Rows::from([("work".into(), json!({"name":"work","status":"exited"}))]);
        let delta = serde_json::to_value(changes(Some(&empty), &rows, None)).unwrap();
        assert!(delta.get("platform").is_none());
        assert!(delta.get("distro").is_none());

        let mut client = reconsole_protocol::watch::State::default();
        assert!(client.apply(initial).unwrap().is_empty());
        assert_eq!(client.apply(delta).unwrap()["work"]["status"], "exited");
    }

    #[test]
    fn quiet_age_is_not_a_change_but_rate_decay_and_exit_are() {
        let mut rows = Rows::from([(
            "build".into(),
            json!({"name":"build","status":"detached","host":{"pid":7,"telemetry":{"vt":{"bytes_total":20,"bytes_per_second":20,"last_output_ms_ago":4}}}}),
        )]);
        let before = rows.clone();
        rows.get_mut("build").unwrap()["host"]["telemetry"]["vt"]["last_output_ms_ago"] =
            json!(801);
        assert!(changes(Some(&before), &rows, None).is_none());
        rows.get_mut("build").unwrap()["host"]["telemetry"]["vt"]["bytes_per_second"] = json!(0);
        let delta = changes(Some(&before), &rows, None).unwrap();
        assert_eq!(
            delta.sessions[0]["host"]["telemetry"]["vt"]["bytes_per_second"],
            0
        );
        let exited = Rows::from([("build".into(), json!({"name":"build","status":"exited"}))]);
        assert_eq!(
            changes(Some(&rows), &exited, None).unwrap().sessions[0]["status"],
            "exited"
        );
    }

    #[test]
    fn a_title_directory_or_start_time_change_updates_an_otherwise_quiet_host() {
        let mut rows = Rows::from([(
            "work".into(),
            json!({"name":"work","status":"detached","host":{
                "pid":7,"title":"shell","started_at_ms":1000
            }}),
        )]);
        for (key, value) in [
            ("title", json!("editor")),
            ("cwd", json!("/work")),
            ("started_at_ms", json!(2000)),
        ] {
            let previous = rows.clone();
            rows.get_mut("work").unwrap()["host"][key] = value;
            let delta = changes(Some(&previous), &rows, None).unwrap();
            assert_eq!(delta.sessions, [&rows["work"]]);
            assert!(changes(Some(&rows), &rows, None).is_none());
        }
    }

    #[test]
    fn scope_applies_to_new_changed_and_forgotten_names() {
        let mut rows = Rows::from([
            ("public".into(), json!({"name":"public"})),
            ("private".into(), json!({"name":"private"})),
        ]);
        let scope = Some("public");
        let first = changes(None, &rows, scope).unwrap();
        assert_eq!(first.sessions, [&json!({"name":"public"})]);
        let previous = rows.clone();
        rows.remove("private");
        assert!(changes(Some(&previous), &rows, scope).is_none());
        rows.clear();
        assert_eq!(
            changes(Some(&previous), &rows, scope).unwrap().removed,
            ["public"]
        );
        assert!(changes(None, &rows, scope).unwrap().sessions.is_empty());
    }
}
