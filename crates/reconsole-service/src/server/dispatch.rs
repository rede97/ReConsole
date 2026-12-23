//! Service RPC boundary. Neither the SDK nor the host understands service requests.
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
    Ok((
        dimension("cols").ok_or_else(|| invalid("invalid cols"))?,
        dimension("rows").ok_or_else(|| invalid("invalid rows"))?,
    ))
}

fn start(runtime: &Runtime, name: &str, req: &Value) -> io::Result<Reply> {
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
    let history = crate::history::bytes(string(req, "history")?).map_err(invalid)?;
    let mut builder = runtime.session(name).history(history);
    if !req["cwd"].is_null() {
        builder = builder.cwd(string(req, "cwd")?);
    }
    Reply::data(builder.start(program, &args)?.info()?)
}

pub(super) fn dispatch(runtime: &Runtime, req: &Value) -> io::Result<Reply> {
    let op = string(req, "op")?;
    if op == "list" {
        return Reply::data(runtime.sessions()?);
    }
    if op == "watch" && req.get("name").is_none() {
        return Ok(Reply::Watch(None));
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
        return start(runtime, name, req);
    }
    let session = runtime.get(name)?;
    match op {
        "info" => return Reply::data(session.info()?),
        "snapshot" => return Reply::data(session.snapshot()?),
        "forget" => session.forget()?,
        "detach" => session.detach()?,
        "kill" => session.terminate()?,
        "resize" => {
            let (cols, rows) = grid(req)?;
            session.resize(cols, rows)?;
        }
        "attach" => {
            let terminal = if req.get("cols").is_some() || req.get("rows").is_some() {
                let (cols, rows) = grid(req)?;
                session.attach_sized(cols, rows)?
            } else {
                session.attach()?
            };
            return Ok(Reply::Attached(terminal));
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
    }
}
