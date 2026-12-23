use super::super::Size;
use crate::display::{activity, bytes};
use reconsole_protocol::valid_name;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::io;
use std::time::Instant;

const RESET: &str = "\x1b[0m";
const MUTED: &str = "\x1b[90m";
const BLUE: &str = "\x1b[1;96m";
const GREEN: &str = "\x1b[92m";
const RED: &str = "\x1b[1;91m";
const GOLD: &str = "\x1b[93m";

struct Row {
    status: &'static str,
    activity: String,
    color: &'static str,
    alert: bool,
    percent: Option<u64>,
    command: String,
    failed: bool,
    rate: String,
    age: Option<u64>,
    sampled: Instant,
    details: String,
}

impl Row {
    fn new(value: &Value, sampled: Instant) -> Self {
        // Only display known labels and numbers, never arbitrary terminal text.
        let status = match value["status"].as_str() {
            Some("attached") => "attached",
            Some("detached") => "detached",
            Some("exited") => "exited",
            _ => "unavailable",
        };
        let host = &value["host"];
        let t = &host["telemetry"];
        let (kind, percent) = activity(host);
        let color = match kind {
            "progress" | "busy" => BLUE,
            "error" | "failure" => RED,
            "paused" => GOLD,
            "success" => GREEN,
            "finished" => RESET,
            _ => MUTED,
        };
        let activity = match percent {
            Some(n) => format!("{kind} {n}%"),
            None => kind.into(),
        };
        let state = match t["command"]["state"].as_str() {
            Some("running") => "running",
            Some("success") => "success",
            Some("failure") => "failed",
            Some("finished") => "finished",
            Some("unknown") => "unknown",
            _ => "-",
        };
        let command = match t["command"]["exit_code"].as_i64() {
            Some(code) => format!("{state} {code}"),
            None => state.into(),
        };
        let vt = &t["vt"];
        let rate = vt["bytes_per_second"]
            .as_u64()
            .map(bytes)
            .unwrap_or_else(|| "-".into());
        let mut details = String::new();
        if let (Some(pid), Some(cols), Some(rows)) = (
            host["pid"].as_u64(),
            host["cols"].as_u64(),
            host["rows"].as_u64(),
        ) {
            write!(details, "PID {pid}  {cols}x{rows}").unwrap();
            if let Some(total) = vt["bytes_total"].as_u64() {
                write!(details, "  VT total {}", bytes(total)).unwrap();
            } else {
                details.push_str("  Telemetry unavailable");
            }
        } else {
            details.push_str(status);
        }
        let failed = state == "failed";
        let alert =
            failed || status == "unavailable" || matches!(kind, "error" | "failure" | "paused");
        Self {
            status,
            activity,
            color,
            alert,
            percent,
            failed,
            command,
            rate,
            age: vt["last_output_ms_ago"].as_u64(),
            sampled,
            details,
        }
    }

    fn age(&self) -> String {
        let Some(age) = self.age else {
            return if self.rate == "-" { "-" } else { "never" }.into();
        };
        let seconds = age.saturating_add(self.sampled.elapsed().as_millis() as u64) / 1000;
        match seconds {
            0 => "now".into(),
            1..60 => format!("{seconds}s"),
            60..3600 => format!("{}m", seconds / 60),
            3600..86400 => format!("{}h", seconds / 3600),
            _ => format!("{}d", seconds / 86400),
        }
    }
}

#[derive(Default)]
enum State {
    #[default]
    Connecting,
    Live,
    Offline,
}

#[derive(Default)]
pub(super) struct Board {
    state: State,
    rows: BTreeMap<String, Row>,
    alerts: bool,
    cursor: usize,
    page: usize,
    pub(super) notice: &'static str,
}

impl Board {
    fn visible(&self) -> impl Iterator<Item = (&String, &Row)> {
        self.rows.iter().filter(|(_, r)| !self.alerts || r.alert)
    }

    pub(super) fn apply(&mut self, mut event: Value, at: Instant) -> io::Result<()> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid watch event");
        let selected = self
            .visible()
            .nth(self.cursor)
            .map(|(name, _)| name.clone());
        match event["event"].as_str() {
            Some("initial") => {
                self.rows.clear();
                self.state = State::Live;
            }
            Some("change") if matches!(self.state, State::Live) => (),
            _ => return Err(invalid()),
        }
        for name in event["removed"].as_array().ok_or_else(invalid)? {
            self.rows.remove(name.as_str().ok_or_else(invalid)?);
        }
        for value in event
            .get_mut("sessions")
            .and_then(Value::as_array_mut)
            .ok_or_else(invalid)?
        {
            let Value::String(name) = value.get_mut("name").ok_or_else(invalid)?.take() else {
                return Err(invalid());
            };
            if !valid_name(&name) {
                return Err(invalid());
            }
            self.rows.insert(name, Row::new(value, at));
        }
        if let Some(selected) = selected {
            let index = self
                .visible()
                .take_while(|(name, _)| *name < &selected)
                .count();
            self.cursor = index;
        }
        Ok(())
    }

    pub(super) fn offline(&mut self) {
        self.rows.clear();
        self.state = State::Offline;
    }

    pub(super) fn ages_visible(&self) -> bool {
        self.page > 0
            && self
                .visible()
                .skip(self.cursor / self.page * self.page)
                .take(self.page)
                .any(|(_, row)| row.age.is_some())
    }

    pub(super) fn attach_target(&self) -> Result<&str, &'static str> {
        if self.page == 0 || !matches!(self.state, State::Live) {
            return Err("No visible selection");
        }
        match self.visible().nth(self.cursor) {
            Some((name, row)) => match row.status {
                "detached" => Ok(name),
                "attached" => Err("Already attached to another client"),
                "exited" => Err("Session has exited"),
                _ => Err("Session unavailable"),
            },
            None => Err("No session selected"),
        }
    }

    pub(super) fn key(&mut self, key: char) {
        self.notice = "";
        match key {
            'k' => self.cursor = self.cursor.saturating_sub(1),
            'j' => self.cursor = self.cursor.saturating_add(1),
            'b' => self.cursor = self.cursor.saturating_sub(self.page),
            ' ' => self.cursor = self.cursor.saturating_add(self.page),
            'g' => self.cursor = 0,
            'G' => self.cursor = usize::MAX,
            'f' => {
                self.alerts = !self.alerts;
                self.cursor = 0;
            }
            _ => (),
        }
    }

    pub(super) fn draw(&mut self, out: &mut String, (cols, rows): Size, title: &str) {
        out.clear();
        out.push_str("\x1b[H\x1b[0m");
        let width = usize::from(cols) - 1;
        let height = usize::from(rows);
        if width < 39 || height < 9 {
            self.page = 0;
            write!(
                out,
                "{:.width$}\x1b[J",
                "Q quit  |  Resize to at least 40x9"
            )
            .unwrap();
            return;
        }
        let (state, color) = match self.state {
            State::Live => ("LIVE", GREEN),
            State::Connecting => ("SYNC", GOLD),
            State::Offline => ("OFFLINE", RED),
        };
        write!(
            out,
            " {BLUE}ReConsole{RESET}   {color}{state}{RESET}   {:.limit$}\x1b[K",
            title,
            limit = width - 23
        )
        .unwrap();
        if !matches!(self.state, State::Live) {
            let msg = if matches!(self.state, State::Offline) {
                "Disconnected. R retry  /  Q quit"
            } else {
                "Waiting for baseline...  Q quit"
            };
            write!(out, "\x1b[2;1H\x1b[J\x1b[3;2H{msg}").unwrap();
            return;
        }
        let alerts = self.rows.values().filter(|r| r.alert).count();
        let total = self.rows.len();
        let count = if self.alerts { alerts } else { total };
        let compact = width < 74;
        let bar = width >= 94;
        self.page = (height - 7) / if compact { 2 } else { 1 };
        self.cursor = self.cursor.min(count.saturating_sub(1));
        let start = self.cursor / self.page * self.page;
        let filter = if self.alerts { "ALERTS" } else { "ALL" };
        let summary = format!(
            "{filter}   {total} session{}   {alerts} alert{}   {}/{}",
            if total == 1 { "" } else { "s" },
            if alerts == 1 { "" } else { "s" },
            self.cursor + usize::from(count > 0),
            count
        );
        write!(
            out,
            "\x1b[2;1H {summary:.limit$}\x1b[K\x1b[3;1H {GOLD}{:.limit$}{RESET}\x1b[K",
            self.notice,
            limit = width - 1
        )
        .unwrap();
        let name_width = (width
            - if compact {
                29
            } else if bar {
                75
            } else {
                62
            })
        .min(64);
        let activity_width = if bar { 26 } else { 13 };
        write!(
            out,
            "\x1b[4;1H{MUTED}  {:name_width$} {:11} {:activity_width$}",
            "SESSION", "CONNECTION", "ACTIVITY"
        )
        .unwrap();
        if !compact {
            write!(out, " {:13} {:>10} {:>6}", "COMMAND", "VT/s", "LAST").unwrap();
        }
        write!(out, "{RESET}\x1b[K").unwrap();
        let mut line = 5;
        let mut selected = None;
        for (index, (name, row)) in self.visible().enumerate().skip(start).take(self.page) {
            let (mark, ink) = if index == self.cursor {
                selected = Some((name, row));
                (">", BLUE)
            } else {
                (" ", RESET)
            };
            let status_color = match row.status {
                "unavailable" => RED,
                "exited" => MUTED,
                _ => RESET,
            };
            write!(out, "\x1b[{line};1H{ink}{mark} ").unwrap();
            if name.len() > name_width {
                write!(out, "{}~", &name[..name_width - 1]).unwrap();
            } else {
                write!(out, "{name:name_width$}").unwrap();
            }
            write!(
                out,
                "{RESET} {status_color}{:11}{RESET} {}{:13}",
                row.status, row.color, row.activity
            )
            .unwrap();
            if bar {
                if let Some(n) = row.percent {
                    let filled = n as usize / 10;
                    write!(
                        out,
                        " [{}{}]",
                        &"##########"[..filled],
                        &".........."[filled..]
                    )
                    .unwrap();
                } else {
                    out.push_str("             ");
                }
            }
            if compact {
                line += 1;
                write!(out, "{RESET}\x1b[K\x1b[{line};1H  ").unwrap();
            }
            let result_color = if row.failed { RED } else { RESET };
            // A Windows exit code may need all ten decimal digits. Never
            // truncate the numeric suffix to fit the command column.
            let command = if row.command.len() > 13 {
                row.command.split_once(' ').map_or("-", |(_, code)| code)
            } else {
                &row.command
            };
            let unit = if compact && row.rate != "-" { "/s" } else { "" };
            write!(
                out,
                "{RESET} {result_color}{command:13}{RESET} {:>10}{unit} {MUTED}{:>6.6}{RESET}\x1b[K",
                row.rate,
                row.age()
            )
            .unwrap();
            line += 1;
        }
        write!(out, "\x1b[{line};1H\x1b[J").unwrap();
        if let Some((name, row)) = selected {
            write!(
                out,
                "\x1b[{};2H{BLUE}{name:.limit$}{RESET}\x1b[{};2H{:.limit$}",
                height - 2,
                height - 1,
                row.details,
                limit = width - 1
            )
            .unwrap();
        } else {
            out.push_str(if self.alerts {
                " No alerts"
            } else {
                " No sessions in scope"
            });
        }
        let help = if compact {
            "j/k  Enter attach  ^] back  F  Q quit"
        } else {
            "Up/Down move   Enter attach   Ctrl+] return   F alerts/all   Q quit"
        };
        write!(out, "\x1b[{height};2H{MUTED}{help}{RESET}").unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn render(board: &mut Board) -> String {
        let mut frame = String::new();
        board.draw(&mut frame, (100, 12), "local");
        frame
    }

    #[test]
    fn replacement_and_reconnect_discard_stale_host_state() {
        let mut board = Board::default();
        let now = Instant::now();
        let running = json!({"name":"job","status":"detached","host":{
            "pid":51,"cols":80,"rows":24,
            "telemetry":{"activity":{"kind":"progress","percent":100},
                         "command":{"state":"running"},
                         "vt":{"bytes_per_second":0,"bytes_total":4,"last_output_ms_ago":70000}}
        }});
        board.apply(json!({"event":"initial","sessions":[running,{"name":"old","status":"exited"}],"removed":[]}),now).unwrap();
        let text = render(&mut board);
        assert!(text.contains("progress 100%") && text.contains("running") && text.contains("1m"));
        assert!(!text.contains("success"));
        board.apply(json!({"event":"change","sessions":[{"name":"job","status":"exited"}],"removed":["old"]}),now).unwrap();
        let text = render(&mut board);
        assert!(
            text.contains("exited")
                && !text.contains("old")
                && !text.contains("PID 51")
                && !text.contains("running")
        );
        board.offline();
        assert!(!render(&mut board).contains("job"));
        board.apply(json!({"event":"initial","sessions":[{"name":"legacy","status":"attached","host":{"pid":52,"cols":80,"rows":24}}],"removed":[]}),now).unwrap();
        let text = render(&mut board);
        assert!(text.contains("n/a") && !text.contains("idle"));
        board
            .apply(json!({"event":"initial","sessions":[],"removed":[]}), now)
            .unwrap();
        assert!(render(&mut board).contains("No sessions"));
    }

    #[test]
    fn filter_retains_command_failures_even_with_new_activity() {
        let mut board = Board::default();
        board.apply(json!({"event":"initial","removed":[],"sessions":[
            {"name":"active","status":"attached","host":{"telemetry":{"activity":{"kind":"busy"}}}},
            {"name":"build","status":"detached","host":{"telemetry":{"activity":{"kind":"progress","percent":13},"command":{"state":"failure","exit_code":23}}}}
        ]}),Instant::now()).unwrap();
        board.key('f');
        let text = render(&mut board);
        assert!(
            text.contains("failed 23") && text.contains("progress 13%") && !text.contains("active")
        );
    }

    #[test]
    fn attach_targets_the_visible_selection_only() {
        let mut board = Board::default();
        let now = Instant::now();
        board.apply(json!({"event":"initial","removed":[],"sessions":[
            {"name":"alpha","status":"detached"},
            {"name":"build","status":"detached","host":{"telemetry":{"activity":{"kind":"error"}}}},
            {"name":"busy","status":"attached"},
            {"name":"done","status":"exited"},
            {"name":"lost","status":"unavailable"}
        ]}),now).unwrap();
        board.key('f');
        render(&mut board);
        assert_eq!(board.attach_target(), Ok("build"));
        board.key('f');
        board.key('j');
        board
            .apply(
                json!({"event":"change","removed":["alpha"],"sessions":[]}),
                now,
            )
            .unwrap();
        assert_eq!(board.attach_target(), Ok("build"));
        board.draw(&mut String::new(), (32, 8), "local");
        assert!(board.attach_target().is_err());
        render(&mut board);
        for _ in 0..3 {
            board.key('j');
            assert!(board.attach_target().is_err());
        }
        board.offline();
        assert!(board.attach_target().is_err());
    }

    #[test]
    fn reject_unbased_changes_and_control_characters() {
        let mut board = Board::default();
        for event in [
            json!({"event":"change","sessions":[],"removed":[]}),
            json!({"event":"initial","sessions":[{"name":"\u{1b}[2J"}],"removed":[]}),
            json!({"event":"initial","sessions":[42],"removed":[]}),
        ] {
            assert!(board.apply(event, Instant::now()).is_err());
        }
    }
}
