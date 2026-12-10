use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::audio::{
    CaptureSummary, LevelSample, PreviewAudio, PreviewOutcome, PreviewRequest, Recorder,
    StopOutcome, TranscriptionRequest, WhisperClient, write_audio_data,
};
use crate::cleanup::{self, Cleaner, CleanupStatus};
use crate::ipc::{self, CommandHandler, DaemonState, Server, StatusData};
use crate::notifier::Notifier;
use crate::preview::{self, PreviewSource};
use crate::provider::{self, ProviderCheck, ProviderSelector, ProviderSummary};
use crate::storage::{Db, Transcribed};
use crate::typing::Typer;
use crate::utils::{CleanupStyle, Config, NotificationMode, get_path_to_recording};
use crate::visual::{self, PreviewEvent, Sink, SocketSink, StateEvent, StateValue};

pub const ERROR_DISPLAY_DURATION: Duration = Duration::from_secs(5);
pub const OSD_METER_UPDATE_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 30);
const SYSTEM_BUS_TIMEOUT: Duration = Duration::from_secs(5);

struct State {
    state: DaemonState,
    last_error: Option<String>,
    recording_duration: Duration,
    operation: Option<Operation>,
    next_operation_id: u64,
    revision: u64,
}

impl State {
    fn matches_operation(&self, operation_id: u64) -> bool {
        self.operation
            .as_ref()
            .is_some_and(|operation| operation.id == operation_id)
    }

    fn claim_recording(
        &mut self,
        expected_operation_id: Option<u64>,
        recording_duration: Duration,
    ) -> Option<(Operation, u64)> {
        if self.state != DaemonState::Recording {
            return None;
        }
        let operation = self.operation.as_ref()?.clone();
        if expected_operation_id.is_some_and(|expected| expected != operation.id) {
            return None;
        }
        // Under the state lock, so no preview is published after this.
        operation.preview_cancel.cancel();
        self.state = DaemonState::Transcribing;
        self.recording_duration = recording_duration;
        self.revision = self.revision.wrapping_add(1);
        Some((operation, self.revision))
    }

    fn start_typing(&mut self, operation_id: u64, text: &str) -> Option<u64> {
        let operation = self
            .operation
            .as_mut()
            .filter(|operation| operation.id == operation_id)?;
        operation.text = text.to_owned();
        self.state = DaemonState::Typing;
        self.revision = self.revision.wrapping_add(1);
        Some(self.revision)
    }

    fn finish_operation(&mut self, operation_id: u64) -> Option<u64> {
        if !self.matches_operation(operation_id) {
            return None;
        }
        self.state = DaemonState::Idle;
        self.last_error = None;
        self.recording_duration = Duration::ZERO;
        self.operation = None;
        self.revision = self.revision.wrapping_add(1);
        Some(self.revision)
    }

    fn reset_error(&mut self, error_revision: u64) -> Option<u64> {
        if self.state != DaemonState::Error || self.revision != error_revision {
            return None;
        }
        self.state = DaemonState::Idle;
        self.last_error = None;
        self.recording_duration = Duration::ZERO;
        self.revision = self.revision.wrapping_add(1);
        Some(self.revision)
    }
}

#[derive(Clone)]
struct Operation {
    id: u64,
    cancel: CancellationToken,
    /// Stops the recording's live previews: on stop, before the final
    /// transcription starts, and with `cancel`.
    preview_cancel: CancellationToken,
    /// Chosen when the recording or retry started; a later switch applies to
    /// the next one.
    provider: String,
    /// The cleanup style, read when the recording or retry started; `None`
    /// when cleanup is off.
    cleanup: Option<CleanupStyle>,
    /// What the operation pastes, once it is typing.
    text: String,
}

impl Operation {
    fn new(id: u64, cancel: CancellationToken, provider: String) -> Self {
        Self {
            id,
            preview_cancel: cancel.child_token(),
            cancel,
            provider,
            cleanup: None,
            text: String::new(),
        }
    }
}

/// What every saved attempt of one dictation records.
struct Dictation<'a> {
    duration: Duration,
    audio_path: &'a str,
    provider: &'a str,
}

struct PipelineTask {
    operation_id: u64,
    task: JoinHandle<()>,
}

#[derive(Clone, Copy)]
struct NotificationUpdate {
    state: DaemonState,
    revision: u64,
}

struct MeterPublisher {
    tx: watch::Sender<LevelSample>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct TerminalRecording {
    id: Option<i64>,
    generation: u64,
}

pub struct Daemon {
    config: Config,
    recorder: Recorder,
    transcriber: WhisperClient,
    providers: ProviderSelector,
    cleaner: Arc<Cleaner>,
    notifier: Notifier,
    visual_sink: RwLock<Sink>,
    typer: Typer,
    db: Mutex<Option<Db>>,

    state: RwLock<State>,
    command_lock: Mutex<()>,
    start_time: Instant,
    stop_notify: Notify,
    shutdown_cancel: CancellationToken,
    notification_tx: watch::Sender<NotificationUpdate>,
    terminal_recording: Mutex<TerminalRecording>,
    latest_level: Mutex<LevelSample>,
    recovered_retry_text: Mutex<Option<String>>,
    retry_persistence_fence: Arc<Mutex<()>>,

    meter: Mutex<Option<MeterPublisher>>,
    recording_timeout: Mutex<Option<(u64, CancellationToken)>>,
    error_timeout: Mutex<Option<(u64, CancellationToken)>>,
    pipeline: Mutex<Option<PipelineTask>>,
    background_tasks: Mutex<JoinSet<()>>,
    runtime: tokio::runtime::Handle,
}

impl Daemon {
    pub async fn new(cfg: Config) -> Result<Arc<Self>> {
        let recorder = Recorder::new(cfg.audio.clone())
            .map_err(|e| anyhow!("failed to create recorder: {e}"))?;

        let transcriber = WhisperClient::new(&cfg.api)
            .map_err(|e| anyhow!("failed to create transcription client: {e}"))?;
        let providers = ProviderSelector::load(&cfg.api, provider::runtime_path());
        info!(provider = %providers.active(), "transcription provider");
        let cleaner = Arc::new(Cleaner::new(cleanup::model_dir(&cfg.cleanup)));
        let settings = cleanup::effective_settings(&cfg.cleanup, providers.runtime_path());
        match cleanup::bundle_problem(cleaner.folder()) {
            None => info!(
                enabled = settings.enabled,
                style = ?settings.style,
                folder = %cleaner.folder().display(),
                "transcript cleanup"
            ),
            Some(problem) => info!(
                enabled = settings.enabled,
                folder = %cleaner.folder().display(),
                %problem,
                "transcript cleanup unavailable; transcripts are pasted as heard"
            ),
        }

        let notifier = if cfg.notifications == NotificationMode::Off {
            Notifier::Noop
        } else {
            Notifier::desktop().await
        };

        let typer = Typer::new()
            .map_err(|e| anyhow!("failed to create typer: {e}"))?
            .with_config(cfg.typing.clone());

        let db = tokio::task::spawn_blocking(Db::new)
            .await
            .map_err(|e| anyhow!("failed to create database: {e}"))?
            .map_err(|e| anyhow!("failed to create database: {e}"))?;

        let (notification_tx, _) = watch::channel(NotificationUpdate {
            state: DaemonState::Idle,
            revision: 0,
        });

        Ok(Arc::new(Self {
            config: cfg,
            recorder,
            transcriber,
            providers,
            cleaner,
            notifier,
            visual_sink: RwLock::new(Sink::Noop),
            typer,
            db: Mutex::new(Some(db)),
            state: RwLock::new(State {
                state: DaemonState::Idle,
                last_error: None,
                recording_duration: Duration::ZERO,
                operation: None,
                next_operation_id: 0,
                revision: 0,
            }),
            command_lock: Mutex::new(()),
            start_time: Instant::now(),
            stop_notify: Notify::new(),
            shutdown_cancel: CancellationToken::new(),
            notification_tx,
            terminal_recording: Mutex::new(TerminalRecording::default()),
            latest_level: Mutex::new(LevelSample::default()),
            recovered_retry_text: Mutex::new(None),
            retry_persistence_fence: Arc::new(Mutex::new(())),
            meter: Mutex::new(None),
            recording_timeout: Mutex::new(None),
            error_timeout: Mutex::new(None),
            pipeline: Mutex::new(None),
            background_tasks: Mutex::new(JoinSet::new()),
            runtime: tokio::runtime::Handle::current(),
        }))
    }

    pub async fn run(self: &Arc<Self>) -> Result<()> {
        debug!("starting dictator daemon");

        let initial = self.state.read().unwrap().state;
        self.update_notification_state(initial)
            .await
            .map_err(|e| anyhow!("failed to show initial notification: {e}"))?;
        self.start_notification_worker();
        self.start_osd();
        if let Err(err) = self.recorder.start_warm_microphone() {
            warn!(err = %format!("{err:#}"), "recordings will use cold starts");
        }
        self.start_sleep_watcher();

        let handler: Arc<dyn CommandHandler> = Arc::new(Arc::clone(self));
        let server = Arc::new(Server::new(handler));
        if let Err(err) = server.start().await {
            self.shutdown_cancel.cancel();
            let _ = self.shutdown().await;
            return Err(anyhow!("failed to start IPC server: {err}"));
        }

        let result = self.run_inner().await;

        self.shutdown_cancel.cancel();
        let stop_result = server
            .stop()
            .await
            .map_err(|err| anyhow!("failed to stop IPC server: {err}"));
        if let Err(err) = &stop_result {
            error!(err = %err, "failed to stop IPC server");
        }

        let shutdown_result = self.shutdown().await;
        result.and(stop_result).and(shutdown_result)
    }

    async fn run_inner(self: &Arc<Self>) -> Result<()> {
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

        info!("dictator daemon started successfully");

        tokio::select! {
            _ = sigint.recv() => debug!(signal = "SIGINT", "received signal"),
            _ = sigterm.recv() => debug!(signal = "SIGTERM", "received signal"),
            _ = self.stop_notify.notified() => debug!("daemon stop requested"),
        }

        Ok(())
    }

    pub fn stop(&self) {
        self.stop_notify.notify_one();
    }

    async fn shutdown(self: &Arc<Self>) -> Result<()> {
        debug!("shutting down daemon");

        self.shutdown_cancel.cancel();
        self.cancel_recording_timeout(None);
        self.cancel_error_timeout(None);
        let mut last_err: Option<anyhow::Error> = None;
        let shutdown_daemon = Arc::clone(self);
        let fenced = tokio::task::spawn_blocking(move || {
            let _command = shutdown_daemon.command_lock.lock().unwrap();
            let mut state = shutdown_daemon.state.write().unwrap();
            if let Some(operation) = state.operation.take() {
                operation.cancel.cancel();
            }
            state.revision = state.revision.wrapping_add(1);
        })
        .await;
        if let Err(err) = fenced {
            error!(err = %err, "failed to clear active operation during shutdown");
            last_err = Some(err.into());
        }

        let pipeline = self.pipeline.lock().unwrap().take();
        if let Some(pipeline) = pipeline
            && let Err(err) = pipeline.task.await
        {
            error!(operation_id = pipeline.operation_id, err = %err, "dictation pipeline task failed");
            last_err = Some(err.into());
        }

        self.drain_background_tasks().await;

        let close_daemon = Arc::clone(self);
        let recorder_result = tokio::task::spawn_blocking(move || {
            if close_daemon.recorder.is_recording() {
                close_daemon.recorder.cancel()?;
            }
            close_daemon.recorder.close()
        })
        .await;
        if let Err(err) = recorder_result
            .map_err(anyhow::Error::from)
            .and_then(|result| result)
        {
            error!(err = %err, "failed to close recorder");
            last_err = Some(err);
        }

        if let Err(err) = self.notifier.close().await {
            error!(err = %err, "failed to close notifier");
            last_err = Some(err);
        }

        self.stop_osd_meter_publisher().await;
        let sink = std::mem::replace(&mut *self.visual_sink.write().unwrap(), Sink::Noop);
        if let Err(err) = sink.close().await {
            error!(err = %err, "failed to close OSD sink");
            last_err = Some(err);
        }

        let db = self.db.lock().unwrap().take();
        if let Some(db) = db
            && let Err(err) = tokio::task::spawn_blocking(move || drop(db)).await
        {
            error!(err = %err, "failed to close database");
            last_err = Some(err.into());
        }

        info!("daemon shutdown complete");

        match last_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    // ---- state helpers -------------------------------------------------

    fn current_state(&self) -> DaemonState {
        self.state.read().unwrap().state
    }

    fn state_matches_operation(&self, operation_id: u64) -> bool {
        self.state.read().unwrap().matches_operation(operation_id)
    }

    fn spawn_background<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut tasks = self.background_tasks.lock().unwrap();
        while let Some(result) = tasks.try_join_next() {
            if let Err(err) = result {
                warn!(err = %err, "background task failed");
            }
        }
        tasks.spawn_on(fut, &self.runtime);
    }

    async fn drain_background_tasks(&self) {
        let mut tasks = std::mem::take(&mut *self.background_tasks.lock().unwrap());
        while let Some(result) = tasks.join_next().await {
            if let Err(err) = result {
                warn!(err = %err, "background task failed during shutdown");
            }
        }
    }

    // ---- notifications / OSD -------------------------------------------

    async fn update_notification_state(&self, state: DaemonState) -> Result<()> {
        match self.config.notifications {
            NotificationMode::All => self.notifier.update_state(state).await,
            NotificationMode::ErrorsOnly => {
                if state == DaemonState::Error {
                    self.notifier.update_state(state).await
                } else {
                    Ok(())
                }
            }
            NotificationMode::Off => Ok(()),
        }
    }

    fn start_notification_worker(self: &Arc<Self>) {
        let mut updates = self.notification_tx.subscribe();
        let daemon = Arc::downgrade(self);
        let shutdown = self.shutdown_cancel.clone();
        self.spawn_background(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    changed = updates.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                }

                let update = *updates.borrow_and_update();
                let Some(daemon) = daemon.upgrade() else {
                    return;
                };
                {
                    let current = daemon.state.read().unwrap();
                    if current.revision != update.revision || current.state != update.state {
                        continue;
                    }
                }
                let result = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    result = daemon.update_notification_state(update.state) => result,
                };
                if let Err(err) = result {
                    warn!(err = %err, "failed to update notification");
                }
            }
        });
    }

    fn notify_state(&self, state: DaemonState, revision: u64) {
        self.notification_tx
            .send_replace(NotificationUpdate { state, revision });
    }

    /// The current state for a newly connected OSD client, with a recording's
    /// live duration.
    fn osd_snapshot(&self) -> StateEvent {
        let live = self.recorder.get_recording_duration();
        let st = self.state.read().unwrap();
        let recording_duration = if st.state == DaemonState::Recording {
            live
        } else {
            st.recording_duration
        };
        osd_state_event(&st, recording_duration)
    }

    /// Publishes the state as it is now. Callers hold the command lock, so it
    /// is the state they just set.
    fn publish_osd_state(&self) {
        let event = {
            let st = self.state.read().unwrap();
            osd_state_event(&st, st.recording_duration)
        };
        let sink = self.visual_sink.read().unwrap().clone();
        sink.publish(event);
    }

    fn start_osd(self: &Arc<Self>) {
        if !self.config.enable_osd {
            return;
        }

        let snapshot_daemon = Arc::downgrade(self);
        let snapshot: visual::SnapshotFn = Arc::new(move || {
            snapshot_daemon.upgrade().map_or_else(
                || visual::new_state_event(StateValue::Idle, None, ""),
                |daemon| daemon.osd_snapshot(),
            )
        });

        let sink = match SocketSink::new(Some(snapshot)) {
            Ok(sink) => sink,
            Err(err) => {
                warn!(err = %err, "failed to start OSD event socket; continuing without OSD");
                return;
            }
        };

        *self.visual_sink.write().unwrap() = Sink::Socket(sink);
        self.start_osd_meter_publisher();

        let observer_daemon = Arc::downgrade(self);
        self.recorder.set_level_observer(
            Some(Arc::new(move |sample| {
                if let Some(daemon) = observer_daemon.upgrade() {
                    daemon.enqueue_level_sample(sample);
                }
            })),
            OSD_METER_UPDATE_INTERVAL,
        );
    }

    fn start_osd_meter_publisher(&self) {
        let cancel = self.shutdown_cancel.child_token();
        let (tx, mut rx) = watch::channel(LevelSample::default());
        let sink = self.visual_sink.read().unwrap().clone();
        let task_cancel = cancel.clone();
        let task = self.runtime.spawn(async move {
            loop {
                tokio::select! {
                    _ = task_cancel.cancelled() => return,
                    changed = rx.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        let sample = *rx.borrow_and_update();
                        sink.publish(visual::new_meter_event(sample.rms, sample.peak));
                    }
                }
            }
        });
        *self.meter.lock().unwrap() = Some(MeterPublisher { tx, cancel, task });
    }

    async fn stop_osd_meter_publisher(&self) {
        self.recorder.set_level_observer(None, Duration::ZERO);
        let publisher = self.meter.lock().unwrap().take();
        if let Some(publisher) = publisher {
            publisher.cancel.cancel();
            let _ = publisher.task.await;
        }
    }

    /// Called from the audio thread; keeps only the latest sample if the
    /// publisher is behind.
    fn enqueue_level_sample(&self, sample: LevelSample) {
        if self.current_state() != DaemonState::Recording {
            return;
        }
        *self.latest_level.lock().unwrap() = sample;
        let guard = self.meter.lock().unwrap();
        let Some(publisher) = guard.as_ref() else {
            return;
        };
        publisher.tx.send_replace(sample);
    }

    fn reset_audio_level(&self) {
        let level = LevelSample::default();
        *self.latest_level.lock().unwrap() = level;
        if let Some(publisher) = self.meter.lock().unwrap().as_ref() {
            publisher.tx.send_replace(level);
        }
    }

    fn record_terminal(&self, recording_id: i64) {
        let mut terminal = self.terminal_recording.lock().unwrap();
        terminal.id = Some(recording_id);
        terminal.generation = terminal.generation.wrapping_add(1).max(1);
    }

    /// Closes the warm microphone across suspend using logind's
    /// `PrepareForSleep`. Without the system bus, a stream that breaks during
    /// suspend is still replaced by the warm-microphone health check.
    fn start_sleep_watcher(self: &Arc<Self>) {
        let daemon = Arc::downgrade(self);
        let shutdown = self.shutdown_cancel.clone();
        self.spawn_background(async move {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {}
                result = watch_sleep(daemon) => {
                    if let Err(err) = result {
                        warn!(err = %format!("{err:#}"), "suspend notifications unavailable");
                    }
                }
            }
        });
    }

    // ---- error handling ------------------------------------------------

    fn handle_error_locked(self: &Arc<Self>, operation_id: Option<u64>, error_msg: String) {
        let revision = {
            let mut state = self.state.write().unwrap();
            if let Some(operation_id) = operation_id
                && !state.matches_operation(operation_id)
            {
                return;
            }
            if let Some(operation) = state.operation.take() {
                operation.cancel.cancel();
            }
            state.state = DaemonState::Error;
            state.last_error = Some(error_msg.clone());
            state.recording_duration = Duration::ZERO;
            state.revision = state.revision.wrapping_add(1);
            state.revision
        };

        self.cancel_recording_timeout(operation_id);
        self.cancel_error_timeout(None);
        self.publish_osd_state();
        self.notify_state(DaemonState::Error, revision);

        let daemon = Arc::downgrade(self);
        let shutdown = self.shutdown_cancel.clone();
        let error_cancel = CancellationToken::new();
        *self.error_timeout.lock().unwrap() = Some((revision, error_cancel.clone()));
        self.spawn_background(async move {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                _ = error_cancel.cancelled() => return,
                _ = tokio::time::sleep(ERROR_DISPLAY_DURATION) => {}
            }

            let Some(daemon) = daemon.upgrade() else {
                return;
            };
            let transition_daemon = Arc::clone(&daemon);
            let transition = tokio::task::spawn_blocking(move || {
                let _command = transition_daemon.command_lock.lock().unwrap();
                let idle_revision = {
                    let mut state = transition_daemon.state.write().unwrap();
                    state.reset_error(revision)?
                };
                transition_daemon.publish_osd_state();
                Some(idle_revision)
            })
            .await;
            if let Ok(Some(idle_revision)) = transition {
                daemon.notify_state(DaemonState::Idle, idle_revision);
            }
        });
    }

    async fn handle_operation_error(self: &Arc<Self>, operation_id: u64, error_msg: String) {
        let daemon = Arc::clone(self);
        if let Err(err) = tokio::task::spawn_blocking(move || {
            let _command = daemon.command_lock.lock().unwrap();
            daemon.handle_error_locked(Some(operation_id), error_msg);
        })
        .await
        {
            error!(operation_id, err = %err, "failed to handle operation error");
        }
    }

    // ---- transcription pipeline ---------------------------------------

    async fn transcribe_and_type(
        self: Arc<Self>,
        operation_id: u64,
        cancel: CancellationToken,
        recording_duration: Duration,
        stopped_at: Instant,
        provider: String,
        cleanup: Option<CleanupStyle>,
    ) {
        if cancel.is_cancelled() {
            return;
        }

        let save_daemon = Arc::clone(&self);
        let saved =
            tokio::task::spawn_blocking(move || save_daemon.save_recording(stopped_at)).await;
        let (audio_data, audio_path) = match saved {
            Ok(Ok(Some(value))) => value,
            Ok(Ok(None)) => {
                self.finish_discarded(operation_id).await;
                return;
            }
            Ok(Err(err)) => {
                if !self
                    .persist_operation_capture_failure(
                        operation_id,
                        &cancel,
                        recording_duration,
                        &format!("{err:#}"),
                    )
                    .await
                {
                    return;
                }
                self.handle_operation_error(
                    operation_id,
                    format!("{}: {err:#}", ipc::ERR_RECORDING_FAILED),
                )
                .await;
                return;
            }
            Err(err) => {
                if !self
                    .persist_operation_capture_failure(
                        operation_id,
                        &cancel,
                        recording_duration,
                        &format!("{err:#}"),
                    )
                    .await
                {
                    return;
                }
                self.handle_operation_error(
                    operation_id,
                    format!("{}: {err:#}", ipc::ERR_RECORDING_FAILED),
                )
                .await;
                return;
            }
        };

        if cancel.is_cancelled() || !self.state_matches_operation(operation_id) {
            return;
        }

        let dictation = Dictation {
            duration: recording_duration,
            audio_path: &audio_path,
            provider: &provider,
        };
        let request_started = Instant::now();
        let text = match self
            .transcribe(&cancel, audio_data, &audio_path, &provider)
            .await
        {
            Ok(text) => text,
            Err(err) => {
                if cancel.is_cancelled() {
                    debug!("transcription cancelled");
                    return;
                }
                if !self
                    .persist_failed_transcription(
                        operation_id,
                        &cancel,
                        &dictation,
                        &format!("{err:#}"),
                        request_started.elapsed(),
                    )
                    .await
                {
                    return;
                }
                self.handle_operation_error(
                    operation_id,
                    format!("{}: {err:#}", ipc::ERR_TRANSCRIPTION_FAILED),
                )
                .await;
                return;
            }
        };

        let latency = request_started.elapsed();
        let cleaned = self.clean_transcript(&text, cleanup, &provider).await;
        let transcribed = Transcribed {
            heard: &text,
            cleaned: cleaned.as_deref(),
        };
        if self
            .type_and_save(operation_id, &cancel, transcribed, &dictation, latency)
            .await
            .is_err()
        {
            return;
        }

        let finish_daemon = Arc::clone(&self);
        let finished = tokio::task::spawn_blocking(move || {
            let _command = finish_daemon.command_lock.lock().unwrap();
            let revision = finish_daemon
                .state
                .write()
                .unwrap()
                .finish_operation(operation_id)?;
            finish_daemon.publish_osd_state();
            Some(revision)
        })
        .await;
        if let Ok(Some(revision)) = finished {
            self.notify_state(DaemonState::Idle, revision);
        }
    }

    /// Returns `None` when the gate discarded the recording; nothing is
    /// written, uploaded or added to history in that case.
    fn save_recording(&self, stopped_at: Instant) -> Result<Option<(Vec<u8>, String)>> {
        let (audio_data, audio_path) = match self.recorder.stop(stopped_at) {
            Ok(StopOutcome::Recorded {
                wav,
                started,
                summary,
            }) => {
                log_capture("recording captured", &summary, None);
                (wav, get_path_to_recording(started)?)
            }
            Ok(StopOutcome::Discarded { verdict, summary }) => {
                log_capture("recording discarded", &summary, Some(verdict.as_str()));
                return Ok(None);
            }
            Err(err) => {
                error!(err = %err, "failed to stop recording");
                return Err(err);
            }
        };

        if let Err(err) = write_audio_data(&audio_path, &audio_data) {
            error!(err = %err, "failed to write audio file");
            return Err(err);
        }

        let audio_path = audio_path.to_string_lossy().into_owned();
        info!(filepath = %audio_path, "audio saved");
        Ok(Some((audio_data, audio_path)))
    }

    async fn finish_discarded(self: &Arc<Self>, operation_id: u64) {
        let daemon = Arc::clone(self);
        let finished = tokio::task::spawn_blocking(move || {
            let _command = daemon.command_lock.lock().unwrap();
            let revision = daemon
                .state
                .write()
                .unwrap()
                .finish_operation(operation_id)?;
            daemon.publish_osd_state();
            Some(revision)
        })
        .await;
        if let Ok(Some(revision)) = finished {
            self.notify_state(DaemonState::Idle, revision);
        }
    }

    /// The current operation's provider, or the active one between operations.
    fn operation_provider(&self) -> String {
        let provider = self
            .state
            .read()
            .unwrap()
            .operation
            .as_ref()
            .map(|operation| operation.provider.clone());
        provider.unwrap_or_else(|| self.providers.active())
    }

    fn persist_capture_failure(&self, provider: &str, duration: Duration, error_message: &str) {
        let duration_ms = i64::try_from(duration.as_millis()).unwrap_or(i64::MAX);
        let model = self.providers.model(provider);
        let saved = self
            .db
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(|| anyhow!("database is closed"))
            .and_then(|db| db.save_failed_attempt(duration_ms, None, error_message, model, None));
        match saved {
            Ok(recording_id) => self.record_terminal(recording_id),
            Err(err) => warn!(err = %err, "failed to save capture failure"),
        }
    }

    async fn persist_operation_capture_failure(
        self: &Arc<Self>,
        operation_id: u64,
        cancel: &CancellationToken,
        duration: Duration,
        error_message: &str,
    ) -> bool {
        let daemon = Arc::clone(self);
        let task_cancel = cancel.clone();
        let error_message = error_message.to_owned();
        let persisted = tokio::task::spawn_blocking(move || {
            let _command = daemon.command_lock.lock().unwrap();
            if task_cancel.is_cancelled() || !daemon.state_matches_operation(operation_id) {
                return false;
            }
            daemon.persist_capture_failure(&daemon.operation_provider(), duration, &error_message);
            true
        })
        .await;
        match persisted {
            Ok(attempted) => attempted,
            Err(err) => {
                error!(operation_id, err = %err, "capture failure persistence task failed");
                !cancel.is_cancelled() && self.state_matches_operation(operation_id)
            }
        }
    }

    async fn persist_failed_transcription(
        self: &Arc<Self>,
        operation_id: u64,
        cancel: &CancellationToken,
        dictation: &Dictation<'_>,
        error_message: &str,
        latency: Duration,
    ) -> bool {
        let daemon = Arc::clone(self);
        let task_cancel = cancel.clone();
        let duration_ms = i64::try_from(dictation.duration.as_millis()).unwrap_or(i64::MAX);
        let audio_path = dictation.audio_path.to_owned();
        let error_message = error_message.to_owned();
        let latency_ms = i64::try_from(latency.as_millis()).unwrap_or(i64::MAX);
        let model = self.providers.model(dictation.provider).map(str::to_owned);
        let saved = tokio::task::spawn_blocking(move || {
            let _command = daemon.command_lock.lock().unwrap();
            if task_cancel.is_cancelled() || !daemon.state_matches_operation(operation_id) {
                return None;
            }

            Some(match daemon.db.lock().unwrap().as_ref() {
                Some(db) => db.save_failed_attempt(
                    duration_ms,
                    Some(&audio_path),
                    &error_message,
                    model.as_deref(),
                    Some(latency_ms),
                ),
                None => Err(anyhow!("database is closed")),
            })
        })
        .await;

        match saved {
            Ok(Some(Ok(recording_id))) => {
                self.record_terminal(recording_id);
                debug!(operation_id, "failed transcription saved for retry");
                true
            }
            Ok(Some(Err(err))) => {
                warn!(operation_id, err = %err, "failed to save transcription for retry");
                true
            }
            Ok(None) => false,
            Err(err) => {
                error!(operation_id, err = %err, "failed transcription persistence task failed");
                !cancel.is_cancelled() && self.state_matches_operation(operation_id)
            }
        }
    }

    async fn transcribe(
        &self,
        cancel: &CancellationToken,
        audio_data: Vec<u8>,
        audio_path: &str,
        provider: &str,
    ) -> Result<String> {
        let req = TranscriptionRequest {
            audio_data: audio_data.into(),
            filename: audio_path.to_string(),
            model: self
                .providers
                .model(provider)
                .unwrap_or_default()
                .to_owned(),
            language: String::new(),
            provider: provider.to_owned(),
        };

        match self.transcriber.transcribe(cancel, &req).await {
            Ok(resp) => {
                info!("transcription complete");
                Ok(resp.text)
            }
            Err(err) => {
                error!(err = %err, "transcription failed");
                Err(err)
            }
        }
    }

    /// The transcript cleaned in `style`, or `None` when it is pasted as
    /// heard. Waits at most the cleanup's time budget.
    async fn clean_transcript(
        &self,
        text: &str,
        style: Option<CleanupStyle>,
        provider: &str,
    ) -> Option<String> {
        let style = style?;
        let cleaner = Arc::clone(&self.cleaner);
        let text = text.to_owned();
        let model = self
            .providers
            .model(provider)
            .unwrap_or_default()
            .to_owned();
        tokio::task::spawn_blocking(move || cleaner.clean_dictation(&text, style, &model))
            .await
            .unwrap_or_else(|err| {
                warn!(err = %err, "transcript cleanup task failed; pasting as heard");
                None
            })
    }

    /// The cleanup style for a recording or retry starting now. Warms the
    /// model so the transcript finds it loaded, or frees it when cleanup is
    /// off.
    fn cleanup_for_operation(&self) -> Option<CleanupStyle> {
        let settings =
            cleanup::effective_settings(&self.config.cleanup, self.providers.runtime_path());
        if settings.enabled {
            self.cleaner.warm();
            Some(settings.style)
        } else {
            self.cleaner.release();
            None
        }
    }

    /// Cleanup as the next recording will run it. Rereads the switches, so
    /// turning cleanup off in the app frees the model here.
    fn cleanup_status(&self) -> CleanupStatus {
        let settings =
            cleanup::effective_settings(&self.config.cleanup, self.providers.runtime_path());
        if !settings.enabled {
            self.cleaner.release();
        }
        self.cleaner.status(settings)
    }

    async fn type_and_save(
        self: &Arc<Self>,
        operation_id: u64,
        cancel: &CancellationToken,
        text: Transcribed<'_>,
        dictation: &Dictation<'_>,
        latency: Duration,
    ) -> Result<()> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let transition_daemon = Arc::clone(self);
        let typed = text.pasted().to_owned();
        let revision = tokio::task::spawn_blocking(move || {
            let _command = transition_daemon.command_lock.lock().unwrap();
            let revision = transition_daemon
                .state
                .write()
                .unwrap()
                .start_typing(operation_id, &typed)?;
            transition_daemon.publish_osd_state();
            Some(revision)
        })
        .await
        .map_err(anyhow::Error::from)?;
        let Some(revision) = revision else {
            return Ok(());
        };
        self.notify_state(DaemonState::Typing, revision);

        if let Err(err) = self.typer.type_text(cancel, text.pasted()).await {
            if cancel.is_cancelled() {
                debug!("typing cancelled");
                return Ok(());
            }
            error!(err = %err, "typing failed");
            self.handle_operation_error(
                operation_id,
                format!("{}: {err:#}", ipc::ERR_TYPING_FAILED),
            )
            .await;
            return Err(err);
        }

        info!("typing complete");

        if cancel.is_cancelled() || !self.state_matches_operation(operation_id) {
            return Ok(());
        }

        let model = self
            .providers
            .model(dictation.provider)
            .unwrap_or_default()
            .to_owned();
        let duration_ms = dictation.duration.as_millis() as i64;

        let daemon = Arc::clone(self);
        let heard = text.heard.to_owned();
        let cleaned = text.cleaned.map(str::to_owned);
        let audio_path = dictation.audio_path.to_owned();
        let saved = tokio::task::spawn_blocking(move || match daemon.db.lock().unwrap().as_ref() {
            Some(db) => db.save_transcript_attempt(
                duration_ms,
                Transcribed {
                    heard: &heard,
                    cleaned: cleaned.as_deref(),
                },
                &audio_path,
                &model,
                Some(i64::try_from(latency.as_millis()).unwrap_or(i64::MAX)),
            ),
            None => Err(anyhow!("database is closed")),
        })
        .await
        .map_err(anyhow::Error::from)?;
        match saved {
            Ok(recording_id) => {
                self.record_terminal(recording_id);
                debug!(recording_id, "transcript saved to database");
            }
            Err(err) => warn!(err = %err, "failed to save transcript to database"),
        }

        Ok(())
    }

    fn reap_finished_pipeline(&self) -> bool {
        let mut pipeline = self.pipeline.lock().unwrap();
        if pipeline
            .as_ref()
            .is_some_and(|pipeline| pipeline.task.is_finished())
        {
            pipeline.take();
        }
        pipeline.is_some()
    }

    fn start_recording_locked(self: &Arc<Self>, received_at: Instant) -> Result<()> {
        if self.shutdown_cancel.is_cancelled() {
            bail!("daemon is shutting down");
        }
        if self.reap_finished_pipeline() {
            bail!("previous dictation operation is still stopping");
        }
        {
            let state = self.state.read().unwrap();
            if state.state == DaemonState::Recording {
                bail!("{}", ipc::ERR_ALREADY_RECORDING);
            }
            if state.state != DaemonState::Idle {
                bail!("cannot start in current state: {}", state.state);
            }
        }

        debug!("starting recording");
        self.reset_audio_level();
        let provider = self.providers.active();
        let previews = self.previews_enabled(&provider);
        if let Err(err) = self.recorder.start(received_at) {
            error!(err = %err, "failed to start recording");
            self.persist_capture_failure(&provider, Duration::ZERO, &format!("{err:#}"));
            self.handle_error_locked(None, format!("{}: {err:#}", ipc::ERR_RECORDING_FAILED));
            bail!("{}: {err:#}", ipc::ERR_RECORDING_FAILED);
        }
        self.recovered_retry_text.lock().unwrap().take();
        let cleanup = self.cleanup_for_operation();

        let cancel = self.shutdown_cancel.child_token();
        let (operation_id, revision, preview_cancel) = {
            let mut state = self.state.write().unwrap();
            state.next_operation_id = state.next_operation_id.wrapping_add(1).max(1);
            let operation_id = state.next_operation_id;
            let operation = Operation {
                cleanup,
                ..Operation::new(operation_id, cancel.clone(), provider.clone())
            };
            let preview_cancel = operation.preview_cancel.clone();
            state.operation = Some(operation);
            state.state = DaemonState::Recording;
            state.last_error = None;
            state.recording_duration = Duration::ZERO;
            state.revision = state.revision.wrapping_add(1);
            (operation_id, state.revision, preview_cancel)
        };

        self.publish_osd_state();
        self.notify_state(DaemonState::Recording, revision);
        self.start_recording_timeout(operation_id);
        if previews {
            self.start_preview(operation_id, preview_cancel, provider);
        }
        info!(operation_id, previews, "recording started");
        Ok(())
    }

    /// Live previews need the OSD to show them and a provider that serves
    /// them.
    fn previews_enabled(&self, provider: &str) -> bool {
        self.config.enable_osd
            && matches!(*self.visual_sink.read().unwrap(), Sink::Socket(_))
            && self.providers.live_preview(provider)
    }

    fn start_preview(
        self: &Arc<Self>,
        operation_id: u64,
        cancel: CancellationToken,
        provider: String,
    ) {
        let session = preview::Session {
            id: uuid::Uuid::new_v4().to_string(),
            model: self
                .providers
                .model(&provider)
                .unwrap_or_default()
                .to_owned(),
            provider,
        };
        let source = Arc::new(LivePreview {
            daemon: Arc::downgrade(self),
            operation_id,
            cancel: cancel.clone(),
        });
        self.spawn_background(preview::run(
            source,
            cancel,
            session,
            preview::Timing::default(),
        ));
    }

    fn start_retry_locked(self: &Arc<Self>, requested_id: Option<i64>) -> Result<i64> {
        if self.shutdown_cancel.is_cancelled() {
            bail!("daemon is shutting down");
        }
        if self.reap_finished_pipeline() {
            bail!("previous dictation operation is still stopping");
        }
        let current_state = self.current_state();
        if !matches!(current_state, DaemonState::Idle | DaemonState::Error) {
            bail!("cannot retry in current state: {current_state}");
        }
        let (recording_id, initial_attempts) = {
            let db = self.db.lock().unwrap();
            let db = db.as_ref().ok_or_else(|| anyhow!("database is closed"))?;
            let id = match requested_id {
                Some(id) => id,
                None => db
                    .get_last_failed_transcription()?
                    .map(|recording| recording.id)
                    .ok_or_else(|| anyhow!("no failed transcription is available to retry"))?,
            };
            let detail = db
                .get_recording(id)?
                .ok_or_else(|| anyhow!("recording {id} does not exist"))?;
            if detail.recording.status != crate::storage::RecordingStatus::Failed {
                bail!("recording {id} is not failed");
            }
            if detail.recording.audio_path.is_none() {
                bail!("recording {id} has no saved audio to retry");
            }
            (id, detail.recording.attempt_count)
        };
        if current_state == DaemonState::Error {
            self.cancel_error_timeout(None);
        }
        self.recovered_retry_text.lock().unwrap().take();
        let cancel = self.shutdown_cancel.child_token();
        let retry_cancel = cancel.clone();
        let provider = self.providers.active();
        let cleanup = crate::retry::Cleanup {
            cleaner: Arc::clone(&self.cleaner),
            style: self.cleanup_for_operation(),
        };
        let (operation_id, revision) = {
            let mut state = self.state.write().unwrap();
            state.next_operation_id = state.next_operation_id.wrapping_add(1).max(1);
            let operation_id = state.next_operation_id;
            state.operation = Some(Operation {
                cleanup: cleanup.style,
                ..Operation::new(operation_id, cancel, provider.clone())
            });
            state.state = DaemonState::Transcribing;
            state.last_error = None;
            state.recording_duration = Duration::ZERO;
            state.revision = state.revision.wrapping_add(1);
            (operation_id, state.revision)
        };
        self.publish_osd_state();
        self.notify_state(DaemonState::Transcribing, revision);
        let daemon = Arc::clone(self);
        let persistence_fence = Arc::clone(&self.retry_persistence_fence);
        let task = self.runtime.spawn(async move {
            let result = crate::retry::run_recording_with_cancel_and_fence(
                recording_id,
                retry_cancel,
                persistence_fence,
                provider,
                cleanup,
            )
            .await;
            let persisted = match &result {
                Ok(output) => output.recording_id == recording_id && output.save_error.is_none(),
                Err(_) => daemon
                    .db
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|db| db.get_recording(recording_id).ok().flatten())
                    .is_some_and(|detail| detail.recording.attempt_count > initial_attempts),
            };
            if persisted {
                daemon.record_terminal(recording_id);
            }
            match result {
                Ok(output) if output.save_error.is_none() => {
                    let finish_daemon = Arc::clone(&daemon);
                    let finished = tokio::task::spawn_blocking(move || {
                        let _command = finish_daemon.command_lock.lock().unwrap();
                        let revision = finish_daemon
                            .state
                            .write()
                            .unwrap()
                            .finish_operation(operation_id)?;
                        finish_daemon.publish_osd_state();
                        Some(revision)
                    })
                    .await;
                    if let Ok(Some(revision)) = finished {
                        daemon.notify_state(DaemonState::Idle, revision);
                    }
                }
                Ok(mut output) => {
                    *daemon.recovered_retry_text.lock().unwrap() = Some(output.text);
                    let save_error = output
                        .save_error
                        .take()
                        .expect("guarded by the successful-save branch");
                    daemon
                        .handle_operation_error(
                            operation_id,
                            format!("failed to save recovered transcription: {save_error:#}"),
                        )
                        .await;
                }
                Err(err) => {
                    daemon
                        .handle_operation_error(
                            operation_id,
                            format!("{}: {err:#}", ipc::ERR_TRANSCRIPTION_FAILED),
                        )
                        .await;
                }
            }
        });
        *self.pipeline.lock().unwrap() = Some(PipelineTask { operation_id, task });
        Ok(recording_id)
    }

    fn stop_recording_locked(
        self: &Arc<Self>,
        expected_operation_id: Option<u64>,
        stopped_at: Instant,
    ) -> Result<()> {
        if self.shutdown_cancel.is_cancelled() {
            bail!("daemon is shutting down");
        }

        let recording_duration = self.recorder.duration_until(stopped_at);
        let (operation, revision) = {
            let mut state = self.state.write().unwrap();
            let Some(claimed) = state.claim_recording(expected_operation_id, recording_duration)
            else {
                bail!("{}", ipc::ERR_NOT_RECORDING);
            };
            claimed
        };
        let Operation {
            id: operation_id,
            cancel,
            provider,
            cleanup,
            ..
        } = operation;

        self.cancel_recording_timeout(Some(operation_id));
        self.publish_osd_state();
        self.notify_state(DaemonState::Transcribing, revision);

        let daemon = Arc::clone(self);
        let task = self.runtime.spawn(async move {
            daemon
                .transcribe_and_type(
                    operation_id,
                    cancel,
                    recording_duration,
                    stopped_at,
                    provider,
                    cleanup,
                )
                .await;
        });
        let mut pipeline = self.pipeline.lock().unwrap();
        if pipeline.is_some() {
            task.abort();
            bail!("dictation pipeline is already running");
        }
        *pipeline = Some(PipelineTask { operation_id, task });

        info!(
            operation_id,
            "stopping recording and starting transcription"
        );
        Ok(())
    }

    fn cancel_operation_locked(self: &Arc<Self>) -> Result<()> {
        if self.shutdown_cancel.is_cancelled() {
            bail!("daemon is shutting down");
        }
        debug!("canceling current operation");

        let (operation_id, revision) = {
            let mut state = self.state.write().unwrap();
            if state.state == DaemonState::Idle && state.operation.is_none() {
                return Ok(());
            }
            let operation_id = state.operation.as_ref().map(|operation| operation.id);
            if let Some(operation) = state.operation.take() {
                operation.cancel.cancel();
            }
            state.state = DaemonState::Idle;
            state.last_error = None;
            state.recording_duration = Duration::ZERO;
            state.revision = state.revision.wrapping_add(1);
            (operation_id, state.revision)
        };

        // A retry persistence closure holds this fence across its final
        // cancellation check and database transaction. Waiting here means no
        // retry write can begin after cancel returns successfully.
        drop(self.retry_persistence_fence.lock().unwrap());

        self.cancel_recording_timeout(operation_id);
        self.cancel_error_timeout(None);
        if self.recorder.is_recording()
            && let Err(err) = self.recorder.cancel()
        {
            error!(err = %err, "failed to stop recording during cancel");
        }

        self.publish_osd_state();
        self.notify_state(DaemonState::Idle, revision);
        info!(operation_id, "operation canceled");
        Ok(())
    }

    fn start_recording_timeout(self: &Arc<Self>, operation_id: u64) {
        let cancel = CancellationToken::new();
        *self.recording_timeout.lock().unwrap() = Some((operation_id, cancel.clone()));
        let daemon = Arc::downgrade(self);
        let shutdown = self.shutdown_cancel.clone();
        let max_duration = Duration::from_secs(
            u64::try_from(self.config.audio.max_duration_min)
                .unwrap_or(1)
                .saturating_mul(60),
        );
        self.spawn_background(async move {
            let deadline = tokio::time::sleep(max_duration);
            tokio::pin!(deadline);
            let mut errors = tokio::time::interval(Duration::from_millis(250));
            errors.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            errors.tick().await;

            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    _ = cancel.cancelled() => return,
                    _ = &mut deadline => {
                        let Some(daemon) = daemon.upgrade() else {
                            return;
                        };
                        let transition = tokio::task::spawn_blocking(move || {
                            daemon.stop_recording_at_limit(operation_id)
                        }).await;
                        match transition {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => warn!(operation_id, err = %err, "failed to stop recording at duration limit"),
                            Err(err) => warn!(operation_id, err = %err, "duration-limit task failed"),
                        }
                        return;
                    }
                    _ = errors.tick() => {
                        let Some(daemon) = daemon.upgrade() else {
                            return;
                        };
                        let Some(recorder_error) = daemon.recorder.take_error() else {
                            continue;
                        };
                        let failure = tokio::task::spawn_blocking(move || {
                            let _command = daemon.command_lock.lock().unwrap();
                            if !daemon.state_matches_operation(operation_id)
                                || daemon.current_state() != DaemonState::Recording
                            {
                                return;
                            }
                            daemon.persist_capture_failure(
                                &daemon.operation_provider(),
                                daemon.recorder.get_recording_duration(),
                                &recorder_error,
                            );
                            daemon.handle_error_locked(
                                Some(operation_id),
                                format!("{}: {recorder_error}", ipc::ERR_RECORDING_FAILED),
                            );
                            if daemon.recorder.is_recording()
                                && let Err(err) = daemon.recorder.cancel()
                            {
                                error!(operation_id, err = %err, "failed to stop recorder after backend error");
                            }
                        })
                        .await;
                        if let Err(err) = failure {
                            warn!(operation_id, err = %err, "recorder-error task failed");
                        }
                        return;
                    }
                }
            }
        });
    }

    fn cancel_recording_timeout(&self, operation_id: Option<u64>) {
        let mut timeout = self.recording_timeout.lock().unwrap();
        if timeout
            .as_ref()
            .is_some_and(|(id, _)| operation_id.is_none_or(|operation_id| *id == operation_id))
            && let Some((_, cancel)) = timeout.take()
        {
            cancel.cancel();
        }
    }

    fn cancel_error_timeout(&self, revision: Option<u64>) {
        let mut timeout = self.error_timeout.lock().unwrap();
        if timeout
            .as_ref()
            .is_some_and(|(current, _)| revision.is_none_or(|revision| *current == revision))
            && let Some((_, cancel)) = timeout.take()
        {
            cancel.cancel();
        }
    }

    fn stop_recording_at_limit(self: &Arc<Self>, operation_id: u64) -> Result<()> {
        let _command = self.command_lock.lock().unwrap();
        self.stop_recording_locked(Some(operation_id), Instant::now())
    }
}

/// The daemon side of one recording's live previews.
struct LivePreview {
    daemon: Weak<Daemon>,
    operation_id: u64,
    cancel: CancellationToken,
}

impl PreviewSource for LivePreview {
    fn level(&self) -> LevelSample {
        self.daemon
            .upgrade()
            .map_or_else(LevelSample::default, |daemon| {
                *daemon.latest_level.lock().unwrap()
            })
    }

    fn snapshot(&self, window: Duration) -> Option<PreviewAudio> {
        self.daemon.upgrade()?.recorder.snapshot_preview(window)
    }

    fn send(
        &self,
        cancel: &CancellationToken,
        request: PreviewRequest,
    ) -> impl std::future::Future<Output = Result<PreviewOutcome>> + Send {
        let daemon = self.daemon.upgrade();
        let cancel = cancel.clone();
        async move {
            let daemon = daemon.ok_or_else(|| anyhow!("daemon stopped"))?;
            daemon
                .transcriber
                .transcribe_preview(&cancel, &request)
                .await
        }
    }

    /// Publishes under the state lock, so a stop, which cancels previews
    /// under the same lock, never sees one after its transcribing state.
    fn publish(&self, event: PreviewEvent) -> bool {
        let Some(daemon) = self.daemon.upgrade() else {
            return false;
        };
        let state = daemon.state.read().unwrap();
        if self.cancel.is_cancelled()
            || state.state != DaemonState::Recording
            || !state.matches_operation(self.operation_id)
        {
            return false;
        }
        let sink = daemon.visual_sink.read().unwrap().clone();
        sink.publish(event);
        true
    }
}

// ---- CommandHandler ----------------------------------------------------

impl CommandHandler for Arc<Daemon> {
    fn handle_start(&self, received_at: Instant) -> Result<()> {
        let _command = self.command_lock.lock().unwrap();
        self.start_recording_locked(received_at)
    }

    fn handle_stop(&self, received_at: Instant) -> Result<()> {
        let _command = self.command_lock.lock().unwrap();
        self.stop_recording_locked(None, received_at)
    }

    fn handle_toggle(&self, received_at: Instant) -> Result<()> {
        let _command = self.command_lock.lock().unwrap();
        match self.current_state() {
            DaemonState::Idle => self.start_recording_locked(received_at),
            DaemonState::Recording => self.stop_recording_locked(None, received_at),
            other => bail!("cannot toggle in current state: {other}"),
        }
    }

    fn handle_mic(&self, action: &str) -> Result<String> {
        match action {
            ipc::MIC_RELEASE => self.recorder.release_microphone(),
            ipc::MIC_RESUME => self.recorder.resume_microphone(),
            other => bail!("unknown microphone action: {other}"),
        }
        info!(action, "microphone control");
        Ok(self.recorder.microphone_status().to_string())
    }

    fn get_microphone_status(&self) -> Option<String> {
        Some(self.recorder.microphone_status().to_string())
    }

    fn list_providers(&self) -> Result<Vec<ProviderSummary>> {
        Ok(self.providers.list())
    }

    fn use_provider(&self, name: &str) -> Result<Vec<ProviderSummary>> {
        self.providers.select(name)
    }

    fn get_active_provider(&self) -> Option<String> {
        Some(self.providers.active())
    }

    fn cleanup_status(&self) -> Result<CleanupStatus> {
        Ok(Daemon::cleanup_status(self))
    }

    fn check_provider(&self, name: Option<&str>) -> Result<ProviderCheck> {
        let name = name.map_or_else(|| self.providers.active(), str::to_string);
        Ok(self.runtime.block_on(self.transcriber.check(&name)))
    }

    fn handle_cancel(&self) -> Result<()> {
        let _command = self.command_lock.lock().unwrap();
        self.cancel_operation_locked()
    }

    fn handle_retry(&self, recording_id: Option<i64>) -> Result<i64> {
        let _command = self.command_lock.lock().unwrap();
        self.start_retry_locked(recording_id)
    }

    fn get_last_recording(&self) -> Option<(i64, u64)> {
        let terminal = self.terminal_recording.lock().unwrap();
        terminal.id.map(|id| (id, terminal.generation))
    }

    fn get_audio_level(&self) -> Option<(f64, f64)> {
        (self.current_state() == DaemonState::Recording).then(|| {
            let level = *self.latest_level.lock().unwrap();
            (level.rms, level.peak)
        })
    }

    fn get_recovered_text(&self) -> Option<String> {
        self.recovered_retry_text.lock().unwrap().clone()
    }

    fn get_status(&self) -> StatusData {
        let st = self.state.read().unwrap();
        let recording_duration = if st.state == DaemonState::Recording {
            Some(self.recorder.get_recording_duration())
        } else {
            None
        };
        StatusData {
            state: st.state,
            recording_duration,
            last_error: st.last_error.clone(),
            uptime: self.start_time.elapsed(),
        }
    }
}

// ---- free helpers ------------------------------------------------------

/// Strips implementation details (paths, API responses) from an error before
/// it is shown on the OSD.
pub fn public_osd_error_message(error_message: &str) -> &'static str {
    if error_message.starts_with(ipc::ERR_RECORDING_FAILED) {
        ipc::ERR_RECORDING_FAILED
    } else if error_message.starts_with(ipc::ERR_TRANSCRIPTION_FAILED) {
        ipc::ERR_TRANSCRIPTION_FAILED
    } else if error_message.starts_with(ipc::ERR_TYPING_FAILED) {
        ipc::ERR_TYPING_FAILED
    } else {
        "dictation failed"
    }
}

fn osd_state_event(st: &State, recording_duration: Duration) -> StateEvent {
    let operation = st.operation.as_ref();
    match st.state {
        DaemonState::Recording => {
            visual::new_state_event(StateValue::Recording, Some(recording_duration), "")
                .with_provider(operation.map_or("", |operation| &operation.provider))
        }
        DaemonState::Transcribing => {
            visual::new_state_event(StateValue::Transcribing, Some(recording_duration), "")
        }
        DaemonState::Typing => visual::new_state_event(StateValue::Typing, None, "")
            .with_text(operation.map_or("", |operation| &operation.text)),
        DaemonState::Error => visual::new_state_event(
            StateValue::Error,
            None,
            public_osd_error_message(st.last_error.as_deref().unwrap_or_default()),
        ),
        DaemonState::Idle => visual::new_state_event(StateValue::Idle, None, ""),
    }
}

fn log_capture(message: &str, summary: &CaptureSummary, reason: Option<&str>) {
    let millis = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    info!(
        reason,
        speech_ms = millis(summary.speech),
        peak_dbfs = %format_args!("{:.1}", summary.loudest_dbfs),
        audio_ms = millis(summary.audio),
        preroll_ms = millis(summary.preroll),
        tail_ms = millis(summary.tail),
        warm = summary.warm,
        "{message}"
    );
}

async fn watch_sleep(daemon: Weak<Daemon>) -> Result<()> {
    use futures_util::StreamExt;

    let connection = tokio::time::timeout(SYSTEM_BUS_TIMEOUT, zbus::Connection::system())
        .await
        .map_err(|_| anyhow!("timed out connecting to the system bus"))??;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.login1")?
        .path("/org/freedesktop/login1")?
        .interface("org.freedesktop.login1.Manager")?
        .member("PrepareForSleep")?
        .build();
    let mut signals = tokio::time::timeout(
        SYSTEM_BUS_TIMEOUT,
        zbus::MessageStream::for_match_rule(rule, &connection, None),
    )
    .await
    .map_err(|_| anyhow!("timed out subscribing to logind sleep signals"))??;
    debug!("watching logind sleep signals");
    while let Some(message) = signals.next().await {
        let asleep: bool = match message.and_then(|message| message.body().deserialize()) {
            Ok(asleep) => asleep,
            Err(err) => {
                warn!(err = %err, "ignoring malformed PrepareForSleep signal");
                continue;
            }
        };
        let Some(daemon) = daemon.upgrade() else {
            return Ok(());
        };
        info!(asleep, "system sleep state changed");
        daemon.recorder.set_asleep(asleep);
    }
    Ok(())
}

pub fn not_running(err: anyhow::Error) -> anyhow::Error {
    anyhow!("can't connect to daemon: {err:#}")
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;
    use crate::typing::Backend;
    use crate::utils::default_config;

    fn daemon_fixture() -> (Arc<Daemon>, tempfile::TempDir) {
        daemon_with(|_| {})
    }

    fn daemon_with(configure: impl FnOnce(&mut Config)) -> (Arc<Daemon>, tempfile::TempDir) {
        let mut config = default_config();
        config.enable_osd = false;
        config.notifications = NotificationMode::All;
        config.api.providers.insert(
            "local".into(),
            crate::utils::Provider {
                endpoint: "http://127.0.0.1:1".into(),
                key: "local-key".into(),
                model: "local-model".into(),
                send_vocabulary: false,
                live_preview: false,
            },
        );
        configure(&mut config);
        let recorder = Recorder::for_test(config.audio.clone());
        let transcriber = WhisperClient::new(&config.api).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let providers = ProviderSelector::load(&config.api, dir.path().join("runtime.json"));
        let cleaner = Arc::new(Cleaner::new(dir.path().join("cleanup-v3")));
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let (notification_tx, _) = watch::channel(NotificationUpdate {
            state: DaemonState::Idle,
            revision: 0,
        });
        let daemon = Arc::new(Daemon {
            config,
            recorder,
            transcriber,
            providers,
            cleaner,
            notifier: Notifier::Noop,
            visual_sink: RwLock::new(Sink::Noop),
            typer: Typer::with_backend(Backend::Wayland),
            db: Mutex::new(Some(db)),
            state: RwLock::new(State {
                state: DaemonState::Idle,
                last_error: None,
                recording_duration: Duration::ZERO,
                operation: None,
                next_operation_id: 0,
                revision: 0,
            }),
            command_lock: Mutex::new(()),
            start_time: Instant::now(),
            stop_notify: Notify::new(),
            shutdown_cancel: CancellationToken::new(),
            notification_tx,
            terminal_recording: Mutex::new(TerminalRecording::default()),
            latest_level: Mutex::new(LevelSample::default()),
            recovered_retry_text: Mutex::new(None),
            retry_persistence_fence: Arc::new(Mutex::new(())),
            meter: Mutex::new(None),
            recording_timeout: Mutex::new(None),
            error_timeout: Mutex::new(None),
            pipeline: Mutex::new(None),
            background_tasks: Mutex::new(JoinSet::new()),
            runtime: tokio::runtime::Handle::current(),
        });
        (daemon, dir)
    }

    fn state_with_operation(operation_id: u64, state: DaemonState) -> State {
        State {
            state,
            last_error: None,
            recording_duration: Duration::from_secs(9),
            operation: Some(Operation::new(
                operation_id,
                CancellationToken::new(),
                String::new(),
            )),
            next_operation_id: operation_id,
            revision: 3,
        }
    }

    #[tokio::test]
    async fn selected_provider_names_the_model_of_later_attempts() {
        let (daemon, dir) = daemon_fixture();
        let handler: &dyn CommandHandler = &daemon;
        assert_eq!(handler.get_active_provider().as_deref(), Some("openai"));
        let error = handler.use_provider("openai").unwrap_err().to_string();
        assert!(error.contains("no API key is configured"), "{error}");

        let listed = handler.use_provider("local").unwrap();
        assert!(
            listed
                .iter()
                .any(|entry| entry.name == "local" && entry.active)
        );
        assert_eq!(handler.get_active_provider().as_deref(), Some("local"));
        assert!(dir.path().join("runtime.json").exists());

        daemon.persist_capture_failure(
            &daemon.providers.active(),
            Duration::from_secs(1),
            "no input",
        );
        let recording_id = daemon.get_last_recording().unwrap().0;
        let detail = daemon
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .get_recording(recording_id)
            .unwrap()
            .unwrap();
        assert_eq!(detail.attempts[0].model.as_deref(), Some("local-model"));
    }

    #[test]
    fn public_osd_error_message_sanitizes_details() {
        let cases = [
            (
                format!("{}: /tmp/private/audio.wav", ipc::ERR_RECORDING_FAILED),
                ipc::ERR_RECORDING_FAILED,
            ),
            (
                format!(
                    "{}: API request failed with token abc123",
                    ipc::ERR_TRANSCRIPTION_FAILED
                ),
                ipc::ERR_TRANSCRIPTION_FAILED,
            ),
            (
                format!("{}: clipboard command failed", ipc::ERR_TYPING_FAILED),
                ipc::ERR_TYPING_FAILED,
            ),
            (
                "unexpected path /home/user/private".to_string(),
                "dictation failed",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(public_osd_error_message(&input), want);
        }
    }

    #[test]
    fn stale_pipeline_cannot_mutate_new_operation() {
        let mut state = state_with_operation(2, DaemonState::Recording);

        assert_eq!(state.start_typing(1, "stale"), None);
        assert_eq!(state.finish_operation(1), None);
        assert!(!state.matches_operation(1));

        assert_eq!(state.state, DaemonState::Recording);
        assert_eq!(state.recording_duration, Duration::from_secs(9));
        assert_eq!(
            state.operation.as_ref().map(|operation| operation.id),
            Some(2)
        );
        assert_eq!(state.revision, 3);
    }

    #[test]
    fn stop_and_timeout_can_claim_recording_only_once() {
        let mut manual_first = state_with_operation(7, DaemonState::Recording);
        let claimed = manual_first
            .claim_recording(None, Duration::from_secs(10))
            .expect("manual stop claims recording");
        assert_eq!(claimed.0.id, 7);
        assert!(
            manual_first
                .claim_recording(Some(7), Duration::from_secs(10))
                .is_none()
        );

        let mut timeout_first = state_with_operation(8, DaemonState::Recording);
        let claimed = timeout_first
            .claim_recording(Some(8), Duration::from_secs(10))
            .expect("matching timeout claims recording");
        assert_eq!(claimed.0.id, 8);
        assert!(
            timeout_first
                .claim_recording(None, Duration::from_secs(10))
                .is_none()
        );
        assert_eq!(timeout_first.state, DaemonState::Transcribing);
    }

    #[test]
    fn claiming_a_recording_stops_its_previews_but_not_its_transcription() {
        let mut state = state_with_operation(7, DaemonState::Recording);
        let operation = state.operation.clone().unwrap();
        assert!(!operation.preview_cancel.is_cancelled());
        assert!(state.claim_recording(Some(6), Duration::ZERO).is_none());
        assert!(
            !operation.preview_cancel.is_cancelled(),
            "a stale claim leaves them"
        );

        state.claim_recording(Some(7), Duration::ZERO).unwrap();
        assert!(operation.preview_cancel.is_cancelled());
        assert!(!operation.cancel.is_cancelled());
    }

    #[test]
    fn stale_timeout_cannot_claim_later_recording() {
        let mut state = state_with_operation(12, DaemonState::Recording);
        assert!(
            state
                .claim_recording(Some(11), Duration::from_secs(10))
                .is_none()
        );
        assert_eq!(state.state, DaemonState::Recording);
        assert_eq!(
            state.operation.as_ref().map(|operation| operation.id),
            Some(12)
        );
    }

    #[test]
    fn error_reset_clears_the_error_when_returning_to_idle() {
        let mut state = State {
            state: DaemonState::Error,
            last_error: Some("transcription failed: provider token leaked".into()),
            recording_duration: Duration::from_secs(9),
            operation: None,
            next_operation_id: 4,
            revision: 12,
        };

        assert_eq!(state.reset_error(12), Some(13));
        assert_eq!(state.state, DaemonState::Idle);
        assert_eq!(state.last_error, None);
        assert_eq!(state.recording_duration, Duration::ZERO);
    }

    #[test]
    fn stale_error_reset_does_not_clear_a_newer_error() {
        let mut state = State {
            state: DaemonState::Error,
            last_error: Some("newer failure".into()),
            recording_duration: Duration::ZERO,
            operation: None,
            next_operation_id: 4,
            revision: 13,
        };

        assert_eq!(state.reset_error(12), None);
        assert_eq!(state.state, DaemonState::Error);
        assert_eq!(state.last_error.as_deref(), Some("newer failure"));
        assert_eq!(state.revision, 13);
    }

    #[tokio::test]
    async fn resetting_audio_level_clears_cache_and_publishes_zero() {
        let (daemon, _dir) = daemon_fixture();
        let previous = LevelSample {
            rms: 0.75,
            peak: 0.9,
        };
        *daemon.latest_level.lock().unwrap() = previous;
        let (tx, mut rx) = watch::channel(previous);
        let cancel = daemon.shutdown_cancel.child_token();
        let task_cancel = cancel.clone();
        let task = daemon.runtime.spawn(async move {
            task_cancel.cancelled().await;
        });
        *daemon.meter.lock().unwrap() = Some(MeterPublisher { tx, cancel, task });

        daemon.reset_audio_level();

        rx.changed().await.unwrap();
        assert_eq!(*daemon.latest_level.lock().unwrap(), LevelSample::default());
        assert_eq!(*rx.borrow_and_update(), LevelSample::default());
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejected_start_in_error_keeps_recovered_retry_text() {
        let (daemon, _dir) = daemon_fixture();
        *daemon.recovered_retry_text.lock().unwrap() = Some("recovered words".into());
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Error;
            state.last_error = Some("failed to save recovered transcription".into());
        }

        assert!(
            daemon
                .handle_start(Instant::now())
                .unwrap_err()
                .to_string()
                .contains("cannot start")
        );
        assert_eq!(
            daemon.get_recovered_text().as_deref(),
            Some("recovered words")
        );
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn settled_error_allows_retry_of_failed_recording() {
        let (daemon, dir) = daemon_fixture();
        let audio_path = dir.path().join("retained.wav");
        std::fs::write(&audio_path, b"invalid wav").unwrap();
        let recording_id = daemon
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .save_failed_attempt(
                1_000,
                Some(audio_path.to_str().unwrap()),
                "provider timeout",
                Some("test-model"),
                Some(500),
            )
            .unwrap();
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Error;
            state.last_error = Some("transcription failed".into());
        }
        *daemon.recovered_retry_text.lock().unwrap() = Some("older recovered words".into());

        assert_eq!(
            daemon.handle_retry(Some(recording_id)).unwrap(),
            recording_id
        );
        assert!(daemon.get_recovered_text().is_none());
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn canceled_operation_does_not_persist_capture_failure() {
        let (daemon, _dir) = daemon_fixture();
        let cancel = daemon.shutdown_cancel.child_token();
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Transcribing;
            state.operation = Some(Operation::new(41, cancel.clone(), String::new()));
            state.next_operation_id = 41;
        }
        cancel.cancel();

        assert!(
            !daemon
                .persist_operation_capture_failure(
                    41,
                    &cancel,
                    Duration::from_secs(1),
                    "recorder is not recording",
                )
                .await
        );
        assert_eq!(
            daemon
                .db
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .get_history(&crate::storage::HistoryQuery::default())
                .unwrap()
                .total,
            0,
        );
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn capture_failure_database_wait_does_not_block_runtime() {
        let (daemon, _dir) = daemon_fixture();
        let db_path = daemon
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .path()
            .to_owned();
        let blocker = rusqlite::Connection::open(db_path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let cancel = daemon.shutdown_cancel.child_token();
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Transcribing;
            state.operation = Some(Operation::new(42, cancel.clone(), String::new()));
            state.next_operation_id = 42;
        }
        let persist_daemon = Arc::clone(&daemon);
        let runtime_probe_started = Instant::now();
        let task = tokio::spawn(async move {
            persist_daemon
                .persist_operation_capture_failure(
                    42,
                    &cancel,
                    Duration::from_secs(1),
                    "capture failed",
                )
                .await
        });

        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            runtime_probe_started.elapsed() < Duration::from_millis(500),
            "SQLite busy timeout blocked the Tokio runtime"
        );
        blocker.execute_batch("ROLLBACK").unwrap();
        assert!(task.await.unwrap());
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn retry_publishes_transcribing_to_osd() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncBufReadExt;

        let (daemon, dir) = daemon_fixture();
        let audio_path = dir.path().join("retained-invalid.wav");
        std::fs::write(&audio_path, b"invalid wav").unwrap();
        let recording_id = daemon
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .save_failed_attempt(
                1_000,
                Some(audio_path.to_str().unwrap()),
                "provider timeout",
                Some("test-model"),
                Some(500),
            )
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let sink = SocketSink::with_path(None, dir.path().join("private/osd.sock")).unwrap();
        let stream = tokio::net::UnixStream::connect(sink.socket_path())
            .await
            .unwrap();
        let mut reader = tokio::io::BufReader::new(stream);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        *daemon.visual_sink.write().unwrap() = Sink::Socket(sink);

        daemon.handle_retry(Some(recording_id)).unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let event: visual::Event = serde_json::from_str(&line).unwrap();
        assert!(matches!(
            event,
            visual::Event::State(StateEvent {
                value: StateValue::Transcribing,
                ..
            })
        ));
        daemon.shutdown().await.unwrap();
    }

    #[test]
    fn osd_events_carry_the_operation_provider_and_typed_text() {
        let mut state = state_with_operation(5, DaemonState::Recording);
        state.operation.as_mut().unwrap().provider = "local".into();
        let recording = osd_state_event(&state, Duration::from_millis(1200));
        assert_eq!(recording.provider, "local");
        assert_eq!(recording.recording_duration_ms, Some(1200));

        state
            .claim_recording(Some(5), Duration::from_secs(2))
            .unwrap();
        let transcribing = osd_state_event(&state, state.recording_duration);
        assert_eq!(
            (transcribing.provider.as_str(), transcribing.text.as_str()),
            ("", "")
        );

        state.start_typing(5, "Ship it.").unwrap();
        let typing = osd_state_event(&state, state.recording_duration);
        assert_eq!(typing.value, StateValue::Typing);
        assert_eq!(
            (typing.provider.as_str(), typing.text.as_str()),
            ("", "Ship it.")
        );

        state.finish_operation(5).unwrap();
        let idle = osd_state_event(&state, state.recording_duration);
        assert_eq!(idle, visual::new_state_event(StateValue::Idle, None, ""));
    }

    #[tokio::test]
    async fn osd_snapshot_and_published_states_carry_provider_and_text() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncBufReadExt;

        let (daemon, dir) = daemon_fixture();
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Recording;
            state.operation = Some(Operation::new(
                5,
                daemon.shutdown_cancel.child_token(),
                "local".into(),
            ));
        }
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let snapshot_daemon = Arc::downgrade(&daemon);
        let snapshot: visual::SnapshotFn =
            Arc::new(move || snapshot_daemon.upgrade().unwrap().osd_snapshot());
        let sink =
            SocketSink::with_path(Some(snapshot), dir.path().join("private/osd.sock")).unwrap();
        let stream = tokio::net::UnixStream::connect(sink.socket_path())
            .await
            .unwrap();
        let mut reader = tokio::io::BufReader::new(stream);
        let mut next_state = async || {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            match serde_json::from_str(&line).unwrap() {
                visual::Event::State(state) => state,
                other => panic!("expected a state, got {other:?}"),
            }
        };

        let snapshot = next_state().await;
        assert_eq!(snapshot.value, StateValue::Recording);
        assert_eq!(snapshot.provider, "local");

        *daemon.visual_sink.write().unwrap() = Sink::Socket(sink);
        daemon
            .state
            .write()
            .unwrap()
            .start_typing(5, "Ship it.")
            .unwrap();
        daemon.publish_osd_state();
        let typing = next_state().await;
        assert_eq!(
            (typing.value, typing.text.as_str()),
            (StateValue::Typing, "Ship it.")
        );

        daemon.state.write().unwrap().finish_operation(5).unwrap();
        daemon.publish_osd_state();
        assert_eq!(next_state().await.text, "");
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_recording_is_transcribed_with_the_provider_it_started_with() {
        let (daemon, _dir) = daemon_fixture();
        assert_eq!(daemon.providers.active(), "openai");
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Recording;
            state.operation = Some(Operation::new(
                3,
                daemon.shutdown_cancel.child_token(),
                "local".into(),
            ));
            state.next_operation_id = 3;
        }

        let stop_daemon = Arc::clone(&daemon);
        tokio::task::spawn_blocking(move || {
            let _command = stop_daemon.command_lock.lock().unwrap();
            stop_daemon.stop_recording_locked(Some(3), Instant::now())
        })
        .await
        .unwrap()
        .unwrap();
        let pipeline = daemon.pipeline.lock().unwrap().take().unwrap();
        pipeline.task.await.unwrap();

        let recording_id = daemon.get_last_recording().unwrap().0;
        let detail = daemon
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .get_recording(recording_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail.attempts[0].model.as_deref(),
            Some("local-model"),
            "the recording's failure is recorded against the provider it started with"
        );
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn canceled_pipeline_cannot_mutate_replacement_operation() {
        let (daemon, _dir) = daemon_fixture();
        let operation_a = daemon.shutdown_cancel.child_token();
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Transcribing;
            state.operation = Some(Operation::new(1, operation_a.clone(), String::new()));
            state.next_operation_id = 1;
            state.revision = 1;
        }

        let started = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let task_daemon = Arc::clone(&daemon);
        let task_started = Arc::clone(&started);
        let task_resume = Arc::clone(&resume);
        let task = tokio::spawn(async move {
            task_started.notify_one();
            task_resume.notified().await;
            task_daemon
                .transcribe_and_type(
                    1,
                    operation_a,
                    Duration::from_secs(4),
                    Instant::now(),
                    "openai".into(),
                    None,
                )
                .await;
        });

        started.notified().await;
        {
            let mut state = daemon.state.write().unwrap();
            state.operation.as_ref().unwrap().cancel.cancel();
            state.state = DaemonState::Recording;
            state.operation = Some(Operation::new(
                2,
                daemon.shutdown_cancel.child_token(),
                String::new(),
            ));
            state.next_operation_id = 2;
            state.recording_duration = Duration::from_secs(17);
            state.revision = 2;
        }
        resume.notify_one();
        task.await.unwrap();

        let state = daemon.state.read().unwrap();
        assert_eq!(state.state, DaemonState::Recording);
        assert_eq!(state.recording_duration, Duration::from_secs(17));
        assert!(state.matches_operation(2));
    }

    #[tokio::test]
    async fn failed_transcription_persistence_skips_canceled_and_stale_operations() {
        let (daemon, _dir) = daemon_fixture();
        let operation = daemon.shutdown_cancel.child_token();
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Transcribing;
            state.operation = Some(Operation::new(4, operation.clone(), String::new()));
            state.next_operation_id = 4;
            state.revision = 1;
        }

        assert!(
            daemon
                .persist_failed_transcription(
                    4,
                    &operation,
                    &Dictation {
                        duration: Duration::from_millis(4_321),
                        audio_path: "/tmp/current-failure.wav",
                        provider: "openai",
                    },
                    "provider timeout",
                    Duration::from_millis(812),
                )
                .await
        );
        let failed = daemon
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .get_last_failed_transcription()
            .unwrap()
            .unwrap();
        assert_eq!(failed.duration_ms, 4_321);
        assert_eq!(failed.audio_path, "/tmp/current-failure.wav");

        operation.cancel();
        assert!(
            !daemon
                .persist_failed_transcription(
                    4,
                    &operation,
                    &Dictation {
                        duration: Duration::from_secs(5),
                        audio_path: "/tmp/canceled-failure.wav",
                        provider: "openai",
                    },
                    "canceled",
                    Duration::from_millis(1),
                )
                .await
        );
        assert!(
            !daemon
                .persist_failed_transcription(
                    3,
                    &daemon.shutdown_cancel.child_token(),
                    &Dictation {
                        duration: Duration::from_secs(6),
                        audio_path: "/tmp/stale-failure.wav",
                        provider: "openai",
                    },
                    "stale",
                    Duration::from_millis(1),
                )
                .await
        );

        let latest = daemon
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .get_last_failed_transcription()
            .unwrap()
            .unwrap();
        assert_eq!(latest.audio_path, "/tmp/current-failure.wav");
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timeout_and_manual_stop_start_only_one_pipeline() {
        let (daemon, _dir) = daemon_fixture();
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Recording;
            state.operation = Some(Operation::new(
                7,
                daemon.shutdown_cancel.child_token(),
                String::new(),
            ));
            state.next_operation_id = 7;
            state.revision = 1;
        }

        let barrier = Arc::new(Barrier::new(2));
        let manual_daemon = Arc::clone(&daemon);
        let manual_barrier = Arc::clone(&barrier);
        let manual = tokio::task::spawn_blocking(move || {
            manual_barrier.wait();
            let _command = manual_daemon.command_lock.lock().unwrap();
            manual_daemon.stop_recording_locked(None, Instant::now())
        });
        let timeout_daemon = Arc::clone(&daemon);
        let timeout = tokio::task::spawn_blocking(move || {
            barrier.wait();
            timeout_daemon.stop_recording_at_limit(7)
        });

        let manual_ok = manual.await.unwrap().is_ok();
        let timeout_ok = timeout.await.unwrap().is_ok();
        assert_ne!(manual_ok, timeout_ok);
        assert!(daemon.pipeline.lock().unwrap().is_some());

        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn notification_burst_uses_one_worker_and_shutdown_releases_daemon() {
        let (daemon, _dir) = daemon_fixture();
        daemon.start_notification_worker();
        for revision in 1..=10_000 {
            {
                let mut state = daemon.state.write().unwrap();
                state.state = DaemonState::Recording;
                state.revision = revision;
            }
            daemon.notify_state(DaemonState::Recording, revision);
        }

        assert_eq!(daemon.notification_tx.borrow().revision, 10_000);
        assert_eq!(daemon.background_tasks.lock().unwrap().len(), 1);

        let weak = Arc::downgrade(&daemon);
        daemon.shutdown().await.unwrap();
        drop(daemon);
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test]
    async fn shutdown_root_cancels_active_operation_immediately() {
        let (daemon, _dir) = daemon_fixture();
        let operation = daemon.shutdown_cancel.child_token();
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Transcribing;
            state.operation = Some(Operation::new(1, operation.clone(), String::new()));
        }

        daemon.shutdown_cancel.cancel();
        assert!(operation.is_cancelled());
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_lock_contention_does_not_block_the_runtime() {
        let (daemon, _dir) = daemon_fixture();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let lock_daemon = Arc::clone(&daemon);
        let owner = std::thread::spawn(move || {
            let _command = lock_daemon.command_lock.lock().unwrap();
            ready_tx.send(()).unwrap();
            // A synchronous runtime wait would prevent the timer below from
            // signaling us; the timeout keeps that regression from hanging CI.
            release_rx.recv_timeout(Duration::from_secs(2)).is_ok()
        });
        ready_rx.await.unwrap();
        let progress = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = release_tx.send(());
        };
        let (result, ()) = tokio::join!(daemon.shutdown(), progress);
        result.unwrap();
        assert!(
            owner.join().unwrap(),
            "shutdown starved an unrelated Tokio timer"
        );
    }

    /// A preview source whose request never answers, and says when the
    /// worker dropped it.
    struct Stalled {
        live: LivePreview,
        sent: Arc<Notify>,
        dropped: Arc<Notify>,
    }

    struct DropSignal(Arc<Notify>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    impl PreviewSource for Stalled {
        fn level(&self) -> LevelSample {
            LevelSample {
                rms: 0.1,
                peak: 0.2,
            }
        }

        fn snapshot(&self, _window: Duration) -> Option<PreviewAudio> {
            Some(PreviewAudio {
                wav: b"RIFF".to_vec(),
                window_start_sample: 0,
                total_samples: 16_000,
                sample_rate: 16_000,
            })
        }

        fn send(
            &self,
            _cancel: &CancellationToken,
            _request: PreviewRequest,
        ) -> impl std::future::Future<Output = Result<PreviewOutcome>> + Send {
            let guard = DropSignal(Arc::clone(&self.dropped));
            self.sent.notify_one();
            async move {
                let _guard = guard;
                std::future::pending::<Result<PreviewOutcome>>().await
            }
        }

        fn publish(&self, event: PreviewEvent) -> bool {
            self.live.publish(event)
        }
    }

    fn preview_event(seq: u64) -> PreviewEvent {
        PreviewEvent {
            seq,
            text: "Ship".into(),
            tentative: "it".into(),
            truncated: false,
        }
    }

    #[tokio::test]
    async fn previews_need_the_osd_and_a_provider_that_serves_them() {
        use std::os::unix::fs::PermissionsExt;

        for enable_osd in [true, false] {
            let (daemon, dir) = daemon_with(|config| {
                config.enable_osd = enable_osd;
                config.api.providers.get_mut("local").unwrap().live_preview = true;
            });
            assert!(!daemon.previews_enabled("local"), "no OSD socket yet");
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            let sink = SocketSink::with_path(None, dir.path().join("private/osd.sock")).unwrap();
            *daemon.visual_sink.write().unwrap() = Sink::Socket(sink);
            assert_eq!(daemon.previews_enabled("local"), enable_osd);
            assert!(!daemon.previews_enabled("openai"), "off by default");
            assert!(!daemon.previews_enabled("missing"));
            daemon.shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_drops_the_preview_in_flight_and_starts_the_final_pass_at_once() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncBufReadExt;

        let (daemon, dir) = daemon_fixture();
        let operation = Operation::new(5, daemon.shutdown_cancel.child_token(), "local".into());
        let preview_cancel = operation.preview_cancel.clone();
        let operation_cancel = operation.cancel.clone();
        {
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Recording;
            state.operation = Some(operation);
            state.next_operation_id = 5;
        }
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let snapshot_daemon = Arc::downgrade(&daemon);
        let snapshot: visual::SnapshotFn =
            Arc::new(move || snapshot_daemon.upgrade().unwrap().osd_snapshot());
        let sink =
            SocketSink::with_path(Some(snapshot), dir.path().join("private/osd.sock")).unwrap();
        let stream = tokio::net::UnixStream::connect(sink.socket_path())
            .await
            .unwrap();
        let mut reader = tokio::io::BufReader::new(stream);
        let mut next_event = async || {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
                .await
                .expect("no OSD event")
                .unwrap();
            serde_json::from_str::<visual::Event>(&line).unwrap()
        };
        assert!(matches!(next_event().await, visual::Event::State(_)));
        *daemon.visual_sink.write().unwrap() = Sink::Socket(sink);

        let live = || LivePreview {
            daemon: Arc::downgrade(&daemon),
            operation_id: 5,
            cancel: preview_cancel.clone(),
        };
        assert!(live().publish(preview_event(1)));
        assert_eq!(next_event().await, visual::Event::Preview(preview_event(1)));
        let stale = LivePreview {
            operation_id: 4,
            ..live()
        };
        assert!(
            !stale.publish(preview_event(2)),
            "another operation's preview"
        );

        let sent = Arc::new(Notify::new());
        let dropped = Arc::new(Notify::new());
        let source = Arc::new(Stalled {
            live: live(),
            sent: Arc::clone(&sent),
            dropped: Arc::clone(&dropped),
        });
        daemon.spawn_background(preview::run(
            source,
            preview_cancel.clone(),
            preview::Session {
                id: "test".into(),
                provider: "local".into(),
                model: "local-model".into(),
            },
            preview::Timing {
                warmup: Duration::ZERO,
                tick: Duration::from_millis(5),
                ..preview::Timing::default()
            },
        ));
        tokio::time::timeout(Duration::from_secs(1), sent.notified())
            .await
            .expect("the worker never sent a preview");

        let stop_daemon = Arc::clone(&daemon);
        tokio::time::timeout(
            Duration::from_secs(1),
            tokio::task::spawn_blocking(move || {
                let _command = stop_daemon.command_lock.lock().unwrap();
                stop_daemon.stop_recording_locked(Some(5), Instant::now())
            }),
        )
        .await
        .expect("stop waited for the preview")
        .unwrap()
        .unwrap();
        assert!(preview_cancel.is_cancelled());
        assert!(!operation_cancel.is_cancelled(), "the final pass goes on");
        assert!(daemon.pipeline.lock().unwrap().is_some());
        tokio::time::timeout(Duration::from_secs(1), dropped.notified())
            .await
            .expect("the request in flight was not dropped");

        assert!(
            !live().publish(preview_event(3)),
            "no preview after the stop"
        );
        assert!(matches!(
            next_event().await,
            visual::Event::State(StateEvent {
                value: StateValue::Transcribing,
                ..
            })
        ));
        let pipeline = daemon.pipeline.lock().unwrap().take().unwrap();
        pipeline.task.await.unwrap();
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_errors_and_shutdown_stop_previews() {
        let (daemon, _dir) = daemon_fixture();
        let start = |id: u64| {
            let operation = Operation::new(id, daemon.shutdown_cancel.child_token(), String::new());
            let preview_cancel = operation.preview_cancel.clone();
            let mut state = daemon.state.write().unwrap();
            state.state = DaemonState::Recording;
            state.operation = Some(operation);
            preview_cancel
        };

        let cancelled = start(1);
        daemon.cancel_operation_locked().unwrap();
        assert!(cancelled.is_cancelled());

        let failed = start(2);
        daemon.handle_error_locked(Some(2), "recording failed: unplugged".into());
        assert!(failed.is_cancelled());

        let shut_down = start(3);
        daemon.shutdown().await.unwrap();
        assert!(shut_down.is_cancelled());
    }
}
