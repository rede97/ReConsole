//! Owner-only lifecycle commands. SSH bridge requests never reach this module.
use crate::{
    cli::Service,
    client,
    platform::{account, background, stop},
    server,
};
use serde_json::{Value, json};
use std::io::{self, ErrorKind};

fn live(service: &str) -> io::Result<Option<Value>> {
    match client::call(service, None, json!({"op":"status"})) {
        Ok(info) => Ok(Some(info)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn run(service: &str, action: &Service) -> io::Result<Value> {
    match action {
        Service::Status => {
            Ok(live(service)?
                .unwrap_or_else(|| json!({"service":service,"pid":null,"running":false})))
        }
        Service::Stop => {
            let info = live(service)?
                .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "service is not running"))?;
            stop(service, &info)?;
            Ok(Value::Bool(true))
        }
        Service::Run | Service::OnDemand => {
            let _lease = account::lease(service)?;
            server::serve(service, matches!(action, Service::OnDemand)).map(|()| Value::Null)
        }
        Service::Start => {
            if live(service)?.is_some() {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    "service already running",
                ));
            }
            background(service)
        }
    }
}
