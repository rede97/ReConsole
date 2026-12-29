//! Profile edits send the exact snapshot read from the selected service.
use crate::cli::LaunchMode;
use crate::{invalid, working_directory};
use clap::{Args, Subcommand};
use reconsole::Profile;
use reconsole::serial::{self, Enter, Flow, Input, Mode, Newline, Parity, Settings};
use serde_json::{Value, json};
use std::io;
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum Action {
    /// List the user's templates for this service
    List,
    /// Add a shell command or a device-independent serial template
    Add(Template),
    /// Replace the template for an existing alias
    Update(Template),
    /// Rename an alias without changing its settings
    Rename { alias: String, new_alias: String },
    /// Delete a template, leaving running sessions and history unchanged
    Rm { alias: String },
    /// Launch a fresh session from the current template (-d or -it)
    Run {
        #[command(flatten)]
        mode: LaunchMode,
        alias: String,
        /// Working directory for a shell (absolute on a remote host)
        #[arg(short = 'w', long, conflicts_with = "port")]
        cwd: Option<PathBuf>,
        /// COM device on the Windows host, required for a serial template
        #[arg(long)]
        port: Option<String>,
        /// Override the service scrollback budget in bytes, KiB or MiB
        #[arg(long, value_parser = crate::cli::history)]
        history: Option<String>,
    },
}

#[derive(Args)]
pub struct Template {
    alias: String,
    /// Save serial settings rather than a program. Choose the device at launch.
    #[arg(long)]
    serial: bool,
    #[arg(long, requires = "serial")]
    baud: Option<u32>,
    /// Starting preset (default term). Text overrides imply --vt off.
    #[arg(long, requires = "serial", value_parser = ["term", "log", "at"])]
    mode: Option<String>,
    /// Forward immediately, also echo locally, or edit a whole line locally
    #[arg(long, requires = "serial", value_parser = ["direct", "echo", "line"])]
    input: Option<String>,
    /// Terminator sent for Enter and each pasted line ending
    #[arg(long, requires = "serial", value_parser = ["cr", "lf", "crlf"])]
    enter: Option<String>,
    /// Output newline handling, independent of the Enter terminator
    #[arg(long, requires = "serial", value_parser = ["keep", "cr-in-lf", "lf-in-cr", "crlf", "lf", "cr", "strip"])]
    newline: Option<String>,
    /// Native VT owns all input and output; text options require VT off
    #[arg(long, requires = "serial", value_parser = ["on", "off"])]
    vt: Option<String>,
    #[arg(long, requires = "serial", value_parser = ["none", "software", "hardware"])]
    flow: Option<String>,
    #[arg(long, requires = "serial", value_parser = ["none", "odd", "even"])]
    parity: Option<String>,
    #[arg(long, requires = "serial")]
    bits: Option<u8>,
    #[arg(long, requires = "serial")]
    stops: Option<u8>,
    /// Program followed by its exact argument vector
    #[arg(last = true, required_unless_present = "serial", num_args = 1.., value_name = "PROGRAM",
          conflicts_with_all = ["serial", "baud", "mode", "input", "enter", "newline", "vt", "flow", "parity", "bits", "stops"])]
    command: Vec<String>,
}

impl Template {
    fn text_options(&self) -> bool {
        self.input.is_some() || self.enter.is_some() || self.newline.is_some()
    }

    pub(super) fn vt_conflict(&self) -> bool {
        self.vt.as_deref() == Some("on") && self.text_options()
    }

    fn mode(&self) -> Mode {
        let base = match self.mode.as_deref() {
            Some("at") => Mode::AT,
            Some("log") => Mode::LOG,
            _ => Mode::TERM,
        };
        if self.vt.as_deref() == Some("on")
            || (self.vt.is_none() && base.vt && !self.text_options())
        {
            return Mode::TERM;
        }
        Mode {
            input: match self.input.as_deref() {
                Some("direct") => Input::Direct,
                Some("echo") => Input::Echo,
                Some("line") => Input::Line,
                _ => base.input,
            },
            enter: match self.enter.as_deref() {
                Some("cr") => Enter::Cr,
                Some("lf") => Enter::Lf,
                Some("crlf") => Enter::CrLf,
                _ => base.enter,
            },
            newline: match self.newline.as_deref() {
                Some("keep") => Newline::Keep,
                Some("cr-in-lf") => Newline::CrInLf,
                Some("lf-in-cr") => Newline::LfInCr,
                Some("crlf") => Newline::CrLf,
                Some("lf") => Newline::Lf,
                Some("cr") => Newline::Cr,
                Some("strip") => Newline::Strip,
                _ => base.newline,
            },
            vt: false,
        }
    }

    fn value(&self) -> io::Result<Value> {
        if !self.serial {
            return Ok(json!({"name":self.alias,"command":self.command}));
        }
        let defaults = Settings::default();
        let settings = Settings {
            baud: self.baud.unwrap_or(defaults.baud),
            bits: self.bits.unwrap_or(defaults.bits),
            stops: self.stops.unwrap_or(defaults.stops),
            mode: self.mode(),
            flow: match self.flow.as_deref() {
                Some("hardware") => Flow::Hardware,
                Some("software") => Flow::Software,
                _ => Flow::None,
            },
            parity: match self.parity.as_deref() {
                Some("odd") => Parity::Odd,
                Some("even") => Parity::Even,
                _ => Parity::None,
            },
            ..defaults
        };
        Ok(json!({"name":self.alias,"command":serial::profile_command(&settings)?}))
    }
}

pub fn request(
    action: Option<&Action>,
    remote: bool,
    call: impl FnOnce(Value) -> io::Result<Value>,
) -> io::Result<Value> {
    let original = |alias: &str| -> io::Result<Profile> {
        let profiles: Vec<Profile> = serde_json::from_value(call(json!({"op":"profile.list"}))?)?;
        profiles
            .into_iter()
            .find(|p| p.matches(alias))
            .ok_or_else(|| invalid("profile not found"))
    };
    Ok(match action {
        None | Some(Action::List) => json!({"op":"profile.list"}),
        Some(Action::Add(template)) => json!({"op":"profile.create","profile":template.value()?}),
        Some(Action::Update(template)) => json!({
            "op":"profile.update", "old":original(&template.alias)?, "profile":template.value()?
        }),
        Some(Action::Rename { alias, new_alias }) => {
            let old = original(alias)?;
            json!({"op":"profile.update", "old":old, "profile":{"name":new_alias,"command":old.command}})
        }
        Some(Action::Rm { alias }) => json!({"op":"profile.remove","old":original(alias)?}),
        Some(Action::Run {
            mode,
            alias,
            cwd,
            port,
            history,
        }) => {
            let op = if mode.detach {
                "profile.start"
            } else {
                "profile.run"
            };
            let mut req = json!({"op":op, "alias":alias});
            crate::launch_budget(&mut req, history.as_deref());
            if let Some(port) = port {
                req["port"] = json!(port);
            } else {
                req["cwd"] = working_directory(cwd.as_deref(), remote)?;
            }
            req
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser;

    #[test]
    fn vt_excludes_text_options_and_restores_terminal_instead_of_mixing_modes() {
        let parse = |options: &[&str]| {
            let base = ["reconsole", "profile", "add", "Board", "--serial"];
            let cli = Cli::try_parse_from(base.into_iter().chain(options.iter().copied())).unwrap();
            cli.validate()?;
            let Command::Profile {
                action: Some(Action::Add(template)),
            } = cli.command
            else {
                panic!("expected profile add");
            };
            Ok::<_, clap::Error>(template.mode())
        };
        for (option, value) in [
            ("--input", "line"),
            ("--enter", "lf"),
            ("--newline", "strip"),
        ] {
            assert!(parse(&["--vt", "on", option, value]).is_err());
            assert!(!parse(&[option, value]).unwrap().vt);
        }
        assert_eq!(parse(&["--mode", "at", "--vt", "on"]).unwrap(), Mode::TERM);
        assert_eq!(
            parse(&["--vt", "off", "--enter", "lf"]).unwrap().enter,
            Enter::Lf
        );
    }

    #[test]
    fn serial_overrides_preserve_unselected_preset_and_link_fields() {
        let cli = Cli::try_parse_from([
            "reconsole",
            "profile",
            "add",
            "Board",
            "--serial",
            "--mode",
            "at",
            "--input",
            "echo",
            "--newline",
            "lf-in-cr",
            "--vt",
            "off",
            "--flow",
            "software",
        ])
        .unwrap();
        let Command::Profile {
            action: Some(Action::Add(template)),
        } = cli.command
        else {
            panic!("expected profile add");
        };
        let profile: Profile = serde_json::from_value(template.value().unwrap()).unwrap();
        let settings = serial::from_command(&profile.command).unwrap();
        assert_eq!(
            settings.mode,
            Mode {
                input: Input::Echo,
                enter: Enter::CrLf,
                newline: Newline::LfInCr,
                vt: false,
            }
        );
        assert_eq!(settings.flow, Flow::Software);
        for bad in [&["--", "cmd.exe"][..], &["--serial", "--enter", "none"]] {
            let args = ["reconsole", "profile", "update", "Board", "--vt", "off"];
            assert!(Cli::try_parse_from(args.into_iter().chain(bad.iter().copied())).is_err());
        }
    }
}
