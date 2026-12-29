use serde::{Deserialize, Serialize};
use std::io;

/// Maximum number of main-screen rows retained by a session.
pub const MAX_HISTORY_ROWS: u32 = 100_000;

/// Per-session limits. The first limit reached evicts the oldest rows.
/// Neither limit allocates storage ahead of output.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryLimits {
    /// Number of physical rows above the visible main grid.
    pub rows: u32,
    /// Budget for retained text, attributes and indexing.
    pub bytes: usize,
}

impl Default for HistoryLimits {
    fn default() -> Self {
        Self {
            rows: 10_000,
            bytes: 16 << 20,
        }
    }
}

impl HistoryLimits {
    /// Check limits at both the configuration and the process boundary.
    pub fn validate(&self) -> io::Result<()> {
        if self.rows > MAX_HISTORY_ROWS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected 0 to 100000 history rows",
            ));
        }
        if self.bytes > crate::MAX_HISTORY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a history budget from 0 to 64MiB",
            ));
        }
        Ok(())
    }

    /// Zero in either dimension disables host scrollback, not the live page.
    pub fn enabled(&self) -> bool {
        self.rows != 0 && self.bytes != 0
    }
}

/// Parse a scrollback budget in bytes or case-insensitive `B`, `KiB`, `MiB`.
/// The maximum is 64 MiB. A zero budget disables history.
pub fn parse_history(value: &str) -> io::Result<usize> {
    let invalid = |message: &'static str| io::Error::new(io::ErrorKind::InvalidInput, message);
    let (number, unit) = value.split_at(value.bytes().take_while(u8::is_ascii_digit).count());
    let multiplier = if unit.is_empty() || unit.eq_ignore_ascii_case("B") {
        1
    } else if unit.eq_ignore_ascii_case("KiB") {
        1024
    } else if unit.eq_ignore_ascii_case("MiB") {
        1024 * 1024
    } else {
        return Err(invalid("use bytes, KiB or MiB, e.g. 256KiB"));
    };
    number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .filter(|&n| n <= crate::MAX_HISTORY_BYTES)
        .ok_or_else(|| invalid("expected a history budget from 0 to 64MiB"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_legacy_units_without_wrapping_or_exceeding_the_budget() {
        for (value, expected) in [
            ("0", 0),
            ("42B", 42),
            ("256kIb", 262144),
            ("64MiB", 67108864),
        ] {
            assert_eq!(parse_history(value).unwrap(), expected);
        }
        for value in ["MiB", "-1", "100M", "65537KiB", "18446744073709551615KiB"] {
            assert!(parse_history(value).is_err());
        }
    }
}
