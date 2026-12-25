//! The screen capture process and its command line.

use std::ffi::OsString;
use std::process::ExitCode;

use anyhow::{Result, bail};
use dictator::capture::service::cli;

fn main() -> ExitCode {
    cli::run(std::env::args_os().collect(), serve, read_captures)
}

/// Builds the parts from the recorder, input, overlay, picker and bundle
/// slices, starts `capture::service::Service` and runs the overlay's main
/// loop. `docs/capture-service.md` has the steps.
fn serve() -> Result<()> {
    bail!("this build has no screen recorder yet")
}

/// Hands `list`, `show`, `inspect`, `zoom`, `frames`, `skill` and `mcp` to
/// `capture::agent::cli`.
fn read_captures(_arguments: &[OsString]) -> ExitCode {
    eprintln!("this build cannot read captures yet");
    ExitCode::FAILURE
}
