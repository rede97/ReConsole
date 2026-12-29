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
        for info in self.0.sessions().unwrap_or_default() {
            if let Ok(session) = self.0.get(&info.name) {
                let _ = session.terminate();
                if wait_for(&session, Status::Exited).is_ok() {
                    let _ = session.forget();
                }
            }
        }
        let _ = self.0.clear_recent();
        let _ = std::fs::remove_file(self.0.directory().join("registry.lock"));
        let _ = std::fs::remove_dir(self.0.directory());
    }
}

// Exercise actual host identity, the exclusive interactive seat, and cleanup
// without a manager. A list or watch request must not be needed for collection.
fn independent_instances(runtime: &Runtime, namespace: &str) -> io::Result<()> {
    runtime.clear_recent()?;
    let cwd = runtime.directory().join("project with spaces");
    std::fs::create_dir(&cwd)?;
    let launch = || runtime.launch().cwd(&cwd).start(SHELL.0, SHELL.1);
    let (first, second) = std::thread::scope(|scope| {
        let other = scope.spawn(launch);
        (launch(), other.join().unwrap())
    });
    let (first, second) = (first?, second?);
    assert_ne!(first.name(), second.name());
    assert!(first.info()?.auto_remove);
    assert!(first.info()?.remember);
    assert_ne!(
        first.info()?.host.unwrap().pid,
        second.info()?.host.unwrap().pid
    );
    let recent = Runtime::open(namespace)?.recent()?;
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].cwd, cwd);
    let id = &recent[0].id;
    let profile = reconsole::Profile {
        name: "Current Shell".into(),
        command: recent[0].command.clone(),
    };
    runtime.create_profile(&profile)?;
    let from_profile = runtime.launch_profile("current shell", Some(&cwd), 0)?;
    let launched = from_profile.info()?;
    assert_eq!(launched.command, profile.command);
    assert_eq!(launched.host.unwrap().extra["profile"], profile.name);
    assert_eq!(launched.cwd.as_ref(), Some(&cwd));
    let mut changed = profile.clone();
    changed.command[0] = "reconsole-profile-missing-program".into();
    runtime.update_profile(&profile, &changed)?;
    runtime.remove_profile(&changed)?;
    let current = from_profile.info()?.host.unwrap();
    assert!(!current.extra.contains_key("profile"));
    let after_profile = runtime.recent()?;
    assert_eq!(after_profile.len(), 1);
    assert_eq!(after_profile[0].id, *id);
    assert!(
        runtime
            .launch()
            .start("reconsole-does-not-exist-test", &[])
            .is_err()
    );
    let after_failure = runtime.recent()?;
    assert_eq!(after_failure.len(), 1);
    assert_eq!(&after_failure[0].id, id);
    assert_eq!(after_failure[0].last_used_ms, after_profile[0].last_used_ms);

    let private = runtime.launch().remember(false).start(SHELL.0, SHELL.1)?;
    assert_eq!(runtime.recent()?.len(), 1);
    assert!(!runtime.get(private.name())?.info()?.remember);
    let different = runtime.launch().start(SHELL.0, SHELL.1)?;
    assert_eq!(runtime.recent()?.len(), 2);
    let replay = runtime.replay(id)?;
    assert_ne!(replay.name(), first.name());
    assert_eq!(replay.info()?.cwd.as_ref(), Some(&cwd));
    assert_eq!(replay.info()?.command, first.info()?.command);
    assert_eq!(runtime.recent()?[0].id, *id);
    assert_eq!(runtime.sessions()?.len(), 6);

    // This recipe previously ran with an explicit zero budget. A replay
    // is a new instance, not a reattachment to a host with the old limits.
    let view = replay.attach_view(80, 24)?;
    let paged = cfg!(unix) || replay.info()?.host.unwrap().extra.contains_key("telemetry");
    assert_eq!(view.capabilities().session_id().is_some(), paged);
    drop(view);
    wait_for(&replay, Status::Detached)?;
    let view = from_profile.attach_view(80, 24)?;
    assert!(view.capabilities().session_id().is_none());
    drop(view);
    wait_for(&from_profile, Status::Detached)?;

    let mut tty = first.attach()?;
    #[cfg(windows)]
    {
        assert_eq!(
            first.serial_settings().unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(
            first
                .configure_serial(&reconsole::serial::Settings::default())
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
    }
    interact(&mut tty)?;
    first.detach()?;
    drop(tty);
    wait_for(&first, Status::Detached)?;
    runtime.forget_recent(id)?;
    assert_eq!(
        runtime.replay(id).err().unwrap().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(runtime.recent()?.len(), 1);
    runtime.clear_recent()?;
    assert!(runtime.recent()?.is_empty());
    assert!(runtime.get(first.name())?.info()?.remember);
    let mut tty = first.attach()?;
    interact(&mut tty)?;
    tty.write_all(b"exit\r")?;
    // A successful write does not mean the host has consumed the command.
    // Wait for the shell to close its stream before testing registry cleanup.
    let mut buf = [0; 4096];
    while tty.read(&mut buf, 5000)? != 0 {}
    drop(tty);
    for session in [&second, &private, &different, &replay, &from_profile] {
        session.terminate()?;
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    while !runtime.is_empty()? {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "instances not reclaimed",
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for session in [first, second, private, different, replay, from_profile] {
        assert!(
            !runtime
                .directory()
                .join(format!("session-{}.rckey", session.name()))
                .exists()
        );
        assert_eq!(
            runtime.get(session.name()).err().unwrap().kind(),
            ErrorKind::NotFound
        );
    }
    assert!(runtime.recent()?.is_empty());
    std::fs::remove_dir(cwd)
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
                .history(reconsole::MAX_HISTORY_BYTES + 1)
                .start("/bin/sh", &[])
                .err()
                .unwrap()
                .kind(),
            ErrorKind::InvalidInput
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
    assert!(!session.info()?.auto_remove);
    assert_eq!(runtime.recent()?.len(), 1);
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
        session.attach_for(pid, None).err().unwrap().kind(),
        ErrorKind::ResourceBusy
    );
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
    {
        // A raw VT read has no frame boundary. Establish visibility on the
        // native page before requiring every concurrent reader to see it.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let screen = session.snapshot()?;
            if screen.text.contains("sdk-ok") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "shell responded but native readback did not show sdk-ok: {:?}",
                screen.text
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    #[cfg(windows)]
    std::thread::scope(|scope| {
        let together = std::sync::Arc::new(std::sync::Barrier::new(4));
        for _ in 0..4 {
            let together = together.clone();
            let session = &session;
            scope.spawn(move || {
                together.wait();
                for _ in 0..4 {
                    assert!(session.snapshot_for(pid).unwrap().text.contains("sdk-ok"));
                }
            });
        }
    });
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
    assert!(host.as_object().unwrap().keys().all(|key| matches!(
        key.as_str(),
        "pid" | "cols" | "rows" | "telemetry" | "title" | "cwd" | "started_at_ms"
    )));
    #[cfg(windows)]
    {
        let start = host["started_at_ms"].as_u64().unwrap();
        assert!(start >= (nonce / 1_000_000) as u64);
        assert_eq!(session.info()?.host.unwrap().extra["started_at_ms"], start);
        let listed = runtime.sessions()?;
        let host = listed[0].host.as_ref().unwrap();
        assert_eq!(host.extra["started_at_ms"], start);
    }
    assert_eq!(
        session.terminate_for(0).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    // The legacy v1 host has no conditional shutdown method. It must not
    // interpret an unsupported request as an unconditional shutdown.
    let guard = session.terminate_if(pid, false).unwrap_err().kind();
    assert!(matches!(
        guard,
        ErrorKind::ResourceBusy | ErrorKind::Unsupported
    ));
    session.detach()?;
    drop(terminal);
    wait_for(&session, Status::Detached)?;
    assert_eq!(session.terminate_if(pid, true).unwrap_err().kind(), guard);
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
    // A stale selection must not expose the replacement's screen, claim its
    // seat or apply a resize, even when the name is still registered.
    for error in [
        session.snapshot_for(pid).unwrap_err(),
        session.attach_for(pid, Some((77, 21))).err().unwrap(),
        session.attach_view_for(pid, 77, 21).err().unwrap(),
        session.terminate_for(pid).unwrap_err(),
        session.terminate_if(pid, false).unwrap_err(),
    ] {
        assert_eq!(error.kind(), ErrorKind::AlreadyExists, "{error}");
    }
    let unchanged = session.info()?.host.unwrap();
    assert!(!unchanged.attached);
    assert_eq!(
        (unchanged.cols, unchanged.rows),
        (fresh_host.cols, fresh_host.rows)
    );
    let view = session.attach_view_for(fresh_host.pid, 77, 21)?;
    wait_for(&session, Status::Attached)?;
    drop(view);
    wait_for(&session, Status::Detached)?;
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
    session.terminate_for(fresh_host.pid)?;
    wait_for(&session, Status::Exited)?;

    // Legacy records have no history field. Two contenders must share one
    // new process and only one may acquire the seat.
    let path = runtime.directory().join("session-work.json");
    let mut record: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    record.as_object_mut().unwrap().remove("history");
    record.as_object_mut().unwrap().remove("history_rows");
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
    assert_eq!(runtime.recent()?.len(), 1);
    independent_instances(&runtime, &namespace)?;
    legacy_instances(&runtime, &namespace)
}

fn legacy_instances(runtime: &Runtime, namespace: &str) -> io::Result<()> {
    let old = runtime
        .session("generated-old")
        .remember(false)
        .start(SHELL.0, SHELL.1)?;
    let named = runtime
        .session("generated-named")
        .remember(false)
        .start(SHELL.0, SHELL.1)?;
    let path = runtime.directory().join("session-generated-old.json");
    let mut record: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    for key in ["auto_remove", "remember"] {
        record.as_object_mut().unwrap().remove(key);
    }
    std::fs::write(path, serde_json::to_vec(&record)?)?;
    let upgraded =
        Runtime::open_with_legacy_instances(namespace, |name| name.starts_with("generated-"))?;
    assert_eq!(upgraded.sessions()?.len(), 2);
    let mut tty = old.attach()?;
    interact(&mut tty)?;
    assert_eq!(upgraded.get(old.name())?.info()?.status, Status::Attached);
    drop(tty);
    wait_for(&old, Status::Detached)?;
    named.terminate()?;
    wait_for(&named, Status::Exited)?;
    assert_eq!(upgraded.sessions()?.len(), 2);
    old.terminate()?;
    let deadline = Instant::now() + Duration::from_secs(6);
    while upgraded.sessions()?.len() > 1 {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "legacy instance not collected",
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        upgraded.get(old.name()).err().unwrap().kind(),
        ErrorKind::NotFound
    );
    assert!(
        !runtime
            .directory()
            .join("session-generated-old.rckey")
            .exists()
    );
    assert!(!upgraded.get(named.name())?.info()?.auto_remove);
    named.forget()?;
    assert!(upgraded.recent()?.is_empty());
    Ok(())
}
