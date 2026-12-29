#![cfg(any(target_os = "linux", target_os = "macos"))]

use reconsole::unix::UnixBackend;
use reconsole_tty::unix::{Channel, Namespace, PROOF_TIMEOUT, TIMEOUT, Timed, peer};
use reconsole_tty::{
    Boundary, Output, OutputDecoder, SessionBackend, Terminal, authenticate_client, read_reply,
    write_request,
};
use serde_json::json;
use std::fs::{self, DirBuilder, File};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::thread;
use std::time::{Duration, Instant};

const SESSION: &str = "shell";

fn until(mut predicate: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(Instant::now() < end, "timed out waiting for session state");
        thread::sleep(Duration::from_millis(10));
    }
}

fn expect(term: &impl Terminal, marker: &str) -> io::Result<()> {
    let mut bytes = [0; 4096];
    let mut used = 0;
    while !bytes[..used]
        .windows(marker.len())
        .any(|s| s == marker.as_bytes())
    {
        let n = term.read(&mut bytes[used..], 3000)?;
        assert_ne!(
            n,
            0,
            "missing {marker} in {:?}",
            String::from_utf8_lossy(&bytes[..used])
        );
        used += n;
    }
    Ok(())
}

fn expect_exact(term: &impl Terminal, mut expected: &[u8]) -> io::Result<()> {
    let mut buf = [0; 128];
    while !expected.is_empty() {
        let n = term.read(&mut buf[..expected.len()], 3000)?;
        assert_ne!(n, 0, "missing VT bytes: {expected:?}");
        assert_eq!(&buf[..n], &expected[..n]);
        expected = &expected[n..];
    }
    Ok(())
}

fn startup_handoff(backend: &UnixBackend, cwd: &Path) -> io::Result<()> {
    // Synchronize through files rather than guessing when the PTY has
    // produced output. The host drains ready output before servicing info.
    let script = r#"
        stty -echo
        printf '\033[32mfirst\033[0m>'
        : >prompt
        read line
        printf 'live:%s' "$line"
        while [ ! -f detached ]; do sleep 0.02; done
        root=$PWD
        cd /
        printf 'offline\033]2;detached\007\033]7;file:///reported\007'
        : >"$root/written"
        read line
        printf '\033]0;\007again:%s' "$line"
        read line
    "#;
    backend.start(SESSION, cwd, &["/bin/sh", "-c", script], 0)?;
    until(|| Path::new("prompt").exists());
    let info = backend.info(SESSION)?.unwrap();
    assert!(!info.attached);
    #[cfg(target_os = "linux")]
    assert_eq!(info.extra["cwd"].as_str(), cwd.to_str());
    let (term, caps) = backend.attach_view(SESSION, 100, 30)?;
    assert!(caps.session_id().is_none());
    assert!(!caps.activity());
    assert_eq!(
        term.history_page(0, 1, 1).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    term.input(b"one\n")?;
    expect_exact(&term, b"\x1b[32mfirst\x1b[0m>live:one")?;
    backend.detach(SESSION)?;
    fs::write("detached", b"")?;
    until(|| Path::new("written").exists());
    let info = backend.info(SESSION)?.unwrap();
    assert!(!info.attached);
    assert_eq!(info.extra["title"], "detached");
    #[cfg(target_os = "linux")]
    assert_eq!(info.extra["cwd"], "/");
    #[cfg(target_os = "macos")]
    assert_eq!(info.extra["cwd"], "/reported");
    let again = backend.attach(SESSION, None)?;
    // A normal, idle program does not use the alternate page or redraw on
    // WINCH. Both title and current cells must arrive before any client input.
    expect_exact(&again, b"\x1b]2;detached\x1b\\")?;
    expect(&again, "offline")?;
    again.input(b"two\n")?;
    expect(&again, "\x1b]0;\x07again:two")?;
    assert!(!backend.info(SESSION)?.unwrap().extra.contains_key("title"));
    backend.terminate(SESSION)?;
    backend.forget(SESSION)?;
    Ok(())
}

fn fullscreen_reconnect(backend: &UnixBackend, cwd: &Path) -> io::Result<()> {
    // The application enables tracking once. Like a TUI, it paints a full
    // frame on WINCH, not on every update. No input is needed to wake it.
    let script = r#"
        stty -echo
        trap 'printf "redraw:"; stty size; : >painted' WINCH
        printf '\033[?1049h\033[?25l\033[?1000hfirst'
        while [ ! -f dropped ]; do sleep 0.02; done
        printf '\033[?1000l\033[?1002;1006hoffline'
        : >tracking
        while [ ! -f painted ]; do sleep 0.02; done
        IFS= read -r event
        printf 'input:%s' "$event"
        IFS= read -r end
    "#;
    backend.start(SESSION, cwd, &["/bin/sh", "-c", script], 0)?;
    let first = backend.attach(SESSION, None)?;
    expect_exact(&first, b"\x1b[?1049h\x1b[?25l\x1b[?1000hfirst")?;
    let pid = backend.info(SESSION)?.unwrap().pid;
    drop(first);
    until(|| !backend.info(SESSION).unwrap().unwrap().attached);
    fs::write("dropped", b"")?;
    until(|| Path::new("tracking").exists());
    assert_eq!(backend.info(SESSION)?.unwrap().pid, pid);
    let again = backend.attach(SESSION, Some((80, 24)))?;
    expect_exact(&again, b"\x1b[?1049h\x1b[?25l\x1b[?1002h\x1b[?1006h")?;
    expect(&again, "redraw:24 80\r\n")?;
    again.input(b"\x1b[<65;48;16Mq\n")?;
    expect_exact(&again, b"input:\x1b[<65;48;16Mq")?;
    backend.terminate(SESSION)?;
    backend.forget(SESSION)
}

fn committed(
    term: &impl Terminal,
    decoder: &mut OutputDecoder,
    marker: &[u8],
) -> io::Result<(Vec<u8>, Boundary)> {
    let mut buf = [0; 29];
    let mut display = Vec::new();
    let mut mark = None;
    loop {
        let n = term.read(&mut buf, 3000)?;
        assert_ne!(n, 0, "missing history commit");
        decoder.feed(&buf[..n], |event| match event {
            Output::Bytes(bytes) => display.extend_from_slice(bytes),
            Output::Commit(b) => {
                if marker.is_empty() || display.windows(marker.len()).any(|w| w == marker) {
                    mark = Some(b);
                }
            }
            Output::Activity(..) => {}
        })?;
        if let Some(mark) = mark {
            return Ok((display, mark));
        }
    }
}

fn check_page_identity(pid: u32, id: &str, mark: Boundary) -> io::Result<()> {
    let scope = Namespace::new("smoke")?;
    let file = File::open(scope.key_path(SESSION)?)?;
    let inode = file.metadata()?.ino();
    let mut key = [0; 32];
    file.read_exact_at(&mut key, 4)?;
    let connect = |channel, secret: &[u8; 32]| -> io::Result<UnixStream> {
        let path = scope.socket(inode, channel);
        let socket = UnixStream::connect(&path)?;
        peer(&socket, Some(pid))?;
        authenticate_client(
            &mut Timed::new(&socket, PROOF_TIMEOUT),
            path.as_os_str().as_encoded_bytes(),
            pid,
            process::id(),
            secret,
        )?;
        Ok(socket)
    };
    let reserve = |session_id: &str| -> io::Result<()> {
        let ctl = connect(Channel::Control, &key)?;
        let mut io = Timed::new(&ctl, TIMEOUT);
        write_request(
            &mut io,
            "session.history",
            &json!({
                "format":"lines","session_id":session_id,"generation":mark.generation,
                "before":mark.next,"rows":2
            }),
        )?;
        read_reply(
            &mut io,
            "session.history",
            pid,
            scope.name(),
            scope.owner(),
            SESSION,
        )?;
        Ok(())
    };
    let first = if id.starts_with('0') { "1" } else { "0" };
    let stale = format!("{first}{}", &id[1..]);
    assert_eq!(reserve(&stale).unwrap_err().kind(), ErrorKind::InvalidData);
    reserve(id)?;
    // Possession of the key by another PID must not consume our reservation.
    let status = Command::new(std::env::current_exe()?)
        .args(["--exact", "native_session", "--nocapture"])
        .env("RECONSOLE_TEST_STAGE", "wrong-page-pid")
        .status()?;
    assert!(status.success());
    let mut wrong = key;
    wrong[0] ^= 1;
    assert_eq!(
        connect(Channel::History, &wrong).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    Ok(())
}

fn history_paging(backend: &UnixBackend, cwd: &Path) -> io::Result<()> {
    let script = r#"
        stty -echo
        test -z "${RECONSOLE_PTY_HISTORY_LIMITS+x}" || exit 1
        printf 'ready>'
        : >history-ready
        while [ ! -f history-go ]; do sleep 0.02; done
        printf '\033[H\033[2J\033]52;c;private\007line0\n\033[1;31m12345678\033[m9\nline3\nlive4\nlive5\nlive6'
        printf '\033[?1049hother\nalt1\nalt2\nalt3\033[?1049l\033]2;offline-title\007'
        read line
        printf '\033[3J\033[2J\033[Hnew1\nnew2\nnew3\nnew4\033]2;cleared\007'
        read line
        i=0
        while [ "$i" -lt 80 ]; do printf '\nr%s' "$i"; i=$((i+1)); done
        printf '\033]2;evicted\007'
        read line
    "#;
    backend.start(SESSION, cwd, &["/bin/sh", "-c", script], 1024)?;
    until(|| Path::new("history-ready").exists());
    let raw = backend.attach(SESSION, Some((8, 3)))?;
    expect_exact(&raw, b"ready>")?;
    assert_eq!(
        raw.history_page(0, 1, 1).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    backend.detach(SESSION)?;
    fs::write("history-go", b"")?;
    until(|| {
        let info = backend.info(SESSION).unwrap().unwrap();
        info.extra
            .get("title")
            .is_some_and(|v| v == "offline-title")
    });
    let info = backend.info(SESSION)?.unwrap();
    assert_eq!(info.extra["history"]["stored_rows"], 4);
    assert_eq!(info.extra["history"]["budget_bytes"], 1024);
    let (term, caps) = backend.attach_view(SESSION, 8, 3)?;
    let id = caps.session_id().unwrap();
    let mut decoder = OutputDecoder::new(&caps);
    let (display, mark) = committed(&term, &mut decoder, b"")?;
    assert_eq!((mark.first, mark.next), (0, 4));
    assert!(display.starts_with(b"\x1b]2;offline-title\x1b\\"));
    let restored = std::str::from_utf8(&display).unwrap();
    for forbidden in ["line0", "alt1", "private", "\x1b]52"] {
        assert!(!restored.contains(forbidden));
    }
    let mut screen = vt100::Parser::new(3.try_into().unwrap(), 8.try_into().unwrap(), 0);
    screen.process(&display);
    assert_eq!(screen.screen().contents(), "live4\nlive5\nlive6");
    check_page_identity(info.pid, id, mark)?;
    for rows in [0, 129] {
        assert_eq!(
            term.history_page(mark.generation, mark.next, rows)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
    let page = term.history_page(mark.generation, mark.next, 2)?;
    assert_eq!(page.boundary, mark);
    assert_eq!(page.lines[0].text, "9");
    assert_eq!(page.lines[1].text, "line3");
    let older = term.history_page(mark.generation, page.lines[0].line_id, 128)?;
    assert_eq!(older.lines[0].text, "line0");
    assert_eq!(older.lines[1].text, "12345678");
    assert!(older.lines[1].wrapped);
    assert_eq!(older.lines[1].runs[0].flags, 1);
    assert_eq!(older.lines[1].runs[0].foreground, 1);
    backend.detach(SESSION)?;
    let (again, again_caps) = backend.attach_view(SESSION, 8, 3)?;
    assert_eq!(again_caps.session_id(), Some(id));
    let mut decoder = OutputDecoder::new(&again_caps);
    let (restored, initial) = committed(&again, &mut decoder, b"")?;
    assert_eq!(initial, mark);
    assert_eq!(restored, display);
    again.input(b"clear\n")?;
    let (_, cleared) = committed(&again, &mut decoder, b"\x1b]2;cleared\x07")?;
    let stale = again.history_page(mark.generation, mark.next, 128)?;
    assert_eq!(stale.boundary, cleared);
    assert!(stale.lines.is_empty());
    assert_eq!(cleared.first, mark.next);
    let fresh = again.history_page(cleared.generation, cleared.next, 128)?;
    assert_eq!(fresh.lines[0].text, "new1");
    again.input(b"fill\n")?;
    let (_, full) = committed(&again, &mut decoder, b"\x1b]2;evicted\x07")?;
    assert!(full.first > cleared.next);
    let info = backend.info(SESSION)?.unwrap();
    assert!(info.extra["history"]["stored_bytes"].as_u64().unwrap() <= 1024);
    let last = again.history_page(full.generation, full.next, 1)?;
    assert_eq!(last.lines[0].text, "r76");
    backend.terminate(SESSION)?;
    backend.forget(SESSION)
}

fn manager(stage: &str) -> io::Result<()> {
    let cwd = std::env::current_dir()?;
    let backend = UnixBackend::new("smoke")?;
    let start = |program, history| backend.start(SESSION, &cwd, &[program, "-i"], history);
    if stage == "cleanup" {
        let _ = backend.terminate(SESSION);
        return Ok(());
    }
    if stage == "wrong-page-pid" {
        let scope = Namespace::new("smoke")?;
        let file = File::open(scope.key_path(SESSION)?)?;
        let mut key = [0; 32];
        file.read_exact_at(&mut key, 4)?;
        let path = scope.socket(file.metadata()?.ino(), Channel::History);
        let stream = UnixStream::connect(&path)?;
        let pid = peer(&stream, None)?;
        let error = authenticate_client(
            &mut Timed::new(&stream, PROOF_TIMEOUT),
            path.as_os_str().as_encoded_bytes(),
            pid,
            process::id(),
            &key,
        )
        .unwrap_err();
        assert_ne!(error.kind(), ErrorKind::TimedOut);
        return Ok(());
    }
    if stage == "launch" {
        assert!(start("/reconsole-test-missing-program", 0).is_err());
        assert!(!backend.has_credential(SESSION)?);
        assert_eq!(
            backend.info(SESSION).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        startup_handoff(&backend, &cwd)?;
        fullscreen_reconnect(&backend, &cwd)?;
        history_paging(&backend, &cwd)?;
        // A non-CLOEXEC lock from the embedding application must not survive
        // in the persistent host or its shell.
        let lock = File::create("editor.lock")?;
        lock.lock()?;
        assert_eq!(
            unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, 0) },
            0
        );
        start("/bin/sh", 0)?;
        drop(lock);
        File::open("editor.lock")?.try_lock()?;
        let info = backend.info(SESSION)?.unwrap();
        assert!(!info.attached);
        fs::write("host.pid", info.pid.to_string())?;
        let terminal = backend.attach(SESSION, Some((102, 33)))?;
        terminal.input(b"stty -echo; test -t 0 && test -t 1 && test -t 2 && echo $$ >shell.pid && stty size </dev/tty\n")?;
        expect(&terminal, "33 102\r\n")?;
        // Exit without detach, unwinding, or waiting for the host.
        process::exit(0);
    }

    let original_pid = fs::read_to_string("host.pid")?;
    let shell = fs::read_to_string("shell.pid")?;
    let shell = shell.trim().parse::<u32>().unwrap();
    until(|| !backend.info(SESSION).unwrap().unwrap().attached);
    assert_eq!(
        backend.info(SESSION)?.unwrap().pid.to_string(),
        original_pid
    );
    assert_eq!(
        start("/bin/sh", 0).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert!(backend.forget(SESSION).is_err());
    let key = backend.directory().join("session-shell.rckey");
    assert_eq!(fs::metadata(backend.directory())?.mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&key)?.mode() & 0o777, 0o600);
    // The same UID and a real host PID are insufficient without the proof.
    let file = File::options().read(true).write(true).open(&key)?;
    let mut byte = [0];
    file.read_exact_at(&mut byte, 4)?;
    file.write_all_at(&[byte[0] ^ 1], 4)?;
    let rejected = backend.info(SESSION);
    file.write_all_at(&byte, 4)?;
    assert_eq!(rejected.unwrap_err().kind(), ErrorKind::PermissionDenied);
    let term = backend.attach(SESSION, None)?;
    assert_eq!(
        backend.attach(SESSION, None).err().unwrap().kind(),
        ErrorKind::ResourceBusy
    );
    assert_eq!(
        backend.snapshot(SESSION).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    term.resize(128, 51)?;
    term.input(b"printf 'live:%s:%s\\n' \"$$\" \"$(stty size </dev/tty)\"\n")?;
    expect(&term, &format!("live:{shell}:51 128\r\n"))?;
    term.input(b"echo ready; while [ ! -f go ]; do sleep 0.02; done; dd if=/dev/zero bs=65536 count=8 2>/dev/null; : >drained\n")?;
    expect(&term, "ready\r\n")?;
    backend.detach(SESSION)?;
    assert_eq!(term.read(&mut [0; 1], 1000)?, 0);
    fs::write("go", b"")?;
    until(|| Path::new("drained").exists());
    backend.resize(SESSION, 91, 28)?;
    let again = backend.attach(SESSION, None)?;
    again.input(b"printf 'again:%s:%s\\n' \"$$\" \"$(stty size </dev/tty)\"\n")?;
    expect(&again, &format!("again:{shell}:28 91\r\n"))?;
    backend.terminate(SESSION)?;
    until(|| backend.info(SESSION).unwrap().is_none());
    assert_eq!(unsafe { libc::kill(shell as libc::pid_t, 0) }, -1);
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    assert_eq!(
        start("/bin/sh", 0).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    backend.forget(SESSION)?;
    assert!(!backend.has_credential(SESSION)?);
    assert_eq!(
        backend.info(SESSION).unwrap_err().kind(),
        ErrorKind::NotFound
    );

    // Reuse the forgotten name. A natural shell exit must also close all
    // listeners and unlock the credential without a terminate request.
    start("/bin/sh", 1024)?;
    let scope = Namespace::new("smoke")?;
    let inode = fs::metadata(&key)?.ino();
    let terminal = backend.attach(SESSION, None)?;
    terminal.input(b"exit\n")?;
    until(|| matches!(backend.info(SESSION), Ok(None)));
    for channel in [Channel::Control, Channel::Vt, Channel::History] {
        assert!(!scope.socket(inode, channel).try_exists()?);
    }
    backend.forget(SESSION)?;
    assert!(!backend.has_credential(SESSION)?);
    Ok(())
}

#[test]
fn native_session() -> io::Result<()> {
    if let Ok(stage) = std::env::var("RECONSOLE_TEST_STAGE") {
        return manager(&stage);
    }
    // Cross-built tests can select the deployed host on the target machine.
    // Deploy an actual adjacent pair without modifying the build directory or
    // the parent test process's environment, even under concurrent test runs.
    let suffix = getrandom::u64().map_err(|e| io::Error::other(e.to_string()))?;
    let root = PathBuf::from("/tmp")
        .canonicalize()?
        .join(format!("reconsole-smoke-{suffix:x}"));
    DirBuilder::new().mode(0o700).create(&root)?;
    let exe = root.join("manager");
    let run = |stage: &str| {
        Command::new(&exe)
            .args(["--exact", "native_session", "--nocapture"])
            .env("RECONSOLE_TEST_STAGE", stage)
            .env("XDG_RUNTIME_DIR", &root)
            .env("HOME", &root)
            .env_remove("ENV")
            .env("PS1", "")
            .current_dir(&root)
            .status()
    };
    let result = (|| {
        fs::copy(std::env::current_exe()?, &exe)?;
        let host = std::env::var_os("RECONSOLE_TEST_HOST")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_reconsole-pty").into());
        fs::copy(host, root.join("reconsole-pty"))?;
        for stage in ["launch", "resume"] {
            if !run(stage)?.success() {
                return Err(io::Error::other(format!("{stage} manager failed")));
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = run("cleanup");
    }
    fs::remove_dir_all(root)?;
    result
}
