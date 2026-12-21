use crate::{invalid, ipc, read_frame, write_frame};
use reconsole_protocol::{client, credential, pipe};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

struct Service {
    scope: pipe::Namespace,
    directory: PathBuf,
    allow_ssh: bool,
    registry: Mutex<()>,
    workers: AtomicUsize,
}

fn string<'a>(request: &'a Value, field: &str) -> io::Result<&'a str> {
    request[field]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid("missing field"))
}

fn grid(req: &Value) -> io::Result<Value> {
    let cols = req["cols"]
        .as_u64()
        .filter(|v| (2..=500).contains(v))
        .ok_or_else(|| invalid("invalid cols"))?;
    let rows = req["rows"]
        .as_u64()
        .filter(|v| (2..=300).contains(v))
        .ok_or_else(|| invalid("invalid rows"))?;
    Ok(json!({"cols":cols,"rows":rows}))
}

impl Service {
    fn path(&self, name: &str, extension: &str) -> PathBuf {
        self.directory.join(format!("session-{name}.{extension}"))
    }

    fn start(&self, name: &str, req: &Value) -> io::Result<Value> {
        let args = req["command"]
            .as_array()
            .ok_or_else(|| invalid("expected command array"))?;
        let command: Vec<_> = args
            .iter()
            .map(|v| v.as_str().ok_or_else(|| invalid("invalid argument")))
            .collect::<io::Result<_>>()?;
        if command.first().is_none_or(|arg| arg.is_empty()) {
            return Err(invalid("missing program"));
        }
        let cwd = if req["cwd"].is_null() {
            std::env::current_dir()?
        } else {
            PathBuf::from(string(req, "cwd")?)
        };
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(invalid(
                "expected existing absolute working directory on server",
            ));
        }
        let history = string(req, "history")?;
        pipe::history_bytes(history)?;
        let launcher = std::env::current_exe()?.with_file_name("reconsole.exe");
        // Keep the record independent from the host. Never reconstruct a key from
        // a PID or a name: a replacement host must not inherit the registration.
        let record = self.path(name, "json");
        let key = self.path(name, "rckey");
        let mut file = File::create_new(&record).map_err(|e| {
            if e.kind() == ErrorKind::AlreadyExists {
                io::Error::new(
                    ErrorKind::AlreadyExists,
                    "name already registered; forget exited session first",
                )
            } else {
                e
            }
        })?;
        let metadata = json!({"name":name, "cwd":cwd, "command":command});
        let launch = (|| {
            file.write_all(&serde_json::to_vec(&metadata)?)?;
            file.sync_all()?;
            drop(file);
            let output = Command::new(launcher)
                .creation_flags(CREATE_NO_WINDOW)
                .current_dir(&cwd)
                .args([
                    "start",
                    name,
                    "--namespace",
                    self.scope.name(),
                    "--history",
                    history,
                    "--key-file",
                ])
                .arg(&key)
                .arg("--")
                .args(command)
                .output()?;
            if !output.status.success() {
                return Err(io::Error::other(
                    String::from_utf8_lossy(&output.stderr).trim().to_owned(),
                ));
            }
            Ok(())
        })();
        if let Err(e) = launch {
            if !key.try_exists()? {
                fs::remove_file(&record)?;
            }
            return Err(e);
        }
        self.info(name)
    }

    fn info(&self, name: &str) -> io::Result<Value> {
        let mut record: Value = serde_json::from_reader(File::open(self.path(name, "json"))?)?;
        let key = credential::load(&self.path(name, "rckey"), self.scope.prefix().as_bytes())?;
        let session = self.scope.session(name, Some(&key))?;
        let status = match client::control(session, "session.info", json!({})) {
            Ok(info) => {
                let attached = info["attached"] == true;
                record["host"] = info;
                if attached { "attached" } else { "detached" }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => "exited",
            Err(e) => {
                record["error"] = json!(e.to_string());
                "unavailable"
            }
        };
        record["status"] = json!(status);
        Ok(record)
    }

    fn list(&self) -> io::Result<Value> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let file = entry?.file_name();
            if let Some(name) = file
                .to_str()
                .and_then(|s| s.strip_prefix("session-"))
                .and_then(|s| s.strip_suffix(".json"))
                && pipe::valid_name(name)
            {
                entries.push(self.info(name).unwrap_or_else(
                    |e| json!({"name":name,"status":"unavailable","error":e.to_string()}),
                ));
            }
        }
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        Ok(Value::Array(entries))
    }

    fn dispatch(&self, stream: &mut ipc::Stream, req: &Value) -> io::Result<Reply> {
        let op = string(req, "op")?;
        match op {
            "status" => {
                return Ok(Reply::Data(
                    json!({"pid":std::process::id(),"service":self.scope.name(),"allow_ssh":self.allow_ssh}),
                ));
            }
            "stop" => return Ok(Reply::Stop),
            "list" => return self.list().map(Reply::Data),
            _ => {}
        }
        let name = string(req, "name")?.to_ascii_lowercase();
        if !pipe::valid_name(&name) {
            return Err(invalid("invalid session name"));
        }
        let name = name.as_str();
        if op == "info" {
            return self.info(name).map(Reply::Data);
        }
        if matches!(op, "start" | "forget") {
            let _lock = self.registry.lock().unwrap();
            if op == "start" {
                return self.start(name, req).map(Reply::Data);
            }
            if self.info(name)?["status"] != "exited" {
                return Err(invalid("only exited sessions can be forgotten"));
            }
            fs::remove_file(self.path(name, "json"))?;
            fs::remove_file(self.path(name, "rckey"))?;
            return Ok(Reply::Data(json!(true)));
        }
        let key = credential::load(&self.path(name, "rckey"), self.scope.prefix().as_bytes())?;
        let session = self.scope.session(name, Some(&key))?;
        let value = match op {
            "detach" => client::control(session, "session.detach", json!({}))?,
            "kill" => client::control(session, "session.terminate", json!({}))?,
            "resize" => client::control(session, "session.resize", grid(req)?)?,
            "snapshot" => {
                let mut snapshot = Vec::new();
                client::snapshot(&mut snapshot, session, "json")?;
                serde_json::from_slice(&snapshot)?
            }
            "attach" => {
                let params = if req.get("cols").is_some() || req.get("rows").is_some() {
                    grid(req)?
                } else {
                    json!({})
                };
                let (pid, vt) = client::attach(session, params)?;
                // After success only raw VT is legal, including on disconnect.
                if write_frame(stream, br#"{"ok":true}"#).is_ok() {
                    let _ = relay(stream, session, pid, vt);
                }
                return Ok(Reply::Streamed);
            }
            _ => return Err(invalid("unknown operation")),
        };
        Ok(Reply::Data(value))
    }

    fn handle(&self, mut stream: ipc::Stream) -> io::Result<()> {
        stream.set_read_timeout(5000);
        let req: Value = serde_json::from_slice(&read_frame(&mut stream, 65536)?)?;
        let (response, stop) = match self.dispatch(&mut stream, &req) {
            Ok(Reply::Streamed) => return Ok(()),
            Ok(Reply::Stop) => (json!({"ok":true}), true),
            Ok(Reply::Data(data)) => (json!({"ok":data}), false),
            Err(e) => (json!({"error":e.to_string()}), false),
        };
        let bytes = serde_json::to_vec(&response)?;
        if bytes.len() > 16 << 20 {
            return write_frame(&mut stream, br#"{"error":"response exceeds 16 MiB"}"#);
        }
        write_frame(&mut stream, &bytes)?;
        if stop {
            let _ = stream.read(&mut [0]);
            std::process::exit(0);
        }
        Ok(())
    }
}

enum Reply {
    Data(Value),
    Streamed,
    Stop,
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

fn relay(
    stream: &mut ipc::Stream,
    session: pipe::Session<'_>,
    pid: u32,
    vt: File,
) -> io::Result<()> {
    let mut output = stream.try_clone()?;
    stream.set_read_timeout(150);
    let closed = AtomicBool::new(false);
    thread::scope(|scope| {
        let writer = thread::Builder::new().spawn_scoped(scope, || {
            let mut buf = [0; 16384];
            while !closed.load(Ordering::Acquire) {
                match pipe::read(&vt, &mut buf, 150) {
                    Err(e) if e.kind() == ErrorKind::TimedOut => continue,
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if output.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
            closed.store(true, Ordering::Release);
        })?;
        let mut input = Input {
            stream,
            closed: &closed,
        };
        while let Ok(frame) = read_frame(&mut input, 65536) {
            let result = match frame.as_slice() {
                [0, bytes @ ..] if !bytes.is_empty() => pipe::write_all(&vt, bytes, 3000),
                [1, a, b, c, d] => client::request(
                    session,
                    "session.resize",
                    json!({"cols":u16::from_le_bytes([*a,*b]),"rows":u16::from_le_bytes([*c,*d])}),
                    Some(pid),
                    Instant::now() + client::TIMEOUT,
                )
                .map(drop),
                _ => break,
            };
            if result.is_err() {
                break;
            }
        }
        closed.store(true, Ordering::Release);
        writer
            .join()
            .map_err(|_| io::Error::other("VT relay failed"))
    })
}

pub fn serve(name: &str, allow_ssh: bool) -> io::Result<()> {
    let mut listener = ipc::Listener::new(name, allow_ssh)?;
    let scope = pipe::Namespace::current(name)?;
    let local =
        std::env::var_os("LOCALAPPDATA").ok_or_else(|| invalid("LOCALAPPDATA unavailable"))?;
    let directory = Path::new(&local)
        .join("ReConsole-Service")
        .join(scope.prefix().trim_end_matches('.'));
    fs::create_dir_all(&directory)?;
    let service = Arc::new(Service {
        scope,
        directory,
        allow_ssh,
        registry: Mutex::new(()),
        workers: AtomicUsize::new(0),
    });
    loop {
        let stream = match listener.accept() {
            Ok(stream) => stream,
            Err(e) => {
                eprintln!("accept: {e}");
                continue;
            }
        };
        if service.workers.load(Ordering::Relaxed) >= 128 {
            continue;
        }
        let owner = service.clone();
        service.workers.fetch_add(1, Ordering::Relaxed);
        if thread::Builder::new()
            .spawn(move || {
                let _ = owner.handle(stream);
                owner.workers.fetch_sub(1, Ordering::Relaxed);
            })
            .is_err()
        {
            service.workers.fetch_sub(1, Ordering::Relaxed);
        }
    }
}
