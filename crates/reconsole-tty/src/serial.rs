//! Serial link parameters and the independent terminal line discipline.
use serde::{Deserialize, Serialize};
use std::io;

/// How the host handles keyboard input when VT processing is off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Input {
    /// Forward keystrokes immediately.
    Direct,
    /// Also display the original input locally.
    Echo,
    /// Edit and echo locally; transmit a complete line on Enter.
    Line,
}

/// Bytes sent for Enter or a pasted line ending in text mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Enter {
    /// Carriage return (`\r`).
    Cr,
    /// Line feed (`\n`).
    Lf,
    /// Carriage return followed by line feed (`\r\n`).
    CrLf,
}

/// How to display line endings received from the device in text mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Newline {
    /// Preserve the device's line endings.
    Keep,
    /// Insert CR before a lone LF, leaving CRLF intact.
    CrInLf,
    /// Add LF after every CR, including the CR of a CRLF pair.
    LfInCr,
    /// Normalize CR, LF and CRLF to one CRLF.
    CrLf,
    /// Normalize CR, LF and CRLF to one LF.
    Lf,
    /// Normalize CR, LF and CRLF to one CR.
    Cr,
    /// Remove all CR and LF.
    Strip,
}

/// VT owns both directions. With VT off, input, Enter and output newline
/// are independently configurable. Neither changes the UART configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "WireMode", into = "WireMode")]
pub struct Mode {
    /// Local editing and echo policy for text input.
    pub input: Input,
    /// Device terminator for Enter and each pasted line ending.
    pub enter: Enter,
    /// Conversion applied to device output before display.
    pub newline: Newline,
    /// With VT enabled, other fields are ignored and the mode is saved as TERM.
    pub vt: bool,
}

impl Mode {
    /// Interactive VT terminal, suitable for shells and bootloaders.
    pub const TERM: Self = Self {
        input: Input::Direct,
        enter: Enter::Cr,
        newline: Newline::Keep,
        vt: true,
    };
    /// Forward input directly and display lone LF as CRLF for line-oriented logs.
    pub const LOG: Self = Self {
        input: Input::Direct,
        enter: Enter::Cr,
        newline: Newline::CrInLf,
        vt: false,
    };
    /// Edit and echo commands locally, then send each line terminated by CRLF.
    pub const AT: Self = Self {
        input: Input::Line,
        enter: Enter::CrLf,
        ..Self::LOG
    };
}

impl Default for Mode {
    fn default() -> Self {
        Self::TERM
    }
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self { vt: true, .. } => f.write_str("Term"),
            Self::LOG => f.write_str("Log"),
            Self::AT => f.write_str("AT"),
            _ => write!(
                f,
                "{:?}/{:?}/{:?}/text",
                self.input, self.enter, self.newline
            ),
        }
    }
}

// Preserve the exact registered strings for classic recipes. A custom mode
// uses all four fields, never an implicit default from a particular client.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum WireMode {
    Terminal,
    Log,
    At,
    #[serde(untagged)]
    Custom {
        input: Input,
        enter: Enter,
        newline: Newline,
        vt: bool,
    },
}

impl From<Mode> for WireMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode { vt: true, .. } => Self::Terminal,
            Mode::LOG => Self::Log,
            Mode::AT => Self::At,
            Mode {
                input,
                enter,
                newline,
                vt,
            } => Self::Custom {
                input,
                enter,
                newline,
                vt,
            },
        }
    }
}

impl From<WireMode> for Mode {
    fn from(mode: WireMode) -> Self {
        match mode {
            WireMode::Terminal | WireMode::Custom { vt: true, .. } => Self::TERM,
            WireMode::Log => Self::LOG,
            WireMode::At => Self::AT,
            WireMode::Custom {
                input,
                enter,
                newline,
                vt,
            } => Self {
                input,
                enter,
                newline,
                vt,
            },
        }
    }
}

/// Flow control applied by the serial driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Flow {
    /// Transmit without hardware or software flow control.
    None,
    /// Driver-managed RTS/CTS.
    Hardware,
    /// Bidirectional XON/XOFF.
    Software,
}

/// Parity bit used in each serial frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Parity {
    /// No parity bit.
    None,
    /// Make the total number of set bits odd.
    Odd,
    /// Make the total number of set bits even.
    Even,
}

/// Serial device, framing and terminal behavior for a single session.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Windows COM port name, for example `COM4`.
    pub port: String,
    /// Positive baud rate supported by the device.
    pub baud: u32,
    /// VT or text-mode input and display rules.
    pub mode: Mode,
    /// Driver-level flow control.
    pub flow: Flow,
    /// Number of data bits per frame, from 5 through 8.
    pub bits: u8,
    /// Parity selection for the link.
    pub parity: Parity,
    /// One or two stop bits. Two stop bits require at least six data bits.
    pub stops: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: "COM1".into(),
            baud: 115200,
            mode: Mode::TERM,
            flow: Flow::None,
            bits: 8,
            parity: Parity::None,
            stops: 1,
        }
    }
}

impl Settings {
    /// Check the COM name and framing without opening or probing the device.
    pub fn validate(&self) -> io::Result<()> {
        let invalid = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
        let valid = self.port.split_at_checked(3).is_some_and(|(prefix, n)| {
            prefix.eq_ignore_ascii_case("COM")
                && matches!(n.as_bytes().first(), Some(b'1'..=b'9'))
                && n.parse::<u16>().is_ok()
        });
        if !valid {
            return Err(invalid("Expected a COM port such as COM1"));
        }
        if self.baud == 0 {
            return Err(invalid("Baud rate must be positive"));
        }
        if !(5..=8).contains(&self.bits) {
            return Err(invalid("Expected 5–8 data bits"));
        }
        if !matches!(self.stops, 1 | 2) {
            return Err(invalid("Expected 1 or 2 stop bits"));
        }
        if self.bits == 5 && self.stops == 2 {
            return Err(invalid(
                "Windows does not support 5 data bits with 2 stop bits",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn serial_presets_keep_legacy_identity_and_custom_modes_require_all_choices() {
        for (name, mode) in [
            ("Terminal", Mode::TERM),
            ("Log", Mode::LOG),
            ("At", Mode::AT),
        ] {
            assert_eq!(serde_json::from_value::<Mode>(json!(name)).unwrap(), mode);
            assert_eq!(serde_json::to_value(mode).unwrap(), name);
        }
        let explicit = json!({"input":"Line","enter":"CrLf","newline":"CrInLf","vt":false});
        let mode: Mode = serde_json::from_value(explicit).unwrap();
        assert_eq!(serde_json::to_value(mode).unwrap(), "At");
        let legacy = json!({"input":"Echo","enter":"Lf","newline":"Cr","vt":true});
        let vt = serde_json::from_value::<Mode>(legacy).unwrap();
        assert_eq!(vt, Mode::TERM);
        let legacy = Mode {
            vt: true,
            ..Mode::AT
        };
        assert_eq!(serde_json::to_value(legacy).unwrap(), "Terminal");
        assert_eq!(legacy.to_string(), Mode::TERM.to_string());
        let custom = json!({"input":"Echo","enter":"Lf","newline":"Cr","vt":false});
        let mode: Mode = serde_json::from_value(custom.clone()).unwrap();
        assert_eq!(mode.input, Input::Echo);
        assert_eq!(mode.enter, Enter::Lf);
        assert_eq!(mode.newline, Newline::Cr);
        assert!(!mode.vt);
        assert_eq!(serde_json::to_value(mode).unwrap(), custom);
        for bad in [
            json!("custom"),
            json!({"input":"Echo","enter":"Lf","newline":"Cr"}),
            json!({"input":"Line","enter":"Cr","newline":"Lf","vt":true,"baud":1}),
        ] {
            assert!(serde_json::from_value::<Mode>(bad).is_err());
        }
    }
}
