//! Account settings shared across Windows logons, never host capabilities.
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

fn executable() -> io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("reconsole.exe"))
}

/// Enabling one installation must not silently authorize another on PATH.
pub fn on_demand(service: &str) -> io::Result<bool> {
    let path = directory(service)?.join("ssh-launch.json");
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let installed: PathBuf = serde_json::from_reader(file)?;
    Ok(installed == executable()?)
}

/// Change cold-start policy for the adjacent executable, not a running manager.
pub fn set_on_demand(service: &str, enable: bool) -> io::Result<()> {
    let dir = directory(service)?;
    let path = dir.join("ssh-launch.json");
    if on_demand(service)? == enable {
        return Ok(());
    }
    if !enable {
        return fs::remove_file(path);
    }
    let exe = executable()?;
    if !exe.is_file() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "missing adjacent reconsole.exe",
        ));
    }
    fs::create_dir_all(&dir)?;
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let file = File::create_new(&temp)?;
    let save = (|| {
        serde_json::to_writer(&file, &exe)?;
        file.sync_all()?;
        drop(file);
        // Do not replace another installation's opt-in.
        fs::hard_link(&temp, &path)
    })();
    fs::remove_file(temp)?;
    save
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
