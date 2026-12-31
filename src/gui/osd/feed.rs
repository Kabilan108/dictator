//! The daemon's OSD socket and the capture service's, each read on a thread
//! that reconnects whenever it drops. What they say becomes an [`Input`]
//! stamped with when it arrived, and the overlay is woken to take it.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::visual::Event;

use super::model::Input;
use super::placement::Toolbar;

const RECONNECT_DELAY: Duration = Duration::from_millis(500);
/// The capture service is often not installed at all, and then it is looked
/// for as long as the island runs.
const CAPTURE_RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// About eight seconds of meter samples; older ones are dropped first.
const QUEUE_CAPACITY: usize = 256;

#[derive(Default)]
struct Shared {
    queue: VecDeque<(Instant, Input)>,
    waker: Option<rune::Waker>,
}

#[derive(Clone, Default)]
pub(super) struct Feed {
    shared: Arc<Mutex<Shared>>,
}

impl Feed {
    pub(super) fn start(path: PathBuf) -> Self {
        let feed = Self::default();
        feed.follow("osd-feed", path, RECONNECT_DELAY, |line| match line {
            Some(line) => parse(line),
            None => Some(Input::Disconnected),
        });
        feed
    }

    /// Follows the capture service's toolbar too. Only reads:
    /// it neither starts the service nor sends it anything.
    pub(super) fn follow_capture(&self, path: PathBuf) {
        self.follow(
            "osd-capture",
            path,
            CAPTURE_RECONNECT_DELAY,
            toolbar_changes(),
        );
    }

    /// Reads the socket at `path` on a thread named `name`, looking for it
    /// `every` so often while it isn't there. `input` gets each line, and
    /// `None` when the connection ends.
    fn follow(
        &self,
        name: &str,
        path: PathBuf,
        every: Duration,
        mut input: impl FnMut(Option<&str>) -> Option<Input> + Send + 'static,
    ) {
        let shared = Arc::downgrade(&self.shared);
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                while shared.strong_count() > 0 {
                    if let Ok(stream) = UnixStream::connect(&path) {
                        let lines = BufReader::new(stream).lines().map_while(Result::ok);
                        for line in lines.map(Some).chain([None]) {
                            if let Some(input) = input(line.as_deref())
                                && !push(&shared, input)
                            {
                                return;
                            }
                        }
                    }
                    thread::sleep(every);
                }
            })
            .expect("failed to start an OSD feed thread");
    }

    pub(super) fn set_waker(&self, waker: rune::Waker) {
        self.shared.lock().unwrap().waker = Some(waker);
    }

    pub(super) fn drain(&self) -> Vec<(Instant, Input)> {
        self.shared.lock().unwrap().queue.drain(..).collect()
    }
}

/// Queues `input` and wakes the overlay; false once the feed is gone.
fn push(shared: &Weak<Mutex<Shared>>, input: Input) -> bool {
    let Some(shared) = shared.upgrade() else {
        return false;
    };
    let waker = {
        let mut shared = shared.lock().unwrap();
        if matches!(input, Input::Toolbar(_)) {
            // Only the newest counts, so it never costs a dictation's state.
            shared
                .queue
                .retain(|(_, queued)| !matches!(queued, Input::Toolbar(_)));
        }
        if shared.queue.len() >= QUEUE_CAPACITY {
            // A newer meter sample or preview stands in for a dropped one;
            // nothing stands in for a state.
            let position = |matching: fn(&Input) -> bool| {
                shared.queue.iter().position(|(_, queued)| matching(queued))
            };
            let dropped = position(|input| matches!(input, Input::Meter { .. }))
                .or_else(|| position(|input| matches!(input, Input::Preview(_))))
                .unwrap_or(0);
            shared.queue.remove(dropped);
        }
        shared.queue.push_back((Instant::now(), input));
        shared.waker.clone()
    };
    if let Some(waker) = waker {
        waker();
    }
    true
}

pub(super) fn parse(line: &str) -> Option<Input> {
    Some(match serde_json::from_str::<Event>(line).ok()? {
        Event::State(state) => Input::State(state),
        Event::Meter(meter) => Input::Meter {
            rms: meter.rms as f32,
            peak: meter.peak as f32,
        },
        Event::Preview(preview) => Input::Preview(preview),
    })
}

/// The part of a capture `state` message the island needs. The types in
/// `capture::protocol` are only there with the `capture` feature.
#[derive(Deserialize)]
struct CaptureState {
    #[serde(rename = "type")]
    kind: String,
    /// Missing from a service that had its toolbar elsewhere.
    #[serde(default)]
    toolbar: bool,
    #[serde(default)]
    phase: String,
}

/// What the capture service has at the bottom of the screen, or `None` for a
/// line that doesn't say.
fn toolbar(line: &str) -> Option<Toolbar> {
    let state: CaptureState = serde_json::from_str(line).ok()?;
    (state.kind == "state").then_some(match state.phase.as_str() {
        _ if !state.toolbar => Toolbar::Gone,
        "recording" | "paused" | "processing" => Toolbar::Bar,
        _ => Toolbar::Card,
    })
}

/// Turns the capture service's lines into an input only when the toolbar
/// comes, goes or becomes the card: a state arrives every second of a recording. A lost
/// connection takes the toolbar with it.
fn toolbar_changes() -> impl FnMut(Option<&str>) -> Option<Input> {
    let mut before = Toolbar::Gone;
    move |line| {
        let now = line.map_or(Some(Toolbar::Gone), toolbar)?;
        (std::mem::replace(&mut before, now) != now).then_some(Input::Toolbar(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visual::{PreviewEvent, StateValue, new_state_event};

    #[test]
    fn parses_daemon_events() {
        let cases = [
            (
                r#"{"type":"state","value":"recording","recording_duration_ms":0,"provider":"openai"}"#,
                Some(Input::State(
                    new_state_event(StateValue::Recording, Some(Duration::ZERO), "")
                        .with_provider("openai"),
                )),
            ),
            (
                r#"{"type":"state","value":"typing","text":"hello"}"#,
                Some(Input::State(
                    new_state_event(StateValue::Typing, None, "").with_text("hello"),
                )),
            ),
            (
                r#"{"type":"state","value":"error","message":"timed out"}"#,
                Some(Input::State(new_state_event(
                    StateValue::Error,
                    None,
                    "timed out",
                ))),
            ),
            (
                r#"{"type":"preview","seq":2,"text":"Okay so","tentative":"the","truncated":true}"#,
                Some(Input::Preview(PreviewEvent {
                    seq: 2,
                    text: "Okay so".into(),
                    tentative: "the".into(),
                    truncated: true,
                })),
            ),
            (
                r#"{"type":"meter","rms":0.5,"peak":0.75}"#,
                Some(Input::Meter {
                    rms: 0.5,
                    peak: 0.75,
                }),
            ),
            (r#"{"type":"other"}"#, None),
            ("not json", None),
        ];
        for (line, expected) in cases {
            assert_eq!(parse(line), expected, "{line}");
        }
    }

    /// The daemon's runtime directory, socket included, goes away while it is
    /// stopped and comes back when it restarts.
    #[test]
    fn reconnects_when_the_daemon_comes_back_in_a_new_directory() {
        use std::io::Write;
        use std::os::unix::net::UnixListener;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("dictator");
        let path = dir.join("osd.sock");
        let serve = |line: &str| {
            std::fs::create_dir(&dir).unwrap();
            let listener = UnixListener::bind(&path).unwrap();
            let line = format!("{line}\n");
            thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream.write_all(line.as_bytes()).unwrap();
            })
        };
        let wait_for = |feed: &Feed, count: usize| {
            let mut inputs = Vec::new();
            for _ in 0..100 {
                inputs.extend(feed.drain().into_iter().map(|(_, input)| input));
                if inputs.len() >= count {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
            inputs
        };

        let first = serve(r#"{"type":"state","value":"recording"}"#);
        let feed = Feed::start(path.clone());
        first.join().unwrap();
        let inputs = wait_for(&feed, 2);
        assert_eq!(inputs.last(), Some(&Input::Disconnected), "{inputs:?}");
        std::fs::remove_dir_all(&dir).unwrap();

        let second = serve(r#"{"type":"state","value":"idle"}"#);
        second.join().unwrap();
        let inputs = wait_for(&feed, 2);
        assert_eq!(
            inputs.first(),
            Some(&Input::State(new_state_event(StateValue::Idle, None, "")))
        );
    }

    fn capture(phase: &str, toolbar: bool) -> String {
        format!(
            r#"{{"type":"state","phase":"{phase}","toolbar":{toolbar},"elapsed_ms":4000,"actions":["stop"]}}"#
        )
    }

    #[test]
    fn the_capture_service_says_whether_its_toolbar_is_up() {
        assert_eq!(toolbar(&capture("recording", true)), Some(Toolbar::Bar));
        assert_eq!(
            toolbar(&capture("recording", false)),
            Some(Toolbar::Gone),
            "a meeting"
        );
        for (line, says) in [
            (
                r#"{"type":"state","phase":"recording"}"#,
                Some(Toolbar::Gone),
            ),
            (r#"{"type":"state","toolbar":true}"#, Some(Toolbar::Card)),
            (r#"{"type":"reply","toolbar":true}"#, None),
            (r#"{"toolbar":true}"#, None),
            ("recording", None),
            ("", None),
        ] {
            assert_eq!(toolbar(line), says, "{line}");
        }
    }

    #[test]
    fn only_a_toolbar_that_comes_goes_or_changes_wakes_the_island() {
        let mut changes = toolbar_changes();
        let bar = Some(Input::Toolbar(Toolbar::Bar));
        let card = Some(Input::Toolbar(Toolbar::Card));
        let gone = Some(Input::Toolbar(Toolbar::Gone));
        for (line, input) in [
            (Some(capture("idle", false)), None),
            (Some(capture("recording", true)), bar.clone()),
            (Some(capture("recording", true)), None),
            (Some("not a state".to_owned()), None),
            (Some(capture("paused", true)), None),
            (Some(capture("processing", true)), None),
            (Some(capture("done", true)), card.clone()),
            (Some(capture("idle", false)), gone.clone()),
            (Some(capture("error", true)), card),
            (None, gone),
            (None, None),
        ] {
            assert_eq!(changes(line.as_deref()), input, "{line:?}");
        }
    }

    #[test]
    fn a_toolbar_that_keeps_changing_pushes_no_dictation_out() {
        let feed = Feed::default();
        let shared = Arc::downgrade(&feed.shared);
        push(&shared, Input::Disconnected);
        for toolbar in [Toolbar::Bar, Toolbar::Gone]
            .into_iter()
            .cycle()
            .take(QUEUE_CAPACITY * 2 + 1)
        {
            push(&shared, Input::Toolbar(toolbar));
        }
        let queued: Vec<_> = feed.drain().into_iter().map(|(_, input)| input).collect();
        assert_eq!(queued, [Input::Disconnected, Input::Toolbar(Toolbar::Bar)]);
    }

    /// The capture service may start after the island, crash in the middle of
    /// a recording and come back.
    #[test]
    fn the_toolbar_goes_with_the_capture_service_and_comes_back_with_it() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capture.sock");
        let next = |feed: &Feed| {
            for _ in 0..200 {
                if let Some((_, input)) = feed.drain().pop() {
                    return Some(input);
                }
                thread::sleep(Duration::from_millis(20));
            }
            None
        };

        let feed = Feed::default();
        feed.follow_capture(path.clone());
        for _ in 0..2 {
            let listener = UnixListener::bind(&path).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            writeln!(stream, "{}", capture("recording", true)).unwrap();
            assert_eq!(next(&feed), Some(Input::Toolbar(Toolbar::Bar)));
            stream
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            assert!(stream.read(&mut [0; 16]).is_err(), "sent something");
            drop((stream, listener));
            std::fs::remove_file(&path).unwrap();
            assert_eq!(next(&feed), Some(Input::Toolbar(Toolbar::Gone)));
        }
    }

    #[test]
    fn a_full_queue_drops_meter_samples_before_state() {
        let feed = Feed::default();
        let shared = Arc::downgrade(&feed.shared);
        let first = Input::State(new_state_event(StateValue::Recording, None, ""));
        push(&shared, first.clone());
        for _ in 0..QUEUE_CAPACITY {
            push(
                &shared,
                Input::Meter {
                    rms: 0.1,
                    peak: 0.2,
                },
            );
        }
        let drained = feed.drain();
        assert_eq!(drained.len(), QUEUE_CAPACITY);
        assert_eq!(drained[0].1, first);
    }

    #[test]
    fn a_full_queue_drops_previews_after_meters_and_before_state() {
        let feed = Feed::default();
        let shared = Arc::downgrade(&feed.shared);
        let preview = |seq| {
            Input::Preview(PreviewEvent {
                seq,
                text: String::new(),
                tentative: "word".into(),
                truncated: false,
            })
        };
        let first = Input::State(new_state_event(StateValue::Recording, None, ""));
        push(&shared, first.clone());
        push(
            &shared,
            Input::Meter {
                rms: 0.1,
                peak: 0.2,
            },
        );
        for seq in 1..QUEUE_CAPACITY as u64 {
            push(&shared, preview(seq));
        }
        let last = Input::State(new_state_event(StateValue::Transcribing, None, ""));
        push(&shared, last.clone());
        push(&shared, preview(QUEUE_CAPACITY as u64));
        let drained: Vec<Input> = feed.drain().into_iter().map(|(_, input)| input).collect();
        assert_eq!(drained.len(), QUEUE_CAPACITY);
        assert_eq!(drained[0], first);
        assert!(
            !drained
                .iter()
                .any(|input| matches!(input, Input::Meter { .. })),
            "the meter sample went first"
        );
        assert_eq!(drained[1], preview(3), "then the oldest previews");
        assert_eq!(drained[QUEUE_CAPACITY - 2], last);
        assert_eq!(drained[QUEUE_CAPACITY - 1], preview(QUEUE_CAPACITY as u64));
    }
}
