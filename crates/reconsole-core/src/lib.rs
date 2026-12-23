//! Per-user session registry. Platform backends own process creation, identity,
//! credential storage, and the terminal stream; the registry never owns a PTY.
use reconsole_protocol::valid_name;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub trait Terminal: Send + Sync {
    fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize>;
    fn input(&self, bytes: &[u8]) -> io::Result<()>;
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
}

pub trait SessionBackend {
    type Stream: Terminal;
    fn directory(&self) -> &Path;
    fn has_credential(&self, name: &str) -> io::Result<bool>;
    fn start(&self, name: &str, cwd: &Path, args: &[&str], history: &str) -> io::Result<()>;
    fn forget(&self, name: &str) -> io::Result<()>;
    fn info(&self, name: &str) -> io::Result<Option<Value>>;
    fn snapshot(&self, name: &str) -> io::Result<Value>;
    fn detach(&self, name: &str) -> io::Result<()>;
    fn terminate(&self, name: &str) -> io::Result<()>;
    fn resize(&self, name: &str, cols: u16, rows: u16) -> io::Result<()>;
    fn attach(&self, name: &str, size: Option<(u16, u16)>) -> io::Result<Self::Stream>;
}

pub enum Reply<T> {
    Data(Value),
    Attached(T),
    /// Subscribe to one normalized session name or the complete registry.
    Watch(Option<String>),
}

pub struct Registry<B> {
    backend: B,
    mutation: Mutex<()>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn string<'a>(req: &'a Value, field: &str) -> io::Result<&'a str> {
    req[field]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid("missing field"))
}

fn grid(req: &Value) -> io::Result<(u16, u16)> {
    let cols = req["cols"]
        .as_u64()
        .filter(|n| (2..=500).contains(n))
        .ok_or_else(|| invalid("invalid cols"))?;
    let rows = req["rows"]
        .as_u64()
        .filter(|n| (2..=300).contains(n))
        .ok_or_else(|| invalid("invalid rows"))?;
    Ok((cols as u16, rows as u16))
}

impl<B: SessionBackend> Registry<B> {
    pub fn new(backend: B) -> io::Result<Self> {
        fs::create_dir_all(backend.directory())?;
        Ok(Self {
            backend,
            mutation: Mutex::new(()),
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.backend
            .directory()
            .join(format!("session-{name}.json"))
    }

    fn start(&self, name: &str, req: &Value) -> io::Result<Value> {
        let command = req["command"]
            .as_array()
            .ok_or_else(|| invalid("expected command array"))?
            .iter()
            .map(|v| v.as_str().ok_or_else(|| invalid("invalid argument")))
            .collect::<io::Result<Vec<_>>>()?;
        if command.first().is_none_or(|s| s.is_empty()) {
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
        if self.backend.has_credential(name)? {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "credential already exists; forget exited session first",
            ));
        }
        let record = self.path(name);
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
        let save = (|| -> io::Result<()> {
            serde_json::to_writer(&mut file, &json!({"name":name,"cwd":cwd,"command":command}))?;
            file.flush()?;
            file.sync_all()
        })();
        drop(file);
        if let Err(e) = save.and_then(|_| self.backend.start(name, &cwd, &command, history)) {
            // A short-lived child can exit after the host commits its key but
            // before our readiness probe. Preserve the record for `forget`.
            if !self.backend.has_credential(name)? {
                fs::remove_file(record)?;
            }
            return Err(e);
        }
        self.info(name)
    }

    fn info(&self, name: &str) -> io::Result<Value> {
        let mut record: Value = serde_json::from_reader(File::open(self.path(name))?)?;
        record["status"] = json!(match self.backend.info(name) {
            Ok(Some(info)) => {
                let status = if info["attached"] == true {
                    "attached"
                } else {
                    "detached"
                };
                record["host"] = info;
                status
            }
            Ok(None) => "exited",
            Err(e) => {
                record["error"] = json!(e.to_string());
                "unavailable"
            }
        });
        Ok(record)
    }

    fn visit_names(&self, mut visit: impl FnMut(&str)) -> io::Result<()> {
        for entry in fs::read_dir(self.backend.directory())? {
            let file = entry?.file_name();
            if let Some(name) = file
                .to_str()
                .and_then(|s| s.strip_prefix("session-"))
                .and_then(|s| s.strip_suffix(".json"))
                && valid_name(name)
            {
                visit(name);
            }
        }
        Ok(())
    }

    /// Sample only registered, requested hosts. Never load command lines or
    /// working directories, acquire the interactive seat, or read screen text.
    pub fn statuses(&self, selected: impl Fn(&str) -> bool) -> io::Result<BTreeMap<String, Value>> {
        let mut rows = BTreeMap::new();
        self.visit_names(|name| {
            if !selected(name) {
                return;
            }
            let row = match self.backend.info(name) {
                Ok(Some(mut host)) => {
                    let status = if host["attached"] == true {
                        "attached"
                    } else {
                        "detached"
                    };
                    if let Some(fields) = host.as_object_mut() {
                        fields.retain(|key, _| {
                            matches!(key.as_str(), "pid" | "cols" | "rows" | "telemetry")
                        });
                    }
                    let mut row = json!({"name":name, "status":status});
                    row["host"] = host;
                    row
                }
                Ok(None) => json!({"name":name, "status":"exited"}),
                Err(_) => json!({"name":name, "status":"unavailable"}),
            };
            rows.insert(name.to_owned(), row);
        })?;
        Ok(rows)
    }

    fn list(&self) -> io::Result<Value> {
        let mut entries = Vec::new();
        self.visit_names(|name| {
            entries.push(self.info(name).unwrap_or_else(
                |e| json!({"name":name,"status":"unavailable","error":e.to_string()}),
            ));
        })?;
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        Ok(Value::Array(entries))
    }

    pub fn dispatch(&self, req: &Value) -> io::Result<Reply<B::Stream>> {
        let op = string(req, "op")?;
        if op == "list" {
            return self.list().map(Reply::Data);
        }
        if op == "watch" && req.get("name").is_none() {
            return Ok(Reply::Watch(None));
        }
        let name = string(req, "name")?.to_ascii_lowercase();
        if !valid_name(&name) {
            return Err(invalid("invalid session name"));
        }
        if op == "watch" {
            return Ok(Reply::Watch(Some(name)));
        }
        let name = name.as_str();
        match op {
            "info" => return self.info(name).map(Reply::Data),
            "start" | "forget" => {
                let _guard = self.mutation.lock().unwrap();
                if op == "start" {
                    return self.start(name, req).map(Reply::Data);
                }
                if self.info(name)?["status"] != "exited" {
                    return Err(invalid("only exited sessions can be forgotten"));
                }
                self.backend.forget(name)?;
                fs::remove_file(self.path(name))?;
            }
            "detach" => self.backend.detach(name)?,
            "kill" => self.backend.terminate(name)?,
            "resize" => {
                let (cols, rows) = grid(req)?;
                self.backend.resize(name, cols, rows)?;
            }
            "snapshot" => return self.backend.snapshot(name).map(Reply::Data),
            "attach" => {
                let size = (req.get("cols").is_some() || req.get("rows").is_some())
                    .then(|| grid(req))
                    .transpose()?;
                return self.backend.attach(name, size).map(Reply::Attached);
            }
            _ => return Err(invalid("unknown operation")),
        }
        Ok(Reply::Data(Value::Bool(true)))
    }
}
