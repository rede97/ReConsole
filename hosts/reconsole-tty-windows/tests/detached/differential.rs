use super::*;
use alacritty_terminal::{
    Term,
    event::VoidListener,
    index::{Column, Line, Point},
    term::{TermMode, cell::Flags, test::TermSize},
    vte::ansi::{Color, Processor, Rgb},
};

const COLS: usize = 40;
const ROWS: usize = 8;

struct Probe {
    session: Session,
    ready: Event,
    advance: Event,
}

impl Probe {
    fn start() -> Self {
        let session = Session {
            name: format!("diff-{:016x}", getrandom::u64().unwrap()),
            namespace: None,
            key: None,
        };
        let ready = Event::new(&session.name, "ready");
        let advance = Event::new(&session.name, "advance");
        success(
            session
                .command("start")
                .args([
                    "--cols",
                    &COLS.to_string(),
                    "--rows",
                    &ROWS.to_string(),
                    "--",
                ])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "differential::screen_client",
                    "--nocapture",
                ])
                .env("RECONSOLE_TEST_NAME", &session.name),
        );
        ready.wait();
        Self {
            session,
            ready,
            advance,
        }
    }
}

// Run exactly the same application in both sessions. Check the native console
// independently: matching VT streams wouldn't prove either host kept the cells.
#[test]
#[ignore = "child of online_matches_reconnect"]
fn screen_client() {
    let name = std::env::var("RECONSOLE_TEST_NAME").unwrap();
    let ready = Event::new(&name, "ready");
    let advance = Event::new(&name, "advance");
    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    assert_ne!(
        unsafe { SetConsoleMode(input, ENABLE_VIRTUAL_TERMINAL_INPUT) },
        0
    );
    let read = |expected: char| {
        let mut unit = 0u16;
        let mut n = 0;
        assert_ne!(
            unsafe { ReadConsoleW(input, (&raw mut unit).cast(), 1, &mut n, null_mut()) },
            0
        );
        assert_eq!(n, 1);
        assert_eq!(unit, expected as u16);
    };
    let write = |s: &str| {
        let wide: Vec<_> = s.encode_utf16().collect();
        let mut n = 0;
        assert_ne!(
            unsafe { WriteConsoleW(output, wide.as_ptr(), wide.len() as u32, &mut n, null()) },
            0
        );
        assert_eq!(n as usize, wide.len());
    };
    let cursor = |x, y| {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        assert_ne!(unsafe { GetConsoleScreenBufferInfo(output, &mut info) }, 0);
        assert_eq!((info.dwCursorPosition.X, info.dwCursorPosition.Y), (x, y));
    };
    let cell = |x, y, expected: char| {
        let mut data = CHAR_INFO::default();
        let mut rect = SMALL_RECT {
            Left: x,
            Top: y,
            Right: x,
            Bottom: y,
        };
        assert_ne!(
            unsafe {
                ReadConsoleOutputW(
                    output,
                    &mut data,
                    COORD { X: 1, Y: 1 },
                    COORD::default(),
                    &mut rect,
                )
            },
            0
        );
        assert_eq!(
            unsafe { data.Char.UnicodeChar },
            expected as u16,
            "at ({x},{y})"
        );
        data.Attributes & 0xff
    };

    ready.signal();
    read('s'); // Both viewers must be live before the first edit.
    write("\x1b[0m\x1b[H\x1b[2J\x1b[2;3H\x1b[31;44mR\x1b[0m界\x1b[3;1Htemporary");
    advance.wait();
    write("\x1b[3;1H\x1b[2Knew\x1b[5;4H");
    cursor(3, 4);
    cell(3, 2, ' ');
    write(concat!(
        "\x1b[?1049h\x1b[H\x1b[2J\x1b[2;2H界\u{1f642}",
        "\x1b[?2004h\x1b[?1h\x1b[?25l\x1b[4;7H\x1b[4;38;2;7;8;9;48;5;123mΩ",
    ));
    cell(1, 1, '界');
    cell(6, 3, 'Ω');
    cursor(7, 3);
    ready.signal();

    read('λ');
    write("λ"); // No CUP or SGR: this needs the replayed cursor and pen.
    cell(7, 3, 'λ');
    cursor(8, 3);
    read('r');
    write("\x1b[?1049l\x1b[?25h\x1b[?1l\x1b[?2004l");
    cursor(3, 4);
    assert_eq!(cell(2, 1, 'R'), FOREGROUND_RED | BACKGROUND_BLUE);
    cell(3, 1, '界');
    cell(0, 2, 'n');
    cell(3, 2, ' ');
    write("back");
    cell(3, 4, 'b');
    cursor(7, 4);
    ready.signal();
    advance.wait(); // Keep libtest's exit messages out of the last comparison.
}

struct Screen {
    view: View,
    term: Term<VoidListener>,
    parser: Processor,
}

impl Screen {
    fn attach(probe: &Probe) -> Self {
        Self {
            view: View::attach(&probe.session),
            term: Term::new(Default::default(), &TermSize::new(COLS, ROWS), VoidListener),
            parser: Processor::new(),
        }
    }

    fn render(&mut self) {
        self.parser.advance(&mut self.term, &self.view.screen);
        self.view.screen.clear();
    }

    // The child blocks for the next input after echoing λ. This live write
    // fences the entire replay, including trailing modes, even when a pipe
    // read splits a UTF-8 character or coalesces the snapshot and echo.
    fn before_echo(&mut self) {
        let echo = "λ";
        self.view
            .child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(echo.as_bytes())
            .unwrap();
        self.view.expect(echo);
        let bytes = &mut self.view.screen;
        let start = bytes
            .windows(echo.len())
            .position(|w| w == echo.as_bytes())
            .unwrap();
        self.parser.advance(&mut self.term, &bytes[..start]);
        bytes.drain(..start);
    }
}

fn point(x: usize, y: i32) -> Point {
    Point::new(Line(y), Column(x))
}

#[track_caller]
fn compare(online: &Screen, reconnected: &Screen, cursor: Point, alternate: bool) {
    let a = &online.term;
    let b = &reconnected.term;
    let alt = TermMode::ALT_SCREEN | TermMode::APP_CURSOR | TermMode::BRACKETED_PASTE;
    let expected = if alternate {
        alt
    } else {
        TermMode::SHOW_CURSOR
    };
    assert_eq!(*a.mode() & (alt | TermMode::SHOW_CURSOR), expected);
    assert_eq!(a.mode(), b.mode());
    assert_eq!(a.grid().cursor.point, cursor);
    assert_eq!(a.grid().cursor, b.grid().cursor);
    for item in a.grid().display_iter() {
        assert_eq!(item.cell, &b.grid()[item.point], "cell {:?}", item.point);
    }
}

#[test]
fn online_matches_reconnect() {
    let online = Probe::start();
    let reconnect = Probe::start();
    let mut a = Screen::attach(&online);
    let mut b = Screen::attach(&reconnect);
    for screen in [&mut a, &mut b] {
        screen.view.send(b's');
        screen.view.expect("temporary");
        screen.render();
    }
    compare(&a, &b, point(9, 2), false);
    b.view.detach(&reconnect.session);
    for probe in [&online, &reconnect] {
        probe.advance.signal();
        probe.ready.wait();
    }
    b = Screen::attach(&reconnect);
    a.before_echo();
    b.before_echo();
    compare(&a, &b, point(7, 3), true);
    let grid = b.term.grid();
    assert_eq!(grid[point(1, 1)].c, '界');
    assert_eq!(grid[point(3, 1)].c, '\u{1f642}');
    assert_eq!(grid[point(6, 3)].c, 'Ω');

    a.render();
    b.render();
    compare(&a, &b, point(8, 3), true);
    let echo = &b.term.grid()[point(7, 3)];
    assert_eq!(echo.c, 'λ');
    assert_eq!(echo.fg, Color::Spec(Rgb { r: 7, g: 8, b: 9 }));
    assert_eq!(echo.bg, Color::Indexed(123));
    assert!(echo.flags.contains(Flags::UNDERLINE));

    for screen in [&mut a, &mut b] {
        screen.view.send(b'r');
        screen.view.expect("back");
        screen.render();
    }
    online.ready.wait();
    reconnect.ready.wait();
    compare(&a, &b, point(7, 4), false);
    let grid = b.term.grid();
    assert_eq!(grid[point(2, 1)].c, 'R');
    assert_eq!(grid[point(3, 1)].c, '界');
    assert_eq!(grid[point(0, 2)].c, 'n');
    assert_eq!(grid[point(3, 2)].c, ' ');
    assert_eq!(grid[point(3, 4)].c, 'b');
    online.advance.signal();
    reconnect.advance.signal();
    a.view.exited();
    b.view.exited();
}
