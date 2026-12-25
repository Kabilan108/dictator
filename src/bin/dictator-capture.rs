//! The screen capture process and its command line.

use std::process::ExitCode;

use dictator::capture::agent::cli as reader;
use dictator::capture::parts::MovieFiles;
use dictator::capture::service::{Options, cli};
use dictator::gui::capture::host;

fn main() -> ExitCode {
    cli::run(
        std::env::args_os().collect(),
        || host::serve(Options::default()),
        |command| reader::run(command, &MovieFiles),
    )
}
