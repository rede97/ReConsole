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

/// Committed main-screen scrollback. Only line IDs in `first..next` are valid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Boundary {
    /// History commit number; output without a history update may repeat it.
    pub sequence: u64,
    /// Continuity interval. Never concatenate rows from different generations.
    pub generation: u64,
    /// Oldest retained line ID (`oldest_line_id`), advanced by clears or eviction.
    pub first: u64,
    /// Exclusive end (`next_line_id`); the cursor just above the live main screen.
    pub next: u64,
}

/// Application-reported display state. It is not a trusted process status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ActivityKind {
    /// No active hint.
    Idle = 0,
    /// Determinate progress.
    Progress = 1,
    /// Progress in an error state.
    Error = 2,
    /// Indeterminate progress.
    Busy = 3,
    /// Paused progress.
    Paused = 4,
    /// Command reported success.
    Success = 5,
    /// Command reported failure.
    Failure = 6,
    /// Command ended without reporting an exit code.
    Finished = 7,
}

/// Application activity for display only. Never use it to authorize an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Activity {
    /// Reported state.
    pub kind: ActivityKind,
    /// Percentage (0–100) for progress, error and paused; zero otherwise.
    pub value: u8,
}

/// A contiguous page fetched separately from the interactive stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryPage {
    /// Boundary at download time. This must not replace the live stream's commit.
    pub boundary: Boundary,
    /// Oldest first. Empty for an invalidated generation or cursor.
    pub lines: Vec<HistoryLine>,
}

/// A main-screen line, not VT to replay.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct HistoryLine {
    /// Host-lifetime line identifier, starting at zero.
    pub line_id: u64,
    /// Text without control characters. Trailing spaces may be significant.
    pub text: String,
    /// Whether the text continues on the next line via a soft wrap.
    pub wrapped: bool,
    /// Ordered style changes; the style before the first change is the default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<StyleRun>,
}

/// A line-local style from `offset` up to the next run or the end of the text.
/// Colors are `-1` (default), `0..=255` (palette), or `0x01000000 | 0xRRGGBB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StyleRun {
    /// UTF-8 byte offset at a character boundary, not a cell index.
    pub offset: u32,
    /// Bits 0–7: bold, dim, italic, blink, reverse, hidden, strike, overline.
    /// The remaining value (`flags >> 8`) selects none, single, double, wavy,
    /// dotted or dashed underline (0–5).
    pub flags: u32,
    /// Text color.
    pub foreground: i32,
    /// Cell background color.
    pub background: i32,
    /// Underline color.
    pub underline: i32,
}

impl Serialize for StyleRun {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (
            self.offset,
            self.flags,
            self.foreground,
            self.background,
            self.underline,
        )
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StyleRun {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let (offset, flags, foreground, background, underline) =
            <(u32, u32, i32, i32, i32)>::deserialize(d)?;
        let color = |c| matches!(c, -1..=255 | 0x0100_0000..=0x01ff_ffff);
        if flags >> 8 > 5 || !color(foreground) || !color(background) || !color(underline) {
            return Err(serde::de::Error::custom("invalid history style"));
        }
        Ok(Self {
            offset,
            flags,
            foreground,
            background,
            underline,
        })
    }
}
