use crate::{CONTROL_LIMIT, MAX_HISTORY_BYTES, MAX_PAGE_ROWS, valid_grid, valid_session_id};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};

fn invalid() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "invalid terminal host v1 control message",
    )
}

// serde_json::Value normally keeps the last duplicate key. Don't let two
// decoders disagree on the operation, its arguments, or the host identity.
struct Control<const RESULT: bool = false>(Value);

impl<'de, const RESULT: bool> Deserialize<'de> for Control<RESULT> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields<const IS_RESULT: bool>;
        impl<'de, const IS_RESULT: bool> Visitor<'de> for Fields<IS_RESULT> {
            type Value = Control<IS_RESULT>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON control value")
            }

            // Preserve a malformed params value through envelope decoding so
            // the server can return -32602 with the caller's numeric ID.
            fn visit_seq<A: de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                Value::deserialize(de::value::SeqAccessDeserializer::new(seq)).map(Control)
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(Control(Value::from(value)))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(Control(Value::from(value)))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(Control(Value::from(value)))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
                Ok(Control(Value::from(value)))
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(Control(Value::Bool(value)))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(Control(Value::Null))
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value = match key.as_str() {
                        "result" => map.next_value::<Control<true>>()?.0,
                        "params" | "error" | "serial" | "mode" => map.next_value::<Control>()?.0,
                        // A request has a numeric version, a result has an identity object.
                        "scrollback" if IS_RESULT => map.next_value::<Control>()?.0,
                        _ => map.next_value::<Value>()?,
                    };
                    if fields.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate control field"));
                    }
                }
                Ok(Control(Value::Object(fields)))
            }
        }
        d.deserialize_any(Fields::<RESULT>)
    }
}

enum Rejection {
    Read(io::Error),
    Syntax,
    Envelope(Value),
    Params(Value, ParamError),
}

impl From<Rejection> for io::Error {
    fn from(error: Rejection) -> Self {
        match error {
            Rejection::Read(e) => e,
            Rejection::Syntax | Rejection::Envelope(_) => invalid(),
            Rejection::Params(_, reason) => reason.into(),
        }
    }
}

fn rejected_envelope(mut value: Value) -> Rejection {
    let id = if value["id"].is_number() {
        value["id"].take()
    } else {
        Value::Null
    };
    Rejection::Envelope(id)
}

fn read_line(input: &mut impl Read) -> Result<Value, Rejection> {
    let mut buf = [0; CONTROL_LIMIT];
    let mut used = 0;
    while used < buf.len() {
        let count = match input.read(&mut buf[used..]) {
            Ok(0) => return Err(Rejection::Read(ErrorKind::UnexpectedEof.into())),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            other => other.map_err(Rejection::Read)?,
        };
        let end = used + count;
        if let Some(offset) = buf[used..end].iter().position(|&b| b == b'\n') {
            if offset + 1 != count {
                return Err(Rejection::Envelope(Value::Null));
            }
            let Control(value): Control = serde_json::from_slice(&buf[..end]).map_err(|e| {
                if e.is_data() {
                    Rejection::Envelope(Value::Null)
                } else {
                    Rejection::Syntax
                }
            })?;
            if value["jsonrpc"] != "2.0" {
                return Err(rejected_envelope(value));
            }
            return Ok(value);
        }
        used = end;
    }
    Err(Rejection::Envelope(Value::Null))
}

#[derive(Serialize)]
#[serde(untagged)]
enum Body<'a> {
    Request { method: &'a str, params: &'a Value },
    Success { result: &'a Value },
    Failure { error: Fault<'a> },
}

#[derive(Serialize)]
struct Fault<'a> {
    code: i64,
    message: &'a str,
}

#[derive(Serialize)]
struct Message<'a> {
    jsonrpc: &'static str,
    id: &'a Value,
    #[serde(flatten)]
    body: Body<'a>,
}

fn write_line(out: &mut impl Write, id: &Value, body: Body<'_>) -> io::Result<()> {
    let mut buf = [0; CONTROL_LIMIT];
    let mut dst = &mut buf[..CONTROL_LIMIT - 1];
    serde_json::to_writer(
        &mut dst,
        &Message {
            jsonrpc: "2.0",
            id,
            body,
        },
    )
    .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "control message too large"))?;
    let end = CONTROL_LIMIT - 1 - dst.len();
    buf[end] = b'\n';
    out.write_all(&buf[..=end])?;
    out.flush()
}

fn grid(params: &Value) -> Option<(u16, u16)> {
    let cols = u16::try_from(params["cols"].as_u64()?).ok()?;
    let rows = u16::try_from(params["rows"].as_u64()?).ok()?;
    valid_grid(cols, rows).then_some((cols, rows))
}

enum ParamError {
    Invalid,
    Stale,
}

impl From<ParamError> for io::Error {
    fn from(_: ParamError) -> Self {
        io::Error::new(ErrorKind::InvalidInput, "invalid terminal host params")
    }
}

fn check_params(method: &str, params: &Value) -> Result<(), ParamError> {
    let count = match params {
        Value::Object(fields) => fields.len(),
        Value::Null => 0,
        _ => return Err(ParamError::Invalid),
    };
    let valid = match method {
        "session.info" | "session.detach" | "session.terminate" => count == 0,
        "session.terminate_if" => count == 1 && params["attached"].is_boolean(),
        "session.attach" => {
            let scrollback = params.get("scrollback");
            let activity = params.get("activity");
            let extensions = usize::from(scrollback.is_some()) + usize::from(activity.is_some());
            scrollback.is_none_or(|v| v.as_u64() == Some(1))
                && activity.is_none_or(|v| v.as_u64() == Some(1))
                && (count == extensions || count == extensions + 2 && grid(params).is_some())
        }
        "session.resize" => count == 2 && grid(params).is_some(),
        "session.configure_serial" => crate::serial::Settings::deserialize(params)
            .is_ok_and(|settings| settings.validate().is_ok()),
        "session.history" if params["format"] == "lines" => {
            let id = params["session_id"].as_str().ok_or(ParamError::Invalid)?;
            let valid = count == 5
                && params["generation"].is_u64()
                && params["before"].is_u64()
                && params["rows"]
                    .as_u64()
                    .is_some_and(|n| (1..=MAX_PAGE_ROWS as u64).contains(&n));
            // Older hosts may have used another ID format. A well-shaped
            // page request naming one of them refers to a stale session.
            if valid && !valid_session_id(id) {
                return Err(ParamError::Stale);
            }
            valid
        }
        "session.snapshot" | "session.history" => {
            let format = params.get("format");
            let limit = params.get("limit");
            count == usize::from(format.is_some()) + usize::from(limit.is_some())
                && format.is_none_or(|v| v == "text" || v == "json")
                && limit.is_none_or(|v| {
                    method == "session.history"
                        && v.as_u64()
                            .is_some_and(|n| (1..=MAX_HISTORY_BYTES as u64).contains(&n))
                })
        }
        // A server can return -32601 with the original ID for unknown methods.
        _ => true,
    };
    valid.then_some(()).ok_or(ParamError::Invalid)
}

/// Send one v1 control request with numeric ID 1. Attach accepts an optional
/// `cols`/`rows` pair and independently optional `scrollback: 1` and
/// `activity: 1`; resize requires just the grid. Snapshot and history support
/// `format: "text"` (default) or `"json"`; only history accepts `limit`.
/// `session.history` with `format: "lines"` requires `session_id`, `generation`,
/// `before` and `rows` (1–128) instead. Decode the export with [`crate::read_page`].
pub fn write_request(out: &mut impl Write, method: &str, params: &Value) -> io::Result<()> {
    check_params(method, params)?;
    write_line(out, &Value::from(1), Body::Request { method, params })
}

/// Read one complete JSON-RPC request. Returns the whole object including
/// the original numeric ID. Invalid v1 parameters produce `InvalidInput`;
/// unknown method names are passed through for a `-32601` response.
pub fn read_request(input: &mut impl Read) -> io::Result<Value> {
    decode_request(input).map_err(Into::into)
}

/// Read and validate a request for dispatch by a v1 host. On rejection,
/// pass the returned `(id, code, message)` to [`write_reply`] as an error.
/// The ID is null only when no unambiguous numeric ID could be recovered.
/// A lines request naming a different host lifetime must also be rejected
/// by the host with `-32005`, even for a well-formed session ID.
pub fn read_server_request(input: &mut impl Read) -> Result<Value, (Value, i64, &'static str)> {
    decode_request(input).map_err(|error| match error {
        Rejection::Read(e) if e.kind() == ErrorKind::UnexpectedEof => {
            (Value::Null, -32600, "incomplete request")
        }
        Rejection::Read(_) => (Value::Null, -32700, "read failed"),
        Rejection::Syntax => (Value::Null, -32700, "invalid JSON"),
        Rejection::Envelope(id) => (id, -32600, "expected JSON-RPC 2.0 request with numeric id"),
        Rejection::Params(id, ParamError::Invalid) => (id, -32602, "invalid params"),
        Rejection::Params(id, ParamError::Stale) => (id, -32005, "session changed"),
    })
}

fn decode_request(input: &mut impl Read) -> Result<Value, Rejection> {
    let mut request = read_line(input)?;
    let Some(method) = request["method"].as_str() else {
        return Err(rejected_envelope(request));
    };
    if !request["id"].is_number()
        || request.get("result").is_some()
        || request.get("error").is_some()
    {
        return Err(rejected_envelope(request));
    }
    if let Err(reason) = check_params(method, &request["params"]) {
        return Err(Rejection::Params(request["id"].take(), reason));
    }
    Ok(request)
}

/// Reply with either a result or a JSON-RPC error. Use the request's numeric
/// ID, or null for an error when no request ID could be decoded.
pub fn write_reply(
    out: &mut impl Write,
    id: &Value,
    result: Result<&Value, (i64, &str)>,
) -> io::Result<()> {
    if !(id.is_number() || (id.is_null() && result.is_err())) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let body = match result {
        Ok(result) => Body::Success { result },
        Err((code, message)) => Body::Failure {
            error: Fault { code, message },
        },
    };
    write_line(out, id, body)
}

/// Read the reply to [`write_request`]. Supply the independently verified
/// host PID, namespace, OS owner and requested name. All reservations require
/// a key-authenticated identity; successful actions return exactly `true`.
/// A not-ready host returns `WouldBlock`, an unavailable method `Unsupported`.
pub fn read_reply(
    input: &mut impl Read,
    method: &str,
    pid: u32,
    namespace: &str,
    owner: &str,
    name: &str,
) -> io::Result<Value> {
    verified_reply(input, method, pid, namespace, owner, name, "key")
}

/// Read a reply **only** for an explicitly chosen user-scope connection.
/// The transport must still verify the OS peer, host image and PID on every
/// channel. Never retry a failed key authentication with this function.
/// As with [`read_reply`], actions return `true` rather than identity records.
pub fn read_user_reply(
    input: &mut impl Read,
    method: &str,
    pid: u32,
    namespace: &str,
    owner: &str,
    name: &str,
) -> io::Result<Value> {
    verified_reply(input, method, pid, namespace, owner, name, "user")
}

fn verified_reply(
    input: &mut impl Read,
    method: &str,
    pid: u32,
    namespace: &str,
    owner: &str,
    name: &str,
    auth: &str,
) -> io::Result<Value> {
    let mut reply = read_line(input)?;
    if reply["id"] != 1 || reply.get("method").is_some() || reply.get("params").is_some() {
        return Err(invalid());
    }
    if let Some(error) = reply.get("error") {
        if reply.get("result").is_some() {
            return Err(invalid());
        }
        let kind = match error["code"].as_i64().ok_or_else(invalid)? {
            -32601 => ErrorKind::Unsupported,
            -32602 => ErrorKind::InvalidInput,
            -32002 => ErrorKind::WouldBlock,
            -32001 | -32004 => ErrorKind::ResourceBusy,
            -32005 => ErrorKind::InvalidData, // session name reused
            _ => ErrorKind::Other,
        };
        let Value::String(message) = reply["error"]["message"].take() else {
            return Err(invalid());
        };
        return Err(io::Error::new(kind, message));
    }
    let result = reply["result"].take();
    let valid = match method {
        "session.info" | "session.attach" | "session.snapshot" | "session.history" => {
            result["pid"] == pid
                && result["auth"] == auth
                && result["namespace"] == namespace
                && result["owner"] == owner
                && result["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
        }
        "session.resize" | "session.detach" | "session.terminate" | "session.terminate_if" => {
            result == true
        }
        "session.configure_serial" => auth == "key" && result == true,
        _ => false,
    };
    if !valid {
        return Err(invalid());
    }
    Ok(result)
}
