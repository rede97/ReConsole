//! Owner-only lifecycle commands. Device requests never reach this module.
use crate::{background, cli::Service, client, server};
use reconsole_platform_windows::account;
use serde_json::{Value, json};
use std::io::{self, ErrorKind};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

fn live(service: &str) -> io::Result<Option<Value>> {
    match client::call(service, None, None, None, None, json!({"op":"status"})) {
        Ok(info) => Ok(Some(info)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn stop(service: &str, info: &Value) -> io::Result<()> {
    // Wait on the old manager's kernel object, not disappearance of a pipe
    // name that another process could already have bound. Never kill by PID.
    let pid = info["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or(ErrorKind::InvalidData)?;
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    client::call(service, None, None, None, None, json!({"op":"stop"}))?;
    match unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(io::Error::new(ErrorKind::TimedOut, "service did not stop")),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(super) fn run(service: &str, action: &Service) -> io::Result<Value> {
    match action {
        Service::Status => {
            let mut info = live(service)?
                .unwrap_or_else(|| json!({"service":service,"pid":null,"allow_ssh":null}));
            info["running"] = json!(!info["pid"].is_null());
            Ok(info)
        }
        Service::Stop => {
            let info = live(service)?
                .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "service is not running"))?;
            stop(service, &info)?;
            Ok(Value::Bool(true))
        }
        Service::Run(options) => {
            let _lease = account::lease(service)?;
            server::serve(service, options.allow_ssh, false).map(|()| Value::Null)
        }
        Service::OnDemand => {
            let _lease = account::lease(service)?;
            // The owner may have disabled cold starts since the bridge checked.
            if !account::on_demand(service)? {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "SSH cold start is disabled",
                ));
            }
            server::serve(service, true, true).map(|()| Value::Null)
        }
        Service::Start(options) => {
            if live(service)?.is_some() {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    "service already running",
                ));
            }
            background(service, options.allow_ssh)
        }
    }
}
