use clap::builder::NonEmptyStringValueParser;
use clap::builder::styling::{AnsiColor, Styles};
use clap::{Args, CommandFactory, Parser, Subcommand, error::ErrorKind};
use reconsole_protocol::valid_name;
use std::path::PathBuf;

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Cyan.on_default().bold())
    .usage(AnsiColor::Cyan.on_default().bold())
    .literal(AnsiColor::Green.on_default().bold());

#[derive(Parser)]
#[command(name = "reconsole", version, styles = STYLES,
    about = "Run interactive programs in the background and reconnect to the same session.",
    after_help = "Quick start:\n  reconsole service start\n  reconsole start work -- cmd.exe /d /q\n  reconsole attach work\n  reconsole dashboard\n\nPress Ctrl+] to detach without stopping the program. Try 'reconsole help <command>'.")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Print a JSON response instead of a human-readable summary
    #[arg(long, global = true)]
    pub json: bool,

    /// Select a service instance
    #[arg(long, global = true, value_name = "NAME", default_value = "default", value_parser = name, help_heading = "Connection")]
    pub service: String,

    /// Connect via OpenSSH using a paired device
    #[arg(long, global = true, value_name = "USER@HOST", value_parser = NonEmptyStringValueParser::new(), help_heading = "Connection")]
    pub ssh: Option<String>,

    /// Device key file (created by 'pair request')
    #[arg(long, global = true, value_name = "FILE", value_parser = NonEmptyStringValueParser::new(), help_heading = "Connection")]
    pub device: Option<String>,

    /// Path to reconsole.exe on the SSH host
    #[arg(long, global = true, value_name = "EXE", value_parser = NonEmptyStringValueParser::new(), help_heading = "Connection")]
    pub remote: Option<String>,

    /// Use a local OpenSSH config file
    #[arg(long, global = true, value_name = "FILE", value_parser = NonEmptyStringValueParser::new(), help_heading = "Connection")]
    pub ssh_config: Option<String>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Start a program in a new background session
    #[command(
        after_help = "Examples:\n  reconsole start work -- cmd.exe /d /q\n  reconsole start agent --history 1MiB -- omp.exe\n\nEverything after -- goes to the program. Arguments are recorded; do not put secrets there."
    )]
    Start {
        /// Session name (1-64 letters, digits, '-' or '_')
        #[arg(value_parser = name)]
        name: String,
        /// Working directory (use an absolute path on remote hosts)
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Scrollback budget in bytes, KiB or MiB (max 64MiB; 0 disables history)
        #[arg(long, value_name = "SIZE", default_value = "0", value_parser = history)]
        history: String,
        /// Executable followed by its arguments
        #[arg(last = true, required = true, num_args = 1.., value_name = "PROGRAM")]
        command: Vec<String>,
    },
    /// List sessions and their connection state
    List,
    /// Browse live sessions and press Enter to attach
    #[command(
        after_help = "Up/Down  Select     Enter  Attach     Ctrl+]  Return     F  Alerts     Q  Quit"
    )]
    Dashboard(Scope),
    /// Connect to a session; Ctrl+] detaches without stopping it
    Attach(Session),
    /// Show the program, host and recent activity
    Info(Session),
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
    Forget(Session),
    /// Start, stop or inspect the local session manager
    #[command(
        subcommand,
        after_help = "For Windows sign-in and automatic recovery, use reconsole-login."
    )]
    Service(Service),
    /// Invite a device or request pairing
    #[command(
        after_help = "On the host:    reconsole pair --session work --control\nOn the device:  reconsole --ssh user@host --device phone.rckey pair request phone\nOn the host:    reconsole devices approve phone CHECK"
    )]
    Pair(Pair),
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
pub struct Session {
    /// Session name
    #[arg(value_parser = name)]
    pub name: String,
}

#[derive(Args)]
pub struct Scope {
    /// Limit the view to one session (required for scoped devices)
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

#[derive(Args)]
pub struct Pair {
    #[command(subcommand)]
    pub action: Option<PairAction>,
    /// Restrict the invitation to a single session
    #[arg(long, value_name = "NAME", value_parser = name)]
    pub session: Option<String>,
    /// Allow interaction and resizing in addition to viewing
    #[arg(long, conflicts_with = "manage")]
    pub control: bool,
    /// Also allow creating, stopping and forgetting sessions
    #[arg(long)]
    pub manage: bool,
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
    /// Approve a pending device using its eight-digit confirmation code
    Approve {
        #[arg(value_parser = name)]
        name: String,
        #[arg(value_parser = confirmation)]
        check: String,
    },
    /// Disconnect and revoke a device without stopping its sessions
    Revoke {
        #[arg(value_parser = name)]
        name: String,
    },
}

fn name(value: &str) -> Result<String, &'static str> {
    if !valid_name(value) {
        return Err("use 1-64 ASCII letters, digits, '-' or '_'");
    }
    Ok(value.to_ascii_lowercase())
}

fn confirmation(value: &str) -> Result<String, &'static str> {
    if value.len() != 8 || !value.bytes().all(|c| c.is_ascii_digit()) {
        return Err("enter the eight digits shown by the requesting device");
    }
    Ok(value.into())
}

fn history(value: &str) -> Result<String, &'static str> {
    crate::history::bytes(value)?;
    Ok(value.into())
}

impl Cli {
    pub fn validate(&self) -> Result<(), clap::Error> {
        use Command::*;
        // clap checks `requires` within one command before merging global
        // arguments supplied at different levels of the command tree.
        let enrolling = matches!(&self.command, Pair(options) if matches!(options.action, Some(PairAction::Request { .. })));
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
        let message = match &self.command {
            Service(_) | Bridge { .. } | Devices { .. } if self.device.is_some() => {
                "this command requires the local owner; omit --device and --ssh"
            }
            Pair(options)
                if options.action.is_some()
                    && (options.session.is_some() || options.control || options.manage) =>
            {
                "--session, --control and --manage are only for creating invitations"
            }
            Pair(_) if self.device.is_some() && !enrolling => {
                "only 'pair request' takes --device; create or cancel invitations locally"
            }
            Attach(_) | Dashboard(_) | Bridge { .. } if self.json => {
                "--json cannot be used with an interactive or binary stream"
            }
            Start { command, .. } if command[0].is_empty() => {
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
    fn start_preserves_application_flags_and_empty_arguments() {
        let cli = parse(&[
            "--service",
            "Dev",
            "start",
            "work",
            "--history",
            "1MiB",
            "--",
            "tool.exe",
            "--help",
            "--json",
            "--service",
            "different",
            "",
            "two words",
            "--",
        ])
        .unwrap();
        assert_eq!(cli.service, "dev");
        assert!(!cli.json);
        let Command::Start { command, .. } = cli.command else {
            panic!()
        };
        assert_eq!(
            command,
            [
                "tool.exe",
                "--help",
                "--json",
                "--service",
                "different",
                "",
                "two words",
                "--"
            ]
        );
        assert!(parse(&["start", "work", "tool.exe"]).is_err());
        assert!(parse(&["start", "work", "--"]).is_err());
    }

    #[test]
    fn nested_commands_require_the_correct_identity() {
        for args in [
            &["pair", "request", "phone"][..],
            &["pair", "--control", "--manage"],
            &["pair", "--session", "build", "cancel"],
            &["--device", "key", "service", "start"],
            &["--ssh", "host", "list"],
            &["list", "--remote", "C:/reconsole.exe"],
            &["--device", "key", "bridge", "dev"],
            &["dashboard", "--json"],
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
        let cli = parse(&["devices", "approve", "phone", "00002345", "--json"]).unwrap();
        assert!(cli.json);
        assert!(
            matches!(cli.command, Command::Devices { action: Some(DeviceAction::Approve { check, .. }) } if check == "00002345")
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
                parse(&["start", "a", "--history", budget, "--", "cmd.exe"]).is_ok(),
                ok
            );
        }
    }
}
