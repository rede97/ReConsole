use openconsole::{Size, Terminal};
use std::env;
use std::io::{self, Read, Write};
use std::process::ExitCode;

const USAGE: &str = "Usage: openconsole-cli [--cols N] [--rows N] [--scrollback N] [--visible]\n\
\n\
Read UTF-8 text and VT sequences from stdin, then write plain terminal text to stdout.\n\
  --cols N       Visible columns (2..=32767, default 120)\n\
  --rows N       Visible rows (2..=32767, default 30)\n\
  --scrollback N Scrollback rows (default 1000)\n\
  --visible      Limit output to the visible viewport\n\
  -h, --help     Show this help";

struct Config {
    size: Size,
    scrollback: i32,
    visible: bool,
}

fn value(args: &[String], index: &mut usize, option: &str) -> Result<i32, String> {
    *index += 1;
    let text = args
        .get(*index)
        .ok_or_else(|| format!("{option} requires an integer"))?;
    text.parse::<i32>()
        .map_err(|_| format!("invalid integer for {option}: {text}"))
}

fn parse() -> Result<Option<Config>, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut config = Config {
        size: Size {
            columns: 120,
            rows: 30,
        },
        scrollback: 1000,
        visible: false,
    };

    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => return Ok(None),
            "--cols" => config.size.columns = value(&args, &mut index, "--cols")?,
            "--rows" => config.size.rows = value(&args, &mut index, "--rows")?,
            "--scrollback" => config.scrollback = value(&args, &mut index, "--scrollback")?,
            "--visible" => config.visible = true,
            option => return Err(format!("unknown option: {option}")),
        }
        index += 1;
    }
    Ok(Some(config))
}

fn run() -> Result<(), String> {
    let Some(config) = parse()? else {
        println!("{USAGE}");
        return Ok(());
    };

    let mut input = Vec::new();
    io::stdin()
        .read_to_end(&mut input)
        .map_err(|error| format!("failed to read stdin: {error}"))?;

    let mut terminal = Terminal::new(config.size, config.scrollback)
        .map_err(|error| format!("failed to create terminal: {error}"))?;
    terminal
        .write(&input)
        .map_err(|error| format!("failed to process input: {error}"))?;
    let text = terminal
        .text(config.visible)
        .map_err(|error| format!("failed to read terminal: {error}"))?;

    let mut output = io::stdout().lock();
    output
        .write_all(text.as_bytes())
        .and_then(|()| output.flush())
        .map_err(|error| format!("failed to write stdout: {error}"))
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("openconsole-cli: {error}\n\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}
