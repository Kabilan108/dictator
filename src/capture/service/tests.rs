//! The whole service over its real socket, with fakes for the other parts.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Stdio};

use serde_json::{Value, json};

use super::client::Client;
use super::engine::REVIEW;
use super::fakes::{Act, Fakes, Script, quick_dir, stroke};
use super::*;
use crate::capture::clock::monotonic_ns;
use crate::capture::input::{Keyboard, typed_on};
use crate::capture::model::Event;
use crate::capture::protocol::{
    Action, JobPhase, KeyDisplay, Message, Phase, Preset, StartRequest, State,
};

const LIMIT: Duration = Duration::from_secs(20);

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        let rig = Self { dir: quick_dir() };
        rig.configure(json!({}));
        rig
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Settings under `capture`, with recordings kept in the rig.
    fn configure(&self, mut capture: Value) {
        capture["directory"] = json!(self.path("rec"));
        let config = json!({"capture": capture});
        std::fs::write(self.path("config.json"), config.to_string()).unwrap();
    }

    fn options(&self) -> Options {
        Options {
            socket: self.path("capture.sock"),
            sources: Sources {
                config: self.path("config.json"),
                runtime: self.path("runtime.json"),
            },
            journals: self.path("journals"),
            guard: Guard::Off,
            limits: Limits::default(),
        }
    }

    fn serve(&self, fakes: &Fakes) -> Service {
        Service::start(fakes.parts(), self.options(), |_| {}).unwrap()
    }

    fn client(&self) -> Client {
        let deadline = Instant::now() + LIMIT;
        loop {
            match Client::connect(&self.path("capture.sock")) {
                Ok(client) => return client,
                Err(error) => assert!(Instant::now() < deadline, "{error}"),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn movie(&self) -> Option<String> {
        std::fs::read_to_string(self.path("rec/demo.mp4")).ok()
    }

    /// The one recording's journal, or nothing.
    fn journal(&self) -> String {
        let folder = std::fs::read_dir(self.path("journals"))
            .ok()
            .and_then(|mut folders| folders.next()?.ok());
        folder
            .and_then(|folder| std::fs::read_to_string(folder.path().join("journal.json")).ok())
            .unwrap_or_default()
    }

    /// Keeps the one journal from being saved.
    fn lock_journal(&self, locked: bool) {
        let mode = if locked { 0o500 } else { 0o700 };
        for folder in std::fs::read_dir(self.path("journals")).unwrap() {
            let folder = folder.unwrap().path();
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    fn journals(&self) -> usize {
        std::fs::read_dir(self.path("journals")).map_or(0, Iterator::count)
    }
}

fn start(preset: Preset) -> Command {
    Command::Start(StartRequest {
        preset,
        title: Some("demo".into()),
        ..StartRequest::default()
    })
}

const STOP: Command = Command::Stop { meeting: false };

fn wait_for(client: &mut Client, what: &str, wanted: impl Fn(&State) -> bool) -> State {
    let deadline = Instant::now() + LIMIT;
    while Instant::now() < deadline {
        let state = client.state().unwrap();
        if wanted(&state) {
            return state;
        }
    }
    panic!("never saw: {what}");
}

fn wait_phase(client: &mut Client, phase: Phase) -> State {
    wait_for(client, &format!("{phase:?}"), |state| state.phase == phase)
}

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !check() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn scripted(change: impl FnOnce(&mut Script)) -> Fakes {
    let fakes = Fakes::default();
    change(&mut fakes.script());
    fakes
}

/// Starts a recording in a fresh rig and waits until it runs.
fn recording(preset: Preset, fakes: &Fakes) -> (Rig, Service, Client) {
    let rig = Rig::new();
    let service = rig.serve(fakes);
    let mut client = rig.client();
    client.send(start(preset)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    eventually("the overlay is up", || fakes.called("show"));
    // Long enough to hold the fake's ink.
    std::thread::sleep(Duration::from_millis(20));
    (rig, service, client)
}

#[test]
fn an_annotation_goes_from_start_to_a_copied_bundle() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    client.send(Command::Pause).unwrap();
    wait_phase(&mut client, Phase::Paused);
    client.send(STOP).unwrap();
    let state = wait_for(&mut client, "a copied bundle", |state| {
        state.result.as_ref().is_some_and(|result| result.copied)
    });

    let result = state.result.unwrap();
    assert_eq!(result.recording, rig.path("rec/demo.mp4"));
    assert_eq!(rig.movie().unwrap(), "frames finished");
    assert_eq!(result.size_bytes, 15);
    assert!(result.copied && result.bundle.is_some());
    let warning = result.warning.unwrap();
    assert!(warning.contains("There is no transcript"), "{warning}");

    let script = fakes.script();
    assert_eq!(script.clipboard.text, "summary");
    let files = [result.bundle.unwrap().join("summary.md")];
    assert_eq!(script.clipboard.files, files);
    assert!(!script.had_provider);
    let session = script.session.as_ref().unwrap();
    assert_eq!(session.strokes, [stroke()]);
    assert_eq!((session.events.len(), session.duration_ms), (1, 3000));
    assert!(session.output.is_some(), "where the key labels went");
    assert!(script.phases.contains(&Phase::Processing));
    drop(script);
    assert_eq!(rig.journals(), 0, "a safe result needs no journal");
}

#[test]
fn a_provider_is_passed_on_when_there_is_one() {
    let rig = Rig::new();
    let config = json!({
        "capture": {"directory": rig.path("rec")},
        "api": {"active_provider": "s", "providers": {"s": {"endpoint": "https://s.test", "key": "k"}}}
    });
    std::fs::write(rig.path("config.json"), config.to_string()).unwrap();
    let fakes = Fakes::default();
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    client.send(STOP).unwrap();
    let state = wait_phase(&mut client, Phase::Done);
    assert_eq!(state.result.unwrap().warning, None);
    assert!(fakes.script().had_provider);
}

#[test]
fn ink_is_looked_for_as_long_as_it_was_shown() {
    let rig = Rig::new();
    let configure = |hold: u64| {
        let config = json!({"capture": {"directory": rig.path("rec"), "ink_hold_ms": hold}});
        std::fs::write(rig.path("config.json"), config.to_string()).unwrap();
    };
    configure(2_000);
    let fakes = Fakes::default();
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    eventually("the overlay is up", || fakes.called("show"));
    configure(5_000);
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Done);
    assert_eq!(fakes.script().ink_holds, [2_000, 2_000]);
}

#[test]
fn elapsed_arrives_about_once_a_second() {
    let fakes = Fakes::default();
    let (_rig, _service, mut client) = recording(Preset::Record, &fakes);
    let from = Instant::now();
    let mut seconds = Vec::new();
    while from.elapsed() < Duration::from_millis(3200) {
        seconds.push(client.state().unwrap().elapsed_ms / 1000);
    }
    assert!(
        seconds.starts_with(&[1, 2, 3]) && seconds.len() <= 4,
        "{seconds:?}"
    );
}

#[test]
fn a_second_start_is_refused_and_disturbs_nothing() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = recording(Preset::Record, &fakes);
    let error = rig.client().send(start(Preset::Annotate)).unwrap_err();
    assert!(error.to_string().contains("already under way"));
    client.send(STOP).unwrap();
    assert_eq!(wait_phase(&mut client, Phase::Done).preset, Preset::Record);

    let second = Service::start(Fakes::default().parts(), rig.options(), |_| {});
    let error = second.err().expect("two services share one session");
    assert!(error.to_string().contains("already running"), "{error:#}");
    assert!(rig.client().state().is_ok(), "the first one still answers");
}

#[test]
fn a_recording_outlives_the_client_that_started_it() {
    let fakes = Fakes::default();
    let (rig, _service, client) = recording(Preset::Record, &fakes);
    drop(client);
    let mut client = rig.client();
    assert_eq!(client.state().unwrap().phase, Phase::Recording);
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Done);
}

#[test]
fn cancelling_deletes_the_recording_and_its_journal() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    assert_eq!(rig.journals(), 1);
    client.send(Command::Cancel).unwrap();
    wait_phase(&mut client, Phase::Idle);
    eventually("the movie is deleted", || rig.movie().is_none());
    eventually("the journal is deleted", || rig.journals() == 0);
    eventually("every part ends", || {
        fakes.called("discard") && fakes.called("finish")
    });
}

#[test]
fn cancelling_a_picker_or_a_slow_start_leaves_nothing_behind() {
    for slow in [
        |script: &mut Script| script.pick = Act::Hang,
        |script: &mut Script| script.start = Act::Hang,
    ] {
        let fakes = scripted(slow);
        let rig = Rig::new();
        let _service = rig.serve(&fakes);
        let mut client = rig.client();
        client.send(start(Preset::Annotate)).unwrap();
        wait_phase(&mut client, Phase::Selecting);
        client.send(Command::Cancel).unwrap();
        wait_phase(&mut client, Phase::Idle);
        eventually("the journal is deleted", || rig.journals() == 0);

        *fakes.script() = Script::default();
        client.send(start(Preset::Record)).unwrap();
        wait_phase(&mut client, Phase::Recording);
        assert_eq!(rig.journals(), 1);
    }
}

#[test]
fn a_dying_recorder_keeps_the_movie_even_before_the_overlay_is_up() {
    let fakes = scripted(|script| script.dies_at_once = true);
    let rig = Rig::new();
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Record)).unwrap();
    let warning = |state: State| state.result.unwrap().warning.unwrap();
    let state = wait_phase(&mut client, Phase::Done);
    assert!(warning(state).contains("The window was closed"));

    let fakes = scripted(|script| script.stop = Act::Fail);
    let (rig, _service, mut client) = recording(Preset::Record, &fakes);
    let on_death = fakes.script().on_death.take().unwrap();
    on_death("The encoder crashed".into());
    let state = wait_phase(&mut client, Phase::Done);
    assert!(warning(state).contains("The encoder crashed"));
    assert_eq!(rig.movie().unwrap(), "frames repaired");
}

#[test]
fn failures_before_and_after_the_recording_say_why() {
    for (break_it, expected) in [
        (
            (|script| script.pick = Act::Fail) as fn(&mut Script),
            "The picker failed",
        ),
        (|script| script.start = Act::Fail, "The recorder failed"),
        (|script| script.start = Act::Panic, "internal error"),
        (|script| script.overlay = Act::Fail, "The overlay failed"),
    ] {
        let fakes = scripted(break_it);
        let rig = Rig::new();
        let _service = rig.serve(&fakes);
        let mut client = rig.client();
        client.send(start(Preset::Annotate)).unwrap();
        let state = wait_phase(&mut client, Phase::Error);
        let error = state.error.unwrap();
        assert!(error.contains(expected), "{error}");
        assert_eq!(state.actions, [Action::Start, Action::Dismiss]);
        eventually("nothing is left behind", || {
            rig.movie().is_none() && rig.journals() == 0
        });
    }

    for how in [Act::Fail, Act::Panic] {
        let fakes = scripted(|script| {
            script.pipeline = how;
            script.input = Act::Fail;
        });
        let (rig, _service, mut client) = recording(Preset::Annotate, &fakes);
        client.send(STOP).unwrap();
        let result = wait_phase(&mut client, Phase::Done).result.unwrap();
        let warning = result.warning.unwrap();
        assert!(
            warning.contains("The bundle could not be built"),
            "{warning}"
        );
        assert!(warning.contains("Clicks and keys were not recorded"));
        assert_eq!(rig.movie().unwrap(), "frames finished");
    }
}

#[test]
fn backing_out_of_the_picker_is_not_an_error() {
    let fakes = scripted(|script| script.pick_nothing = true);
    let rig = Rig::new();
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Record)).unwrap();
    eventually("back to idle", || {
        rig.client().state().unwrap().phase == Phase::Idle
    });
}

#[test]
fn a_meeting_reads_no_keys_and_runs_its_command() {
    let rig = Rig::new();
    let script = "mv \"$1\" \"$2/moved.mp4\" && \
                  printf '{\"recording\":\"%s/moved.mp4\",\"job_id\":\"j7\"}' \"$2\"";
    rig.configure(json!({
        "meeting_command": ["/bin/sh", "-c", script, "sh", "{recording}", rig.path("")]
    }));
    let fakes = Fakes::default();
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Meeting)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    client.send(STOP).unwrap();
    let finished =
        |state: &State| matches!(&state.job, Some(job) if job.phase != JobPhase::Running);
    let state = wait_for(&mut client, "the meeting job ends", finished);
    let job = state.job.unwrap();
    assert_eq!((job.error, job.output.as_deref()), (None, Some("j7")));
    assert_eq!(state.result.unwrap().recording, rig.path("moved.mp4"));
    assert!(!fakes.called("input") && !fakes.called("pipeline"));
    assert_eq!(rig.journals(), 0);
}

#[test]
fn a_finished_recording_can_be_renamed_published_and_opened() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = recording(Preset::Record, &fakes);
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Done);

    client
        .send(Command::Rename {
            title: "a/b".into(),
        })
        .unwrap();
    let state = rig.client().state().unwrap();
    let renamed = rig.path("rec/a b.mp4");
    assert_eq!(
        (&*state.title, state.result.unwrap().recording),
        ("a b", renamed.clone())
    );
    assert!(renamed.is_file());
    client.send(Command::OpenFolder).unwrap();
    assert!(fakes.called(&format!("open {}", rig.path("rec").display())));

    let offers = |state: &State| state.actions.contains(&Action::Publish);
    assert!(!offers(&rig.client().state().unwrap()));
    let publish_with = |script: &str| {
        let command = json!(["/bin/sh", "-c", script]);
        let settings = json!({"version": 1, "capture": {"publish_command": command}});
        std::fs::write(rig.path("runtime.json"), settings.to_string()).unwrap();
    };
    publish_with("exit 1");
    wait_for(&mut client, "the new command is noticed", offers);
    let job = |client: &mut Client, phase: JobPhase| {
        wait_for(
            client,
            "the job ends",
            |state| matches!(&state.job, Some(job) if job.phase == phase),
        )
    };
    client.send(Command::Publish).unwrap();
    let state = job(&mut client, JobPhase::Error);
    assert!(offers(&state), "it can be tried again");
    publish_with("echo https://x.test/a");
    client.send(Command::Publish).unwrap();
    let state = job(&mut client, JobPhase::Done);
    let url = state.result.unwrap().url;
    assert_eq!(url.as_deref(), Some("https://x.test/a"));

    std::fs::remove_file(&renamed).unwrap();
    wait_for(&mut client, "the missing file is noticed", |state| {
        !state.actions.contains(&Action::Open)
    });
}

#[test]
fn what_the_overlay_reports_never_comes_back_to_it() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    let first = fakes.script().overlay_handle.clone().unwrap();
    // A held draw key: the overlay has the input, but the pen is off.
    first.set_drawing(true, false);
    first.set_drawing(false, false);
    first.set_drawing(true, true);
    wait_for(&mut client, "drawing", |state| state.drawing);
    let drawing = |fakes: &Fakes| -> Vec<String> {
        let calls = fakes.script().calls.clone();
        calls
            .into_iter()
            .filter(|call| call.contains("draw"))
            .collect()
    };
    let told = [
        "input drawing true",
        "input drawing false",
        "input drawing true",
    ];
    eventually("the collector hears of it", || drawing(&fakes) == told);

    client.send(Command::Draw { on: None }).unwrap();
    eventually("the pen goes down", || {
        drawing(&fakes).last().unwrap() == "draw false"
    });
    client.send(Command::Pause).unwrap();
    client.send(Command::Resume).unwrap();
    eventually("the overlay resumes", || {
        fakes.called("overlay resume, showing Some(Paused)")
    });
    assert!(fakes.called("overlay pause, showing Some(Recording)"));

    first.send(Command::Cancel);
    wait_phase(&mut client, Phase::Idle);
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    let before = drawing(&fakes).len();
    first.set_drawing(true, true);
    client.send(Command::Pause).unwrap();
    assert!(!rig.client().state().unwrap().drawing);
    assert_eq!(
        drawing(&fakes).len(),
        before,
        "it belongs to the old recording"
    );
}

#[test]
fn shown_keys_are_offered_while_they_can_be_read_and_a_change_reaches_the_input() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = recording(Preset::Record, &fakes);
    let show = |keys| Command::ShowKeys { keys };
    let error = client.send(show(KeyDisplay::Off)).unwrap_err();
    assert!(error.to_string().contains("cannot be read"), "{error}");
    let offers = |state: &State| state.actions.contains(&Action::ShowKeys);
    fakes.script().readable.set(true);
    wait_for(&mut client, "the keyboard is noticed", offers);

    client.send(show(KeyDisplay::Off)).unwrap();
    assert_eq!(rig.client().state().unwrap().keys, KeyDisplay::Off);
    client.send(Command::Pause).unwrap();
    client.send(show(KeyDisplay::Shortcuts)).unwrap();
    assert_eq!(rig.client().state().unwrap().keys, KeyDisplay::Shortcuts);
    eventually("the input hears of both", || {
        let calls = fakes.script().calls.clone();
        let shown = calls.iter().filter(|call| call.starts_with("input shows"));
        shown.eq(["input shows Off", "input shows Shortcuts"])
    });
    fakes.script().readable.set(false);
    wait_for(&mut client, "the keyboard is gone", |state| !offers(state));
}

#[test]
fn a_pointer_taken_by_the_overlay_reaches_the_input_of_its_own_recording() {
    let fakes = Fakes::default();
    let (_rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    let first = fakes.script().overlay_handle.clone().unwrap();
    first.set_pointer_taken(true);
    first.set_pointer_taken(false);
    let told = |fakes: &Fakes| -> Vec<String> {
        let calls = fakes.script().calls.clone();
        let about = |call: &String| call.starts_with("input pointer");
        calls.into_iter().filter(about).collect()
    };
    let both = ["input pointer taken true", "input pointer taken false"];
    eventually("the input hears of both", || told(&fakes) == both);
    assert!(!fakes.called("input drawing true"));

    client.send(Command::Cancel).unwrap();
    wait_phase(&mut client, Phase::Idle);
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    first.set_pointer_taken(true);
    client.send(Command::Pause).unwrap();
    assert_eq!(told(&fakes), both, "it belongs to the old recording");
}

/// A recording whose input worker is busy saving for longer than any of this
/// takes.
fn with_a_busy_input_worker(fakes: &Fakes) -> (Rig, Service, Client) {
    fakes.script().readable.set(true);
    let (rig, service, mut client) = recording(Preset::Annotate, fakes);
    wait_for(&mut client, "the keyboard is read", |state| {
        state.actions.contains(&Action::ShowKeys)
    });
    fakes.script().checkpoint_takes = Duration::from_secs(3);
    fakes.script().calls.clear();
    eventually("a checkpoint begins", || fakes.called("checkpoint"));
    (rig, service, client)
}

#[test]
fn keys_are_off_for_the_input_before_anyone_is_told_so() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = with_a_busy_input_worker(&fakes);
    let show = |keys| Command::ShowKeys { keys };
    let asked_ns = monotonic_ns();
    client.send(show(KeyDisplay::Off)).unwrap();
    assert!(fakes.called("input shows Off"), "the worker was waited for");
    assert!(fakes.script().keys_shown_at[0] >= asked_ns);
    assert_eq!(rig.client().state().unwrap().keys, KeyDisplay::Off);

    fakes.script().show_keys = Act::Fail;
    let error = client.send(show(KeyDisplay::Shortcuts)).unwrap_err();
    assert!(error.to_string().contains("keyboard reader"), "{error}");
    assert_eq!(rig.client().state().unwrap().keys, KeyDisplay::Off);
}

#[test]
fn a_change_of_the_shown_keys_counts_from_when_it_was_asked_for() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = with_a_busy_input_worker(&fakes);
    let takes = Duration::from_millis(400);
    fakes.script().show_keys_takes = takes;
    let first = std::thread::spawn(move || {
        let keys = KeyDisplay::Off;
        client.send(Command::ShowKeys { keys }).unwrap();
    });
    let shown = |fakes: &Fakes| fakes.script().keys_shown_at.clone();
    eventually("the engine is busy", || shown(&fakes).len() == 1);
    // This one waits for the engine as well.
    let keys = KeyDisplay::Shortcuts;
    rig.client().send(Command::ShowKeys { keys }).unwrap();
    first.join().unwrap();
    let [first, second] = shown(&fakes)[..] else {
        panic!("two changes");
    };
    assert!(second - first < takes.as_nanos() as u64, "{first} {second}");
}

/// A recording that a real key reader listens to.
struct Typing {
    fakes: Fakes,
    rig: Rig,
    _service: Service,
    client: Client,
    keyboard: Keyboard,
    overlay: ServiceHandle,
}

impl Typing {
    fn new(keys: KeyDisplay) -> Self {
        let (collector, keyboard) = typed_on(keys);
        let fakes = scripted(|script| script.collector = Some(Box::new(collector)));
        let rig = Rig::new();
        let service = rig.serve(&fakes);
        let mut client = rig.client();
        let start = StartRequest {
            title: Some("demo".into()),
            keys: Some(keys),
            ..StartRequest::default()
        };
        client.send(Command::Start(start)).unwrap();
        wait_for(&mut client, "the keyboard is read", |state| {
            state.actions.contains(&Action::ShowKeys)
        });
        eventually("the overlay is up", || fakes.called("show"));
        let overlay = fakes.script().overlay_handle.clone().unwrap();
        let mut typing = Self {
            fakes,
            rig,
            _service: service,
            client,
            keyboard,
            overlay,
        };
        // Input opens on a lane of its own.
        eventually("a key is heard", || {
            typing.keyboard.tap(Keyboard::DRAW);
            typing.keyboard.look();
            !typing.keyboard.heard().is_empty()
        });
        typing
    }

    /// The engine deals with nothing while `during` runs: it waits for its
    /// settings, which come from a pipe that nobody writes to.
    fn with_the_engine_still<T>(&mut self, during: impl FnOnce(&mut Self) -> T) -> T {
        let config = self.rig.path("config.json");
        let settings = std::fs::read(&config).unwrap();
        std::fs::remove_file(&config).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&config).status();
        assert!(made.unwrap().success());
        // Refused, but it reads the settings first.
        self.overlay.send(start(Preset::Record));
        let open = |config: &Path| {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).custom_flags(libc::O_NONBLOCK);
            options.open(config)
        };
        // Opening for writing works only once someone reads.
        let mut pipe = None;
        eventually("the engine reads its settings", || {
            pipe = open(&config).ok();
            pipe.is_some()
        });
        let result = during(self);
        std::fs::remove_file(&config).unwrap();
        std::fs::write(&config, &settings).unwrap();
        pipe.unwrap().write_all(&settings).unwrap();
        result
    }

    fn show(&self, keys: KeyDisplay) {
        self.overlay.send(Command::ShowKeys { keys });
    }

    fn chord(&mut self, code: u16) -> Vec<String> {
        self.keyboard.press(Keyboard::CTRL);
        self.keyboard.tap(code);
        self.keyboard.look();
        self.keyboard.release(Keyboard::CTRL);
        self.keyboard.heard()
    }

    fn shows(&self) -> KeyDisplay {
        self.rig.client().state().unwrap().keys
    }

    fn wait_until_shown(&self, keys: KeyDisplay) {
        eventually("the state follows", || self.shows() == keys);
    }

    /// What the bundle has of the keys.
    fn kept(mut self) -> Vec<String> {
        self.client.send(STOP).unwrap();
        wait_phase(&mut self.client, Phase::Done);
        let script = self.fakes.script();
        let events = &script.session.as_ref().unwrap().events;
        let texts = events.iter().filter_map(|event| match event {
            Event::Keys { text, .. } => Some(text.clone()),
            _ => None,
        });
        texts.collect()
    }
}

const NOTHING: [&str; 0] = [];

#[test]
fn from_the_moment_keys_are_turned_off_none_is_in_the_feed_or_the_bundle() {
    let mut typing = Typing::new(KeyDisplay::Shortcuts);
    assert_eq!(typing.chord(Keyboard::C), ["Ctrl+C"]);
    typing.with_the_engine_still(|typing| {
        // Pressed before, and not decided yet.
        typing.keyboard.press(Keyboard::CTRL);
        typing.keyboard.press(Keyboard::A);
        typing.show(KeyDisplay::Off);
        typing.keyboard.look();
        assert_eq!(typing.keyboard.heard(), NOTHING);
        typing.keyboard.release(Keyboard::CTRL);
        assert_eq!(typing.chord(Keyboard::E), NOTHING);
    });
    typing.wait_until_shown(KeyDisplay::Off);
    assert_eq!(typing.chord(Keyboard::E), NOTHING);
    assert_eq!(typing.kept(), ["Ctrl+C"]);
}

#[test]
fn a_word_that_is_being_typed_ends_where_keys_are_turned_off() {
    for next in [KeyDisplay::Off, KeyDisplay::Shortcuts] {
        let mut typing = Typing::new(KeyDisplay::All);
        typing.keyboard.tap(Keyboard::C);
        typing.keyboard.tap(Keyboard::A);
        typing.keyboard.look();
        assert_eq!(typing.keyboard.heard().last().unwrap(), "ca");
        typing.with_the_engine_still(|typing| {
            typing.show(next);
            typing.keyboard.tap(Keyboard::E);
            typing.keyboard.look();
            assert_eq!(typing.keyboard.heard(), NOTHING);
        });
        typing.wait_until_shown(next);
        assert_eq!(typing.kept(), ["ca"], "{next:?}");
    }
}

#[test]
fn a_change_that_is_refused_shows_nothing_meanwhile_and_keys_again_after() {
    let mut typing = Typing::new(KeyDisplay::Shortcuts);
    typing.with_the_engine_still(|typing| {
        typing.show(KeyDisplay::All);
        assert_eq!(typing.chord(Keyboard::A), NOTHING);
    });
    eventually("keys show again", || !typing.chord(Keyboard::C).is_empty());
    assert_eq!(typing.shows(), KeyDisplay::Shortcuts);

    // The core cannot be had, so nobody can change it.
    let mut other = typing.rig.client();
    let error = typing.keyboard.hang(|| {
        let keys = KeyDisplay::Off;
        other.send(Command::ShowKeys { keys }).unwrap_err()
    });
    assert!(error.to_string().contains("does not answer"), "{error}");
    assert_eq!(typing.shows(), KeyDisplay::Shortcuts);
    eventually("keys show again", || !typing.chord(Keyboard::C).is_empty());
    let kept = typing.kept();
    assert!(!kept.concat().contains('A'), "{}", kept.len());
}

/// Its keys were not shut when the request came, so one may have shown since.
#[test]
fn a_change_from_before_the_keyboard_was_read_is_refused() {
    let mut typing = Typing::new(KeyDisplay::Shortcuts);
    let door = typing.overlay.door.clone();
    typing.with_the_engine_still(|typing| {
        door.before_the_collector_is_there(|| typing.show(KeyDisplay::Off));
        assert_eq!(typing.chord(Keyboard::C), ["Ctrl+C"]);
    });
    // The engine is through with the first by the time it answers this one.
    let keys = KeyDisplay::All;
    assert!(typing.client.send(Command::ShowKeys { keys }).is_err());
    assert_eq!(typing.shows(), KeyDisplay::Shortcuts);
    let keys = KeyDisplay::Off;
    typing.client.send(Command::ShowKeys { keys }).unwrap();
    assert_eq!(typing.shows(), KeyDisplay::Off);
}

#[test]
fn a_change_shuts_only_the_recording_it_is_for() {
    let mut typing = Typing::new(KeyDisplay::Shortcuts);
    let first = typing.overlay.clone();
    typing.client.send(Command::Cancel).unwrap();
    wait_phase(&mut typing.client, Phase::Idle);
    // For the one that has just ended, whoever it comes from.
    first.send(Command::ShowKeys {
        keys: KeyDisplay::Off,
    });
    let keys = KeyDisplay::Off;
    assert!(typing.client.send(Command::ShowKeys { keys }).is_err());

    let mut next = Typing::new(KeyDisplay::Shortcuts);
    let stale = ServiceHandle::for_run(next.overlay.door.clone(), 0);
    next.with_the_engine_still(|next| {
        stale.send(Command::ShowKeys { keys });
        assert_eq!(next.chord(Keyboard::C), ["Ctrl+C"]);
        next.show(keys);
        assert_eq!(next.chord(Keyboard::A), NOTHING);
    });
    next.wait_until_shown(keys);
}

#[test]
fn changes_that_overtake_the_engine_show_nothing_until_the_last_is_made() {
    use KeyDisplay::{Off, Shortcuts};
    for (asked, ends) in [
        (vec![Off, Shortcuts, Off], Off),
        (vec![Off, Shortcuts], Shortcuts),
    ] {
        let mut typing = Typing::new(Shortcuts);
        typing.with_the_engine_still(|typing| {
            typing.keyboard.press(Keyboard::CTRL);
            for keys in asked {
                typing.show(keys);
                typing.keyboard.tap(Keyboard::A);
                typing.keyboard.look();
                assert_eq!(typing.keyboard.heard(), NOTHING);
            }
        });
        // Refused or made, the engine is through with all of them by then.
        typing
            .client
            .send(Command::Draw { on: Some(false) })
            .unwrap();
        assert_eq!(typing.shows(), ends);
        typing.keyboard.tap(Keyboard::A);
        typing.keyboard.look();
        assert_eq!(typing.keyboard.heard(), NOTHING, "Ctrl was down before");
        typing.keyboard.release(Keyboard::CTRL);
        let shown = typing.chord(Keyboard::C);
        assert_eq!(shown.is_empty(), ends == Off);
        assert_eq!(typing.kept().is_empty(), ends == Off);
    }
}

#[test]
fn pausing_drawing_and_the_draw_key_work_through_a_change() {
    let mut typing = Typing::new(KeyDisplay::Shortcuts);
    typing.keyboard.press(Keyboard::DRAW);
    typing.with_the_engine_still(|typing| {
        typing.show(KeyDisplay::Off);
        assert_eq!(typing.chord(Keyboard::A)[1..], NOTHING);
        typing.keyboard.release(Keyboard::DRAW);
        typing.keyboard.look();
        assert_eq!(typing.keyboard.heard(), ["draw key false"]);
        typing.overlay.set_drawing(true, true);
        typing.overlay.set_drawing(false, false);
        typing.overlay.send(Command::Pause);
        typing.overlay.send(Command::ShowKeys {
            keys: KeyDisplay::Shortcuts,
        });
        typing.overlay.send(Command::Resume);
        assert_eq!(typing.chord(Keyboard::A), NOTHING);
    });
    typing.wait_until_shown(KeyDisplay::Shortcuts);
    eventually("keys show again", || !typing.chord(Keyboard::C).is_empty());
    let kept = typing.kept();
    assert!(!kept.is_empty() && !kept.concat().contains('A'));
}

#[test]
fn what_the_overlay_takes_is_not_the_apps_from_the_moment_it_says_so() {
    let fakes = Fakes::default();
    let (_rig, _service, _client) = with_a_busy_input_worker(&fakes);
    let overlay = fakes.script().overlay_handle.clone().unwrap();
    overlay.set_pointer_taken(true);
    assert!(fakes.called("input pointer taken true"));
    overlay.set_drawing(true, true);
    assert!(fakes.called("input drawing true"));
}

#[test]
fn the_socket_is_private_and_survives_nonsense() {
    let rig = Rig::new();
    drop(UnixListener::bind(rig.path("capture.sock")).unwrap());
    let service = rig.serve(&Fakes::default());
    let mode = rig.path("capture.sock").metadata().unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);

    let mut stream = UnixStream::connect(rig.path("capture.sock")).unwrap();
    stream.set_read_timeout(Some(LIMIT)).unwrap();
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    let mut next = || -> Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
    assert_eq!(next()["type"], "state");
    stream
        .write_all(b"\nnonsense\n{\"id\":\"a\",\"cmd\":\"fly\"}\n{\"id\":\"b\",\"cmd\":\"stop\"}\n")
        .unwrap();
    for id in [Value::Null, json!("a"), json!("b")] {
        let reply = next();
        assert_eq!(
            (&reply["type"], &reply["ok"]),
            (&json!("reply"), &json!(false))
        );
        assert_eq!(reply.get("id").unwrap_or(&Value::Null), &id);
        assert!(
            reply["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty())
        );
    }
    // The service stops reading at the limit, so the tail may be refused.
    let _ = stream.write_all(&vec![b'x'; 2 * super::socket::MAX_LINE_BYTES]);
    let mut rest = String::new();
    let _ = BufReader::new(stream).read_to_string(&mut rest);

    assert_eq!(rig.client().state().unwrap().phase, Phase::Idle);
    drop(service);
    assert!(!rig.path("capture.sock").exists());
}

#[test]
fn a_client_that_never_reads_is_dropped_and_holds_nobody_up() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    let mut stuck = UnixStream::connect(rig.path("capture.sock")).unwrap();
    let mut slowest = Duration::ZERO;
    for on in 0..3000 {
        let asked = Instant::now();
        client
            .send(Command::Draw {
                on: Some(on % 2 == 0),
            })
            .unwrap();
        slowest = slowest.max(asked.elapsed());
    }
    assert!(slowest < Duration::from_secs(2), "{slowest:?}");
    stuck.set_read_timeout(Some(LIMIT)).unwrap();
    let mut received = Vec::new();
    // Ends only because the service hung up.
    let _ = stuck.read_to_end(&mut received);
    let states = received.iter().filter(|byte| **byte == b'\n').count();
    assert!(states < 3000, "it was sent everything: {states}");
}

#[test]
fn many_short_connections_do_not_use_up_the_client_limit() {
    let rig = Rig::new();
    let _service = rig.serve(&Fakes::default());
    for _ in 0..200 {
        assert_eq!(rig.client().state().unwrap().phase, Phase::Idle);
    }
}

/// The service in a process of its own, for tests that end it from outside.
#[test]
#[ignore = "run by the tests that follow"]
fn service_child() {
    let dir = PathBuf::from(std::env::var_os("CAPTURE_TEST_DIR").unwrap());
    let options = Options {
        socket: dir.join("capture.sock"),
        sources: Sources {
            config: dir.join("config.json"),
            runtime: dir.join("runtime.json"),
        },
        journals: dir.join("journals"),
        guard: Guard::Off,
        limits: Limits {
            part: Duration::from_secs(4),
            shut_down: Duration::from_secs(3),
            ..Limits::default()
        },
    };
    let fakes = scripted(
        |script| match std::env::var("CAPTURE_TEST_STUCK").as_deref() {
            Ok("pipeline") => script.pipeline = Act::Hang,
            Ok("pipeline-stall") => script.pipeline = Act::Stall,
            Ok("discard") => script.discard = Act::Stall,
            Ok("overlay") => script.overlay_shows = Act::Stall,
            _ => {}
        },
    );
    let on_exit = |ended: &Result<(), String>| {
        if ended.is_err() {
            std::process::exit(1);
        }
    };
    let mut parts = fakes.parts();
    if std::env::var("CAPTURE_TEST_STUCK").as_deref() == Ok("real-input") {
        parts.input = Arc::new(SimulatedInput::default());
    }
    let service = Service::start(parts, options, on_exit).unwrap();
    service.stop_on_signals().unwrap();
    service.wait().unwrap();
}

struct ServiceProcess(Child);

impl ServiceProcess {
    /// `stuck` names the part that never finishes.
    fn start(rig: &Rig, stuck: &str) -> Self {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "capture::service::tests::service_child"])
            .args(["--ignored", "--nocapture"])
            .env("CAPTURE_TEST_DIR", rig.dir.path())
            .env("CAPTURE_TEST_STUCK", stuck)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Self(command.spawn().unwrap())
    }

    fn end(mut self, signal: libc::c_int) -> std::process::ExitStatus {
        let pid = libc::pid_t::try_from(self.0.id()).unwrap();
        // SAFETY: the child has not been waited for, so the PID is its own.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        self.0.wait().unwrap()
    }
}

impl Drop for ServiceProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn recording_process(rig: &Rig, preset: Preset, stuck: &str) -> (ServiceProcess, Client) {
    let process = ServiceProcess::start(rig, stuck);
    let mut client = rig.client();
    client.send(start(preset)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    // Long enough to hold the fake's ink.
    std::thread::sleep(Duration::from_millis(20));
    (process, client)
}

#[test]
fn sigterm_finishes_the_movie_and_the_next_start_builds_the_bundle() {
    let rig = Rig::new();
    let (process, _client) = recording_process(&rig, Preset::Annotate, "");
    assert!(process.end(libc::SIGTERM).success());
    assert_eq!(rig.movie().unwrap(), "frames finished");
    assert!(!rig.path("capture.sock").exists());

    let fakes = Fakes::default();
    let _service = rig.serve(&fakes);
    let state = wait_phase(&mut rig.client(), Phase::Done);
    let result = state.result.unwrap();
    assert!(result.bundle.is_some());
    assert!(result.warning.unwrap().starts_with("Finished after"));
    assert_eq!(fakes.script().session.as_ref().unwrap().strokes, [stroke()]);
    assert_eq!(
        fakes.script().clipboard.text,
        "",
        "nobody asked for it just now"
    );
    assert_eq!(rig.journals(), 0);
}

#[test]
fn sigterm_interrupts_a_bundle_and_leaves_it_for_the_next_start() {
    let rig = Rig::new();
    let (process, mut client) = recording_process(&rig, Preset::Annotate, "pipeline");
    client.send(STOP).unwrap();
    wait_for(
        &mut client,
        "analysing",
        |state| matches!(&state.progress, Some(progress) if progress.step == "Transcribing"),
    );
    assert!(process.end(libc::SIGTERM).success());

    let _service = rig.serve(&Fakes::default());
    let state = wait_phase(&mut rig.client(), Phase::Done);
    assert!(state.result.unwrap().bundle.is_some());
}

#[test]
fn a_crash_is_recovered_with_what_was_saved_by_then() {
    for wait in [false, true] {
        let rig = Rig::new();
        let (process, _client) = recording_process(&rig, Preset::Annotate, "");
        let is_saved = || rig.journal().contains("Ctrl+K");
        if wait {
            eventually("a checkpoint", is_saved);
        }
        assert!(!process.end(libc::SIGKILL).success());
        // On a busy computer there can be one without the wait.
        let (events, warned) = if is_saved() {
            (1, "from its last seconds may be missing")
        } else {
            (0, "Clicks, keys, the pointer and windows were lost")
        };
        assert!(
            rig.path("capture.sock").exists(),
            "a crash cleans nothing up"
        );
        assert_eq!(rig.movie().unwrap(), "frames");

        let fakes = Fakes::default();
        let _service = rig.serve(&fakes);
        let state = wait_phase(&mut rig.client(), Phase::Done);
        assert_eq!(rig.movie().unwrap(), "frames repaired");
        assert_eq!(
            (state.title.as_str(), state.label.as_str()),
            ("demo", "DP-1 1280×720")
        );
        let warning = state.result.unwrap().warning.unwrap();
        assert!(warning.starts_with("Recovered after"), "{warning}");
        assert!(warning.contains(warned), "{warning}");
        let script = fakes.script();
        assert_eq!(script.session.as_ref().unwrap().events.len(), events);
        assert_eq!(rig.journals(), 0);
    }
}

/// The real collector, with a simulated niri and without devices.
#[derive(Default)]
struct SimulatedInput(std::sync::Mutex<Vec<tempfile::TempDir>>);

impl super::ports::Input for SimulatedInput {
    fn start(
        &self,
        setup: super::ports::InputSetup,
    ) -> Result<Box<dyn super::ports::Collecting>, String> {
        let options = super::input::options(setup);
        assert!(options.paused, "it must not read before the gate opens");
        let (collector, folder) = crate::capture::input::simulated(options);
        self.0.lock().unwrap().push(folder);
        Ok(Box::new(collector))
    }
}

#[test]
fn the_real_collector_is_recovered_after_a_crash() {
    let rig = Rig::new();
    let (process, _client) = recording_process(&rig, Preset::Annotate, "real-input");
    eventually("a checkpoint with the window", || {
        rig.journal().contains("app1")
    });
    process.end(libc::SIGKILL);

    let fakes = Fakes::default();
    let _service = rig.serve(&fakes);
    wait_phase(&mut rig.client(), Phase::Done);
    let script = fakes.script();
    let session = script.session.as_ref().unwrap();
    assert_eq!(session.windows.len(), 1);
    assert!(session.events.iter().any(|event| matches!(
        event,
        crate::capture::model::Event::AppChange { app, .. } if app == "app1"
    )));
}

#[test]
fn the_real_collector_goes_on_after_a_pause_and_a_refused_request() {
    let fakes = Fakes::default();
    let rig = Rig::new();
    let mut parts = fakes.parts();
    parts.input = Arc::new(SimulatedInput::default());
    let _service = Service::start(parts, rig.options(), |_| {}).unwrap();
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    client.send(Command::Pause).unwrap();
    // Refused, and it still closed the input for a moment.
    client.send(Command::Pause).unwrap_err();
    client.send(Command::Resume).unwrap();
    // The window is only kept by a collector that reads again.
    eventually("a checkpoint with the window", || {
        rig.journal().contains("app1")
    });
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Done);
    let script = fakes.script();
    assert!(!script.session.as_ref().unwrap().windows.is_empty());
}

#[test]
fn a_recording_that_cannot_be_recovered_is_kept_and_not_tried_forever() {
    let rig = Rig::new();
    let (process, _client) = recording_process(&rig, Preset::Record, "");
    process.end(libc::SIGKILL);

    let service = rig.serve(&scripted(|script| script.recover = Act::Fail));
    let error = wait_phase(&mut rig.client(), Phase::Error).error.unwrap();
    assert!(error.contains("The repair failed"), "{error}");
    assert!(error.contains(&rig.path("rec/demo.mp4").display().to_string()));
    drop(service);
    assert_eq!(rig.movie().unwrap(), "frames");

    let fakes = Fakes::default();
    let _service = rig.serve(&fakes);
    assert_eq!(rig.client().state().unwrap().phase, Phase::Idle);
    assert!(!fakes.called("recover"));
}

#[test]
fn a_meeting_cut_short_is_handed_over_after_the_restart() {
    let rig = Rig::new();
    let handed = rig.path("handed");
    rig.configure(json!({"meeting_command": ["cp", "{recording}", handed]}));
    let (process, _client) = recording_process(&rig, Preset::Meeting, "");
    assert!(process.end(libc::SIGTERM).success());
    assert!(!handed.exists());

    let _service = rig.serve(&Fakes::default());
    eventually("the meeting command runs", || handed.is_file());
    eventually("the journal is done with", || rig.journals() == 0);
}

#[test]
fn a_meeting_cut_short_before_any_sound_is_kept_after_the_restart() {
    let rig = Rig::new();
    let handed = rig.path("handed");
    rig.configure(json!({"meeting_command": ["cp", "{recording}", handed]}));
    let (process, _client) = recording_process(&rig, Preset::Meeting, "");
    process.end(libc::SIGKILL);

    let _service = rig.serve(&scripted(|script| script.silent = true));
    let mut client = rig.client();
    let state = wait_phase(&mut client, Phase::Done);
    let result = state.result.unwrap();
    assert!(result.warning.unwrap().contains("has no sound"));
    assert!(result.recording.is_file());
    eventually("the journal is done with", || rig.journals() == 0);
    assert!(!handed.exists());
}

#[test]
fn messages_reach_followers_in_order() {
    let fakes = Fakes::default();
    let rig = Rig::new();
    let _service = rig.serve(&fakes);
    let mut follower = rig.client();
    let mut client = rig.client();
    client.send(start(Preset::Record)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    client.send(STOP).unwrap();
    let mut phases = Vec::new();
    while phases.last() != Some(&Phase::Done) {
        if let Some(Message::State(state)) = follower.receive().unwrap()
            && phases.last() != Some(&state.phase)
        {
            phases.push(state.phase);
        }
    }
    assert_eq!(
        phases,
        [
            Phase::Idle,
            Phase::Selecting,
            Phase::Recording,
            Phase::Processing,
            Phase::Done
        ]
    );
}

#[test]
fn a_setting_changed_while_idle_reaches_the_defaults() {
    let rig = Rig::new();
    let _service = rig.serve(&Fakes::default());
    let mut client = rig.client();
    assert_eq!(client.state().unwrap().defaults.keys, KeyDisplay::Shortcuts);
    let mut wanted = rig.options().sources.load().settings;
    wanted.keys = KeyDisplay::Off;
    rig.options().sources.save(&wanted).unwrap();
    let state = wait_for(&mut client, "the new default", |state| {
        state.defaults.keys == KeyDisplay::Off
    });
    assert_eq!(state.phase, Phase::Idle);
}

/// Just enough of logind, on a bus of its own.
mod logind {
    use zbus::object_server::SignalEmitter;
    use zbus::zvariant::OwnedObjectPath;

    pub const SESSION: &str = "/org/freedesktop/login1/session/_34";
    pub const USER: &str = "/org/freedesktop/login1/user/self";
    pub const MANAGER: &str = "/org/freedesktop/login1";

    pub struct Manager;

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Manager {
        fn get_user(&self, _uid: u32) -> OwnedObjectPath {
            USER.try_into().unwrap()
        }

        #[zbus(signal)]
        pub async fn prepare_for_sleep(
            emitter: &SignalEmitter<'_>,
            start: bool,
        ) -> zbus::Result<()>;
    }

    pub struct User;

    #[zbus::interface(name = "org.freedesktop.login1.User")]
    impl User {
        #[zbus(property)]
        fn display(&self) -> (String, OwnedObjectPath) {
            ("4".into(), SESSION.try_into().unwrap())
        }
    }

    pub struct Session {
        pub locked: bool,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Session")]
    impl Session {
        #[zbus(property)]
        fn locked_hint(&self) -> bool {
            self.locked
        }

        #[zbus(signal)]
        pub async fn lock(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    }
}

#[test]
#[ignore = "run on a private bus by the next test"]
fn locking_child() {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let bus = runtime
        .block_on(async {
            zbus::connection::Builder::address(address.as_str())?
                .serve_at(logind::MANAGER, logind::Manager)?
                .serve_at(logind::USER, logind::User)?
                .serve_at(logind::SESSION, logind::Session { locked: false })?
                .name("org.freedesktop.login1")?
                .build()
                .await
        })
        .unwrap();
    let set_locked = |locked: bool| {
        runtime.block_on(async {
            let session = bus
                .object_server()
                .interface::<_, logind::Session>(logind::SESSION)
                .await
                .unwrap();
            let mut inside = session.get_mut().await;
            inside.locked = locked;
            inside
                .locked_hint_changed(session.signal_emitter())
                .await
                .unwrap();
        });
    };
    let sleep = |asleep: bool| {
        let emitter = zbus::object_server::SignalEmitter::new(&bus, logind::MANAGER).unwrap();
        runtime
            .block_on(logind::Manager::prepare_for_sleep(&emitter, asleep))
            .unwrap();
    };

    let rig = Rig::new();
    let fakes = Fakes::default();
    let options = Options {
        guard: Guard::Bus(address),
        ..rig.options()
    };
    let _service = Service::start(fakes.parts(), options, |_| {}).unwrap();
    let mut client = rig.client();

    // Until the watcher is connected there is nothing to see it by, so lock
    // until it is noticed.
    set_locked(true);
    wait_for(&mut client, "no start while locked", |state| {
        !state.actions.contains(&Action::Start)
    });
    assert!(client.send(start(Preset::Record)).is_err());
    set_locked(false);
    wait_for(&mut client, "a start after unlocking", |state| {
        state.actions.contains(&Action::Start)
    });

    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    eventually("input is read", || fakes.called("input resume"));
    set_locked(true);
    let state = wait_phase(&mut client, Phase::Paused);
    assert_eq!(state.actions, [Action::Stop, Action::Cancel]);
    assert!(client.send(Command::Resume).is_err());
    assert!(client.send(Command::TogglePause).is_err());
    let since = |what: &str| {
        let calls = fakes.script().calls.clone();
        let at = calls.iter().rposition(|call| call == what);
        at.map_or(Vec::new(), |at| calls[at + 1..].to_vec())
    };
    eventually("the recorder and the input pause", || {
        let calls = since("input resume");
        calls.contains(&"input pause".into()) && calls.contains(&"pause".into())
    });

    set_locked(false);
    let state = wait_for(&mut client, "it can be resumed", |state| {
        state.actions.contains(&Action::Resume)
    });
    assert_eq!(state.phase, Phase::Paused, "only the user resumes");
    client.send(Command::Resume).unwrap();
    wait_phase(&mut client, Phase::Recording);
    // Each has a queue of its own, so only its own order tells anything.
    eventually("the recorder and the input go on", || {
        since("pause").contains(&"resume".into())
            && since("input pause").contains(&"input resume".into())
    });

    // The session locks before the first picture and never unlocks.
    client.send(Command::Cancel).unwrap();
    wait_phase(&mut client, Phase::Idle);
    fakes.script().calls.clear();
    fakes.script().start_takes = Duration::from_millis(400);
    client.send(start(Preset::Annotate)).unwrap();
    eventually("the recorder starts", || fakes.called("starting"));
    set_locked(true);
    wait_phase(&mut client, Phase::Paused);
    eventually("the recording begins", || fakes.called("begin"));
    let calls = fakes.script().calls.clone();
    let at = |what: &str| calls.iter().position(|call| call == what).unwrap();
    assert!(at("pause") < at("begin"), "{calls:?}");
    client.send(STOP).unwrap();
    let state = wait_phase(&mut client, Phase::Idle);
    let notice = state.error.unwrap();
    assert!(notice.contains("paused from beginning to end"), "{notice}");
    assert_eq!((rig.movie(), rig.journals()), (None, 0));
    set_locked(false);
    wait_for(&mut client, "unlocked", |state| {
        state.actions.contains(&Action::Start)
    });
    fakes.script().start_takes = Duration::ZERO;
    client.send(start(Preset::Annotate)).unwrap();
    assert_eq!(wait_phase(&mut client, Phase::Recording).error, None);

    // Unlocked again before anyone could ask logind about it.
    eventually("input is read", || fakes.called("input resume"));
    set_locked(true);
    set_locked(false);
    wait_for(&mut client, "paused and unlocked", |state| {
        state.phase == Phase::Paused && state.actions.contains(&Action::Resume)
    });
    client.send(Command::Resume).unwrap();
    wait_phase(&mut client, Phase::Recording);

    // The session locks while the overlay is still opening.
    client.send(Command::Cancel).unwrap();
    wait_phase(&mut client, Phase::Idle);
    fakes.script().calls.clear();
    fakes.script().overlay_opens_in = Duration::from_millis(400);
    client.send(start(Preset::Annotate)).unwrap();
    eventually("the overlay opens", || fakes.called("opening"));
    set_locked(true);
    wait_phase(&mut client, Phase::Paused);
    assert!(
        !fakes.called("input resume"),
        "it read the lock screen: {:?}",
        fakes.script().calls
    );
    eventually("the input pauses", || fakes.called("input pause"));
    set_locked(false);
    wait_for(&mut client, "unlocked", |state| {
        state.actions.contains(&Action::Resume)
    });
    fakes.script().overlay_opens_in = Duration::ZERO;
    client.send(Command::Resume).unwrap();
    wait_phase(&mut client, Phase::Recording);
    eventually("input is read", || fakes.called("input resume"));

    sleep(true);
    wait_phase(&mut client, Phase::Paused);
    sleep(false);
    wait_for(&mut client, "awake", |state| {
        state.actions.contains(&Action::Resume)
    });
    client.send(Command::Resume).unwrap();
    wait_phase(&mut client, Phase::Recording);

    let emitter = zbus::object_server::SignalEmitter::new(&bus, logind::SESSION).unwrap();
    runtime.block_on(logind::Session::lock(&emitter)).unwrap();
    wait_phase(&mut client, Phase::Paused);
    client.send(STOP).unwrap();
    let result = wait_phase(&mut client, Phase::Done).result.unwrap();
    let warning = result.warning.unwrap();
    assert!(
        warning.contains("paused when the session locked"),
        "{warning}"
    );
    assert!(!warning.contains("would not have"), "{warning}");
}

#[test]
fn locking_and_sleeping_pause_until_the_user_resumes() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("bus.conf");
    std::fs::write(
        &config,
        r#"<busconfig>
            <type>session</type>
            <listen>unix:tmpdir=/tmp</listen>
            <auth>EXTERNAL</auth>
            <policy context="default">
                <allow own="*"/>
                <allow send_destination="*"/>
                <allow receive_sender="*"/>
            </policy>
        </busconfig>"#,
    )
    .unwrap();
    let output = std::process::Command::new("dbus-run-session")
        .arg("--config-file")
        .arg(&config)
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "capture::service::tests::locking_child"])
        .arg("--ignored")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_recording_nobody_guards_says_so() {
    let fakes = Fakes::default();
    let rig = Rig::new();
    let options = Options {
        guard: Guard::Bus("unix:path=/nonexistent/bus".into()),
        ..rig.options()
    };
    let _service = Service::start(fakes.parts(), options, |_| {}).unwrap();
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    std::thread::sleep(Duration::from_millis(300));
    client.send(STOP).unwrap();
    let result = wait_phase(&mut client, Phase::Done).result.unwrap();
    assert!(
        result
            .warning
            .unwrap()
            .contains("Locking the screen would not have paused")
    );
}

fn job_ended(client: &mut Client) -> State {
    wait_for(
        client,
        "the job ends",
        |state| matches!(&state.job, Some(job) if job.phase != JobPhase::Running),
    )
}

#[test]
fn a_failed_hand_off_is_tried_again_on_request() {
    let rig = Rig::new();
    let ready = rig.path("ready");
    let script = "[ -e \"$1\" ] || { echo 'the inbox is full' >&2; exit 1; }";
    rig.configure(json!({
        "meeting_command": ["/bin/sh", "-c", script, "sh", ready, "{recording}"]
    }));
    let _service = rig.serve(&Fakes::default());
    let mut client = rig.client();
    client.send(start(Preset::Meeting)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    client.send(STOP).unwrap();
    let state = job_ended(&mut client);
    assert_eq!(state.job.unwrap().error.unwrap(), "the inbox is full");
    assert!(state.actions.contains(&Action::Meeting));

    std::fs::write(&ready, "").unwrap();
    client.send(Command::Meeting).unwrap();
    let state = job_ended(&mut client);
    assert_eq!(state.job.unwrap().phase, JobPhase::Done);
    assert!(!state.actions.contains(&Action::Meeting));
    assert!(client.send(Command::Meeting).is_err());
}

#[test]
fn a_crash_during_a_hand_off_leaves_it_unknown() {
    let rig = Rig::new();
    let runs = rig.path("runs");
    let script = "echo run >> \"$1\"; exec sleep 2";
    rig.configure(json!({
        "meeting_command": ["/bin/sh", "-c", script, "sh", runs]
    }));
    let (process, mut client) = recording_process(&rig, Preset::Meeting, "");
    client.send(STOP).unwrap();
    eventually("the meeting command runs", || runs.is_file());
    process.end(libc::SIGKILL);

    let _service = rig.serve(&Fakes::default());
    let state = wait_phase(&mut rig.client(), Phase::Done);
    assert!(!state.actions.contains(&Action::Meeting));
    assert!(state.actions.contains(&Action::Rename));
    let warning = state.result.unwrap().warning.unwrap();
    assert!(
        warning.contains("may already have been handed"),
        "{warning}"
    );
    assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\n");
}

#[test]
fn input_is_read_only_once_the_recording_is_known_to_run() {
    let fakes = Fakes::default();
    let (_rig, _service, _client) = recording(Preset::Annotate, &fakes);
    eventually("input is read", || fakes.called("input resume"));
    // The recorder has a queue of its own, so where it begins varies.
    eventually("the recording begins", || fakes.called("begin"));
    let mut calls = fakes.script().calls.clone();
    calls.retain(|call| call != "begin");
    let expected = [
        "starting",
        "start",
        "input",
        "opening",
        "show",
        "input resume",
    ];
    assert_eq!(calls, expected);
}

#[test]
fn a_hand_off_that_cannot_be_recorded_does_not_happen() {
    let rig = Rig::new();
    let handed = rig.path("handed");
    rig.configure(json!({"meeting_command": ["cp", "{recording}", handed]}));
    let _service = rig.serve(&Fakes::default());
    let mut client = rig.client();
    client.send(start(Preset::Meeting)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    let folder = rig.path("journals");
    let aside = rig.path("aside");
    std::fs::rename(&folder, &aside).unwrap();
    std::fs::write(&folder, "in the way").unwrap();
    client.send(STOP).unwrap();
    let state = job_ended(&mut client);
    let job = state.job.unwrap();
    assert_eq!(job.phase, JobPhase::Error, "{job:?}");
    assert!(!handed.exists());
    assert!(
        state.actions.contains(&Action::Meeting),
        "it can be retried"
    );

    std::fs::remove_file(&folder).unwrap();
    std::fs::rename(&aside, &folder).unwrap();
    client.send(Command::Meeting).unwrap();
    let state = job_ended(&mut client);
    assert_eq!(state.job.unwrap().phase, JobPhase::Done);
    assert!(handed.is_file());
    eventually("the journal is done with", || rig.journals() == 0);
}

#[test]
fn a_crash_during_a_repeated_hand_off_is_remembered_too() {
    let rig = Rig::new();
    let runs = rig.path("runs");
    let script = "echo run >> \"$1\"; exec sleep 2";
    rig.configure(json!({
        "meeting_command": ["/bin/sh", "-c", script, "sh", runs]
    }));
    let (process, mut client) = recording_process(&rig, Preset::Annotate, "");
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Done);
    client
        .send(Command::Rename {
            title: "renamed".into(),
        })
        .unwrap();
    client.send(Command::Meeting).unwrap();
    eventually("the meeting command runs", || runs.is_file());
    process.end(libc::SIGKILL);

    let _service = rig.serve(&Fakes::default());
    let state = wait_phase(&mut rig.client(), Phase::Done);
    assert!(!state.actions.contains(&Action::Meeting));
    let result = state.result.unwrap();
    assert_eq!(result.recording, rig.path("rec/renamed.mp4"));
    assert!(
        result
            .warning
            .unwrap()
            .contains("may already have been handed")
    );
}

#[test]
fn a_cancelled_recording_stays_gone_after_a_crash() {
    let rig = Rig::new();
    let (process, mut client) = recording_process(&rig, Preset::Record, "discard");
    client.send(Command::Cancel).unwrap();
    process.end(libc::SIGKILL);
    assert!(rig.movie().is_some(), "the crash came before the deletion");

    let fakes = Fakes::default();
    let _service = rig.serve(&fakes);
    eventually("the journal is done with", || rig.journals() == 0);
    assert_eq!(rig.movie(), None);
    assert_eq!(rig.client().state().unwrap().phase, Phase::Idle);
    assert!(!fakes.called("recover"));
}

#[test]
fn finishing_a_cancel_never_deletes_another_recording() {
    let rig = Rig::new();
    let (process, mut client) = recording_process(&rig, Preset::Record, "discard");
    client.send(Command::Cancel).unwrap();
    process.end(libc::SIGKILL);
    let movie = rig.path("rec/demo.mp4");
    std::fs::write(rig.path("rec/new"), "someone else's").unwrap();
    std::fs::rename(rig.path("rec/new"), &movie).unwrap();

    let _service = rig.serve(&Fakes::default());
    eventually("the journal is done with", || rig.journals() == 0);
    assert_eq!(rig.movie().unwrap(), "someone else's");
}

#[test]
fn the_service_ends_with_its_ui_and_finishes_the_movie() {
    type Ui = fn() -> Result<()>;
    let endings: [(Ui, bool); 2] = [(|| Ok(()), true), (|| bail!("no display"), false)];
    for (ui, well) in endings {
        let fakes = Fakes::default();
        let (rig, service, _client) = recording(Preset::Record, &fakes);
        assert_eq!(service.run_beside(ui).is_ok(), well);
        assert_eq!(rig.movie().unwrap(), "frames finished");
    }

    let fakes = Fakes::default();
    let (rig, service, _client) = recording(Preset::Record, &fakes);
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        service.run_beside(|| panic!("the UI panicked on purpose"))
    }));
    assert!(panicked.is_err());
    assert_eq!(rig.movie().unwrap(), "frames finished");
}

#[test]
fn giving_up_on_a_bundle_survives_a_restart() {
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let rig = Rig::new();
        let (process, mut client) = recording_process(&rig, Preset::Annotate, "pipeline-stall");
        client.send(STOP).unwrap();
        wait_for(
            &mut client,
            "analysing",
            |state| matches!(&state.progress, Some(progress) if progress.step == "Transcribing"),
        );
        client.send(Command::Cancel).unwrap();
        process.end(signal);

        let fakes = Fakes::default();
        let _service = rig.serve(&fakes);
        eventually("the journal is done with", || rig.journals() == 0);
        assert!(!fakes.called("pipeline"), "signal {signal}");
        assert!(fakes.called("clear") || signal == libc::SIGTERM);
        assert_eq!(rig.movie().unwrap(), "frames finished");
    }
}

#[test]
fn a_recording_on_a_drive_that_is_away_waits_for_it() {
    let rig = Rig::new();
    let (process, _client) = recording_process(&rig, Preset::Record, "");
    process.end(libc::SIGKILL);
    std::fs::rename(rig.path("rec"), rig.path("unmounted")).unwrap();

    let service = rig.serve(&Fakes::default());
    let error = wait_phase(&mut rig.client(), Phase::Error).error.unwrap();
    assert!(error.contains("cannot be reached"), "{error}");
    drop(service);
    assert_eq!(rig.journals(), 1);

    std::fs::rename(rig.path("unmounted"), rig.path("rec")).unwrap();
    let _service = rig.serve(&Fakes::default());
    wait_phase(&mut rig.client(), Phase::Done);
    assert_eq!(rig.movie().unwrap(), "frames repaired");
    assert_eq!(rig.journals(), 0);
}

#[test]
fn a_recording_given_up_on_keeps_no_keys_and_no_voice() {
    let rig = Rig::new();
    let (process, mut client) = recording_process(&rig, Preset::Annotate, "");
    wait_for(&mut client, "two seconds", |state| state.elapsed_ms >= 2000);
    process.end(libc::SIGKILL);
    let folder = std::fs::read_dir(rig.path("journals"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let journal = std::fs::read_to_string(folder.join("journal.json")).unwrap();
    assert!(journal.contains("Ctrl+K"), "the checkpoint had no keys");
    std::fs::write(folder.join("narration.wav"), "voice").unwrap();

    let _service = rig.serve(&scripted(|script| script.recover = Act::Fail));
    wait_phase(&mut rig.client(), Phase::Error);
    let left: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|file| file.unwrap().file_name())
        .collect();
    assert_eq!(left, ["abandoned.json"]);
    let abandoned = std::fs::read_to_string(folder.join("abandoned.json")).unwrap();
    assert!(!abandoned.contains("Ctrl+K"));
    assert!(abandoned.contains("demo.mp4"));
}

#[test]
fn a_meeting_starts_with_its_first_picture() {
    let rig = Rig::new();
    let told = rig.path("told");
    let script = "printf %s \"$1\" > \"$2\"";
    rig.configure(json!({
        "meeting_command": ["/bin/sh", "-c", script, "sh", "{started_at}", told]
    }));
    let picking = Duration::from_millis(700);
    let _service = rig.serve(&scripted(|script| script.pick_takes = picking));
    let mut client = rig.client();
    let asked = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    client.send(start(Preset::Meeting)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    client.send(STOP).unwrap();
    job_ended(&mut client);
    let started: f64 = std::fs::read_to_string(told).unwrap().parse().unwrap();
    let waited = started - asked.as_secs_f64();
    assert!(waited >= picking.as_secs_f64() - 0.05, "{waited}");
}

fn killed_while_analysing() -> Rig {
    let rig = Rig::new();
    let (process, mut client) = recording_process(&rig, Preset::Annotate, "pipeline");
    client.send(STOP).unwrap();
    wait_for(
        &mut client,
        "analysing",
        |state| matches!(&state.progress, Some(progress) if progress.step == "Transcribing"),
    );
    process.end(libc::SIGKILL);
    rig
}

#[test]
fn an_interrupted_bundle_is_built_again_in_its_own_folder() {
    let rig = killed_while_analysing();
    let fakes = Fakes::default();
    let _service = rig.serve(&fakes);
    let state = wait_phase(&mut rig.client(), Phase::Done);
    assert!(state.result.unwrap().bundle.is_some());
    assert!(fakes.called("pipeline"));
    assert!(!fakes.called("allocate"), "it left the first folder behind");
}

#[test]
fn a_recording_that_ran_out_of_disk_is_tried_again_at_every_start() {
    let rig = Rig::new();
    let full = |script: &mut Script| {
        script.recover = Act::Fail;
        script.recovers_later = true;
    };
    let fakes = scripted(|script| {
        script.stop = Act::Fail;
        full(script);
    });
    let service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Record)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    let on_death = fakes.script().on_death.take().unwrap();
    on_death("The disk is full".into());
    let error = wait_phase(&mut client, Phase::Error).error.unwrap();
    assert!(error.contains("The disk is full"), "{error}");
    assert!(error.contains("tries to repair it"), "{error}");
    client.send(Command::Dismiss).unwrap();
    drop(service);

    for _ in 0..3 {
        let _service = rig.serve(&scripted(full));
        let error = wait_phase(&mut rig.client(), Phase::Error).error.unwrap();
        assert!(error.contains("could not be recovered yet"), "{error}");
        assert_eq!(rig.journals(), 1);
    }

    let _service = rig.serve(&Fakes::default());
    wait_phase(&mut rig.client(), Phase::Done);
    assert_eq!(rig.movie().unwrap(), "frames repaired");
    assert_eq!(rig.journals(), 0);
}

#[test]
fn a_bundle_that_was_finished_before_the_crash_is_not_built_twice() {
    let rig = killed_while_analysing();
    let fakes = scripted(|script| script.bundle_finished = true);
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    let state = wait_phase(&mut client, Phase::Done);
    assert!(state.result.unwrap().bundle.is_some());
    assert!(!fakes.called("pipeline") && !fakes.called("allocate"));
    client.send(Command::Copy).unwrap();
    assert_eq!(fakes.script().clipboard.text, "summary");
}

#[test]
fn work_that_hangs_ends_the_service_and_the_next_one_goes_on() {
    for hang in [
        (|script| script.stop = Act::Stall) as fn(&mut Script),
        |script| script.pipeline = Act::Stall,
    ] {
        let rig = Rig::new();
        let fakes = scripted(hang);
        let short = Duration::from_millis(500);
        let options = Options {
            limits: Limits {
                stop: short,
                analysis: short,
                shut_down: short,
                ..Limits::default()
            },
            ..rig.options()
        };
        let service = Service::start(fakes.parts(), options, |_| {}).unwrap();
        let mut client = rig.client();
        client.send(start(Preset::Annotate)).unwrap();
        wait_phase(&mut client, Phase::Recording);
        client.send(STOP).unwrap();
        let error = service.wait().unwrap_err();
        assert!(error.to_string().contains("got stuck"), "{error}");
        assert_eq!(rig.journals(), 1);

        let _service = rig.serve(&Fakes::default());
        let state = wait_phase(&mut rig.client(), Phase::Done);
        assert!(state.result.unwrap().bundle.is_some());
        assert_eq!(rig.journals(), 0);
    }
}

const BLOCKED: Duration = Duration::from_secs(10);
/// Far less than a blocked part takes, and enough for a busy machine.
const PROMPT: Duration = Duration::from_secs(3);

fn blocked_rig() -> (Rig, Fakes, Service, Client) {
    let fakes = scripted(|script| script.blocks = BLOCKED);
    let rig = Rig::new();
    let options = Options {
        limits: Limits {
            shut_down: Duration::from_millis(300),
            ..Limits::default()
        },
        ..rig.options()
    };
    let service = Service::start(fakes.parts(), options, |_| {}).unwrap();
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    (rig, fakes, service, client)
}

fn promptly(client: &mut Client, command: Command) -> (u64, u64) {
    let before = monotonic_ns();
    let asked = Instant::now();
    client.send(command.clone()).unwrap();
    assert!(
        asked.elapsed() < PROMPT,
        "{command:?}: {:?}",
        asked.elapsed()
    );
    (before, monotonic_ns())
}

#[test]
fn blocked_parts_hold_up_no_request_and_no_time_is_added() {
    let (_rig, fakes, _service, mut client) = blocked_rig();
    promptly(&mut client, Command::Pause);
    wait_phase(&mut client, Phase::Paused);
    promptly(&mut client, Command::Resume);
    wait_phase(&mut client, Phase::Recording);
    let (before, after) = promptly(&mut client, STOP);
    wait_phase(&mut client, Phase::Processing);
    eventually("the recorder is told", || {
        fakes.script().stopped_at.is_some()
    });
    let stopped = fakes.script().stopped_at.unwrap();
    assert!((before..=after).contains(&stopped));
    assert!(
        !fakes.called("input resume"),
        "nothing was ready to be read"
    );
}

#[test]
fn a_blocked_recording_can_be_cancelled_and_another_one_started() {
    let (rig, fakes, _service, mut client) = blocked_rig();
    promptly(&mut client, Command::Cancel);
    wait_phase(&mut client, Phase::Idle);
    eventually("the movie is deleted", || rig.movie().is_none());
    fakes.script().blocks = Duration::ZERO;
    fakes.script().calls.clear();
    promptly(&mut client, start(Preset::Annotate));
    wait_phase(&mut client, Phase::Recording);
    eventually("the new recording has its overlay and input", || {
        fakes.called("show") && fakes.called("input resume")
    });
}

#[test]
fn a_stop_does_not_wait_behind_a_slow_resume() {
    let late = Duration::from_secs(6);
    let fakes = scripted(|script| script.resume_takes = late);
    let (_rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    promptly(&mut client, Command::Pause);
    promptly(&mut client, Command::Resume);
    eventually("the recorder resumes", || fakes.called("resume"));
    let (before, after) = promptly(&mut client, STOP);
    eventually("the recorder is told", || {
        fakes.script().stopped_at.is_some()
    });
    let stopped = fakes.script().stopped_at.unwrap();
    assert!((before..=after).contains(&stopped));
}

/// A start that failed has a card and never had an overlay, so its buttons only
/// know the recording from the state.
#[test]
fn a_late_press_on_a_card_never_reaches_the_next_recording() {
    let fakes = scripted(|script| script.pick = Act::Fail);
    let rig = Rig::new();
    let service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Error);
    eventually("the overlay heard of it", || {
        fakes.script().phases.last() == Some(&Phase::Error)
    });
    let failed = fakes.script().run;

    fakes.script().pick = Act::Succeed;
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    for command in [STOP, Command::Cancel, Command::Dismiss] {
        service.handle().for_recording(failed).send(command);
    }
    // Answered after those, which went the same way.
    client.send(Command::Draw { on: Some(true) }).unwrap();
    assert_eq!(client.state().unwrap().phase, Phase::Recording);

    let running = fakes.script().run;
    assert_ne!(running, failed);
    service
        .handle()
        .for_recording(running)
        .send(Command::Cancel);
    wait_phase(&mut client, Phase::Idle);
}

#[test]
fn an_overlay_cannot_command_the_recording_after_its_own() {
    let fakes = Fakes::default();
    let (_rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    let old = fakes.script().overlay_handle.take().unwrap();
    client.send(Command::Cancel).unwrap();
    wait_phase(&mut client, Phase::Idle);
    // Its recorder pauses, too, and that must not be taken for the next one's.
    eventually("the first recorder is gone", || fakes.called("discard"));
    fakes.script().calls.clear();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    for command in [STOP, Command::Pause, Command::Cancel] {
        old.send(command);
    }
    client.send(Command::Draw { on: Some(true) }).unwrap();
    let state = client.state().unwrap();
    assert_eq!(state.phase, Phase::Recording);
    assert!(!fakes.called("pause"), "the recorder was paused");
}

#[test]
fn an_overlay_cannot_cut_off_the_input_of_the_recording_after_its_own() {
    let fakes = Fakes::default();
    let (_rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    let old = fakes.script().overlay_handle.take().unwrap();
    client.send(Command::Cancel).unwrap();
    wait_phase(&mut client, Phase::Idle);
    eventually("the first recorder is gone", || fakes.called("discard"));
    fakes.script().calls.clear();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    eventually("input is read", || fakes.called("input resume"));
    fakes.script().calls.clear();
    for command in [STOP, Command::Pause, Command::TogglePause, Command::Cancel] {
        old.send(command);
    }
    client.send(Command::Draw { on: Some(true) }).unwrap();
    assert_eq!(client.state().unwrap().phase, Phase::Recording);
    let calls = fakes.script().calls.clone();
    let cut = |call: &String| call.contains("pause") || call.contains("resume");
    assert!(!calls.iter().any(cut), "{calls:?}");

    // Its own overlay still does.
    let own = fakes.script().overlay_handle.take().unwrap();
    own.send(Command::Pause);
    wait_phase(&mut client, Phase::Paused);
    assert!(fakes.called("input pause"));
}

#[test]
fn a_part_that_hangs_ends_the_service_even_when_it_is_kept_busy() {
    for hang in [
        (|script| script.overlay_shows = Act::Stall) as fn(&mut Script),
        |script| script.input = Act::Stall,
        |script| script.discard = Act::Stall,
    ] {
        let rig = Rig::new();
        let fakes = scripted(hang);
        let short = Duration::from_millis(500);
        let options = Options {
            limits: Limits {
                part: short,
                shut_down: short,
                ..Limits::default()
            },
            ..rig.options()
        };
        let (ended, end) = std::sync::mpsc::channel();
        let on_exit = move |result: &Result<(), String>| ended.send(result.clone()).unwrap();
        let service = Service::start(fakes.parts(), options, on_exit).unwrap();
        let mut client = rig.client();
        client.send(start(Preset::Annotate)).unwrap();
        wait_phase(&mut client, Phase::Recording);
        if fakes.script().discard == Act::Stall {
            client.send(Command::Cancel).unwrap();
        }
        let deadline = Instant::now() + LIMIT;
        // More often than the engine looks at the time by itself.
        while client.send(Command::Rename { title: "no".into() }).is_err()
            && end.try_recv().is_err()
        {
            assert!(Instant::now() < deadline, "nothing noticed the hang");
            std::thread::sleep(Duration::from_millis(20));
        }
        let error = service.wait().unwrap_err();
        assert!(error.to_string().contains("got stuck"), "{error}");
    }
}

#[test]
fn a_hung_overlay_makes_the_process_fail_and_the_next_one_recover() {
    let rig = Rig::new();
    let (mut process, _client) = recording_process(&rig, Preset::Annotate, "overlay");
    let status = process.0.wait().unwrap();
    assert_eq!(status.code(), Some(1), "systemd restarts only a failure");
    assert_eq!(rig.journals(), 1);

    let _service = rig.serve(&Fakes::default());
    let state = wait_phase(&mut rig.client(), Phase::Done);
    assert!(state.result.unwrap().bundle.is_some());
}

#[test]
fn lost_input_keeps_the_last_checkpoint_and_the_ink() {
    let fakes = scripted(|script| {
        script.input_stop = Act::Panic;
    });
    let (rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    eventually("a checkpoint", || rig.journal().contains("Ctrl+K"));
    client.send(STOP).unwrap();
    let result = wait_phase(&mut client, Phase::Done).result.unwrap();
    let warning = result.warning.unwrap();
    assert!(
        warning.contains("clicks and keys may be missing"),
        "{warning}"
    );
    let script = fakes.script();
    let session = script.session.as_ref().unwrap();
    assert_eq!((session.events.len(), session.strokes.len()), (1, 1));
}

#[test]
fn nothing_drawn_after_the_stop_reaches_the_bundle() {
    let fakes = scripted(|script| script.late_ink = true);
    let (_rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Done);
    let script = fakes.script();
    let strokes = &script.session.as_ref().unwrap().strokes;
    assert_eq!(strokes.len(), 2, "one began after the stop");
    let hour = 60 * 60 * 1000;
    assert!(strokes.iter().all(|stroke| stroke.t1 < hour));
    assert!(
        strokes
            .iter()
            .flat_map(|stroke| &stroke.points)
            .all(|point| point.t < hour)
    );
    let at = |what: &str| script.calls.iter().position(|call| call.starts_with(what));
    assert!(at("overlay pause") < at("finish"), "{:?}", script.calls);
}

#[test]
fn a_moved_movie_without_room_is_finished_where_it_went() {
    let rig = Rig::new();
    let script = "mv \"$1\" \"$2/moved.mp4\" && \
                  printf '{\"recording\":\"%s/moved.mp4\"}' \"$2\"";
    rig.configure(json!({
        "meeting_command": ["/bin/sh", "-c", script, "sh", "{recording}", rig.path("")]
    }));
    let service = rig.serve(&scripted(|script| script.no_room = true));
    let mut client = rig.client();
    client.send(start(Preset::Meeting)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    client.send(STOP).unwrap();
    assert_eq!(job_ended(&mut client).job.unwrap().error, None);
    drop(service);
    assert_eq!(rig.journals(), 1);

    let _service = rig.serve(&Fakes::default());
    eventually("the journal is done with", || rig.journals() == 0);
    let moved = std::fs::read_to_string(rig.path("moved.mp4")).unwrap();
    assert!(moved.ends_with("repaired"), "{moved}");
}

#[test]
fn a_movie_that_cannot_be_finished_is_not_tried_forever() {
    for (break_it, starts) in [
        ((|script| script.recover = Act::Fail) as fn(&mut Script), 1),
        (|script| script.recover = Act::Panic, 3),
    ] {
        let rig = Rig::new();
        let service = rig.serve(&scripted(|script| script.no_room = true));
        let mut client = rig.client();
        client.send(start(Preset::Record)).unwrap();
        wait_phase(&mut client, Phase::Recording);
        client.send(STOP).unwrap();
        wait_phase(&mut client, Phase::Done);
        drop(service);
        for _ in 0..starts {
            assert_eq!(rig.journals(), 1);
            let fakes = scripted(break_it);
            let _service = rig.serve(&fakes);
            eventually("it is tried or given up", || {
                fakes.called("recovering") || rig.journals() == 0
            });
        }
        eventually("it is given up", || rig.journals() == 0);
        assert_eq!(rig.journals(), 0);
        assert!(rig.movie().is_some());
    }
}

#[test]
fn a_movie_that_takes_too_long_to_finish_is_not_tried_forever() {
    let rig = Rig::new();
    let service = rig.serve(&scripted(|script| script.no_room = true));
    let mut client = rig.client();
    client.send(start(Preset::Record)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Done);
    drop(service);

    for _ in 0..2 {
        assert_eq!(rig.journals(), 1);
        // It answers after the watchdog looked and before the service is gone.
        let fakes = scripted(|script| {
            script.no_room = true;
            script.recover_takes = REVIEW + Duration::from_secs(3);
        });
        let options = Options {
            limits: Limits {
                stop: Duration::from_millis(500),
                ..Limits::default()
            },
            ..rig.options()
        };
        let service = Service::start(fakes.parts(), options, |_| {}).unwrap();
        let error = service.wait().unwrap_err();
        assert!(error.to_string().contains("got stuck"), "{error}");
        assert!(fakes.called("recover"), "it gave no answer");
    }
    let fakes = Fakes::default();
    let _service = rig.serve(&fakes);
    eventually("it is given up", || rig.journals() == 0);
    assert!(!fakes.called("recovering") && rig.movie().is_some());
}

#[test]
fn a_bundle_whose_folder_cannot_be_noted_is_not_built() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    let folder = rig.path("journals");
    std::fs::rename(&folder, rig.path("aside")).unwrap();
    std::fs::write(&folder, "in the way").unwrap();
    client.send(STOP).unwrap();
    let result = wait_phase(&mut client, Phase::Done).result.unwrap();
    assert!(result.warning.unwrap().contains("could not be noted"));
    assert!(!fakes.called("pipeline") && fakes.called("clear"));
    assert!(rig.movie().is_some());
}

#[test]
fn copying_says_whether_it_worked_to_whoever_is_waiting() {
    let fakes = Fakes::default();
    let (_rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    client.send(STOP).unwrap();
    eventually("the overlay ends", || {
        fakes.script().ending_copied.is_some()
    });
    assert_eq!(fakes.script().ending_copied, Some(true));
    fakes.script().copy = Act::Fail;
    let error = client.send(Command::Copy).unwrap_err();
    assert!(error.to_string().contains("The copy failed"), "{error}");

    // A clipboard that takes long holds up neither the socket nor, for more
    // than two seconds, the overlay.
    let (_rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    fakes.script().copy = Act::Succeed;
    fakes.script().ending_copied = None;
    fakes.script().copy_takes = Duration::from_secs(6);
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Done);
    assert_eq!(fakes.script().ending_copied, None);
    let done = Instant::now();
    eventually("the overlay ends", || {
        fakes.script().ending_copied.is_some()
    });
    assert_eq!(fakes.script().ending_copied, Some(false));
    assert!(done.elapsed() > Duration::from_secs(1));
}

#[test]
fn a_copy_that_took_too_long_is_an_error_in_time_and_never_reaches_the_clipboard() {
    let fakes = Fakes::default();
    let (_rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    client.send(STOP).unwrap();
    wait_for(&mut client, "a copied bundle", |state| {
        state.result.as_ref().is_some_and(|result| result.copied)
    });
    fakes.script().clipboard = Default::default();
    fakes.script().clip_takes = Duration::from_secs(9);
    let asked = Instant::now();
    let error = client.send(Command::Copy).unwrap_err();
    assert!(error.to_string().contains("in time"), "{error}");
    assert!(asked.elapsed() < Duration::from_secs(8));
    std::thread::sleep(Duration::from_secs(10).saturating_sub(asked.elapsed()));
    assert_eq!(fakes.script().clipboard.text, "");
}

#[test]
fn an_ending_is_shown_even_when_the_overlay_never_opened() {
    let fakes = scripted(|script| script.overlay_shows = Act::Fail);
    let rig = Rig::new();
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Record)).unwrap();
    wait_for(&mut client, "the overlay is given up", |state| {
        state.phase == Phase::Recording
    });
    eventually("the overlay fails", || fakes.called("opening"));
    std::thread::sleep(Duration::from_millis(100));
    client.send(STOP).unwrap();
    let warning = wait_phase(&mut client, Phase::Done).result.unwrap().warning;
    assert!(warning.unwrap().contains("could not be opened"));
    eventually("the overlay hears of the ending", || {
        fakes.script().phases.last() == Some(&Phase::Done)
    });
}

#[test]
fn an_overlay_that_did_not_open_before_the_stop_is_no_failure() {
    let fakes = scripted(|script| {
        script.overlay_shows = Act::Fail;
        script.overlay_opens_in = Duration::from_millis(600);
    });
    let rig = Rig::new();
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    eventually("the overlay is opening", || fakes.called("opening"));
    client.send(STOP).unwrap();
    let state = wait_phase(&mut client, Phase::Done);
    let result = state.result.unwrap();
    assert!(result.bundle.is_some());
    let warning = result.warning.unwrap_or_default();
    assert!(!warning.contains("overlay"), "{warning}");
}

#[test]
fn a_pause_while_the_input_starts_reaches_the_overlay() {
    let fakes = scripted(|script| script.blocks = Duration::from_millis(700));
    let rig = Rig::new();
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    // All of this comes before the overlay is asked to open.
    client.send(Command::Draw { on: Some(true) }).unwrap();
    client.send(Command::Pause).unwrap();
    client.send(Command::Resume).unwrap();
    client.send(Command::Draw { on: Some(true) }).unwrap();
    client.send(Command::Pause).unwrap();
    assert!(!fakes.called("opening"));
    eventually("the overlay is up", || fakes.called("show"));
    let clock = fakes.script().clocks.overlay.clone().unwrap();
    assert!(clock.is_paused(), "it shows a running recording");
    client.send(Command::Resume).unwrap();
    client.send(Command::Draw { on: Some(true) }).unwrap();
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Done);
    let clocks = fakes.script().clocks.clone();
    assert!(clocks.overlay.is_some());
    assert_eq!(clocks.overlay, clocks.engine);
}

#[test]
fn a_pen_turned_on_before_the_overlay_is_there_is_on_in_it() {
    let fakes = scripted(|script| script.blocks = Duration::from_millis(500));
    let rig = Rig::new();
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    client.send(Command::Draw { on: None }).unwrap();
    eventually("the pen", || fakes.called("draw true"));
    let calls = fakes.script().calls.clone();
    let at = |what: &str| calls.iter().position(|call| call == what);
    assert!(
        at("show").is_some() && at("show") < at("draw true"),
        "{calls:?}"
    );
}

#[test]
fn a_ui_that_never_answers_ends_the_service() {
    use super::ui::UiRequest;

    let (port, inbox) = super::ui::ui_channel();
    let quit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Opens the overlay and then hangs with whatever else it is asked.
    let ui = std::thread::spawn({
        let quit = Arc::clone(&quit);
        move || {
            let mut asked = Vec::new();
            while !quit.load(std::sync::atomic::Ordering::SeqCst) {
                match inbox.next() {
                    Some(UiRequest::Show { reply, .. }) => reply.send(Ok(())),
                    request => asked.extend(request),
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let rig = Rig::new();
    let fakes = Fakes::default();
    let mut parts = fakes.parts();
    parts.overlay = Arc::new(port);
    let options = Options {
        limits: Limits {
            // Longer than the service itself waits for the ink.
            part: Duration::from_millis(4700),
            shut_down: Duration::from_millis(500),
            ..Limits::default()
        },
        ..rig.options()
    };
    let service = Service::start(parts, options, |_| {}).unwrap();
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    eventually("input is read", || fakes.called("input resume"));
    client.send(STOP).unwrap();
    let (ended, end) = std::sync::mpsc::channel();
    std::thread::spawn(move || ended.send(service.wait()));
    let error = end.recv_timeout(LIMIT).expect("it went on").unwrap_err();
    assert!(
        error.to_string().contains("Closing the overlay got stuck"),
        "{error}"
    );
    quit.store(true, std::sync::atomic::Ordering::SeqCst);
    ui.join().unwrap();
}

#[test]
fn ink_and_events_are_saved_although_the_movie_fails() {
    let fakes = scripted(|script| {
        script.stop = Act::Fail;
        script.recover = Act::Fail;
        script.recovers_later = true;
    });
    let rig = Rig::new();
    let service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    eventually("the overlay is up", || fakes.called("show"));
    std::thread::sleep(Duration::from_millis(20));
    assert!(!rig.journal().contains("Ctrl+K"), "a checkpoint came first");
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Error);
    drop(service);

    let fakes = Fakes::default();
    let _service = rig.serve(&fakes);
    wait_phase(&mut rig.client(), Phase::Done);
    let script = fakes.script();
    let session = script.session.as_ref().unwrap();
    assert_eq!((session.events.len(), session.strokes.len()), (1, 1));
}

#[test]
fn a_paused_recording_is_saved_once() {
    let fakes = Fakes::default();
    let rig = Rig::new();
    let _service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    eventually("the overlay is up", || fakes.called("show"));
    client.send(Command::Pause).unwrap();
    assert!(!rig.journal().contains("Ctrl+K"), "a checkpoint came first");
    eventually("a checkpoint", || rig.journal().contains("Ctrl+K"));
}

#[test]
fn a_bundle_that_hangs_again_is_given_up_and_holds_nothing_up() {
    let short = Duration::from_millis(500);
    for hang in [Act::Stall, Act::Hang] {
        let rig = killed_while_analysing();
        for _ in 0..2 {
            let options = Options {
                limits: Limits {
                    analysis: short,
                    shut_down: short,
                    ..Limits::default()
                },
                ..rig.options()
            };
            let fakes = scripted(|script| script.pipeline = hang);
            let service = Service::start(fakes.parts(), options, |_| {}).unwrap();
            let error = service.wait().unwrap_err();
            assert!(error.to_string().contains("got stuck"), "{error}");
        }
        let _service = rig.serve(&scripted(|script| script.pipeline = hang));
        let error = wait_phase(&mut rig.client(), Phase::Error).error.unwrap();
        assert!(error.contains("could not be recovered"), "{error}");
        assert!(rig.movie().is_some());
    }
}

#[test]
fn ending_the_service_does_not_count_against_a_bundle() {
    let rig = killed_while_analysing();
    for _ in 0..3 {
        let fakes = scripted(|script| script.pipeline = Act::Hang);
        let service = rig.serve(&fakes);
        eventually("the bundle is under way", || {
            fakes.script().session.is_some()
        });
        service.handle().shut_down();
        service.wait().unwrap();
    }
    let _service = rig.serve(&Fakes::default());
    let state = wait_phase(&mut rig.client(), Phase::Done);
    assert!(state.result.unwrap().bundle.is_some());
}

#[test]
fn a_bundle_waits_until_its_attempts_can_be_counted() {
    let rig = killed_while_analysing();
    let fakes = Fakes::default();
    rig.lock_journal(true);
    let service = rig.serve(&fakes);
    let error = wait_phase(&mut rig.client(), Phase::Error).error.unwrap();
    assert!(error.contains("could not be noted"), "{error}");
    assert!(fakes.script().session.is_none(), "the bundle was begun");
    service.handle().shut_down();
    service.wait().unwrap();

    rig.lock_journal(false);
    let _service = rig.serve(&fakes);
    let state = wait_phase(&mut rig.client(), Phase::Done);
    assert!(state.result.unwrap().bundle.is_some());
}

#[test]
fn a_cancelled_start_that_ends_late_leaves_the_next_recorder_alone() {
    let fakes = scripted(|script| script.start_takes = Duration::from_secs(2));
    let rig = Rig::new();
    let service = rig.serve(&fakes);
    let mut client = rig.client();
    client.send(start(Preset::Annotate)).unwrap();
    eventually("the recorder starts", || fakes.called("starting"));
    client.send(Command::Cancel).unwrap();
    wait_phase(&mut client, Phase::Idle);
    fakes.script().start_takes = Duration::ZERO;
    client.send(start(Preset::Annotate)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    assert!(!fakes.called("discard"), "the first one ended too early");
    eventually("the first one ends", || fakes.called("discard"));
    // The engine is done with that once it has done something else.
    client.send(Command::Draw { on: Some(true) }).unwrap();
    assert_eq!(service.handle().door.loaded_for(), Some(2));
}

#[test]
fn a_stroke_that_ends_after_the_pause_is_saved_too() {
    let fakes = Fakes::default();
    let (rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    let saved = || {
        let journal: serde_json::Value = serde_json::from_str(&rig.journal()).unwrap_or_default();
        journal["strokes"].as_array().map_or(0, Vec::len)
    };
    let draw = |count| {
        let script = fakes.script();
        let overlay = script.overlay_handle.as_ref().unwrap();
        overlay.strokes(vec![stroke(); count]);
    };
    client.send(Command::Pause).unwrap();
    wait_phase(&mut client, Phase::Paused);
    let a_checkpoint_later = || std::thread::sleep(REVIEW * 2);
    a_checkpoint_later();
    draw(2);
    eventually("the stroke is saved", || saved() == 2);

    rig.lock_journal(true);
    draw(3);
    a_checkpoint_later();
    assert_eq!(saved(), 2);
    rig.lock_journal(false);
    eventually("it is tried again", || saved() == 3);
}

#[test]
fn only_what_was_shown_is_cleared() {
    let fakes = Fakes::default();
    let (_rig, _service, mut client) = recording(Preset::Record, &fakes);
    assert!(!fakes.called("clear screen"), "nothing had been shown");
    client.send(STOP).unwrap();
    wait_phase(&mut client, Phase::Done);
    client.send(start(Preset::Record)).unwrap();
    wait_phase(&mut client, Phase::Recording);
    assert!(fakes.called("clear screen"));
}

/// Any order of requests from two threads, with parts that take their time,
/// from before the first picture on.
#[test]
fn everyone_agrees_on_when_a_recording_was_paused() {
    let mut compared = 0;
    // More of them to look for something rare.
    let seeds = std::env::var("CAPTURE_TEST_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(40_u64);
    for seed in 1..=seeds {
        let fakes = scripted(|script| {
            script.jitter = seed;
            script.start_takes = Duration::from_millis(seed % 4 * 3);
        });
        let rig = Rig::new();
        let service = rig.serve(&fakes);
        let mut client = rig.client();
        client.send(start(Preset::Annotate)).unwrap();
        let door = service.handle().door;
        std::thread::scope(|scope| {
            for thread in 0..2_u64 {
                let door = &door;
                scope.spawn(move || {
                    let mut state = (seed * 2 + thread).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                    let mut random = move |below: u64| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        state % below
                    };
                    let command = |command| door.command(None, command, Box::new(|_| {}));
                    for _ in 0..30 {
                        match random(40) {
                            0..=11 => command(Command::TogglePause),
                            12..=16 => command(Command::Pause),
                            17..=25 => command(Command::Resume),
                            26..=28 => door.locked(true),
                            29..=34 => door.locked(false),
                            35 => door.lock_requested(),
                            36..=38 => command(Command::Draw { on: None }),
                            _ if random(8) == 0 => command(STOP),
                            _ => {}
                        }
                        std::thread::sleep(Duration::from_micros(random(1500)));
                    }
                });
            }
        });
        let phase = || rig.client().state().unwrap().phase;
        eventually("it started", || phase() != Phase::Selecting);
        // A stop from above may still be on its way.
        eventually("the overlay is up or the recording over", || {
            fakes.called("show") || !matches!(phase(), Phase::Recording | Phase::Paused)
        });
        door.command(None, STOP, Box::new(|_| {}));
        eventually("it ended", || {
            let phase = rig.client().state().unwrap().phase;
            phase == Phase::Done || phase == Phase::Idle
        });

        let clocks = fakes.script().clocks.clone();
        // Without it the recording was over before the input was there.
        let Some(engine) = clocks.engine else {
            continue;
        };
        assert_eq!(
            clocks.recorder.as_ref(),
            Some(&engine),
            "seed {seed}: recorder"
        );
        if fakes.called("show") {
            assert_eq!(
                clocks.overlay.as_ref(),
                Some(&engine),
                "seed {seed}: overlay"
            );
            compared += 1;
        }
        for (from, until) in clocks.reads {
            let (first, last) = (engine.at_ns(from), engine.at_ns(until - 1));
            assert!(
                matches!((first, last), (Some(first), Some(last)) if last - first == until - 1 - from),
                "seed {seed}: input was read in a pause"
            );
        }
    }
    assert!(compared > 20, "the overlay was up in only {compared}");
}

#[test]
fn what_the_input_goes_without_by_the_stop_is_said_once() {
    let fakes = scripted(|script| {
        script.input_warnings = vec!["There is no mouse".into(), "Keys rest".into()];
    });
    let (_rig, _service, mut client) = recording(Preset::Annotate, &fakes);
    fakes.script().input_warnings = vec!["There is no mouse".into(), "A keyboard left".into()];
    client.send(STOP).unwrap();
    let result = wait_phase(&mut client, Phase::Done).result.unwrap();
    let warning = result.warning.unwrap();
    for once in ["There is no mouse", "Keys rest", "A keyboard left"] {
        assert_eq!(warning.matches(once).count(), 1, "{warning}");
    }
}
