//! `dictator-capture list|show|inspect|zoom|frames|skill|mcp`. These read
//! bundles in this process and need no running service.
//!
//! The commands follow Hex cf8a0e942 `src/control/cli/annotate_read.rs`
//! (MIT; see `LICENSE`).

use std::io::Write;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Local};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::capture::bundle::{
    Bundle, DEFAULT_FRAMES, Focus, Library, Movie, ZoomOptions, agent_text, format_clock,
    header_target, local_summary, mark_entries, parse_clock_ms, zoom,
};

#[derive(Subcommand, Debug)]
pub enum AgentCommand {
    /// List finished captures, newest first.
    List(List),
    /// Print what the clipboard got: the summary and where the files are.
    Show(Show),
    /// Print the summary, the marks or annotation.json.
    Inspect(Inspect),
    /// Make a sheet of frames around a moment or a mark.
    Zoom(ZoomArgs),
    /// Save the frames of a time range as images.
    Frames(Frames),
    /// Print the guide that teaches an agent to read captures.
    Skill,
    /// Serve captures to an agent over MCP on stdin and stdout.
    Mcp,
}

#[derive(Args, Debug)]
pub struct List {
    /// How many to list.
    #[arg(long, default_value_t = 20)]
    limit: usize,
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
pub struct Show {
    /// A capture's id or path, or `latest`.
    #[arg(default_value = "latest")]
    capture: String,
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
pub struct Inspect {
    /// A capture's id or path, or `latest`.
    #[arg(default_value = "latest")]
    capture: String,
    /// List the marks instead of the summary.
    #[arg(long)]
    marks: bool,
    /// Print annotation.json, or with --marks the marks, as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
pub struct ZoomArgs {
    /// A capture's id or path, or `latest`.
    #[arg(default_value = "latest")]
    capture: String,
    /// A time (`0:12`, `12.5`) or a phrase from the narration.
    #[arg(long, required_unless_present = "mark", conflicts_with = "mark")]
    at: Option<String>,
    /// A mark: its number in the summary, `pin 3`, or its id (`m2`).
    #[arg(long)]
    mark: Option<String>,
    /// The keyframe --mark counts on, when several have that number.
    #[arg(long, requires = "mark", conflicts_with = "at")]
    frame: Option<usize>,
    /// Seconds to cover: a quarter before the moment, the rest after.
    #[arg(long, default_value_t = 2.0)]
    span: f64,
    /// Frames on the sheet, 1 to 48.
    #[arg(long, default_value_t = DEFAULT_FRAMES)]
    frames: usize,
    /// Show everything recorded even where the keyframes are cropped.
    #[arg(long)]
    full: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
pub struct Frames {
    /// A capture's id or path, or `latest`.
    #[arg(default_value = "latest")]
    capture: String,
    /// Start time (`0:02` or `2.0`).
    #[arg(long)]
    from: String,
    /// End time (`0:05` or `5.0`).
    #[arg(long)]
    to: String,
    /// Frames per second, 1 to 240.
    #[arg(long, default_value_t = 4)]
    fps: u32,
    #[arg(long)]
    json: bool,
}

/// Runs one command against the user's captures, printing to stdout.
pub fn run(command: &AgentCommand, movie: &dyn Movie) -> Result<()> {
    let library = Library::default();
    if matches!(command, AgentCommand::Mcp) {
        return super::serve(
            &library,
            movie,
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        );
    }
    let text = output(command, &library, movie)?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

fn output(command: &AgentCommand, library: &Library, movie: &dyn Movie) -> Result<String> {
    match command {
        AgentCommand::List(args) => {
            let captures: Vec<Bundle> = library.captures().take(args.limit).collect();
            if args.json {
                return pretty(&captures.iter().map(listing).collect());
            }
            if captures.is_empty() {
                return Ok("No captures\n".into());
            }
            Ok(captures.iter().map(|b| listing_line(b) + "\n").collect())
        }
        AgentCommand::Show(args) => {
            let bundle = library.resolve(&args.capture)?;
            if args.json {
                return pretty(&details(&bundle));
            }
            Ok(agent_text(&bundle.annotation, &bundle.dir))
        }
        AgentCommand::Inspect(args) => {
            let bundle = library.resolve(&args.capture)?;
            let entries = mark_entries(&bundle.annotation);
            match (args.marks, args.json) {
                (true, true) => pretty(&entries.iter().map(|entry| entry.json()).collect()),
                (true, false) if entries.is_empty() => Ok("No marks\n".into()),
                (true, false) => Ok(entries.iter().map(|e| e.line() + "\n").collect()),
                (false, true) => pretty(&bundle.manifest),
                (false, false) => Ok(local_summary(&bundle.annotation, &bundle.dir)),
            }
        }
        AgentCommand::Zoom(args) => {
            let bundle = library.resolve(&args.capture)?;
            let focus = match (&args.mark, &args.at) {
                (Some(mark), _) => Focus::Mark(mark, args.frame),
                (None, at) => Focus::At(at.as_deref().context("pass --at or --mark")?),
            };
            let options = ZoomOptions {
                span_ms: span_ms(args.span)?,
                frames: args.frames,
                full: args.full,
            };
            let sheet = zoom(&bundle, movie, focus, options)?;
            if args.json {
                pretty(&sheet.json())
            } else {
                Ok(sheet.text())
            }
        }
        AgentCommand::Frames(args) => {
            let bundle = library.resolve(&args.capture)?;
            let range = crate::capture::bundle::frames(
                &bundle,
                movie,
                clock("--from", &args.from)?,
                clock("--to", &args.to)?,
                args.fps,
            )?;
            if args.json {
                return pretty(&range.json());
            }
            Ok(range
                .frames
                .iter()
                .map(|(_, path)| format!("{}\n", path.display()))
                .collect())
        }
        AgentCommand::Skill => Ok(super::SKILL.into()),
        AgentCommand::Mcp => Ok(String::new()),
    }
}

pub(super) fn span_ms(seconds: f64) -> Result<u64> {
    ensure!(
        seconds.is_finite() && seconds > 0.0,
        "the span must be a positive number of seconds"
    );
    Ok(((seconds * 1_000.0) as u64).max(1))
}

pub(super) fn clock(name: &str, value: &str) -> Result<u64> {
    parse_clock_ms(value).with_context(|| format!("{name} is not a time: {value}"))
}

fn pretty(value: &Value) -> Result<String> {
    Ok(serde_json::to_string_pretty(value)? + "\n")
}

fn recorded_at(bundle: &Bundle) -> String {
    i64::try_from(bundle.annotation.created_at_ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
        .map(|at| {
            at.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// One capture in a list, as text.
pub(super) fn listing_line(bundle: &Bundle) -> String {
    let annotation = &bundle.annotation;
    let count = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    let mut parts = vec![
        annotation.id.clone(),
        recorded_at(bundle),
        format_clock(annotation.duration_ms),
        header_target(&annotation.target),
        count(annotation.marks.len(), "mark"),
    ];
    if !annotation.title.is_empty() {
        parts.push(format!("“{}”", annotation.title));
    }
    let said: String = annotation.transcript.text.chars().take(80).collect();
    if !said.is_empty() {
        parts.push(format!("said “{said}…”"));
    }
    parts.join(" · ")
}

fn listing(bundle: &Bundle) -> Value {
    let annotation = &bundle.annotation;
    json!({
        "id": annotation.id,
        "title": annotation.title,
        "created_at_ms": annotation.created_at_ms,
        "duration_ms": annotation.duration_ms,
        "target": header_target(&annotation.target),
        "marks": annotation.marks.len(),
        "keyframes": annotation.keyframes.len(),
        "text": annotation.transcript.text,
        "path": bundle.dir,
    })
}

/// A capture's listing with its summary and the full paths of its files.
fn details(bundle: &Bundle) -> Value {
    let annotation = &bundle.annotation;
    let path = |name: &str| bundle.file(name).ok();
    let mut value = listing(bundle);
    value["summary"] = json!(local_summary(annotation, &bundle.dir));
    value["contact_sheet"] = json!(path(&annotation.contact_sheet));
    value["video"] = json!(annotation.video.as_deref().and_then(path));
    value["frames"] = annotation
        .keyframes
        .iter()
        .map(|k| json!({"index": k.index, "time_ms": k.t, "path": path(&k.file)}))
        .collect();
    value
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::capture::bundle::fixture;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: AgentCommand,
    }

    fn try_run(library: &Library, arguments: &[&str]) -> Result<String> {
        let cli = Cli::try_parse_from(std::iter::once(&"dictator-capture").chain(arguments))?;
        output(&cli.command, library, &fixture::Screen)
    }

    fn json(library: &Library, arguments: &[&str]) -> Value {
        serde_json::from_str(&try_run(library, arguments).unwrap()).unwrap()
    }

    #[test]
    fn captures_are_listed_and_shown() {
        let (root, library, dir) = fixture::library();
        let list = try_run(&library, &["list"]).unwrap();
        assert_eq!(list.lines().count(), 1);
        for part in ["0:12", "DP-1 1600×900", "3 marks", "“Settings review”"] {
            assert!(list.contains(part), "{part}: {list}");
        }
        let listed = json(&library, &["list", "--json"]);
        let id = listed[0]["id"].as_str().unwrap();
        assert_eq!(listed[0]["path"], json!(dir.canonicalize().unwrap()));

        let shown = try_run(&library, &["show", id]).unwrap();
        assert_eq!(shown, try_run(&library, &["show"]).unwrap());
        assert!(shown.contains(&format!("zoom {id} --at")), "{shown}");
        let shown = json(&library, &["show", "--json"]);
        for path in [
            &shown["contact_sheet"],
            &shown["video"],
            &shown["frames"][4]["path"],
        ] {
            assert!(
                std::path::Path::new(path.as_str().unwrap()).is_file(),
                "{path}"
            );
        }

        let empty = Library::new(root.path().join("none"));
        assert_eq!(try_run(&empty, &["list"]).unwrap(), "No captures\n");
        assert!(try_run(&empty, &["show"]).is_err());
    }

    #[test]
    fn listings_leave_out_the_window_title() {
        let (_root, library, _) = fixture::library();
        library
            .latest()
            .unwrap()
            .update(|a| a.target.window_title = Some("Payroll 2026".into()))
            .unwrap();
        for arguments in [
            &["list"][..],
            &["list", "--json"],
            &["show"],
            &["show", "--json"],
            &["inspect"],
        ] {
            let text = try_run(&library, arguments).unwrap();
            assert!(!text.contains("Payroll"), "{arguments:?}: {text}");
        }
        let manifest = try_run(&library, &["inspect", "--json"]).unwrap();
        assert!(manifest.contains("Payroll"));
    }

    #[test]
    fn marks_and_the_manifest_print_as_text_and_json() {
        let (_root, library, _) = fixture::library();
        let marks = try_run(&library, &["inspect", "--marks"]).unwrap();
        assert_eq!(
            marks.lines().collect::<Vec<_>>(),
            [
                "#1 ✎① 0:02 circled region x 0.81–0.92, y 0.83–0.93 in red · m1",
                "#1 ✎② 0:03 drew an arrow from x 0.80, y 0.80 pointing to x 0.84, y 0.17 in blue · m2",
                "#4 ✎ 0:09 pin 1 at x 0.89, y 0.47 in green · m3",
            ]
        );
        let marks = json(&library, &["inspect", "latest", "--marks", "--json"]);
        assert_eq!(marks[1]["color"], "blue");
        assert_eq!(marks[2]["pin"], 1);
        let manifest = json(&library, &["inspect", "--json"]);
        assert_eq!(manifest["formatVersion"], 1);
    }

    #[test]
    fn zoom_and_frames_take_moments_and_ranges() {
        let (_root, library, _) = fixture::library();
        let sheet = json(
            &library,
            &["zoom", "--mark", "pin 1", "--frames", "4", "--json"],
        );
        assert_eq!(sheet["mark"]["id"], "m3");
        assert_eq!(sheet["cells"].as_array().unwrap().len(), 4);
        let range = json(
            &library,
            &[
                "frames", "--from", "0:01", "--to", "2", "--fps", "2", "--json",
            ],
        );
        assert_eq!(range["times_ms"], json!([1_000, 1_500, 2_000]));

        for arguments in [
            &["zoom"][..],
            &["zoom", "--at", "0:01", "--mark", "2"],
            &["zoom", "--at", "0:01", "--frame", "2"],
            &["zoom", "--at", "0:01", "--span", "-1"],
            &["zoom", "--at", "0:01", "--frames", "49"],
            &["zoom", "--at", "9:00"],
            &["frames", "--from", "x", "--to", "2"],
        ] {
            assert!(try_run(&library, arguments).is_err(), "{arguments:?}");
        }
    }

    #[test]
    fn the_skill_names_only_commands_that_exist() {
        let skill = super::super::SKILL;
        assert!(skill.starts_with("---\nname: dictator-capture\n"));
        assert!(!skill.contains("MCP") && !skill.contains("get_capture"));
        let commands: Vec<&str> = skill
            .lines()
            .filter_map(|line| line.strip_prefix("dictator capture "))
            .map(|line| line.split('#').next().unwrap_or(line).trim())
            .collect();
        assert_eq!(commands.len(), 6);
        for line in commands {
            let line = line
                .replace("\"too small\"", "tiny")
                .replace("<id>", "latest");
            let parsed = Cli::try_parse_from(
                std::iter::once("dictator-capture").chain(line.split_whitespace()),
            );
            assert!(parsed.is_ok(), "{line}");
        }
    }
}
