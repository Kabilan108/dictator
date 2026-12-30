//! The card a recording ends with: what was saved or why nothing was, and what
//! can be done with it now.

use rune::{Color, El, LineCap, Path, Shape, canvas, col, el, icon, row, text};

use crate::capture::protocol::{Action, Command, Job, JobKind, JobPhase, Phase, State};

use super::super::super::controls::Paint;
use super::super::super::icons::{CLOSE, COPY, PLAY};
use super::stage::Stage;
use super::strip::{
    AGAIN, Act, CHECK, Click, FOLDER, GAP, GLYPH, LINK, Look, PAD_BUTTON, PAD_TEXT, Press, Strip,
    clock, icon_button, label_button, label_style, measure, ring, status, warning_ink,
};

const BADGE: f32 = 22.0;
const TITLE_H: f32 = 20.0;
const NOTE_H: f32 = 15.0;
const NOTE_LINES: usize = 2;
const NOTE_MAX: f32 = 300.0;
const NOTE_MAX_COMPACT: f32 = 180.0;
/// Above the title and under the note.
const PAD_Y: f32 = 6.0;

/// How a job of the finished recording stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Note {
    text: String,
    bad: bool,
}

/// Everything the card shows. It changes only with the service's state.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Card {
    failed: bool,
    title: &'static str,
    length: Option<String>,
    note: Option<Note>,
    copy: bool,
    copied: bool,
    play: bool,
    folder: bool,
    share: bool,
    /// The link is on the clipboard.
    linked: bool,
    sharing: Option<Work>,
    hand_over: bool,
    handing_over: Option<Work>,
    close: bool,
    /// A job runs or has failed, so the card waits for whoever is looking.
    pub(super) stays: bool,
}

impl Card {
    pub(super) fn new(state: &State) -> Self {
        let can = |action: Action| state.actions.contains(&action);
        let failed = state.phase == Phase::Error;
        let result = state.result.as_ref();
        let job = state.job.as_ref();
        let of = |kind: JobKind| job.filter(|job| job.kind == kind).map(work);
        let job_error = job
            .filter(|job| job.phase == JobPhase::Error)
            .map(|job| Note {
                text: trouble(job),
                bad: true,
            });
        let error = failed.then(|| Note {
            text: state.error.clone().unwrap_or_default(),
            bad: true,
        });
        let warning = result
            .and_then(|result| result.warning.clone())
            .map(|text| Note { text, bad: false });
        Self {
            failed,
            title: if failed {
                "The recording failed"
            } else if result.is_some_and(|result| result.bundle.is_some()) {
                "Annotation ready"
            } else {
                "Recording saved"
            },
            length: result.map(|result| clock(result.duration_ms)),
            note: error
                .or(job_error)
                .or(warning)
                .filter(|note| !note.text.is_empty()),
            copy: can(Action::Copy),
            copied: result.is_some_and(|result| result.copied),
            play: can(Action::Open),
            folder: can(Action::OpenFolder),
            share: can(Action::Publish),
            linked: result.is_some_and(|result| result.copied && result.url.is_some()),
            sharing: of(JobKind::Publish),
            hand_over: can(Action::Meeting),
            handing_over: of(JobKind::Meeting),
            close: can(Action::Dismiss),
            stays: job.is_some_and(|job| job.phase != JobPhase::Done),
        }
    }

    /// Whether something on it turns.
    pub(super) fn works(&self) -> bool {
        [self.sharing, self.handing_over].contains(&Some(Work::Running))
    }

    pub(super) fn failed(&self) -> bool {
        self.failed
    }

    /// The row and its height. `since` is how long the card has been up.
    pub(super) fn strip(
        &self,
        p: Paint,
        now: f64,
        since: f64,
        compact: bool,
        live: Option<u64>,
    ) -> (Strip, f32) {
        let act = |act: Act| live.map(|run| Press { run, act });
        let badge = if self.failed {
            alert(p)
        } else {
            check(p, since)
        };
        let (words, height, message) = self.message(p, compact);
        let plain = |key, glyph, label| Look {
            key,
            glyph: Some(glyph),
            label,
            ink: p.text(),
            fill: None,
        };
        let add = |strip: Strip, (width, part): (f32, El)| strip.add(width, part);
        let strip = Strip::default()
            .gap(PAD_TEXT - 2.0)
            .add(BADGE, badge)
            .gap(GAP)
            .add(words, message)
            .gap(GAP)
            .then(|strip| match self.handing_over {
                Some(Work::Running) => {
                    let label = "Handing the meeting over";
                    add(
                        strip,
                        status(p, "handing", ring(p, None, now), label, p.muted()),
                    )
                }
                Some(Work::Done) => add(strip, settled(p, "handed", "Meeting handed over")),
                Some(Work::Failed) if self.hand_over => {
                    let look = Look {
                        ink: p.strong(),
                        fill: Some(p.k.c.hover),
                        ..plain("meeting", &AGAIN, "Try again")
                    };
                    add(
                        strip,
                        label_button(p, look, false, act(Stage::hand_over_pressed)),
                    )
                }
                Some(Work::Failed) | None => strip,
            })
            .then(|strip| {
                if !self.copy {
                    return strip;
                }
                let look = if self.copied {
                    Look {
                        ink: p.success(),
                        ..plain("copy", &CHECK, "Copied")
                    }
                } else {
                    plain("copy", &COPY, "Copy")
                };
                add(
                    strip,
                    label_button(p, look, compact, act(Stage::copy_pressed)),
                )
            })
            .then(|strip| {
                let look = plain("play", &PLAY, "Play");
                if self.play {
                    add(
                        strip,
                        label_button(p, look, compact, act(Stage::play_pressed)),
                    )
                } else {
                    strip
                }
            })
            .then(|strip| {
                let look = plain("folder", &FOLDER, "Open folder");
                if self.folder {
                    add(
                        strip,
                        label_button(p, look, compact, act(Stage::folder_pressed)),
                    )
                } else {
                    strip
                }
            })
            .then(|strip| match self.sharing {
                Some(Work::Running) => add(
                    strip,
                    status(p, "sharing", ring(p, None, now), "Sharing", p.muted()),
                ),
                Some(Work::Done) => {
                    let label = if self.linked {
                        "Link copied"
                    } else {
                        "Link ready"
                    };
                    add(strip, settled(p, "shared", label))
                }
                Some(Work::Failed) if self.share => {
                    let look = plain("share", &AGAIN, "Try again");
                    add(
                        strip,
                        label_button(p, look, false, act(Stage::share_pressed)),
                    )
                }
                None if self.share => {
                    let look = plain("share", &LINK, "Share link");
                    add(
                        strip,
                        label_button(p, look, compact, act(Stage::share_pressed)),
                    )
                }
                Some(Work::Failed) | None => strip,
            })
            .then(|strip| {
                let look = Look {
                    ink: p.muted(),
                    ..plain("close", &CLOSE, "Close")
                };
                if self.close {
                    add(strip, icon_button(p, look, act(Stage::close_pressed)))
                } else {
                    strip
                }
            })
            .gap(PAD_BUTTON);
        (strip, height)
    }

    /// What it is, how long, and under that what went wrong.
    fn message(&self, p: Paint, compact: bool) -> (f32, f32, El) {
        let title = label_style(p).lh(TITLE_H);
        let small = p.k.ty.small.lh(NOTE_H);
        let numbers = p.numeric(p.k.ty.ui).lh(TITLE_H);
        let heading =
            Strip::default()
                .text(self.title, title, p.strong())
                .then(|strip| match &self.length {
                    Some(length) => strip.gap(8.0).text(length, numbers, p.muted()),
                    None => strip,
                });
        let most = if compact { NOTE_MAX_COMPACT } else { NOTE_MAX };
        let (width, height) = self.note.as_ref().map_or((0.0, 0.0), |note| {
            let (width, height) = measure(&note.text, small, Some(most));
            (width.ceil() + 1.0, height.min(NOTE_H * NOTE_LINES as f32))
        });
        let note = self.note.as_ref().map(|note| {
            let ink = match (self.failed, note.bad) {
                // The whole card is red already.
                (true, _) => p.text(),
                (false, true) => p.danger(),
                (false, false) => warning_ink(p),
            };
            text(note.text.clone())
                .font(small)
                .color(ink)
                .max_lines(NOTE_LINES)
                .w(width)
        });
        let wide = heading.width.max(width);
        let message = col()
            .key("message")
            .role("status")
            .child(heading.view().h(TITLE_H))
            .children(note);
        (wide, TITLE_H + height + PAD_Y * 2.0, message)
    }
}

fn work(job: &Job) -> Work {
    match job.phase {
        JobPhase::Running => Work::Running,
        JobPhase::Done => Work::Done,
        JobPhase::Error => Work::Failed,
    }
}

fn trouble(job: &Job) -> String {
    let what = if job.kind == JobKind::Meeting {
        "The meeting was not handed over"
    } else if job.kind == JobKind::Publish {
        "No link was made"
    } else {
        "That did not work"
    };
    match job.error.as_deref().filter(|error| !error.is_empty()) {
        Some(error) => format!("{what}: {error}"),
        None => what.to_owned(),
    }
}

fn settled(p: Paint, key: &str, label: &str) -> (f32, El) {
    let mark = icon(&CHECK, GLYPH).color(p.success());
    status(p, key, mark, label, p.success())
}

fn badge(key: &str, fill: Color, mark: Shape) -> El {
    row().center_y().child(
        el().key(key.to_owned())
            .size(BADGE, BADGE)
            .radius(BADGE / 2.0)
            .fill(fill)
            .a11y_hidden()
            .child(canvas(mark).size(BADGE, BADGE)),
    )
}

/// How long the check takes to draw itself.
pub(super) const CHECK_DRAWN: f64 = 0.36;

fn check(p: Paint, since: f64) -> El {
    let drawn = ((since - 0.04) / (CHECK_DRAWN - 0.06)).clamp(0.0, 1.0) as f32;
    let ink = p.success();
    let path = Path::new()
        .move_to([6.5, 11.5])
        .line_to([9.8, 14.6])
        .line_to([15.5, 7.8]);
    let mark = Shape::new()
        .stroke_path(&path, 2.0, LineCap::Round, ink)
        .drawn(1.0 - (1.0 - drawn).powi(3));
    badge("check", ink.alpha(0.18), mark)
}

fn alert(p: Paint) -> El {
    let ink = p.danger();
    let mark = Shape::new()
        .segment([11.0, 6.5], [11.0, 12.2], 2.0, LineCap::Round, ink)
        .segment([11.0, 15.6], [11.01, 15.6], 2.4, LineCap::Round, ink);
    badge("alert", ink.alpha(0.2), mark)
}

impl Stage {
    fn copy_pressed(&mut self, _: Click) {
        self.command(Command::Copy);
    }

    fn play_pressed(&mut self, _: Click) {
        self.command(Command::Open);
    }

    fn folder_pressed(&mut self, _: Click) {
        self.command(Command::OpenFolder);
    }

    fn share_pressed(&mut self, _: Click) {
        self.command(Command::Publish);
    }

    fn hand_over_pressed(&mut self, _: Click) {
        self.command(Command::Meeting);
    }
}

#[cfg(test)]
mod tests {
    use super::super::toolbar::TALLEST;
    use super::*;
    use crate::capture::protocol::CaptureResult;

    fn done(actions: &[Action]) -> State {
        State {
            phase: Phase::Done,
            actions: actions.to_vec(),
            result: Some(CaptureResult {
                duration_ms: 84_000,
                ..CaptureResult::default()
            }),
            ..State::default()
        }
    }

    fn job(kind: &str, phase: &str, error: Option<&str>) -> Option<Job> {
        let job = serde_json::json!({"kind": kind, "phase": phase, "error": error});
        Some(serde_json::from_value(job).unwrap())
    }

    #[test]
    fn it_says_what_was_saved_and_how_long_it_is() {
        let mut state = done(&[]);
        let card = Card::new(&state);
        assert_eq!(card.title, "Recording saved");
        assert_eq!(card.length.as_deref(), Some("1:24"));
        if let Some(result) = &mut state.result {
            result.bundle = Some("/captures/1.capture".into());
        }
        assert_eq!(Card::new(&state).title, "Annotation ready");
    }

    #[test]
    fn it_offers_only_what_the_service_would_accept() {
        let none = Card::new(&done(&[]));
        assert!(!none.copy && !none.play && !none.folder && !none.share && !none.close);
        let all = [
            Action::Copy,
            Action::Open,
            Action::OpenFolder,
            Action::Publish,
            Action::Dismiss,
        ];
        let card = Card::new(&done(&all));
        assert!(card.copy && card.play && card.folder && card.share && card.close);
        assert!(!card.hand_over, "nothing failed to be handed over");
    }

    #[test]
    fn a_failed_hand_off_says_why_and_stays() {
        let mut state = done(&[Action::Meeting, Action::Dismiss]);
        state.job = job("meeting", "running", None);
        assert!(Card::new(&state).stays && Card::new(&state).works());
        state.job = job("meeting", "error", Some("no server"));
        let card = Card::new(&state);
        assert!(card.stays && !card.works() && card.hand_over);
        let note = card.note.unwrap();
        assert!(note.bad && note.text.ends_with("no server"), "{note:?}");
        state.job = job("meeting", "done", None);
        assert!(!Card::new(&state).stays);
    }

    /// The island sits right above the tallest toolbar.
    #[test]
    fn no_message_makes_it_taller_than_the_contract_allows() {
        let long = "The recorder stopped because the output was unplugged. ".repeat(12);
        let state = State {
            phase: Phase::Error,
            error: Some(long),
            ..State::default()
        };
        let p = Paint::new(true, 1.0);
        let (strip, height) = Card::new(&state).strip(p, 0.0, 1.0, false, Some(1));
        assert!(height <= TALLEST, "{height}");
        assert!(strip.width < 420.0, "{}", strip.width);
    }
}
