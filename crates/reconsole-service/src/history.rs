//! Service v1 accepts a decimal byte count or a case-insensitive binary unit.
pub(crate) fn bytes(value: &str) -> Result<usize, &'static str> {
    let (number, unit) = value.split_at(value.bytes().take_while(u8::is_ascii_digit).count());
    let multiplier = if unit.is_empty() || unit.eq_ignore_ascii_case("B") {
        1
    } else if unit.eq_ignore_ascii_case("KiB") {
        1024
    } else if unit.eq_ignore_ascii_case("MiB") {
        1024 * 1024
    } else {
        return Err("use bytes, KiB or MiB, e.g. 256KiB");
    };
    number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .filter(|&n| n <= 64 << 20)
        .ok_or("expected a history budget from 0 to 64MiB")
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
            assert_eq!(bytes(value).unwrap(), expected);
        }
        for value in ["MiB", "-1", "100M", "65537KiB", "18446744073709551615KiB"] {
            assert!(bytes(value).is_err());
        }
    }
}
