//! Owner-only lifecycle commands. Device requests never reach this module.
use crate::{
    cli::Service,
    client,
    platform::{account, background, stop},
    server,
};
use serde_json::{Value, json};
use std::io::{self, ErrorKind};

fn live(service: &str) -> io::Result<Option<Value>> {
    match client::call(service, None, None, None, None, json!({"op":"status"})) {
        Ok(info) => Ok(Some(info)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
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
        #[cfg(target_os = "linux")]
        Service::SshEnable | Service::SshDisable | Service::SshStatus => {
            if !matches!(action, Service::SshStatus) {
                account::set_on_demand(service, matches!(action, Service::SshEnable))?;
            }
            Ok(json!({"service":service, "ssh_on_demand":account::on_demand(service)?}))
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
