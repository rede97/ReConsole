use alacritty_terminal::term::{RenderableContent, cell::Flags, color::Colors};
use alacritty_terminal::vte::ansi::{Color as Ansi, CursorShape, NamedColor, Rgb};
use cpui::{Color, Font, FontSet, FontSpec, Frame, Rect, Ui};
use std::path::Path;

use crate::terminal::Size;

// VS Code Dark+ terminal colors; the rest of the indexed palette is xterm's.
const ANSI: [u32; 16] = [
    0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5, 0x666666,
    0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff,
];
const BG: u32 = 0x1e1e1e;
const FG: u32 = 0xcccccc;
const PAD: f32 = 10.;

pub fn fonts(names: &[String]) -> FontSet {
    let mut set = FontSet::default();
    for name in names {
        let name = match name.as_str() {
            "微软雅黑" => "Microsoft YaHei",
            "微软雅黑 UI" => "Microsoft YaHei UI",
            name => name,
        };
        set.mono.push(if Path::new(name).is_absolute() {
            FontSpec::Path(name.into())
        } else {
            FontSpec::Name(name.into())
        });
    }
    set
}

pub fn indexed(colors: &Colors, index: usize) -> Rgb {
    if index < alacritty_terminal::term::color::COUNT
        && let Some(rgb) = colors[index]
    {
        return rgb;
    }
    let hex = match index {
        0..16 => ANSI[index],
        16..232 => {
            let n = index - 16;
            let level = |i: usize| [0, 95, 135, 175, 215, 255][i % 6];
            return Rgb {
                r: level(n / 36),
                g: level(n / 6),
                b: level(n),
            };
        }
        232..256 => {
            let v = 8 + (index - 232) as u8 * 10;
            return Rgb { r: v, g: v, b: v };
        }
        256 => FG,
        257 => BG,
        258 => 0xaeafad,
        259..267 => ANSI[index - 259],
        267 => 0xffffff,
        _ => FG,
    };
    Rgb {
        r: (hex >> 16) as u8,
        g: (hex >> 8) as u8,
        b: hex as u8,
    }
}

fn color(colors: &Colors, ansi: Ansi) -> Color {
    let rgb = match ansi {
        Ansi::Named(n) => indexed(colors, n as usize),
        Ansi::Indexed(i) => indexed(colors, i.into()),
        Ansi::Spec(rgb) => rgb,
    };
    Color::hex(u32::from_be_bytes([0, rgb.r, rgb.g, rgb.b]))
}

#[derive(Clone, Copy, PartialEq)]
pub struct Layout {
    pub size: Size,
    font: Font,
    width: f32,
    height: f32,
    baseline: f32,
}

impl Layout {
    pub fn new(ui: &Ui<'_>, font: Font) -> Self {
        let scale = ui.scale_factor();
        let metrics = ui.font_system().metrics(font).on_pixel_grid(scale);
        let (w, h) = ui.window_size();
        let width = metrics.cell;
        let content = metrics.ascent + metrics.descent;
        let height = (content.max(font.size * 1.2) * scale).ceil() / scale;
        let baseline = ((metrics.ascent + (height - content) * 0.5) * scale).round() / scale;
        let size = Size {
            cols: (((w - PAD * 2.) / width) as u16).clamp(2, 500),
            rows: (((h - PAD * 2.) / height) as u16).clamp(2, 300),
            cell_width: (width * scale).round() as u16,
            cell_height: (height * scale).round() as u16,
        };
        Self {
            size,
            font,
            width,
            height,
            baseline,
        }
    }

    pub fn cell(&self, x: usize, y: i32) -> Rect {
        Rect::new(
            PAD + x as f32 * self.width,
            PAD + y as f32 * self.height,
            self.width,
            self.height,
        )
    }

    pub fn paint(
        &self,
        frame: &mut Frame<'_>,
        rect: Rect,
        content: RenderableContent<'_>,
        focused: bool,
        preedit: &str,
    ) {
        let colors = content.colors;
        let paper = color(colors, Ansi::Named(NamedColor::Background));
        let caret = color(colors, Ansi::Named(NamedColor::Cursor));
        frame.rect(rect, paper);
        let mut cluster = String::new();
        let mut composition = None;
        for item in content.display_iter {
            let cell = item.cell;
            let flags = cell.flags;
            if flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let mut r = self.cell(
                item.point.column.0,
                item.point.line.0 + content.display_offset as i32,
            );
            r.x += rect.x;
            r.y += rect.y;
            let cells = if flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            r.w *= cells as f32;
            let mut bg = color(colors, cell.bg);
            let mut fg = color(colors, cell.fg);
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if flags.contains(Flags::DIM) {
                fg = fg.mix(bg, 0.4);
            }
            let cursor = if item.point != content.cursor.point
                || content.cursor.shape == CursorShape::Hidden
            {
                CursorShape::Hidden
            } else if focused {
                content.cursor.shape
            } else {
                CursorShape::HollowBlock
            };
            if cursor == CursorShape::Block {
                fg = bg;
                bg = caret;
            }
            if bg != paper {
                frame.rect(r, bg);
            }
            if !flags.contains(Flags::HIDDEN) {
                let mut font = self.font;
                if flags.contains(Flags::BOLD) {
                    font = font.bold();
                }
                if flags.contains(Flags::ITALIC) {
                    font = font.italic();
                }
                let at = (r.x, r.y + self.baseline);
                if let Some(marks) = cell.zerowidth() {
                    cluster.clear();
                    cluster.push(cell.c);
                    cluster.extend(marks);
                    frame.cell_text(font, at, self.width, cells, &cluster, fg, rect);
                } else if cell.c != ' ' && cell.c != '\t' {
                    frame.cell_char(font, at, self.width, cells, cell.c, fg, rect);
                }
                if flags.intersects(Flags::ALL_UNDERLINES) {
                    let ink = cell.underline_color().map_or(fg, |c| color(colors, c));
                    frame.rect(Rect::new(r.x, r.y + r.h - 2., r.w, 1.), ink);
                }
                if flags.contains(Flags::STRIKEOUT) {
                    frame.rect(Rect::new(r.x, r.y + r.h * 0.5, r.w, 1.), fg);
                }
            }
            match cursor {
                CursorShape::HollowBlock => {
                    frame.rect(Rect::new(r.x, r.y, r.w, 1.), caret);
                    frame.rect(Rect::new(r.x, r.y + r.h - 1., r.w, 1.), caret);
                    frame.rect(Rect::new(r.x, r.y, 1., r.h), caret);
                    frame.rect(Rect::new(r.x + r.w - 1., r.y, 1., r.h), caret);
                }
                CursorShape::Beam => frame.rect(Rect::new(r.x, r.y, 2., r.h), caret),
                CursorShape::Underline => {
                    frame.rect(Rect::new(r.x, r.y + r.h - 2., r.w, 2.), caret)
                }
                _ => {}
            }
            if item.point == content.cursor.point && !preedit.is_empty() {
                composition = Some(r);
            }
        }
        if let Some(r) = composition {
            let w = frame.measure(self.font, preedit).min(rect.w);
            let x = r.x.min(rect.x + rect.w - w);
            frame.rect(Rect::new(x, r.y, w, r.h), paper);
            frame.text(
                self.font,
                (x, r.y + self.baseline),
                preedit,
                Color::hex(FG),
                rect,
            );
            frame.rect(Rect::new(x, r.y + r.h - 1., w, 1.), caret);
        }
    }
}
