use alacritty_terminal::{
    Term,
    event::{Event, EventListener, WindowSize},
    grid::Dimensions,
    term::{Config, Osc52},
    vte::ansi::Processor,
};
use cpui::Waker;
use openconsole_protocol::pipe;
use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use crate::render;

#[derive(Clone, Copy, PartialEq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
    fn screen_lines(&self) -> usize {
        self.rows.into()
    }
    fn columns(&self) -> usize {
        self.cols.into()
    }
}

// Only the VT parser issues queries. Drain them after each chunk, never doing
// pipe I/O in a callback while holding the screen lock.
pub struct Queries(mpsc::Sender<Event>);
impl EventListener for Queries {
    fn send_event(&self, event: Event) {
        if matches!(
            event,
            Event::PtyWrite(_) | Event::ColorRequest(..) | Event::TextAreaSizeRequest(_)
        ) {
            let _ = self.0.send(event);
        }
    }
}

pub struct Screen {
    pub term: Term<Queries>,
    pub size: Size,
    pub revision: u64,
    pub wake_pending: bool,
    pub closed: bool,
}

pub struct Terminal {
    pub screen: Arc<Mutex<Screen>>,
    pub stream: Arc<File>,
}

impl Terminal {
    pub fn open(file: File, size: Size, waker: Waker) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        // Only a small amount of live local scrollback; never pull host history on attach.
        let config = Config {
            scrolling_history: 128,
            osc52: Osc52::Disabled,
            ..Config::default()
        };
        let screen = Arc::new(Mutex::new(Screen {
            term: Term::new(config, &size, Queries(tx)),
            size,
            revision: 0,
            wake_pending: false,
            closed: false,
        }));
        let stream = Arc::new(file);
        let reader = stream.clone();
        let shared = screen.clone();
        std::thread::Builder::new()
            .name("vt".into())
            .spawn(move || {
                let _ = read_stream(&reader, &shared, rx, &waker);
                shared.lock().unwrap().closed = true;
                waker.wake();
            })?;
        Ok(Self { screen, stream })
    }
}

fn read_stream(
    file: &File,
    screen: &Mutex<Screen>,
    queries: mpsc::Receiver<Event>,
    waker: &Waker,
) -> io::Result<()> {
    let mut parser: Processor = Processor::new();
    let mut bytes = [0u8; 16384];
    loop {
        // Sleep in ReadFile when idle. A broken DECSET 2026 frame still has a deadline.
        let deadline = parser.sync_timeout().sync_timeout();
        let wait = deadline.map_or(u32::MAX, |at| {
            at.saturating_duration_since(Instant::now()).as_millis() as u32
        });
        let n = match pipe::read(file, &mut bytes, wait) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => 0,
            Err(e) => return Err(e),
        };
        let mut state = screen.lock().unwrap();
        if n == 0 || deadline.is_some_and(|at| Instant::now() >= at) {
            parser.stop_sync(&mut state.term);
        }
        parser.advance(&mut state.term, &bytes[..n]);
        state.revision = state.revision.wrapping_add(1);
        let wake = !std::mem::replace(&mut state.wake_pending, true);
        drop(state);
        if wake {
            waker.wake();
        }
        for query in queries.try_iter() {
            let answer = match query {
                Event::PtyWrite(s) => s,
                Event::ColorRequest(i, format) => {
                    let color = render::indexed(screen.lock().unwrap().term.colors(), i);
                    format(color)
                }
                Event::TextAreaSizeRequest(format) => {
                    let size = screen.lock().unwrap().size;
                    format(WindowSize {
                        num_cols: size.cols,
                        num_lines: size.rows,
                        cell_width: size.cell_width,
                        cell_height: size.cell_height,
                    })
                }
                _ => unreachable!(),
            };
            pipe::write_all(file, answer.as_bytes(), 1000)?;
        }
    }
}
