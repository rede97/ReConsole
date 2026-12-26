use super::*;
use serde_json::{Value, json};
use std::io::{self, ErrorKind, Read, Write};

mod view;

#[test]
fn reservations_require_the_verified_key_host() {
    let mut info = json!({
        "pid":123, "auth":"key", "namespace":"editor", "owner":"S-1-5-21-9",
        "name":"Shell", "cols":120, "rows":30, "attached":false, "history":{}
    });
    for method in [
        "session.info",
        "session.attach",
        "session.snapshot",
        "session.history",
    ] {
        let mut wire = Vec::new();
        write_reply(&mut wire, &json!(1), Ok(&info)).unwrap();
        let read =
            |pid, ns, owner, name| read_reply(&mut wire.as_slice(), method, pid, ns, owner, name);
        assert_eq!(read(123, "editor", "S-1-5-21-9", "shell").unwrap(), info);
        for bad in [
            read(124, "editor", "S-1-5-21-9", "shell"),
            read(123, "other", "S-1-5-21-9", "shell"),
            read(123, "editor", "S-1-5-21-8", "shell"),
            read(123, "editor", "S-1-5-21-9", "other"),
        ] {
            assert_eq!(bad.unwrap_err().kind(), ErrorKind::InvalidData);
        }
    }
    info["auth"] = json!("user");
    let mut wire = Vec::new();
    write_reply(&mut wire, &json!(1), Ok(&info)).unwrap();
    assert_eq!(
        read_reply(
            &mut wire.as_slice(),
            "session.info",
            123,
            "editor",
            "S-1-5-21-9",
            "shell"
        )
        .unwrap_err()
        .kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn only_unambiguous_v1_replies_can_succeed_or_be_retried() {
    let read =
        |mut line: &[u8]| read_reply(&mut line, "session.resize", 123, "editor", "owner", "shell");
    for line in [
        r#"{"jsonrpc":"2.0","id":2,"result":true}"#,
        r#"{"jsonrpc":"2.0","id":2,"id":1,"result":true}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":false}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"message":"not ready"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":true,"error":{"code":-32002,"message":"not ready"}}"#,
    ] {
        assert_eq!(
            read(format!("{line}\n").as_bytes()).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    for (code, kind) in [
        (-32002, ErrorKind::WouldBlock),
        (-32601, ErrorKind::Unsupported),
    ] {
        let mut wire = Vec::new();
        write_reply(&mut wire, &json!(1), Err((code, "host error"))).unwrap();
        assert_eq!(read(&wire).unwrap_err().kind(), kind);
    }
    assert_eq!(
        read(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":true}\n").unwrap(),
        Value::Bool(true)
    );
}

#[test]
fn control_limits_include_the_newline_and_reject_multiple_records() {
    let mut wire = Vec::new();
    write_request(&mut wire, "session.attach", &json!({"cols":500,"rows":2})).unwrap();
    assert_eq!(wire.pop(), Some(b'\n'));
    wire.resize(CONTROL_LIMIT - 1, b' ');
    assert_eq!(
        read_request(&mut wire.as_slice()).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    wire.push(b'\n');
    assert_eq!(
        read_request(&mut wire.as_slice()).unwrap()["params"]["cols"],
        500
    );
    wire.insert(0, b' ');
    assert_eq!(
        read_request(&mut wire.as_slice()).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    let mut lines = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session.info\"}\n{}\n".as_slice();
    assert_eq!(
        read_request(&mut lines).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    let mut out = Vec::new();
    let err = write_reply(
        &mut out,
        &json!(1),
        Err((-32600, &"x".repeat(CONTROL_LIMIT))),
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(out.is_empty());
}

#[test]
fn reject_invalid_reservations_before_dispatch() {
    for (method, params) in [
        ("session.attach", json!({"rows":24})),
        ("session.terminate_if", json!({})),
        ("session.terminate_if", json!({"attached":"false"})),
        ("session.terminate_if", json!({"attached":false, "pid":1})),
        ("session.terminate", json!({"attached":false})),
        ("session.resize", json!({"cols":65538,"rows":24})),
        ("session.snapshot", json!({"format":"json","limit":1})),
        ("session.history", json!({"format":"binary"})),
        ("session.history", json!({"limit":0})),
        ("session.history", json!({"limit":MAX_HISTORY_BYTES + 1})),
    ] {
        let line = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":7,"method":method,"params":params})
        );
        assert_eq!(
            read_request(&mut line.as_bytes()).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
}

#[test]
fn exports_preserve_utf8_across_chunks_and_require_a_terminator() {
    let mut text = "a".repeat(CHUNK_LIMIT - 1);
    text.push('界');
    let mut chunks = Vec::new();
    write_history(&mut chunks, &mut text.as_bytes()).unwrap();
    let mut bytes = Vec::new();
    read_history(&mut chunks.as_slice(), &mut bytes).unwrap();
    assert_eq!(bytes, text.as_bytes());
    let snapshot = json!({"text":text, "page":"alternate", "cursor":{"x":3,"y":0,"visible":true}});
    chunks.clear();
    write_snapshot(&mut chunks, &snapshot).unwrap();
    assert_eq!(read_snapshot(&mut chunks.as_slice()).unwrap(), snapshot);
    chunks.pop();
    assert_eq!(
        read_snapshot(&mut chunks.as_slice()).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    let header = (CHUNK_LIMIT as u32 + 1).to_le_bytes();
    assert_eq!(
        read_snapshot(&mut header.as_slice()).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    for mut wire in [
        &[1, 0, 0, 0, 0xe7, 0, 0, 0, 0][..],
        &[1, 0, 0, 0, 0xff, 0, 0, 0, 0][..],
    ] {
        assert_eq!(
            read_history(&mut wire, &mut io::sink()).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}

// Two OS pipes exercise the real bidirectional proof without a listener.
struct Duplex(io::PipeReader, io::PipeWriter);
impl Read for Duplex {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl Write for Duplex {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.1.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.1.flush()
    }
}

#[test]
fn proofs_are_bound_to_the_channel_process_pair_and_key() {
    let path = b"/run/user/1000/editor.shell.ctl".as_slice();
    for (channel, host_pid, client_pid, key, valid) in [
        (path, 17, 29, [1; 32], true),
        (
            b"/run/user/1000/editor.shell.vt".as_slice(),
            17,
            29,
            [1; 32],
            false,
        ),
        (path, 18, 29, [1; 32], false),
        (path, 17, 30, [1; 32], false),
        (path, 17, 29, [2; 32], false),
    ] {
        let (a, b) = io::pipe().unwrap();
        let (c, d) = io::pipe().unwrap();
        let server = std::thread::spawn(move || {
            authenticate_server(&mut Duplex(a, d), path, 17, 29, &[1; 32])
        });
        let result = authenticate_client(&mut Duplex(c, b), channel, host_pid, client_pid, &key);
        if valid {
            result.unwrap();
            server.join().unwrap().unwrap();
        } else {
            assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
            assert!(server.join().unwrap().is_err());
        }
    }
}
