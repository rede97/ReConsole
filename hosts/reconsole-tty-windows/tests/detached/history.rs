use super::*;
use serde_json::Value;

fn session(keyed: bool) -> Session {
    let name = format!("history-{:016x}", getrandom::u64().unwrap());
    Session {
        namespace: Some("scrollback-tests".into()),
        key: keyed.then(|| std::env::temp_dir().join(format!("{name}.rckey"))),
        name,
    }
}

fn start(session: &Session, budget: &str) -> (Event, Event) {
    let ready = Event::new(&session.name, "ready");
    let advance = Event::new(&session.name, "advance");
    success(
        session
            .command("start")
            .args(["--history", budget, "--cols", "80", "--rows", "6", "--"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "history::history_client",
                "--nocapture",
            ])
            .env("RECONSOLE_TEST_NAME", &session.name),
    );
    ready.wait();
    (ready, advance)
}

fn text(session: &Session) -> String {
    let output = session.command("history").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn timeline(session: &Session, limit: &[&str]) -> Value {
    let output = session
        .command("history")
        .args(["--format", "json"])
        .args(limit)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.stdout.contains(&0x1b));
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    for segment in json["segments"].as_array().unwrap() {
        let start = &segment["events"][0];
        assert_eq!(start["kind"], "snapshot");
        assert!(start["data"].as_str().unwrap().starts_with("\x1bc"));
    }
    json
}

#[test]
fn standalone_host_owns_authenticated_history_without_stdio() {
    let session = session(true);
    let ready = Event::new(&session.name, "ready");
    let mut host = Command::new(env!("CARGO_BIN_EXE_OpenConsole"))
        .args([
            "--persistent",
            &session.name,
            "--namespace",
            session.namespace.as_ref().unwrap(),
            "--history",
            "1MiB",
            "--auth",
            "key",
            "--key-file",
        ])
        .arg(session.key.as_ref().unwrap())
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "history::history_client",
            "--nocapture",
        ])
        .env("RECONSOLE_TEST_NAME", &session.name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    ready.wait();
    let info = session.info();
    assert_eq!(info["pid"], host.id());
    assert_eq!(info["auth"], "key");
    assert_eq!(info["cols"], 120);
    assert_eq!(info["rows"], 30);
    assert_eq!(info["history"]["budget_bytes"], 1 << 20);
    denied(cli().args([
        "history",
        &session.name,
        "--namespace",
        session.namespace.as_ref().unwrap(),
    ]));
    assert!(text(&session).contains("row-0000-中文"));
    for _ in 0..2 {
        let mut view = View::attach(&session);
        view.expect("CURRENT_SCREEN");
        view.detach(&session);
        assert_eq!(session.info()["pid"], host.id());
    }
    drop(session);
    assert_eq!(
        unsafe { WaitForSingleObject(host.as_raw_handle(), LIMIT.as_millis() as u32) },
        WAIT_OBJECT_0
    );
    host.wait().unwrap();
}

#[test]
fn standalone_failure_never_downgrades_or_leaves_a_credential() {
    let s = session(true);
    let key = s.key.as_ref().unwrap();
    let host = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_OpenConsole"));
        cmd.args(["--persistent", &s.name]);
        cmd
    };
    for options in [
        &["--auth", "key"][..],
        &["--auth", "bad"],
        &["--headless", "--auth", "key"],
        &["--width", "0"],
    ] {
        denied(
            host()
                .args(options)
                .args(["--", "cmd.exe", "/d", "/c", "exit"]),
        );
    }
    denied(
        host()
            .args(["--auth", "user", "--key-file"])
            .arg(key)
            .args(["--", "cmd.exe", "/d", "/c", "exit"]),
    );
    denied(
        host()
            .arg("--key-file")
            .arg(key)
            .args(["--", "missing-reconsole-command-24098.exe"]),
    );
    assert!(!key.exists());
    std::fs::write(key, "do not replace").unwrap();
    denied(
        host()
            .arg("--key-file")
            .arg(key)
            .args(["--", "cmd.exe", "/d", "/c", "exit"]),
    );
    assert_eq!(std::fs::read(key).unwrap(), b"do not replace");
}

#[test]
#[ignore = "real ConDrv history producer"]
fn history_client() {
    let name = std::env::var("RECONSOLE_TEST_NAME").unwrap();
    let ready = Event::new(&name, "ready");
    let advance = Event::new(&name, "advance");
    let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let write = |s: &str| {
        let text: Vec<_> = s.encode_utf16().collect();
        let mut n = 0;
        assert_ne!(
            unsafe { WriteConsoleW(output, text.as_ptr(), text.len() as u32, &mut n, null()) },
            0
        );
        assert_eq!(n as usize, text.len());
    };
    write("\x1b[2J\x1b[H\x1b]0;PRIVATE_TITLE_9442\x07");
    // A single application write may cycle the whole native screen many times.
    for group in 0..75 {
        let mut chunk = String::new();
        for i in 0..32 {
            chunk.push_str(&format!("row-{:04}-中文-\u{1f642}-abcdefghijklmnopqrstuvwxyz-ABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n",group*32+i));
        }
        write(&chunk);
    }
    write("CURRENT_SCREEN");
    ready.signal();
    advance.wait();
    write("\x1b[?1049h\x1b[H");
    for _ in 0..10 {
        write("ALT_ONLY\r\n");
    }
    write("\x1b[?1049l");
    #[cfg(core_title)]
    {
        let title: Vec<_> = ("界".repeat(1024) + "\0").encode_utf16().collect();
        assert_ne!(unsafe { SetConsoleTitleW(title.as_ptr()) }, 0);
    }
    write("\x1b[?2026h\x1b[HSTILL_EDITING");
    ready.signal();
    advance.wait();
    write("\x1b[H\x1b[2KFINISHED_FRAME\x1b[?2026l");
    ready.signal();
    advance.wait();
}

#[test]
fn scrollback_is_independent_authenticated_and_safe() {
    let s = session(true);
    let (ready, advance) = start(&s, "1MiB");
    let info = s.info();
    assert_eq!(info["history"]["budget_bytes"], 1048576);
    assert_eq!(info["attached"], false);
    #[cfg(core_title)]
    assert_eq!(info["title"], "PRIVATE_TITLE_9442");
    denied(cli().args([
        "history",
        &s.name,
        "--namespace",
        s.namespace.as_ref().unwrap(),
    ]));
    let lines = text(&s);
    assert!(lines.contains("row-0000-中文-\u{1f642}"));
    assert!(lines.contains("row-2390-"));
    assert_eq!(lines.matches("row-0150-").count(), 1);
    assert!(!lines.contains("CURRENT_SCREEN") && !lines.contains('\x1b'));
    let before = timeline(&s, &[]);
    assert!(before["segments"].as_array().unwrap().len() > 1);
    assert_eq!(
        timeline(&s, &["--limit", "1KiB"])["segments"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(!before.to_string().contains("PRIVATE_TITLE_9442"));
    let mut view = View::attach(&s);
    view.expect("CURRENT_SCREEN");
    assert!(!String::from_utf8_lossy(&view.screen).contains("row-0000-"));
    assert_eq!(text(&s), lines);
    assert_eq!(s.info()["attached"], true);
    view.detach(&s);
    assert!(
        s.command("resize")
            .args(["98", "12"])
            .status()
            .unwrap()
            .success()
    );
    advance.signal();
    ready.wait();
    #[cfg(core_title)]
    assert_eq!(s.info()["title"], "界".repeat(512));
    let paused = timeline(&s, &[]);
    assert!(!paused.to_string().contains("STILL_EDITING"));
    advance.signal();
    ready.wait();
    let completed = timeline(&s, &[]);
    let events: Vec<_> = completed["segments"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["events"].as_array().unwrap())
        .collect();
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "resize" && e["cols"] == 98 && e["rows"] == 12)
    );
    assert!(events.iter().any(|e|e["kind"]=="delta" && e["data"].as_str().unwrap().contains("FINISHED_FRAME")));
    assert!(!text(&s).contains("ALT_ONLY"));
    assert_eq!(s.info()["pid"], info["pid"]);
    advance.signal();
}

#[test]
fn elastic_budget_keeps_the_newest_complete_segment() {
    let s = session(false);
    let (_ready, _advance) = start(&s, "128B");
    let info = s.info();
    let history = &info["history"];
    assert_eq!(history["segments"], 1);
    assert!(history["stored_bytes"].as_u64().unwrap() > 128);
    assert!(history["evicted_segments"].as_u64().unwrap() > 0);
    let json = timeline(&s, &[]);
    assert_eq!(json["segments"].as_array().unwrap().len(), 1);
    assert!(!json.to_string().contains("row-0000-"));
    assert!(json.to_string().contains("CURRENT_SCREEN"));
}

#[test]
fn history_is_opt_in_and_invalid_budgets_do_not_launch() {
    for size in ["-1", "1.5MiB", "1GB", "65MiB", "18446744073709551615KiB"] {
        let s = session(false);
        denied(
            s.command("start")
                .args(["--history", size, "--", "cmd.exe", "/d", "/q"]),
        );
        denied(&mut s.command("info"));
    }
    for options in [&[][..], &["--history", "0"]] {
        let s = session(false);
        success(
            s.command("start")
                .args(options)
                .args(["--", "cmd.exe", "/d", "/q"]),
        );
        let mut view = View::attach(&s);
        view.expect(">");
        view.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"for /l %i in (1,1,64) do @echo LINE_%i\r")
            .unwrap();
        view.expect("LINE_64");
        assert_eq!(text(&s), "");
        let h = timeline(&s, &[]);
        assert_eq!(h["segments"], serde_json::json!([]));
        assert_eq!(s.info()["history"]["stored_bytes"], 0);
        denied(s.command("history").args(["--limit", "0"]));
        denied(s.command("history").args(["--format", "vt"]));
        view.detach(&s);
    }
}
