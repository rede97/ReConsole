//! Linux manager process lifetime and user-local IPC.
pub(crate) mod account;
pub(crate) mod device;
pub(crate) mod ipc;

use crate::client;
pub(crate) use ipc::connect_bridge;
use serde_json::{Value, json};
use std::io::{self, ErrorKind};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) fn init() {
    // SSH without pam_systemd can omit XDG_RUNTIME_DIR even when the user
    // manager is available. Use the same namespace as local clients and PTYs.
    if std::env::var_os("XDG_RUNTIME_DIR").is_none_or(|p| p.is_empty()) {
        let path = format!("/run/user/{}", unsafe { libc::getuid() });
        if std::path::Path::new(&path).is_dir() {
            // SAFETY: called once at the beginning of main, before any threads.
            unsafe { std::env::set_var("XDG_RUNTIME_DIR", path) };
        }
    }
}

pub(crate) fn read_timeout(stream: &mut ipc::Stream, ms: u32) -> io::Result<()> {
    stream.set_read_timeout(ms)
}

// Only a verified device request can reach this point. Start a transient
// user service outside the SSH session cgroup, with no inherited SSH handles.
pub(crate) fn launch_on_demand(service: &str) -> io::Result<()> {
    let uid = account::uid()?;
    let runtime = format!("/run/user/{uid}");
    if std::env::var_os("XDG_RUNTIME_DIR").as_deref() != Some(runtime.as_ref()) {
        return Err(io::Error::other(
            "SSH cold starts require the systemd user runtime directory",
        ));
    }
    let unit = format!("reconsole-ssh-{service}.service");
    let output = Command::new("/usr/bin/systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--property=Type=exec",
            "--setenv=RECONSOLE_SYSTEMD=1",
            "--unit",
            &unit,
            "--",
        ])
        .arg(std::env::current_exe()?)
        .args(["--service", service, "service", "on-demand"])
        .output()?;
    if !output.status.success() {
        // A competing bridge may have started this exact unit. Only a live
        // manager at the verified socket can complete the handshake.
        let active = Command::new("/usr/bin/systemctl")
            .args(["--user", "is-active", "--quiet", &unit])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !active.success() {
            return Err(io::Error::other(format!(
                "cannot start the systemd user service: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    Ok(())
}

pub(crate) fn background(service: &str, allow_ssh: bool) -> io::Result<Value> {
    account::uid()?;
    let mut command = Command::new(std::env::current_exe()?);
    command.args(["--service", service, "service", "run"]);
    if allow_ssh {
        command.arg("--allow-ssh");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe operations run between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            for fd in close_fds::iter_open_fds(3) {
                if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait()?.is_some() {
            return Err(io::Error::other(
                "service failed to start; use service run to see the error",
            ));
        }
        match client::call(service, None, None, None, None, json!({"op":"status"})) {
            Ok(info) if info["pid"] == child.id() => return Ok(info),
            Err(e) if e.kind() == ErrorKind::NotFound && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(30));
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(result.err().unwrap_or_else(|| {
                    io::Error::new(ErrorKind::AlreadyExists, "service already running")
                }));
            }
        }
    }
}

pub(crate) fn stop(service: &str, info: &Value) -> io::Result<()> {
    client::call(service, None, None, None, None, json!({"op":"stop"}))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match account::lease(service) {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::WouldBlock => (),
            Err(e) => return Err(e),
        }
        if let Ok(new) = client::call(service, None, None, None, None, json!({"op":"status"}))
            && new["pid"] != info["pid"]
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
