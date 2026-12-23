use crate::{Activity, ActivityKind, Boundary, valid_session_id};
use serde_json::Value;
use std::io::{self, ErrorKind};

const MAX_VT_FRAME: u32 = 16 << 20;

/// Output extensions confirmed by a single attach reply. The default is raw VT.
#[derive(Clone, Debug, Default)]
pub struct Capabilities {
    session_id: Option<String>,
    activity: bool,
}

impl Capabilities {
    /// Parse the verified `session.attach` result, not the JSON-RPC envelope.
    /// Missing extensions are normal on older hosts; malformed or unsupported
    /// versions return [`ErrorKind::InvalidData`] rather than falling back to VT.
    pub fn negotiate(info: &Value) -> io::Result<Self> {
        let fields = info.as_object().ok_or(ErrorKind::InvalidData)?;
        let activity = fields.get("activity");
        if activity.is_some_and(|v| v.as_u64() != Some(1)) {
            return Err(ErrorKind::InvalidData.into());
        }
        let session_id = match fields.get("scrollback") {
            None => None,
            Some(v) if v["version"].as_u64() == Some(1) => {
                let id = v["session_id"]
                    .as_str()
                    .filter(|id| valid_session_id(id))
                    .ok_or(ErrorKind::InvalidData)?;
                Some(id.to_owned())
            }
            Some(_) => return Err(ErrorKind::InvalidData.into()),
        };
        Ok(Self {
            session_id,
            activity: activity.is_some(),
        })
    }

    /// Stable host-lifetime identity for scrollback requests, not a credential.
    /// `None` means the stream has no history commit records.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Whether activity records are enabled, independently of scrollback.
    pub fn activity(&self) -> bool {
        self.activity
    }
}

/// An ordered piece of negotiated output. Only bytes belong in the VT parser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output<'a> {
    /// Borrowed VT bytes, possibly splitting a character or escape sequence.
    Bytes(&'a [u8]),
    /// Committed main-screen history corresponding to the preceding output.
    Commit(Boundary),
    /// Application hint and whether it is the initial state after attaching.
    /// Initial completion is not a new command completion notification.
    Activity(Activity, bool),
}

impl Activity {
    /// Decode a v1 activity kind and value from a native terminal interface.
    pub fn from_wire(kind: u8, value: u8) -> io::Result<Self> {
        let kind = match kind {
            0 if value == 0 => ActivityKind::Idle,
            1 if value <= 100 => ActivityKind::Progress,
            2 if value <= 100 => ActivityKind::Error,
            3 if value == 0 => ActivityKind::Busy,
            4 if value <= 100 => ActivityKind::Paused,
            5 if value == 0 => ActivityKind::Success,
            6 if value == 0 => ActivityKind::Failure,
            7 if value == 0 => ActivityKind::Finished,
            _ => return Err(ErrorKind::InvalidData.into()),
        };
        Ok(Self { kind, value })
    }
}

impl Output<'_> {
    /// Encoded size including the header, for charging a bounded send queue.
    pub fn framed_len(self) -> usize {
        4 + match self {
            Self::Bytes(bytes) => bytes.len(),
            Self::Commit(_) => 32,
            Self::Activity(..) => 4,
        }
    }

    /// Append one negotiated output record. Never frame a raw attachment.
    /// The host must only send negotiated extensions, and commits in order.
    /// Invalid records leave the queue unchanged.
    pub fn append_frame(self, queue: &mut Vec<u8>) -> io::Result<()> {
        match self {
            Self::Bytes(bytes) if (1..=MAX_VT_FRAME as usize).contains(&bytes.len()) => {
                queue.reserve(self.framed_len());
                queue.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                queue.extend_from_slice(bytes);
            }
            Self::Commit(mark) if mark.first <= mark.next => {
                queue.reserve(self.framed_len());
                queue.extend_from_slice(&0u32.to_le_bytes());
                for n in [mark.sequence, mark.generation, mark.first, mark.next] {
                    queue.extend_from_slice(&n.to_le_bytes());
                }
            }
            Self::Activity(hint, initial) => {
                let kind = hint.kind as u8;
                Activity::from_wire(kind, hint.value).map_err(|_| ErrorKind::InvalidInput)?;
                queue.extend_from_slice(&u32::MAX.to_le_bytes());
                queue.extend_from_slice(&[kind, hint.value, initial as u8, 0]);
            }
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum Frame {
    Header,
    Payload(usize),
    Commit,
    Activity,
}

/// Incremental decoder for one `vt` output stream. It buffers only fixed-size
/// metadata, never the VT payload. Start a new decoder on every reattachment.
#[derive(Debug)]
pub struct OutputDecoder {
    scrollback: bool,
    activity: bool,
    frame: Frame,
    pending: [u8; 32],
    used: usize,
    last: Boundary,
}

impl OutputDecoder {
    /// Use only the negotiated capabilities. Raw bytes are never sniffed.
    pub fn new(caps: &Capabilities) -> Self {
        Self {
            scrollback: caps.session_id.is_some(),
            activity: caps.activity,
            frame: Frame::Header,
            pending: [0; 32],
            used: 0,
            last: Boundary::default(),
        }
    }

    // Read a fixed-size field, retaining an incomplete prefix across reads.
    fn field<const N: usize>(&mut self, bytes: &mut &[u8]) -> Option<[u8; N]> {
        if self.used == 0
            && let Some((field, tail)) = bytes.split_first_chunk::<N>()
        {
            *bytes = tail;
            return Some(*field);
        }
        let n = bytes.len().min(N - self.used);
        self.pending[self.used..self.used + n].copy_from_slice(&bytes[..n]);
        *bytes = &bytes[n..];
        self.used += n;
        if self.used != N {
            return None;
        }
        self.used = 0;
        Some(self.pending[..N].try_into().unwrap())
    }

    /// Deliver output in wire order, accepting arbitrary read boundaries.
    /// Stop using this stream on error: preceding events may already have
    /// been emitted and an invalid frame has no resynchronization marker.
    pub fn feed(&mut self, mut bytes: &[u8], mut emit: impl FnMut(Output<'_>)) -> io::Result<()> {
        if !self.scrollback && !self.activity {
            if !bytes.is_empty() {
                emit(Output::Bytes(bytes));
            }
            return Ok(());
        }
        while !bytes.is_empty() {
            self.frame = match self.frame {
                Frame::Header => {
                    let Some(header) = self.field(&mut bytes) else {
                        break;
                    };
                    match u32::from_le_bytes(header) {
                        0 if self.scrollback => Frame::Commit,
                        u32::MAX if self.activity => Frame::Activity,
                        n @ 1..=MAX_VT_FRAME => Frame::Payload(n as usize),
                        _ => return Err(ErrorKind::InvalidData.into()),
                    }
                }
                Frame::Payload(left) => {
                    let n = bytes.len().min(left);
                    emit(Output::Bytes(&bytes[..n]));
                    bytes = &bytes[n..];
                    if n == left {
                        Frame::Header
                    } else {
                        Frame::Payload(left - n)
                    }
                }
                Frame::Commit => {
                    let Some(record) = self.field::<32>(&mut bytes) else {
                        break;
                    };
                    let word = |i: usize| u64::from_le_bytes(record[i..i + 8].try_into().unwrap());
                    let mark = Boundary {
                        sequence: word(0),
                        generation: word(8),
                        first: word(16),
                        next: word(24),
                    };
                    // IDs survive clears and gaps. A no-op update may repeat a mark.
                    if mark.first > mark.next
                        || mark.sequence < self.last.sequence
                        || mark.generation < self.last.generation
                        || mark.first < self.last.first
                        || mark.next < self.last.next
                    {
                        return Err(ErrorKind::InvalidData.into());
                    }
                    self.last = mark;
                    emit(Output::Commit(mark));
                    Frame::Header
                }
                Frame::Activity => {
                    let Some([kind, value, initial, reserved]) = self.field::<4>(&mut bytes) else {
                        break;
                    };
                    if initial > 1 || reserved != 0 {
                        return Err(ErrorKind::InvalidData.into());
                    }
                    emit(Output::Activity(
                        Activity::from_wire(kind, value)?,
                        initial == 1,
                    ));
                    Frame::Header
                }
            };
        }
        Ok(())
    }

    /// Check for EOF between records. A partial header, event or VT payload
    /// returns [`ErrorKind::UnexpectedEof`]. Do not call this on an idle timeout.
    pub fn finish(&self) -> io::Result<()> {
        if matches!(self.frame, Frame::Header) && self.used == 0 {
            Ok(())
        } else {
            Err(ErrorKind::UnexpectedEof.into())
        }
    }
}
