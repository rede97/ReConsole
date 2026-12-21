//! One real ConDrv client in the background, with separate short-lived CLI processes.
use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Child, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

const CLI: &str = env!("CARGO_BIN_EXE_reconsole");
const LIMIT: Duration = Duration::from_secs(8);

struct Event(OwnedHandle);
impl Event {
    fn new(name: &str, suffix: &str) -> Self {
        let wide: Vec<_> = format!("Local\\reconsole-test-{name}-{suffix}\0")
            .encode_utf16()
            .collect();
        let h = unsafe { CreateEventW(null(), 0, 0, wide.as_ptr()) };
        assert!(!h.is_null());
        Self(unsafe { OwnedHandle::from_raw_handle(h) })
    }
    fn wait(&self) {
        assert_eq!(
            unsafe { WaitForSingleObject(self.0.as_raw_handle(), LIMIT.as_millis() as u32) },
            WAIT_OBJECT_0
        );
    }
    fn signal(&self) {
        assert_ne!(unsafe { SetEvent(self.0.as_raw_handle()) }, 0);
    }
}

// Launched by start, never directly by a normal test run. No VT reader exists
// when this client issues its queries, and the parent never provides a reply.
#[test]
#[ignore = "child of reconnect_same_process"]
fn console_client() {
    let name = std::env::var("RECONSOLE_TEST_NAME").unwrap();
    let ready = Event::new(&name, "ready");
    let advance = Event::new(&name, "advance");
    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    assert_ne!(
        unsafe { SetConsoleMode(input, ENABLE_VIRTUAL_TERMINAL_INPUT) },
        0
    );
    let write = |s: &str| {
        let wide: Vec<u16> = s.encode_utf16().collect();
        let mut n = 0;
        assert_ne!(
            unsafe { WriteConsoleW(output, wide.as_ptr(), wide.len() as u32, &mut n, null()) },
            0
        );
        assert_eq!(n as usize, wide.len());
    };
    let read = || {
        let mut buf = [0u16; 256];
        let mut n = 0;
        assert_ne!(
            unsafe {
                ReadConsoleW(
                    input,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut n,
                    null_mut(),
                )
            },
            0
        );
        String::from_utf16(&buf[..n as usize]).unwrap()
    };
    write("\x1b[2J\x1b[3;6H\x1b[6n\x1b[18t\x1b[c\x1b]10;?\x07\x1b]11;?\x07");
    let mut replies = String::new();
    while !replies.contains("11;rgb:") {
        replies += &read();
    }
    for answer in ["\x1b[3;6R", "\x1b[8;25;80t", "\x1b[?61;", "10;rgb:"] {
        assert!(replies.contains(answer), "{replies:?}");
    }
    write(
        "\x1b[2J\x1b[HMAIN_STATE\x1b[?1049h\x1b[H\x1b[38;2;7;8;9m离线Ω\x1b[0m\x1b[?2004h\x1b[?25l",
    );
    ready.signal();
    assert_eq!(read(), "a");
    write("\x1b[2;1HLIVE_ONE");
    advance.wait();
    write("\x1b[2;1H\x1b[2KDETACHED_EDIT\x1b[4;7H\x1b[6n");
    assert_eq!(read(), "\x1b[4;7R");
    // Reattach between the start and end of an escape sequence. The client
    // must never see the bare suffix as printable text.
    write("\x1b[38;2;123;");
    ready.signal();
    assert_eq!(read(), "b");
    write("45;67mSPLIT_COMPLETE\x1b[0m");
    assert_eq!(read(), "c");
    write("\x1b[?1049l\x1b[?25hBACK_ON_MAIN");
    assert_eq!(read(), "q");
    write("FINISHED_OK");
}

struct Session(String);
impl Session {
    fn command(&self, method: &str) -> Command {
        let mut cmd = Command::new(CLI);
        cmd.args([method, &self.0]);
        cmd
    }
    fn info(&self) -> serde_json::Value {
        let out = self.command("info").output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.command("kill").output();
    }
}

struct View {
    child: Child,
    rx: Receiver<Vec<u8>>,
    screen: Vec<u8>,
}
impl View {
    fn attach(session: &Session) -> Self {
        let mut child = session
            .command("attach")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0; 8192];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            rx,
            screen: Vec::new(),
        }
    }
    fn expect(&mut self, marker: &str) {
        let end = Instant::now() + LIMIT;
        while !self
            .screen
            .windows(marker.len())
            .any(|w| w == marker.as_bytes())
        {
            let data = self
                .rx
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| {
                    panic!(
                        "{marker:?}: {e}, received {:?}",
                        String::from_utf8_lossy(&self.screen)
                    )
                });
            self.screen.extend(data);
        }
    }
    fn send(&mut self, key: u8) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&[key])
            .unwrap();
    }
    fn exited(&mut self) {
        let end = Instant::now() + LIMIT;
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "attach failed to exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(self.child.wait().unwrap().success());
    }
}
impl Drop for View {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn reconnect_same_process() {
    let session = Session(format!("probe-{}", std::process::id()));
    let ready = Event::new(&session.0, "ready");
    let advance = Event::new(&session.0, "advance");
    let start = session
        .command("start")
        .args(["--cols", "80", "--rows", "25", "--"])
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "console_client", "--nocapture"])
        .env("RECONSOLE_TEST_NAME", &session.0)
        .output()
        .unwrap();
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    ready.wait();
    let before = session.info();
    assert_eq!(before["attached"], false);
    assert!(
        !session
            .command("start")
            .args(["--", "cmd.exe", "/d", "/q"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut view = View::attach(&session);
    for text in [
        "MAIN_STATE",
        "\x1b[?1049h",
        "38;2;7;8;9m离线Ω",
        "\x1b[?2004h",
    ] {
        view.expect(text);
    }
    assert!(!session.command("attach").output().unwrap().status.success());
    view.send(b'a');
    view.expect("LIVE_ONE");
    assert!(session.command("detach").status().unwrap().success());
    view.exited();
    advance.signal();
    ready.wait();
    let mut next = View::attach(&session);
    next.expect("DETACHED_EDIT");
    assert!(!String::from_utf8_lossy(&next.screen).contains("LIVE_ONE"));
    assert_eq!(session.info()["pid"], before["pid"]);
    assert!(
        session
            .command("resize")
            .args(["103", "37"])
            .status()
            .unwrap()
            .success()
    );
    let info = session.info();
    assert_eq!(
        (info["cols"].as_u64(), info["rows"].as_u64()),
        (Some(103), Some(37))
    );
    next.send(b'b');
    next.expect("SPLIT_COMPLETE");
    let stream = String::from_utf8_lossy(&next.screen);
    assert!(
        stream.contains("38;2;123;45;67mSPLIT_COMPLETE"),
        "{stream:?}"
    );
    next.send(b'c');
    next.expect("BACK_ON_MAIN");
    next.send(b'q');
    next.expect("FINISHED_OK");
    next.exited();
}
