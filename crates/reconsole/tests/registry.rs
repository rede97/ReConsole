use reconsole::{Runtime, Status};
use serde_json::json;
use std::fs;
use std::io::{self, ErrorKind};
use std::time::{SystemTime, UNIX_EPOCH};

fn isolated_runtime(case: &str) -> io::Result<Runtime> {
    // Parallel tests share a PID and can start in the same clock tick.
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    Runtime::open(&format!("test-{case}-{}-{nonce:x}", std::process::id()))
}

#[test]
fn history_settings_are_per_service_and_reject_stale_and_invalid_edits() -> io::Result<()> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("rows-{}-{nonce:x}", std::process::id());
    let first = Runtime::open(&name)?;
    let other = Runtime::open(&name.to_ascii_uppercase())?;
    let separate = isolated_runtime("other")?;
    let original = first.history_rows()?;
    first.set_history_rows(1_000, Some(original))?;
    assert_eq!(other.history_rows()?, 1_000);
    assert_eq!(separate.history_rows()?, original);
    assert_eq!(
        other
            .set_history_rows(0, Some(original))
            .unwrap_err()
            .kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(
        first
            .set_history_rows(reconsole::MAX_HISTORY_ROWS + 1, None)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(other.history_rows()?, 1_000);
    other.set_history_rows(0, Some(1_000))?;
    assert_eq!(first.history_rows()?, 0);
    first.set_history_rows(original, Some(0))?;
    assert_eq!(other.history_rows()?, original);
    Ok(())
}

#[test]
fn rejects_unsafe_names_and_launch_options_before_registration() -> io::Result<()> {
    let runtime = isolated_runtime("invalid")?;
    for name in [
        "",
        "../other",
        "one.two",
        "x\\y",
        "two words",
        "é",
        &"a".repeat(65),
    ] {
        assert_eq!(
            Runtime::open(name).err().unwrap().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            runtime.get(name).err().unwrap().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            runtime
                .session(name)
                .get_or_start("shell", &[])
                .err()
                .unwrap()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
    assert_eq!(
        runtime.get(&"A".repeat(64)).err().unwrap().kind(),
        ErrorKind::NotFound
    );
    for launch in [
        runtime
            .session("budget")
            .history((64 << 20) + 1)
            .start("shell", &[]),
        runtime.session("relative").cwd(".").start("shell", &[]),
        runtime.session("empty").start("", &[]),
        runtime.session("bad-arg").start("shell", &["a\0b"]),
    ] {
        assert_eq!(launch.err().unwrap().kind(), ErrorKind::InvalidInput);
    }
    assert!(runtime.sessions()?.is_empty());
    assert!(runtime.is_empty()?);
    fs::remove_file(runtime.directory().join("registry.lock"))?;
    fs::remove_dir(runtime.directory())
}

#[test]
fn missing_credentials_and_corrupt_metadata_are_not_vacant_names() -> io::Result<()> {
    let runtime = isolated_runtime("corrupt")?;
    let broken = runtime.directory().join("session-broken.json");
    let missing = runtime.directory().join("session-missing.json");
    fs::write(&broken, b"{")?;
    assert!(!runtime.is_empty()?);
    let original = serde_json::to_vec(&json!({
        "name":"missing", "command":["old", "private"], "cwd":std::env::current_dir()?
    }))?;
    fs::write(&missing, &original)?;
    for name in ["Broken", "MISSING"] {
        assert!(runtime.session(name).get_or_start("new", &[]).is_err());
        let session = runtime.get(name)?;
        assert!(session.restart().is_err());
        assert!(!reconsole::is_session_exited(
            &session.open().err().unwrap()
        ));
        assert!(!reconsole::is_session_exited(
            &session.detach().unwrap_err()
        ));
        assert!(session.forget().is_err());
    }
    assert_eq!(fs::read(&broken)?, b"{");
    assert_eq!(fs::read(&missing)?, original);
    let entries = runtime.sessions()?;
    assert_eq!(
        entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["broken", "missing"]
    );
    assert!(
        entries
            .iter()
            .all(|e| e.status == Status::Unavailable && e.error.is_some())
    );
    assert_eq!(entries[1].command, ["old", "private"]);
    let selected = runtime.statuses(|name| name == "missing")?;
    assert_eq!(
        serde_json::to_value(&selected)?,
        json!({
            "missing":{"name":"missing","status":"unavailable"}
        })
    );
    fs::remove_file(broken)?;
    fs::remove_file(missing)?;
    fs::remove_file(runtime.directory().join("registry.lock"))?;
    fs::remove_dir(runtime.directory())
}
