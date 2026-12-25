//! The screen capture process and its command line.

use std::process::ExitCode;

use anyhow::{Result, bail};
use dictator::capture::agent::cli::AgentCommand;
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

/// Runs `capture::agent::cli::run` with the recorder's movie reader.
fn read_captures(_command: &AgentCommand) -> Result<()> {
    bail!("this build cannot read movies yet")
}
