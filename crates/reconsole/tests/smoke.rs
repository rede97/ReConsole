//! Set RECONSOLE_TEST_HOST to the native host or deploy it beside this test.
use reconsole::{Output, Runtime, Session, Status, Terminal};
use std::io::{self, ErrorKind, Write};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
#[path = "smoke/windows.rs"]
mod windows;

#[cfg(windows)]
const SHELL: (&str, &[&str]) = ("cmd.exe", &["/d", "/q"]);
#[cfg(unix)]
const SHELL: (&str, &[&str]) = ("/bin/sh", &[]);

fn wait_for(session: &Session, status: Status) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let info = session.info()?;
        if info.status == status {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!("expected {status:?}, got {info:?}"),
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn interact(terminal: &mut Terminal) -> io::Result<()> {
    // Neither command contains the expected output as a literal substring.
    #[cfg(windows)]
    terminal.write_all(b"echo sdk-^o^k\r")?;
    #[cfg(unix)]
    terminal.write_all(b"printf 'sdk-%s\\n' ok\r")?;
    let mut output = Vec::new();
    let mut buf = [0; 4096];
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match terminal.read(&mut buf, 250) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                output.extend_from_slice(&buf[..n]);
                if output.windows(6).any(|s| s == b"sdk-ok") {
                    return Ok(());
                }
            }
            Err(e) if e.kind() == ErrorKind::TimedOut => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(ErrorKind::TimedOut, "no shell response"))
}

fn display_stream(session: &Session) -> io::Result<()> {
    let view = session.attach_view(96, 28)?;
    wait_for(session, Status::Attached)?;
    let mut decoder = view.decoder();
    view.resize(99, 29)?;
    let host = session.info()?.host.unwrap();
    assert_eq!((host.cols, host.rows), (99, 29));
    #[cfg(windows)]
    view.input(b"echo view-^o^k\r")?;
    #[cfg(unix)]
    view.input(b"printf 'view-%s\\n' ok\r")?;
    let mut output = Vec::new();
    let mut buf = [0; 113];
    let until = Instant::now() + Duration::from_secs(5);
    // An explicit detach discards unread Windows pipe data. Wait for the
    // complete update before cutting the stream, not just the first VT fragment.
    let mut complete = false;
    while !complete {
        if Instant::now() >= until {
            return Err(ErrorKind::TimedOut.into());
        }
        let n = view.read_chunk(&mut buf, 1000)?;
        if n == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        decoder.feed(&buf[..n], |event| match event {
            Output::Bytes(bytes) => {
                output.extend_from_slice(bytes);
                complete = view.capabilities().session_id().is_none()
                    && output.windows(7).any(|s| s == b"view-ok");
            }
            Output::Commit(_) => complete = output.windows(7).any(|s| s == b"view-ok"),
            Output::Activity(..) => {}
        })?;
    }
    if view.capabilities().session_id().is_none() {
        assert_eq!(
            view.history_page(0, 1, 1).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }
    session.detach()?;
    loop {
        let n = view.read_chunk(&mut buf, 1000)?;
        if n == 0 {
            break;
        }
        decoder.feed(&buf[..n], |_| {})?;
    }
    decoder
        .finish()
        .map_err(|e| io::Error::new(e.kind(), format!("incomplete view at detach: {e}")))
}

struct Cleanup(Runtime);
impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Ok(session) = self.0.get("work") {
            let _ = session.terminate();
            if wait_for(&session, Status::Exited).is_ok() {
                let _ = session.forget();
            }
        }
        let _ = std::fs::remove_file(self.0.directory().join("registry.lock"));
        let _ = std::fs::remove_dir(self.0.directory());
    }
}

#[test]
#[ignore = "requires the real per-session host next to the test executable"]
fn persistent_shell() -> io::Result<()> {
    #[cfg(windows)]
    if std::env::var_os("RECONSOLE_VIEW_PRODUCER").is_some() {
        return windows::produce();
    }
    if let Some(host) = std::env::var_os("RECONSOLE_TEST_HOST") {
        // Cargo's test executable layout varies by toolchain. Exercise the
        // same deployment as an editor without writing into Cargo's build tree.
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("reconsole-sdk-{}-{nonce:x}", std::process::id()));
        std::fs::create_dir(&root)?;
        let result = (|| -> io::Result<()> {
            let exe = root.join(format!("editor{}", std::env::consts::EXE_SUFFIX));
            std::fs::copy(std::env::current_exe()?, &exe)?;
            std::fs::copy(
                host,
                root.join(if cfg!(windows) {
                    "OpenConsole.exe"
                } else {
                    "reconsole-pty"
                }),
            )?;
            let status = Command::new(exe)
                .env_remove("RECONSOLE_TEST_HOST")
                .args(["--ignored", "--exact", "persistent_shell", "--nocapture"])
                .status()?;
            if !status.success() {
                return Err(io::Error::other("embedded session test failed"));
            }
            Ok(())
        })();
        std::fs::remove_dir_all(root)?;
        return result;
    }
    const WORKER: &str = "RECONSOLE_SDK_SMOKE_NAMESPACE";
    if let Ok(namespace) = std::env::var(WORKER) {
        let runtime = Runtime::open(&namespace)?;
        if std::env::var_os("RECONSOLE_TEST_MISSING_HOST").is_some() {
            let session = runtime.get("work")?;
            assert!(session.restart().is_err());
            assert_eq!(session.info()?.status, Status::Exited);
            return Ok(());
        }
        let builder = runtime.session("Work").cwd(std::env::current_dir()?);
        #[cfg(windows)]
        let builder = builder.history(256 * 1024);
        let session = builder.get_or_start(SHELL.0, SHELL.1)?;
        assert_eq!(session.info()?.status, Status::Detached);
        return Ok(());
    }

    // Race two independent launchers, then re-open from a third process after
    // both have exited. A contending caller must find the same live registration.
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let namespace = format!("smoke-{}-{nonce:x}", std::process::id());
    let _cleanup = Cleanup(Runtime::open(&namespace)?);
    #[cfg(unix)]
    {
        let runtime = &_cleanup.0;
        assert_eq!(
            runtime
                .session("work")
                .history(1024)
                .start("/bin/sh", &[])
                .err()
                .unwrap()
                .kind(),
            ErrorKind::Unsupported
        );
        assert!(
            runtime
                .session("work")
                .start("/reconsole-test-missing-program", &[])
                .is_err()
        );
        assert_eq!(
            runtime.get("work").err().unwrap().kind(),
            ErrorKind::NotFound
        );
    }
    let mut launcher = Command::new(std::env::current_exe()?);
    launcher
        .args(["--exact", "persistent_shell", "--ignored"])
        .env(WORKER, &namespace);
    let mut first = launcher.spawn()?;
    let mut second = launcher.spawn()?;
    let first = first.wait()?;
    let second = second.wait()?;
    assert!(first.success() && second.success());

    let runtime = Runtime::open(&namespace.to_ascii_uppercase())?;
    let session = runtime.get("WORK")?;
    assert_eq!(session.name(), "work");
    let pid = session.info()?.host.unwrap().pid;
    assert!(session.forget().is_err());
    assert_eq!(
        runtime
            .session("work")
            .start(SHELL.0, SHELL.1)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(
        session.attach_sized(501, 30).err().unwrap().kind(),
        ErrorKind::InvalidInput
    );
    let mut terminal = session.open_sized(96, 30)?;
    wait_for(&session, Status::Attached)?;
    assert!(session.open().is_err());
    assert_eq!(
        session.restart().unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(session.info()?.host.unwrap().pid, pid);
    assert_eq!(
        terminal.resize(80, 1).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    terminal.resize(100, 32)?;
    interact(&mut terminal)?;
    #[cfg(windows)]
    assert!(session.snapshot()?.text.contains("sdk-ok"));
    #[cfg(unix)]
    assert_eq!(
        session.snapshot().unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    let rows = runtime.statuses(|_| true)?;
    let host = &rows["work"]["host"];
    assert_eq!(host["pid"], pid);
    assert_eq!(
        (host["cols"].as_u64(), host["rows"].as_u64()),
        (Some(100), Some(32))
    );
    assert!(
        host.as_object()
            .unwrap()
            .keys()
            .all(|key| matches!(key.as_str(), "pid" | "cols" | "rows" | "telemetry"))
    );
    session.detach()?;
    drop(terminal);
    wait_for(&session, Status::Detached)?;
    session.resize(80, 24)?;
    let same = runtime.session("WORK").get_or_start("unused", &[])?;
    assert_eq!(same.info()?.host.unwrap().pid, pid);
    display_stream(&same).expect("managed view");
    wait_for(&session, Status::Detached)?;
    #[cfg(windows)]
    windows::exercise_views(&same, &runtime, &namespace).expect("Windows host integration");
    let mut terminal = same.attach()?;
    interact(&mut terminal)?;
    terminal.write_all(b"exit\r")?;
    wait_for(&session, Status::Exited)?;
    drop(terminal);
    for error in [
        session.attach().err().unwrap(),
        session.attach_view(80, 24).err().unwrap(),
        session.detach().unwrap_err(),
    ] {
        assert!(reconsole::is_session_exited(&error), "{error}");
        assert_eq!(error.kind(), ErrorKind::NotConnected);
    }
    assert_eq!(
        session.open_sized(80, 0).err().unwrap().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        runtime
            .session("work")
            .get_or_start(SHELL.0, SHELL.1)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::AlreadyExists
    );
    let saved = session.info()?;
    assert_eq!(saved.status, Status::Exited);

    // Run a real SDK client with no adjacent host. The failed restart must
    // leave a valid exited registration that a correct deployment can retry.
    let isolated = runtime
        .directory()
        .join(format!("no-host{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe()?, &isolated)?;
    let failed_launch = Command::new(&isolated)
        .args(["--exact", "persistent_shell", "--ignored"])
        .env(WORKER, &namespace)
        .env("RECONSOLE_TEST_MISSING_HOST", "1")
        .status();
    std::fs::remove_file(isolated)?;
    assert!(failed_launch?.success());

    let session = Runtime::open(&namespace)?.get("work")?;
    session.restart()?;
    let fresh = session.info()?;
    assert_eq!(fresh.status, Status::Detached);
    assert_eq!(fresh.command, saved.command);
    assert_eq!(fresh.cwd, saved.cwd);
    let fresh_host = fresh.host.unwrap();
    assert_ne!(fresh_host.pid, pid);
    assert_eq!(
        session.restart().unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    let view = session.open_view(88, 26)?;
    if fresh_host.extra.contains_key("telemetry") {
        assert!(
            view.capabilities().session_id().is_some(),
            "lost history budget"
        );
    }
    assert_eq!(session.info()?.host.unwrap().pid, fresh_host.pid);
    drop(view);
    wait_for(&session, Status::Detached)?;
    session.terminate()?;
    wait_for(&session, Status::Exited)?;

    // Legacy records have no history field. Two contenders must share one
    // new process and only one may acquire the seat.
    let path = runtime.directory().join("session-work.json");
    let mut record: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    record.as_object_mut().unwrap().remove("history");
    std::fs::write(path, serde_json::to_vec(&record)?)?;
    let mut terminal = std::thread::scope(|scope| {
        let other = scope.spawn(|| session.open());
        let first = session.open();
        match (first, other.join().unwrap()) {
            (Ok(terminal), Err(e)) | (Err(e), Ok(terminal)) => {
                assert_eq!(e.kind(), ErrorKind::ResourceBusy, "{e}");
                terminal
            }
            _ => panic!("expected exactly one active seat"),
        }
    });
    interact(&mut terminal)?;
    session.terminate()?;
    wait_for(&session, Status::Exited)?;
    drop(terminal);
    session.forget()?;
    assert_eq!(
        runtime.get("work").err().unwrap().kind(),
        ErrorKind::NotFound
    );
    Ok(())
}
