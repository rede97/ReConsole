use super::*;
use serde_json::json;

fn start(s: &Session, client: &str, cols: &str, rows: &str) -> (Event, Event) {
    let ready = Event::new(&s.name, "ready");
    let advance = Event::new(&s.name, "advance");
    success(
        s.command("start")
            .args(["--cols", cols, "--rows", rows, "--"])
            .arg(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", client, "--nocapture"])
            .env("RECONSOLE_TEST_NAME", &s.name),
    );
    ready.wait();
    (ready, advance)
}

fn text(s: &Session) -> String {
    let output = s.command("snapshot").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn screen(s: &Session) -> serde_json::Value {
    success(s.command("snapshot").args(["--format", "json"]))
}

#[test]
fn active_page_without_history_or_seat_changes() {
    let s = Session {
        name: format!("snapshot-{:016x}", getrandom::u64().unwrap()),
        namespace: None,
        key: None,
    };
    let (ready, advance) = start(&s, "console_client", "80", "25");
    let initial = text(&s);
    assert_eq!(initial, format!("离线Ω{}", "\n".repeat(25)));
    assert_eq!(s.info()["attached"], false);
    let mut view = View::attach(&s);
    view.expect("离线Ω");
    let snapshot = screen(&s);
    assert_eq!(snapshot["page"], "alternate");
    assert_eq!(snapshot["text"], initial);
    assert_eq!(snapshot["cursor"]["visible"], false);
    view.send(b'a');
    view.expect("LIVE_ONE");
    let live = screen(&s);
    assert_eq!(live["cursor"], json!({"x": 8, "y": 1, "visible": false}));
    assert_eq!(
        live["text"].as_str().unwrap().lines().nth(1),
        Some("LIVE_ONE")
    );
    assert_eq!(s.info()["attached"], true);
    view.detach(&s);
    // The child checks the host's own cursor report, then leaves a CSI open.
    // Reading cells must not expose parser fragments or a stale cached frame.
    advance.signal();
    ready.wait();
    let detached = screen(&s);
    assert_eq!(detached["cursor"]["x"], 6);
    assert_eq!(detached["cursor"]["y"], 3);
    assert_eq!(
        detached["text"],
        format!("离线Ω\nDETACHED_EDIT{}", "\n".repeat(24))
    );
    assert_eq!(s.info()["history"]["stored_bytes"], 0);
}

fn row() -> String {
    // 201 UTF-8 bytes with the LF: the 32 KiB pipe boundary splits 界.
    format!("line界{}", "x".repeat(193))
}

#[test]
#[ignore = "real ConDrv snapshot producer"]
fn snapshot_client() {
    let name = std::env::var("RECONSOLE_TEST_NAME").unwrap();
    let ready = Event::new(&name, "ready");
    let advance = Event::new(&name, "advance");
    let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let write = |s: &str| {
        let wide: Vec<_> = s.encode_utf16().collect();
        let mut n = 0;
        assert_ne!(
            unsafe { WriteConsoleW(output, wide.as_ptr(), wide.len() as u32, &mut n, null()) },
            0
        );
        assert_eq!(n as usize, wide.len());
    };
    write("\x1b[2J\x1b[H");
    let batch = format!("{}\r\n", row()).repeat(17);
    for _ in 0..10 {
        write(&batch);
    }
    write("\"\\\x1b[8mSECRET\x1b[28mEND");
    // Bypass the VT parser: these controls are real native cells, not SGR.
    let literal: Vec<_> = "\x1b[31m\x07\x7f\u{9b}TAIL".encode_utf16().collect();
    let mut n = 0;
    assert_ne!(
        unsafe {
            WriteConsoleOutputCharacterW(
                output,
                literal.as_ptr(),
                literal.len() as u32,
                COORD { X: 16, Y: 170 },
                &mut n,
            )
        },
        0
    );
    assert_eq!(n as usize, literal.len());
    write("\x1b[?25h\x1b[3;7H");
    ready.signal();
    advance.wait();
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    assert_ne!(unsafe { GetConsoleScreenBufferInfo(output, &mut info) }, 0);
    assert_eq!((info.dwSize.X, info.dwSize.Y), (200, 171));
    assert_eq!((info.dwCursorPosition.X, info.dwCursorPosition.Y), (6, 2));
    let mut concealed = [0u16; 6];
    assert_ne!(
        unsafe {
            ReadConsoleOutputCharacterW(
                output,
                concealed.as_mut_ptr(),
                6,
                COORD { X: 2, Y: 170 },
                &mut n,
            )
        },
        0
    );
    assert_eq!(String::from_utf16(&concealed).unwrap(), "SECRET");
    ready.signal();
    advance.wait();
}

#[test]
fn authenticated_capture_sanitizes_cells_and_streams_unicode() {
    let name = format!("snapshot-{:016x}", getrandom::u64().unwrap());
    let s = Session {
        namespace: Some("snapshot-tests".into()),
        key: Some(std::env::temp_dir().join(format!("{name}.rckey"))),
        name,
    };
    let (ready, advance) = start(&s, "snapshot::snapshot_client", "200", "171");
    denied(cli().args([
        "snapshot",
        &s.name,
        "--namespace",
        s.namespace.as_ref().unwrap(),
    ]));
    denied(s.command("snapshot").args(["--format", "vt"]));
    let plain = text(&s);
    assert!(plain.chars().all(|ch| ch == '\n' || !ch.is_control()));
    let rows = format!("{}\n", row()).repeat(170);
    let last = plain.strip_prefix(&rows).unwrap();
    assert!(last.starts_with("\"\\      END"), "{last:?}");
    assert!(last.ends_with("TAIL\n"), "{last:?}");
    let snapshot = screen(&s);
    assert_eq!(snapshot["cols"], 200);
    assert_eq!(snapshot["rows"], 171);
    assert_eq!(snapshot["page"], "main");
    assert_eq!(snapshot["cursor"], json!({"x": 6, "y": 2, "visible": true}));
    assert_eq!(snapshot["text"], plain);
    advance.signal();
    ready.wait();
}
