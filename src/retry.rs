use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::audio::{TranscriptionRequest, WhisperClient};
use crate::cleanup::Cleaner;
use crate::storage::{Db, Transcribed};
use crate::utils::{self, CleanupStyle};

// The recorder can emit 64 MiB of PCM plus its 44-byte WAV header.
const MAX_AUDIO_BYTES: u64 = 64 * 1024 * 1024 + 44;

/// The cleanup a retry runs: the model, and the style in effect when the
/// retry started (`None` when cleanup is off).
pub(crate) struct Cleanup {
    pub cleaner: Arc<Cleaner>,
    pub style: Option<CleanupStyle>,
}

pub struct RetryOutput {
    /// The transcript, cleaned when cleanup changed it.
    pub text: String,
    pub recording_id: i64,
    /// Keep recovered text available even if history could not be saved.
    pub save_error: Option<anyhow::Error>,
}

#[derive(Debug)]
struct LoadedAudio {
    data: Vec<u8>,
    duration_ms: i64,
    path: PathBuf,
}

/// Retries the newest failed transcription, or a specific WAV recording.
///
/// Callers should print the text even when saving history failed, and send
/// diagnostics to stderr so transcripts remain safe to pipe elsewhere.
pub async fn run(audio_file: Option<PathBuf>) -> Result<RetryOutput> {
    run_inner(audio_file, None, None, Arc::new(Mutex::new(())), None, None).await
}

/// Retries one canonical recording by ID. This is used by daemon IPC so a GUI
/// never needs provider credentials and cannot accidentally retry a newer row.
pub async fn run_recording(recording_id: i64) -> Result<RetryOutput> {
    run_inner(
        None,
        Some(recording_id),
        None,
        Arc::new(Mutex::new(())),
        None,
        None,
    )
    .await
}

pub async fn run_recording_with_cancel(
    recording_id: i64,
    cancel: CancellationToken,
) -> Result<RetryOutput> {
    run_inner(
        None,
        Some(recording_id),
        Some(cancel),
        Arc::new(Mutex::new(())),
        None,
        None,
    )
    .await
}

/// `provider` and `cleanup` are the daemon's when the retry started.
pub(crate) async fn run_recording_with_cancel_and_fence(
    recording_id: i64,
    cancel: CancellationToken,
    persistence_fence: Arc<Mutex<()>>,
    provider: String,
    cleanup: Cleanup,
) -> Result<RetryOutput> {
    run_inner(
        None,
        Some(recording_id),
        Some(cancel),
        persistence_fence,
        Some(provider),
        Some(cleanup),
    )
    .await
}

/// A `None` provider or cleanup reads the saved settings, as the `retry`
/// command does.
async fn run_inner(
    audio_file: Option<PathBuf>,
    requested_recording_id: Option<i64>,
    external_cancel: Option<CancellationToken>,
    persistence_fence: Arc<Mutex<()>>,
    provider: Option<String>,
    cleanup: Option<Cleanup>,
) -> Result<RetryOutput> {
    // A process-held advisory lock prevents two terminals from submitting the
    // same pending recording. The OS releases it even if the process crashes.
    let _retry_lock = tokio::task::spawn_blocking(|| {
        let db = Db::new()?;
        acquire_retry_lock(&db.path().with_file_name("retry.lock"))
    })
    .await
    .context("failed to join retry lock task")??;
    let explicit = audio_file.is_some();
    let selected = match (audio_file, requested_recording_id) {
        (Some(path), None) => (path, None, None),
        (None, Some(recording_id)) => tokio::task::spawn_blocking(move || {
            let detail = Db::new()?
                .get_recording(recording_id)?
                .ok_or_else(|| anyhow!("recording {recording_id} does not exist"))?;
            if detail.recording.status != crate::storage::RecordingStatus::Failed {
                bail!("recording {recording_id} is not failed");
            }
            let path = detail
                .recording
                .audio_path
                .ok_or_else(|| anyhow!("recording {recording_id} has no saved audio to retry"))?;
            Ok::<_, anyhow::Error>((
                PathBuf::from(path),
                Some(detail.recording.duration_ms),
                Some(recording_id),
            ))
        })
        .await
        .context("failed to join database lookup task")??,
        (None, None) => tokio::task::spawn_blocking(|| {
            let failed = Db::new()?.get_last_failed_transcription()?;
            failed
                .map(|entry| {
                    (
                        PathBuf::from(entry.audio_path),
                        Some(entry.duration_ms),
                        Some(entry.id),
                    )
                })
                .ok_or_else(|| anyhow!("no failed transcription is available to retry; pass a WAV path to retry an older recording"))
        })
        .await
        .context("failed to join database lookup task")??,
        (Some(_), Some(_)) => unreachable!("a retry has either a path or recording id"),
    };

    let requested_path = selected.0;
    // Use the original database key when retrying a pending entry. Resolving a
    // symlink here would otherwise leave that entry behind after success.
    let pending_path = (!explicit).then(|| requested_path.to_string_lossy().into_owned());
    let recorded_duration_ms = selected.1;
    let recording_id = selected.2;
    let loaded = tokio::task::spawn_blocking(move || read_wav(&requested_path))
        .await
        .context("failed to join audio reader task")??;
    let duration_ms = recorded_duration_ms.unwrap_or(loaded.duration_ms);
    let audio_path = pending_path.unwrap_or_else(|| loaded.path.to_string_lossy().into_owned());

    let config = tokio::task::spawn_blocking(utils::get_config)
        .await
        .context("failed to join configuration reader task")??;
    let provider_name =
        provider.unwrap_or_else(|| crate::provider::effective_provider(&config.api));
    let cleanup = cleanup.unwrap_or_else(|| {
        let settings =
            crate::cleanup::effective_settings(&config.cleanup, &crate::provider::runtime_path());
        let cleaner = Arc::new(Cleaner::new(crate::cleanup::model_dir(&config.cleanup)));
        if settings.enabled {
            cleaner.warm();
        }
        Cleanup {
            cleaner,
            style: settings.enabled.then_some(settings.style),
        }
    });
    let provider = config
        .api
        .providers
        .get(&provider_name)
        .ok_or_else(|| anyhow!("provider '{provider_name}' is not configured"))?;
    let model = if provider.model.is_empty() {
        "distil-large-v3".to_owned()
    } else {
        provider.model.clone()
    };
    let client = WhisperClient::new(&config.api).context("failed to configure transcription")?;
    let request = TranscriptionRequest {
        audio_data: loaded.data.into(),
        filename: audio_path.clone(),
        model: model.clone(),
        language: String::new(),
        provider: provider_name,
    };

    let cancel = external_cancel.unwrap_or_default();
    let transcription = client.transcribe(&cancel, &request);
    tokio::pin!(transcription);
    let request_started = std::time::Instant::now();
    let result = tokio::select! {
        result = &mut transcription => result,
        signal = tokio::signal::ctrl_c() => {
            cancel.cancel();
            signal.context("failed to listen for Ctrl-C")?;
            transcription.await
        }
        _ = cancel.cancelled() => transcription.await,
    };
    let latency_ms = i64::try_from(request_started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let response = match result {
        Ok(response) => response,
        Err(err) => {
            let err = err.context(format!("failed to transcribe {}", loaded.path.display()));
            if !cancel.is_cancelled() {
                let failure_path = audio_path.clone();
                let failure_error = format!("{err:#}");
                let failure_model = model.clone();
                let failure_cancel = cancel.clone();
                let failure_fence = Arc::clone(&persistence_fence);
                let saved = tokio::task::spawn_blocking(move || {
                    let db = Db::new()?;
                    let _persistence = failure_fence.lock().unwrap();
                    if failure_cancel.is_cancelled() {
                        bail!("transcription cancelled");
                    }
                    match recording_id {
                        Some(id) => db.record_retry_failure(
                            id,
                            &failure_error,
                            &failure_model,
                            Some(latency_ms),
                        ),
                        None if explicit => db
                            .save_failed_attempt(
                                duration_ms,
                                Some(&failure_path),
                                &failure_error,
                                Some(&failure_model),
                                Some(latency_ms),
                            )
                            .map(|_| ()),
                        None => Ok(()),
                    }
                })
                .await
                .context("failed to join retry persistence task")
                .and_then(|result| result);
                if let Err(save_err) = saved {
                    return Err(err.context(format!(
                        "could not track this failure for retry: {save_err:#}; audio file preserved"
                    )));
                }
            }
            return Err(err);
        }
    };

    if cancel.is_cancelled() {
        bail!("transcription cancelled");
    }

    let transcript = response.text;
    let cleaned = match cleanup.style {
        Some(style) => {
            let cleaner = Arc::clone(&cleanup.cleaner);
            let text = transcript.clone();
            let model = model.clone();
            tokio::task::spawn_blocking(move || cleaner.clean_dictation(&text, style, &model))
                .await
                .unwrap_or_else(|err| {
                    warn!(err = %err, "transcript cleanup task failed; keeping the words as heard");
                    None
                })
        }
        None => None,
    };
    let saved_text = transcript.clone();
    let saved_cleaned = cleaned.clone();
    let persistence_cancel = cancel.clone();
    let success_fence = Arc::clone(&persistence_fence);
    let saved = tokio::task::spawn_blocking(move || {
        let db = Db::new()?;
        let _persistence = success_fence.lock().unwrap();
        if persistence_cancel.is_cancelled() {
            bail!("transcription cancelled");
        }
        let text = Transcribed {
            heard: &saved_text,
            cleaned: saved_cleaned.as_deref(),
        };
        match recording_id {
            Some(recording_id) => db.save_retried_recording_attempt(
                recording_id,
                duration_ms,
                text,
                &audio_path,
                &model,
                Some(latency_ms),
            ),
            None => db.save_retried_transcript_attempt(
                duration_ms,
                text,
                &audio_path,
                &model,
                Some(latency_ms),
            ),
        }
    })
    .await
    .context("failed to join transcript persistence task")
    .and_then(|result| result)
    .context("failed to save successful transcription; audio file preserved");

    let saved_recording_id = match &saved {
        Ok(id) => *id,
        Err(_) => recording_id.unwrap_or_default(),
    };
    Ok(RetryOutput {
        text: cleaned.unwrap_or(transcript),
        recording_id: saved_recording_id,
        save_error: saved.err(),
    })
}

fn acquire_retry_lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .context("failed to open retry lock")?;
    if !file.metadata()?.is_file() {
        bail!("retry lock is not a regular file");
    }
    // SAFETY: file owns a valid descriptor for the duration of this call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            bail!("another transcription retry is already running");
        }
        return Err(err).context("failed to lock transcription retry");
    }
    Ok(file)
}

fn read_wav(path: &Path) -> Result<LoadedAudio> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("failed to open audio file {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect audio file {}", path.display()))?;
    let file_type = metadata.file_type();
    if !file_type.is_file() {
        bail!("audio path is not a regular file: {}", path.display());
    }
    if metadata.len() > MAX_AUDIO_BYTES {
        bail!(
            "audio file {} exceeds the {} MiB limit",
            path.display(),
            MAX_AUDIO_BYTES / (1024 * 1024)
        );
    }

    let mut data = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.by_ref()
        .take(MAX_AUDIO_BYTES + 1)
        .read_to_end(&mut data)
        .with_context(|| format!("failed to read audio file {}", path.display()))?;
    if data.len() as u64 > MAX_AUDIO_BYTES {
        bail!(
            "audio file {} exceeds the {} MiB limit",
            path.display(),
            MAX_AUDIO_BYTES / (1024 * 1024)
        );
    }

    let duration_ms =
        wav_duration_ms(&data).with_context(|| format!("invalid WAV file {}", path.display()))?;
    let path = std::path::absolute(path)
        .with_context(|| format!("failed to resolve audio file {}", path.display()))?;
    Ok(LoadedAudio {
        data,
        duration_ms,
        path,
    })
}

fn wav_duration_ms(data: &[u8]) -> Result<i64> {
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        bail!("missing RIFF/WAVE header");
    }
    let riff_len = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    let end = riff_len
        .checked_add(8)
        .ok_or_else(|| anyhow!("RIFF length overflows"))?;
    if end > data.len() {
        bail!("truncated RIFF data");
    }

    let mut offset = 12usize;
    let mut byte_rate = None;
    let mut data_bytes = 0u64;
    while offset
        .checked_add(8)
        .is_some_and(|header_end| header_end <= end)
    {
        let chunk_len =
            u32::from_le_bytes(data[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let body_start = offset + 8;
        let body_end = body_start
            .checked_add(chunk_len)
            .ok_or_else(|| anyhow!("WAV chunk length overflows"))?;
        if body_end > end {
            bail!("truncated WAV chunk");
        }
        match &data[offset..offset + 4] {
            b"fmt " => {
                if chunk_len < 16 {
                    bail!("WAV format chunk is too short");
                }
                let format =
                    u16::from_le_bytes(data[body_start..body_start + 2].try_into().unwrap());
                if format != 1 && format != 3 {
                    bail!("unsupported WAV format {format}; expected PCM or IEEE float");
                }
                let rate =
                    u32::from_le_bytes(data[body_start + 8..body_start + 12].try_into().unwrap());
                if rate == 0 {
                    bail!("WAV byte rate is zero");
                }
                byte_rate = Some(rate as u64);
            }
            b"data" => {
                data_bytes = data_bytes
                    .checked_add(chunk_len as u64)
                    .ok_or_else(|| anyhow!("WAV audio length overflows"))?;
            }
            _ => {}
        }
        offset = body_end
            .checked_add(chunk_len & 1)
            .ok_or_else(|| anyhow!("WAV chunk padding overflows"))?;
    }

    let byte_rate = byte_rate.ok_or_else(|| anyhow!("missing WAV format chunk"))?;
    if data_bytes == 0 {
        bail!("WAV contains no audio data");
    }
    let millis = data_bytes
        .checked_mul(1000)
        .ok_or_else(|| anyhow!("WAV duration overflows"))?
        / byte_rate;
    i64::try_from(millis).map_err(|_| anyhow!("WAV duration does not fit in milliseconds"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm_wav(data_len: u32) -> Vec<u8> {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(44 + data_len as usize, 0);
        wav
    }

    #[test]
    fn parses_pcm_wav_duration() {
        assert_eq!(wav_duration_ms(&pcm_wav(32_000)).unwrap(), 1000);
    }

    #[test]
    fn rejects_truncated_and_non_wav_data() {
        assert!(wav_duration_ms(b"not a wav").is_err());
        let mut wav = pcm_wav(32_000);
        wav.truncate(100);
        assert!(wav_duration_ms(&wav).is_err());
    }

    #[test]
    fn rejects_non_regular_inputs_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("audio.wav");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let err = read_wav(&fifo).unwrap_err();
        assert!(err.to_string().contains("not a regular file"));
    }

    #[test]
    fn retry_lock_rejects_concurrent_retry_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry.lock");
        let first = acquire_retry_lock(&path).unwrap();
        assert!(
            acquire_retry_lock(&path)
                .unwrap_err()
                .to_string()
                .contains("already running")
        );
        drop(first);
        assert!(acquire_retry_lock(&path).is_ok());
    }

    #[test]
    fn rejects_oversized_file_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.wav");
        File::create(&path)
            .unwrap()
            .set_len(MAX_AUDIO_BYTES + 1)
            .unwrap();
        assert!(read_wav(&path).unwrap_err().to_string().contains("exceeds"));
    }
}
