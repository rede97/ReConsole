use crate::{Backend, Capabilities, HistoryPage, OutputDecoder, Terminal};
use reconsole_tty::{SessionBackend, Terminal as _};
use std::io;

/// An interactive seat with negotiated display events. Drop to detach.
///
/// Use one decoder per connection. A read can split a frame or contain many
/// events. Feed only [`crate::Output::Bytes`] to a VT parser. Input is always
/// raw, even when the host frames output. Reads, input and page requests can
/// run on separate threads, for example by sharing the view through an `Arc`.
///
/// ```no_run
/// use reconsole::{Output, Runtime};
/// use std::io;
///
/// let session = Runtime::open("editor")?.get("build")?;
/// let view = session.attach_view(100, 30)?;
/// let mut decoder = view.decoder();
/// let mut buf = [0; 16384];
/// loop {
///     let n = match view.read_chunk(&mut buf, 1000) {
///         Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
///         other => other?,
///     };
///     if n == 0 { break; }
///     decoder.feed(&buf[..n], |event| match event {
///         Output::Bytes(vt) => println!("{} terminal bytes", vt.len()),
///         Output::Commit(mark) => println!("history ends before {}", mark.next),
///         Output::Activity(state, initial) => println!("{:?}, restored: {initial}", state.kind),
///     })?;
/// }
/// decoder.finish()?;
/// # Ok::<(), io::Error>(())
/// ```
pub struct View {
    terminal: Terminal,
    capabilities: Capabilities,
}

impl From<Terminal> for View {
    fn from(terminal: Terminal) -> Self {
        Self {
            terminal,
            capabilities: Capabilities::default(),
        }
    }
}

impl View {
    pub(crate) fn new(
        (stream, capabilities): (<Backend as SessionBackend>::Stream, Capabilities),
    ) -> Self {
        Self {
            terminal: Terminal(stream),
            capabilities,
        }
    }

    /// Name and authenticated host PID of this connection. Does not re-query a
    /// registration that might since have been replaced by a different process.
    pub fn target(&self) -> (&str, u32) {
        self.terminal.0.target()
    }

    /// Features acknowledged by this host, not merely requested by the client.
    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    /// Create a decoder for the start of this stream. Retain it across timeouts.
    pub fn decoder(&self) -> OutputDecoder {
        OutputDecoder::new(&self.capabilities)
    }

    /// Read negotiated wire data. Pass each nonempty chunk to [`OutputDecoder::feed`]
    /// and call [`OutputDecoder::finish`] at EOF. Never render these bytes directly.
    pub fn read_chunk(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        self.terminal.read(buf, timeout_ms)
    }

    /// Forward VT input to the attached program without adding a line ending.
    pub fn input(&self, bytes: &[u8]) -> io::Result<()> {
        self.terminal.input(bytes)
    }

    /// Resize the attached grid in character cells.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.terminal.resize(cols, rows)
    }

    /// Fetch up to `rows` (1–128) committed lines ending just before `before`.
    /// Start from a [`crate::Boundary`]'s `generation` and `next`, then page
    /// backward using the first returned line ID. A generation change or eviction
    /// can invalidate a cursor: use the returned boundary, never splice across gaps.
    /// A host without negotiated scrollback returns [`io::ErrorKind::Unsupported`].
    pub fn history_page(
        &self,
        generation: u64,
        before: u64,
        rows: usize,
    ) -> io::Result<HistoryPage> {
        self.terminal.0.history_page(generation, before, rows)
    }
}
