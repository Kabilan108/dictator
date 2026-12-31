//! The annotation bundle's data and the types the capture parts exchange.
//!
//! Adapted from Scrawl's bundle model in Hex (MIT; see `LICENSE`). Positions
//! are fractions of the captured area from its top left. Times are capture
//! time in milliseconds unless a name ends in `_ns`.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub const FORMAT_VERSION: u32 = 1;

/// `annotation.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Package {
    pub format_version: u32,
    pub annotation: Annotation,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Annotation {
    pub id: String,
    pub created_at_ms: u64,
    pub duration_ms: u64,
    #[serde(default)]
    pub title: String,
    pub target: Target,
    #[serde(default)]
    pub transcript: Transcript,
    #[serde(default)]
    pub strokes: Vec<Stroke>,
    #[serde(default)]
    pub marks: Vec<Mark>,
    #[serde(default)]
    pub events: Vec<Event>,
    #[serde(default)]
    pub keyframes: Vec<Keyframe>,
    #[serde(default)]
    pub contact_sheet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
    /// The windows over time, front to back, stored when they change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<WindowSnapshot>,
    /// The pointer while it moves, at most 15 samples a second.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cursor: Vec<CursorSample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autocrop: Option<Autocrop>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetMode {
    #[default]
    Region,
    Window,
    Display,
}

/// A rectangle in niri's global logical coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// What is recorded, fixed when the recording starts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub mode: TargetMode,
    /// The connector name, such as `DP-1`.
    pub output: String,
    pub frame: Rect,
    /// Pixels per logical unit on that output.
    pub scale: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tool {
    #[default]
    Pen,
    Arrow,
    Rectangle,
    Pin,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InkColor {
    #[default]
    Red,
    Yellow,
    Green,
    Blue,
    White,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct StrokePoint {
    pub t: u64,
    pub x: f32,
    pub y: f32,
}

/// Pen strokes hold their path; arrows and rectangles their two ends; pins one
/// point.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stroke {
    pub t0: u64,
    pub t1: u64,
    #[serde(default)]
    pub tool: Tool,
    #[serde(default)]
    pub color: InkColor,
    /// A pin's number, from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<u32>,
    pub points: Vec<StrokePoint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    Circle,
    Underline,
    Line,
    Arrow,
    Rectangle,
    Tap,
    Pin,
    Mark,
}

/// One or more strokes that mean one thing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mark {
    pub id: String,
    /// Indexes into `Annotation::strokes`.
    pub strokes: Vec<usize>,
    pub t0: u64,
    pub t1: u64,
    /// `[x0, y0, x1, y1]`.
    pub box_norm: [f32; 4],
    /// What it was drawn with. With the pen, `shape` is a guess.
    #[serde(default)]
    pub tool: Tool,
    pub shape: Shape,
    #[serde(default)]
    pub color: InkColor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<[f32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<[f32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<u32>,
    pub description: String,
    /// The keyframe file that shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Click {
        t: u64,
        x: f32,
        y: f32,
        button: Button,
    },
    Drag {
        t: u64,
        t1: u64,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        button: Button,
    },
    Scroll {
        t: u64,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    /// Keys as the overlay showed them: `Ctrl+K`, or typed text.
    Keys { t: u64, t1: u64, text: String },
    AppChange {
        t: u64,
        app: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
}

impl Event {
    pub fn time(&self) -> u64 {
        match self {
            Self::Click { t, .. }
            | Self::Drag { t, .. }
            | Self::Scroll { t, .. }
            | Self::Keys { t, .. }
            | Self::AppChange { t, .. } => *t,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CursorSample {
    pub t: u64,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowSnapshot {
    pub t: u64,
    pub windows: Vec<WindowEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowEntry {
    pub id: u64,
    pub app: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// Fractions of the captured area; a window hanging off it goes outside
    /// `0.0..=1.0`.
    pub frame: Rect,
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub focused: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transcript {
    /// The provider's name; empty when there was no narration.
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub segments: Vec<TimedText>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<TimedText>,
    /// Word times were spread over the speech rather than measured.
    #[serde(default)]
    pub estimated: bool,
    /// Why there are no words although there was audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimedText {
    pub t0: u64,
    pub t1: u64,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyframeReason {
    Mark,
    Click,
    SceneChange,
    Speech,
    Initial,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Keyframe {
    /// From 1, as the contact sheet numbers them.
    pub index: usize,
    pub t: u64,
    pub reason: KeyframeReason,
    pub file: String,
    pub event: String,
    /// The time of the event it was picked to show: a click, drag, key press
    /// or app switch. For a double click, that of the last press.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_t: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_id: Option<String>,
    /// The crop this frame got, `[x0, y0, x1, y1]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop: Option<[f32; 4]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Autocrop {
    /// What the summary says the frames were cropped to.
    pub label: String,
}

/// Decoded RGBA8 pixels, shared until changed.
#[derive(Clone, Debug)]
pub struct Frame {
    pub t: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
}

/// A stretch cut out of the recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    /// The capture time at which it went on.
    pub t: u64,
    pub lasted_ms: u64,
}

/// Everything known about a recording when it stops; the pipeline's input.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Session {
    pub created_at_ms: u64,
    pub duration_ms: u64,
    pub title: String,
    pub target: Target,
    /// The whole output the target is on, when that is known.
    pub output: Option<Rect>,
    pub strokes: Vec<Stroke>,
    pub events: Vec<Event>,
    pub cursor: Vec<CursorSample>,
    pub windows: Vec<WindowSnapshot>,
    /// In order of time.
    pub pauses: Vec<Pause>,
}
