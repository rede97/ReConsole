//! Deploy the persistent OpenConsole.exe beside this test, or set
//! RECONSOLE_TEST_HOST to the built host. No physical serial device required.
#![cfg(windows)]

use reconsole::serial::{Enter, Flow, Input, Mode, Newline, Settings, from_command, ports};
use reconsole::{Runtime, Status};
use std::io::{self, ErrorKind, Write};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Cleanup(Runtime);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for entry in self.0.sessions().unwrap_or_default() {
            if let Ok(session) = self.0.get(&entry.name) {
                let _ = session.terminate();
            }
        }
        let _ = self.0.clear_recent();
        let _ = std::fs::remove_file(self.0.directory().join("registry.lock"));
        let _ = std::fs::remove_dir(self.0.directory());
    }
}

fn until(mut done: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(6);
    while !done()? {
        if Instant::now() >= deadline {
            return Err(ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    Ok(())
}

#[test]
#[ignore = "requires the matching persistent serial host"]
fn persistent_serial() -> io::Result<()> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let id = format!("serial-{}-{nonce:x}", std::process::id());
    if let Some(host) = std::env::var_os("RECONSOLE_TEST_HOST") {
        let root = std::env::temp_dir().join(format!("test {id}"));
        std::fs::create_dir(&root)?;
        let result = (|| -> io::Result<()> {
            let exe = root.join("editor.exe");
            std::fs::copy(std::env::current_exe()?, &exe)?;
            std::fs::copy(host, root.join("OpenConsole.exe"))?;
            let status = Command::new(exe)
                .env_remove("RECONSOLE_TEST_HOST")
                .args(["--ignored", "--exact", "persistent_serial", "--nocapture"])
                .status()?;
            if !status.success() {
                return Err(io::Error::other("serial client test failed"));
            }
            Ok(())
        })();
        std::fs::remove_dir_all(root)?;
        return result;
    }

    let initial = Settings {
        port: "COM65535".into(),
        ..Settings::default()
    };
    if ports()?.contains(&initial.port) {
        return Err(io::Error::other(
            "COM65535 is occupied; refusing hardware test",
        ));
    }
    let cleanup = Cleanup(Runtime::open(&id)?);
    let runtime = &cleanup.0;
    let session = runtime.launch_serial(&initial, 1024 * 1024)?;
    until(|| Ok(session.snapshot()?.text.contains("COM65535 unavailable")))?;
    let info = session.info()?;
    assert!(info.auto_remove);
    assert_eq!(from_command(&info.command).unwrap(), initial);
    let pid = info.host.unwrap().pid;
    let mut tty = session.attach()?;
    tty.write_all(b"\x01b\x01q")?;
    assert_eq!(session.serial_settings()?, initial);
    let mut live = initial.clone();
    live.baud = 9600;
    live.flow = Flow::Hardware;
    live.mode = Mode::AT;
    session.configure_serial(&live)?;
    live.mode = Mode {
        input: Input::Echo,
        enter: Enter::Lf,
        newline: Newline::CrLf,
        vt: false,
    };
    session.configure_serial(&live)?;
    drop(tty);
    until(|| Ok(session.info()?.status == Status::Detached))?;
    let next = Runtime::open(&id)?.get(session.name())?;
    assert_eq!(next.serial_settings()?, live);
    assert_eq!(next.info()?.host.unwrap().pid, pid);
    let view = next.attach_view(90, 24)?;
    assert!(view.capabilities().session_id().is_some());
    live.mode = Mode::LOG;
    live.flow = Flow::Software;
    next.configure_serial(&live)?;
    assert_eq!(next.serial_settings()?, live);
    live.mode.vt = true;
    next.configure_serial(&live)?;
    live.mode = Mode::TERM;
    assert_eq!(next.serial_settings()?, live);
    assert_eq!(
        next.configure_serial(&Settings::default())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(next.serial_settings()?, live);
    drop(view);
    next.terminate()?;
    until(|| runtime.is_empty())?;

    let recent = runtime.recent()?;
    assert_eq!(from_command(&recent[0].command).unwrap(), initial);
    let replay = runtime.replay(&recent[0].id)?;
    assert_ne!(replay.name(), session.name());
    assert_eq!(replay.serial_settings()?, initial);
    replay.terminate()?;
    let mut lower = initial;
    lower.port.make_ascii_lowercase();
    lower.mode = Mode {
        vt: true,
        ..Mode::AT
    };
    let again = runtime.launch_serial(&lower, 0)?;
    assert_eq!(again.serial_settings()?.mode, Mode::TERM);
    let distinct = runtime.launch_serial(&live, 0)?;
    let profile = reconsole::Profile {
        name: "Board".into(),
        command: reconsole::serial::profile_command(&live)?,
    };
    runtime.create_profile(&profile)?;
    assert_eq!(
        runtime
            .launch_profile("board", None, 0)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::InvalidInput
    );
    let board = runtime.launch_profile("board", Some(std::path::Path::new(&lower.port)), 0)?;
    assert_eq!(board.serial_settings()?, live);
    let host = board.info()?.host.unwrap();
    assert_eq!(host.extra["profile"], profile.name);
    runtime.remove_profile(&profile)?;
    assert_eq!(
        board.terminate_if(host.pid, true).unwrap_err().kind(),
        ErrorKind::ResourceBusy
    );
    board.terminate_if(host.pid, false)?;
    let recent = runtime.recent()?;
    assert_eq!(recent.len(), 2);
    assert_eq!(from_command(&recent[0].command).unwrap(), live);
    assert_eq!(recent[1].history, 0);
    again.terminate()?;
    distinct.terminate()?;
    until(|| runtime.is_empty())
}
