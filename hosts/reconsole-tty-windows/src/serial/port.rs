use reconsole_platform_windows::ipc::check;
use reconsole_tty::serial::{Flow, Parity, Settings};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use windows_sys::Win32::Devices::Communication::*;
use windows_sys::Win32::Foundation::ERROR_SEM_TIMEOUT;

// Win32 DCB bitfields. Use one complete DCB per change: setters that clear
// fDtrControl can pair a falling DTR with asserted RTS and reset an ESP32.
const BINARY: u32 = 1;
const PARITY: u32 = 1 << 1;
const CTS: u32 = 1 << 2;
const DTR_ENABLE: u32 = 1 << 4;
const XON_XOFF: u32 = (1 << 8) | (1 << 9);
const RTS_HANDSHAKE: u32 = 2 << 12;

fn parameters(state: &mut DCB, s: &Settings) {
    state.BaudRate = s.baud;
    state.ByteSize = s.bits;
    state.StopBits = if s.stops == 2 {
        TWOSTOPBITS
    } else {
        ONESTOPBIT
    };
    state.Parity = match s.parity {
        Parity::None => NOPARITY,
        Parity::Odd => ODDPARITY,
        Parity::Even => EVENPARITY,
    };
    // Do not inherit another program's DSR gating, null filtering, software
    // flow, forced RTS or abort-on-error setting from the port's saved DCB.
    state._bitfield = BINARY | DTR_ENABLE;
    if s.parity != Parity::None {
        state._bitfield |= PARITY;
    }
    state.XonChar = 0x11;
    state.XoffChar = 0x13;
    match s.flow {
        Flow::None => {}
        Flow::Hardware => state._bitfield |= CTS | RTS_HANDSHAKE,
        Flow::Software => {
            state._bitfield |= XON_XOFF;
            state.XonLim = 128;
            state.XoffLim = 128;
        }
    }
}

pub(super) struct Port {
    file: File,
    state: DCB,
}

impl Port {
    pub(super) fn open(settings: &Settings) -> io::Result<Self> {
        // The control decoder allows COM1..COM65535 only, never arbitrary paths.
        let file = File::options()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(format!(r"\\.\{}", settings.port))?;
        let handle = file.as_raw_handle();
        let mut state = DCB {
            DCBlength: size_of::<DCB>() as u32,
            ..DCB::default()
        };
        let timeouts = COMMTIMEOUTS {
            ReadIntervalTimeout: u32::MAX,
            WriteTotalTimeoutConstant: 20,
            ..COMMTIMEOUTS::default()
        };
        // SAFETY: file exclusively owns handle and these synchronous calls
        // finish using the provided structures before they return.
        unsafe {
            check(GetCommState(handle, &mut state))?;
            check(SetCommTimeouts(handle, &timeouts))?;
        }
        parameters(&mut state, settings);
        if settings.flow == Flow::Hardware {
            // Assert DTR *before* the driver may assert RTS. Never drive RTS
            // manually while the driver owns it, even on a baud change.
            let mut idle = state;
            idle._bitfield &= !(RTS_HANDSHAKE | CTS);
            check(unsafe { SetCommState(handle, &idle) })?;
        }
        check(unsafe { SetCommState(handle, &state) })?;
        Ok(Self { file, state })
    }

    pub(super) fn configure(&mut self, settings: &Settings) -> io::Result<()> {
        let mut next = self.state;
        parameters(&mut next, settings);
        check(unsafe { SetCommState(self.file.as_raw_handle(), &next) })?;
        self.state = next;
        Ok(())
    }

    // Bound synchronous writes and retain the unsent suffix on CTS/XOFF.
    // ClearCommError also probes for removal of an otherwise idle USB port.
    pub(super) fn poll(&mut self, tx: &mut VecDeque<u8>, rx: &mut [u8]) -> io::Result<usize> {
        if !tx.is_empty() {
            let data = tx.as_slices().0;
            match self.file.write(&data[..data.len().min(4096)]) {
                Ok(n) => {
                    tx.drain(..n);
                }
                Err(e)
                    if e.kind() == io::ErrorKind::TimedOut
                        || e.raw_os_error() == Some(ERROR_SEM_TIMEOUT as i32) => {}
                Err(e) => return Err(e),
            }
        }
        let mut stat = COMSTAT::default();
        let mut errors = 0;
        check(unsafe { ClearCommError(self.file.as_raw_handle(), &mut errors, &mut stat) })?;
        if stat.cbInQue == 0 {
            return Ok(0);
        }
        self.file.read(rx)
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        if self.state._bitfield & RTS_HANDSHAKE != 0 {
            // Transfer RTS back to idle low, retaining DTR until CloseHandle.
            self.state._bitfield &= !(RTS_HANDSHAKE | CTS);
            unsafe { SetCommState(self.file.as_raw_handle(), &self.state) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_flow_transitions_do_not_inherit_handshake_or_drop_dtr() {
        let mut state = DCB {
            _bitfield: u32::MAX,
            ..DCB::default()
        };
        let mut settings = Settings::default();
        for (flow, rts, cts, software) in [
            (Flow::Hardware, 2, true, false),
            (Flow::Hardware, 2, true, false),
            (Flow::Software, 0, false, true),
            (Flow::None, 0, false, false),
        ] {
            settings.baud *= 2;
            settings.flow = flow;
            parameters(&mut state, &settings);
            assert_eq!(state.BaudRate, settings.baud);
            assert_eq!((state._bitfield >> 4) & 3, 1);
            assert_eq!((state._bitfield >> 12) & 3, rts);
            assert_eq!(state._bitfield & 4 != 0, cts);
            assert_eq!((state._bitfield >> 8) & 3, if software { 3 } else { 0 });
            assert_eq!((state.XonChar, state.XoffChar), (0x11, 0x13));
        }
    }
}
