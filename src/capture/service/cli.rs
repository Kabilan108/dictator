//! `dictator-capture`'s command line.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};

use super::client::Client;
use crate::capture::protocol::{
    Command, ExportFormat, JobKind, JobPhase, KeyDisplay, Message, Phase, Preset, StartRequest,
    State, TargetKind, default_socket_path,
};

pub const UNIT: &str = "dictator-capture.service";
/// Read finished captures and need no service, so they go to
/// `capture::agent::cli` before anything here is parsed.
pub const READER_COMMANDS: [&str; 7] =
    ["list", "show", "inspect", "zoom", "frames", "skill", "mcp"];
const START_LIMIT: Duration = Duration::from_secs(10);

const READER_HELP: &str = "\
Reading captures (no service needed):
  list       list captures
  show       print a capture's summary
  inspect    print a capture's details [--marks] [--json]
  zoom       render the moments around a time or a mark [--at|--mark]
  frames     extract frames [--from --to]
  skill      print the skill that teaches an agent to read captures
  mcp        serve captures to an agent over stdio

`dictator capture …` runs this program with the same arguments.";

/// record the screen, and annotate it for a coding agent
///
/// the service ('dictator-capture serve') records; every other command
/// controls it. 'start' starts the service first when it is installed.
#[derive(Parser)]
#[command(name = "dictator-capture", version, after_help = READER_HELP)]
struct Cli {
    /// log level (DEBUG, INFO, WARN, ERROR)
    #[arg(long, global = true, default_value = "INFO")]
    log_level: String,

    /// the service's socket
    #[arg(long, global = true, hide = true)]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// run the capture service in the foreground
    Serve,
    /// choose what to record and start
    Start(StartArgs),
    /// pause the recording
    Pause,
    /// go on after a pause
    Resume,
    /// pause, or go on after a pause
    TogglePause,
    /// finish the recording
    Stop {
        /// hand it to the meeting command instead of building a bundle
        #[arg(long)]
        meeting: bool,
    },
    /// delete the recording under way, or give up on its bundle
    Cancel,
    /// put the finished recording or the error out of sight
    Dismiss,
    /// turn the pen on or off
    Draw {
        /// toggles when left out
        state: Option<Switch>,
    },
    /// rename the finished recording
    Rename { title: String },
    /// convert the finished recording
    Export { format: Format },
    /// run the publish command on the finished recording
    Publish,
    /// copy the finished recording's text, link or path
    Copy,
    /// open the finished recording
    Open,
    /// open the folder it is in
    OpenFolder,
    /// print what the service is doing
    Status {
        /// print the state message as JSON
        #[arg(long)]
        json: bool,
        /// print every state message as it arrives, one per line, as JSON
        #[arg(long)]
        follow: bool,
    },
}

#[derive(Args)]
struct StartArgs {
    /// what to make of it
    #[arg(long, value_enum, default_value = "annotate")]
    preset: PresetArg,
    /// what to record
    #[arg(long, value_enum, default_value = "region")]
    target: TargetArg,
    /// the monitor to use, such as DP-1 (the focused one by default)
    #[arg(long)]
    output: Option<String>,
    /// the file's name (the date and time by default)
    #[arg(long)]
    title: Option<String>,
    /// record the microphone (default for annotate and meeting)
    #[arg(long, overrides_with = "no_microphone")]
    microphone: bool,
    #[arg(long)]
    no_microphone: bool,
    /// record what the computer plays (default for meeting)
    #[arg(long, overrides_with = "no_desktop_audio")]
    desktop_audio: bool,
    #[arg(long)]
    no_desktop_audio: bool,
    /// which keys to show; 'all' shows typed text too, passwords included
    #[arg(long, value_enum)]
    keys: Option<KeysArg>,
}

#[derive(Clone, Copy, ValueEnum)]
enum PresetArg {
    /// a movie and a bundle for a coding agent
    Annotate,
    /// a movie
    Record,
    /// a movie for the meeting command
    Meeting,
}

#[derive(Clone, Copy, ValueEnum)]
enum TargetArg {
    Region,
    Window,
    Monitor,
}

#[derive(Clone, Copy, ValueEnum)]
enum KeysArg {
    Off,
    Shortcuts,
    All,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Gif,
    Webm,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Switch {
    On,
    Off,
}

impl StartArgs {
    fn request(self) -> StartRequest {
        let choice = |yes: bool, no: bool| (yes || no).then_some(yes);
        StartRequest {
            preset: match self.preset {
                PresetArg::Annotate => Preset::Annotate,
                PresetArg::Record => Preset::Record,
                PresetArg::Meeting => Preset::Meeting,
            },
            target: match self.target {
                TargetArg::Region => TargetKind::Region,
                TargetArg::Window => TargetKind::Window,
                TargetArg::Monitor => TargetKind::Monitor,
            },
            output: self.output,
            title: self.title,
            microphone: choice(self.microphone, self.no_microphone),
            desktop_audio: choice(self.desktop_audio, self.no_desktop_audio),
            keys: self.keys.map(|keys| match keys {
                KeysArg::Off => KeyDisplay::Off,
                KeysArg::Shortcuts => KeyDisplay::Shortcuts,
                KeysArg::All => KeyDisplay::All,
            }),
        }
    }
}

/// Runs the program. `serve` runs the service until it is told to stop;
/// `reader` is `capture::agent::cli`, given its command and arguments.
pub fn run(
    arguments: Vec<OsString>,
    serve: impl FnOnce() -> Result<()>,
    reader: impl FnOnce(&[OsString]) -> ExitCode,
) -> ExitCode {
    let given = arguments.get(1..).unwrap_or_default();
    if given
        .first()
        .and_then(|command| command.to_str())
        .is_some_and(|command| READER_COMMANDS.contains(&command))
    {
        return reader(given);
    }
    let cli = Cli::parse_from(arguments);
    let result = match cli.command {
        Commands::Serve => {
            crate::utils::setup_logger(&cli.log_level);
            serve()
        }
        command => {
            let service = Remote {
                socket: cli.socket.unwrap_or_else(default_socket_path),
                systemctl: "systemctl".into(),
            };
            control(&service, command, &mut io::stdout().lock())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

/// How to reach the service, and how to start it.
struct Remote {
    socket: PathBuf,
    systemctl: PathBuf,
}

const NOT_RUNNING: &str = "The capture service is not running";

impl Remote {
    fn connect(&self) -> Result<Client> {
        Client::connect(&self.socket).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => anyhow!(NOT_RUNNING),
            _ => anyhow!("{} cannot be used: {error}", self.socket.display()),
        })
    }

    fn connect_or_start(&self) -> Result<Client> {
        match Client::connect(&self.socket) {
            Ok(client) => return Ok(client),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(_) => return self.connect(),
        }
        if !self.systemctl(&["cat", UNIT]) {
            bail!(
                "{NOT_RUNNING}. Start it with `dictator-capture serve`, or set \
                 services.dictator.capture.enable in Home Manager"
            );
        }
        if !self.systemctl(&["start", UNIT]) {
            bail!("{UNIT} could not be started; see `journalctl --user -u {UNIT}`");
        }
        let deadline = Instant::now() + START_LIMIT;
        loop {
            match Client::connect(&self.socket) {
                Ok(client) => return Ok(client),
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => {
                    bail!("{UNIT} started but does not answer; see `journalctl --user -u {UNIT}`")
                }
            }
        }
    }

    fn systemctl(&self, arguments: &[&str]) -> bool {
        std::process::Command::new(&self.systemctl)
            .arg("--user")
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

fn control(service: &Remote, command: Commands, out: &mut dyn Write) -> Result<()> {
    let command = match command {
        Commands::Serve => bail!("the service is not controlled through itself"),
        Commands::Status { json, follow } => return status(service, json, follow, out),
        Commands::Start(start) => {
            return service
                .connect_or_start()?
                .send(Command::Start(start.request()));
        }
        Commands::Pause => Command::Pause,
        Commands::Resume => Command::Resume,
        Commands::TogglePause => Command::TogglePause,
        Commands::Stop { meeting } => Command::Stop { meeting },
        Commands::Cancel => Command::Cancel,
        Commands::Dismiss => Command::Dismiss,
        Commands::Draw { state } => Command::Draw {
            on: state.map(|state| state == Switch::On),
        },
        Commands::Rename { title } => Command::Rename { title },
        Commands::Export { format } => Command::Export {
            format: match format {
                Format::Gif => ExportFormat::Gif,
                Format::Webm => ExportFormat::Webm,
            },
        },
        Commands::Publish => Command::Publish,
        Commands::Copy => Command::Copy,
        Commands::Open => Command::Open,
        Commands::OpenFolder => Command::OpenFolder,
    };
    service.connect()?.send(command)
}

fn status(service: &Remote, json: bool, follow: bool, out: &mut dyn Write) -> Result<()> {
    let mut client = service.connect()?;
    if follow {
        while let Some(message) = client.receive()? {
            if matches!(message, Message::State(_)) {
                print_json(&message, out)?;
            }
        }
        bail!("The capture service has ended");
    }
    let state = client.state()?;
    if json {
        return print_json(&Message::State(Box::new(state)), out);
    }
    write!(out, "{}", describe(&state)).context("failed to print")
}

fn print_json(message: &Message, out: &mut dyn Write) -> Result<()> {
    serde_json::to_writer(&mut *out, message)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

fn describe(state: &State) -> String {
    let phase = match state.phase {
        Phase::Idle => return "idle\n".to_string(),
        Phase::Selecting => "choosing what to record",
        Phase::Recording => "recording",
        Phase::Paused => "paused",
        Phase::Processing => "processing",
        Phase::Done => "done",
        Phase::Error => "failed",
    };
    let seconds = state.elapsed_ms / 1000;
    let mut lines = vec![format!(
        "{phase}  {}  {}:{:02}",
        state.title,
        seconds / 60,
        seconds % 60
    )];
    let mut detail = |name: &str, value: String| {
        if !value.is_empty() {
            lines.push(format!("  {name}: {value}"));
        }
    };
    detail("target", state.label.clone());
    if let Some(progress) = &state.progress {
        let percent = progress
            .fraction
            .map(|fraction| format!(" ({:.0}%)", fraction * 100.0));
        detail(
            "step",
            format!("{}{}", progress.step, percent.unwrap_or_default()),
        );
    }
    if let Some(result) = &state.result {
        let path = |path: &Path| path.display().to_string();
        detail("recording", path(&result.recording));
        detail(
            "bundle",
            result.bundle.as_deref().map(path).unwrap_or_default(),
        );
        detail("link", result.url.clone().unwrap_or_default());
        detail("warning", result.warning.clone().unwrap_or_default());
    }
    if let Some(job) = &state.job {
        let kind = match job.kind {
            JobKind::Export => "export",
            JobKind::Publish => "publish",
            JobKind::Meeting => "meeting",
        };
        let phase = match job.phase {
            JobPhase::Running => "running",
            JobPhase::Done => "done",
            JobPhase::Error => "failed",
        };
        let more = job.error.as_ref().or(job.output.as_ref());
        detail(
            kind,
            more.map_or_else(|| phase.to_string(), |more| format!("{phase}, {more}")),
        );
    }
    detail("error", state.error.clone().unwrap_or_default());
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
