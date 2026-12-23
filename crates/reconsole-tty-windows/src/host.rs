//! OpenConsole local v1 client. This is separate from the ReConsole service wire.
//! See the [local v1 protocol](https://github.com/rede97/openconsole-rs/blob/v0.1.0/docs/architecture.md).
use crate::DirectHost;
use crate::credential::Secret;
use crate::ipc::{HostProcess, Identity, Stream};
use reconsole_tty::{
    Capabilities, HistoryPage, authenticate_client, read_page, read_reply, read_snapshot,
    read_user_reply, valid_name, write_request,
};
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
    pub host: DirectHost,
}

impl Namespace {
    pub fn current(name: &str, host: DirectHost) -> io::Result<Self> {
        if !valid_name(name) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let identity = match host {
            DirectHost::Adjacent => Identity::current()?,
            DirectHost::Embedded => Identity::current()?.with_embedded_host()?,
        };
        let owner = identity.user()?;
        let logon = identity.logon()?;
        let name = name.to_ascii_lowercase();
        let prefix = format!("reconsole.v1.{owner}.{logon}.{name}.");
        Ok(Self {
            host,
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

    pub fn session<'a>(&'a self, name: &'a str, key: Option<&'a Secret>) -> Session<'a> {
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
    key: Option<&'a Secret>,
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
    ) -> io::Result<(Stream, HostProcess)> {
        let path = CString::new(format!(
            r"\\.\pipe\{}{}.{channel}",
            self.scope.prefix,
            self.name.to_ascii_lowercase()
        ))?;
        let (stream, host) = self
            .scope
            .identity
            .open_host_process(&path, expected, deadline)?;
        if let Some(key) = self.key {
            let mut proof = Deadline {
                stream: &stream,
                end: deadline.min(Instant::now() + Duration::from_millis(1500)),
            };
            authenticate_client(
                &mut proof,
                path.to_bytes(),
                host.id(),
                std::process::id(),
                key,
            )?;
        }
        Ok((stream, host))
    }

    // Close ctl before opening the reserved pipe, but keep the process pinned.
    fn request(
        &self,
        method: &str,
        params: Value,
        expected: Option<u32>,
        deadline: Instant,
    ) -> io::Result<(HostProcess, Value)> {
        let (stream, host) = self.connect("ctl", expected, deadline)?;
        let mut ctl = Deadline {
            stream: &stream,
            end: deadline,
        };
        write_request(&mut ctl, method, &params)?;
        let reply = if self.key.is_some() {
            read_reply
        } else {
            read_user_reply
        };
        let value = reply(
            &mut ctl,
            method,
            host.id(),
            &self.scope.name,
            &self.scope.owner,
            self.name,
        )?;
        for extension in ["scrollback", "activity"] {
            if value.get(extension).is_some() && params.get(extension).is_none() {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "unsolicited terminal framing",
                ));
            }
        }
        Ok((host, value))
    }

    pub fn info(&self, expected: Option<u32>, deadline: Instant) -> io::Result<Value> {
        self.request("session.info", json!({}), expected, deadline)
            .map(|(_, info)| info)
    }

    pub fn action(&self, method: &str, params: Value, expected: Option<u32>) -> io::Result<()> {
        self.request(method, params, expected, Instant::now() + TIMEOUT)
            .map(drop)
    }

    pub fn attach(
        &self,
        params: Value,
        expected: Option<u32>,
        deadline: Instant,
    ) -> io::Result<(HostProcess, Stream, Capabilities)> {
        let (host, info) = self.request("session.attach", params, expected, deadline)?;
        let caps = Capabilities::negotiate(&info)?;
        let (vt, _) = self.connect("vt", Some(host.id()), deadline)?;
        Ok((host, vt, caps))
    }

    fn export<T>(
        &self,
        method: &str,
        channel: &str,
        params: Value,
        expected: Option<u32>,
        read: impl FnOnce(&mut Deadline<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        let (host, _) = self.request(method, params, expected, deadline)?;
        let (stream, _) = self.connect(channel, Some(host.id()), deadline)?;
        read(&mut Deadline {
            stream: &stream,
            end: deadline,
        })
    }

    pub fn snapshot(&self) -> io::Result<Value> {
        self.export(
            "session.snapshot",
            "snap",
            json!({"format":"json"}),
            None,
            |input| read_snapshot(input),
        )
    }

    pub fn history_page(
        &self,
        pid: u32,
        session_id: &str,
        generation: u64,
        before: u64,
        rows: usize,
    ) -> io::Result<HistoryPage> {
        self.export(
            "session.history",
            "hist",
            json!({
                "format":"lines", "session_id":session_id,
                "generation":generation, "before":before, "rows":rows
            }),
            Some(pid),
            |input| read_page(input, session_id, generation, before, rows),
        )
    }
}
