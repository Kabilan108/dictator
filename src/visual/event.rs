use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StateValue {
    Idle,
    Recording,
    Transcribing,
    Typing,
    Error,
}

impl std::fmt::Display for StateValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StateValue::Idle => "idle",
            StateValue::Recording => "recording",
            StateValue::Transcribing => "transcribing",
            StateValue::Typing => "typing",
            StateValue::Error => "error",
        })
    }
}

/// Event published on the OSD socket as newline-delimited JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    State(StateEvent),
    Meter(MeterEvent),
    Preview(PreviewEvent),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateEvent {
    pub value: StateValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// On `recording`: the provider this recording will be transcribed with.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// On `typing`: the text being pasted. The socket is private to the user
    /// (0600 in a 0700 directory), so the transcript may travel on it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
}

impl StateEvent {
    pub fn with_provider(mut self, provider: &str) -> Self {
        self.provider = provider.to_string();
        self
    }

    pub fn with_text(mut self, text: &str) -> Self {
        self.text = text.to_string();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeterEvent {
    pub rms: f64,
    pub peak: f64,
}

/// A live preview of the running recording. Only the newest matters: the
/// sink keeps one per client and replaces it rather than queueing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewEvent {
    /// Rises with each preview of a recording; an older one is stale.
    pub seq: u64,
    /// Words two previews in a row agreed on.
    #[serde(default)]
    pub text: String,
    /// The newest words, which may still change.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tentative: String,
    /// The preview covers only the newest part of a longer recording.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

pub fn new_state_event(
    value: StateValue,
    recording_duration: Option<Duration>,
    message: &str,
) -> StateEvent {
    StateEvent {
        value,
        recording_duration_ms: recording_duration
            .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)),
        message: message.to_string(),
        provider: String::new(),
        text: String::new(),
    }
}

pub fn new_meter_event(rms: f64, peak: f64) -> MeterEvent {
    MeterEvent { rms, peak }
}

impl From<StateEvent> for Event {
    fn from(event: StateEvent) -> Self {
        Event::State(event)
    }
}

impl From<MeterEvent> for Event {
    fn from(event: MeterEvent) -> Self {
        Event::Meter(event)
    }
}

impl From<PreviewEvent> for Event {
    fn from(event: PreviewEvent) -> Self {
        Event::Preview(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_like_go() {
        let state: Event =
            new_state_event(StateValue::Recording, Some(Duration::from_millis(1234)), "").into();
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            r#"{"type":"state","value":"recording","recording_duration_ms":1234}"#
        );

        let err: Event = new_state_event(StateValue::Error, None, "transcription failed").into();
        assert_eq!(
            serde_json::to_string(&err).unwrap(),
            r#"{"type":"state","value":"error","message":"transcription failed"}"#
        );

        let recording: Event = new_state_event(StateValue::Recording, Some(Duration::ZERO), "")
            .with_provider("openai")
            .into();
        assert_eq!(
            serde_json::to_string(&recording).unwrap(),
            r#"{"type":"state","value":"recording","recording_duration_ms":0,"provider":"openai"}"#
        );

        let typing: Event = new_state_event(StateValue::Typing, None, "")
            .with_text("Ship it.")
            .into();
        assert_eq!(
            serde_json::to_string(&typing).unwrap(),
            r#"{"type":"state","value":"typing","text":"Ship it."}"#
        );

        let meter: Event = new_meter_event(0.03, 0.2).into();
        assert_eq!(
            serde_json::to_string(&meter).unwrap(),
            r#"{"type":"meter","rms":0.03,"peak":0.2}"#
        );
    }

    #[test]
    fn provider_and_text_are_optional_when_reading() {
        let event: Event = serde_json::from_str(
            r#"{"type":"state","value":"recording","recording_duration_ms":0}"#,
        )
        .unwrap();
        assert_eq!(
            event,
            new_state_event(StateValue::Recording, Some(Duration::ZERO), "").into()
        );

        let event: Event =
            serde_json::from_str(r#"{"type":"state","value":"typing","text":"hello","future":1}"#)
                .unwrap();
        assert_eq!(
            event,
            new_state_event(StateValue::Typing, None, "")
                .with_text("hello")
                .into()
        );
    }

    #[test]
    fn previews_serialize_without_empty_fields_and_read_back() {
        let full: Event = PreviewEvent {
            seq: 3,
            text: "Okay, so the plan".into(),
            tentative: "for tomor".into(),
            truncated: true,
        }
        .into();
        let line = serde_json::to_string(&full).unwrap();
        assert_eq!(
            line,
            r#"{"type":"preview","seq":3,"text":"Okay, so the plan","tentative":"for tomor","truncated":true}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), full);

        let settled: Event = PreviewEvent {
            seq: 4,
            text: "Okay.".into(),
            tentative: String::new(),
            truncated: false,
        }
        .into();
        assert_eq!(
            serde_json::to_string(&settled).unwrap(),
            r#"{"type":"preview","seq":4,"text":"Okay."}"#
        );
        assert_eq!(
            serde_json::from_str::<Event>(
                r#"{"type":"preview","seq":4,"text":"Okay.","future":1}"#
            )
            .unwrap(),
            settled
        );
        assert!(serde_json::from_str::<Event>(r#"{"type":"preview","text":"no seq"}"#).is_err());
    }

    #[test]
    fn recording_duration_saturates_instead_of_wrapping() {
        let event = new_state_event(StateValue::Recording, Some(Duration::MAX), "");
        assert_eq!(event.recording_duration_ms, Some(i64::MAX));
    }
}
