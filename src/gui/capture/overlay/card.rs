//! The card a recording ends with: what was saved or why nothing was, and what
//! can be done with it now.

use rune::{Color, El, LineCap, Path, Shape, canvas, col, el, icon, row, text};

use crate::capture::protocol::{Action, Command, Job, JobKind, JobPhase, Phase, State};

use super::super::super::controls::Paint;
use super::super::super::icons::{CLOSE, COPY, PLAY};
use super::stage::Stage;
use super::strip::{
    AGAIN, Act, CHECK, Click, FOLDER, GAP, GLYPH, LINK, Look, PAD, PAD_END, Press, Strip,
    UNAVAILABLE, clock, icon_button, label_button, label_style, measure, pressable, ring, status,
    warning_ink, widest,
};
use super::toolbar::{Content, HEIGHT};

const BADGE: f32 = 22.0;
const TITLE_H: f32 = 18.0;
const NOTE_H: f32 = 14.0;
/// Above the row: a line about it, with room for a button.
const LINE_H: f32 = 24.0;
/// Why a recording failed is all there is to say, so it may take two lines.
const WHY_LINES: usize = 2;
const WHY_MAX: f32 = 300.0;
const WHY_PAD: f32 = 7.0;

const COPY_WORDS: [&str; 2] = ["Copy", "Copied"];
const SHARE_WORDS: [&str; 5] = [
    "Share link",
    "Sharing",
    "Link copied",
    "Link ready",
    "Try again",
];

/// How a job of the finished recording stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Running,
    Done,
    Failed,
}

/// Whether the service would accept what a button asks for. One that comes with
/// a card keeps its place there, and no other gets one later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Offer {
    Never,
    NotNow,
    Now,
}

impl Offer {
    fn new(now: bool) -> Self {
        if now { Self::Now } else { Self::Never }
    }

    fn after(self, before: Self) -> Self {
        match (before, self) {
            (Self::Never, _) => Self::Never,
            (_, Self::Never) => Self::NotNow,
            _ => self,
        }
    }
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
    copy: Offer,
    copied: bool,
    play: Offer,
    folder: Offer,
    share: Offer,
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
            copy: Offer::new(can(Action::Copy)),
            copied: result.is_some_and(|result| result.copied),
            play: Offer::new(can(Action::Open)),
            folder: Offer::new(can(Action::OpenFolder)),
            share: match Offer::new(can(Action::Publish)) {
                // Refused for as long as another job runs, and nothing says
                // whether it will be offered after that.
                Offer::Never if job.is_some_and(|job| job.phase == JobPhase::Running) => {
                    Offer::NotNow
                }
                offer => offer,
            },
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

    /// Keeps the buttons this card had `before` where they were, and adds none.
    pub(super) fn keep_buttons(&mut self, before: &Self) {
        self.copy = self.copy.after(before.copy);
        self.play = self.play.after(before.play);
        self.folder = self.folder.after(before.folder);
        self.share = self.share.after(before.share);
    }

    /// `since` is how long the card has been up.
    pub(super) fn content(
        &self,
        p: Paint,
        now: f64,
        since: f64,
        compact: bool,
        live: Option<u64>,
    ) -> Content {
        let act = |act: Act| live.map(|run| Press::new(run, act));
        if self.failed {
            return self.failure(p, act(Stage::close_pressed));
        }
        let title = label_style(p);
        let row = Strip::default()
            .gap(PAD - 2.0)
            .add(BADGE, check(p, since))
            .gap(GAP)
            .text(self.title, title, p.strong())
            .then(|strip| match &self.length {
                Some(length) => {
                    let numbers = p.numeric(p.k.ty.ui);
                    strip.gap(8.0).text(length, numbers, p.muted())
                }
                None => strip,
            })
            .gap(GAP)
            .then(|strip| self.offers(p, strip, now, compact, live))
            .part(self.closing(p, act(Stage::close_pressed)))
            .gap(PAD_END);
        let above = self.line(p, now, row.width, act(Stage::hand_over_pressed));
        let height = HEIGHT + above.as_ref().map_or(0.0, |_| LINE_H);
        Content {
            strip: row,
            above,
            height,
        }
    }

    /// Copy, play, the folder and the link.
    fn offers(&self, p: Paint, strip: Strip, now: f64, compact: bool, live: Option<u64>) -> Strip {
        let plain = |key, glyph, label| Look {
            key,
            glyph,
            label,
            ink: p.text(),
            fill: None,
        };
        let good = |look| Look {
            ink: p.success(),
            ..look
        };
        let button = |strip: Strip, offer: Offer, look: Look, room: &[&str], act: Act| {
            let press = live
                .filter(|_| offer == Offer::Now)
                .map(|run| Press::new(run, act));
            let (width, button) = label_button(p, look, room, compact, press);
            match offer {
                Offer::Never => strip,
                Offer::NotNow => strip.add(width, button.opacity(UNAVAILABLE)),
                Offer::Now => strip.add(width, button),
            }
        };
        let copy = if self.copied {
            good(plain("copy", &CHECK, "Copied"))
        } else {
            plain("copy", &COPY, "Copy")
        };
        let play = plain("play", &PLAY, "Play");
        let folder = plain("folder", &FOLDER, "Open folder");
        let strip = button(strip, self.copy, copy, &COPY_WORDS, Stage::copy_pressed);
        let strip = button(strip, self.play, play, &[play.label], Stage::play_pressed);
        let strip = button(
            strip,
            self.folder,
            folder,
            &[folder.label],
            Stage::folder_pressed,
        );
        match self.sharing.filter(|_| self.share != Offer::Never) {
            Some(Work::Running) => {
                let look = Look {
                    ink: p.muted(),
                    ..plain("share", &LINK, "Sharing")
                };
                strip.part(status(p, look, ring(p, None, now), &SHARE_WORDS, compact))
            }
            Some(Work::Done) => {
                let label = if self.linked {
                    "Link copied"
                } else {
                    "Link ready"
                };
                let look = good(plain("share", &CHECK, label));
                let mark = icon(&CHECK, GLYPH).color(look.ink);
                strip.part(status(p, look, mark, &SHARE_WORDS, compact))
            }
            Some(Work::Failed) => {
                let look = plain("share", &AGAIN, "Try again");
                button(strip, self.share, look, &SHARE_WORDS, Stage::share_pressed)
            }
            None => {
                let look = plain("share", &LINK, "Share link");
                button(strip, self.share, look, &SHARE_WORDS, Stage::share_pressed)
            }
        }
    }

    fn closing(&self, p: Paint, press: Option<Press>) -> (f32, El) {
        let look = Look {
            key: "close",
            glyph: &CLOSE,
            label: "Close",
            ink: p.muted(),
            fill: None,
        };
        icon_button(p, look, press.filter(|_| self.close))
    }

    /// What there is to say about the recording, over its row: the toolbar can
    /// only grow upwards, and nothing in the row may move.
    fn line(&self, p: Paint, now: f64, width: f32, again: Option<Press>) -> Option<El> {
        let small = p.k.ty.small;
        let (mark, words, ink) = match (&self.note, self.handing_over) {
            (Some(note), _) if note.bad => (None, note.text.clone(), p.danger()),
            (_, Some(Work::Running)) => {
                let label = "Handing the meeting over".to_owned();
                (Some(ring(p, None, now)), label, p.muted())
            }
            (Some(note), _) => (None, note.text.clone(), warning_ink(p)),
            (None, Some(Work::Done)) => {
                let mark = icon(&CHECK, GLYPH).color(p.success());
                (Some(mark), "Meeting handed over".to_owned(), p.success())
            }
            (None, _) => return None,
        };
        let again = (self.handing_over == Some(Work::Failed) && self.hand_over).then(|| {
            const PAD_X: f32 = 8.0;
            let style = p.k.ty.small_medium;
            let button = row()
                .key("meeting")
                .size(widest(&["Try again"], style) + PAD_X * 2.0, LINE_H - 6.0)
                .radius((LINE_H - 6.0) / 2.0)
                .center()
                .fill(p.k.c.pressed)
                .role("button")
                .label("Try again")
                .child(text("Try again").font(style).color(p.strong()).max_lines(1));
            pressable(button, "meeting", again)
        });
        let line = row()
            .key("line")
            .role("status")
            .px(PAD)
            .pt(5.0)
            .gap(6.0)
            .center_y()
            .children(mark)
            .child(
                text(words.clone())
                    .font(small)
                    .color(ink)
                    .truncate()
                    .grow(1.0)
                    .help_when_truncated(words)
                    .help_above(),
            )
            .children(again);
        Some(line.w(width))
    }

    /// Nothing was saved, so there is only the reason.
    fn failure(&self, p: Paint, close: Option<Press>) -> Content {
        let title = label_style(p).lh(TITLE_H);
        let small = p.k.ty.small.lh(NOTE_H);
        let why = self.note.as_ref().map_or("", |note| &note.text);
        let (width, height) = measure(why, small, Some(WHY_MAX));
        let height = height.min(NOTE_H * WHY_LINES as f32);
        let width = (width.ceil() + 1.0).max(widest(&[self.title], title));
        let message = col()
            .key("message")
            .role("status")
            .child(text(self.title).font(title).color(p.strong()).max_lines(1))
            .child(
                text(why.to_owned())
                    .font(small)
                    .color(p.text())
                    .max_lines(WHY_LINES)
                    .w(width),
            );
        let strip = Strip::default()
            .gap(PAD - 2.0)
            .add(BADGE, alert(p))
            .gap(GAP)
            .add(width, message)
            .gap(GAP)
            .part(self.closing(p, close))
            .gap(PAD_END);
        Content {
            strip,
            above: None,
            height: (TITLE_H + height + WHY_PAD * 2.0).max(HEIGHT),
        }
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
        let offers = |card: &Card| [card.copy, card.play, card.folder, card.share];
        assert_eq!(offers(&none), [Offer::Never; 4]);
        assert!(!none.close);
        let all = [
            Action::Copy,
            Action::Open,
            Action::OpenFolder,
            Action::Publish,
            Action::Dismiss,
        ];
        let card = Card::new(&done(&all));
        assert_eq!(offers(&card), [Offer::Now; 4]);
        assert!(card.close);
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
        let content = Card::new(&state).content(p, 0.0, 1.0, false, Some(1));
        assert!(content.height <= TALLEST, "{}", content.height);
        assert!(content.strip.width < 420.0, "{}", content.strip.width);
    }
}
