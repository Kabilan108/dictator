use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub use crate::cleanup::CleanupStatus;
pub use crate::provider::{CheckOutcome, ProviderCheck, ProviderSummary};

/// Request from cli to daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Command {
    /// unique identifier for request correlation
    pub id: String,
    /// command action: start, stop, toggle, cancel, status, retry, mic,
    /// providers, use_provider, check_provider, cleanup
    pub action: String,
    /// optional command arguments
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// request timestamp
    pub timestamp: DateTime<Utc>,
}

/// Daemon's reply to a cli command.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Response {
    /// matches request id
    pub id: String,
    /// whether command succeeded
    pub success: bool,
    /// error message if failed
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// additional response data
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub data: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DaemonState {
    Idle,
    Recording,
    Transcribing,
    Typing,
    Error,
}

impl DaemonState {
    pub fn as_str(self) -> &'static str {
        match self {
            DaemonState::Idle => "idle",
            DaemonState::Recording => "recording",
            DaemonState::Transcribing => "transcribing",
            DaemonState::Typing => "typing",
            DaemonState::Error => "error",
        }
    }
}

impl std::fmt::Display for DaemonState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Data returned by the status command.
#[derive(Debug, Clone)]
pub struct StatusData {
    pub state: DaemonState,
    pub recording_duration: Option<Duration>,
    pub last_error: Option<String>,
    pub uptime: Duration,
}

// Command actions
pub const ACTION_START: &str = "start";
pub const ACTION_STOP: &str = "stop";
pub const ACTION_TOGGLE: &str = "toggle";
pub const ACTION_CANCEL: &str = "cancel";
pub const ACTION_STATUS: &str = "status";
pub const ACTION_RETRY: &str = "retry";
/// Takes one argument: [`MIC_RELEASE`] or [`MIC_RESUME`].
pub const ACTION_MIC: &str = "mic";

/// Lists the configured transcription providers in [`DATA_KEY_PROVIDERS`].
pub const ACTION_PROVIDERS: &str = "providers";
/// Takes one argument, a provider name, and makes it the provider for the
/// next transcription. Replies like [`ACTION_PROVIDERS`].
pub const ACTION_USE_PROVIDER: &str = "use_provider";
/// Takes an optional provider name (the active one by default) and sends it
/// an authenticated request with no audio. Replies with
/// [`DATA_KEY_PROVIDER_CHECK`].
pub const ACTION_CHECK_PROVIDER: &str = "check_provider";
/// Reports transcript cleanup as the daemon will run it next, in
/// [`DATA_KEY_CLEANUP`]. The switches themselves live in `runtime.json`; the
/// daemon rereads them here and frees the model when cleanup is off.
pub const ACTION_CLEANUP: &str = "cleanup";

pub const MIC_RELEASE: &str = "release";
pub const MIC_RESUME: &str = "resume";

// Socket configuration
pub const LEGACY_SOCKET_PATH: &str = "/tmp/dictator.sock";
#[deprecated(note = "use default_socket_path(); the shared /tmp path is insecure")]
pub const SOCKET_PATH: &str = LEGACY_SOCKET_PATH;

/// Returns the per-user IPC socket path used by the Rust daemon and CLI.
pub fn default_socket_path() -> PathBuf {
    default_socket_directory().join("dictator.sock")
}

pub(crate) fn default_socket_directory() -> PathBuf {
    let runtime_root = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    if runtime_root == Path::new("/tmp") {
        runtime_root.join(format!("dictator-{}", current_uid()))
    } else {
        runtime_root.join("dictator")
    }
}

fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

// Response data keys
pub const DATA_KEY_STATE: &str = "state";
pub const DATA_KEY_RECORDING_DURATION: &str = "recording_duration";
pub const DATA_KEY_LAST_ERROR: &str = "last_error";
pub const DATA_KEY_UPTIME: &str = "uptime";
pub const DATA_KEY_TEXT: &str = "text";
pub const DATA_KEY_RECORDING_ID: &str = "recording_id";
pub const DATA_KEY_LAST_RECORDING_ID: &str = "last_recording_id";
pub const DATA_KEY_LAST_RECORDING_GENERATION: &str = "last_recording_generation";
pub const DATA_KEY_AUDIO_LEVEL_RMS: &str = "audio_level_rms";
pub const DATA_KEY_AUDIO_LEVEL_PEAK: &str = "audio_level_peak";
pub const DATA_KEY_MICROPHONE: &str = "microphone";
/// The active provider's name.
pub const DATA_KEY_PROVIDER: &str = "provider";
/// A JSON array of [`ProviderSummary`] values.
pub const DATA_KEY_PROVIDERS: &str = "providers";
/// A JSON [`ProviderCheck`].
pub const DATA_KEY_PROVIDER_CHECK: &str = "provider_check";
/// A JSON [`CleanupStatus`].
pub const DATA_KEY_CLEANUP: &str = "cleanup";

// Error messages
pub const ERR_INVALID_COMMAND: &str = "invalid command";
pub const ERR_ALREADY_RECORDING: &str = "already recording";
pub const ERR_NOT_RECORDING: &str = "not currently recording";
pub const ERR_RECORDING_FAILED: &str = "recording failed";
pub const ERR_TRANSCRIPTION_FAILED: &str = "transcription failed";
pub const ERR_TYPING_FAILED: &str = "typing failed";

/// Reads the provider list from a [`ACTION_PROVIDERS`] or
/// [`ACTION_USE_PROVIDER`] reply.
pub fn decode_providers(response: &Response) -> Result<Vec<ProviderSummary>> {
    if !response.success {
        bail!("{}", response.error);
    }
    let encoded = response
        .data
        .get(DATA_KEY_PROVIDERS)
        .ok_or_else(|| anyhow!("daemon reply has no provider list"))?;
    serde_json::from_str(encoded).context("daemon sent an invalid provider list")
}

/// Reads the status from a [`ACTION_CLEANUP`] reply.
pub fn decode_cleanup(response: &Response) -> Result<CleanupStatus> {
    if !response.success {
        bail!("{}", response.error);
    }
    let encoded = response
        .data
        .get(DATA_KEY_CLEANUP)
        .ok_or_else(|| anyhow!("daemon reply has no cleanup status"))?;
    serde_json::from_str(encoded).context("daemon sent an invalid cleanup status")
}

/// Reads the result from a [`ACTION_CHECK_PROVIDER`] reply.
pub fn decode_provider_check(response: &Response) -> Result<ProviderCheck> {
    if !response.success {
        bail!("{}", response.error);
    }
    let encoded = response
        .data
        .get(DATA_KEY_PROVIDER_CHECK)
        .ok_or_else(|| anyhow!("daemon reply has no provider check"))?;
    serde_json::from_str(encoded).context("daemon sent an invalid provider check")
}
