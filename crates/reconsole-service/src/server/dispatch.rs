//! Service RPC boundary. Neither the SDK nor the host understands service requests.
use super::fs;
use crate::invalid;
use reconsole::{Runtime, Terminal};
use serde::Serialize;
use serde_json::Value;
use std::io;

pub(super) enum Reply {
    Data(Vec<u8>),
    Attached(Terminal),
    Watch(Option<String>),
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

fn start(runtime: &Runtime, name: &str, req: &Value) -> io::Result<reconsole::Session> {
    let command = req["command"]
        .as_array()
        .ok_or_else(|| invalid("expected command array"))?;
    let (program, args) = command
        .split_first()
        .ok_or_else(|| invalid("missing program"))?;
    let program = program.as_str().ok_or_else(|| invalid("missing program"))?;
    let args = args
        .iter()
        .map(|v| v.as_str().ok_or_else(|| invalid("invalid argument")))
        .collect::<io::Result<Vec<_>>>()?;
    let history = reconsole::parse_history(string(req, "history")?)?;
    let mut builder = runtime.session(name).history(history);
    if !req["cwd"].is_null() {
        builder = builder.cwd(string(req, "cwd")?);
    }
    builder.start(program, &args)
}

pub(super) fn dispatch(runtime: &Runtime, req: &Value) -> io::Result<Reply> {
    let op = string(req, "op")?;
    match op {
        "fs.roots" => return fs::roots(),
        "fs.home" => return fs::home(),
        "fs.list" => return fs::list(string(req, "path")?, req),
        "fs.stat" => return fs::stat(string(req, "path")?),
        "list" => return Reply::data(runtime.sessions()?),
        "watch" if req.get("name").is_none() => return Ok(Reply::Watch(None)),
        _ => {}
    }
    let name = string(req, "name")?;
    // A subscription may precede registration; do not look up a host here.
    if op == "watch" {
        if !reconsole_protocol::valid_name(name) {
            return Err(invalid("invalid session name"));
        }
        return Ok(Reply::Watch(Some(name.to_ascii_lowercase())));
    }
    if op == "start" {
        return Reply::data(start(runtime, name, req)?.info()?);
    }
    if matches!(op, "run" | "attach" | "open") {
        let sized = req.get("cols").is_some() || req.get("rows").is_some();
        let size = sized.then(|| grid(req)).transpose()?;
        let session = if op == "run" {
            start(runtime, name, req)?
        } else {
            runtime.get(name)?
        };
        let terminal = match (op, size) {
            ("open", Some((cols, rows))) => session.open_sized(cols, rows)?,
            ("open", None) => session.open()?,
            (_, Some((cols, rows))) => session.attach_sized(cols, rows)?,
            (_, None) => session.attach()?,
        };
        return Ok(Reply::Attached(terminal));
    }
    let session = runtime.get(name)?;
    match op {
        "restart" => {
            session.restart()?;
            return Reply::data(session.info()?);
        }
        "info" => return Reply::data(session.info()?),
        "snapshot" => return Reply::data(session.snapshot()?),
        "forget" => session.forget()?,
        "detach" => session.detach()?,
        "kill" => session.terminate()?,
        "resize" => {
            let (cols, rows) = grid(req)?;
            session.resize(cols, rows)?;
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
    fn rejects_overflowing_or_incomplete_dimensions() {
        assert!(grid(&json!({"cols":65616, "rows":24})).is_err());
        assert!(grid(&json!({"cols":80})).is_err());
        assert!(grid(&json!({"cols":1,"rows":24})).is_err());
        assert!(grid(&json!({"cols":80,"rows":301})).is_err());
    }
}
