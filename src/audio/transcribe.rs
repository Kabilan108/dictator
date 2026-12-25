use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::glossary::{self, Vocabulary};
use crate::provider::{CheckOutcome, ProviderCheck, classify_check};
use crate::utils::ApiConfig;

pub const RETRY_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Default)]
pub struct TranscriptionRequest {
    pub audio_data: bytes::Bytes,
    pub filename: String,
    /// optional, defaults to "distil-large-v3"
    pub model: String,
    /// optional
    pub language: String,
    /// configured provider to send to; empty uses the config default
    pub provider: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TranscriptionResponse {
    pub text: String,
}

/// A transcription with whatever timing the provider gave. Times are seconds
/// from the start of the audio.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimedTranscription {
    pub text: String,
    /// OpenAI lists every word here; Siren puts them in their segments.
    pub words: Vec<TimedSpan>,
    pub segments: Vec<TimedSegment>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimedSegment {
    pub span: TimedSpan,
    pub words: Vec<TimedSpan>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimedSpan {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Deserialize)]
struct VerboseReply {
    text: String,
    #[serde(default)]
    words: Option<Vec<VerboseWord>>,
    #[serde(default)]
    segments: Option<Vec<VerboseSegment>>,
}

#[derive(Deserialize)]
struct VerboseWord {
    start: f64,
    end: f64,
    word: String,
}

#[derive(Deserialize)]
struct VerboseSegment {
    start: f64,
    end: f64,
    text: String,
    #[serde(default)]
    words: Option<Vec<VerboseWord>>,
}

impl From<VerboseReply> for TimedTranscription {
    fn from(reply: VerboseReply) -> Self {
        let spans = |words: Option<Vec<VerboseWord>>| -> Vec<TimedSpan> {
            words
                .unwrap_or_default()
                .into_iter()
                .map(|word| TimedSpan {
                    start: word.start,
                    end: word.end,
                    text: word.word,
                })
                .collect()
        };
        Self {
            text: reply.text,
            words: spans(reply.words),
            segments: reply
                .segments
                .unwrap_or_default()
                .into_iter()
                .map(|segment| TimedSegment {
                    span: TimedSpan {
                        start: segment.start,
                        end: segment.end,
                        text: segment.text,
                    },
                    words: spans(segment.words),
                })
                .collect(),
        }
    }
}

/// Why no reply came back.
enum SendError {
    /// Nothing was sent: the provider cannot be used, or it was cancelled.
    Unsent(anyhow::Error),
    Request {
        error: reqwest::Error,
        attempts: u32,
    },
    Reply(anyhow::Error),
}

impl SendError {
    fn for_dictation(self) -> anyhow::Error {
        match self {
            Self::Unsent(error) | Self::Reply(error) => error,
            Self::Request { error, attempts } => {
                error!(err = %error, attempts, "transcription request failed");
                if attempts > 1 {
                    anyhow!("request failed after {attempts} attempts: {error}")
                } else {
                    anyhow!("request failed: {error}")
                }
            }
        }
    }

    fn for_capture(self) -> anyhow::Error {
        match self {
            Self::Unsent(error) => error,
            Self::Request { error, .. } if error.is_timeout() => {
                anyhow!("the provider did not answer in time")
            }
            Self::Request { error, .. } if error.is_connect() => {
                anyhow!("the provider could not be reached")
            }
            Self::Request { .. } => anyhow!("the request to the provider failed"),
            Self::Reply(_) => anyhow!(UNREADABLE_REPLY),
        }
    }
}

const UNREADABLE_REPLY: &str = "the provider's answer could not be read";

/// What a status means, without the reply: a provider may quote the key in
/// it, and a capture's text goes into files and to other programs.
fn capture_refusal(status: reqwest::StatusCode) -> anyhow::Error {
    let status = status.as_u16();
    let meaning = match status {
        401 | 403 => "the provider refused the API key",
        404 | 405 => "the provider has no transcription service at its configured address",
        413 => "the provider says the audio is too large",
        429 => "the provider's rate limit or quota is used up",
        500..=599 => "the provider had an error",
        _ => "the provider refused the request",
    };
    anyhow!("{meaning} (status {status})")
}

/// How long one live preview may take, start to finish. A preview that
/// misses this is stale anyway.
pub const PREVIEW_TIMEOUT: Duration = Duration::from_secs(4);

/// A rolling window of a running recording, sent to `<endpoint>/preview`.
#[derive(Debug, Clone, Default)]
pub struct PreviewRequest {
    /// 16 kHz mono 16-bit WAV.
    pub audio_data: bytes::Bytes,
    /// Configured provider to send to; empty uses the config default.
    pub provider: String,
    /// Empty uses the provider's model.
    pub model: String,
    pub language: String,
    /// The dictation this preview belongs to, so the server can drop older
    /// previews of it that are still queued.
    pub session_id: String,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PreviewResponse {
    pub text: String,
    #[serde(default)]
    pub seq: u64,
    /// The server heard no speech in the window.
    #[serde(default)]
    pub gated: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PreviewOutcome {
    Ok(PreviewResponse),
    /// 409: superseded by a newer preview, preempted by a final
    /// transcription, or the model is not loaded. Nothing to show.
    Skipped,
    /// 404 or 405: the server has no preview endpoint.
    Unsupported,
}

pub struct WhisperClient {
    config: ApiConfig,
    http: reqwest::Client,
    vocabulary: Vocabulary,
}

impl WhisperClient {
    pub fn new(config: &ApiConfig) -> Result<Self> {
        if config.timeout <= 0 {
            bail!("API timeout must be > 0");
        }
        let timeout = Duration::from_secs(config.timeout as u64);
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|err| anyhow!("failed to create HTTP client: {err}"))?;
        Ok(Self {
            config: config.clone(),
            http,
            vocabulary: Vocabulary::new(glossary::glossary_path()),
        })
    }

    /// Reads the glossary from `path` instead of the data directory.
    pub fn with_glossary_path(mut self, path: std::path::PathBuf) -> Self {
        self.vocabulary = Vocabulary::new(path);
        self
    }

    fn resolve_target<'a>(
        &'a self,
        provider_override: &'a str,
        model_override: &'a str,
    ) -> Result<(&'a str, &'a crate::utils::Provider, &'a str, Option<String>)> {
        let provider_name = if provider_override.is_empty() {
            self.config.active_provider.as_str()
        } else {
            provider_override
        };
        let Some(provider) = self.config.providers.get(provider_name) else {
            bail!("provider '{provider_name}' not found");
        };
        if let Some(problem) = crate::provider::provider_problem(provider) {
            bail!("provider '{provider_name}' cannot be used: {problem}");
        }
        let model = [model_override, provider.model.as_str()]
            .into_iter()
            .find(|model| !model.is_empty())
            .unwrap_or("distil-large-v3");
        let vocabulary = if provider.send_vocabulary {
            self.vocabulary.current()
        } else {
            None
        };
        let vocabulary = vocabulary
            .map(|terms| {
                debug!(terms = terms.len(), "sending glossary vocabulary");
                serde_json::to_string(&terms)
            })
            .transpose()
            .map_err(|err| anyhow!("failed to encode vocabulary: {err}"))?;
        Ok((provider_name, provider, model, vocabulary))
    }

    pub async fn transcribe(
        &self,
        cancel: &CancellationToken,
        req: &TranscriptionRequest,
    ) -> Result<TranscriptionResponse> {
        let (status, body) = self
            .send_transcription(cancel, req, false)
            .await
            .map_err(SendError::for_dictation)?;
        if !status.is_success() {
            bail!(
                "API request failed with status {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
            );
        }
        let parsed: TranscriptionResponse = serde_json::from_slice(&body)
            .map_err(|err| anyhow!("failed to decode response: {err}"))?;

        debug!(
            length = parsed.text.len(),
            "transcription completed successfully"
        );
        Ok(parsed)
    }

    /// Asks for word times as well as text, for a capture. A provider that
    /// cannot give them is asked again for the text alone, which then comes
    /// back without times. Errors never repeat what the provider said.
    pub async fn transcribe_timed(
        &self,
        cancel: &CancellationToken,
        req: &TranscriptionRequest,
    ) -> Result<TimedTranscription> {
        let (status, body) = self
            .send_transcription(cancel, req, true)
            .await
            .map_err(SendError::for_capture)?;
        if status.is_success() {
            return serde_json::from_slice::<VerboseReply>(&body)
                .map(TimedTranscription::from)
                .map_err(|_| anyhow!(UNREADABLE_REPLY));
        }
        if !matches!(status.as_u16(), 400 | 415 | 422 | 500 | 501) {
            return Err(capture_refusal(status));
        }
        warn!(
            status = status.as_u16(),
            "provider refused word timestamps, asking for plain text"
        );
        let (status, body) = self
            .send_transcription(cancel, req, false)
            .await
            .map_err(SendError::for_capture)?;
        if !status.is_success() {
            return Err(capture_refusal(status));
        }
        let reply: TranscriptionResponse =
            serde_json::from_slice(&body).map_err(|_| anyhow!(UNREADABLE_REPLY))?;
        Ok(TimedTranscription {
            text: reply.text,
            ..TimedTranscription::default()
        })
    }

    async fn send_transcription(
        &self,
        cancel: &CancellationToken,
        req: &TranscriptionRequest,
        word_times: bool,
    ) -> Result<(reqwest::StatusCode, Vec<u8>), SendError> {
        let cancelled = || SendError::Unsent(anyhow!("transcription cancelled"));
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        debug!(filename = %req.filename, "starting transcription request");

        let (provider_name, provider, model, vocabulary) = self
            .resolve_target(&req.provider, &req.model)
            .map_err(SendError::Unsent)?;
        let url = normalize_endpoint(&provider.endpoint);

        let mut attempts = 0;
        let resp = loop {
            attempts += 1;
            let mut form =
                build_form(req, model, vocabulary.as_deref()).map_err(SendError::Unsent)?;
            if word_times {
                form = form
                    .text("response_format", "verbose_json")
                    .text("timestamp_granularities[]", "word");
            }
            debug!(url = %url, provider = provider_name, model = %model, attempt = attempts, "sending request");

            let send = self
                .http
                .post(&url)
                .bearer_auth(&provider.key)
                .multipart(form)
                .send();

            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(cancelled()),
                result = send => result,
            };

            match result {
                Ok(resp) => break resp,
                Err(err) if attempts == 1 && never_reached_server(&err) => {
                    warn!(
                        attempt = attempts,
                        err = %describe_request_error(&err),
                        "could not connect, retrying"
                    );
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(cancelled()),
                        _ = tokio::time::sleep(RETRY_DELAY) => {}
                    }
                }
                Err(error) => return Err(SendError::Request { error, attempts }),
            }
        };

        let status = resp.status();
        let limit = if status.is_success() {
            MAX_RESPONSE_BYTES
        } else {
            MAX_ERROR_BYTES
        };
        let body = read_response(cancel, resp, limit)
            .await
            .map_err(SendError::Reply)?;
        Ok((status, body))
    }

    /// Sends one live preview: a single attempt with its own short timeout.
    /// Cancelling `cancel` drops the request at once, mid-send or mid-body.
    pub async fn transcribe_preview(
        &self,
        cancel: &CancellationToken,
        req: &PreviewRequest,
    ) -> Result<PreviewOutcome> {
        if cancel.is_cancelled() {
            bail!("preview cancelled");
        }
        let (_, provider, model, vocabulary) = self.resolve_target(&req.provider, &req.model)?;

        let mut form = Form::new()
            .part(
                "file",
                Part::stream_with_length(req.audio_data.clone(), req.audio_data.len() as u64)
                    .file_name("preview.wav")
                    .mime_str("audio/wav")
                    .map_err(|e| anyhow!("failed to create form file: {e}"))?,
            )
            .text("model", model.to_owned())
            .text("session_id", req.session_id.clone())
            .text("seq", req.seq.to_string());
        if !req.language.is_empty() {
            form = form.text("language", req.language.clone());
        }
        if let Some(terms) = vocabulary {
            form = form.text("vocabulary", terms);
        }

        let send = self
            .http
            .post(preview_endpoint(&provider.endpoint))
            .bearer_auth(&provider.key)
            .multipart(form)
            .timeout(PREVIEW_TIMEOUT)
            .send();
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("preview cancelled"),
            result = send => result.map_err(|err| anyhow!("preview request failed: {}", describe_request_error(&err)))?,
        };
        match response.status().as_u16() {
            404 | 405 => return Ok(PreviewOutcome::Unsupported),
            409 => return Ok(PreviewOutcome::Skipped),
            _ => {}
        }
        let status = response.status();
        let limit = if status.is_success() {
            MAX_RESPONSE_BYTES
        } else {
            MAX_ERROR_BYTES
        };
        let body = read_response(cancel, response, limit).await?;
        if !status.is_success() {
            bail!(
                "preview failed with status {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
            );
        }
        let parsed: PreviewResponse = serde_json::from_slice(&body)
            .map_err(|err| anyhow!("failed to decode preview: {err}"))?;
        Ok(PreviewOutcome::Ok(parsed))
    }

    /// Sends `provider_name` an authenticated request with no audio, so a
    /// refused key or a dead endpoint shows before a recording is lost to it.
    pub async fn check(&self, provider_name: &str) -> ProviderCheck {
        let mut check = ProviderCheck {
            provider: provider_name.to_string(),
            host: String::new(),
            outcome: CheckOutcome::Unusable,
            status: None,
            latency_ms: 0,
            message: String::new(),
        };
        let Some(provider) = self.config.providers.get(provider_name) else {
            check.message = format!("provider '{provider_name}' is not configured");
            return check;
        };
        let url = normalize_endpoint(&provider.endpoint);
        check.host = reqwest::Url::parse(&url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_default();
        if let Some(problem) = crate::provider::provider_problem(provider) {
            check.message = problem;
            return check;
        }
        let model = if provider.model.is_empty() {
            "distil-large-v3"
        } else {
            provider.model.as_str()
        };
        let started = std::time::Instant::now();
        let sent = self
            .http
            .post(&url)
            .bearer_auth(&provider.key)
            .multipart(Form::new().text("model", model.to_string()))
            .timeout(CHECK_TIMEOUT)
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(err) => {
                check.latency_ms = started.elapsed().as_millis() as u64;
                check.outcome = CheckOutcome::Unreachable;
                check.message = describe_request_error(&err);
                return check;
            }
        };
        let status = response.status().as_u16();
        let body = read_response(&CancellationToken::new(), response, MAX_ERROR_BYTES)
            .await
            .unwrap_or_default();
        check.latency_ms = started.elapsed().as_millis() as u64;
        check.status = Some(status);
        (check.outcome, check.message) = classify_check(status, &body);
        debug!(provider = provider_name, status, outcome = ?check.outcome, "provider check");
        check
    }
}

const CHECK_TIMEOUT: Duration = Duration::from_secs(8);

/// A short reason a request got no answer: what failed and the root cause.
pub fn describe_request_error(error: &reqwest::Error) -> String {
    let kind = if error.is_timeout() {
        "timed out"
    } else if error.is_connect() {
        "connection failed"
    } else if error.is_builder() {
        "invalid endpoint"
    } else {
        "request failed"
    };
    let mut source: &dyn std::error::Error = error;
    while let Some(next) = source.source() {
        source = next;
    }
    format!("{kind}: {source}")
}

/// Only a request that never reached the provider is safe to send again. After
/// a timeout or any failure once the body was sent, the provider may still be
/// transcribing, and a resend would queue a second inference behind the first.
fn never_reached_server(err: &reqwest::Error) -> bool {
    err.is_connect() && !err.is_timeout()
}

// Even a long dictation should fit comfortably within this limit. Bound both
// successful and failed provider replies before allocating the entire body.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;

async fn read_response(
    cancel: &CancellationToken,
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        bail!("API response exceeds {limit} bytes");
    }
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("transcription cancelled"),
            chunk = response.chunk() => chunk?,
        };
        let Some(chunk) = chunk else { return Ok(body) };
        if chunk.len() > limit - body.len() {
            bail!("API response exceeds {limit} bytes");
        }
        body.extend_from_slice(&chunk);
    }
}

fn build_form(req: &TranscriptionRequest, model: &str, vocabulary: Option<&str>) -> Result<Form> {
    let file = Part::stream_with_length(req.audio_data.clone(), req.audio_data.len() as u64)
        .file_name(
            std::path::Path::new(&req.filename)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("recording.wav")
                .to_owned(),
        )
        .mime_str("application/octet-stream")
        .map_err(|e| anyhow!("failed to create form file: {e}"))?;

    let mut form = Form::new()
        .part("file", file)
        .text("model", model.to_string());

    if !req.language.is_empty() {
        form = form.text("language", req.language.clone());
    }
    if let Some(vocabulary) = vocabulary {
        form = form.text("vocabulary", vocabulary.to_owned());
    }

    Ok(form)
}

pub fn normalize_endpoint(endpoint: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(endpoint) else {
        // Request construction reports invalid URLs with reqwest's error.
        return endpoint.to_owned();
    };
    let path = url.path().trim_end_matches('/');
    let path = if path.ends_with("/transcriptions") {
        path.to_owned()
    } else if path.ends_with("/v1/audio") {
        format!("{path}/transcriptions")
    } else if path.ends_with("/v1") {
        format!("{path}/audio/transcriptions")
    } else {
        format!("{path}/v1/audio/transcriptions")
    };
    url.set_path(&path);
    url.into()
}

/// The preview endpoint beside a provider's transcription endpoint:
/// `.../v1/audio/transcriptions` becomes `.../v1/audio/transcriptions/preview`.
pub fn preview_endpoint(endpoint: &str) -> String {
    let normalized = normalize_endpoint(endpoint);
    let Ok(mut url) = reqwest::Url::parse(&normalized) else {
        return format!("{normalized}/preview");
    };
    let path = format!("{}/preview", url.path());
    url.set_path(&path);
    url.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mock_provider(
        response: Vec<u8>,
        stall: bool,
    ) -> (
        WhisperClient,
        tokio::sync::oneshot::Receiver<()>,
        tokio::task::JoinHandle<Vec<u8>>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = crate::utils::default_config().api;
        let provider = config.providers.get_mut("openai").unwrap();
        provider.endpoint = format!("http://{}", listener.local_addr().unwrap());
        provider.key = "test-key".into();
        let (sent, received) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut request = vec![0; length];
            reader.read_exact(&mut request).await.unwrap();
            reader.get_mut().write_all(&response).await.unwrap();
            let _ = sent.send(());
            if stall {
                std::future::pending::<()>().await;
            }
            request
        });
        (WhisperClient::new(&config).unwrap(), received, task)
    }

    fn request() -> TranscriptionRequest {
        TranscriptionRequest {
            audio_data: bytes::Bytes::from_static(b"test audio"),
            filename: "sample.wav".into(),
            model: "test-model".into(),
            language: "en".into(),
            provider: String::new(),
        }
    }

    #[tokio::test]
    async fn request_provider_overrides_the_config_default() {
        let body = br#"{"text":"routed"}"#;
        let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        let (mut client, _, server) =
            mock_provider([response.as_bytes(), body].concat(), false).await;
        client.config.providers.insert(
            "unreachable".into(),
            crate::utils::Provider {
                endpoint: "http://127.0.0.1:1".into(),
                key: "k".into(),
                ..Default::default()
            },
        );
        client.config.providers.insert(
            "keyless".into(),
            crate::utils::Provider {
                endpoint: "http://127.0.0.1:1".into(),
                key: "${env:DICTATOR_TEST_UNSET_KEY}".into(),
                ..Default::default()
            },
        );
        client.config.active_provider = "unreachable".into();

        let mut routed = request();
        routed.provider = "openai".into();
        let result = client
            .transcribe(&CancellationToken::new(), &routed)
            .await
            .unwrap();
        assert_eq!(result.text, "routed");
        server.await.unwrap();

        for (provider, expected) in [
            (
                "keyless",
                "provider 'keyless' cannot be used: DICTATOR_TEST_UNSET_KEY is not set in the daemon's environment",
            ),
            ("gone", "provider 'gone' not found"),
        ] {
            let mut rejected = request();
            rejected.provider = provider.into();
            let error = client
                .transcribe(&CancellationToken::new(), &rejected)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(error, expected);
        }
    }

    #[tokio::test]
    async fn check_sends_no_audio_and_reports_a_refused_key() {
        let body = br#"{"detail":"Invalid token."}"#;
        let response = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let (mut client, _, server) =
            mock_provider([response.as_bytes(), body].concat(), false).await;
        let check = client.check("openai").await;
        assert_eq!(check.outcome, CheckOutcome::KeyRejected);
        assert_eq!(check.status, Some(401));
        assert_eq!(check.message, "Invalid token.");
        assert_eq!(check.host, "127.0.0.1");
        let multipart = String::from_utf8(server.await.unwrap()).unwrap();
        assert!(multipart.contains("name=\"model\""));
        assert!(!multipart.contains("filename="));

        client.config.providers.insert(
            "keyless".into(),
            crate::utils::Provider {
                endpoint: "http://127.0.0.1:1".into(),
                key: "${env:DICTATOR_TEST_UNSET_KEY}".into(),
                ..Default::default()
            },
        );
        client.config.providers.insert(
            "down".into(),
            crate::utils::Provider {
                endpoint: "http://127.0.0.1:1".into(),
                key: "k".into(),
                ..Default::default()
            },
        );
        for (provider, outcome) in [
            ("keyless", CheckOutcome::Unusable),
            ("gone", CheckOutcome::Unusable),
            ("down", CheckOutcome::Unreachable),
        ] {
            let check = client.check(provider).await;
            assert_eq!(check.outcome, outcome, "{provider}");
            assert!(!check.message.is_empty(), "{provider}");
        }
    }

    #[tokio::test]
    async fn multipart_roundtrip() {
        let body = br#"{"text":"hello"}"#;
        let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        let (client, _, server) = mock_provider([response.as_bytes(), body].concat(), false).await;
        let result = client
            .transcribe(&CancellationToken::new(), &request())
            .await
            .unwrap();
        assert_eq!(result.text, "hello");
        let multipart = String::from_utf8(server.await.unwrap()).unwrap();
        for expected in [
            "test audio",
            "sample.wav",
            "test-model",
            "name=\"language\"",
            "en",
        ] {
            assert!(multipart.contains(expected), "missing {expected}");
        }
    }

    fn form_field(multipart: &str, name: &str) -> Option<String> {
        let header = format!("name=\"{name}\"\r\n\r\n");
        let start = multipart.find(&header)? + header.len();
        let end = multipart[start..].find("\r\n")?;
        Some(multipart[start..start + end].to_string())
    }

    #[tokio::test]
    async fn vocabulary_field_follows_provider_flag_and_glossary_file() {
        /// name, send_vocabulary, stored terms (None: no file), expected field
        type Case = (
            &'static str,
            bool,
            Option<&'static [&'static str]>,
            Option<&'static str>,
        );
        let cases: &[Case] = &[
            ("flag off", false, Some(&["Claude"]), None),
            ("file missing", true, None, None),
            ("empty list disables boosting", true, Some(&[]), Some("[]")),
            (
                "terms in order",
                true,
                Some(&["Claude", "tmux"]),
                Some(r#"["Claude","tmux"]"#),
            ),
        ];
        for (name, send_vocabulary, terms, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("glossary.json");
            if let Some(terms) = terms {
                std::fs::write(
                    &path,
                    serde_json::to_vec(&serde_json::json!({"version": 1, "terms": terms})).unwrap(),
                )
                .unwrap();
            }
            let body = br#"{"text":"hello"}"#;
            let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            let (mut client, _, server) =
                mock_provider([response.as_bytes(), body].concat(), false).await;
            client
                .config
                .providers
                .get_mut("openai")
                .unwrap()
                .send_vocabulary = *send_vocabulary;
            let client = client.with_glossary_path(path);

            client
                .transcribe(&CancellationToken::new(), &request())
                .await
                .unwrap();
            let multipart = String::from_utf8(server.await.unwrap()).unwrap();
            assert_eq!(
                form_field(&multipart, "vocabulary").as_deref(),
                *expected,
                "{name}"
            );
            assert_eq!(
                form_field(&multipart, "model").as_deref(),
                Some("test-model")
            );
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_stalled_success_and_error_bodies() {
        for status in ["200 OK", "500 Internal Server Error"] {
            let response = format!("HTTP/1.1 {status}\r\nContent-Length: 100\r\n\r\nx");
            let (client, sent, server) = mock_provider(response.into_bytes(), true).await;
            let cancel = CancellationToken::new();
            let task_cancel = cancel.clone();
            let task =
                tokio::spawn(async move { client.transcribe(&task_cancel, &request()).await });
            sent.await.unwrap();
            cancel.cancel();
            let result = tokio::time::timeout(Duration::from_millis(500), task)
                .await
                .unwrap()
                .unwrap();
            server.abort();
            let _ = server.await;
            assert!(result.unwrap_err().to_string().contains("cancelled"));
        }
    }

    #[tokio::test]
    async fn rejects_oversized_declared_and_streamed_bodies() {
        let declared = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_RESPONSE_BYTES + 1
        );
        let chunked = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            MAX_RESPONSE_BYTES + 1,
            "x".repeat(MAX_RESPONSE_BYTES + 1)
        );
        for response in [declared, chunked] {
            let (client, _, server) = mock_provider(response.into_bytes(), false).await;
            let result = client
                .transcribe(&CancellationToken::new(), &request())
                .await;
            assert!(result.unwrap_err().to_string().contains("exceeds"));
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn already_cancelled_request_does_not_connect() {
        let (client, _, server) = mock_provider(Vec::new(), false).await;
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(
            client
                .transcribe(&cancel, &request())
                .await
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
        assert!(!server.is_finished());
        server.abort();
        let _ = server.await;
    }

    fn client_for(endpoint: String, timeout_secs: i64) -> WhisperClient {
        let mut config = crate::utils::default_config().api;
        config.timeout = timeout_secs;
        let provider = config.providers.get_mut("openai").unwrap();
        provider.endpoint = endpoint;
        provider.key = "test-key".into();
        WhisperClient::new(&config).unwrap()
    }

    /// Accepts connections, reads one request each, and never replies.
    async fn silent_provider() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&accepted);
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buffer = vec![0; 64 * 1024];
                    while stream.read(&mut buffer).await.is_ok_and(|read| read > 0) {}
                });
            }
        });
        (endpoint, accepted)
    }

    #[tokio::test]
    async fn timeout_after_sending_is_not_retried() {
        let (endpoint, accepted) = silent_provider().await;
        let client = client_for(endpoint, 1);
        let started = std::time::Instant::now();
        let error = client
            .transcribe(&CancellationToken::new(), &request())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("request failed: "), "{error}");
        assert!(started.elapsed() < Duration::from_millis(1900));
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn closed_connection_after_sending_is_not_retried() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            drop(reader);
            // A second connection would mean the request was sent again.
            tokio::time::timeout(Duration::from_millis(1500), listener.accept())
                .await
                .is_ok()
        });
        let error = client_for(endpoint, 10)
            .transcribe(&CancellationToken::new(), &request())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("request failed: "), "{error}");
        assert!(!server.await.unwrap(), "request was retried");
    }

    #[tokio::test]
    async fn refused_connection_is_retried_once() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let client = client_for(format!("http://{address}"), 10);
        // The provider comes up during the retry delay.
        let server = tokio::spawn(async move {
            tokio::time::sleep(RETRY_DELAY / 3).await;
            let listener = tokio::net::TcpListener::bind(address).await.unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            let reply = br#"{"text":"second try"}"#;
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", reply.len());
            reader.get_mut().write_all(head.as_bytes()).await.unwrap();
            reader.get_mut().write_all(reply).await.unwrap();
        });
        let result = client
            .transcribe(&CancellationToken::new(), &request())
            .await
            .unwrap();
        assert_eq!(result.text, "second try");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connect_error_is_classified_as_never_sent() {
        let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let error = reqwest::Client::new()
            .get(format!("http://{address}"))
            .send()
            .await
            .unwrap_err();
        assert!(never_reached_server(&error), "{error:?}");
    }

    fn preview_request() -> PreviewRequest {
        PreviewRequest {
            audio_data: bytes::Bytes::from_static(b"RIFF preview audio"),
            provider: String::new(),
            model: "test-model".into(),
            language: "en".into(),
            session_id: "42".into(),
            seq: 7,
        }
    }

    /// A provider that answers one request with `response` and reports the
    /// request line and body it got.
    async fn mock_preview(
        response: String,
    ) -> (WhisperClient, tokio::task::JoinHandle<(String, String)>) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = client_for(format!("http://{}", listener.local_addr().unwrap()), 60);
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).await.unwrap();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            (request_line, String::from_utf8_lossy(&body).into_owned())
        });
        (client, task)
    }

    fn reply(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn preview_endpoint_sits_beside_the_transcription_endpoint() {
        for (endpoint, expected) in [
            (
                "https://x.dev/v1/audio/transcriptions",
                "https://x.dev/v1/audio/transcriptions/preview",
            ),
            (
                "https://x.dev/v1/audio/transcriptions/",
                "https://x.dev/v1/audio/transcriptions/preview",
            ),
            (
                "http://siren:8000",
                "http://siren:8000/v1/audio/transcriptions/preview",
            ),
            (
                "https://x.dev/v1?region=us",
                "https://x.dev/v1/audio/transcriptions/preview?region=us",
            ),
            (
                "https://x.dev/custom/transcriptions",
                "https://x.dev/custom/transcriptions/preview",
            ),
        ] {
            assert_eq!(preview_endpoint(endpoint), expected, "{endpoint}");
        }
    }

    #[tokio::test]
    async fn preview_posts_the_window_and_returns_its_text() {
        let (client, server) = mock_preview(reply(
            "200 OK",
            r#"{"text":"Hello wor","seq":7,"gated":false,"latency_ms":40}"#,
        ))
        .await;
        let outcome = client
            .transcribe_preview(&CancellationToken::new(), &preview_request())
            .await
            .unwrap();
        assert_eq!(
            outcome,
            PreviewOutcome::Ok(PreviewResponse {
                text: "Hello wor".into(),
                seq: 7,
                gated: false,
            })
        );
        let (request_line, multipart) = server.await.unwrap();
        assert!(
            request_line.starts_with("POST /v1/audio/transcriptions/preview "),
            "{request_line}"
        );
        for (name, value) in [
            ("model", "test-model"),
            ("language", "en"),
            ("session_id", "42"),
            ("seq", "7"),
        ] {
            assert_eq!(
                form_field(&multipart, name).as_deref(),
                Some(value),
                "{name}"
            );
        }
        assert!(multipart.contains("filename=\"preview.wav\""));
        assert!(multipart.contains("RIFF preview audio"));
        assert_eq!(form_field(&multipart, "vocabulary"), None);
    }

    #[tokio::test]
    async fn preview_sends_the_glossary_when_the_provider_asks_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("glossary.json");
        std::fs::write(&path, r#"{"version":1,"terms":["Siren"]}"#).unwrap();
        let (mut client, server) =
            mock_preview(reply("200 OK", r#"{"text":"","seq":7,"gated":true}"#)).await;
        client
            .config
            .providers
            .get_mut("openai")
            .unwrap()
            .send_vocabulary = true;
        let client = client.with_glossary_path(path);
        let outcome = client
            .transcribe_preview(&CancellationToken::new(), &preview_request())
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            PreviewOutcome::Ok(PreviewResponse { gated: true, .. })
        ));
        let (_, multipart) = server.await.unwrap();
        assert_eq!(
            form_field(&multipart, "vocabulary").as_deref(),
            Some(r#"["Siren"]"#)
        );
    }

    #[tokio::test]
    async fn preview_statuses_map_to_outcomes() {
        for (status, expected) in [
            ("409 Conflict", Some(PreviewOutcome::Skipped)),
            ("404 Not Found", Some(PreviewOutcome::Unsupported)),
            ("405 Method Not Allowed", Some(PreviewOutcome::Unsupported)),
            ("500 Internal Server Error", None),
        ] {
            let (client, server) = mock_preview(reply(status, r#"{"detail":"preempted"}"#)).await;
            let result = client
                .transcribe_preview(&CancellationToken::new(), &preview_request())
                .await;
            match expected {
                Some(expected) => assert_eq!(result.unwrap(), expected, "{status}"),
                None => {
                    let error = result.unwrap_err().to_string();
                    assert!(error.contains("500"), "{status}: {error}");
                }
            }
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn preview_cancellation_drops_the_request_at_once() {
        let (client, _, server) = mock_provider(
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{".to_vec(),
            true,
        )
        .await;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = client
            .transcribe_preview(&cancel, &preview_request())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert!(
            !server.is_finished(),
            "an already-cancelled preview never connects"
        );

        // A stalled body and a server that never answers both stop at the cancel.
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            client
                .transcribe_preview(&task_cancel, &preview_request())
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("the cancel did not interrupt the stalled body")
            .unwrap();
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        server.abort();

        let (endpoint, accepted) = silent_provider().await;
        let client = client_for(endpoint, 60);
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            client
                .transcribe_preview(&task_cancel, &preview_request())
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("the cancel did not interrupt the send")
            .unwrap();
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn refused_preview_is_not_retried() {
        let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let started = std::time::Instant::now();
        let error = client_for(format!("http://{address}"), 60)
            .transcribe_preview(&CancellationToken::new(), &preview_request())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("connection failed"), "{error}");
        assert!(
            started.elapsed() < RETRY_DELAY,
            "the preview waited to retry"
        );
    }

    #[test]
    fn normalizes_endpoints() {
        assert_eq!(
            normalize_endpoint("https://x.dev/v1/?region=us"),
            "https://x.dev/v1/audio/transcriptions?region=us"
        );
        assert_eq!(
            normalize_endpoint("https://x.dev/custom/transcriptions/"),
            "https://x.dev/custom/transcriptions"
        );
        assert_eq!(
            normalize_endpoint("https://api.openai.com/v1/audio/transcriptions"),
            "https://api.openai.com/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_endpoint("https://x.dev/v1/audio"),
            "https://x.dev/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_endpoint("https://x.dev/v1"),
            "https://x.dev/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_endpoint("https://x.dev"),
            "https://x.dev/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_endpoint("https://x.dev/custom/transcriptions"),
            "https://x.dev/custom/transcriptions"
        );
    }
}
