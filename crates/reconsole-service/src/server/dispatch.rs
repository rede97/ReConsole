//! Service RPC boundary. Neither the SDK nor the host understands service requests.
use super::{fs, history, launchers};
use crate::invalid;
use reconsole::{Profile, Runtime, Session, SessionInfo, View};
use reconsole_protocol::valid_name;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::path::Path;

pub(super) enum Reply {
    Data(Vec<u8>),
    Attached(View),
    Watch(Option<String>),
    HostStatus,
    #[cfg(windows)]
    Observe(Session, u32),
}

impl Reply {
    // Serialize the response directly, without copying a screen into another JSON tree.
    pub(super) fn data<T: Serialize>(ok: T) -> io::Result<Self> {
        #[derive(Serialize)]
        struct Response<T> {
            ok: T,
        }
        Ok(Self::Data(serde_json::to_vec(&Response { ok })?))
    }
}

fn string<'a>(req: &'a Value, field: &str) -> io::Result<&'a str> {
    req[field]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid("missing field"))
}

fn grid(req: &Value) -> io::Result<(u16, u16)> {
    let dimension = |field: &str| req[field].as_u64().and_then(|n| u16::try_from(n).ok());
    let cols = dimension("cols").ok_or_else(|| invalid("invalid cols"))?;
    let rows = dimension("rows").ok_or_else(|| invalid("invalid rows"))?;
    // Validate before an interactive create can leave a registered program.
    if !reconsole::valid_grid(cols, rows) {
        return Err(invalid("invalid terminal grid"));
    }
    Ok((cols, rows))
}

fn host_pid(req: &Value) -> io::Result<u32> {
    req["pid"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n != 0)
        .ok_or_else(|| invalid("expected a nonzero host PID"))
}

fn recent_id(req: &Value) -> io::Result<&str> {
    req["id"]
        .as_str()
        .filter(|id| valid_name(id))
        .ok_or_else(|| invalid("invalid recent launch ID"))
}

fn directory(req: &Value) -> io::Result<Option<&str>> {
    // Older SSH clients send null when no working directory is selected.
    match &req["cwd"] {
        Value::Null => Ok(None),
        Value::String(path) if Path::new(path).is_absolute() && !path.contains('\0') => {
            Ok(Some(path))
        }
        _ => Err(invalid("expected an absolute working directory on server")),
    }
}

// Old managers require a numeric history string. A new client sends zero
// alongside history_default so an older Unix host can still start the shell.
fn history_override(req: &Value) -> io::Result<Option<usize>> {
    let bytes = req
        .get("history")
        .map(|_| reconsole::parse_history(string(req, "history")?))
        .transpose()?;
    match req.get("history_default") {
        None | Some(Value::Bool(false)) => Ok(bytes),
        Some(Value::Bool(true)) if bytes.unwrap_or_default() == 0 => Ok(None),
        _ => Err(invalid(
            "expected a byte budget or the service history default",
        )),
    }
}

fn launch_profile(runtime: &Runtime, req: &Value) -> io::Result<Session> {
    let target = match (directory(req)?, req.get("port")) {
        (cwd, None) => cwd,
        (None, Some(Value::String(port))) if !port.is_empty() && !Path::new(port).is_absolute() => {
            Some(port.as_str())
        }
        _ => return Err(invalid("select a shell directory or a COM port, not both")),
    };
    runtime.launch_profile(
        string(req, "alias")?,
        target.map(Path::new),
        history_override(req)?,
    )
}

struct Launch<'a> {
    name: Option<&'a str>,
    cwd: Option<&'a str>,
    remember: bool,
    history: Option<usize>,
    program: &'a str,
    args: Vec<&'a str>,
}

impl<'a> Launch<'a> {
    fn parse(req: &'a Value) -> io::Result<Self> {
        let name = match req.get("name") {
            None => None,
            Some(Value::String(name)) if valid_name(name) => Some(name.as_str()),
            _ => return Err(invalid("invalid session name")),
        };
        let remember = match req.get("remember") {
            None => true,
            Some(Value::Bool(value)) => *value,
            _ => return Err(invalid("remember must be a boolean")),
        };
        let cwd = directory(req)?;
        let history = history_override(req)?;
        let command = req["command"]
            .as_array()
            .ok_or_else(|| invalid("expected command array"))?;
        let (program, args) = command
            .split_first()
            .ok_or_else(|| invalid("missing program"))?;
        let program = program
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("missing program"))?;
        let args = args
            .iter()
            .map(|v| v.as_str().ok_or_else(|| invalid("invalid argument")))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            name,
            cwd,
            remember,
            history,
            program,
            args,
        })
    }

    fn start(self, runtime: &Runtime) -> io::Result<Session> {
        let mut builder = match self.name {
            Some(name) => runtime.session(name),
            None => runtime.launch(),
        };
        if let Some(cwd) = self.cwd {
            builder = builder.cwd(cwd);
        }
        builder
            .remember(self.remember)
            .history(self.history)
            .start(self.program, &self.args)
    }
}

// Session details are opt-in. Never enrich list, watch, launch or status events
// with per-seat labels. A legacy, unpinned info request retains its old shape.
fn info(service: &super::Service, name: &str, req: &Value) -> io::Result<Reply> {
    #[derive(Serialize)]
    struct Detail<'a> {
        #[serde(flatten)]
        session: &'a SessionInfo,
        #[serde(skip_serializing_if = "Option::is_none")]
        occupant: Option<&'a super::access::Client>,
        #[cfg(windows)]
        observers: usize,
    }

    let expected = req.get("pid").map(|_| host_pid(req)).transpose()?;
    let session = service.runtime.get(name)?.info()?;
    let Some(pid) = expected else {
        return Reply::data(session);
    };
    let host = session
        .host
        .as_ref()
        .filter(|host| host.pid == pid)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "selected host is no longer running",
            )
        })?;
    let occupant = if host.attached {
        service.seats.occupant(&session.name, pid)
    } else {
        None
    };
    Reply::data(Detail {
        session: &session,
        occupant: occupant.as_deref(),
        #[cfg(windows)]
        observers: service.observers.count(&session.name, pid),
    })
}

pub(super) fn dispatch(service: &super::Service, req: &Value) -> io::Result<Reply> {
    let runtime = &service.runtime;
    let op = string(req, "op")?;
    if (op.starts_with("recent.")
        || op.starts_with("profile.")
        || matches!(op, "history.get" | "history.set"))
        && req.get("name").is_some()
    {
        return Err(invalid("catalog operations do not accept a session name"));
    }
    match op {
        "history.get" => return Reply::data(serde_json::json!({"rows":runtime.history_rows()?})),
        "history.set" => return history::configure(runtime, req),
        "history.page" => return service.views.page(req),
        "profile.list" => return launchers::list(req, runtime.profiles()?),
        "profile.create" => {
            runtime.create_profile(&Profile::deserialize(&req["profile"])?)?;
            return Reply::data(true);
        }
        "profile.update" => {
            runtime.update_profile(
                &Profile::deserialize(&req["old"])?,
                &Profile::deserialize(&req["profile"])?,
            )?;
            return Reply::data(true);
        }
        "profile.remove" => {
            runtime.remove_profile(&Profile::deserialize(&req["old"])?)?;
            return Reply::data(true);
        }
        "recent.list" => return Reply::data(runtime.recent()?),
        "recent.remove" => {
            runtime.forget_recent(recent_id(req)?)?;
            return Reply::data(true);
        }
        "recent.clear" => {
            runtime.clear_recent()?;
            return Reply::data(true);
        }
        "fs.roots" => return fs::roots(),
        "fs.home" => return fs::home(),
        "fs.list" => return fs::list(string(req, "path")?, req),
        "fs.stat" => return fs::stat(string(req, "path")?),
        "list" => return Reply::data(runtime.sessions()?),
        "status.watch" => {
            if req.as_object().is_none_or(|fields| fields.len() != 1) {
                return Err(invalid("status.watch accepts no arguments"));
            }
            return Ok(Reply::HostStatus);
        }
        "watch" if req.get("name").is_none() => return Ok(Reply::Watch(None)),
        #[cfg(windows)]
        "observe" => {
            let pid = host_pid(req)?;
            return Ok(Reply::Observe(runtime.get(string(req, "name")?)?, pid));
        }
        #[cfg(not(windows))]
        "observe" => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "screen observation requires a Windows host",
            ));
        }
        _ => {}
    }
    if matches!(
        op,
        "start"
            | "run"
            | "recent.start"
            | "recent.run"
            | "profile.start"
            | "profile.run"
            | "attach"
            | "attach_for"
            | "open"
    ) {
        let sized = req.get("cols").is_some() || req.get("rows").is_some();
        let size = sized.then(|| grid(req)).transpose()?;
        let session = match op {
            "start" | "run" => Launch::parse(req)?.start(runtime)?,
            "recent.start" | "recent.run" => runtime.replay(recent_id(req)?)?,
            "profile.start" | "profile.run" => launch_profile(runtime, req)?,
            _ => runtime.get(string(req, "name")?)?,
        };
        if op == "attach_for"
            && let Some(version) = req.get("view")
        {
            if version.as_u64() != Some(1) {
                return Err(invalid("unsupported terminal view version"));
            }
            let (cols, rows) = size.ok_or_else(|| invalid("a terminal view requires a grid"))?;
            let pid = host_pid(req)?;
            let view = session.attach_view_for(pid, cols, rows)?;
            return Ok(Reply::Attached(view));
        }
        let terminal = match (op, size) {
            ("start" | "recent.start" | "profile.start", _) => return Reply::data(session.info()?),
            ("open", Some((cols, rows))) => session.open_sized(cols, rows)?,
            ("open", None) => session.open()?,
            ("attach_for", _) => session.attach_for(host_pid(req)?, size)?,
            ("attach", _) if req.get("pid").is_some() => {
                return Err(invalid("use attach_for to select a host PID"));
            }
            (_, Some((cols, rows))) => session.attach_sized(cols, rows)?,
            (_, None) => session.attach()?,
        };
        return Ok(Reply::Attached(terminal.into()));
    }
    let name = string(req, "name")?;
    // A subscription may precede registration; do not look up a host here.
    if op == "watch" {
        if !valid_name(name) {
            return Err(invalid("invalid session name"));
        }
        return Ok(Reply::Watch(Some(name.to_ascii_lowercase())));
    }
    // Unknown operations must not probe a named session.
    let session = || runtime.get(name);
    match op {
        "restart" => {
            let session = session()?;
            session.restart()?;
            return Reply::data(session.info()?);
        }
        "info" => return info(service, name, req),
        "snapshot" => return Reply::data(session()?.snapshot()?),
        "forget" => session()?.forget()?,
        "detach" => session()?.detach()?,
        "kill_for" => {
            let pid = host_pid(req)?;
            let attached = req["attached"]
                .as_bool()
                .ok_or_else(|| invalid("expected a boolean attached state"))?;
            session()?.terminate_if(pid, attached)?;
        }
        "kill" if req.get("pid").is_some() || req.get("attached").is_some() => {
            return Err(invalid("use kill_for to check the host and attachment"));
        }
        "kill" => session()?.terminate()?,
        "resize" => {
            let (cols, rows) = grid(req)?;
            session()?.resize(cols, rows)?;
        }
        _ => return Err(invalid("unknown operation")),
    }
    Reply::data(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn omitted_name_creates_a_new_instance_but_null_is_not_a_name() {
        let mut req = json!({"command":["tool", "", "two words"], "history":"0"});
        let launch = Launch::parse(&req).unwrap();
        assert_eq!(launch.name, None);
        assert!(launch.remember);
        assert_eq!(launch.args, ["", "two words"]);
        for name in [Value::Null, json!(""), json!("../work"), json!(false)] {
            req["name"] = name;
            assert!(Launch::parse(&req).is_err());
        }
        req["name"] = json!("work");
        req["cwd"] = Value::Null;
        let named = Launch::parse(&req).unwrap();
        assert_eq!(named.name, Some("work"));
        assert_eq!(named.cwd, None);
        assert!(named.remember);
    }

    #[test]
    fn launch_opt_out_is_boolean_and_independent_of_scrollback() {
        let mut req = json!({"command":["tool"], "history":"1MiB", "remember":false});
        let launch = Launch::parse(&req).unwrap();
        assert!(!launch.remember);
        assert_eq!(launch.history, Some(1024 * 1024));
        for bad in [Value::Null, json!(0), json!("false")] {
            req["remember"] = bad;
            assert!(Launch::parse(&req).is_err());
        }
        req["remember"] = json!(true);
        for bad in [json!(""), json!("relative"), json!(false)] {
            req["cwd"] = bad;
            assert!(Launch::parse(&req).is_err());
        }
    }

    #[test]
    fn explicit_zero_opts_out_while_legacy_compatible_default_inherits() {
        assert_eq!(history_override(&json!({})).unwrap(), None);
        assert_eq!(history_override(&json!({"history":"0"})).unwrap(), Some(0));
        assert_eq!(
            history_override(&json!({"history":"0MiB","history_default":true})).unwrap(),
            None
        );
        for req in [
            json!({"history_default":1}),
            json!({"history":null}),
            json!({"history":"1MiB","history_default":true}),
            json!({"history":"65MiB"}),
        ] {
            assert!(history_override(&req).is_err());
        }
    }

    #[test]
    fn recent_ids_are_opaque_strings_not_indices_or_paths() {
        assert_eq!(recent_id(&json!({"id":"A_b-2"})).unwrap(), "A_b-2");
        for id in [
            Value::Null,
            json!(1),
            json!(""),
            json!("../x"),
            json!("a".repeat(65)),
        ] {
            assert!(recent_id(&json!({"id":id})).is_err());
        }
    }

    #[test]
    fn host_pid_never_truncates_or_coerces_a_stale_selection() {
        assert_eq!(host_pid(&json!({"pid":u32::MAX})).unwrap(), u32::MAX);
        for req in [
            json!({}),
            json!({"pid":null}),
            json!({"pid":"42"}),
            json!({"pid":-1}),
            json!({"pid":0}),
            json!({"pid":2.5}),
            json!({"pid":4294967297_u64}),
        ] {
            assert!(host_pid(&req).is_err());
        }
    }

    #[test]
    fn rejects_overflowing_or_incomplete_dimensions() {
        assert!(grid(&json!({"cols":65616, "rows":24})).is_err());
        assert!(grid(&json!({"cols":80})).is_err());
        assert!(grid(&json!({"cols":1,"rows":24})).is_err());
        assert!(grid(&json!({"cols":80,"rows":301})).is_err());
    }
}
