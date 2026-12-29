use crate::*;
use serde_json::{Value, json};
use std::io::{self, ErrorKind};

const ID: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn explicit_user_scope_never_accepts_a_key_or_another_host() {
    for method in [
        "session.info",
        "session.attach",
        "session.history",
        "session.snapshot",
    ] {
        for mode in ["user", "key", "unknown"] {
            let info = json!({
                "pid": 42, "auth": mode, "namespace": "ns", "owner": "owner", "name": "Shell"
            });
            let mut wire = Vec::new();
            write_reply(&mut wire, &json!(1), Ok(&info)).unwrap();
            let read =
                |pid| read_user_reply(&mut wire.as_slice(), method, pid, "ns", "owner", "shell");
            if mode == "user" {
                assert_eq!(read(42).unwrap(), info);
            } else {
                assert_eq!(read(42).unwrap_err().kind(), ErrorKind::InvalidData);
            }
            assert_eq!(read(43).unwrap_err().kind(), ErrorKind::InvalidData);
        }
    }
}

#[test]
fn extension_requests_keep_the_grid_and_page_contracts_separate() {
    let page = json!({"format":"lines", "session_id":ID, "generation":0, "before":0, "rows":128});
    for (method, params) in [
        ("session.attach", json!({"activity":1})),
        ("session.attach", json!({"scrollback":1})),
        (
            "session.attach",
            json!({"cols":80,"rows":24,"activity":1,"scrollback":1}),
        ),
        ("session.history", page.clone()),
    ] {
        let mut wire = Vec::new();
        write_request(&mut wire, method, &params).unwrap();
        assert_eq!(
            read_request(&mut wire.as_slice()).unwrap()["params"],
            params
        );
    }
    let reject = |method, params: &Value| {
        let mut wire = Vec::new();
        let err = write_request(&mut wire, method, params).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(wire.is_empty());
    };
    for params in [
        json!({"activity":true}),
        json!({"scrollback":0}),
        json!({"scrollback":1,"activity":2}),
        json!({"scrollback":1,"cols":80}),
        json!({"activity":1,"rows":10,"cols":1}),
        json!({"activity":1,"other":1}),
    ] {
        reject("session.attach", &params);
    }
    reject("session.snapshot", &page);
    for (field, value) in [
        ("session_id", json!("bad")),
        ("generation", json!(-1)),
        ("before", json!(2.5)),
        ("rows", json!(0)),
        ("rows", json!(129)),
        ("limit", json!(1)),
    ] {
        let mut bad = page.clone();
        bad[field] = value;
        reject("session.history", &bad);
    }
}

#[test]
fn serial_parameters_are_typed_and_require_key_mode() {
    let method = "session.configure_serial";
    let settings = json!({
        "port":"COM55", "baud":115200, "mode":"Terminal", "flow":"Hardware",
        "bits":8, "parity":"None", "stops":1
    });
    let mut wire = Vec::new();
    write_request(&mut wire, method, &settings).unwrap();
    assert_eq!(
        read_server_request(&mut wire.as_slice()).unwrap()["params"],
        settings
    );
    for (field, value) in [
        ("port", json!(r"\\.\PhysicalDrive0")),
        ("flow", json!("manual")),
        ("baud", json!(0)),
        ("bits", json!(9)),
        ("stops", json!(3)),
        ("dtr", json!(false)),
    ] {
        let mut invalid = settings.clone();
        invalid[field] = value;
        let request = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"{method}\",\"params\":{invalid}}}\n"
        );
        let (id, code, _) = read_server_request(&mut request.as_bytes()).unwrap_err();
        assert_eq!((id, code), (json!(7), -32602));
    }
    wire.clear();
    write_reply(&mut wire, &json!(1), Ok(&json!(true))).unwrap();
    assert_eq!(
        read_user_reply(&mut wire.as_slice(), method, 1, "ns", "owner", "s")
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
}

fn scrollback() -> Value {
    json!({"version":1,"session_id":ID})
}

#[test]
fn only_confirmed_extensions_change_the_stream_format() {
    let old = json!({"telemetry":{"activity":{"kind":"busy"}},"history":{"segments":2}});
    let caps = Capabilities::negotiate(&old).unwrap();
    assert!(!caps.activity());
    assert_eq!(caps.session_id(), None);
    let raw = b"\xff\xff\xff\xff\x05\x00\x01\x00\x00";
    let mut decoder = OutputDecoder::new(&caps);
    let mut bytes = Vec::new();
    decoder
        .feed(raw, |event| match event {
            Output::Bytes(data) => bytes.extend_from_slice(data),
            _ => panic!("interpreted raw VT as an event"),
        })
        .unwrap();
    decoder.finish().unwrap();
    assert_eq!(bytes, raw);
    for bad in [
        json!(null),
        json!({"activity":null}),
        json!({"activity":1.0}),
        json!({"activity":1,"scrollback":null}),
        json!({"scrollback":{"version":2,"session_id":ID}}),
        json!({"scrollback":{"version":1,"session_id":"1234"}}),
        json!({"scrollback":{"version":1,"session_id":"z".repeat(32)}}),
    ] {
        assert_eq!(
            Capabilities::negotiate(&bad).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    let duplicate = concat!(
        r#"{"jsonrpc":"2.0","id":1,"result":{"pid":42,"auth":"key","namespace":"ns","#,
        r#""owner":"o","name":"n","scrollback":{"version":2,"version":1}}}"#,
        "\n"
    );
    let err = read_reply(
        &mut duplicate.as_bytes(),
        "session.attach",
        42,
        "ns",
        "o",
        "n",
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
}

fn commit(words: [u64; 4]) -> Vec<u8> {
    let mut wire = vec![0; 4];
    for word in words {
        wire.extend_from_slice(&word.to_le_bytes());
    }
    wire
}

fn activity(payload: [u8; 4]) -> [u8; 8] {
    let mut wire = [0xff; 8];
    wire[4..].copy_from_slice(&payload);
    wire
}

#[test]
fn fragmented_output_preserves_commit_order_and_opaque_vt() {
    let caps = Capabilities::negotiate(&json!({"scrollback":scrollback(), "activity":1})).unwrap();
    assert_eq!(caps.session_id(), Some(ID));
    let boundary = Boundary {
        sequence: 1 << 40,
        generation: 3,
        first: 8,
        next: 9,
    };
    let mark = commit([1 << 40, 3, 8, 9]);
    let mut wire = Vec::new();
    wire.extend_from_slice(b"\x04\x00\x00\x00\xff\xff\xff\xff");
    wire.extend_from_slice(&activity([5, 0, 1, 0]));
    wire.extend_from_slice(&mark);
    wire.extend_from_slice(b"\x01\x00\x00\x00x");
    wire.extend_from_slice(&mark);
    for size in [1, 3, 8, 31, wire.len()] {
        let mut decoder = OutputDecoder::new(&caps);
        let mut vt = Vec::new();
        let mut events = Vec::new();
        for chunk in wire.chunks(size) {
            decoder
                .feed(chunk, |event| match event {
                    Output::Bytes(bytes) => vt.extend_from_slice(bytes),
                    Output::Commit(mark) => events.push((vt.len(), Output::Commit(mark))),
                    Output::Activity(hint, initial) => {
                        events.push((vt.len(), Output::Activity(hint, initial)))
                    }
                })
                .unwrap();
        }
        decoder.finish().unwrap();
        assert_eq!(vt, b"\xff\xff\xff\xffx");
        let success = Activity {
            kind: ActivityKind::Success,
            value: 0,
        };
        assert_eq!(
            events,
            [
                (4, Output::Activity(success, true)),
                (4, Output::Commit(boundary)),
                (5, Output::Commit(boundary)),
            ]
        );
    }
}

#[test]
fn activity_without_history_validates_each_field_and_marker() {
    let caps = Capabilities::negotiate(&json!({"activity":1})).unwrap();
    assert!(caps.activity());
    assert_eq!(caps.session_id(), None);
    let mut decoder = OutputDecoder::new(&caps);
    let mut states = Vec::new();
    for payload in [[3, 0, 1, 0], [1, 99, 0, 0], [7, 0, 0, 0]] {
        decoder
            .feed(&activity(payload), |event| match event {
                Output::Activity(a, initial) => states.push((a.kind, a.value, initial)),
                _ => panic!("wrong record type"),
            })
            .unwrap();
    }
    assert_eq!(
        states,
        [
            (ActivityKind::Busy, 0, true),
            (ActivityKind::Progress, 99, false),
            (ActivityKind::Finished, 0, false),
        ]
    );
    let reject = |caps: &Capabilities, wire: &[u8]| {
        let err = OutputDecoder::new(caps)
            .feed(wire, |_| panic!("accepted invalid record"))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    };
    reject(&caps, &0u32.to_le_bytes());
    reject(&caps, &((16u32 << 20) + 1).to_le_bytes());
    for payload in [
        [8, 0, 0, 0],
        [3, 1, 0, 0],
        [7, 1, 0, 0],
        [2, 101, 0, 0],
        [4, 42, 2, 0],
        [0, 0, 0, 1],
    ] {
        reject(&caps, &activity(payload));
    }
    let history = Capabilities::negotiate(&json!({"scrollback":scrollback()})).unwrap();
    reject(&history, &u32::MAX.to_le_bytes());
    reject(&history, &commit([3, 2, 9, 8]));
}

#[test]
fn commits_cannot_restore_evicted_lines_or_reverse_a_gap() {
    let caps = Capabilities::negotiate(&json!({"scrollback":scrollback()})).unwrap();
    for stale in [[7, 3, 5, 9], [9, 2, 5, 9], [9, 3, 4, 9], [9, 3, 5, 8]] {
        let mut decoder = OutputDecoder::new(&caps);
        decoder.feed(&commit([8, 3, 5, 9]), |_| {}).unwrap();
        let err = decoder.feed(&commit(stale), |_| panic!()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }
}

#[test]
fn every_partial_record_fails_at_eof_but_can_resume_after_a_timeout() {
    let caps = Capabilities::negotiate(&json!({"scrollback":scrollback(),"activity":1})).unwrap();
    for wire in [
        commit([5, 0, 0, 1]),
        activity([1, 37, 1, 0]).to_vec(),
        b"\x03\x00\x00\x00abc".to_vec(),
    ] {
        for split in 1..wire.len() {
            let mut decoder = OutputDecoder::new(&caps);
            decoder.feed(&wire[..split], |_| {}).unwrap();
            assert_eq!(
                decoder.finish().unwrap_err().kind(),
                ErrorKind::UnexpectedEof
            );
            decoder.feed(&wire[split..], |_| {}).unwrap();
            decoder.finish().unwrap();
        }
    }
}

#[test]
fn maximum_vt_frame_streams_without_retaining_payloads() {
    let caps = Capabilities::negotiate(&json!({"activity":1})).unwrap();
    let mut decoder = OutputDecoder::new(&caps);
    let size = 16u32 << 20;
    decoder.feed(&size.to_le_bytes(), |_| panic!()).unwrap();
    let data = [0xff; 8192];
    let mut seen = 0;
    for _ in 0..size as usize / data.len() {
        decoder
            .feed(&data, |event| match event {
                Output::Bytes(bytes) => {
                    assert!(std::ptr::eq(bytes, &data[..]));
                    seen += bytes.len();
                }
                _ => panic!("decoded a marker inside VT"),
            })
            .unwrap();
    }
    decoder.finish().unwrap();
    assert_eq!(seen, size as usize);
}

fn page(lines: Value) -> Value {
    json!({
        "session_id":ID, "sequence":9, "generation":2,
        "oldest_line_id":5, "next_line_id":10, "lines":lines
    })
}

fn download(page: &Value, before: u64) -> io::Result<HistoryPage> {
    let mut wire = Vec::new();
    write_history(&mut wire, &mut page.to_string().as_bytes())?;
    read_page(&mut wire.as_slice(), ID, 2, before, 2)
}

#[test]
fn pages_preserve_utf8_styles_and_handle_eviction_or_generation_changes() {
    let response = page(json!([
        {"line_id":6,"text":"界OK ","wrapped":true,"runs":[[3,1535,255,-1,33554431],[5,0,-1,-1,-1]]},
        {"line_id":7,"text":"","wrapped":false}
    ]));
    let decoded = download(&response, 8).unwrap();
    let service_page = page(serde_json::to_value(&decoded.lines).unwrap());
    assert_eq!(
        crate::decode_history_page(service_page, ID, 2, 8, 2).unwrap(),
        decoded
    );
    assert!(crate::decode_history_page(response.clone(), ID, 3, 8, 2).is_err());
    assert!(crate::decode_history_page(response.clone(), ID, 2, 9, 2).is_err());
    assert_eq!(decoded.boundary.next, 10);
    assert_eq!(decoded.lines[0].text, "界OK ");
    assert!(decoded.lines[0].wrapped);
    assert_eq!(decoded.lines[0].runs[0].offset, 3);
    assert_eq!(decoded.lines[0].runs[0].underline, 0x01ff_ffff);
    assert!(decoded.lines[1].runs.is_empty());
    let mut empty = page(json!([]));
    for before in [0, 5, 11, u64::MAX] {
        assert!(download(&empty, before).unwrap().lines.is_empty());
    }
    empty["generation"] = json!(3);
    assert_eq!(download(&empty, 8).unwrap().boundary.generation, 3);
    let single = page(json!([{"line_id":5,"text":"a".repeat(140_000),"wrapped":false}]));
    assert_eq!(download(&single, 6).unwrap().lines[0].text.len(), 140_000);
}

#[test]
fn pages_reject_reused_names_stale_rows_and_broken_ranges() {
    let response = page(json!([{"line_id":7,"text":"x","wrapped":false}]));
    for (field, value) in [
        ("session_id", json!("f".repeat(32))),
        ("generation", json!(3)),
        ("oldest_line_id", json!(8)),
        ("oldest_line_id", json!(11)),
        ("next_line_id", json!(7)),
        ("lines", json!([])),
        ("lines", json!([[7, "x", false]])),
        ("lines", json!([{"line_id":6,"text":"x","wrapped":false}])),
        (
            "lines",
            json!([{"line_id":5,"text":"","wrapped":false},{"line_id":7,"text":"","wrapped":false}]),
        ),
        (
            "lines",
            json!([{"line_id":5,"text":"","wrapped":false},{"line_id":6,"text":"","wrapped":false},{"line_id":7,"text":"","wrapped":false}]),
        ),
    ] {
        let mut bad = response.clone();
        bad[field] = value;
        assert_eq!(
            download(&bad, 8).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}

#[test]
fn history_never_delivers_controls_or_invalid_style_spans() {
    for text in ["\x1b[2J", "\n", "\u{7f}", "\u{9b}31m"] {
        let bad = page(json!([{"line_id":7,"text":text,"wrapped":false}]));
        assert_eq!(
            download(&bad, 8).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    for runs in [
        json!([[1, 0, 0, 0, 0]]),
        json!([[4, 0, 0, 0, 0]]),
        json!([[3, 0, 0, 0, 0], [3, 1, 0, 0, 0]]),
        json!([[3, 0, 0, 0, 0], [0, 1, 0, 0, 0]]),
        json!([[0, 1536, 0, 0, 0]]),
        json!([[0, 0, 256, 0, 0]]),
        json!([[0, 0, 0, -2, 0]]),
        json!([[0, 0, 0, 0, 33554432]]),
        json!([[0, 0, 0, 0]]),
        json!([[0, 0, 0, 0, 0, 0]]),
    ] {
        let bad = page(json!([{"line_id":7,"text":"界x","wrapped":false,"runs":runs}]));
        assert_eq!(
            download(&bad, 8).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}

#[test]
fn page_limit_includes_whitespace_and_requires_the_terminator() {
    let mut body = page(json!([])).to_string().into_bytes();
    body.resize(4 << 20, b' ');
    let mut wire = Vec::new();
    write_history(&mut wire, &mut body.as_slice()).unwrap();
    let read = |mut bytes: &[u8]| read_page(&mut bytes, ID, 2, 5, 128);
    assert!(read(&wire).unwrap().lines.is_empty());
    wire.truncate(wire.len() - 4);
    assert_eq!(read(&wire).unwrap_err().kind(), ErrorKind::UnexpectedEof);
    wire.extend_from_slice(&1u32.to_le_bytes());
    assert_eq!(read(&wire).unwrap_err().kind(), ErrorKind::InvalidData);
}
