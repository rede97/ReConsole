//! Listener::accept verifies the account and client image. Its owner flag
//! permits local RPC, but a bridge may also share the owner's logon.
use reconsole_protocol::{MAX_REQUEST, SSH_HELLO, read_frame};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read};
use std::sync::{Arc, Mutex};

pub(super) enum Request {
    Status,
    Stop,
    Clients,
    Local(Value),
    Ssh(Client, Value),
}

impl Request {
    pub(super) fn read(input: &mut impl Read, owner: bool) -> io::Result<Self> {
        let first = read_frame(input, MAX_REQUEST)?;
        if first == SSH_HELLO {
            let bytes = read_frame(input, MAX_REQUEST)?;
            let mut req: Value = serde_json::from_slice(&bytes)?;
            crate::check_ssh_request(&req)?;
            let client = serde_json::from_value(req["client"].take())?;
            return Ok(Self::Ssh(client, req));
        }
        if !owner {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "SSH marker required",
            ));
        }
        let req: Value = serde_json::from_slice(&first)?;
        if req.get("client").is_some() || req["op"] == "ssh.install_key" {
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
    use reconsole_protocol::write_frame;
    use serde_json::json;

    fn read(owner: bool, frames: &[&[u8]]) -> io::Result<Request> {
        let mut wire = Vec::new();
        for frame in frames {
            write_frame(&mut wire, frame)?;
        }
        Request::read(&mut wire.as_slice(), owner)
    }

    fn remote(op: &str) -> Value {
        json!({"op":op,"client":{"name":"desk","platform":"linux","app":"terraterm"}})
    }

    #[test]
    fn marker_requires_valid_metadata_even_on_the_owner_logon() {
        let good = serde_json::to_vec(&remote("watch")).unwrap();
        for owner in [true, false] {
            assert!(matches!(
                read(owner, &[SSH_HELLO, &good]),
                Ok(Request::Ssh(_, req)) if req["op"] == "watch"
            ));
            assert!(read(owner, &[&good]).is_err());
            assert!(read(owner, &[SSH_HELLO, br#"{"op":"list"}"#]).is_err());
            for field in ["name", "platform", "app"] {
                let mut bad = remote("watch");
                bad["client"][field] = json!("../invalid");
                let bytes = serde_json::to_vec(&bad).unwrap();
                assert!(read(owner, &[SSH_HELLO, &bytes]).is_err());
            }
        }
    }

    #[test]
    fn neither_metadata_nor_a_second_frame_can_grant_owner_access() {
        for op in ["status", "stop", "clients"] {
            let local = serde_json::to_vec(&json!({"op":op})).unwrap();
            let ssh = serde_json::to_vec(&remote(op)).unwrap();
            assert!(matches!(
                (op, read(true, &[&local]).unwrap()),
                ("status", Request::Status)
                    | ("stop", Request::Stop)
                    | ("clients", Request::Clients)
            ));
            assert!(read(false, &[&local]).is_err());
            assert!(read(true, &[b"ReConsole/device/v1", &local]).is_err());
            for owner in [true, false] {
                assert!(read(owner, &[SSH_HELLO, &ssh]).is_err());
            }
        }
        let key = serde_json::to_vec(&remote("ssh.install_key")).unwrap();
        for owner in [true, false] {
            assert!(read(owner, &[br#"{"op":"ssh.install_key"}"#]).is_err());
            assert!(matches!(
                read(owner, &[SSH_HELLO, &key]),
                Ok(Request::Ssh(_, req)) if req["op"] == "ssh.install_key"
            ));
        }
    }

    #[test]
    fn grouping_is_by_all_three_labels_and_only_counts_live_connections() {
        let clients = Clients::default();
        let track = |platform: &str| {
            let mut req = remote("watch");
            req["client"]["platform"] = json!(platform);
            req["extra"] = json!("not for display");
            let bytes = serde_json::to_vec(&req).unwrap();
            let Request::Ssh(client, _) = read(false, &[SSH_HELLO, &bytes]).unwrap() else {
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
