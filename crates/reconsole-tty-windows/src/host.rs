//! OpenConsole local v1 client. This is separate from the ReConsole service wire.
//! See the [local v1 protocol](https://github.com/rede97/openconsole-rs/blob/v0.1.0/docs/architecture.md).
use crate::credential::Secret;
use crate::ipc::{Identity, Stream};
use reconsole_tty::{authenticate_client, read_reply, read_snapshot, valid_name, write_request};
use serde_json::{Value, json};
use std::ffi::CString;
use std::io::{self, ErrorKind, Read, Write};
use std::time::{Duration, Instant};

pub(super) const TIMEOUT: Duration = Duration::from_secs(5);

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

// Recompute the remaining budget for each partial operation, including all
// chunks of a snapshot. Stream's ordinary Read/Write timeouts are per call.
struct Deadline<'a> {
    stream: &'a Stream,
    end: Instant,
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read_for(buf, crate::ipc::remaining(self.end)?)
    }
}

impl Write for Deadline<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.send(buf, self.end)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // send waits for overlapped completion; there is no userspace buffer.
        Ok(())
    }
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
        let mut proof = Deadline {
            stream: &stream,
            end: deadline.min(Instant::now() + Duration::from_millis(1500)),
        };
        authenticate_client(
            &mut proof,
            path.to_bytes(),
            pid,
            std::process::id(),
            self.key,
        )?;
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
        let mut ctl = Deadline {
            stream: &stream,
            end: deadline,
        };
        write_request(&mut ctl, method, &params)?;
        let value = read_reply(
            &mut ctl,
            method,
            pid,
            &self.scope.name,
            &self.scope.owner,
            self.name,
        )?;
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
        read_snapshot(&mut Deadline {
            stream: &snapshot,
            end: deadline,
        })
    }
}
