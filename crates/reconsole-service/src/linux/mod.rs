//! Linux manager process lifetime and user-local IPC.
pub(crate) mod account;
pub(crate) mod ipc;

use crate::client;
pub(crate) use ipc::connect_bridge;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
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

// Don't treat a refused launch or an unexpected socket as a portable host.
fn user_manager(runtime: &str, uid: u32) -> io::Result<bool> {
    if std::env::var_os("XDG_RUNTIME_DIR").as_deref() != Some(runtime.as_ref()) {
        return Ok(false);
    }
    match fs::symlink_metadata(format!("{runtime}/systemd/private")) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == uid => Ok(true),
        Ok(_) => Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "unexpected systemd user manager endpoint",
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn launch_on_demand(service: &str) -> io::Result<()> {
    let uid = account::uid()?;
    let exe = fs::metadata("/proc/self/exe")?;
    if !exe.is_file() || (exe.uid() != uid && exe.uid() != 0) || exe.mode() & 0o6022 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "expected a user- or root-owned executable without shared write or set-ID bits",
        ));
    }
    let runtime = format!("/run/user/{uid}");
    if !user_manager(&runtime, uid)? {
        return portable(service);
    }

    // The service runs outside the SSH session cgroup. Use the bridge's live
    // image, not PATH or a replaceable filename. Type=exec waits for execve.
    let systemd = |program: &str| {
        let mut command = Command::new(program);
        command.env_clear().env("XDG_RUNTIME_DIR", &runtime);
        command
    };
    let unit = format!("reconsole-ssh-{service}.service");
    let output = systemd("/usr/bin/systemd-run")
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
        .arg(format!("/proc/{}/exe", std::process::id()))
        .args(["--service", service, "service", "on-demand"])
        .output()?;
    if !output.status.success() {
        // A competing bridge may have started this exact unit. Only a live
        // manager at the verified socket can complete the handshake.
        let active = systemd("/usr/bin/systemctl")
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

fn detached(service: &str, action: &str) -> Command {
    let mut command = Command::new("/proc/self/exe");
    command
        .args(["--service", service, "service", action])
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
    command
}

fn portable(service: &str) -> io::Result<()> {
    let home = account::home()?;
    let mut command = detached(service, "on-demand");
    command
        .current_dir(&home)
        .env("HOME", &home)
        .env_remove("RECONSOLE_SYSTEMD")
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("SSH_AGENT_PID")
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_TTY");
    // Detach after setsid. The bridge reaps the intermediate child even when
    // another manager wins the lease and the SSH channel is long-lived.
    // SAFETY: the bridge is single-threaded here; no Rust cleanup after fork.
    unsafe {
        command.pre_exec(|| match libc::fork() {
            -1 => Err(io::Error::last_os_error()),
            0 => Ok(()),
            _ => libc::_exit(0),
        });
    }
    if !command.status()?.success() {
        return Err(io::Error::other("failed to detach the manager"));
    }
    Ok(())
}

pub(crate) fn background(service: &str) -> io::Result<Value> {
    account::uid()?;
    let mut child = detached(service, "run").spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait()?.is_some() {
            return Err(io::Error::other(
                "service failed to start; use service run to see the error",
            ));
        }
        match client::call(service, None, json!({"op":"status"})) {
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
    client::call(service, None, json!({"op":"stop"}))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match account::lease(service) {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::WouldBlock => (),
            Err(e) => return Err(e),
        }
        if let Ok(new) = client::call(service, None, json!({"op":"status"}))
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
