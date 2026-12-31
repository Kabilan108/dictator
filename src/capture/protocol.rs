//! Messages on the capture socket: one JSON object per line.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub fn default_socket_path() -> PathBuf {
    crate::ipc::default_socket_directory().join("capture.sock")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Idle,
    Selecting,
    Recording,
    Paused,
    Processing,
    Done,
    Error,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    #[default]
    Annotate,
    Record,
    Meeting,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    #[default]
    Region,
    Window,
    Monitor,
}

/// Which keys the overlay shows. See `docs/capture.md` on `All`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyDisplay {
    Off,
    #[default]
    Shortcuts,
    All,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRequest {
    #[serde(default)]
    pub preset: Preset,
    #[serde(default)]
    pub target: TargetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microphone: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_audio: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<KeyDisplay>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Start(StartRequest),
    Pause,
    Resume,
    TogglePause,
    Stop {
        /// Hand the recording to the meeting command whatever its preset.
        #[serde(default)]
        meeting: bool,
    },
    Cancel,
    /// `Cancel`, but only of a recording that is still being made. The toolbar
    /// asked about that, and it may have been stopped since.
    #[serde(skip)]
    Discard,
    /// `Cancel`, but only of the bundle of a recording that has been stopped.
    #[serde(skip)]
    SkipBundle,
    Dismiss,
    /// The finished card's time is up. Dismisses as well, but not while a job
    /// runs or its failure waits to be seen, which the card may not have heard
    /// of yet. Only the overlay asks this.
    #[serde(skip)]
    Expire,
    Draw {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
    },
    /// Which keys to show for the rest of this recording. `All` is refused.
    ShowKeys {
        keys: KeyDisplay,
    },
    Rename {
        title: String,
    },
    Publish,
    /// Hand the finished recording to the meeting command.
    Meeting,
    Copy,
    Open,
    OpenFolder,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(flatten)]
    pub command: Command,
}

/// A command the service would accept now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Start,
    Pause,
    Resume,
    Stop,
    Cancel,
    Dismiss,
    Draw,
    ShowKeys,
    Rename,
    Publish,
    Meeting,
    Copy,
    Open,
    OpenFolder,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    /// A short phrase to show, such as "Transcribing".
    pub step: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction: Option<f32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureResult {
    pub recording: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<PathBuf>,
    pub size_bytes: u64,
    pub duration_ms: u64,
    /// The clipboard holds this capture's text or link.
    #[serde(default)]
    pub copied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Something was left out, such as a failed transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Publish,
    Meeting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Running,
    Done,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub kind: JobKind,
    pub phase: JobPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDefaults {
    pub microphone: bool,
    pub desktop_audio: bool,
}

/// What a `start` that leaves a field out would use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Defaults {
    pub annotate: AudioDefaults,
    pub record: AudioDefaults,
    pub meeting: AudioDefaults,
    pub keys: KeyDisplay,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub phase: Phase,
    #[serde(default)]
    pub preset: Preset,
    #[serde(default)]
    pub title: String,
    /// What is recorded, ready to show: "DP-1 1280×720".
    #[serde(default)]
    pub label: String,
    /// The connector name of the recorded output, once chosen.
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub microphone: bool,
    #[serde(default)]
    pub desktop_audio: bool,
    #[serde(default)]
    pub keys: KeyDisplay,
    #[serde(default)]
    pub drawing: bool,
    /// Whether something of capture is at the bottom of the screen.
    #[serde(default)]
    pub toolbar: bool,
    /// Which recording this is about, counted from the start of the service.
    /// Only for the overlay, whose buttons belong to one.
    #[serde(skip)]
    pub run: u64,
    pub actions: Vec<Action>,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<CaptureResult>,
    /// While idle, the recording that was finished last and then dismissed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<CaptureResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<Job>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    State(Box<State>),
    Reply {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_smallest_start_takes_the_defaults() {
        let request: Request = serde_json::from_value(json!({"cmd": "start"})).unwrap();
        assert_eq!(request.command, Command::Start(StartRequest::default()));
    }

    #[test]
    fn requests_round_trip_with_their_fields_beside_the_command() {
        let line = json!({"id": "7", "cmd": "rename", "title": "demo"});
        let request: Request = serde_json::from_value(line.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), line);
    }

    #[test]
    fn a_plain_stop_is_not_a_meeting() {
        let request: Request = serde_json::from_value(json!({"cmd": "stop"})).unwrap();
        assert_eq!(request.command, Command::Stop { meeting: false });
    }

    #[test]
    fn a_state_message_is_flat() {
        let message = Message::State(Box::new(State {
            phase: Phase::Recording,
            actions: vec![Action::Stop],
            ..State::default()
        }));
        let value = serde_json::to_value(message).unwrap();
        assert_eq!(value["type"], "state");
        assert_eq!(value["phase"], "recording");
        assert_eq!(value["actions"], json!(["stop"]));
        assert!(value.get("result").is_none());
    }
}
