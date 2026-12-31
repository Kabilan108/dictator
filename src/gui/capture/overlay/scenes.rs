//! Still pictures of the overlay for `--snap`, and a harness that runs it live
//! in an isolated compositor. Both are behind the `capture-overlay` example,
//! which never ships.

use std::cell::RefMut;
use std::io::BufRead;

use anyhow::{Context, Result, anyhow, bail};
use rune::AppSpec;
use tokio::sync::mpsc::unbounded_channel;

use crate::capture::analysis::INK_HOLD_MS;
use crate::capture::clock::{CaptureClock, monotonic_ns};
use crate::capture::drawing_keys::DrawingKeys;
use crate::capture::model::{Button, InkColor, Rect, Target, Tool};
use crate::capture::protocol::{
    Action, CaptureResult, Job, JobKind, JobPhase, KeyDisplay, Phase, Progress, State, TargetKind,
};

use super::super::picker::{self, PickRequest, Picker};
use super::opening::Opened;
use super::stage::{self, Backdrop, Ledger, Shared, Stage};
use super::strip::Click;
use super::{CaptureOverlay, Input, KeyLabel, Setup, install};

const SCREEN: (f32, f32) = (1280.0, 720.0);
/// When the scenes' recordings started: any time that is not zero.
const START_NS: u64 = 100_000_000_000;
const MS: u64 = 1_000_000;
const FRAME_NS: u64 = 8 * MS;

/// `--snap PATH --scene NAME` draws a scene; `--live` reads commands from
/// standard input and prints what the overlay reports. `--as-service` sets up
/// the graphics drivers and the picker first, as `dictator-capture serve` does.
pub fn run() -> Result<()> {
    rune::set_app_id("org.dictator.CaptureOverlay");
    let flag = |name: &str| rune::extra_args().iter().any(|arg| arg == name);
    let live = flag("--live");
    if flag("--as-service") {
        crate::capture::recorder::prepare();
    }
    let mut app = rune::App::new(spec());
    if live {
        app = app.windowless();
        let (sender, mut outputs) = unbounded_channel();
        let overlay = install(&mut app, None, sender);
        // The picker's hidden surfaces share the overlay's GPU device.
        let picker = flag("--as-service").then(|| Picker::install(&app.handle()));
        std::thread::spawn(move || {
            while let Some(output) = outputs.blocking_recv() {
                println!("{} {output:?}", monotonic_ns() / MS);
            }
        });
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if let Err(error) = obey(&overlay, picker.as_ref(), &line) {
                    println!("bad command: {error:#}");
                }
            }
            std::process::exit(0);
        });
    }
    app.try_run().map_err(|error| anyhow!(error))
}

fn spec() -> AppSpec<Shared> {
    AppSpec {
        title: "Capture overlay".into(),
        size: SCREEN,
        min_size: None,
        init: Shared::default,
        view: stage::whole_view,
        scenes: SCENES,
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        setup: None,
        poll: None,
        on_key: None,
    }
}

fn obey(overlay: &CaptureOverlay, picker: Option<&Picker>, line: &str) -> Result<()> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let number = |at: usize| -> Result<f64> {
        let word = words.get(at).with_context(|| format!("no word {at}"))?;
        word.parse().with_context(|| format!("{word} is no number"))
    };
    let at_ns = monotonic_ns();
    let tell = |state: State| overlay.send(Input::State(Box::new(state)));
    match words.first().copied().unwrap_or_default() {
        // show OUTPUT x y w h  ox oy ow oh scale
        "show" => {
            tell(recording(KeyDisplay::Shortcuts));
            let setup = Setup {
                target: Target {
                    output: (*words.get(1).context("no output")?).to_owned(),
                    frame: Rect {
                        x: number(2)?,
                        y: number(3)?,
                        width: number(4)?,
                        height: number(5)?,
                    },
                    scale: number(10)?,
                    ..Target::default()
                },
                output: Rect {
                    x: number(6)?,
                    y: number(7)?,
                    width: number(8)?,
                    height: number(9)?,
                },
                clock: CaptureClock::new(at_ns),
                keys: KeyDisplay::Shortcuts,
                can_draw: true,
                ink_hold_ms: INK_HOLD_MS,
                drawing_keys: DrawingKeys::default(),
                draw_key: "Left Alt".to_owned(),
            };
            overlay.show(setup, move |opened| {
                let after = (monotonic_ns() - at_ns) / MS;
                println!("opened after {after} ms: {opened:?}");
            });
        }
        // pick OUTPUT x y w h scale
        "pick" => {
            let request = PickRequest {
                kind: TargetKind::Region,
                outputs: vec![picker::Output {
                    name: (*words.get(1).context("no output")?).to_owned(),
                    frame: Rect {
                        x: number(2)?,
                        y: number(3)?,
                        width: number(4)?,
                        height: number(5)?,
                    },
                    scale: number(6)?,
                }],
                ..PickRequest::default()
            };
            let choice = picker.context("needs --as-service")?.pick(request, ());
            std::thread::spawn(move || println!("picked {:?}", choice.blocking_recv()));
        }
        "unpick" => picker.context("needs --as-service")?.cancel(),
        "keydown" => overlay.send(Input::DrawKey {
            pressed: true,
            at_ns,
        }),
        "keyup" => overlay.send(Input::DrawKey {
            pressed: false,
            at_ns,
        }),
        "pen" => overlay.send(Input::Draw(None)),
        "press" | "release" => overlay.send(Input::Button {
            button: Button::Left,
            pressed: words[0] == "press",
            at: (number(1)?, number(2)?),
        }),
        "key" => overlay.send(Input::Key(KeyLabel {
            id: at_ns,
            text: words[1..].join(" "),
            count: 1,
        })),
        "pause" => {
            overlay.send(Input::Pause { at_ns });
            tell(paused());
        }
        "resume" => {
            overlay.send(Input::Resume { at_ns });
            tell(recording(KeyDisplay::Shortcuts));
        }
        "finish" => println!("finished {:?}", overlay.finish()),
        "done" => tell(done(true)),
        "idle" => tell(phase(Phase::Idle)),
        "clear" => overlay.clear(move || {
            println!("gone after {} ms", (monotonic_ns() - at_ns) / MS);
        }),
        "marks" => {
            let marks = rune::marks::marks();
            let first = marks.first().map(|(_, at)| *at);
            for (name, at) in &marks {
                let after = first.map_or(0, |first| at.duration_since(first).as_millis());
                println!("mark {after:>6} ms {name}");
            }
        }
        "hide" => overlay.send(Input::Hide),
        "presents" => println!("presents {:?}", overlay.presents()),
        "" => {}
        other => bail!("{other}?"),
    }
    Ok(())
}

// ─── Scenes ──────────────────────────────────────────────────────────────────

const WHOLE: [f64; 4] = [0.0, 0.0, 1280.0, 720.0];
const REGION: [f64; 4] = [160.0, 60.0, 960.0, 560.0];
const SMALL: [f64; 4] = [420.0, 200.0, 420.0, 260.0];

type Scene = (&'static str, fn(&mut Shared));

/// A stage part of the way through a recording, and the time in it.
struct Play<'a> {
    stage: RefMut<'a, Stage>,
    now_ns: u64,
}

impl<'a> Play<'a> {
    fn new(shared: &'a Shared, frame: [f64; 4], backdrop: Backdrop) -> Self {
        Self::with_keys(shared, frame, backdrop, KeyDisplay::Shortcuts)
    }

    fn with_keys(
        shared: &'a Shared,
        [x, y, width, height]: [f64; 4],
        backdrop: Backdrop,
        keys: KeyDisplay,
    ) -> Self {
        // Off the origin, as a second monitor would be.
        const OUTPUT: (f64, f64) = (2560.0, 180.0);
        let mut stage = shared.borrow_mut();
        stage.backdrop = Some(backdrop);
        stage.dark = Some(backdrop != Backdrop::Light);
        let setup = Setup {
            target: Target {
                frame: Rect {
                    x: OUTPUT.0 + x,
                    y: OUTPUT.1 + y,
                    width,
                    height,
                },
                scale: 1.0,
                ..Target::default()
            },
            output: Rect {
                x: OUTPUT.0,
                y: OUTPUT.1,
                width: f64::from(SCREEN.0),
                height: f64::from(SCREEN.1),
            },
            clock: CaptureClock::new(START_NS),
            keys,
            can_draw: true,
            ink_hold_ms: INK_HOLD_MS,
            drawing_keys: DrawingKeys::default(),
            draw_key: "Left Alt".to_owned(),
        };
        let show = stage.open(&setup, Opened::new(|_| {}), Ledger::default());
        stage.presented(show);
        let mut play = Self {
            stage,
            now_ns: START_NS,
        };
        play.send(Input::State(Box::new(recording(keys))));
        play.wait(1_200);
        play
    }

    fn wait(&mut self, ms: u64) {
        let until = self.now_ns + ms * MS;
        while self.now_ns < until {
            self.step();
            self.now_ns += FRAME_NS;
        }
        self.step();
    }

    fn step(&mut self) {
        self.stage.step(self.now_ns);
        self.stage.step_toolbar(self.now_ns);
    }

    fn send(&mut self, input: Input) {
        self.stage.input(input, self.now_ns);
    }

    fn pen(&mut self) {
        self.send(Input::Draw(Some(true)));
        self.wait(500);
    }

    fn use_tool(&mut self, tool: Tool, color: InkColor) {
        self.stage.set_tool(tool);
        self.stage.set_color(color);
    }

    /// Draws through `points` with the button down, letting go at the end
    /// unless `hold`.
    fn draw(&mut self, points: impl IntoIterator<Item = [f32; 2]>, hold: bool) {
        let mut last = None;
        for point in points {
            if last.is_none() {
                self.stage.press(point, self.now_ns);
            } else {
                self.stage.pointer(point, self.now_ns);
            }
            last = Some(point);
            self.now_ns += FRAME_NS;
        }
        if let Some(point) = last.filter(|_| !hold) {
            self.stage.release(point, self.now_ns);
        }
        self.step();
    }

    fn click(&mut self, button: Button, at: [f32; 2], held_ms: u64, after_ms: u64) {
        let global = self.global(at);
        self.send(Input::Button {
            button,
            pressed: true,
            at: global,
        });
        self.wait(held_ms);
        if after_ms > 0 {
            self.send(Input::Button {
                button,
                pressed: false,
                at: global,
            });
            self.wait(after_ms);
        }
    }

    fn global(&self, at: [f32; 2]) -> (f64, f64) {
        self.stage.to_global(at)
    }

    fn key(&mut self, id: u64, text: &str, count: u32) {
        self.send(Input::Key(KeyLabel {
            id,
            text: text.to_owned(),
            count,
        }));
        self.wait(220);
    }

    fn state(&mut self, state: State) {
        self.send(Input::State(Box::new(state)));
        self.wait(700);
    }

    fn end(&mut self, state: State) {
        self.stage.finish(self.now_ns);
        self.state(state);
    }
}

fn line(from: [f32; 2], to: [f32; 2]) -> impl Iterator<Item = [f32; 2]> {
    (0..=40).map(move |k| {
        let u = k as f32 / 40.0;
        let u = u * u * (3.0 - 2.0 * u);
        [
            from[0] + (to[0] - from[0]) * u,
            from[1] + (to[1] - from[1]) * u,
        ]
    })
}

fn loop_around(centre: [f32; 2], size: [f32; 2]) -> impl Iterator<Item = [f32; 2]> {
    (0..=90).map(move |k| {
        let turn = k as f32 / 90.0 * 1.08 - 0.3;
        let (sin, cos) = (turn * std::f32::consts::TAU).sin_cos();
        let drift = 1.0 + 0.06 * (k as f32 / 90.0);
        [
            centre[0] + size[0] * cos * drift,
            centre[1] + size[1] * sin * drift,
        ]
    })
}

fn scribble(from: [f32; 2], width: f32) -> impl Iterator<Item = [f32; 2]> {
    (0..=150).map(move |k| {
        let u = k as f32 / 150.0;
        [
            from[0] + width * u + 26.0 * (u * 38.0).cos(),
            from[1] + 38.0 * (u * 38.0).sin(),
        ]
    })
}

const INKS: [InkColor; 5] = [
    InkColor::Red,
    InkColor::Yellow,
    InkColor::Green,
    InkColor::Blue,
    InkColor::White,
];

/// Every tool in every colour.
fn every_mark(stage: &Shared, backdrop: Backdrop) {
    let mut play = Play::new(stage, WHOLE, backdrop);
    play.pen();
    for (index, color) in INKS.into_iter().enumerate() {
        let y = 80.0 + index as f32 * 116.0;
        play.use_tool(Tool::Pen, color);
        play.draw(scribble([70.0, y], 210.0), false);
        play.draw(loop_around([420.0, y], [80.0, 38.0]), false);
        play.use_tool(Tool::Arrow, color);
        play.draw(line([560.0, y + 32.0], [740.0, y - 28.0]), false);
        play.draw(line([780.0, y + 10.0], [812.0, y - 6.0]), false);
        play.use_tool(Tool::Rectangle, color);
        play.draw(line([860.0, y - 36.0], [1030.0, y + 36.0]), false);
        play.use_tool(Tool::Pin, color);
        play.draw([[1090.0, y]], false);
        play.draw([[1150.0, y]], false);
    }
    play.wait(240);
}

fn one_tool(stage: &Shared, tool: Tool, color: InkColor, frame: [f64; 4], dark: bool) {
    let backdrop = if dark {
        Backdrop::Dark
    } else {
        Backdrop::Light
    };
    let mut play = Play::new(stage, frame, backdrop);
    play.pen();
    play.use_tool(tool, color);
    let (w, h) = (frame[2] as f32, frame[3] as f32);
    match tool {
        Tool::Pen => play.draw(loop_around([w * 0.45, h * 0.45], [w * 0.2, h * 0.2]), true),
        Tool::Pin => {
            play.draw([[w * 0.3, h * 0.4]], false);
            play.wait(300);
            let at = play.now_ns;
            play.stage.pointer([w * 0.5, h * 0.5], at);
        }
        Tool::Arrow | Tool::Rectangle => {
            play.draw(line([w * 0.25, h * 0.6], [w * 0.6, h * 0.3]), true);
        }
    }
}

fn clicks(stage: &Shared, backdrop: Backdrop) {
    let mut play = Play::new(stage, REGION, backdrop);
    // Started so that one picture shows a click at each age.
    let ages = [440_u64, 360, 280, 200, 120, 60];
    let left = |k: usize| [120.0 + k as f32 * 130.0, 160.0];
    let mut waited = 0;
    for (k, age) in ages.into_iter().enumerate() {
        play.wait(ages[0] - age - waited);
        waited = ages[0] - age;
        for (button, y) in [
            (Button::Left, 0.0),
            (Button::Right, 130.0),
            (Button::Middle, 260.0),
        ] {
            let at = play.global([left(k)[0], left(k)[1] + y]);
            for pressed in [true, false] {
                play.send(Input::Button {
                    button,
                    pressed,
                    at,
                });
            }
        }
    }
    play.wait(60);
}

fn held_clicks(stage: &Shared, backdrop: Backdrop) {
    let mut play = Play::new(stage, REGION, backdrop);
    play.click(Button::Left, [240.0, 240.0], 400, 0);
    play.click(Button::Right, [440.0, 240.0], 400, 0);
    play.click(Button::Middle, [640.0, 240.0], 400, 0);
}

fn some_keys(stage: &Shared, frame: [f64; 4], backdrop: Backdrop) {
    let mut play = Play::new(stage, frame, backdrop);
    play.key(1, "Ctrl+Shift+P", 1);
    play.key(2, "Enter", 1);
    play.key(3, "Ctrl+Z", 3);
    play.wait(300);
}

fn in_phase(stage: &Shared, frame: [f64; 4], backdrop: Backdrop, state: State) {
    let mut play = Play::new(stage, frame, backdrop);
    if state.phase == Phase::Paused {
        play.send(Input::Pause { at_ns: play.now_ns });
        play.state(state);
    } else {
        play.end(state);
    }
}

fn recording(keys: KeyDisplay) -> State {
    State {
        actions: vec![
            Action::Pause,
            Action::Stop,
            Action::Cancel,
            Action::Draw,
            Action::ShowKeys,
        ],
        keys,
        ..phase(Phase::Recording)
    }
}

fn paused() -> State {
    State {
        actions: vec![
            Action::Resume,
            Action::Stop,
            Action::Cancel,
            Action::ShowKeys,
        ],
        ..phase(Phase::Paused)
    }
}

fn phase(phase: Phase) -> State {
    State {
        phase,
        toolbar: !matches!(phase, Phase::Idle | Phase::Selecting),
        ..State::default()
    }
}

fn working(step: &str, fraction: Option<f32>) -> State {
    State {
        actions: vec![Action::Cancel],
        progress: Some(Progress {
            step: step.to_owned(),
            fraction,
        }),
        ..phase(Phase::Processing)
    }
}

/// A finished annotation, with everything on offer.
fn done(copied: bool) -> State {
    State {
        actions: vec![
            Action::Start,
            Action::Dismiss,
            Action::Publish,
            Action::Copy,
            Action::Open,
            Action::OpenFolder,
        ],
        result: Some(CaptureResult {
            bundle: Some("/captures/1.capture".into()),
            duration_ms: 84_000,
            copied,
            ..CaptureResult::default()
        }),
        ..phase(Phase::Done)
    }
}

fn movie(duration_ms: u64) -> State {
    State {
        result: Some(CaptureResult {
            duration_ms,
            ..CaptureResult::default()
        }),
        ..done(false)
    }
}

fn job(kind: JobKind, phase: JobPhase, error: Option<&str>) -> Option<Job> {
    Some(Job {
        kind,
        phase,
        output: None,
        error: error.map(str::to_owned),
    })
}

fn sharing(phase: JobPhase) -> State {
    let mut state = done(phase == JobPhase::Done);
    if phase == JobPhase::Running {
        state.actions.retain(|action| *action != Action::Publish);
    }
    if let Some(result) = state.result.as_mut().filter(|_| phase == JobPhase::Done) {
        result.url = Some("https://example.com/v/1".to_owned());
    }
    let error = (phase == JobPhase::Error).then_some("the server did not answer");
    state.job = job(JobKind::Publish, phase, error);
    state
}

fn meeting(phase: JobPhase) -> State {
    let mut state = movie(2_710_000);
    if phase == JobPhase::Error {
        state.actions.push(Action::Meeting);
    }
    let error = (phase == JobPhase::Error).then_some("meeting-minutes: connection refused");
    state.job = job(JobKind::Meeting, phase, error);
    state
}

fn warned() -> State {
    let mut state = done(true);
    if let Some(result) = &mut state.result {
        result.warning = Some("The narration could not be transcribed.".to_owned());
    }
    state
}

fn failed() -> State {
    State {
        actions: vec![Action::Start, Action::Dismiss],
        error: Some("The recorder stopped: the output DP-1 was disconnected".to_owned()),
        ..phase(Phase::Error)
    }
}

fn shown_keys(stage: &Shared, frame: [f64; 4], backdrop: Backdrop, keys: KeyDisplay) {
    let mut play = Play::with_keys(stage, frame, backdrop, keys);
    if keys != KeyDisplay::Off {
        play.key(1, "Ctrl+L", 1);
    }
    if keys == KeyDisplay::All {
        play.key(2, "everything I type is on the screen now, all of it", 1);
    }
    play.wait(300);
}

fn drawing(stage: &Shared, frame: [f64; 4], backdrop: Backdrop) {
    let mut play = Play::new(stage, frame, backdrop);
    play.pen();
    play.use_tool(Tool::Arrow, InkColor::Blue);
    play.key(1, "Ctrl+K", 1);
    play.draw(line([260.0, 330.0], [520.0, 170.0]), true);
    play.wait(300);
}

fn skip(stage: &Shared, backdrop: Backdrop) {
    let mut play = Play::new(stage, REGION, backdrop);
    play.end(working("Transcribing", None));
    let at = play.now_ns;
    play.stage.bin_pressed(Click::single(at));
    play.wait(700);
}

fn discard(stage: &Shared, backdrop: Backdrop) {
    let mut play = Play::new(stage, REGION, backdrop);
    let at = play.now_ns;
    play.stage.bin_pressed(Click::single(at));
    play.wait(700);
}

const SCENES: &[Scene] = &[
    ("marks-dark", |s| every_mark(s, Backdrop::Dark)),
    ("marks-light", |s| every_mark(s, Backdrop::Light)),
    ("marks-busy", |s| every_mark(s, Backdrop::Busy)),
    ("pen", |s| {
        one_tool(s, Tool::Pen, InkColor::Red, REGION, true)
    }),
    ("pen-light", |s| {
        one_tool(s, Tool::Pen, InkColor::White, REGION, false);
    }),
    ("arrow", |s| {
        one_tool(s, Tool::Arrow, InkColor::Yellow, REGION, true);
    }),
    ("rectangle", |s| {
        one_tool(s, Tool::Rectangle, InkColor::Green, REGION, false);
    }),
    ("pin", |s| {
        one_tool(s, Tool::Pin, InkColor::Blue, REGION, true)
    }),
    ("pin-edges", |s| {
        let mut play = Play::new(s, REGION, Backdrop::Light);
        play.pen();
        play.use_tool(Tool::Pin, InkColor::Red);
        for spot in [
            [1.0, 1.0],
            [480.0, 1.0],
            [1.0, 280.0],
            [958.0, 1.0],
            [480.0, 280.0],
            [958.0, 558.0],
        ] {
            play.draw([spot], false);
        }
        play.wait(300);
    }),
    ("pen-whole", |s| {
        one_tool(s, Tool::Pen, InkColor::Red, WHOLE, true)
    }),
    ("arrow-small", |s| {
        one_tool(s, Tool::Arrow, InkColor::Red, SMALL, false);
    }),
    ("fading", |s| {
        let mut play = Play::new(s, REGION, Backdrop::Light);
        play.pen();
        play.draw(loop_around([300.0, 200.0], [120.0, 70.0]), false);
        play.wait(200);
        play.stage.set_tool(Tool::Arrow);
        play.draw(line([640.0, 400.0], [430.0, 240.0]), false);
        play.wait(850);
    }),
    ("clicks-dark", |s| clicks(s, Backdrop::Dark)),
    ("clicks-light", |s| clicks(s, Backdrop::Light)),
    ("clicks-busy", |s| clicks(s, Backdrop::Busy)),
    ("held-dark", |s| held_clicks(s, Backdrop::Dark)),
    ("held-light", |s| held_clicks(s, Backdrop::Light)),
    ("keys-dark", |s| some_keys(s, REGION, Backdrop::Dark)),
    ("keys-light", |s| some_keys(s, REGION, Backdrop::Light)),
    ("keys-small", |s| some_keys(s, SMALL, Backdrop::Busy)),
    ("keys-whole", |s| some_keys(s, WHOLE, Backdrop::Light)),
    ("shortcuts-off", |s| {
        shown_keys(s, REGION, Backdrop::Dark, KeyDisplay::Off);
    }),
    ("shortcuts-on", |s| {
        shown_keys(s, REGION, Backdrop::Dark, KeyDisplay::Shortcuts);
    }),
    ("shortcuts-on-light", |s| {
        shown_keys(s, WHOLE, Backdrop::Light, KeyDisplay::Shortcuts);
    }),
    ("typing", |s| {
        shown_keys(s, REGION, Backdrop::Dark, KeyDisplay::All);
    }),
    ("typing-light", |s| {
        shown_keys(s, WHOLE, Backdrop::Light, KeyDisplay::All);
    }),
    ("at-rest", |s| {
        Play::new(s, REGION, Backdrop::Dark);
    }),
    ("at-rest-light", |s| {
        Play::new(s, REGION, Backdrop::Light);
    }),
    ("at-rest-whole", |s| {
        Play::new(s, WHOLE, Backdrop::Dark);
    }),
    ("at-rest-small", |s| {
        Play::new(s, SMALL, Backdrop::Light);
    }),
    ("drawing", |s| drawing(s, REGION, Backdrop::Dark)),
    ("drawing-light", |s| drawing(s, WHOLE, Backdrop::Light)),
    ("discard-asked", |s| discard(s, Backdrop::Dark)),
    ("discard-asked-light", |s| discard(s, Backdrop::Light)),
    ("paused", |s| {
        in_phase(s, REGION, Backdrop::Dark, paused());
    }),
    ("paused-light", |s| {
        in_phase(s, REGION, Backdrop::Light, paused());
    }),
    ("processing", |s| {
        in_phase(s, REGION, Backdrop::Dark, working("Transcribing", None));
    }),
    ("skip-asked", |s| skip(s, Backdrop::Dark)),
    ("processing-part", |s| {
        let state = working("Finding marks", Some(0.6));
        in_phase(s, WHOLE, Backdrop::Light, state);
    }),
    ("annotation-ready", |s| {
        in_phase(s, REGION, Backdrop::Dark, done(true));
    }),
    ("annotation-ready-light", |s| {
        in_phase(s, WHOLE, Backdrop::Light, done(true));
    }),
    ("annotation-warned", |s| {
        in_phase(s, REGION, Backdrop::Dark, warned());
    }),
    ("movie-saved", |s| {
        in_phase(s, REGION, Backdrop::Dark, movie(84_000));
    }),
    ("sharing", |s| {
        in_phase(s, REGION, Backdrop::Dark, sharing(JobPhase::Running));
    }),
    ("link-copied", |s| {
        in_phase(s, REGION, Backdrop::Dark, sharing(JobPhase::Done));
    }),
    ("sharing-failed", |s| {
        in_phase(s, REGION, Backdrop::Dark, sharing(JobPhase::Error));
    }),
    ("meeting-handing-over", |s| {
        in_phase(s, WHOLE, Backdrop::Dark, meeting(JobPhase::Running));
    }),
    ("meeting-failed", |s| {
        in_phase(s, WHOLE, Backdrop::Dark, meeting(JobPhase::Error));
    }),
    ("recording-failed", |s| {
        in_phase(s, REGION, Backdrop::Dark, failed());
    }),
    ("recording-failed-light", |s| {
        in_phase(s, WHOLE, Backdrop::Light, failed());
    }),
];

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Every scene draws something, so none can rot into a blank picture.
    #[test]
    fn every_scene_builds() {
        for (name, scene) in SCENES {
            let mut shared = Shared::default();
            scene(&mut shared);
            let stage = shared.borrow_mut();
            assert!(stage.toolbar_rect().is_some(), "{name} is over already");
        }
    }
}
