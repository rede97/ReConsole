//! Listener::accept authenticates the account. An SSH greeting always
//! selects restricted RPCs, even on an owner-authorized pipe.
use crate::{read_ssh_hello, read_ssh_request, reject};
use reconsole_protocol::{MAX_REQUEST, SSH_HELLO, hello, read_frame, write_frame};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::{Arc, Mutex, Weak};

pub(super) enum Request {
    Status,
    Stop,
    Clients,
    Local(Value),
    Ssh(Client, Value),
}

impl Request {
    // None means the refusal has already been written. Never dispatch or
    // register a client until both frames on this same stream are valid.
    pub(super) fn read(stream: &mut (impl Read + Write), owner: bool) -> io::Result<Option<Self>> {
        let request = match read_frame(stream, MAX_REQUEST) {
            Ok(first) if first == SSH_HELLO => {
                let greeting = match read_ssh_hello(stream) {
                    Ok(greeting) => greeting,
                    Err(reply) => return reject(stream, reply),
                };
                let client = serde_json::from_value(greeting.client)?;
                let platform = std::env::consts::OS;
                let reply = greeting.offer.reply(env!("CARGO_PKG_VERSION"), platform);
                write_frame(stream, &serde_json::to_vec(&reply)?)?;
                read_ssh_request(stream, greeting.offer.selected(platform))
                    .map(|(_, req)| Self::Ssh(client, req))
            }
            Ok(first) if !owner || first.starts_with(b"ReConsole/ssh/") => {
                return reject(stream, hello::rejection("protocol_required"));
            }
            Ok(first) => Self::local(&first),
            Err(e) => Err(e),
        };
        match request {
            Ok(req) => Ok(Some(req)),
            Err(e) if matches!(e.kind(), ErrorKind::UnexpectedEof | ErrorKind::TimedOut) => Err(e),
            Err(e) => reject(stream, json!({"error":e.to_string()})),
        }
    }

    fn local(first: &[u8]) -> io::Result<Self> {
        let req: Value = serde_json::from_slice(first).map_err(io::Error::other)?;
        if req.get("client").is_some()
            || req.get("compression").is_some()
            || req.get("accept_zstd").is_some()
            || matches!(req["op"].as_str(), Some("hello" | "ssh.install_key"))
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "SSH marker required",
            ));
        }
        match req["op"].as_str() {
            Some("status") => Ok(Self::Status),
            Some("stop") => Ok(Self::Stop),
            Some("clients") => Ok(Self::Clients),
            _ => Ok(Self::Local(req)),
        }
    }
}

// These self-reported labels are for display only. Never store the raw
// metadata object or echo extra fields in an owner's client listing.
#[derive(Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Client {
    name: String,
    app: String,
    platform: String,
}

/// Independent of grouped SSH connections: a watch/list channel is never the
/// interactive occupant. The only strong Seat reference belongs to its relay.
#[derive(Default)]
pub(super) struct Seats(Mutex<Vec<Weak<Seat>>>);

pub(super) struct Seat {
    name: String,
    pid: u32,
    client: Arc<Client>,
}

impl Seats {
    pub(super) fn register(
        &self,
        (name, pid): (&str, u32),
        connection: Option<&Connection<'_>>,
    ) -> Option<Arc<Seat>> {
        let mut active = self.0.lock().unwrap();
        // An old relay can still be unwinding during a rapid seat handoff.
        // A local attach supersedes it too but has no SSH identity to publish.
        active.retain(|seat| seat.upgrade().is_some_and(|s| s.name != name));
        let connection = connection?;
        let seat = Arc::new(Seat {
            name: name.to_owned(),
            pid,
            client: Arc::clone(&connection.client),
        });
        active.push(Arc::downgrade(&seat));
        Some(seat)
    }

    pub(super) fn occupant(&self, name: &str, pid: u32) -> Option<Arc<Client>> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|s| s.pid == pid && s.name == name)
            .map(|s| Arc::clone(&s.client))
    }
}

#[derive(Default)]
pub(super) struct Clients(Mutex<BTreeMap<Arc<Client>, usize>>);

pub(super) struct Connection<'a> {
    clients: &'a Clients,
    client: Arc<Client>,
}

impl Clients {
    pub(super) fn track(&self, client: Client) -> Connection<'_> {
        let client = Arc::new(client);
        *self.0.lock().unwrap().entry(client.clone()).or_default() += 1;
        Connection {
            clients: self,
            client,
        }
    }
}

impl Serialize for Clients {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Row<'a> {
            #[serde(flatten)]
            client: &'a Client,
            connections: usize,
        }
        let active = self.0.lock().unwrap();
        serializer.collect_seq(active.iter().map(|(client, &connections)| Row {
            client,
            connections,
        }))
    }
}

impl Connection<'_> {
    pub(super) fn name(&self) -> &str {
        &self.client.name
    }
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        let mut active = self.clients.0.lock().unwrap();
        let count = active.get_mut(&self.client).unwrap();
        *count -= 1;
        if *count == 0 {
            active.remove(&self.client);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_wire::{Wire, json_frame};

    fn greeting() -> Value {
        hello::request(json!({"name":"desk","platform":"linux","app":"terraterm"})).unwrap()
    }

    fn read(owner: bool, frames: &[&[u8]]) -> Option<Request> {
        Request::read(&mut Wire::new(frames), owner).unwrap()
    }

    #[test]
    fn manager_replies_before_one_identity_free_request_and_leaves_input_intact() {
        let mut hello = greeting();
        hello["protocol"]["minor"] = json!(hello::CURRENT.minor + 1);
        hello["capabilities"] = json!(["observe", "scrollback", "future"]);
        let bytes = serde_json::to_vec(&hello).unwrap();
        let request = br#"{"op":"attach_for","view":1}"#;
        for owner in [true, false] {
            let mut wire = Wire::new(&[SSH_HELLO, &bytes, request, b"\0\xff"]);
            let Some(Request::Ssh(client, req)) = Request::read(&mut wire, owner).unwrap() else {
                panic!("not a bridge request");
            };
            assert_eq!(client.name, "desk");
            assert_eq!(req, json!({"op":"attach_for","view":1}));
            assert_eq!(read_frame(&mut wire, MAX_REQUEST).unwrap(), b"\0\xff");
            let mut out = wire.output.as_slice();
            let reply = hello::negotiate(&json_frame(&mut out)).unwrap();
            assert!(out.is_empty());
            assert_eq!(reply.remote, hello::CURRENT);
            assert_eq!(reply.version, env!("CARGO_PKG_VERSION"));
            assert_eq!(reply.platform, std::env::consts::OS);
            assert_eq!(reply.capabilities.observe, cfg!(windows));
            assert!(reply.capabilities.scrollback);
            assert!(!reply.capabilities.install_key);
        }
    }

    #[test]
    fn old_marker_or_bad_hello_replies_once_without_consuming_an_operation() {
        let mut mismatch = greeting();
        mismatch["protocol"]["major"] = json!(hello::CURRENT.major + 1);
        for owner in [true, false] {
            for field in ["name", "app", "platform"] {
                let mut invalid = greeting();
                invalid["client"][field] = json!("../invalid");
                let bytes = serde_json::to_vec(&invalid).unwrap();
                assert!(read(owner, &[SSH_HELLO, &bytes, br#"{"op":"list"}"#]).is_none());
            }
            for (first, code) in [
                (mismatch.to_string(), "protocol_mismatch"),
                (r#"{"op":"watch"}"#.into(), "protocol_required"),
                ("x".repeat(hello::MAX_HELLO + 1), "protocol_required"),
            ] {
                let mut wire = Wire::new(&[SSH_HELLO, first.as_bytes(), br#"{"op":"stop"}"#]);
                assert!(Request::read(&mut wire, owner).unwrap().is_none());
                let mut out = wire.output.as_slice();
                assert_eq!(json_frame(&mut out), hello::rejection(code));
                assert!(out.is_empty());
                if first.len() <= hello::MAX_HELLO {
                    assert_eq!(json_frame(&mut wire)["op"], "stop");
                }
            }
            let mut wire = Wire::new(&[b"ReConsole/ssh/v1", br#"{"op":"stop"}"#]);
            assert!(Request::read(&mut wire, owner).unwrap().is_none());
            assert_eq!(json_frame(&mut wire)["op"], "stop");
            assert_eq!(
                json_frame(&mut wire.output.as_slice())["code"],
                "protocol_required"
            );
        }
    }

    #[test]
    fn neither_metadata_nor_a_second_frame_can_grant_owner_access() {
        let hello = greeting().to_string();
        for op in ["status", "stop", "clients"] {
            let local = json!({"op":op}).to_string();
            let local = local.as_bytes();
            assert!(matches!(
                (op, read(true, &[local]).unwrap()),
                ("status", Request::Status)
                    | ("stop", Request::Stop)
                    | ("clients", Request::Clients)
            ));
            assert!(read(false, &[local]).is_none());
            assert!(read(true, &[b"ReConsole/device/v1", local]).is_none());
            for owner in [true, false] {
                assert!(read(owner, &[SSH_HELLO, hello.as_bytes(), local]).is_none());
                assert!(read(owner, &[hello.as_bytes(), local]).is_none());
            }
        }
        assert!(matches!(
            read(true, &[br#"{"op":"list"}"#]),
            Some(Request::Local(_))
        ));
        let key = br#"{"op":"ssh.install_key"}"#;
        for owner in [true, false] {
            assert!(read(owner, &[key]).is_none());
            assert!(matches!(
                read(owner, &[SSH_HELLO, hello.as_bytes(), key]),
                Some(Request::Ssh(_, req)) if req["op"] == "ssh.install_key"
            ));
        }
    }

    #[test]
    fn only_ssh_attach_for_can_select_a_download_format() {
        let hello = greeting().to_string();
        let compressed = br#"{"op":"attach_for","compression":"zstd"}"#;
        assert!(read(true, &[compressed]).is_none());
        for owner in [true, false] {
            assert!(matches!(
                read(owner, &[SSH_HELLO, hello.as_bytes(), compressed]),
                Some(Request::Ssh(_, req)) if req["compression"] == "zstd"
            ));
            for op in [
                "start",
                "attach",
                "observe",
                "ssh.install_key",
                "history.page",
            ] {
                let request = json!({"op":op,"compression":"zstd"}).to_string();
                assert!(read(owner, &[SSH_HELLO, hello.as_bytes(), request.as_bytes()]).is_none());
            }
            for format in [json!(null), json!(true), json!(""), json!("gzip")] {
                let request = json!({"op":"attach_for","compression":format}).to_string();
                assert!(read(owner, &[SSH_HELLO, hello.as_bytes(), request.as_bytes()]).is_none());
            }
        }
        assert!(read(true, &[br#"{"op":"stop","compression":null}"#]).is_none());
    }

    #[test]
    fn frame_compression_is_an_explicit_ssh_request_only() {
        let hello = greeting().to_string();
        for op in ["list", "watch", "history.page", "snapshot", "observe"] {
            let request = json!({"op":op,"accept_zstd":true}).to_string();
            assert!(read(true, &[request.as_bytes()]).is_none());
            let supported = cfg!(windows) || !matches!(op, "snapshot" | "observe");
            for owner in [true, false] {
                let mut wire = Wire::new(&[SSH_HELLO, hello.as_bytes(), request.as_bytes()]);
                let result = Request::read(&mut wire, owner).unwrap();
                assert_eq!(matches!(result, Some(Request::Ssh(_, _))), supported);
                let ack = json_frame(&mut wire.output.as_slice());
                assert!(hello::negotiate(&ack).unwrap().capabilities.zstd_frames);
            }
        }
        for op in [
            "status.watch",
            "attach",
            "attach_for",
            "history.get",
            "history.set",
            "recent.list",
            "profile.list",
            "info",
            "start",
            "resize",
            "ssh.install_key",
            "new.op",
        ] {
            let request = json!({"op":op,"accept_zstd":true}).to_string();
            assert!(read(true, &[SSH_HELLO, hello.as_bytes(), request.as_bytes()]).is_none());
        }
        for value in [
            json!(false),
            json!(1),
            json!(null),
            json!("true"),
            json!([]),
        ] {
            let request = json!({"op":"list","accept_zstd":value}).to_string();
            assert!(read(true, &[request.as_bytes()]).is_none());
            assert!(read(false, &[SSH_HELLO, hello.as_bytes(), request.as_bytes()]).is_none());
        }
    }

    #[test]
    fn manager_enforces_negotiated_capabilities_and_rejects_identity_changes() {
        let mut hello = greeting();
        hello["capabilities"] = json!([]);
        let bytes = serde_json::to_vec(&hello).unwrap();
        for owner in [true, false] {
            for op in [
                json!({"op":"list","client":hello["client"]}),
                json!({"op":"watch","client":null}),
                json!({"op":"list","accept_zstd":true}),
                json!({"op":"hello"}),
                json!({"op":"attach_for","view":1}),
                json!({"op":"attach_for","compression":"zstd"}),
                json!({"op":"ssh.install_key"}),
                json!({"op":"recent.clear"}),
                json!({"op":"status.watch"}),
                json!({"op":"history.set"}),
                json!({"op":"snapshot"}),
            ] {
                let mut wire = Wire::new(&[SSH_HELLO, &bytes, op.to_string().as_bytes()]);
                assert!(Request::read(&mut wire, owner).unwrap().is_none());
                let mut out = wire.output.as_slice();
                assert_eq!(json_frame(&mut out)["ok"]["capabilities"], json!([]));
                assert!(json_frame(&mut out)["error"].is_string());
                assert!(out.is_empty());
            }
            assert!(matches!(
                read(owner, &[SSH_HELLO, &bytes, br#"{"op":"attach_for"}"#]),
                Some(Request::Ssh(_, _))
            ));
        }
    }

    #[test]
    fn occupant_is_bound_to_an_exact_relay_not_to_other_channels_with_the_same_labels() {
        let seats = Seats::default();
        let clients = Clients::default();
        let connect = |name: &str| {
            clients.track(Client {
                name: name.into(),
                app: "terminal".into(),
                platform: "android".into(),
            })
        };
        let first = connect("phone");
        let _same_login_watch = connect("phone");
        let old = seats.register(("work", 3), Some(&first)).unwrap();
        assert!(seats.occupant("other", 3).is_none());
        assert!(seats.occupant("work", 4).is_none());
        assert_eq!(seats.occupant("work", 3).unwrap().name, "phone");
        let next = connect("desktop");
        let current = seats.register(("work", 3), Some(&next)).unwrap();
        drop(old);
        assert_eq!(seats.occupant("work", 3).unwrap().name, "desktop");
        drop(current);
        assert!(seats.occupant("work", 3).is_none());
        let _last = seats.register(("work", 4), Some(&first)).unwrap();
        assert!(seats.register(("work", 4), None).is_none());
        assert!(seats.occupant("work", 4).is_none());
    }

    #[test]
    fn grouping_is_by_all_three_labels_and_only_counts_live_connections() {
        let clients = Clients::default();
        let track = |platform: &str| {
            let mut req = greeting();
            req["client"]["platform"] = json!(platform);
            req["extra"] = json!("not for display");
            let bytes = serde_json::to_vec(&req).unwrap();
            let Request::Ssh(client, _) =
                read(false, &[SSH_HELLO, &bytes, br#"{"op":"watch"}"#]).unwrap()
            else {
                panic!("not a bridge request");
            };
            clients.track(client)
        };
        let watch = track("linux");
        let second = track("linux");
        let other = track("windows");
        assert_eq!(
            json!(clients),
            json!([
                {"name":"desk","platform":"linux","app":"terraterm","connections":2},
                {"name":"desk","platform":"windows","app":"terraterm","connections":1}
            ])
        );
        drop(second);
        drop(other);
        assert_eq!(json!(clients)[0]["connections"], 1);
        drop(watch);
        assert_eq!(json!(clients), json!([]));
    }
}
