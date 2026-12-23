use super::wait_for;
use reconsole::windows::{DirectAuth, DirectHost, DirectSession};
use reconsole::{ActivityKind, Boundary, Output, Runtime, Session, Status, View};
use std::io::{self, ErrorKind, Write};
use std::time::{Duration, Instant};

// Invoked inside the hosted cmd.exe. One console write puts styled lines
// above the viewport, leaves a native readback marker and sets an OSC hint.
pub(super) fn produce() -> io::Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(
        concat!(
            "\x1b[H\x1b[2Jolder\r\n\x1b[38;2;1;2;3mcolored\x1b[0m\r\n",
            "three\r\nfour\r\nfive\r\nsix\r\nseven\r\neight\r\nnine\r\n",
            "native-marker\x1b]9;4;1;37\x07\r\n"
        )
        .as_bytes(),
    )?;
    out.flush()?;
    // Avoid extra test-harness output after the final console write.
    std::process::exit(0)
}

fn await_event(view: &View, mut found: impl FnMut(Output<'_>) -> bool) -> io::Result<()> {
    let mut decoder = view.decoder();
    let mut buf = [0; 117];
    let mut done = false;
    let end = Instant::now() + Duration::from_secs(8);
    while !done {
        if Instant::now() >= end {
            return Err(ErrorKind::TimedOut.into());
        }
        let n = view.read_chunk(&mut buf, 2000)?;
        if n == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        decoder.feed(&buf[..n], |event| done |= found(event))?;
    }
    Ok(())
}

fn styled_page(session: &Session) -> io::Result<()> {
    let view = session.attach_view(80, 8)?;
    let id = view
        .capabilities()
        .session_id()
        .expect("negotiated history")
        .to_owned();
    assert!(view.capabilities().activity());
    let exe = std::env::current_exe()?;
    view.input(format!("set RECONSOLE_VIEW_PRODUCER=1\r\"{}\" --exact persistent_shell --ignored --nocapture\r",exe.display()).as_bytes())?;
    let mut progress = false;
    let mut bytes = Vec::new();
    let mut mark = Boundary::default();
    await_event(&view, |event| {
        match event {
            Output::Bytes(chunk) => bytes.extend_from_slice(chunk),
            Output::Commit(boundary) if bytes.windows(13).any(|s| s == b"native-marker") => {
                mark = boundary
            }
            Output::Activity(a, false) if a.kind == ActivityKind::Progress && a.value == 37 => {
                progress = true
            }
            _ => {}
        }
        progress && mark.next > mark.first
    })?;
    assert!(session.snapshot()?.text.contains("native-marker"));
    let page = view.history_page(mark.generation, mark.next, 128)?;
    assert_eq!(page.lines.last().unwrap().line_id + 1, mark.next);
    let line = page
        .lines
        .iter()
        .find(|line| line.text == "colored")
        .expect("styled history");
    assert_eq!(line.runs[0].foreground, 0x01010203);
    let older = view.history_page(mark.generation, line.line_id, 1)?;
    assert_eq!(older.lines[0].text, "older");
    assert_eq!(
        view.history_page(mark.generation, mark.next, 129)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert!(
        view.history_page(mark.generation + 1, mark.next, 2)?
            .lines
            .is_empty()
    );
    drop(view);
    wait_for(session, Status::Detached)?;
    let resumed = session.attach_view(80, 8)?;
    assert_eq!(resumed.capabilities().session_id(), Some(id.as_str()));
    await_event(
        &resumed,
        |event| matches!(event,Output::Activity(a,true) if a.kind==ActivityKind::Progress && a.value==37),
    )?;
    drop(resumed);
    wait_for(session, Status::Detached)
}

fn direct(namespace: &str, runtime: &Runtime, auth: DirectAuth<'_>, name: &str) -> io::Result<()> {
    let endpoint = DirectSession::new(namespace, name, auth, DirectHost::Adjacent)?;
    let command = ["cmd.exe".into(), "/d".into(), "/q".into()];
    let view = endpoint.start_view(&command, 0, 84, 20)?;
    assert!(view.capabilities().session_id().is_none());
    assert!(endpoint.start_view(&command, 0, 84, 20).is_err());
    assert_eq!(runtime.get(name).err().unwrap().kind(), ErrorKind::NotFound);
    view.input(b"set VIEW_STATE=survives\rset /a 613*72\r")?;
    let mut bytes = Vec::new();
    await_event(&view, |event| {
        if let Output::Bytes(chunk) = event {
            bytes.extend_from_slice(chunk)
        }
        bytes.windows(5).any(|s| s == b"44136")
    })?;
    drop(view);
    let until = Instant::now() + Duration::from_secs(5);
    let again = loop {
        match endpoint.attach_view(91, 24) {
            Err(e) if e.kind() == ErrorKind::ResourceBusy && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(20))
            }
            r => break r?,
        }
    };
    again.input(b"echo RESTORED_%VIEW_STATE%\r")?;
    bytes.clear();
    let proof = await_event(&again, |event| {
        if let Output::Bytes(chunk) = event {
            bytes.extend_from_slice(chunk)
        }
        bytes
            .windows(b"RESTORED_survives".len())
            .any(|s| s == b"RESTORED_survives")
    });
    again.input(b"exit\r")?;
    let mut buf = [0; 4096];
    while again.read_chunk(&mut buf, 3000)? != 0 {}
    proof
}

pub(super) fn exercise_views(
    session: &Session,
    runtime: &Runtime,
    namespace: &str,
) -> io::Result<()> {
    // v0.1.0 has no telemetry or framing. A new host must not silently
    // fall back to raw VT when the history-enabled session is attached.
    if session
        .info()?
        .host
        .unwrap()
        .extra
        .contains_key("telemetry")
    {
        styled_page(session).expect("styled scrollback and activity");
    }
    assert!(DirectSession::new(namespace, "work", DirectAuth::User, DirectHost::Embedded).is_err());
    let unkeyed = DirectSession::new(namespace, "work", DirectAuth::User, DirectHost::Adjacent)?;
    let denied = unkeyed
        .attach_view(80, 24)
        .err()
        .expect("registered sessions require a key");
    assert!(denied.to_string().contains("key file"), "{denied}");
    assert_eq!(session.info()?.status, Status::Detached);
    let key = runtime.directory().join("external credential.rckey");
    let missing = DirectSession::new(
        namespace,
        "work",
        DirectAuth::KeyFile(&key),
        DirectHost::Adjacent,
    )?;
    assert_eq!(
        missing.attach_view(80, 24).err().unwrap().kind(),
        ErrorKind::NotFound
    );
    direct(namespace, runtime, DirectAuth::User, "direct")
        .expect("OS-authenticated direct session");
    direct(namespace, runtime, DirectAuth::KeyFile(&key), "protected")
        .expect("key-authenticated direct session");
    std::fs::remove_file(key)?;
    Ok(())
}
