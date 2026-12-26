//! Human-readable CLI responses. Stream commands own stdout themselves.
use crate::cli::{Cli, Command, DeviceAction, PairAction, RecentAction, Service as ServiceAction};
use crate::profiles::Action as ProfileAction;
use serde_json::Value;
use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};

// Metadata can come from another machine. Don't interpret it as terminal input.
fn text(value: &Value) -> Cow<'_, str> {
    let s = value.as_str().unwrap_or("-");
    if s.contains(char::is_control) {
        Cow::Owned(s.replace(char::is_control, " "))
    } else {
        Cow::Borrowed(s)
    }
}

fn bytes(n: u64) -> String {
    for (unit, shift) in [
        ("EiB", 60),
        ("PiB", 50),
        ("TiB", 40),
        ("GiB", 30),
        ("MiB", 20),
        ("KiB", 10),
    ] {
        if n >= 1 << shift {
            return format!("{:.1}{unit}", n as f64 / (1u64 << shift) as f64);
        }
    }
    format!("{n}B")
}

fn activity(host: &Value) -> (&'static str, Option<u64>) {
    let hint = &host["telemetry"]["activity"];
    let kind = match hint["kind"].as_str() {
        Some("idle") => "idle",
        Some("progress") => "progress",
        Some("busy") => "busy",
        Some("error") => "error",
        Some("paused") => "paused",
        Some("success") => "success",
        Some("failure") => "failure",
        Some("finished") => "finished",
        _ if host.is_object() => "n/a",
        _ => "-",
    };
    (kind, hint["percent"].as_u64().filter(|n| *n <= 100))
}

fn write_activity(out: &mut impl Write, host: &Value) -> io::Result<()> {
    let (kind, percent) = activity(host);
    write!(out, "{kind}")?;
    if let Some(value) = percent {
        write!(out, " {value}%")?;
    }
    writeln!(out)
}

fn list(out: &mut impl Write, result: &Value) -> io::Result<()> {
    let sessions = result.as_array().ok_or(io::ErrorKind::InvalidData)?;
    if sessions.is_empty() {
        let shell = if cfg!(windows) {
            "cmd.exe /d /q"
        } else {
            "/bin/sh"
        };
        return writeln!(
            out,
            "No sessions. Create one with: reconsole run -it -- {shell}"
        );
    }
    let width = sessions
        .iter()
        .map(|s| text(&s["name"]).len())
        .max()
        .unwrap()
        .max(7);
    writeln!(
        out,
        "{:<width$}  {:<11}  {:>7}  {:>8}  ACTIVITY",
        "SESSION", "CONNECTION", "PID", "SIZE"
    )?;
    for session in sessions {
        let host = &session["host"];
        write!(
            out,
            "{:<width$}  {:<11}  ",
            text(&session["name"]),
            text(&session["status"])
        )?;
        if let (Some(pid), Some(cols), Some(rows)) = (
            host["pid"].as_u64(),
            host["cols"].as_u64(),
            host["rows"].as_u64(),
        ) {
            write!(out, "{pid:>7}  {:>8}  ", format!("{cols}x{rows}"))?;
        } else {
            write!(out, "{:>7}  {:>8}  ", "-", "-")?;
        }
        write_activity(out, host)?;
    }
    Ok(())
}

fn profiles(out: &mut impl Write, result: &Value) -> io::Result<()> {
    let entries = result.as_array().ok_or(io::ErrorKind::InvalidData)?;
    if entries.is_empty() {
        return writeln!(out, "No profiles.");
    }
    for entry in entries {
        use serde::Deserialize;
        let profile = reconsole::Profile::deserialize(entry)?;
        write!(out, "{}", text(&entry["name"]))?;
        if let Some(s) = reconsole::serial::from_command(&profile.command) {
            writeln!(
                out,
                "  Serial: {} baud, {} bits, {:?} parity, {} stop, {}, {:?} flow",
                s.baud, s.bits, s.parity, s.stops, s.mode, s.flow
            )?;
        } else {
            for arg in profile.command {
                write!(out, " {arg:?}")?;
            }
            writeln!(out)?;
        }
    }
    Ok(())
}

fn recent(out: &mut impl Write, result: &Value) -> io::Result<()> {
    let launches = result.as_array().ok_or(io::ErrorKind::InvalidData)?;
    if launches.is_empty() {
        return writeln!(out, "No recent launches.");
    }
    for launch in launches {
        let command = launch["command"]
            .as_array()
            .ok_or(io::ErrorKind::InvalidData)?;
        write!(out, "{}", text(&launch["id"]))?;
        for arg in command {
            // Quote argument boundaries and escape terminal controls, including C1.
            write!(
                out,
                " {:?}",
                arg.as_str().ok_or(io::ErrorKind::InvalidData)?
            )?;
        }
        writeln!(out, "\n  Directory: {}", text(&launch["cwd"]))?;
    }
    Ok(())
}

fn info(out: &mut impl Write, session: &Value) -> io::Result<()> {
    writeln!(
        out,
        "Session      {} ({})",
        text(&session["name"]),
        text(&session["status"])
    )?;
    writeln!(out, "Program      {}", text(&session["command"][0]))?;
    writeln!(out, "Directory    {}", text(&session["cwd"]))?;
    if let Some(error) = session.get("error") {
        writeln!(out, "Error        {}", text(error))?;
    }
    let host = &session["host"];
    if host.is_null() {
        return Ok(());
    }
    writeln!(
        out,
        "Host         PID {}   {}x{}",
        host["pid"], host["cols"], host["rows"]
    )?;
    let history = &host["history"];
    if let Some(budget) = history["budget_bytes"].as_u64() {
        if budget == 0 {
            writeln!(out, "History      off")?;
        } else {
            writeln!(
                out,
                "History      {} stored   {} budget",
                bytes(history["stored_bytes"].as_u64().unwrap_or(0)),
                bytes(budget)
            )?;
        }
    }
    let t = &host["telemetry"];
    if t.is_null() {
        return writeln!(out, "Activity     n/a (not reported by this host)");
    }
    write!(out, "Activity     ")?;
    write_activity(out, host)?;
    write!(out, "Command      {}", text(&t["command"]["state"]))?;
    if let Some(code) = t["command"]["exit_code"].as_i64() {
        write!(out, " (exit {code})")?;
    }
    writeln!(out)?;
    let vt = &t["vt"];
    if let (Some(rate), Some(total)) = (vt["bytes_per_second"].as_u64(), vt["bytes_total"].as_u64())
    {
        write!(
            out,
            "Output       {}/s   {} total",
            bytes(rate),
            bytes(total)
        )?;
        if let Some(age) = vt["last_output_ms_ago"].as_u64() {
            write!(out, "   last output {}s ago", age / 1000)?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn devices(out: &mut impl Write, result: &Value) -> io::Result<()> {
    let devices = result["devices"]
        .as_array()
        .ok_or(io::ErrorKind::InvalidData)?;
    let pending = result.get("pending").filter(|v| !v.is_null());
    if devices.is_empty() && pending.is_none() {
        return writeln!(
            out,
            "No paired devices. Use 'reconsole pair' to invite one."
        );
    }
    writeln!(
        out,
        "{:<10}  {:<9}  {:<16}  SESSION",
        "STATE", "ACCESS", "DEVICE"
    )?;
    for (state, row) in pending
        .into_iter()
        .map(|p| ("pending", p))
        .chain(devices.iter().map(|d| ("approved", d)))
    {
        let scope = if row["session"].is_null() {
            Cow::Borrowed("all")
        } else {
            text(&row["session"])
        };
        writeln!(
            out,
            "{state:<10}  {:<9}  {:<16}  {scope}\n            Fingerprint: {}",
            text(&row["role"]),
            text(&row["name"]),
            text(&row["fingerprint"])
        )?;
    }
    Ok(())
}

fn invite(out: &mut impl Write, service: &str, result: &Value) -> io::Result<()> {
    use qrcode::render::unicode::Dense1x2;
    let payload = result["key"].as_str().ok_or(io::ErrorKind::InvalidData)?;
    if payload.len() == 8 {
        writeln!(out, "Pairing code (10 minutes): {payload}")?;
    } else {
        let qr = qrcode::QrCode::new(payload).map_err(io::Error::other)?;
        let rendered = qr
            .render::<Dense1x2>()
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .build();
        writeln!(
            out,
            "{rendered}\nOne-time pairing key (10 minutes):\n{payload}"
        )?;
    }
    writeln!(
        out,
        "Approval grants management of all current and future sessions.\nVerify the device fingerprint, then run: reconsole --service {service} devices approve NAME FINGERPRINT"
    )
}

pub fn request_error(cli: &Cli, error: io::Error) -> io::Error {
    if !error
        .get_ref()
        .is_some_and(|e| e.is::<crate::client::SessionExited>())
    {
        return error;
    }
    let (op, name, action) = match &cli.command {
        Command::Attach(s) => ("open", &s.name, "To start a new process and attach"),
        Command::Detach(s) => (
            "start",
            &s.name,
            "Nothing to detach. To restart in the background",
        ),
        _ => return error,
    };
    let access = if cli.device.is_some() {
        " (requires manage access)"
    } else {
        ""
    };
    let mut command = String::from("reconsole");
    for (flag, value) in cli.connection_args() {
        // Don't suggest pasting control characters or cmd.exe expansions.
        if value.contains(char::is_control)
            || value.contains(['"', '%', '!'])
            || (cfg!(unix)
                && value.contains([
                    '$', '`', '\'', '\\', ';', '*', '?', '[', ']', '~', '#', '{', '}',
                ]))
        {
            return io::Error::new(
                error.kind(),
                format!(
                    "{error}. {action}, use '{op} {name}' with the same connection options{access}."
                ),
            );
        }
        command.push(' ');
        command.push_str(flag);
        command.push(if value.starts_with('-') { '=' } else { ' ' });
        if value.contains([' ', '&', '|', '<', '>', '^', '(', ')']) {
            command.push('"');
            command.push_str(value);
            command.push('"');
        } else {
            command.push_str(value);
        }
    }
    let separator = if name.starts_with('-') { "-- " } else { "" };
    io::Error::new(
        error.kind(),
        format!("{error}. {action}{access}:\n  {command} {op} {separator}{name}"),
    )
}

pub fn response(cli: &Cli, value: &Value) -> io::Result<()> {
    use Command::*;
    if value.is_null() {
        return Ok(());
    }
    let mut out = io::stdout().lock();
    if !cli.json && matches!(cli.command, Pair { action: None, .. }) {
        return invite(&mut out, cli.service(), value);
    }
    if let Ps { quiet: true, .. } = cli.command {
        for row in value.as_array().ok_or(io::ErrorKind::InvalidData)? {
            let name = row["name"]
                .as_str()
                .filter(|s| reconsole_protocol::valid_name(s))
                .ok_or(io::ErrorKind::InvalidData)?;
            writeln!(out, "{name}")?;
        }
        return Ok(());
    }
    if cli.json || !out.is_terminal() {
        return writeln!(out, "{value}");
    }
    match &cli.command {
        Ps { all: false, .. } if value.as_array().is_some_and(Vec::is_empty) => {
            writeln!(
                out,
                "No running sessions. Use 'reconsole ps -a' to see all registrations."
            )
        }
        List | Ps { .. } => list(&mut out, value),
        Info(_) => info(&mut out, value),
        Inspect(_) => writeln!(out, "{value:#}"),
        Run { .. }
        | Restart(_)
        | Profile {
            action: Some(ProfileAction::Run { .. }),
        }
        | Recent {
            action: Some(RecentAction::Run { .. }),
        } => writeln!(
            out,
            "Session '{}' started ({}).",
            text(&value["name"]),
            text(&value["status"])
        ),
        Profile {
            action: None | Some(ProfileAction::List),
        } => profiles(&mut out, value),
        Profile { .. } => writeln!(out, "Profile catalog updated."),
        Recent {
            action: None | Some(RecentAction::List),
        } => recent(&mut out, value),
        Recent {
            action: Some(RecentAction::Rm { id }),
        } => writeln!(out, "Removed recent launch '{id}'."),
        Recent {
            action: Some(RecentAction::Clear),
        } => writeln!(out, "Cleared recent launches."),
        Snapshot(_) => {
            let screen = value["text"].as_str().ok_or(io::ErrorKind::InvalidData)?;
            for line in screen.lines() {
                if line.contains(char::is_control) {
                    writeln!(out, "{}", line.replace(char::is_control, " "))?;
                } else {
                    writeln!(out, "{line}")?;
                }
            }
            Ok(())
        }
        Detach(s) => writeln!(out, "Detached from '{}'.", s.name),
        Resize { name, cols, rows } => writeln!(out, "Resized '{name}' to {cols}x{rows}."),
        Stop(s) => writeln!(out, "Stop requested for '{}'.", s.name),
        Forget(s) => writeln!(out, "Removed the record for '{}'.", s.name),
        Fs(_) => {
            if let Some(entries) = value["entries"].as_array() {
                for entry in entries {
                    writeln!(out, "{}", text(&entry["path"]))?;
                }
                if value["next"].is_string() {
                    writeln!(
                        out,
                        "More directories available. Next cursor: {}",
                        text(&value["next"])
                    )?;
                }
                Ok(())
            } else {
                writeln!(out, "{}", text(&value["path"]))
            }
        }
        Service(action) => match action {
            #[cfg(target_os = "linux")]
            ServiceAction::SshEnable | ServiceAction::SshDisable | ServiceAction::SshStatus => {
                writeln!(
                    out,
                    "Service '{}' SSH cold start: {}",
                    cli.service(),
                    if value["ssh_on_demand"] == true {
                        "enabled"
                    } else {
                        "disabled"
                    }
                )
            }
            ServiceAction::Stop => writeln!(
                out,
                "Service '{}' stopped. Hosted programs are unaffected.",
                cli.service()
            ),
            _ if value["running"] == false => {
                writeln!(out, "Service '{}' is stopped.", cli.service())
            }
            _ => writeln!(
                out,
                "Service '{}' running   PID {}   SSH {}",
                cli.service(),
                value["pid"],
                if value["allow_ssh"] == true {
                    "enabled"
                } else {
                    "off"
                }
            ),
        },
        Pair { action, .. } => match action {
            Some(PairAction::Cancel) => writeln!(out, "Pairing invitation cancelled."),
            Some(PairAction::Request { name }) => writeln!(
                out,
                "Device '{name}' is awaiting approval.\nFingerprint: {}",
                text(&value["fingerprint"])
            ),
            None => Err(io::ErrorKind::InvalidData.into()),
        },
        Devices { action: None } => devices(&mut out, value),
        Devices {
            action: Some(DeviceAction::Approve { name, .. }),
        } => writeln!(out, "Approved device '{name}'."),
        Devices {
            action: Some(DeviceAction::Revoke { name }),
        } => writeln!(out, "Revoked device '{name}'."),
        #[cfg(windows)]
        Direct(_) => Ok(()),
        Watch(_) | Bridge { .. } | Attach(_) | Open(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_keeps_argument_boundaries_without_emitting_terminal_controls() {
        let launches = serde_json::json!([{
            "id": "Ab_1",
            "cwd": "/tmp/\x1b[2J",
            "command": ["tool", "two words", "", "\u{9b}2J", "a\nb"],
        }]);
        let mut out = Vec::new();
        recent(&mut out, &launches).unwrap();
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains(r#"Ab_1 "tool" "two words" """#));
        assert!(!output.contains(['\x1b', '\u{9b}']));
        assert_eq!(output.lines().count(), 2);
    }
}
