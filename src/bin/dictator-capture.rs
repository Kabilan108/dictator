//! The screen capture process and its command line.

use std::ffi::OsString;
use std::process::ExitCode;

use clap::Parser;
use dictator::capture::agent::cli::{self as reader, AgentCommand};
use dictator::capture::parts::MovieFiles;
use dictator::capture::service::{Options, cli};
use dictator::gui::capture::host;

fn main() -> ExitCode {
    cli::run(
        std::env::args_os().collect(),
        || host::serve(Options::default()),
        read_captures,
    )
}

#[derive(Parser)]
#[command(name = "dictator-capture")]
struct Reader {
    #[command(subcommand)]
    command: AgentCommand,
}

/// `list`, `show`, `inspect`, `zoom`, `frames`, `skill` and `mcp`, which work
/// with no service running.
fn read_captures(arguments: &[OsString]) -> ExitCode {
    let name = OsString::from("dictator-capture");
    let cli = Reader::parse_from(std::iter::once(&name).chain(arguments));
    match reader::run(&cli.command, &MovieFiles) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}
