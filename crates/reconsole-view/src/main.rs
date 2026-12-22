#![windows_subsystem = "windows"]

mod connection;
mod input;
mod render;
mod terminal;

use alacritty_terminal::{grid::Scroll, term::TermMode};
use connection::{Connection, Options};
use cpui::{App, AppControl, Appearance, Font, Frame, Rect, Sizing, Ui};
use openconsole_protocol::pipe;
use render::Layout;
use std::io::{self, Write};
use std::os::windows::io::AsRawHandle;
use std::process::ExitCode;
use terminal::Terminal;
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

struct View {
    pending: Option<Options>,
    font: Font,
    active: Option<Session>,
}

struct Session {
    title: String,
    host: Connection,
    terminal: Terminal,
    layout: Layout,
    focused: bool,
    preedit: String,
    input: Vec<u8>,
    wheel: f32,
}

impl View {
    fn frame(&mut self, ui: &mut Ui<'_>) -> io::Result<()> {
        let layout = Layout::new(ui, self.font);
        let size = layout.size;
        let changed = self.active.as_ref().is_none_or(|s| s.layout != layout);
        if let Some(options) = self.pending.take() {
            // The actual font and monitor scale are available only in the window.
            let (host, file) = options.connect(size.cols, size.rows)?;
            self.active = Some(Session {
                title: format!("{} / {}", options.namespace, options.name),
                host,
                terminal: Terminal::open(file, size, ui.waker())?,
                layout,
                focused: ui.window_focused(),
                preedit: String::new(),
                input: Vec::new(),
                wheel: 0.,
            });
        }
        let s = self.active.as_mut().unwrap();
        if changed {
            ui.set_title(format_args!(
                "{}    ·    {} × {}    —    ReConsole",
                s.title, size.cols, size.rows
            ));
            let old = s.layout.size;
            if old.cols != size.cols || old.rows != size.rows {
                s.host.resize(size.cols, size.rows)?;
            }
            s.layout = layout;
        }
        let mut screen = s.terminal.screen.lock().unwrap();
        if changed {
            screen.term.resize(size);
            screen.size = size;
            screen.revision += 1;
        }
        screen.wake_pending = false;
        let mode = *screen.term.mode();
        s.input.clear();
        let focused = ui.window_focused();
        if s.focused != focused {
            if mode.contains(TermMode::FOCUS_IN_OUT) {
                s.input
                    .extend_from_slice(if focused { b"\x1b[I" } else { b"\x1b[O" });
            }
            s.focused = focused;
            screen.revision += 1;
        }
        let caret = screen.term.grid().cursor.point;
        let cell = layout.cell(caret.column.0, caret.line.0);
        if ui.input().scroll != 0. {
            s.wheel -= ui.input().scroll / cell.h;
            let lines = s.wheel.trunc() as i32;
            s.wheel -= lines as f32;
            if lines != 0 {
                if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
                    for _ in 0..lines.unsigned_abs().min(32) {
                        s.input
                            .extend_from_slice(if lines > 0 { b"\x1b[A" } else { b"\x1b[B" });
                    }
                } else {
                    screen.term.scroll_display(Scroll::Delta(lines));
                    screen.revision += 1;
                }
            }
        }
        let revision = screen.revision;
        drop(screen);
        let area = ui
            .custom_area(0, Sizing::FILL, Sizing::FILL)
            .opaque()
            .revision(revision)
            .keys(input::KEYS)
            .ime()
            .response();
        if !area.focused() {
            ui.focus(&area);
        }
        ui.set_ime_caret(&area, cell);
        let composing = ui.ime_on(&area).map_or("", |ime| ime.preedit());
        if s.preedit != composing {
            s.preedit.clear();
            s.preedit.push_str(composing);
            s.terminal.screen.lock().unwrap().revision += 1;
            ui.request_repaint();
        }
        let start = s.input.len();
        if input::collect(ui, &area, mode, &mut s.input) {
            ui.close_window();
            return Ok(());
        }
        if s.input.len() > start {
            let mut screen = s.terminal.screen.lock().unwrap();
            if screen.term.grid().display_offset() != 0 {
                screen.term.scroll_display(Scroll::Bottom);
                screen.revision += 1;
                ui.request_repaint();
            }
        }
        if !s.input.is_empty() {
            pipe::write_all(&s.terminal.stream, &s.input, 1000)?;
            if s.input.capacity() > 65536 {
                s.input = Vec::new();
            }
        }
        Ok(())
    }
}

impl App for View {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Err(error) = self.frame(ui) {
            message(&error.to_string(), true);
            std::process::exit(1);
        }
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        if app.windows().is_empty()
            || self
                .active
                .as_ref()
                .is_some_and(|s| s.terminal.screen.lock().unwrap().closed)
        {
            app.quit();
        }
    }

    fn paint(&mut self, _: u32, frame: &mut Frame<'_>, rect: Rect) {
        if let Some(s) = &self.active {
            let screen = s.terminal.screen.lock().unwrap();
            s.layout.paint(
                frame,
                rect,
                screen.term.renderable_content(),
                s.focused,
                &s.preedit,
            );
        }
    }
}

fn message(text: &str, error: bool) {
    if !io::stderr().as_raw_handle().is_null() {
        let _ = writeln!(io::stderr(), "{text}");
    } else {
        let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let title: Vec<u16> = "ReConsole View\0".encode_utf16().collect();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                if error { MB_ICONERROR } else { MB_OK },
            );
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os()
        .nth(1)
        .is_none_or(|s| s == "--help" || s == "-h")
    {
        message(connection::HELP, false);
        return Ok(());
    }
    let options = Options::parse()?;
    let window = cpui::Options::new("ReConsole")
        .size(900, 540)
        .min_size(320, 180)
        .centered()
        .appearance(Appearance::Dark)
        .fonts(render::fonts(&options.fonts));
    cpui::run(
        window,
        View {
            font: Font::mono(options.font_size),
            pending: Some(options),
            active: None,
        },
    )?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            message(&error.to_string(), true);
            ExitCode::FAILURE
        }
    }
}
