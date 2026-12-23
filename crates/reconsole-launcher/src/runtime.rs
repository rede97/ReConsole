use crate::startup::{Registration, Startup};
use serde_json::Value;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};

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

    fn command(&self, action: &str, allow_ssh: bool) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.args(["--service", self.name, "service", action])
            .current_dir(self.exe.parent().unwrap())
            .stdin(Stdio::null());
        if allow_ssh {
            cmd.arg("--allow-ssh");
        }
        cmd
    }

    fn call(&self, action: &str, allow_ssh: bool) -> io::Result<Value> {
        let output = self
            .command(action, allow_ssh)
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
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

    pub fn stop(&self, startup: &Startup) -> io::Result<()> {
        // A manager may be between crash recovery attempts. Give its launcher
        // time to exit normally without terminating any session hosts.
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if self.status()?["running"] == true {
                self.call("stop", false)?;
            }
            if !startup.running()? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "desktop supervisor did not stop",
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn start(&self, registration: &Registration) -> io::Result<()> {
        if self.status()?["running"] == true {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "service already running",
            ));
        }
        if !registration.enabled {
            self.call("start", registration.allow_ssh)?;
            return Ok(());
        }
        let mut supervisor = Command::new(std::env::current_exe()?)
            .args(["--service", self.name, "supervise"])
            .current_dir(self.exe.parent().unwrap())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS)
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let info = self.status()?;
            if info["running"] == true {
                if info["allow_ssh"] != registration.allow_ssh {
                    return Err(io::Error::other("unexpected service configuration"));
                }
                return Ok(());
            }
            if let Some(exit) = supervisor.try_wait()? {
                return Err(io::Error::other(format!(
                    "desktop supervisor exited: {exit}"
                )));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "desktop supervisor did not start the service",
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn supervise(&self, startup: Option<&Startup>) -> io::Result<()> {
        let mut retries = 0;
        loop {
            let mut command = if let Some(startup) = startup {
                // A queued trigger may arrive after uninstall or reconfiguration.
                let Some(registration) = startup.registration()?.filter(|r| r.enabled) else {
                    return Ok(());
                };
                self.command("run", registration.allow_ssh)
            } else {
                // Keep the original SSH logon alive across a manager crash.
                // The opt-in controls new launches, not recovery of a live host.
                if retries == 0 && !reconsole_platform_windows::account::on_demand(self.name)? {
                    return Ok(());
                }
                self.command("on-demand", false)
            };
            let started = Instant::now();
            let status = command
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(DETACHED_PROCESS)
                .status()?;
            if status.success() {
                return Ok(());
            }
            if started.elapsed() >= Duration::from_secs(60) {
                retries = 0;
            }
            if retries == 3 {
                return Err(io::Error::other("manager repeatedly failed"));
            }
            std::thread::sleep(Duration::from_secs(1 << retries));
            retries += 1;
        }
    }
}
