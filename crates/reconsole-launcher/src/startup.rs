//! Desktop registration is per user. Windows owns the Task Manager toggle;
//! never edit Explorer's private StartupApproved values or rewrite Run at logon.
use reconsole_platform_windows::ipc;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE};
use winreg::types::ToRegValue;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
// Retain installation ownership even when the user opts out of sign-in startup.
const OWNERS: &str = r"Software\ReConsole\Startup";

pub struct Startup {
    name: String,
    command: String,
    config: PathBuf,
}

#[derive(PartialEq, Eq)]
enum Entry {
    Missing,
    Current,
    Legacy,
}

pub struct Registration {
    pub enabled: bool,
    pub allow_ssh: bool,
}

fn command_line(launcher: &Path, service: &str) -> io::Result<String> {
    let path = launcher
        .to_str()
        .filter(|p| !p.starts_with(r"\\") && !p.contains(['%', '"']))
        .ok_or_else(|| io::Error::other("install from a local Unicode path without %"))?;
    let command = format!(r#""{path}" --service {service} logon"#);
    if command.encode_utf16().count() > 260 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "Windows startup command exceeds 260 characters; use a shorter install path",
        ));
    }
    Ok(command)
}

impl Startup {
    pub fn open(service: &str) -> io::Result<Self> {
        if !reconsole_protocol::valid_name(service) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let (_, profile) = ipc::service_user()?;
        let dir = profile.join(".reconsole");
        let name = if service == "default" {
            "ReConsole".to_owned()
        } else {
            format!("ReConsole-{service}")
        };
        Ok(Self {
            name,
            command: command_line(&std::env::current_exe()?, service)?,
            config: dir.join(format!("service-{service}.json")),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn config_path(&self) -> &Path {
        &self.config
    }

    fn read_config(&self) -> io::Result<bool> {
        let value: serde_json::Value = serde_json::from_reader(File::open(&self.config)?)?;
        value["allow_ssh"].as_bool().ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("expected boolean allow_ssh in {}", self.config.display()),
            )
        })
    }

    fn save_config(&self, allow_ssh: bool) -> io::Result<()> {
        fs::create_dir_all(self.config.parent().unwrap())?;
        let mut config = match File::open(&self.config) {
            Ok(file) => {
                serde_json::from_reader::<_, serde_json::Map<String, serde_json::Value>>(file)?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => serde_json::Map::new(),
            Err(e) => return Err(e),
        };
        config.insert("allow_ssh".into(), allow_ssh.into());
        let temp = self
            .config
            .with_extension(format!("{}.tmp", std::process::id()));
        let mut file = File::create_new(&temp)?;
        let result = (|| {
            serde_json::to_writer_pretty(&mut file, &config)?;
            writeln!(file)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &self.config)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    // Compare the complete REG_SZ, including executable and arguments. Never
    // execute a command read from the registry or adopt another installation.
    fn entry(&self, key: &str) -> io::Result<Entry> {
        let value = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(key, KEY_QUERY_VALUE)
            .and_then(|k| k.get_raw_value(&self.name));
        match value {
            Ok(value) if value == self.command.to_reg_value() => Ok(Entry::Current),
            // Recognize only the exact prior command for this instance and
            // install path. Never run the old verb or adopt a modified value.
            Ok(value)
                if self.command.strip_suffix(" logon").is_some_and(|prefix| {
                    value == format!("{prefix} supervise").to_reg_value()
                }) =>
            {
                Ok(Entry::Legacy)
            }
            Ok(_) => Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "startup entry belongs to another installation or was modified",
            )),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Entry::Missing),
            Err(e) => Err(e),
        }
    }

    fn set(&self, key: &str, present: bool) -> io::Result<()> {
        if matches!(
            (self.entry(key)?, present),
            (Entry::Current, true) | (Entry::Missing, false)
        ) {
            return Ok(());
        }
        let user = RegKey::predef(HKEY_CURRENT_USER);
        if present {
            user.create_subkey_with_flags(key, KEY_SET_VALUE)?
                .0
                .set_value(&self.name, &self.command)
        } else {
            user.open_subkey_with_flags(key, KEY_SET_VALUE)?
                .delete_value(&self.name)
        }
    }

    pub fn registration(&self) -> io::Result<Option<Registration>> {
        if self.entry(OWNERS)? == Entry::Missing {
            return Ok(None);
        }
        Ok(Some(Registration {
            enabled: self.entry(RUN)? == Entry::Current,
            allow_ssh: self.read_config()?,
        }))
    }

    pub fn install(&self, allow_ssh: bool, enabled: bool) -> io::Result<()> {
        let owner = self.entry(OWNERS)?;
        let run = self.entry(RUN)?;
        // An old installation with no Run value had explicitly opted out.
        let enabled = enabled && !(owner == Entry::Legacy && run == Entry::Missing);
        self.save_config(allow_ssh)?;
        self.set(OWNERS, true)?;
        if let Err(err) = self.set(RUN, enabled) {
            if owner == Entry::Missing {
                self.set(OWNERS, false)?;
            }
            return Err(err);
        }
        Ok(())
    }

    pub fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        if self.entry(OWNERS)? == Entry::Missing {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "service is not installed",
            ));
        }
        if enabled {
            self.read_config()?;
        }
        self.entry(RUN)?;
        self.set(OWNERS, true)?;
        self.set(RUN, enabled)
    }

    pub fn uninstall(&self) -> io::Result<()> {
        if self.entry(OWNERS)? != Entry::Missing {
            self.set(RUN, false)?;
            self.set(OWNERS, false)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_command_quotes_paths_and_honors_windows_utf16_limit() {
        assert_eq!(
            command_line(Path::new(r"C:\With space\luncher.exe"), "dev").unwrap(),
            r#""C:\With space\luncher.exe" --service dev logon"#
        );
        assert!(command_line(Path::new(r"\\host\share\luncher.exe"), "dev").is_err());
        let path = |n| PathBuf::from(format!(r"C:\{}\luncher.exe", "a".repeat(n)));
        let extra = 260
            - command_line(&path(0), "dev")
                .unwrap()
                .encode_utf16()
                .count();
        assert!(command_line(&path(extra), "dev").is_ok());
        assert!(command_line(&path(extra + 1), "dev").is_err());
    }
}
