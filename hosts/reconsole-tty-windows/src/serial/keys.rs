//! The native input parser normally reverse-maps C0 bytes to virtual keys
//! through the active keyboard layout. That can conflate LF with Enter, swap
//! BS/DEL or swallow an Escape. Send literal controls as Unicode key packets
//! instead. Real Win32 key records still belong to the native VT keyboard.
use std::io::Write;

#[derive(Default)]
pub(crate) struct Keys {
    pending: Vec<u8>,
    encoded: Vec<u8>,
}

impl Keys {
    pub(crate) fn pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn literal(&mut self, ch: u8) {
        // Win32 input mode: VK_PACKET, scan code, UnicodeChar, key down,
        // no modifiers, one repeat. In VT input mode this yields exactly ch.
        write!(self.encoded, "\x1b[231;0;{ch};1;0;1_").unwrap();
    }

    fn release(&mut self) {
        self.literal(0x1b);
        self.encoded.extend_from_slice(&self.pending[1..]);
        self.pending.clear();
    }

    // Only CSI Vk;Sc;Uc;Kd;Cs;Rc _ is a key record. Other CSI, SS3, OSC and
    // control strings are actual input, not commands for the input parser.
    // An empty read here means the short ambiguity timeout or attachment EOF.
    pub(crate) fn encode<'a>(&'a mut self, data: &'a [u8]) -> &'a [u8] {
        if !self.pending() && !data.iter().any(u8::is_ascii_control) {
            return data;
        }
        self.encoded.clear();
        if data.is_empty() {
            self.release();
        }
        for &ch in data {
            if self.pending() {
                let len = self.pending.len();
                // At most six unsigned 16-bit fields and five separators.
                if (len == 1 && ch == b'[')
                    || (len >= 2 && len < 37 && (ch.is_ascii_digit() || ch == b';'))
                {
                    self.pending.push(ch);
                    continue;
                }
                if ch == b'_' && self.pending.iter().filter(|&&c| c == b';').count() == 5 {
                    self.encoded.append(&mut self.pending);
                    self.encoded.push(ch);
                    continue;
                }
                self.release();
            }
            if ch == 0x1b {
                self.pending.push(ch);
            } else if ch.is_ascii_control() {
                self.literal(ch);
            } else {
                self.encoded.push(ch);
            }
        }
        &self.encoded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_enter_and_literal_keys_remain_distinct_across_reads() {
        let keys = b"\x1b[13;28;13;1;0;1_\x1b[13;28;13;0;0;1_";
        let mut input = keys.to_vec();
        input.extend_from_slice(b"\r\n\x1b[A\x08\x7f\x1b");
        let mut expected = keys.to_vec();
        expected.extend_from_slice(
            concat!(
                "\x1b[231;0;13;1;0;1_\x1b[231;0;10;1;0;1_\x1b[231;0;27;1;0;1_[A",
                "\x1b[231;0;8;1;0;1_\x1b[231;0;127;1;0;1_\x1b[231;0;27;1;0;1_"
            )
            .as_bytes(),
        );
        for split in 1..input.len() {
            let mut encoder = Keys::default();
            let mut result = encoder.encode(&input[..split]).to_vec();
            result.extend_from_slice(encoder.encode(&input[split..]));
            result.extend_from_slice(encoder.encode(&[]));
            assert_eq!(result, expected, "split at {split}");
        }
    }
}
