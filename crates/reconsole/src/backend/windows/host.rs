//! Authenticated requests and PID-bound data channels for local v1 hosts.
use super::credential::Secret;
use super::ipc::{HostProcess, Stream};
use reconsole_platform_windows::host::{AUTH_TIMEOUT, Namespace};
use reconsole_tty::{
    Capabilities, HistoryPage, MAX_REPLY, authenticate_client, read_history, read_page, read_reply,
    read_snapshot, read_user_reply, write_request,
};
use serde_json::{Value, json};
use std::io::{self, ErrorKind, Write};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED};

pub(super) const TIMEOUT: Duration = Duration::from_secs(5);
pub(super) type Attachment = (HostProcess, Stream, Capabilities);

pub(super) struct Session<'a> {
    pub scope: &'a Namespace,
    pub name: &'a str,
    pub key: Option<&'a Secret>,
}

impl<'a> Session<'a> {
    pub fn new(scope: &'a Namespace, name: &'a str, key: Option<&'a Secret>) -> Self {
        Self { scope, name, key }
    }
    fn connect(
        &self,
        channel: &str,
        expected: Option<u32>,
        deadline: Instant,
    ) -> io::Result<(Stream, HostProcess)> {
        let path = self.scope.pipe_name(self.name, channel)?;
        let (stream, host) = self
            .scope
            .identity()
            .open_host_process(&path, expected, deadline)?;
        if let Some(key) = self.key {
            authenticate_client(
                &mut stream.deadline(deadline.min(Instant::now() + AUTH_TIMEOUT)),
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
        let mut ctl = stream.deadline(deadline);
        write_request(&mut ctl, method, &params).map_err(control_error)?;
        let reply = if self.key.is_some() {
            read_reply
        } else {
            read_user_reply
        };
        let value = reply(
            &mut ctl,
            method,
            host.id(),
            self.scope.name(),
            self.scope.owner(),
            self.name,
        )
        .map_err(control_error)?;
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
        let (host, mut info) = self.request("session.info", json!({}), expected, deadline)?;
        if let Ok(start) = host.started_at_ms() {
            info["started_at_ms"] = start.into();
        }
        Ok(info)
    }

    pub fn resize(&self, cols: u16, rows: u16, expected: Option<u32>) -> io::Result<()> {
        self.request(
            "session.resize",
            json!({"cols":cols,"rows":rows}),
            expected,
            Instant::now() + TIMEOUT,
        )
        .map(drop)
    }

    pub fn configure_serial(&self, settings: &crate::serial::Settings) -> io::Result<()> {
        self.request(
            "session.configure_serial",
            serde_json::to_value(settings)?,
            None,
            Instant::now() + TIMEOUT,
        )
        .map(drop)
    }

    pub fn detach(&self) -> io::Result<()> {
        self.request("session.detach", json!({}), None, Instant::now() + TIMEOUT)
            .map(drop)
    }

    pub fn terminate(&self, expected: Option<u32>, attached: Option<bool>) -> io::Result<()> {
        let (method, params) = crate::backend::termination(attached);
        self.request(method, params, expected, Instant::now() + TIMEOUT)
            .map(drop)
    }

    pub fn attach(
        &self,
        params: Value,
        expected: Option<u32>,
        deadline: Instant,
    ) -> io::Result<Attachment> {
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
        read: impl FnOnce(Stream, Instant) -> io::Result<T>,
    ) -> io::Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        let (host, _) = self.request(method, params, expected, deadline)?;
        let (stream, _) = self.connect(channel, Some(host.id()), deadline)?;
        read(stream, deadline)
    }

    pub fn write_snapshot(&self, format: &str, out: impl Write) -> io::Result<()> {
        self.export(
            "session.snapshot",
            "snap",
            json!({"format":format}),
            None,
            |stream, deadline| {
                read_history(
                    &mut stream.deadline(deadline),
                    &mut SnapshotSink {
                        out,
                        remaining: MAX_REPLY,
                    },
                )
            },
        )
    }

    pub fn write_history(
        &self,
        format: &str,
        limit: Option<usize>,
        mut out: impl Write,
    ) -> io::Result<()> {
        let mut params = json!({"format":format});
        if let Some(limit) = limit {
            params["limit"] = json!(limit);
        }
        self.export("session.history", "hist", params, None, |mut stream, _| {
            // The selection budget does not bound encoded bytes or the speed of
            // a local output device. Time out stalled reads, not the entire dump.
            stream.set_read_timeout(TIMEOUT.as_millis() as u32);
            read_history(&mut stream, &mut out)
        })
    }

    pub fn snapshot(&self, expected: Option<u32>) -> io::Result<Value> {
        // v1 has one export slot per page. A service subscription can overlap
        // another process's viewer; contend only for this PID-bound read, never
        // repeat an attachment, authentication failure or unguarded lookup.
        let until = Instant::now() + Duration::from_millis(200);
        let mut delay = Duration::from_millis(4);
        loop {
            let page = self.export(
                "session.snapshot",
                "snap",
                json!({"format":"json"}),
                expected,
                |stream, deadline| read_snapshot(&mut stream.deadline(deadline)),
            );
            if expected.is_none()
                || !page
                    .as_ref()
                    .is_err_and(|e| e.kind() == ErrorKind::ResourceBusy)
                || Instant::now() + delay >= until
            {
                return page;
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(32));
        }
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
            |stream, deadline| {
                read_page(
                    &mut stream.deadline(deadline),
                    session_id,
                    generation,
                    before,
                    rows,
                )
            },
        )
    }
}

// An OS-only request sent to a keyed endpoint is closed before JSON-RPC.
// Never infer a different auth mode or retry it as an unauthenticated peer.
fn control_error(error: io::Error) -> io::Error {
    if matches!(
        error.kind(),
        ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe
    ) || matches!(
        error.raw_os_error().map(|n| n as u32),
        Some(ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
    ) {
        io::Error::new(
            error.kind(),
            "host closed the control connection; check the session authentication mode and key file",
        )
    } else {
        error
    }
}

// Streaming snapshots share the history chunk codec but have an aggregate cap.
struct SnapshotSink<W> {
    out: W,
    remaining: usize,
}

impl<W: Write> Write for SnapshotSink<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::Error::new(ErrorKind::InvalidData, "snapshot too large"));
        }
        let n = self.out.write(bytes)?;
        self.remaining -= n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}
