use std::error;
use std::ffi::{CStr, c_char, c_void};
use std::fmt;
use std::ptr::{self, NonNull};
use std::slice;
use std::str;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Size {
    pub columns: i32,
    pub rows: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cursor {
    pub column: i32,
    pub row: i32,
    pub visible: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Error {
    pub code: i32,
    pub message: String,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            write!(formatter, "OpenConsole native error {}", self.code)
        } else {
            formatter.write_str(&self.message)
        }
    }
}

impl error::Error for Error {}

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub struct Terminal {
    handle: NonNull<c_void>,
}

impl Terminal {
    pub fn new(size: Size, scrollback: i32) -> Result<Self> {
        let mut handle = ptr::null_mut();
        // SAFETY: handle is a valid, initialized null output pointer.
        let code = unsafe { oc_terminal_create(size.columns, size.rows, scrollback, &mut handle) };
        // SAFETY: a null handle retrieves the thread-local creation error.
        check(code, NonNull::new(handle))?;
        Ok(Self {
            // SAFETY: a successful create returns a live opaque terminal.
            handle: unsafe { NonNull::new_unchecked(handle) },
        })
    }

    /// Feeds a complete UTF-8 buffer containing text and VT control sequences.
    /// Invalid UTF-8 is rejected without changing the terminal.
    pub fn write(&mut self, input: &[u8]) -> Result<()> {
        // SAFETY: input is valid for its length and the handle is live.
        let code = unsafe { oc_terminal_write(self.handle.as_ptr(), input.as_ptr(), input.len()) };
        check(code, Some(self.handle))
    }

    pub fn resize(&mut self, size: Size) -> Result<()> {
        // SAFETY: the handle is live and the dimensions are passed by value.
        let code = unsafe { oc_terminal_resize(self.handle.as_ptr(), size.columns, size.rows) };
        check(code, Some(self.handle))
    }

    /// Returns terminal text with attributes and control sequences removed.
    /// Wrapped rows remain logical lines and trailing spaces are trimmed.
    pub fn text(&mut self, visible_only: bool) -> Result<&str> {
        let mut text = ptr::null();
        let mut length = 0usize;
        // SAFETY: all pointers are valid for the duration of the call.
        let code =
            unsafe { oc_terminal_text(self.handle.as_ptr(), visible_only, &mut text, &mut length) };
        check(code, Some(self.handle))?;
        if length == 0 {
            return Ok("");
        }
        // SAFETY: success returns a non-empty view owned by this terminal. The
        // mutable borrow prevents operations that invalidate it while in use.
        let bytes = unsafe { slice::from_raw_parts(text, length) };
        // The native snapshot converter emits only valid UTF-8.
        Ok(str::from_utf8(bytes).expect("native snapshot was not UTF-8"))
    }

    pub fn cursor(&self) -> Result<Cursor> {
        let mut cursor = Cursor {
            column: 0,
            row: 0,
            visible: false,
        };
        // SAFETY: cursor points to initialized writable fields and the handle is live.
        let code = unsafe {
            oc_terminal_cursor(
                self.handle.as_ptr(),
                &mut cursor.column,
                &mut cursor.row,
                &mut cursor.visible,
            )
        };
        check(code, Some(self.handle))?;
        Ok(cursor)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // SAFETY: this object uniquely owns the live handle.
        unsafe { oc_terminal_destroy(self.handle.as_ptr()) }
    }
}

fn check(code: i32, handle: Option<NonNull<c_void>>) -> Result<()> {
    if code == OC_OK {
        return Ok(());
    }

    // SAFETY: the native API retains a NUL-terminated thread-local error.
    let message = unsafe {
        let pointer = oc_terminal_last_error(handle.map_or(ptr::null(), |value| value.as_ptr()));
        if pointer.is_null() {
            String::new()
        } else {
            CStr::from_ptr(pointer).to_string_lossy().into_owned()
        }
    };
    Err(Error { code, message })
}

const OC_OK: i32 = 0;

unsafe extern "C" {
    fn oc_terminal_create(
        columns: i32,
        rows: i32,
        scrollback: i32,
        output: *mut *mut c_void,
    ) -> i32;
    fn oc_terminal_destroy(terminal: *mut c_void);
    fn oc_terminal_write(terminal: *mut c_void, input: *const u8, length: usize) -> i32;
    fn oc_terminal_resize(terminal: *mut c_void, columns: i32, rows: i32) -> i32;
    fn oc_terminal_text(
        terminal: *mut c_void,
        visible_only: bool,
        text: *mut *const u8,
        length: *mut usize,
    ) -> i32;
    fn oc_terminal_cursor(
        terminal: *mut c_void,
        column: *mut i32,
        row: *mut i32,
        visible: *mut bool,
    ) -> i32;
    fn oc_terminal_last_error(terminal: *const c_void) -> *const c_char;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_vt_unicode_and_cursor() {
        let mut terminal = Terminal::new(
            Size {
                columns: 20,
                rows: 4,
            },
            10,
        )
        .unwrap();
        terminal
            .write("\u{1b}[31mred\u{1b}[0m\r\n你🙂".as_bytes())
            .unwrap();

        assert_eq!(terminal.text(false).unwrap(), "red\r\n你🙂");
        assert_eq!(
            terminal.cursor().unwrap(),
            Cursor {
                column: 4,
                row: 1,
                visible: true,
            }
        );
    }

    #[test]
    fn rejects_invalid_utf8_without_mutating_content() {
        let mut terminal = Terminal::new(
            Size {
                columns: 8,
                rows: 2,
            },
            0,
        )
        .unwrap();
        terminal.write(b"ok").unwrap();
        let error = terminal.write(&[0xf0, 0x28, 0x8c, 0x28]).unwrap_err();
        assert_eq!(error.code, 2);
        assert_eq!(terminal.text(false).unwrap(), "ok");
    }

    #[test]
    fn resize_reflows_content_without_rendering() {
        let mut terminal = Terminal::new(
            Size {
                columns: 8,
                rows: 3,
            },
            2,
        )
        .unwrap();
        terminal.write(b"abcdef").unwrap();
        terminal
            .resize(Size {
                columns: 4,
                rows: 2,
            })
            .unwrap();
        assert_eq!(terminal.text(false).unwrap(), "abcdef");
        assert_eq!(terminal.cursor().unwrap().column, 2);
    }
}
