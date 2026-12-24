use serde_json::Value;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

// The service only trusts its own executable as a local IPC peer. Invoke the
// adjacent CLI instead of giving this deployment tool another IPC identity.
pub struct Runtime<'a> {
    exe: PathBuf,
    name: &'a str,
}

impl<'a> Runtime<'a> {
    pub fn new(name: &'a str) -> io::Result<Self> {
        let exe = std::env::current_exe()?.with_file_name("reconsole.exe");
        Ok(Self { exe, name })
    }

    fn call(&self, action: &str, allow_ssh: bool) -> io::Result<Value> {
        let mut cmd = Command::new(&self.exe);
        cmd.args(["--service", self.name, "service", action])
            .current_dir(self.exe.parent().unwrap())
            .stdin(Stdio::null());
        if allow_ssh {
            cmd.arg("--allow-ssh");
        }
        let output = cmd.creation_flags(CREATE_NO_WINDOW).output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "service {action} failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    pub fn status(&self) -> io::Result<Value> {
        let info = self.call("status", false)?;
        if info["service"] != self.name || !info["running"].is_boolean() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incompatible reconsole.exe service status",
            ));
        }
        Ok(info)
    }

    pub fn stop(&self) -> io::Result<()> {
        if self.status()?["running"] == true {
            self.call("stop", false)?;
        }
        Ok(())
    }

    // `service start` waits for the detached manager's readiness, not its exit.
    pub fn start(&self, allow_ssh: bool) -> io::Result<()> {
        self.call("start", allow_ssh).map(drop)
    }
}
