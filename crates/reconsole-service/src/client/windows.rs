use super::Size;
use crate::invalid;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::{Console::*, SystemInformation::GetSystemDirectoryW};

pub(super) const DEFAULT_REMOTE: &str = "reconsole.exe";

pub(super) fn system_ssh() -> io::Result<PathBuf> {
    // Do not search the working directory or PATH for the local transport.
    let mut path = [0u16; 32768];
    let len = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    if len >= path.len() {
        return Err(invalid("system directory path is too long"));
    }
    Ok(PathBuf::from(OsString::from_wide(&path[..len])).join(r"OpenSSH\ssh.exe"))
}

// Only the service transport needs the leading zero input tag. A redirected
// stream is binary: 0x1d is a detach hotkey only on an interactive console.
pub(crate) fn local_input(framed: bool, send: impl Fn(&[u8]) -> io::Result<()>) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let prefix = usize::from(framed);
    if input.is_terminal() {
        return console_input(input.as_raw_handle(), prefix, send);
    }
    let mut frame = [0u8; 16384];
    loop {
        let n = input.read(&mut frame[prefix..])?;
        if n == 0 {
            return Ok(());
        }
        send(&frame[..prefix + n])?;
    }
}

fn console_input(
    handle: HANDLE,
    prefix: usize,
    send: impl Fn(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    // ReadConsoleW preserves Ctrl+Z and avoids changing the shared console code page.
    let mut chars = [0u16; 2048];
    let mut pending = 0;
    let mut frame = String::with_capacity(prefix + 3 * chars.len());
    if prefix != 0 {
        frame.push('\0');
    }
    loop {
        let mut count = 0;
        let buffer = &mut chars[pending..];
        if unsafe {
            ReadConsoleW(
                handle,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut count,
                std::ptr::null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if count == 0 {
            return Ok(());
        }
        let n = pending + count as usize;
        pending = usize::from((0xd800..=0xdbff).contains(&chars[n - 1]));
        frame.truncate(prefix);
        let mut detach = false;
        for ch in char::decode_utf16(chars[..n - pending].iter().copied()) {
            if ch == Ok('\x1d') {
                detach = true;
                break;
            }
            frame.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
        }
        if frame.len() > prefix {
            send(frame.as_bytes())?;
        }
        if detach {
            return Ok(());
        }
        if pending != 0 {
            chars[0] = chars[n - 1];
        }
    }
}

pub(crate) fn copy_output(mut read: impl FnMut(&mut [u8]) -> io::Result<usize>) -> io::Result<()> {
    let stdout = io::stdout();
    let console = stdout.is_terminal();
    let mut buffer = [0u8; 32768];
    let mut pending = 0;
    loop {
        let count = read(&mut buffer[pending..])?;
        // An input error can restore console modes before this read completes.
        // Never hold the stdout lock while waiting for a remote peer.
        let mut out = stdout.lock();
        if count == 0 {
            if pending != 0 {
                out.write_all("\u{fffd}".as_bytes())?;
            }
            return out.flush();
        }
        let n = count + pending;
        if console {
            // Rust's Windows console writer takes UTF-8. VT reads can split a code point.
            let mut bytes = &buffer[..n];
            pending = loop {
                let Err(error) = str::from_utf8(bytes) else {
                    out.write_all(bytes)?;
                    break 0;
                };
                let (valid, rest) = bytes.split_at(error.valid_up_to());
                out.write_all(valid)?;
                let Some(skip) = error.error_len() else {
                    break rest.len();
                };
                out.write_all("\u{fffd}".as_bytes())?;
                bytes = &rest[skip..];
            };
            buffer.copy_within(n - pending..n, 0);
        } else {
            out.write_all(&buffer[..n])?;
        }
        out.flush()?;
    }
}

pub(crate) fn console_size() -> Option<Size> {
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    if unsafe { GetConsoleScreenBufferInfo(io::stdout().as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    let window = info.srWindow;
    let cols = i32::from(window.Right) - i32::from(window.Left) + 1;
    let rows = i32::from(window.Bottom) - i32::from(window.Top) + 1;
    Some((cols.clamp(2, 500) as u16, rows.clamp(2, 300) as u16))
}

pub(super) struct ConsoleMode(HANDLE, u32);

impl ConsoleMode {
    pub(super) fn input() -> io::Result<Option<Self>> {
        Self::set(io::stdin().as_raw_handle(), |mode| {
            (mode | ENABLE_EXTENDED_FLAGS | ENABLE_VIRTUAL_TERMINAL_INPUT)
                & !(ENABLE_ECHO_INPUT
                    | ENABLE_LINE_INPUT
                    | ENABLE_PROCESSED_INPUT
                    | ENABLE_WINDOW_INPUT
                    | ENABLE_MOUSE_INPUT
                    | ENABLE_QUICK_EDIT_MODE)
        })
    }

    pub(super) fn output() -> io::Result<Option<Self>> {
        Self::set(io::stdout().as_raw_handle(), |mode| {
            mode | ENABLE_PROCESSED_OUTPUT
                | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                | DISABLE_NEWLINE_AUTO_RETURN
        })
    }

    fn set(handle: HANDLE, transform: impl FnOnce(u32) -> u32) -> io::Result<Option<Self>> {
        let mut mode = 0;
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return Ok(None);
        }
        if unsafe { SetConsoleMode(handle, transform(mode)) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(Self(handle, mode)))
    }
}

impl Drop for ConsoleMode {
    fn drop(&mut self) {
        unsafe { SetConsoleMode(self.0, self.1) };
    }
}
