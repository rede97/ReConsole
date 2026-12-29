use crate::catalog::{Catalog, MAX_BYTES};
use crate::{Runtime, Session, SessionInfo, serial};
use serde::{Deserialize, Serialize, Serializer};
use std::borrow::Cow;
use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::path::Path;

/// A user-defined launch template. The directory or COM device is selected
/// at launch, not stored here. Never include secrets in the argument vector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// Case-insensitive alias within the user's namespace.
    pub name: String,
    /// Program and exact arguments, or [`serial::profile_command`].
    pub command: Vec<String>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

impl Profile {
    fn normalized(&self) -> Cow<'_, Self> {
        match serial::normalized_template(&self.command) {
            None => Cow::Borrowed(self),
            Some(options) => Cow::Owned(Self {
                name: self.name.clone(),
                command: vec![serial::PROFILE.into(), options],
            }),
        }
    }

    /// Compare an alias using the same rules as the profile catalog.
    pub fn matches(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
            || self
                .name
                .chars()
                .flat_map(char::to_lowercase)
                .eq(name.chars().flat_map(char::to_lowercase))
    }

    /// Check the alias and template without accessing an executable or port.
    pub fn validate(&self) -> io::Result<()> {
        if self.name.is_empty()
            || self.name.trim() != self.name
            || self.name.contains(char::is_control)
            || self.name.chars().count() > 64
        {
            return Err(invalid(
                "expected a profile name of 1–64 characters without surrounding whitespace or controls",
            ));
        }
        let Some(program) = self.command.first() else {
            return Err(invalid("missing profile command"));
        };
        if program.trim().is_empty() || self.command.iter().any(|arg| arg.contains('\0')) {
            return Err(invalid("invalid profile command"));
        }
        if program == serial::PROFILE {
            serial::template(&self.command)?;
        } else if serial::is_registration(program) {
            return Err(invalid("serial profiles cannot include a fixed device"));
        }
        // Two complete snapshots must fit a 64 KiB optimistic update request.
        const MAX_PROFILE: usize = 30 * 1024;
        let raw = self.command.iter().map(|s| s.len() + 3).sum::<usize>();
        if raw > MAX_PROFILE || (raw > 4096 && serde_json::to_vec(self)?.len() > MAX_PROFILE) {
            return Err(invalid("profile exceeds 30 KiB"));
        }
        Ok(())
    }
}

fn read(catalog: &Catalog) -> io::Result<Vec<Profile>> {
    let mut entries: Vec<Profile> = catalog.read()?;
    let mut names = HashSet::with_capacity(entries.len());
    for entry in &mut entries {
        entry.validate()?;
        if let Some(options) = serial::normalized_template(&entry.command) {
            entry.command[1] = options;
        }
        let key: String = entry.name.chars().flat_map(char::to_lowercase).collect();
        if !names.insert(key) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "duplicate profile name",
            ));
        }
    }
    Ok(entries)
}

fn index(entries: &[Profile], alias: &str) -> io::Result<usize> {
    entries
        .iter()
        .position(|p| p.matches(alias))
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "profile not found"))
}

// Registrations store expanded commands, not a historical alias. Only name a
// unique current match. A serial template deliberately omits the chosen port.
fn matching_profile<'a>(profiles: &'a [Profile], command: &[String]) -> Option<&'a str> {
    let mut serial = serial::recipe(command).ok().flatten();
    if let Some(settings) = &mut serial {
        settings.port.clear();
    }
    let mut matches = profiles.iter().filter(|p| match &serial {
        None => p.command == command,
        Some(settings) => {
            p.command[0] == serial::PROFILE
                && serial::template(&p.command).is_ok_and(|mut template| {
                    template.port.clear();
                    template == *settings
                })
        }
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(&first.name)
}

impl Runtime {
    pub(super) fn label_profiles(&self, rows: &mut [SessionInfo]) {
        if !rows.iter().any(|row| row.host.is_some()) {
            return;
        }
        // Take one snapshot per query, never while contacting a host. A bad
        // catalog must not hide a live session or prevent its management.
        let Ok(profiles) = self.profiles() else {
            return;
        };
        if profiles.is_empty() {
            return;
        }
        for row in rows {
            if let Some(host) = &mut row.host
                && let Some(alias) = matching_profile(&profiles, &row.command)
            {
                host.extra.insert("profile".into(), alias.into());
            }
        }
    }

    /// All launch templates for this user and namespace, in creation order.
    pub fn profiles(&self) -> io::Result<Vec<Profile>> {
        read(&Catalog::lock(&self.registry.backend, "profiles")?)
    }

    /// Add a template, rejecting collisions even when only the case differs.
    pub fn create_profile(&self, profile: &Profile) -> io::Result<()> {
        self.edit_profile(None, Some(profile))
    }

    /// Replace or rename an unchanged template. Refresh after a conflict.
    pub fn update_profile(&self, old: &Profile, new: &Profile) -> io::Result<()> {
        self.edit_profile(Some(old), Some(new))
    }

    /// Remove only the exact template observed by the caller, never a session.
    pub fn remove_profile(&self, old: &Profile) -> io::Result<()> {
        self.edit_profile(Some(old), None)
    }

    fn edit_profile(&self, old: Option<&Profile>, new: Option<&Profile>) -> io::Result<()> {
        if let Some(profile) = new {
            profile.validate()?;
            #[cfg(unix)]
            if profile.command[0] == serial::PROFILE {
                return Err(ErrorKind::Unsupported.into());
            }
        }
        let normalized = new.map(Profile::normalized);
        let new = normalized.as_deref();
        let catalog = Catalog::lock(&self.registry.backend, "profiles")?;
        let entries = read(&catalog)?;
        let slot = if let Some(old) = old {
            let slot = index(&entries, &old.name)?;
            if entries[slot] != *old.normalized() {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    "profile changed; refresh and retry",
                ));
            }
            slot
        } else {
            entries.len()
        };
        if let Some(new) = new
            && entries
                .iter()
                .enumerate()
                .any(|(i, p)| i != slot && p.matches(&new.name))
        {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "profile name already exists",
            ));
        }
        if new.is_none() && entries.len() == 1 {
            return catalog.clear();
        }
        let (before, after) = entries.split_at(slot);
        let mut bytes = Vec::new();
        serde_json::Serializer::new(&mut bytes)
            .collect_seq(before.iter().chain(new).chain(after.iter().skip(1)))?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("profile catalog exceeds 8 MiB"));
        }
        catalog.replace(&bytes, || Ok(()))
    }

    /// Expand the current template into a new generated launch. Supply an
    /// absolute shell directory (None uses the current directory), or a COM
    /// name such as `Some(Path::new("COM5"))` for a serial template. Replay
    /// uses the expanded recipe, independent of later changes to this profile.
    pub fn launch_profile(
        &self,
        name: &str,
        directory: Option<&Path>,
        history: impl Into<Option<usize>>,
    ) -> io::Result<Session> {
        // Take a snapshot and release its lock before entering the registry.
        let mut entries = self.profiles()?;
        let slot = index(&entries, name)?;
        let command = entries.swap_remove(slot).command;
        drop(entries);
        if command[0] == serial::PROFILE {
            #[cfg(windows)]
            {
                let port = directory
                    .and_then(Path::to_str)
                    .ok_or_else(|| invalid("serial profile requires a COM port"))?;
                let mut settings = serial::template(&command)?;
                settings.port = port.into();
                return self.launch_serial(&settings, history);
            }
            #[cfg(unix)]
            return Err(ErrorKind::Unsupported.into());
        }
        let mut launch = self.launch().history(history);
        if let Some(directory) = directory {
            launch = launch.cwd(directory);
        }
        let args: Vec<_> = command[1..].iter().map(String::as_str).collect();
        launch.start(&command[0], &args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionBackend;
    use std::fs;

    #[test]
    fn profile_labels_require_a_unique_argument_match_and_ignore_the_serial_port() {
        let mut profile = Profile {
            name: "Shell".into(),
            command: vec!["shell".into(), "two words".into(), "".into()],
        };
        let command = profile.command.clone();
        let entries = std::slice::from_ref(&profile);
        assert_eq!(matching_profile(entries, &command), Some("Shell"));
        assert_eq!(matching_profile(entries, &command[..2]), None);
        let mut alias = profile.clone();
        alias.name = "Other".into();
        assert_eq!(matching_profile(&[alias, profile.clone()], &command), None);

        let settings = serial::Settings {
            port: "COM123".into(),
            ..Default::default()
        };
        profile.command = serial::profile_command(&settings).unwrap();
        let recipe = [
            serial::MARKER.into(),
            serde_json::to_string(&settings).unwrap(),
        ];
        assert_eq!(matching_profile(&[profile], &recipe), Some("Shell"));
    }

    #[test]
    fn profile_edits_are_shared_exclusive_and_optimistic() -> io::Result<()> {
        let id = crate::recent::unique_id()?;
        let first = Runtime::open(&id)?;
        let second = Runtime::open(&id.to_uppercase())?;
        let template = Profile {
            name: "Dév shell".into(),
            command: vec!["tool".into(), "".into(), "two words".into()],
        };
        let mut conflict = template.clone();
        conflict.name = "DÉV SHELL".into();
        let (left, right) = std::thread::scope(|scope| {
            let other = scope.spawn(|| second.create_profile(&conflict));
            (first.create_profile(&template), other.join().unwrap())
        });
        let old = match (left, right) {
            (Ok(()), Err(e)) if e.kind() == ErrorKind::AlreadyExists => template,
            (Err(e), Ok(())) if e.kind() == ErrorKind::AlreadyExists => conflict,
            outcomes => panic!("expected exactly one successful create: {outcomes:?}"),
        };
        assert_eq!(Runtime::open(&id)?.profiles()?, std::slice::from_ref(&old));
        let mut changed = old.clone();
        changed.command.push("new".into());
        first.update_profile(&old, &changed)?;
        assert!(second.remove_profile(&old).is_err());
        assert!(second.update_profile(&old, &old).is_err());
        let mut other = old.clone();
        other.name = "Second".into();
        second.create_profile(&other)?;
        assert_eq!(
            first.update_profile(&changed, &other).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(second.profiles()?, [changed.clone(), other.clone()]);
        let mut renamed = changed.clone();
        renamed.name = "Fresh".into();
        second.update_profile(&changed, &renamed)?;
        assert_eq!(first.profiles()?, [renamed.clone(), other.clone()]);
        second.remove_profile(&renamed)?;
        first.remove_profile(&other)?;
        assert!(Runtime::open(&id)?.profiles()?.is_empty());
        let account = first.registry.backend.recent_dir()?;
        fs::remove_file(account.join("profiles.lock"))?;
        let _ = fs::remove_dir(account);
        let _ = fs::remove_dir(first.registry.backend.directory());
        Ok(())
    }

    #[test]
    fn serial_profiles_cannot_pin_a_port_or_hide_extra_arguments() {
        let mut settings = serial::Settings {
            port: "COM175".into(),
            flow: serial::Flow::Software,
            mode: serial::Mode {
                input: serial::Input::Echo,
                newline: serial::Newline::Strip,
                ..serial::Mode::AT
            },
            ..serial::Settings::default()
        };
        let mut profile = Profile {
            name: "Modem".into(),
            command: serial::profile_command(&settings).unwrap(),
        };
        settings.port = "COM1".into();
        assert_eq!(profile.command, serial::profile_command(&settings).unwrap());
        assert_eq!(
            serial::from_command(&profile.command),
            Some(settings.clone())
        );
        profile.command.push("extra".into());
        assert!(profile.validate().is_err());
        profile.command.pop();
        profile.command[1] = serde_json::to_string(&settings).unwrap();
        assert!(profile.validate().is_err());
        profile.command[0] = serial::MARKER.into();
        assert!(profile.validate().is_err());
        profile.command[0] = r"C:\previous\terraterm-serial.exe".into();
        assert!(profile.validate().is_err());
    }
}
