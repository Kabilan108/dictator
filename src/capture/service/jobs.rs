//! Work done on a finished recording: exports, and the publish and meeting
//! commands from the settings.
//!
//! A command is an argument array, run without a shell. Placeholders are
//! replaced inside single arguments, so a title with spaces or quotes stays
//! one argument and cannot become an option of its own.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::machine::{JobContext, JobOutput};
use super::naming;
use super::ports::Exporter;
use crate::capture::config::expand_home;
use crate::capture::protocol::ExportFormat;
use crate::utils::bounded_output;

/// Long enough to move a large recording to another disk.
pub const MEETING_LIMIT: Duration = Duration::from_secs(5 * 60);
/// Long enough to upload one.
pub const PUBLISH_LIMIT: Duration = Duration::from_secs(30 * 60);
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_ERROR_CHARS: usize = 300;

/// Why a job did not succeed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// A sentence to show.
    pub message: String,
    /// It was cut off, so it may have done its work all the same.
    pub uncertain: bool,
}

impl Failure {
    pub fn uncertain(message: String) -> Self {
        Self {
            message,
            uncertain: true,
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            uncertain: false,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

pub fn meeting(
    command: &[String],
    context: &JobContext,
    limit: Duration,
) -> Result<JobOutput, Failure> {
    if command.is_empty() {
        return Err("No meeting command is set in Settings".into());
    }
    let stdout = run(command, context, limit)?;
    let Some(reply) = json_reply(&stdout) else {
        return Ok(JobOutput::default());
    };
    let recording = reply
        .get("recording")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let job = match reply.get("job_id") {
        Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
        Some(Value::Number(id)) => Some(id.to_string()),
        _ => None,
    };
    Ok(JobOutput {
        output: job,
        url: None,
        recording,
    })
}

/// The link is `url` in a JSON reply, or the last line that is a link.
pub fn publish(
    command: &[String],
    context: &JobContext,
    limit: Duration,
) -> Result<JobOutput, Failure> {
    if command.is_empty() {
        return Err("No publish command is set in Settings".into());
    }
    let stdout = run(command, context, limit)?;
    let is_link = |text: &str| {
        (text.starts_with("https://") || text.starts_with("http://"))
            && !text.contains(char::is_whitespace)
    };
    let url = json_reply(&stdout)
        .and_then(|reply| reply.get("url")?.as_str().map(str::to_string))
        .filter(|url| is_link(url))
        .or_else(|| {
            stdout
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| is_link(line))
                .map(str::to_string)
        });
    Ok(JobOutput {
        output: url.clone(),
        url,
        recording: None,
    })
}

/// Writes the export beside the recording, under a free name, and only gives
/// it that name once it is complete.
pub fn export(
    exporter: &dyn Exporter,
    context: &JobContext,
    format: ExportFormat,
    cancel: &CancellationToken,
) -> Result<JobOutput, Failure> {
    let extension = match format {
        ExportFormat::Gif => "gif",
        ExportFormat::Webm => "webm",
    };
    let folder = context.recording.parent().unwrap_or(Path::new("."));
    let title = naming::title_of(&context.recording);
    // Its own name, so that failing never deletes another export's file.
    let unique = uuid::Uuid::new_v4().simple();
    let partial = folder.join(format!(".{title}.{unique}.{extension}"));
    let exported = exporter
        .export(&context.recording, &partial, format, cancel)
        .and_then(|()| {
            if !partial.is_file() {
                return Err("The export produced no file".to_string());
            }
            loop {
                let output = naming::unique_path(folder, &title, extension)
                    .map_err(|error| error.to_string())?;
                match naming::rename_without_replacing(&partial, &output) {
                    Ok(()) => return Ok(output),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
        });
    if exported.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    Ok(JobOutput {
        output: Some(exported?.display().to_string()),
        ..JobOutput::default()
    })
}

fn run(command: &[String], context: &JobContext, limit: Duration) -> Result<String, Failure> {
    let values = placeholders(context);
    let arguments: Vec<String> = command.iter().map(|word| fill(word, &values)).collect();
    let (program, arguments) = arguments
        .split_first()
        .ok_or_else(|| "The command is empty".to_string())?;
    let name = Path::new(program)
        .file_name()
        .map_or_else(|| program.clone(), |name| name.to_string_lossy().into());
    let output = bounded_output(
        Command::new(expand_home(program)).args(arguments),
        limit,
        MAX_OUTPUT_BYTES,
    )
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!("{program} was not found").into(),
        std::io::ErrorKind::PermissionDenied => format!("{name} could not be run: {error}").into(),
        // Anything else can come from after it was started.
        _ => Failure::uncertain(format!("{name} could not be run: {error}")),
    })?;
    if output.timed_out {
        return Err(Failure::uncertain(format!(
            "{name} did not finish within {} seconds",
            limit.as_secs()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Failure {
            message: last_line(&stderr)
                .or_else(|| last_line(&stdout))
                .unwrap_or_else(|| format!("{name} failed ({})", output.status)),
            // A signal ended it, so it did not get to say how far it came.
            uncertain: output.status.code().is_none(),
        });
    }
    Ok(stdout)
}

/// Tools put the reason last, after any trace or progress.
fn last_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).rfind(|line| !line.is_empty())?;
    Some(line.chars().take(MAX_ERROR_CHARS).collect())
}

/// The whole output, or its last line, when that is a JSON object.
fn json_reply(stdout: &str) -> Option<Value> {
    [Some(stdout.trim()), stdout.trim().lines().last()]
        .into_iter()
        .flatten()
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .find(Value::is_object)
}

fn placeholders(context: &JobContext) -> [(&'static str, String); 6] {
    let started = context.started_at_ms;
    [
        ("recording", context.recording.display().to_string()),
        (
            "bundle",
            context
                .bundle
                .as_ref()
                .map_or_else(String::new, |bundle| bundle.display().to_string()),
        ),
        ("title", context.title.clone()),
        (
            "started_at",
            format!("{}.{:03}", started / 1000, started % 1000),
        ),
        (
            "duration_seconds",
            ((context.duration_ms + 500) / 1000).to_string(),
        ),
        (
            "audio_tracks",
            serde_json::to_string(&context.tracks).unwrap_or_else(|_| "[]".to_string()),
        ),
    ]
}

/// Replaces every known `{name}` in one pass, so a value that itself looks
/// like a placeholder is left alone. Unknown names stay as written.
fn fill(argument: &str, values: &[(&str, String)]) -> String {
    let mut filled = String::with_capacity(argument.len());
    let mut rest = argument;
    while let Some(open) = rest.find('{') {
        filled.push_str(&rest[..open]);
        rest = &rest[open..];
        let known = values.iter().find_map(|(name, value)| {
            let after = rest[1..].strip_prefix(name)?.strip_prefix('}')?;
            Some((value, after))
        });
        match known {
            Some((value, after)) => {
                filled.push_str(value);
                rest = after;
            }
            None => {
                filled.push('{');
                rest = &rest[1..];
            }
        }
    }
    filled.push_str(rest);
    filled
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    const LIMIT: Duration = Duration::from_secs(10);

    fn context(folder: &Path) -> JobContext {
        JobContext {
            recording: folder.join("it's \"a\" {title}.mp4"),
            bundle: None,
            title: "--delete {recording} $(id)".to_string(),
            started_at_ms: 1_766_000_123_045,
            duration_ms: 61_500,
            tracks: naming::audio_tracks(true, true),
        }
    }

    fn sh(script: &str, arguments: &[&str]) -> Vec<String> {
        ["/bin/sh", "-c", script, "sh"]
            .iter()
            .chain(arguments)
            .map(|word| word.to_string())
            .collect()
    }

    #[test]
    fn placeholders_stay_inside_their_argument_and_no_shell_sees_them() {
        let dir = tempfile::tempdir().unwrap();
        let context = context(dir.path());
        let out = dir.path().join("arguments");
        let command = sh(
            &format!("printf '%s\\n' \"$#\" \"$@\" > '{}'", out.display()),
            &[
                "--recording={recording}",
                "{title}",
                "{started_at}",
                "{duration_seconds}",
                "{audio_tracks}",
                "{unknown}",
                "{",
            ],
        );
        meeting(&command, &context, LIMIT).unwrap();
        let written = std::fs::read_to_string(out).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        let recording = format!("--recording={}", context.recording.display());
        assert_eq!(
            lines[..5],
            [
                "7",
                &recording,
                "--delete {recording} $(id)",
                "1766000123.045",
                "62"
            ]
        );
        let tracks: Vec<naming::AudioTrack> = serde_json::from_str(lines[5]).unwrap();
        assert_eq!(tracks, context.tracks);
        assert_eq!(lines[6..], ["{unknown}", "{"]);
    }

    #[test]
    fn a_meeting_reply_is_optional() {
        let dir = tempfile::tempdir().unwrap();
        let context = context(dir.path());
        for (stdout, expected) in [
            ("", JobOutput::default()),
            ("queued fine", JobOutput::default()),
            (
                r#"{"recording":"/in/a.mp4","job_id":"j1","worker_started":true}"#,
                JobOutput {
                    output: Some("j1".into()),
                    recording: Some("/in/a.mp4".into()),
                    url: None,
                },
            ),
            (
                "moving\n{\"job_id\":7,\"recording\":\"relative.mp4\"}",
                JobOutput {
                    output: Some("7".into()),
                    ..JobOutput::default()
                },
            ),
        ] {
            let command = sh("printf '%s' \"$1\"", &[stdout]);
            assert_eq!(meeting(&command, &context, LIMIT).unwrap(), expected);
        }
    }

    #[test]
    fn publishing_finds_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let context = context(dir.path());
        for (stdout, expected) in [
            (
                "uploading\nhttps://x.test/a\ndone",
                Some("https://x.test/a"),
            ),
            (r#"{"url":"https://x.test/b"}"#, Some("https://x.test/b")),
            (r#"{"url":"file:///etc"}"#, None),
            ("done", None),
        ] {
            let command = sh("printf '%s' \"$1\"", &[stdout]);
            let output = publish(&command, &context, LIMIT).unwrap();
            assert_eq!(output.url.as_deref(), expected, "{stdout}");
        }
    }

    #[test]
    fn failures_say_what_the_command_said() {
        let dir = tempfile::tempdir().unwrap();
        let context = context(dir.path());
        let error =
            |command: &[String], limit| meeting(command, &context, limit).unwrap_err().message;
        assert_eq!(
            error(
                &sh("echo trace >&2; echo 'inbox is full' >&2; exit 3", &[]),
                LIMIT
            ),
            "inbox is full"
        );
        assert!(error(&sh("exit 3", &[]), LIMIT).contains("exit status: 3"));
        let missing = "/nonexistent/tool".to_string();
        assert_eq!(error(&[missing], LIMIT), "/nonexistent/tool was not found");
        assert!(error(&[], LIMIT).contains("No meeting command"));

        let started = Instant::now();
        let late = error(&sh("sleep 30", &[]), Duration::from_millis(100));
        assert!(late.contains("did not finish"), "{late}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn only_a_command_that_ended_by_itself_is_known_to_have_failed() {
        let dir = tempfile::tempdir().unwrap();
        let context = context(dir.path());
        let uncertain =
            |command: &[String], limit| meeting(command, &context, limit).unwrap_err().uncertain;
        assert!(!uncertain(&[], LIMIT));
        assert!(!uncertain(&["/nonexistent/tool".to_string()], LIMIT));
        assert!(!uncertain(&sh("exit 1", &[]), LIMIT));
        assert!(uncertain(&sh("kill -9 $$", &[]), LIMIT));
        assert!(uncertain(&sh("sleep 30", &[]), Duration::from_millis(100)));
    }

    struct WritesThen(Result<(), String>);

    impl Exporter for WritesThen {
        fn export(
            &self,
            _movie: &Path,
            output: &Path,
            _format: ExportFormat,
            _cancel: &CancellationToken,
        ) -> Result<(), String> {
            std::fs::write(output, "gif").map_err(|error| error.to_string())?;
            self.0.clone()
        }
    }

    #[test]
    fn exports_never_replace_a_file_or_leave_half_of_one() {
        let dir = tempfile::tempdir().unwrap();
        let context = JobContext {
            recording: dir.path().join("demo.mp4"),
            ..JobContext::default()
        };
        std::fs::write(dir.path().join("demo.gif"), "mine").unwrap();
        let cancel = CancellationToken::new();
        let run = |result| export(&WritesThen(result), &context, ExportFormat::Gif, &cancel);

        // A name another export may be using.
        let other = dir.path().join(".demo.partial.gif");
        std::fs::write(&other, "theirs").unwrap();
        assert_eq!(run(Err("no codec".into())).unwrap_err().message, "no codec");
        assert_eq!(std::fs::read(&other).unwrap(), b"theirs");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);

        let output = run(Ok(())).unwrap().output.unwrap();
        assert_eq!(output, dir.path().join("demo 2.gif").display().to_string());
        assert_eq!(std::fs::read(dir.path().join("demo.gif")).unwrap(), b"mine");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }
}
