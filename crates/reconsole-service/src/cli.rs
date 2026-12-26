use clap::builder::NonEmptyStringValueParser;
use clap::builder::styling::{AnsiColor, Styles};
use clap::{Args, CommandFactory, Parser, Subcommand, error::ErrorKind};
use reconsole_protocol::valid_name;
use std::path::PathBuf;

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Cyan.on_default().bold())
    .usage(AnsiColor::Cyan.on_default().bold())
    .literal(AnsiColor::Green.on_default().bold());

#[cfg(windows)]
const QUICK_START: &str = "Quick start:\n  reconsole service start\n  reconsole run -it -- cmd.exe /d /q\n  reconsole ps\n  reconsole recent\n\nPress Ctrl+] to detach, then use 'reconsole attach NAME' with the name from ps. Try 'reconsole help <command>'.";
#[cfg(target_os = "linux")]
const QUICK_START: &str = "Quick start:\n  reconsole service start\n  reconsole run -it -- /bin/sh\n  reconsole ps\n  reconsole recent\n\nPress Ctrl+] to detach, then use 'reconsole attach NAME' with the name from ps. Try 'reconsole help <command>'.";
#[cfg(windows)]
const SERVICE_HELP: &str =
    "Use luncher.exe to configure Windows sign-in or SSH cold starts. It exits after startup.";
#[cfg(target_os = "linux")]
const SERVICE_HELP: &str = "Use ssh-enable after pairing to allow an authorized SSH request to start a systemd user service.";

#[derive(Parser)]
#[command(name = "reconsole", version, styles = STYLES,
    about = "Run interactive programs in the background and reconnect to the same session.",
    after_help = QUICK_START)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Print a JSON response instead of a human-readable summary
    #[arg(long, global = true)]
    pub json: bool,

    /// Select a service instance (default: default)
    #[arg(long, global = true, value_name = "NAME", value_parser = name, help_heading = "Connection")]
    service: Option<String>,

    /// Connect via OpenSSH using a paired device
    #[arg(long, global = true, value_name = "USER@HOST", value_parser = NonEmptyStringValueParser::new(), help_heading = "Connection")]
    pub ssh: Option<String>,

    /// Device key file (created by 'pair request')
    #[arg(long, global = true, value_name = "FILE", value_parser = NonEmptyStringValueParser::new(), help_heading = "Connection")]
    pub device: Option<String>,

    /// Remote reconsole or reconsole.exe executable (name or absolute path)
    #[arg(long, global = true, value_name = "EXE", value_parser = NonEmptyStringValueParser::new(), help_heading = "Connection")]
    pub remote: Option<String>,

    /// Use a local OpenSSH config file
    #[arg(long, global = true, value_name = "FILE", value_parser = NonEmptyStringValueParser::new(), help_heading = "Connection")]
    pub ssh_config: Option<String>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Create a session in the background (-d) or attach immediately (-it)
    #[command(
        after_help = "Examples:\n  reconsole run -it -w D:/projects -- cmd.exe /d /q\n  reconsole run -d --name agent -w /home/me/projects -- /bin/sh\n\nWithout --name, each run gets a new name and its registration is removed after exit. Paired devices need unrestricted manage access for this mode.\nEverything after -- goes to the program. Even with --no-recent, session metadata includes arguments; do not put secrets there."
    )]
    Run {
        #[command(flatten)]
        mode: LaunchMode,
        /// Keep a restartable registration under this name (1-64 letters, digits, '-' or '_')
        #[arg(long, value_parser = name)]
        name: Option<String>,
        /// Do not add or update this launch in 'recent'
        #[arg(long)]
        no_recent: bool,
        /// Working directory (use an absolute path on remote hosts)
        #[arg(short = 'w', long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Scrollback budget in bytes, KiB or MiB (max 64MiB; 0 disables scrollback)
        #[arg(long, value_name = "SIZE", default_value = "0", value_parser = history)]
        history: String,
        /// Executable followed by its arguments
        #[arg(last = true, required = true, num_args = 1.., value_name = "PROGRAM")]
        command: Vec<String>,
    },
    /// Manage and launch shared shell and serial templates on the service
    #[command(
        after_help = "Examples:\n  reconsole profile add Work -- cmd.exe /d /q\n  reconsole profile run -it Work -w D:/projects\n  reconsole profile add Board --serial --baud 115200 --mode term\n  reconsole profile run -d Board --port COM5\n\nOnly the owner and unrestricted manage devices can use profiles. Never include secrets in commands."
    )]
    Profile {
        #[command(subcommand)]
        action: Option<crate::profiles::Action>,
    },
    /// List, replay or remove recent launches on the service
    #[command(
        after_help = "Use 'reconsole recent' to find an ID, then 'reconsole recent run -it ID' to launch a new session. Removing entries never stops sessions. Paired devices need unrestricted manage access."
    )]
    Recent {
        #[command(subcommand)]
        action: Option<RecentAction>,
    },
    /// Start an exited named session from its saved settings without attaching
    #[command(
        name = "start",
        visible_alias = "restart",
        after_help = "Never stops a running program. Use 'run' to create a new session, or 'open' to restart and attach. Paired devices need manage access."
    )]
    Restart(Session),
    /// List running sessions, or all registrations with -a
    Ps {
        /// Include exited and unavailable sessions
        #[arg(short, long)]
        all: bool,
        /// Print only session names, one per line
        #[arg(short, long)]
        quiet: bool,
    },
    /// List all sessions, including exited and unavailable ones
    List,
    /// Connect to a running session; Ctrl+] detaches without stopping it
    Attach(Session),
    /// Attach to a running session or restart an exited one and attach
    #[command(
        after_help = "Uses the saved launch settings. Ctrl+] detaches without stopping the program. Paired devices need manage access, even for a running session; use 'attach' with control access."
    )]
    Open(Session),
    /// Show the program, host and recent activity
    Info(Session),
    /// Show a session's full metadata as JSON
    Inspect(Session),
    /// Read the current screen without taking control
    Snapshot(Session),
    /// Stream status changes as JSON Lines; Ctrl+C stops watching
    Watch(Scope),
    /// Release the interactive connection without stopping the program
    Detach(Session),
    /// Change the terminal grid, in character cells
    Resize {
        #[arg(value_parser = name)]
        name: String,
        /// Columns (2-500)
        #[arg(value_parser = clap::value_parser!(u16).range(2..=500))]
        cols: u16,
        /// Rows (2-300)
        #[arg(value_parser = clap::value_parser!(u16).range(2..=300))]
        rows: u16,
    },
    /// Terminate a session and its programs
    Stop(Session),
    /// Remove the record and key of an exited session
    #[command(visible_alias = "rm")]
    Forget(Session),
    /// Browse server directories without opening a terminal
    #[command(
        subcommand,
        after_help = "Use an absolute server path. Paired devices need unrestricted manage access."
    )]
    Fs(FsAction),
    #[cfg(windows)]
    /// Work directly with a local Windows host, without a service or registry
    #[command(
        subcommand,
        after_help = "Examples:\n  reconsole direct start work --history 1MiB -- cmd.exe /d /q\n  reconsole direct list\n  reconsole direct attach work\n\nUse --namespace to select local hosts. Start, info and list print JSON records."
    )]
    Direct(crate::direct::Action),
    /// Start, stop or inspect the local session manager
    #[command(subcommand, after_help = SERVICE_HELP)]
    Service(Service),
    /// Pair a device to manage all current and future sessions
    #[command(
        after_help = "On the host:    reconsole pair\nOn the device:  reconsole --ssh user@host --device phone.rckey pair request phone\nOn the host:    reconsole devices approve phone FINGERPRINT\n\nShare the one-time key privately. Verify the device fingerprint and approve within 10 minutes."
    )]
    Pair {
        /// Issue an eight-digit code instead of a long key and QR code
        #[arg(long)]
        digits: bool,
        #[command(subcommand)]
        action: Option<PairAction>,
    },
    /// List, approve or revoke paired devices
    Devices {
        #[command(subcommand)]
        action: Option<DeviceAction>,
    },
    #[command(hide = true)]
    Bridge {
        #[arg(value_parser = name)]
        instance: String,
    },
}

#[derive(Args)]
pub struct LaunchMode {
    /// Run in the background without attaching
    #[arg(short, long, required_unless_present = "interactive", conflicts_with_all = ["interactive", "tty"])]
    pub detach: bool,
    /// Forward interactive input (use with -t)
    #[arg(short, long, requires = "tty")]
    interactive: bool,
    /// Connect the terminal to this window (use with -i)
    #[arg(short, long, requires = "interactive")]
    tty: bool,
}

#[derive(Subcommand)]
pub enum RecentAction {
    /// List launches, most recent first
    List,
    /// Start a new unnamed session in the background (-d) or attach immediately (-it)
    Run {
        #[command(flatten)]
        mode: LaunchMode,
        /// Launch ID shown by 'recent'
        #[arg(value_parser = identifier)]
        id: String,
    },
    /// Remove a launch without affecting sessions
    Rm {
        /// Launch ID shown by 'recent'
        #[arg(value_parser = identifier)]
        id: String,
    },
    /// Clear recent launches without affecting sessions
    Clear,
}

#[derive(Subcommand)]
pub enum FsAction {
    /// List available local drive roots or the Unix root
    Roots,
    /// Show the service user's home directory
    Home,
    /// List subdirectories of an absolute path
    Ls {
        #[arg(value_name = "DIR", value_parser = NonEmptyStringValueParser::new())]
        path: String,
        /// Maximum results per page (default: 200)
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=500))]
        limit: Option<u16>,
        /// Return names after the previous page's next value
        #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new())]
        after: Option<String>,
    },
    /// Check that a directory exists and is accessible
    Stat {
        #[arg(value_name = "DIR", value_parser = NonEmptyStringValueParser::new())]
        path: String,
    },
}

#[derive(Args)]
pub struct Session {
    /// Session name
    #[arg(value_parser = name)]
    pub name: String,
}

#[derive(Args)]
pub struct Scope {
    /// Watch one session (required for scoped devices)
    #[arg(value_parser = name)]
    pub name: Option<String>,
}

#[derive(Subcommand)]
pub enum Service {
    /// Start in the background
    Start(Access),
    /// Run in the foreground
    Run(Access),
    #[command(hide = true)]
    OnDemand,
    #[cfg(target_os = "linux")]
    /// Allow paired devices to start this manager through SSH
    SshEnable,
    #[cfg(target_os = "linux")]
    /// Disable future SSH cold starts without stopping live sessions
    SshDisable,
    #[cfg(target_os = "linux")]
    /// Show the SSH cold-start policy for this installation
    SshStatus,
    /// Show whether the manager is running and accepts SSH devices
    Status,
    /// Stop the manager, leaving hosted programs alive
    Stop,
}

#[derive(Args)]
pub struct Access {
    /// Allow paired devices to connect over SSH as the same Windows user
    #[arg(long)]
    pub allow_ssh: bool,
}

#[derive(Subcommand)]
pub enum PairAction {
    /// Invalidate the current invitation
    Cancel,
    /// Read an invitation from stdin and create a new device key file
    Request {
        #[arg(value_parser = name)]
        name: String,
    },
}

#[derive(Subcommand)]
pub enum DeviceAction {
    /// Approve all-session access after checking the requesting device's fingerprint
    Approve {
        #[arg(value_parser = name)]
        name: String,
        #[arg(value_parser = fingerprint)]
        fingerprint: String,
    },
    /// Disconnect and revoke a device without stopping its sessions
    Revoke {
        #[arg(value_parser = name)]
        name: String,
    },
}

fn identifier(value: &str) -> Result<String, &'static str> {
    if !valid_name(value) {
        return Err("use 1-64 ASCII letters, digits, '-' or '_'");
    }
    Ok(value.into())
}

fn name(value: &str) -> Result<String, &'static str> {
    let mut name = identifier(value)?;
    name.make_ascii_lowercase();
    Ok(name)
}

fn fingerprint(value: &str) -> Result<String, &'static str> {
    if !value.strip_prefix("SHA256:").is_some_and(|s| {
        s.len() == 43
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/'))
    }) {
        return Err("use the SHA256: fingerprint shown by the requesting device");
    }
    Ok(value.into())
}

pub(crate) fn history(value: &str) -> std::io::Result<String> {
    reconsole::parse_history(value)?;
    Ok(value.into())
}

impl Cli {
    pub fn service(&self) -> &str {
        self.service.as_deref().unwrap_or("default")
    }

    pub fn connection_args(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [
            ("--service", self.service.as_deref()),
            ("--ssh", self.ssh.as_deref()),
            ("--remote", self.remote.as_deref()),
            ("--ssh-config", self.ssh_config.as_deref()),
            ("--device", self.device.as_deref()),
        ]
        .into_iter()
        .filter_map(|(flag, value)| value.map(|v| (flag, v)))
    }

    pub fn validate(&self) -> Result<(), clap::Error> {
        use Command::*;
        #[cfg(windows)]
        if let Direct(action) = &self.command {
            let error = if self.service.is_some()
                || self.device.is_some()
                || self.ssh.is_some()
                || self.remote.is_some()
                || self.ssh_config.is_some()
            {
                "direct operates on local hosts only; omit service and SSH options and use --namespace"
            } else if self.json {
                "direct prints host records as JSON; use --format json for snapshot or history"
            } else if let Err(message) = action.validate() {
                message
            } else {
                return Ok(());
            };
            return Err(Self::command().error(ErrorKind::ArgumentConflict, error));
        }
        // clap checks `requires` within one command before merging global
        // arguments supplied at different levels of the command tree.
        let enrolling = matches!(
            &self.command,
            Pair {
                action: Some(PairAction::Request { .. }),
                ..
            }
        );
        if self.device.is_none() && (self.ssh.is_some() || enrolling) {
            return Err(Self::command().error(
                ErrorKind::MissingRequiredArgument,
                "use --device <FILE> for SSH or pairing; 'pair request' creates this file",
            ));
        }
        if self.ssh.is_none() && (self.remote.is_some() || self.ssh_config.is_some()) {
            return Err(Self::command().error(
                ErrorKind::MissingRequiredArgument,
                "--remote and --ssh-config require --ssh <USER@HOST>",
            ));
        }
        let stream = match &self.command {
            Attach(_) | Open(_) | Bridge { .. } => true,
            Run { mode, .. }
            | Profile {
                action: Some(crate::profiles::Action::Run { mode, .. }),
            }
            | Recent {
                action: Some(RecentAction::Run { mode, .. }),
            } => !mode.detach,
            _ => false,
        };
        let message = match &self.command {
            Profile {
                action:
                    Some(
                        crate::profiles::Action::Add(template)
                        | crate::profiles::Action::Update(template),
                    ),
            } if template.vt_conflict() => {
                "--vt on owns serial input and output; omit --input, --enter and --newline or use --vt off"
            }
            Service(_) | Bridge { .. } | Devices { .. } if self.device.is_some() => {
                "this command requires the local owner; omit --device and --ssh"
            }
            Pair {
                digits: true,
                action: Some(_),
            } => "--digits is only for creating a pairing code",
            Pair { .. } if self.device.is_some() && !enrolling => {
                "only 'pair request' takes --device; create or cancel invitations locally"
            }
            Ps { quiet: true, .. } if self.json => "--quiet prints names only; omit --json",
            _ if self.json && stream => {
                "--json cannot be used with an interactive or binary stream"
            }
            Run { command, .. } if command[0].is_empty() => {
                "provide a non-empty program name after --"
            }
            _ => return Ok(()),
        };
        Err(Self::command().error(ErrorKind::ArgumentConflict, message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let cli = Cli::try_parse_from(std::iter::once("reconsole").chain(args.iter().copied()))?;
        cli.validate()?;
        Ok(cli)
    }

    #[test]
    fn run_preserves_application_flags_and_empty_arguments() {
        let cli = parse(&[
            "--service",
            "Dev",
            "run",
            "-d",
            "--name",
            "work",
            "--history",
            "1MiB",
            "--",
            "tool.exe",
            "--help",
            "--no-recent",
            "--json",
            "--service",
            "different",
            "",
            "two words",
            "--",
        ])
        .unwrap();
        assert_eq!(cli.service(), "dev");
        assert!(!cli.json);
        let Command::Run {
            command,
            no_recent,
            name,
            ..
        } = cli.command
        else {
            panic!()
        };
        assert_eq!(name.as_deref(), Some("work"));
        assert!(!no_recent);
        assert_eq!(
            command,
            [
                "tool.exe",
                "--help",
                "--no-recent",
                "--json",
                "--service",
                "different",
                "",
                "two words",
                "--"
            ]
        );
        assert!(parse(&["run", "-d", "--name", "work", "tool.exe"]).is_err());
        assert!(parse(&["run", "-d", "--name", "work", "--"]).is_err());
    }

    #[test]
    fn profile_validation_distinguishes_shell_serial_and_attached_modes() {
        parse(&["profile", "add", "Shell A", "--", "cmd.exe", "/d", ""]).unwrap();
        parse(&["profile", "add", "Board", "--serial", "--flow", "hardware"]).unwrap();
        parse(&["profile", "run", "-it", "Board", "--port", "COM2"]).unwrap();
        for args in [
            &["profile", "add", "Missing"][..],
            &["profile", "add", "Bad", "--serial", "--", "tool"],
            &["profile", "run", "-it", "Work", "--json"],
            &["profile", "run", "-d", "Work", "-w", ".", "--port", "COM1"],
            &["profile", "update", "Bad", "--baud", "4800", "--", "tool"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn run_requires_one_mode_and_never_mixes_json_with_terminal_bytes() {
        for mode in ["-d", "-it", "-ti", "-i", "-t", "-dit"] {
            let valid = matches!(mode, "-d" | "-it" | "-ti");
            assert_eq!(parse(&["run", mode, "--", "cmd.exe"]).is_ok(), valid);
            assert_eq!(parse(&["recent", "run", mode, "Ab_1"]).is_ok(), valid);
        }
        for args in [
            &["run", "--name", "work", "--", "cmd.exe"][..],
            &["run", "-d", "--", ""],
            &["run", "-d", "--name", "bad.name", "--", "cmd.exe"],
            &["--json", "run", "-it", "--", "cmd.exe"],
            &["recent", "run", "Ab_1"],
            &["--json", "recent", "run", "-it", "Ab_1"],
            &["recent", "run", "-it", "Ab_1", "--json"],
            &["--json", "run", "-it", "--name", "work", "--", "cmd.exe"],
            &["run", "-it", "--name", "work", "--json", "--", "cmd.exe"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        parse(&["--json", "run", "-d", "--name", "work", "--", "cmd.exe"]).unwrap();
        let cli = parse(&["run", "-d", "--no-recent", "--json", "--", "cmd.exe"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Run {
                name: None,
                no_recent: true,
                ..
            }
        ));
    }

    #[test]
    fn recent_uses_opaque_ids_and_never_accepts_launch_overrides() {
        for args in [
            &["recent"][..],
            &["recent", "list", "--json"],
            &["--device", "key", "recent", "rm", "--", "-Id"],
            &["--json", "recent", "clear"],
        ] {
            parse(args).unwrap();
        }
        let cli = parse(&[
            "--ssh", "host", "recent", "run", "-d", "Ab_1", "--device", "key", "--json",
        ])
        .unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Command::Recent {
                action: Some(RecentAction::Run { id, .. }),
            } if id == "Ab_1"
        ));
        for args in [
            &["--ssh", "host", "recent"][..],
            &["recent", "rm", ""],
            &["recent", "rm", "a.b"],
            &["recent", "run", "-d"],
            &["recent", "run", "-d", "id", "--name", "work"],
            &["recent", "run", "-d", "id", "-w", "/"],
            &["recent", "run", "-d", "id", "--", "other.exe"],
            &["recent", "clear", "id"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn reopening_uses_only_the_registered_name_and_open_owns_stdout() {
        for op in ["start", "restart", "open"] {
            assert!(parse(&[op, "work", "--", "other.exe"]).is_err());
            assert!(parse(&[op, "work", "--cwd", "D:/"]).is_err());
            assert!(parse(&[op, "bad.name"]).is_err());
            assert!(parse(&["--ssh", "host", op, "work"]).is_err());
            parse(&["--ssh", "host", "--device", "key", op, "work"]).unwrap();
        }
        assert!(parse(&["open", "work", "--json"]).is_err());
        let cli = parse(&["--json", "restart", "Work"]).unwrap();
        assert!(matches!(cli.command, Command::Restart(s) if s.name == "work"));
    }

    #[test]
    fn server_paths_are_not_resolved_relative_to_the_client() {
        for path in ["/srv/my project", r"D:\my project"] {
            let args = ["--ssh", "server", "--device", "me.key"];
            let fs = parse(&[&args[..], &["fs", "ls", path, "--limit", "500"]].concat()).unwrap();
            assert!(
                matches!(fs.command, Command::Fs(FsAction::Ls { path: p, limit: Some(500), .. }) if p == path)
            );
            for flag in ["-w", "--cwd"] {
                let run = parse(
                    &[
                        &args[..],
                        &["run", "-d", "--name", "dev", flag, path, "--", "sh"],
                    ]
                    .concat(),
                )
                .unwrap();
                assert!(
                    matches!(run.command, Command::Run { cwd: Some(p), .. } if p.as_os_str() == path)
                );
            }
        }
        for limit in ["0", "501"] {
            assert!(parse(&["fs", "ls", "/", "--limit", limit]).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn direct_rejects_manager_routes_and_inconsistent_options() {
        for args in [
            &["--service", "default", "direct", "list"][..],
            &["direct", "info", "work", "--device", "phone"],
            &["--ssh", "host", "direct", "list", "--device", "phone"],
            &["direct", "list", "--ssh-config", "config"],
            &["direct", "list", "--remote", "reconsole.exe"],
            &["direct", "attach", "work", "--json"],
            &["direct", "list", "--namespace", "bad.name"],
            &["direct", "list", "--auth", "key"],
            &[
                "direct",
                "info",
                "work",
                "--auth",
                "user",
                "--key-file",
                "key",
            ],
            &["direct", "attach", "work", "--auth", "other"],
            &["direct", "list", "--namespace", "one", "--namespace", "two"],
            &["direct", "start", "work", "--cols", "80", "--", "cmd.exe"],
            &[
                "direct",
                "start",
                "work",
                "--history",
                "65MiB",
                "--",
                "cmd.exe",
            ],
            &["direct", "start", "work", "--", ""],
            &["direct", "start", "work", "cmd.exe"],
            &[
                "direct",
                "attach",
                "work",
                "--size-policy",
                "preserve",
                "--cols",
                "80",
                "--rows",
                "25",
            ],
            &["direct", "attach", "work", "--size-policy", "unknown"],
            &["direct", "resize", "work", "80", "301"],
            &["direct", "history", "work", "--limit", "0"],
            &["direct", "snapshot", "work", "--limit", "8KiB"],
            &["direct", "history", "work", "--format", "lines"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn direct_accepts_local_commands_and_forwards_program_arguments() {
        for args in [
            &["direct", "list", "--namespace", "mine", "--key-file", "key"][..],
            &["direct", "info", "work", "--auth", "user"],
            &["direct", "attach", "work", "--size-policy", "preserve"],
            &["direct", "attach", "work", "--rows", "24", "--cols", "80"],
            &[
                "direct",
                "resize",
                "work",
                "--namespace",
                "my",
                "--key-file",
                "file",
                "80",
                "24",
            ],
            &[
                "direct", "history", "work", "--format", "json", "--limit", "1KiB",
            ],
            &["direct", "snapshot", "work", "--format", "text"],
            &["direct", "detach", "work"],
            &[
                "direct",
                "kill",
                "work",
                "--key-file",
                "file",
                "--auth",
                "key",
            ],
        ] {
            parse(args).unwrap();
        }
        let cli = parse(&[
            "direct",
            "start",
            "work",
            "--history",
            "2KiB",
            "--",
            "tool.exe",
            "--namespace",
            "mine",
            "--auth",
            "user",
            "--ssh",
            "host",
            "--json",
            "",
            "--",
        ])
        .unwrap();
        let Command::Direct(crate::direct::Action::Start {
            command, history, ..
        }) = cli.command
        else {
            panic!()
        };
        assert_eq!(history, 2048);
        assert_eq!(
            command,
            [
                "tool.exe",
                "--namespace",
                "mine",
                "--auth",
                "user",
                "--ssh",
                "host",
                "--json",
                "",
                "--"
            ]
            .map(std::ffi::OsString::from)
        );
    }

    #[test]
    fn nested_commands_require_the_correct_identity() {
        for args in [
            &["pair", "request", "phone"][..],
            &["pair", "--control"],
            &["pair", "--manage"],
            &["pair", "--session", "build"],
            &["pair", "--digits", "cancel"],
            &["devices", "approve", "phone", "00002345"],
            &["--device", "key", "service", "start"],
            &["--ssh", "host", "list"],
            &["list", "--remote", "C:/reconsole.exe"],
            &["--device", "key", "bridge", "dev"],
            &["ps", "-q", "--json"],
            &["--json", "ps", "-aq"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        for args in [
            ["--device", "key", "pair", "request", "phone"],
            ["pair", "request", "phone", "--device", "key"],
        ] {
            let cli = parse(&args).unwrap();
            assert_eq!(cli.device.as_deref(), Some("key"));
        }
        let remote = parse(&[
            "--ssh",
            "user@host",
            "pair",
            "request",
            "phone",
            "--device",
            "key",
            "--ssh-config",
            "ssh.conf",
        ])
        .unwrap();
        assert_eq!(remote.ssh.as_deref(), Some("user@host"));
        assert_eq!(remote.ssh_config.as_deref(), Some("ssh.conf"));
        let expected = reconsole_protocol::device::fingerprint(&[7; 32]);
        let cli = parse(&["devices", "approve", "phone", &expected, "--json"]).unwrap();
        assert!(cli.json);
        assert!(
            matches!(cli.command, Command::Devices { action: Some(DeviceAction::Approve { fingerprint, .. }) } if fingerprint == expected)
        );
    }

    #[test]
    fn validate_grid_and_history_before_connecting() {
        for (cols, rows, ok) in [
            ("2", "2", true),
            ("500", "300", true),
            ("1", "30", false),
            ("80", "301", false),
        ] {
            assert_eq!(parse(&["resize", "a", cols, rows]).is_ok(), ok);
        }
        for (budget, ok) in [
            ("0", true),
            ("64mib", true),
            ("65536KiB", true),
            ("67108865B", false),
            ("MiB", false),
            ("4MB", false),
        ] {
            assert_eq!(
                parse(&[
                    "run",
                    "-d",
                    "--name",
                    "a",
                    "--history",
                    budget,
                    "--",
                    "cmd.exe"
                ])
                .is_ok(),
                ok
            );
        }
    }
}
