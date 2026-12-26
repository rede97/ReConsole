//! OpenConsole runs its own console client for a COM session. This keeps the
//! native console, history and VT parser on the ordinary ConDrv path. Only the
//! authenticated host can configure the client; keyboard input is always data.
mod discipline;
mod keys;
mod port;
mod pump;

pub(crate) use keys::Keys;

use reconsole_platform_windows::credential::{Secret, generate_key};
use reconsole_platform_windows::host::{AUTH_TIMEOUT, Listener, Namespace};
use reconsole_platform_windows::ipc::Stream;
use reconsole_tty::{authenticate_client, serial::Settings};
use std::env;
use std::io::{self, ErrorKind, Read};
use std::time::Instant;

const HANDOFF: &str = "RECONSOLE_SERIAL_HANDOFF";
const SCOPE: &str = "reconsole-serial";
const TIMEOUT: u32 = 2500;

pub(crate) struct Startup {
    scope: Namespace,
    name: String,
    secret: Secret,
    controller: Controller,
}

impl Startup {
    pub(crate) fn prepare(mut settings: Settings) -> io::Result<Self> {
        settings.validate()?;
        settings.port.make_ascii_uppercase();
        let scope = Namespace::current(SCOPE)?;
        let pid = std::process::id();
        let name = pid.to_string();
        let secret = generate_key()?;
        let pipe = Listener::new(scope.session(&name, Some(&secret))?, "ctl")?;
        // Core restricts handle inheritance to the three console handles.
        // Use an independent single-use capability, never the SDK credential.
        // SAFETY: on Windows environment changes are synchronized. This host
        // starts exactly one child, validated as our own image before prepare.
        unsafe { env::set_var(HANDOFF, serde_json::to_string(&(pid, &*secret))?) };
        Ok(Self {
            scope,
            name,
            secret,
            controller: Controller { pipe, settings },
        })
    }

    pub(crate) fn connect(self) -> io::Result<Controller> {
        // SAFETY: Windows only; CreateProcess has already copied the environment.
        unsafe { env::remove_var(HANDOFF) };
        let session = self.scope.session(&self.name, Some(&self.secret))?;
        let controller = self.controller;
        controller.pipe.connect(session, None, TIMEOUT)?;
        controller.send(Some(&controller.settings))?;
        Ok(controller)
    }
}

pub(crate) struct Controller {
    pipe: Listener,
    pub(crate) settings: Settings,
}

impl Controller {
    // Single outstanding request. A missing acknowledgement is fatal: never
    // confuse an old reply with the outcome of a later settings change.
    fn send(&self, settings: Option<&Settings>) -> io::Result<()> {
        let mut frame = [0; 256];
        if let Some(settings) = settings {
            let mut payload = &mut frame[1..];
            serde_json::to_writer(&mut payload, settings)?;
            frame[0] = (255 - payload.len()) as u8;
        }
        let mut ack = [0];
        let result = self
            .pipe
            .write_all(&frame[..=frame[0] as usize], TIMEOUT)
            .and_then(|()| self.pipe.read(&mut ack, TIMEOUT));
        if !matches!(result, Ok(1)) {
            self.pipe.disconnect();
            return Err(ErrorKind::BrokenPipe.into());
        }
        if ack[0] == 0 {
            return Err(io::Error::other("serial driver rejected configuration"));
        }
        Ok(())
    }

    pub(crate) fn configure(&mut self, mut next: Settings) -> io::Result<()> {
        next.port.make_ascii_uppercase();
        if self.settings.port != next.port {
            return Err(ErrorKind::InvalidInput.into());
        }
        if next != self.settings {
            self.send(Some(&next))?;
            self.settings = next;
        }
        Ok(())
    }

    pub(crate) fn stop(&self) {
        // Give the COM owner a chance to park RTS before ConDrv teardown.
        let _ = self.send(None);
    }
}

fn receive(stream: &Stream) -> io::Result<Option<Settings>> {
    let mut size = [0];
    if stream.read_for(&mut size, u32::MAX)? == 0 || size[0] == 0 {
        return Ok(None);
    }
    let mut bytes = [0; 255];
    let payload = &mut bytes[..size[0] as usize];
    stream
        .deadline(Instant::now() + AUTH_TIMEOUT)
        .read_exact(payload)?;
    let settings: Settings = serde_json::from_slice(payload)?;
    settings.validate()?;
    Ok(Some(settings))
}

pub(crate) fn client() -> io::Result<()> {
    let handoff = env::var(HANDOFF).map_err(|_| ErrorKind::PermissionDenied)?;
    // SAFETY: Windows only. Never propagate the one-time capability.
    unsafe { env::remove_var(HANDOFF) };
    let (pid, bytes): (u32, [u8; 32]) = serde_json::from_str(&handoff)?;
    let scope = Namespace::current(SCOPE)?;
    let path = scope.pipe_name(&pid.to_string(), "ctl")?;
    let deadline = Instant::now() + AUTH_TIMEOUT;
    let (stream, _host) = scope
        .identity()
        .open_host_process(&path, Some(pid), deadline)?;
    authenticate_client(
        &mut stream.deadline(deadline),
        path.to_bytes(),
        pid,
        std::process::id(),
        &bytes,
    )?;
    let initial = receive(&stream)?.ok_or(ErrorKind::UnexpectedEof)?;
    pump::run(initial, stream)
}
