//! Live previews of a running recording. While the user speaks, a worker
//! sends the newest [`PREVIEW_WINDOW`] of audio to the provider's preview
//! endpoint and publishes what comes back to the OSD, split into the words
//! two previews in a row agreed on and the newest words, which may still
//! change (LocalAgreement-2). Previews are only shown: the pasted text always
//! comes from the whole recording, transcribed again on stop.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::audio::{LevelSample, PreviewAudio, PreviewOutcome, PreviewRequest};
use crate::visual::PreviewEvent;

/// The most audio one preview sends.
pub const PREVIEW_WINDOW: Duration = Duration::from_secs(15);
/// A level from which a meter sample counts as speech.
const SPEECH_DBFS: f64 = -42.0;

/// When the worker looks and sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// No preview before this much of the recording.
    pub warmup: Duration,
    /// How often a preview goes out while the user keeps speaking.
    pub cadence: Duration,
    /// Quiet this long after speech sends a preview that settles every word.
    pub pause: Duration,
    /// How often the microphone level is read.
    pub tick: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            warmup: Duration::from_millis(800),
            cadence: Duration::from_secs(1),
            pause: Duration::from_millis(350),
            tick: Duration::from_millis(50),
        }
    }
}

/// Why a preview was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriggerKind {
    /// The user is still speaking: the newest words may change.
    Cadence,
    /// The user paused: every word so far is settled.
    Pause,
}

/// Decides when to send a preview from the microphone level over time.
/// Times are offsets from the start of the recording.
#[derive(Debug, Default)]
pub(crate) struct Trigger {
    timing: Timing,
    last_speech: Option<Duration>,
    /// Speech was heard since the last preview went out.
    fresh: bool,
    /// Speech was heard since the last pause preview.
    unsettled: bool,
    last_sent: Option<Duration>,
}

impl Trigger {
    pub fn new(timing: Timing) -> Self {
        Self {
            timing,
            ..Self::default()
        }
    }

    pub fn observe(&mut self, at: Duration, speaking: bool) {
        if speaking {
            self.last_speech = Some(at);
            self.fresh = true;
            self.unsettled = true;
        }
    }

    /// The preview due at `at`, if any. A pause that follows speech wins
    /// over the cadence.
    pub fn due(&self, at: Duration) -> Option<TriggerKind> {
        if at < self.timing.warmup {
            return None;
        }
        let paused = self
            .last_speech
            .is_some_and(|last| at.saturating_sub(last) >= self.timing.pause);
        if self.unsettled && paused {
            return Some(TriggerKind::Pause);
        }
        let cadence = self
            .last_sent
            .is_none_or(|sent| at.saturating_sub(sent) >= self.timing.cadence);
        (self.fresh && cadence).then_some(TriggerKind::Cadence)
    }

    pub fn sent(&mut self, at: Duration, kind: TriggerKind) {
        self.last_sent = Some(at);
        self.fresh = false;
        if kind == TriggerKind::Pause {
            self.unsettled = false;
        }
    }
}

fn speaking(level: LevelSample) -> bool {
    level.rms > 0.0 && 20.0 * level.rms.log10() >= SPEECH_DBFS
}

/// One word of a preview: its bytes in the text and the form compared
/// across previews.
struct Word {
    end: usize,
    key: String,
}

/// Lower case, letters, digits and apostrophes only: "Hello," and "hello"
/// are the same word to the agreement.
fn word_key(token: &str) -> String {
    token
        .chars()
        .map(|c| if c == '\u{2019}' { '\'' } else { c })
        .filter(|c| c.is_alphanumeric() || *c == '\'')
        .flat_map(char::to_lowercase)
        .collect()
}

/// The words of `text`; punctuation standing alone is not one.
fn words(text: &str) -> Vec<Word> {
    let mut words = Vec::new();
    let mut start = None;
    for (index, c) in text.char_indices().chain([(text.len(), ' ')]) {
        match (c.is_whitespace(), start) {
            (false, None) => start = Some(index),
            (true, Some(from)) => {
                let key = word_key(&text[from..index]);
                if !key.is_empty() {
                    words.push(Word { end: index, key });
                }
                start = None;
            }
            _ => {}
        }
    }
    words
}

/// The keys of the words of `text`, as [`split_stable_tentative`] compares them.
pub(crate) fn word_keys(text: &str) -> Vec<String> {
    words(text).into_iter().map(|word| word.key).collect()
}

/// How many leading words of `current` agree with `previous` when both
/// previews start at the same sample: their common prefix.
fn common_prefix(previous: &[String], current: &[Word]) -> usize {
    previous
        .iter()
        .zip(current)
        .take_while(|(before, now)| **before == now.key)
        .count()
}

/// How many leading words of `current` are settled when its window starts
/// later than `previous`'s: up to the end of the longest run of words both
/// share, which anchors one window in the other. A lone shared word anchors
/// nothing when either preview has more.
fn anchored(previous: &[String], current: &[Word]) -> usize {
    let mut runs = vec![0usize; current.len() + 1];
    let (mut best_len, mut best_end) = (0, 0);
    for before in previous {
        for (index, now) in current.iter().enumerate().rev() {
            runs[index + 1] = if *before == now.key {
                runs[index] + 1
            } else {
                0
            };
            let len = runs[index + 1];
            if len > best_len || (len == best_len && len > 0 && index + 1 > best_end) {
                (best_len, best_end) = (len, index + 1);
            }
        }
    }
    let needed = 2.min(previous.len()).min(current.len()).max(1);
    if best_len >= needed { best_end } else { 0 }
}

/// Splits a cadence preview into the words it agrees on with the previous
/// one and the newest words, keeping the text's own casing and punctuation.
/// `rolling` says the window starts at a later sample than the previous
/// one's, so they are aligned on shared words rather than compared from
/// their first.
pub(crate) fn split_stable_tentative(
    previous: &[String],
    text: &str,
    rolling: bool,
) -> (String, String) {
    let current = words(text);
    let agreed = if rolling {
        anchored(previous, &current)
    } else {
        common_prefix(previous, &current)
    };
    let split = agreed.checked_sub(1).map_or(0, |last| current[last].end);
    (
        text[..split].trim().to_owned(),
        text[split..].trim().to_owned(),
    )
}

/// Remembers the previous preview to split the next one.
#[derive(Debug, Default)]
pub(crate) struct Stabilizer {
    previous: Vec<String>,
    previous_window_start: u64,
}

impl Stabilizer {
    /// `(stable, tentative)` for a preview of audio from `window_start`.
    pub fn split(&mut self, text: &str, window_start: u64, kind: TriggerKind) -> (String, String) {
        let split = match kind {
            TriggerKind::Pause => (text.trim().to_owned(), String::new()),
            TriggerKind::Cadence => split_stable_tentative(
                &self.previous,
                text,
                window_start != self.previous_window_start,
            ),
        };
        self.previous = word_keys(text);
        self.previous_window_start = window_start;
        split
    }
}

/// What the worker needs from the daemon.
pub trait PreviewSource: Send + Sync + 'static {
    /// The microphone's newest level.
    fn level(&self) -> LevelSample;
    /// The newest `window` of the recording, or `None` when there is
    /// nothing worth sending. May block briefly.
    fn snapshot(&self, window: Duration) -> Option<PreviewAudio>;
    fn send(
        &self,
        cancel: &CancellationToken,
        request: PreviewRequest,
    ) -> impl Future<Output = Result<PreviewOutcome>> + Send;
    /// Shows a preview; false once its recording is over.
    fn publish(&self, event: PreviewEvent) -> bool;
}

/// The recording a worker previews.
#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub provider: String,
    pub model: String,
}

/// Sends previews of one recording until `cancel`, a server without a
/// preview endpoint, or the recording's end. One request at a time.
pub async fn run<S: PreviewSource>(
    source: Arc<S>,
    cancel: CancellationToken,
    session: Session,
    timing: Timing,
) {
    let started = Instant::now();
    let mut ticks = tokio::time::interval(timing.tick);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut trigger = Trigger::new(timing);
    let mut stabilizer = Stabilizer::default();
    let mut seq = 0;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = ticks.tick() => {}
        }
        let at = started.elapsed();
        trigger.observe(at, speaking(source.level()));
        let Some(kind) = trigger.due(at) else {
            continue;
        };
        trigger.sent(at, kind);

        let snapshot_source = Arc::clone(&source);
        let snapshot =
            tokio::task::spawn_blocking(move || snapshot_source.snapshot(PREVIEW_WINDOW));
        let audio = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            audio = snapshot => audio,
        };
        let Ok(Some(audio)) = audio else {
            continue;
        };
        let (window_start, truncated) = (audio.window_start_sample, audio.truncated());
        seq += 1;
        let request = PreviewRequest {
            audio_data: audio.wav.into(),
            provider: session.provider.clone(),
            model: session.model.clone(),
            language: String::new(),
            session_id: session.id.clone(),
            seq,
        };

        let send = source.send(&cancel, request);
        tokio::pin!(send);
        let outcome = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                outcome = &mut send => break outcome,
                _ = ticks.tick() => trigger.observe(started.elapsed(), speaking(source.level())),
            }
        };
        match outcome {
            Ok(PreviewOutcome::Ok(response)) => {
                if response.gated || response.text.trim().is_empty() {
                    continue;
                }
                let (text, tentative) = stabilizer.split(&response.text, window_start, kind);
                let event = PreviewEvent {
                    seq,
                    text,
                    tentative,
                    truncated,
                };
                if cancel.is_cancelled() || !source.publish(event) {
                    return;
                }
            }
            Ok(PreviewOutcome::Skipped) => {}
            Ok(PreviewOutcome::Unsupported) => {
                debug!(
                    provider = %session.provider,
                    "provider has no preview endpoint; no previews for this recording"
                );
                return;
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    return;
                }
                debug!(err = %format!("{err:#}"), seq, "preview failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use anyhow::anyhow;

    use super::*;
    use crate::audio::PreviewResponse;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn keys(text: &str) -> Vec<String> {
        word_keys(text)
    }

    #[test]
    fn same_origin_previews_settle_their_common_prefix() {
        let previous = keys("Okay so the plan for to");
        assert_eq!(
            split_stable_tentative(&previous, "Okay, so the plan for tomorrow is", false),
            ("Okay, so the plan for".to_owned(), "tomorrow is".to_owned())
        );
        // A revised early word unsettles everything after it.
        assert_eq!(
            split_stable_tentative(&previous, "Okay so a plan for tomorrow", false),
            ("Okay so".to_owned(), "a plan for tomorrow".to_owned())
        );
        // Nothing to agree with yet: every word may still change.
        assert_eq!(
            split_stable_tentative(&[], "Okay so", false),
            (String::new(), "Okay so".to_owned())
        );
    }

    #[test]
    fn casing_and_punctuation_do_not_break_agreement_and_survive_the_split() {
        let previous = keys("hello world its a test");
        let (stable, tentative) = split_stable_tentative(
            &previous,
            "Hello, World! It\u{2019}s a test — of sorts.",
            false,
        );
        assert_eq!(stable, "Hello, World!");
        assert_eq!(tentative, "It\u{2019}s a test — of sorts.");

        let previous = keys("Hello, World! It's a test");
        let (stable, tentative) = split_stable_tentative(
            &previous,
            "Hello, World! It\u{2019}s a test — of sorts.",
            false,
        );
        assert_eq!(stable, "Hello, World! It\u{2019}s a test");
        assert_eq!(tentative, "— of sorts.");
    }

    #[test]
    fn a_rolled_window_is_anchored_on_the_words_both_share() {
        // The window moved on two words and heard two new ones; the old
        // preview's last word was wrong.
        let previous = keys("one two three four five six seven ate");
        let (stable, tentative) =
            split_stable_tentative(&previous, "three four five six seven eight nine", true);
        assert_eq!(stable, "three four five six seven");
        assert_eq!(tentative, "eight nine");

        // The window cut the first word in half: it is older than the
        // anchor, so it stays settled.
        let (stable, tentative) =
            split_stable_tentative(&previous, "ree four five six seven eight", true);
        assert_eq!(stable, "ree four five six seven");
        assert_eq!(tentative, "eight");
    }

    #[test]
    fn a_rolled_window_without_an_anchor_settles_nothing() {
        let previous = keys("the cat sat on the mat");
        assert_eq!(
            split_stable_tentative(&previous, "a dog ran in the park", true),
            (String::new(), "a dog ran in the park".to_owned()),
            "one shared word is no anchor"
        );
        assert_eq!(
            split_stable_tentative(&previous, "completely different words", true),
            (String::new(), "completely different words".to_owned())
        );
    }

    #[test]
    fn the_stabilizer_flushes_on_a_pause_and_rolls_with_the_window() {
        let mut stabilizer = Stabilizer::default();
        assert_eq!(
            stabilizer.split("Okay so the", 0, TriggerKind::Cadence),
            (String::new(), "Okay so the".to_owned())
        );
        assert_eq!(
            stabilizer.split("Okay so the plan is", 0, TriggerKind::Cadence),
            ("Okay so the".to_owned(), "plan is".to_owned())
        );
        assert_eq!(
            stabilizer.split(" Okay, so the plan is set. ", 0, TriggerKind::Pause),
            ("Okay, so the plan is set.".to_owned(), String::new())
        );
        assert_eq!(
            stabilizer.split("so the plan is set. Next we", 16_000, TriggerKind::Cadence),
            ("so the plan is set.".to_owned(), "Next we".to_owned()),
            "a window that moved is aligned, not compared from its start"
        );
    }

    #[test]
    fn the_trigger_waits_then_follows_speech_and_pauses() {
        let timing = Timing::default();
        let mut trigger = Trigger::new(timing);
        trigger.observe(ms(100), true);
        assert_eq!(trigger.due(ms(500)), None, "warming up");
        trigger.observe(ms(700), true);
        assert_eq!(trigger.due(ms(800)), Some(TriggerKind::Cadence));
        trigger.sent(ms(800), TriggerKind::Cadence);
        trigger.observe(ms(1_000), true);
        assert_eq!(trigger.due(ms(1_200)), None, "the cadence holds");
        trigger.observe(ms(1_700), true);
        assert_eq!(trigger.due(ms(1_800)), Some(TriggerKind::Cadence));
        trigger.sent(ms(1_800), TriggerKind::Cadence);

        // Quiet after speech settles it once.
        trigger.observe(ms(1_850), false);
        assert_eq!(trigger.due(ms(2_000)), None);
        assert_eq!(trigger.due(ms(2_050)), Some(TriggerKind::Pause));
        trigger.sent(ms(2_050), TriggerKind::Pause);
        for at in [2_100, 3_000, 9_000] {
            trigger.observe(ms(at), false);
            assert_eq!(trigger.due(ms(at)), None, "silence sends nothing at {at}");
        }
    }

    #[test]
    fn speech_starts_at_minus_forty_two_dbfs() {
        let at = |dbfs: f64| LevelSample {
            rms: 10f64.powf(dbfs / 20.0),
            peak: 0.0,
        };
        assert!(speaking(at(-41.9)));
        assert!(!speaking(at(-42.1)));
        assert!(!speaking(LevelSample::default()));
    }

    fn timing() -> Timing {
        Timing {
            warmup: ms(20),
            cadence: ms(60),
            pause: ms(40),
            tick: ms(5),
        }
    }

    fn audio(window_start: u64) -> PreviewAudio {
        PreviewAudio {
            wav: b"RIFF".to_vec(),
            window_start_sample: window_start,
            total_samples: window_start + 16_000,
            sample_rate: 16_000,
        }
    }

    #[derive(Default)]
    struct Fake {
        speaking: AtomicBool,
        replies: Mutex<VecDeque<Result<PreviewOutcome>>>,
        delay: Duration,
        sent: Mutex<Vec<PreviewRequest>>,
        in_flight: AtomicUsize,
        overlapped: AtomicBool,
        published: Mutex<Vec<PreviewEvent>>,
        refuse_publish: AtomicBool,
    }

    impl PreviewSource for Fake {
        fn level(&self) -> LevelSample {
            let rms = if self.speaking.load(Ordering::SeqCst) {
                0.1
            } else {
                0.0
            };
            LevelSample { rms, peak: rms }
        }

        fn snapshot(&self, window: Duration) -> Option<PreviewAudio> {
            assert_eq!(window, PREVIEW_WINDOW);
            Some(audio(0))
        }

        fn send(
            &self,
            _cancel: &CancellationToken,
            request: PreviewRequest,
        ) -> impl Future<Output = Result<PreviewOutcome>> + Send {
            if self.in_flight.fetch_add(1, Ordering::SeqCst) > 0 {
                self.overlapped.store(true, Ordering::SeqCst);
            }
            self.sent.lock().unwrap().push(request);
            let reply = self.replies.lock().unwrap().pop_front();
            let delay = self.delay;
            async move {
                tokio::time::sleep(delay).await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                reply.unwrap_or_else(|| Ok(PreviewOutcome::Skipped))
            }
        }

        fn publish(&self, event: PreviewEvent) -> bool {
            if self.refuse_publish.load(Ordering::SeqCst) {
                return false;
            }
            self.published.lock().unwrap().push(event);
            true
        }
    }

    fn text(value: &str) -> Result<PreviewOutcome> {
        Ok(PreviewOutcome::Ok(PreviewResponse {
            text: value.into(),
            seq: 0,
            gated: false,
        }))
    }

    fn session() -> Session {
        Session {
            id: "session-1".into(),
            provider: "siren".into(),
            model: "parakeet".into(),
        }
    }

    async fn run_for(fake: &Arc<Fake>, cancel: &CancellationToken, limit: Duration) {
        let task = tokio::spawn(run(Arc::clone(fake), cancel.clone(), session(), timing()));
        let _ = tokio::time::timeout(limit, task).await;
        cancel.cancel();
    }

    #[tokio::test]
    async fn the_worker_publishes_split_previews_in_order() {
        let fake = Arc::new(Fake {
            replies: Mutex::new(VecDeque::from([
                text("Okay so"),
                text("Okay so the plan"),
                text("Okay so the plan is set."),
            ])),
            ..Fake::default()
        });
        fake.speaking.store(true, Ordering::SeqCst);
        let cancel = CancellationToken::new();
        let worker = Arc::clone(&fake);
        let quiet = tokio::spawn(async move {
            tokio::time::sleep(ms(100)).await;
            worker.speaking.store(false, Ordering::SeqCst);
        });
        run_for(&fake, &cancel, ms(400)).await;
        quiet.await.unwrap();

        let published = fake.published.lock().unwrap().clone();
        assert!(published.len() >= 3, "{published:?}");
        assert_eq!(
            published[..3]
                .iter()
                .map(|event| (event.text.as_str(), event.tentative.as_str()))
                .collect::<Vec<_>>(),
            [
                ("", "Okay so"),
                ("Okay so", "the plan"),
                ("Okay so the plan is set.", ""),
            ],
            "the last came from the pause"
        );
        assert!(published.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        let sent = fake.sent.lock().unwrap();
        assert_eq!(sent[0].session_id, "session-1");
        assert_eq!(sent[0].provider, "siren");
        assert_eq!(sent[0].model, "parakeet");
        assert_eq!(sent[0].audio_data.as_ref(), b"RIFF");
        assert!(
            !fake.overlapped.load(Ordering::SeqCst),
            "two requests overlapped"
        );
    }

    #[tokio::test]
    async fn skipped_and_failed_previews_are_ignored_and_unsupported_stops_the_worker() {
        let fake = Arc::new(Fake {
            replies: Mutex::new(VecDeque::from([
                Ok(PreviewOutcome::Skipped),
                Err(anyhow!("connection reset")),
                Ok(PreviewOutcome::Ok(PreviewResponse {
                    text: String::new(),
                    seq: 3,
                    gated: true,
                })),
                text("still here"),
                Ok(PreviewOutcome::Unsupported),
                text("never sent"),
            ])),
            ..Fake::default()
        });
        fake.speaking.store(true, Ordering::SeqCst);
        let task = tokio::spawn(run(
            Arc::clone(&fake),
            CancellationToken::new(),
            session(),
            timing(),
        ));
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("an unsupported endpoint did not stop the worker")
            .unwrap();
        let published = fake.published.lock().unwrap();
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].tentative, "still here");
        assert_eq!(published[0].seq, 4);
        assert_eq!(fake.sent.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn cancelling_drops_the_request_in_flight() {
        let fake = Arc::new(Fake {
            replies: Mutex::new(VecDeque::from([text("too late")])),
            delay: Duration::from_secs(30),
            ..Fake::default()
        });
        fake.speaking.store(true, Ordering::SeqCst);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run(Arc::clone(&fake), cancel.clone(), session(), timing()));
        while fake.sent.lock().unwrap().is_empty() {
            tokio::time::sleep(ms(5)).await;
        }
        cancel.cancel();
        tokio::time::timeout(ms(100), task)
            .await
            .expect("the worker waited for its request")
            .unwrap();
        assert!(fake.published.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_refused_publish_ends_the_worker() {
        let fake = Arc::new(Fake {
            replies: Mutex::new(VecDeque::from([text("one"), text("two")])),
            refuse_publish: AtomicBool::new(true),
            ..Fake::default()
        });
        fake.speaking.store(true, Ordering::SeqCst);
        let task = tokio::spawn(run(
            Arc::clone(&fake),
            CancellationToken::new(),
            session(),
            timing(),
        ));
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the worker outlived its recording")
            .unwrap();
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn silence_sends_nothing() {
        let fake = Arc::new(Fake::default());
        let cancel = CancellationToken::new();
        run_for(&fake, &cancel, ms(200)).await;
        assert!(fake.sent.lock().unwrap().is_empty());
    }
}
