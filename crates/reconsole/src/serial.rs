//! Persistent COM sessions in the adjacent Windows OpenConsole host.
#[cfg(windows)]
use crate::{Runtime, Session};
pub use reconsole_tty::serial::{Enter, Flow, Input, Mode, Newline, Parity, Settings};
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind};
#[cfg(windows)]
use windows_sys::Win32::Devices::Communication::GetCommPorts;
#[cfg(windows)]
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};

// Not a legal Windows executable name. Never pass this marker to CreateProcess.
pub(crate) const MARKER: &str = "reconsole:serial:v1";
pub(crate) const PROFILE: &str = "reconsole:serial-profile:v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Template {
    baud: u32,
    mode: Mode,
    flow: Flow,
    bits: u8,
    parity: Parity,
    stops: u8,
}

impl Template {
    fn settings(&self) -> io::Result<Settings> {
        let settings = Settings {
            baud: self.baud,
            mode: self.mode,
            flow: self.flow,
            bits: self.bits,
            parity: self.parity,
            stops: self.stops,
            ..Settings::default()
        };
        settings.validate()?;
        Ok(settings)
    }
}

/// Encode a serial profile for [`crate::Profile::command`]. The supplied port
/// is ignored and never saved: the user chooses a device at launch.
pub fn profile_command(settings: &Settings) -> io::Result<Vec<String>> {
    let template = Template {
        baud: settings.baud,
        mode: settings.mode,
        flow: settings.flow,
        bits: settings.bits,
        parity: settings.parity,
        stops: settings.stops,
    };
    template.settings()?;
    Ok(vec![PROFILE.into(), serde_json::to_string(&template)?])
}

pub(crate) fn template(args: &[String]) -> io::Result<Settings> {
    let [_, options] = args else {
        return Err(ErrorKind::InvalidInput.into());
    };
    serde_json::from_str::<Template>(options)
        .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?
        .settings()
}

// Older catalogs stored a full custom mode even for VT. Normalize the inner
// JSON too: profile and history commands expose that string to API clients.
pub(crate) fn normalized_template(command: &[String]) -> Option<String> {
    let [program, options] = command else {
        return None;
    };
    // Only the custom mode uses a nested object. Presets are already canonical.
    if program != PROFILE || !options.split_once('{')?.1.contains('{') {
        return None;
    }
    let template = serde_json::from_str::<Template>(options).ok()?;
    if !template.mode.vt {
        return None;
    }
    let canonical = serde_json::to_string(&template).ok()?;
    (canonical != *options).then_some(canonical)
}

#[cfg(windows)]
pub(crate) fn normalize_registration(command: &mut [String]) -> Option<Settings> {
    let settings = recipe(command).ok()??;
    if settings.mode.vt && command[1].split_once('{')?.1.contains('{') {
        command[1] = serde_json::to_string(&settings).ok()?;
    }
    Some(settings)
}

/// Enumerate COM names in numeric order without opening any devices.
#[cfg(windows)]
pub fn ports() -> io::Result<Vec<String>> {
    let mut numbers = vec![0; 32];
    let mut found = 0;
    loop {
        // SAFETY: GetCommPorts receives the actual number of writable ULONGs.
        match unsafe { GetCommPorts(numbers.as_mut_ptr(), numbers.len() as u32, &mut found) } {
            ERROR_SUCCESS => break,
            ERROR_MORE_DATA => numbers.resize((found as usize).max(numbers.len() * 2), 0),
            ERROR_FILE_NOT_FOUND => return Ok(Vec::new()),
            code => return Err(io::Error::from_raw_os_error(code as i32)),
        }
    }
    numbers.truncate(found as usize);
    numbers.sort_unstable();
    numbers.dedup();
    Ok(numbers
        .into_iter()
        .filter(|&n| (1..=u32::from(u16::MAX)).contains(&n))
        .map(|n| format!("COM{n}"))
        .collect())
}

#[cfg(windows)]
fn encode(settings: &Settings) -> io::Result<String> {
    settings.validate()?;
    if settings.port.starts_with("COM") {
        return Ok(serde_json::to_string(settings)?);
    }
    let mut canonical = settings.clone();
    canonical.port.make_ascii_uppercase();
    Ok(serde_json::to_string(&canonical)?)
}

/// Decode a native or legacy TerraTerm registration or a serial profile.
/// A profile has no device and decodes with the default placeholder `COM1`.
/// Never execute the saved program path to reopen a port.
pub fn from_command(args: &[String]) -> Option<Settings> {
    if args.first().is_some_and(|v| v == PROFILE) {
        return template(args).ok();
    }
    recipe(args).ok().flatten()
}

pub(crate) fn is_registration(program: &str) -> bool {
    program == MARKER
        || program
            .rsplit(['/', '\\'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("terraterm-serial.exe"))
}

// Malformed serial recipes must not fall through to ordinary executable replay.
pub(crate) fn recipe(args: &[String]) -> io::Result<Option<Settings>> {
    let Some(program) = args.first() else {
        return Ok(None);
    };
    if !is_registration(program) {
        return Ok(None);
    }
    let [_, json] = args else {
        return Err(ErrorKind::InvalidData.into());
    };
    let mut settings: Settings = serde_json::from_str(json)?;
    settings.validate()?;
    settings.port.make_ascii_uppercase();
    Ok(Some(settings))
}

#[cfg(windows)]
impl Runtime {
    /// Start a generated serial session. An absent port retries in the host;
    /// dropping this SDK handle does not close the port or end the session.
    pub fn launch_serial(
        &self,
        settings: &Settings,
        history: impl Into<Option<usize>>,
    ) -> io::Result<Session> {
        self.launch()
            .history(history)
            .cwd(self.directory())
            .start(MARKER, &[&encode(settings)?])
    }
}

#[cfg(windows)]
impl Session {
    /// Query the host's current serial settings without acquiring the seat.
    pub fn serial_settings(&self) -> io::Result<Settings> {
        self.backend()
            .serial_settings(self.name())
            .map_err(|e| self.connection_error(e))
    }

    /// Apply settings to this COM port, even while detached or unplugged.
    /// Changing only the mode never reconfigures the device. The initial
    /// settings saved for replay are not modified.
    pub fn configure_serial(&self, settings: &Settings) -> io::Result<()> {
        settings.validate()?;
        self.backend()
            .configure_serial(self.name(), settings)
            .map_err(|e| self.connection_error(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vt_templates_and_legacy_registrations_have_one_canonical_mode() {
        let custom = r#"{"input":"Line","enter":"Lf","newline":"Strip","vt":true}"#;
        let term = Settings::default();
        let template = profile_command(&term).unwrap();
        let mut legacy = template.clone();
        legacy[1] = legacy[1].replace("\"Terminal\"", custom);
        assert_eq!(from_command(&legacy), Some(term.clone()));
        assert_eq!(normalized_template(&legacy).unwrap(), template[1]);
        let json = serde_json::to_string(&term).unwrap();
        let record = vec![MARKER.into(), json.replace("\"Terminal\"", custom)];
        assert_eq!(from_command(&record), Some(term));
    }

    #[test]
    fn serial_recipes_do_not_trust_an_executable_or_allow_device_paths() {
        let mut s = Settings {
            port: "com53".into(),
            mode: Mode::AT,
            flow: Flow::Software,
            ..Settings::default()
        };
        let mut args = vec![
            r"C:\Gone\TerraTerm-Serial.EXE".into(),
            serde_json::to_string(&s).unwrap(),
        ];
        s.port = "COM53".into();
        assert_eq!(from_command(&args).unwrap(), s);
        args[0] = "other.exe".into();
        assert_eq!(from_command(&args), None);
        args[0] = MARKER.into();
        assert_eq!(from_command(&args).unwrap(), s);
        for bad in [
            "COM0",
            "COM01",
            "COM+3",
            "COM2:",
            r"\\.\PhysicalDrive0",
            "中1",
        ] {
            s.port = bad.into();
            args[1] = serde_json::to_string(&s).unwrap();
            assert!(recipe(&args).is_err());
        }
        args[0] = "terraterm-serial.exe".into();
        args.push("extra".into());
        assert!(recipe(&args).is_err());
    }
}
