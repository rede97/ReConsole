use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Metadata returned by an authenticated native host.
#[derive(Debug, Serialize, Deserialize)]
pub struct HostInfo {
    /// Host process ID, not the PID of the shell or foreground application.
    pub pid: u32,
    /// Current terminal width in cells.
    pub cols: u16,
    /// Current terminal height in cells.
    pub rows: u16,
    /// Whether there is a current interactive client.
    pub attached: bool,
    /// Additional v1 fields, including history and telemetry when supported.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Read-only snapshot of the active page. Not a replay of the VT stream.
#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    /// Text of the current screen, as reported by the host.
    pub text: String,
    /// Additional snapshot fields supplied by this host.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
