//! OpenConsole local v1 client. This is separate from the ReConsole service wire.
//! https://github.com/rede97/openconsole-rs/blob/v0.1.0/docs/architecture.md
use crate::credential::Secret;
use crate::ipc::{Identity, Stream};
use hmac::{Hmac, KeyInit, Mac};
use reconsole_protocol::{MAX_REPLY, valid_name};
use serde_json::{Value, json};
use sha2::Sha256;
use std::ffi::{CStr, CString};
use std::io::{self, ErrorKind};
use std::time::{Duration, Instant};

pub(super) const TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_LIMIT: usize = 4096;
const CHUNK_LIMIT: usize = 32 * 1024;

pub(super) struct Namespace {
    identity: Identity,
    owner: String,
    pub name: String,
    pub prefix: String,
}

impl Namespace {
    pub fn current(name: &str) -> io::Result<Self> {
        if !valid_name(name) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let identity = Identity::current()?;
        let owner = identity.user()?;
        let logon = identity.logon()?;
        let name = name.to_ascii_lowercase();
        let prefix = format!("reconsole.v1.{owner}.{logon}.{name}.");
        Ok(Self {
            identity,
            owner,
            name,
            prefix,
        })
    }

    pub fn validate(&self, name: &str) -> io::Result<()> {
        if !valid_name(name) || self.prefix.len() + name.len() + 14 > 256 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid session name",
            ));
        }
        Ok(())
    }

    pub fn session<'a>(&'a self, name: &'a str, key: &'a Secret) -> Session<'a> {
        Session {
            scope: self,
            name,
            key,
        }
    }
}

pub(super) struct Session<'a> {
    scope: &'a Namespace,
    name: &'a str,
    key: &'a Secret,
}

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid OpenConsole v1 reply")
}
fn denied() -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        "OpenConsole authentication failed",
    )
}

fn authenticate(
    pipe: &Stream,
    path: &CStr,
    pid: u32,
    key: &Secret,
    deadline: Instant,
) -> io::Result<()> {
    let deadline = deadline.min(Instant::now() + Duration::from_millis(1500));
    let mut hello = [0; 36];
    hello[..4].copy_from_slice(b"RC1\n");
    getrandom::fill(&mut hello[4..]).map_err(|e| io::Error::other(e.to_string()))?;
    pipe.send(&hello, deadline)?;
    let mut reply = [0; 64];
    pipe.receive(&mut reply, deadline)?;
    let mut transcript = Hmac::<Sha256>::new_from_slice(&key[..]).expect("32-byte HMAC key");
    transcript.update(b"ReConsole/v1\0");
    transcript.update(path.to_bytes());
    transcript.update(&pid.to_le_bytes());
    transcript.update(&std::process::id().to_le_bytes());
    transcript.update(&hello[4..]);
    transcript.update(&reply[..32]);
    let mut server = transcript.clone();
    server.update(b"server");
    server.verify_slice(&reply[32..]).map_err(|_| denied())?;
    transcript.update(b"client");
    pipe.send(&transcript.finalize().into_bytes(), deadline)?;
    let mut ack = [0];
    pipe.receive(&mut ack, deadline)?;
    if ack != [1] {
        return Err(denied());
    }
    Ok(())
}

impl Session<'_> {
    fn connect(
        &self,
        channel: &str,
        expected: Option<u32>,
        deadline: Instant,
    ) -> io::Result<(Stream, u32)> {
        let path = CString::new(format!(
            r"\\.\pipe\{}{}.{channel}",
            self.scope.prefix,
            self.name.to_ascii_lowercase()
        ))?;
        let (stream, pid) = self.scope.identity.open_host(&path, expected, deadline)?;
        authenticate(&stream, &path, pid, self.key, deadline)?;
        Ok((stream, pid))
    }

    // Only the kernel-reported PID is used to bind subsequent VT and snapshot channels.
    fn request(
        &self,
        method: &str,
        params: Value,
        expected: Option<u32>,
        deadline: Instant,
    ) -> io::Result<(u32, Value)> {
        let (stream, pid) = self.connect("ctl", expected, deadline)?;
        let mut line =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))?;
        line.push(b'\n');
        stream.send(&line, deadline)?;
        let mut buf = [0; CONTROL_LIMIT];
        let mut end = 0;
        loop {
            if end == buf.len() {
                return Err(invalid());
            }
            let n = stream.read_for(&mut buf[end..], crate::ipc::remaining(deadline)?)?;
            if n == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            end += n;
            if buf[end - 1] == b'\n' {
                break;
            }
        }
        drop(stream);
        let mut reply: Value = serde_json::from_slice(&buf[..end])?;
        if reply["jsonrpc"] != "2.0" || reply["id"] != 1 {
            return Err(invalid());
        }
        if let Some(err) = reply.get("error") {
            let kind = if err["code"] == -32002 {
                ErrorKind::WouldBlock
            } else {
                ErrorKind::Other
            };
            return Err(io::Error::new(
                kind,
                err["message"].as_str().ok_or_else(invalid)?.to_owned(),
            ));
        }
        let value = reply["result"].take();
        if matches!(
            method,
            "session.info" | "session.snapshot" | "session.attach"
        ) {
            if value["pid"] != pid
                || value["auth"] != "key"
                || value["namespace"] != self.scope.name
                || value["owner"] != self.scope.owner
                || !value["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(self.name))
            {
                return Err(invalid());
            }
        } else if value != true {
            return Err(invalid());
        }
        Ok((pid, value))
    }

    pub fn info(&self, expected: Option<u32>, deadline: Instant) -> io::Result<Value> {
        self.request("session.info", json!({}), expected, deadline)
            .map(|(_, info)| info)
    }

    pub fn action(&self, method: &str, params: Value, expected: Option<u32>) -> io::Result<()> {
        self.request(method, params, expected, Instant::now() + TIMEOUT)
            .map(drop)
    }

    pub fn attach(&self, params: Value) -> io::Result<(u32, Stream)> {
        let (pid, _) = self.request("session.attach", params, None, Instant::now() + TIMEOUT)?;
        let (vt, _) = self.connect("vt", Some(pid), Instant::now() + TIMEOUT)?;
        Ok((pid, vt))
    }

    pub fn snapshot(&self) -> io::Result<Value> {
        let (pid, _) = self.request(
            "session.snapshot",
            json!({"format":"json"}),
            None,
            Instant::now() + TIMEOUT,
        )?;
        let deadline = Instant::now() + TIMEOUT;
        let (snapshot, _) = self.connect("snap", Some(pid), deadline)?;
        let mut data = Vec::new();
        loop {
            let mut header = [0; 4];
            snapshot.receive(&mut header, deadline)?;
            let n = u32::from_le_bytes(header) as usize;
            if n == 0 {
                break;
            }
            let start = data.len();
            if n > CHUNK_LIMIT || n > MAX_REPLY - start {
                return Err(invalid());
            }
            data.resize(start + n, 0);
            snapshot.receive(&mut data[start..], deadline)?;
        }
        Ok(serde_json::from_slice(&data)?)
    }
}
