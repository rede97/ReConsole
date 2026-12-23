//! Unregistered Windows hosts. No service requests or device credentials here.
use crate::{client, invalid};
use clap::{Args, Subcommand};
use reconsole::windows::{DirectAuth, DirectHost, DirectSession};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

// The host folds pipe names but reports the original spelling in metadata.
fn name(value: &str) -> Result<String, &'static str> {
    if !reconsole::valid_name(value) {
        return Err("use 1-64 ASCII letters, digits, '-' or '_'");
    }
    Ok(value.into())
}

#[derive(Args)]
pub struct Connection {
    /// Local host namespace, independent of service registrations
    #[arg(long, value_name = "NAME", default_value = "default", value_parser = name)]
    namespace: String,
    /// Verify the Windows user alone (default) or also require a session key
    #[arg(long, value_parser = ["user", "key"])]
    auth: Option<String>,
    /// DPAPI key file (implies --auth key); start creates a new file
    #[arg(long, value_name = "PATH")]
    key_file: Option<PathBuf>,
}

impl Connection {
    fn auth(&self) -> Result<DirectAuth<'_>, &'static str> {
        match (self.auth.as_deref(), self.key_file.as_deref()) {
            (None | Some("user"), None) => Ok(DirectAuth::User),
            (None | Some("key"), Some(path)) => Ok(DirectAuth::KeyFile(path)),
            _ => Err("use --auth user without a key file, or --auth key --key-file <PATH>"),
        }
    }
}

#[derive(Args)]
pub struct Target {
    /// Local session name
    #[arg(value_parser = name)]
    name: String,
    #[command(flatten)]
    connection: Connection,
}

impl Target {
    fn open(&self) -> io::Result<DirectSession> {
        DirectSession::new(
            &self.connection.namespace,
            &self.name,
            self.connection.auth().map_err(invalid)?,
            DirectHost::Adjacent,
        )
    }
}

#[derive(Args)]
pub struct Grid {
    /// Initial columns (2-500, specify with --rows)
    #[arg(long, requires = "rows", value_parser = clap::value_parser!(u16).range(2..=500))]
    cols: Option<u16>,
    /// Initial rows (2-300, specify with --cols)
    #[arg(long, requires = "cols", value_parser = clap::value_parser!(u16).range(2..=300))]
    rows: Option<u16>,
}

impl Grid {
    fn size(&self) -> Option<(u16, u16)> {
        self.cols.zip(self.rows)
    }
}

#[derive(Subcommand)]
pub enum Action {
    /// Start a detached program (default 120x30) and print host metadata as JSON
    Start {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        grid: Grid,
        /// Scrollback budget in bytes, KiB or MiB (max 64MiB; 0 disables history)
        #[arg(long, value_name = "SIZE", default_value = "0", value_parser = reconsole::parse_history)]
        history: usize,
        /// Executable followed by its arguments
        #[arg(last = true, required = true, num_args = 1.., value_name = "PROGRAM")]
        command: Vec<OsString>,
    },
    /// Print one JSON record per accessible host in this namespace
    List(Connection),
    /// Print host metadata as JSON
    Info(Target),
    /// Export the active screen without attaching
    Snapshot {
        #[command(flatten)]
        target: Target,
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
    },
    /// Export scrolled lines or a JSON timeline without attaching
    History {
        #[command(flatten)]
        target: Target,
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
        /// Select recent whole segments by byte budget (the newest may exceed it)
        #[arg(long, value_name = "SIZE", value_parser = limit_bytes)]
        limit: Option<usize>,
    },
    /// Connect a raw terminal; press Ctrl+] to detach
    Attach {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        grid: Grid,
        /// Follow the console size or leave the host grid unchanged
        #[arg(long, default_value = "fit", value_parser = ["fit", "preserve"])]
        size_policy: String,
    },
    /// Disconnect the current client without stopping the program
    Detach(Target),
    /// Set the grid, even when no client is attached
    Resize {
        #[command(flatten)]
        target: Target,
        #[arg(value_parser = clap::value_parser!(u16).range(2..=500))]
        cols: u16,
        #[arg(value_parser = clap::value_parser!(u16).range(2..=300))]
        rows: u16,
    },
    /// Terminate the session and its programs
    Kill(Target),
}

fn limit_bytes(value: &str) -> io::Result<usize> {
    let bytes = reconsole::parse_history(value)?;
    if bytes == 0 {
        return Err(invalid("--limit must be positive"));
    }
    Ok(bytes)
}

impl Action {
    pub fn validate(&self) -> Result<(), &'static str> {
        let connection = match self {
            Self::Start { command, .. } if command[0].is_empty() => {
                return Err("provide a non-empty program name after --");
            }
            Self::Attach {
                grid, size_policy, ..
            } if size_policy == "preserve" && grid.size().is_some() => {
                return Err("--size-policy preserve cannot be combined with --cols and --rows");
            }
            Self::List(connection) => connection,
            Self::Info(target)
            | Self::Detach(target)
            | Self::Kill(target)
            | Self::Start { target, .. }
            | Self::Attach { target, .. }
            | Self::Resize { target, .. }
            | Self::History { target, .. }
            | Self::Snapshot { target, .. } => &target.connection,
        };
        connection.auth().map(drop)
    }

    pub fn run(&self) -> io::Result<()> {
        match self {
            Self::Start {
                target,
                grid,
                history,
                command,
            } => {
                let (cols, rows) = grid.size().unwrap_or((120, 30));
                let info = target.open()?.start(command, *history, cols, rows)?;
                writeln!(io::stdout(), "{info}")
            }
            Self::List(connection) => {
                let mut out = io::stdout().lock();
                DirectSession::list(
                    &connection.namespace,
                    connection.auth().map_err(invalid)?,
                    DirectHost::Adjacent,
                    |info| writeln!(out, "{info}"),
                )
            }
            Self::Info(target) => writeln!(io::stdout(), "{}", target.open()?.info()?),
            Self::Snapshot { target, format } => {
                target.open()?.snapshot(format, io::stdout().lock())
            }
            Self::History {
                target,
                format,
                limit,
            } => target.open()?.history(format, *limit, io::stdout().lock()),
            Self::Attach {
                target,
                grid,
                size_policy,
            } => {
                let window = if size_policy == "fit" {
                    client::console_size()
                } else {
                    None
                };
                let terminal = target.open()?.attach(grid.size().or(window))?;
                client::interactive(|| relay(terminal, window))
            }
            Self::Detach(target) => target.open()?.detach(),
            Self::Resize { target, cols, rows } => target.open()?.resize(*cols, *rows),
            Self::Kill(target) => target.open()?.terminate(),
        }
    }
}

fn relay(terminal: reconsole::Terminal, mut window: Option<(u16, u16)>) -> io::Result<()> {
    const INTERVAL: Duration = Duration::from_millis(120);
    let terminal = Arc::new(terminal);
    let writer = Arc::clone(&terminal);
    let input = thread::Builder::new()
        .spawn(move || client::local_input(false, |bytes| writer.input(bytes)))?;
    let mut next_resize = Instant::now() + INTERVAL;
    client::copy_output(|buf| {
        loop {
            if input.is_finished() {
                return Ok(0);
            }
            if window.is_some() && Instant::now() >= next_resize {
                next_resize = Instant::now() + INTERVAL;
                if let Some(size @ (cols, rows)) = client::console_size()
                    && window != Some(size)
                {
                    terminal.resize(cols, rows)?;
                    window = Some(size);
                }
            }
            match terminal.read(buf, INTERVAL.as_millis() as u32) {
                Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
                result => return result,
            }
        }
    })?;
    // A remote detach must finish this one-shot process even with stdin blocked.
    if input.is_finished() {
        match input
            .join()
            .map_err(|_| io::Error::other("input thread failed"))?
        {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    } else {
        Ok(())
    }
}
