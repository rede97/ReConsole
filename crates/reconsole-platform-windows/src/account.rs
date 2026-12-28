//! Account state shared across Windows logons, never host capabilities.
use crate::ipc;
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    path::PathBuf,
};

/// Resolve the account-level settings directory for a normalized instance name.
pub fn directory(service: &str) -> io::Result<PathBuf> {
    if !reconsole_tty::valid_name(service) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let (_, profile) = ipc::service_user()?;
    Ok(profile
        .join(".reconsole")
        .join("services")
        .join(format!("service-{}", service.to_ascii_lowercase())))
}

/// Held by the running manager so concurrent desktop and SSH starts cannot
/// establish separate host logons. Windows releases it on process exit.
pub fn lease(service: &str) -> io::Result<File> {
    let dir = directory(service)?;
    fs::create_dir_all(&dir)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("manager.lock"))?;
    file.try_lock()?;
    Ok(file)
}
