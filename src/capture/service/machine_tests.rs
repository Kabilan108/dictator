use Action::*;

use super::*;
use crate::capture::model::{Rect, Target, TargetMode};
use crate::capture::protocol::TargetKind;

const MS: u64 = 1_000_000;

fn at(ms: u64) -> Now {
    Now {
        monotonic_ns: ms * MS,
        local: DateTime::from_timestamp_millis(1_766_000_000_000 + ms as i64)
            .unwrap()
            .with_timezone(&Local),
    }
}

fn target() -> Picked {
    let frame = Rect {
        width: 1280.0,
        height: 720.0,
        ..Rect::default()
    };
    Picked {
        target: Target {
            mode: TargetMode::Region,
            output: "DP-1".into(),
            frame,
            scale: 1.0,
            ..Target::default()
        },
        output: frame,
    }
}

fn movie() -> Result<(Movie, PathBuf, u64), String> {
    let movie = Movie {
        duration_ms: 4000,
        narrated: true,
        unfinished: false,
        silent: false,
        warnings: Vec::new(),
    };
    Ok((movie, "/rec/demo.mp4".into(), 99))
}

fn bundle() -> Result<PipelineOutput, String> {
    Ok(PipelineOutput {
        bundle: "/captures/1.capture".into(),
        warnings: Vec::new(),
    })
}

fn machine() -> Machine {
    Machine::new(CaptureSettings {
        publish_command: vec!["publish".into()],
        meeting_command: vec!["meet".into()],
        ..CaptureSettings::default()
    })
}

fn start(preset: Preset) -> Command {
    Command::Start(StartRequest {
        preset,
        title: Some("demo".into()),
        ..StartRequest::default()
    })
}

const STOP: Command = Command::Stop { meeting: false };

fn selecting(preset: Preset) -> Machine {
    let mut machine = machine();
    machine.command(start(preset), at(0)).unwrap();
    machine
}

fn starting(preset: Preset) -> Machine {
    let mut machine = selecting(preset);
    machine.picked(1, Ok(Some(target())));
    machine
}

fn recording(preset: Preset) -> Machine {
    let mut machine = starting(preset);
    machine.started(1, Ok(1000 * MS));
    machine
}

fn readable(mut machine: Machine) -> Machine {
    machine.set_keys_readable(true);
    machine
}

fn paused(preset: Preset) -> Machine {
    let mut machine = recording(preset);
    machine.command(Command::Pause, at(3000)).unwrap();
    machine
}

fn stopping(preset: Preset) -> Machine {
    let mut machine = recording(preset);
    machine.command(STOP, at(5000)).unwrap();
    machine
}

fn analysing() -> Machine {
    let mut machine = stopping(Preset::Annotate);
    machine.stopped(1, movie());
    machine
}

fn done(preset: Preset) -> Machine {
    let mut machine = stopping(preset);
    machine.stopped(1, movie());
    match preset {
        Preset::Annotate => machine.analysed(1, bundle()),
        Preset::Record => Vec::new(),
        Preset::Meeting => machine.job_finished(1, Ok(JobOutput::default()), true),
    };
    machine
}

fn failed() -> Machine {
    let mut machine = starting(Preset::Record);
    machine.started(1, Err("no encoder".into()));
    machine
}

fn dismissed(preset: Preset) -> Machine {
    let mut machine = done(preset);
    machine.command(Command::Dismiss, at(8000)).unwrap();
    machine
}

fn publishing() -> Machine {
    let mut machine = done(Preset::Record);
    machine.command(Command::Publish, at(9000)).unwrap();
    machine
}

/// Every situation the service can be in, with what it must offer there.
fn situations() -> Vec<(&'static str, Machine, Phase, Vec<Action>)> {
    let finished = [
        Start, Dismiss, Rename, Publish, Meeting, Copy, Open, OpenFolder,
    ];
    let without = |left_out: &[Action]| -> Vec<Action> {
        finished
            .into_iter()
            .filter(|action| !left_out.contains(action))
            .collect()
    };
    let mut cancelled_stop = stopping(Preset::Annotate);
    cancelled_stop.command(Command::Cancel, at(5100)).unwrap();
    let mut cancelled_analysis = analysing();
    cancelled_analysis
        .command(Command::Cancel, at(5100))
        .unwrap();
    let mut meeting_job = stopping(Preset::Meeting);
    meeting_job.stopped(1, movie());
    let mut failed_job = publishing();
    failed_job.job_finished(1, Err("no network".into()), true);
    let hand_off = |failure: Failure| {
        let mut machine = stopping(Preset::Meeting);
        machine.stopped(1, movie());
        machine.job_finished(1, Err(failure), true);
        machine
    };
    let refused = hand_off("inbox is full".into());
    let cut_off = hand_off(Failure::uncertain("too slow".into()));
    let mut gone = done(Preset::Record);
    gone.check_movie(|_| false);
    let mut gone_with_bundle = done(Preset::Annotate);
    gone_with_bundle.check_movie(|_| false);
    let locked = |mut machine: Machine| {
        machine.set_locked(true, 4000 * MS);
        machine
    };
    let mut dismissed_without_movie = dismissed(Preset::Record);
    dismissed_without_movie.check_movie(|_| false);
    let mut selecting_again = dismissed(Preset::Record);
    selecting_again
        .command(start(Preset::Record), at(9000))
        .unwrap();
    let mut unpublishable = done(Preset::Record);
    unpublishable.configure(CaptureSettings::default());
    vec![
        ("idle", machine(), Phase::Idle, vec![Start]),
        (
            "selecting",
            selecting(Preset::Annotate),
            Phase::Selecting,
            vec![Cancel],
        ),
        (
            "starting",
            starting(Preset::Record),
            Phase::Selecting,
            vec![Cancel],
        ),
        (
            "recording",
            recording(Preset::Annotate),
            Phase::Recording,
            vec![Pause, Stop, Cancel, Draw],
        ),
        (
            "recording a movie",
            recording(Preset::Record),
            Phase::Recording,
            vec![Pause, Stop, Cancel, Draw],
        ),
        (
            "recording a meeting",
            recording(Preset::Meeting),
            Phase::Recording,
            vec![Pause, Stop, Cancel],
        ),
        (
            "recording with keys",
            readable(recording(Preset::Annotate)),
            Phase::Recording,
            vec![Pause, Stop, Cancel, Draw, ShowKeys],
        ),
        (
            "recording a meeting with keys",
            readable(recording(Preset::Meeting)),
            Phase::Recording,
            vec![Pause, Stop, Cancel],
        ),
        (
            "paused with keys",
            readable(paused(Preset::Record)),
            Phase::Paused,
            vec![Resume, Stop, Cancel, ShowKeys],
        ),
        (
            "stopping with keys",
            readable(stopping(Preset::Record)),
            Phase::Processing,
            vec![],
        ),
        (
            "paused",
            paused(Preset::Annotate),
            Phase::Paused,
            vec![Resume, Stop, Cancel],
        ),
        (
            "stopping",
            stopping(Preset::Annotate),
            Phase::Processing,
            vec![Cancel],
        ),
        (
            "stopping a movie",
            stopping(Preset::Record),
            Phase::Processing,
            vec![],
        ),
        (
            "stopping a meeting",
            stopping(Preset::Meeting),
            Phase::Processing,
            vec![],
        ),
        (
            "stopping, cancelled",
            cancelled_stop,
            Phase::Processing,
            vec![],
        ),
        ("analysing", analysing(), Phase::Processing, vec![Cancel]),
        (
            "analysing, cancelled",
            cancelled_analysis,
            Phase::Processing,
            vec![],
        ),
        (
            "done without sound",
            done(Preset::Record),
            Phase::Done,
            without(&[Meeting]),
        ),
        (
            "done with a bundle",
            done(Preset::Annotate),
            Phase::Done,
            without(&[]),
        ),
        (
            "handed off",
            done(Preset::Meeting),
            Phase::Done,
            without(&[Rename, Meeting]),
        ),
        (
            "handing off",
            meeting_job,
            Phase::Done,
            without(&[Rename, Publish, Meeting]),
        ),
        (
            "publishing",
            publishing(),
            Phase::Done,
            without(&[Rename, Publish, Meeting]),
        ),
        (
            "after a failed job",
            failed_job,
            Phase::Done,
            without(&[Meeting]),
        ),
        (
            "no publish command",
            unpublishable,
            Phase::Done,
            without(&[Publish, Meeting]),
        ),
        ("movie gone", gone, Phase::Done, vec![Start, Dismiss]),
        (
            "movie gone, text left",
            gone_with_bundle,
            Phase::Done,
            vec![Start, Dismiss, Copy],
        ),
        ("a refused hand-off", refused, Phase::Done, without(&[])),
        (
            "a hand-off cut off",
            cut_off,
            Phase::Done,
            without(&[Meeting]),
        ),
        ("failed", failed(), Phase::Error, vec![Start, Dismiss]),
        (
            "dismissed",
            dismissed(Preset::Annotate),
            Phase::Idle,
            vec![Start, Copy, Open, OpenFolder],
        ),
        (
            "dismissed, movie gone",
            dismissed_without_movie,
            Phase::Idle,
            vec![Start],
        ),
        (
            "selecting after a dismissal",
            selecting_again,
            Phase::Selecting,
            vec![Cancel],
        ),
        ("idle, locked", locked(machine()), Phase::Idle, vec![]),
        (
            "recording, locked",
            locked(recording(Preset::Annotate)),
            Phase::Paused,
            vec![Stop, Cancel],
        ),
        (
            "done, locked",
            locked(done(Preset::Annotate)),
            Phase::Done,
            without(&[Start]),
        ),
    ]
}

fn commands() -> Vec<(Command, Vec<Action>)> {
    vec![
        (start(Preset::Annotate), vec![Start]),
        (Command::Pause, vec![Pause]),
        (Command::Resume, vec![Resume]),
        (Command::TogglePause, vec![Pause, Resume]),
        (STOP, vec![Stop]),
        (Command::Stop { meeting: true }, vec![Stop]),
        (Command::Cancel, vec![Cancel]),
        (Command::Dismiss, vec![Dismiss]),
        (Command::Draw { on: None }, vec![Draw]),
        (Command::Draw { on: Some(true) }, vec![Draw]),
        (Command::Rename { title: "x".into() }, vec![Rename]),
        (
            Command::ShowKeys {
                keys: KeyDisplay::Off,
            },
            vec![ShowKeys],
        ),
        (
            Command::ShowKeys {
                keys: KeyDisplay::All,
            },
            vec![],
        ),
        (Command::Publish, vec![Publish]),
        (Command::Meeting, vec![Meeting]),
        (Command::Copy, vec![Copy]),
        (Command::Open, vec![Open]),
        (Command::OpenFolder, vec![OpenFolder]),
    ]
}

#[test]
fn every_situation_offers_exactly_what_it_accepts() {
    let count = situations().len();
    for index in 0..count {
        let (name, machine, phase, expected) = situations().swap_remove(index);
        assert_eq!(machine.phase(), phase, "{name}");
        assert_eq!(machine.actions(), expected, "{name}");
        for (command, any_of) in commands() {
            let (_, mut machine, ..) = situations().swap_remove(index);
            let before = machine.state(9_000 * MS);
            let result = machine.command(command.clone(), at(9000));
            let offered = any_of.iter().any(|action| expected.contains(action));
            assert_eq!(result.is_ok(), offered, "{name}: {command:?}: {result:?}");
            if let Err(refusal) = result {
                assert!(!refusal.is_empty());
                assert_eq!(machine.state(9_000 * MS), before, "{name}: {command:?}");
            }
        }
    }
}

/// Long random runs of commands and answers, stale ones included.
#[test]
fn no_order_of_events_makes_actions_lie() {
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    let mut seen = std::collections::HashSet::new();
    for _ in 0..300 {
        let mut machine = machine();
        let mut now = 0;
        for _ in 0..120 {
            now += random(700);
            let run = machine.run().saturating_sub(random(5) / 4);
            let ok = random(4) > 0;
            let fail = || Err("broken".to_string());
            machine.set_keys_readable(random(3) > 0);
            match random(12) {
                0..=4 => {
                    let mut commands = commands();
                    let index = random(commands.len() as u64) as usize;
                    let (command, any_of) = commands.swap_remove(index);
                    let offered = machine.actions();
                    let accepted = machine.command(command.clone(), at(now)).is_ok();
                    let expected = any_of.iter().any(|action| offered.contains(action));
                    assert_eq!(accepted, expected, "{command:?} with {offered:?}");
                }
                5 => drop(machine.picked(run, if ok { Ok(Some(target())) } else { Ok(None) })),
                6 => drop(machine.started(run, if ok { Ok(now * MS) } else { fail() })),
                7 => drop(machine.stopped(run, if ok { movie() } else { Err("broken".into()) })),
                8 => drop(machine.analysed(run, if ok { bundle() } else { Err("broken".into()) })),
                9 => {
                    let job = machine.last_job.saturating_sub(random(3) / 2);
                    let result = if ok {
                        Ok(JobOutput::default())
                    } else {
                        Err("broken".into())
                    };
                    drop(machine.job_finished(job, result, random(3) > 0));
                }
                10 if random(4) == 0 => drop(machine.died(run, "unplugged".into(), now * MS)),
                10 => drop(machine.set_locked(!ok, now * MS)),
                _ if random(3) == 0 => drop(machine.set_asleep(!ok, now * MS)),
                _ => machine.set_drawing(ok),
            }
            let state = machine.state(now * MS);
            seen.insert(format!("{:?}", state.phase));
            assert_eq!(state.actions, machine.actions());
            assert_eq!(state.result.is_some(), state.phase == Phase::Done);
            assert_eq!(state.error.is_some(), state.phase == Phase::Error);
            assert!(state.last.is_none() || state.phase == Phase::Idle);
            assert!(!machine.clock().is_some_and(CaptureClock::is_paused) || !state.drawing);
            assert_eq!(state.progress.is_some(), state.phase == Phase::Processing);
            assert!(!state.drawing || state.phase == Phase::Recording);
            assert!(!machine.away() || state.phase != Phase::Recording);
        }
    }
    assert_eq!(seen.len(), 7, "a phase was never reached: {seen:?}");
}

#[test]
fn a_start_fills_in_the_defaults_of_its_preset() {
    for (preset, microphone, desktop_audio, tracks, keys) in [
        (Preset::Annotate, true, false, 1, KeyDisplay::Shortcuts),
        (Preset::Record, false, false, 0, KeyDisplay::Shortcuts),
        (Preset::Meeting, true, true, 3, KeyDisplay::Off),
    ] {
        let state = recording(preset).state(2500 * MS);
        assert_eq!(
            (state.microphone, state.desktop_audio, state.keys),
            (microphone, desktop_audio, keys)
        );
        assert_eq!(recording(preset).info().tracks.len(), tracks);
        assert_eq!(state.label, "DP-1 1280×720");
        assert_eq!(state.output, "DP-1");
        assert_eq!(state.elapsed_ms, 1500);
    }
    let mut machine = machine();
    machine
        .command(
            Command::Start(StartRequest {
                microphone: Some(false),
                desktop_audio: Some(true),
                keys: Some(KeyDisplay::All),
                output: Some("HDMI-A-1".into()),
                ..StartRequest::default()
            }),
            at(0),
        )
        .unwrap();
    let state = machine.state(0);
    assert_eq!(
        (state.microphone, state.desktop_audio, state.keys),
        (false, true, KeyDisplay::All)
    );
    assert_eq!(state.output, "HDMI-A-1");
    assert_eq!(state.title, naming::default_title(at(0).local));
}

#[test]
fn a_stop_while_paused_counts_no_paused_time() {
    let mut machine = paused(Preset::Annotate);
    assert_eq!(machine.state(8000 * MS).elapsed_ms, 2000);
    let effects = machine.command(STOP, at(9000)).unwrap();
    let [
        Effect::Finish {
            after,
            at_ns,
            clock,
        },
    ] = &effects[..]
    else {
        panic!("{effects:?}");
    };
    assert_eq!((*after, *at_ns), (After::Bundle, 9000 * MS));
    assert_eq!(clock.elapsed_ms(20_000 * MS), 2000);
    let state = machine.state(20_000 * MS);
    assert_eq!((state.phase, state.elapsed_ms), (Phase::Processing, 2000));
}

#[test]
fn only_a_client_turns_the_pen_on_in_the_overlay() {
    let mut machine = recording(Preset::Annotate);
    let draw = |on| Command::Draw { on };
    assert_eq!(
        machine.command(draw(None), at(1500)).unwrap(),
        [Effect::Draw(true)]
    );
    assert!(machine.state(0).drawing);
    machine.set_drawing(false);
    assert!(!machine.state(0).drawing, "the overlay put it down");
    assert_eq!(
        machine.command(draw(None), at(1600)).unwrap(),
        [Effect::Draw(true)]
    );
    // Said again although it is known, in case the two just crossed.
    assert_eq!(
        machine.command(draw(Some(true)), at(1700)).unwrap(),
        [Effect::Draw(true)]
    );
}

#[test]
fn pausing_puts_the_pen_down() {
    let mut machine = recording(Preset::Annotate);
    machine.set_drawing(true);
    let effects = machine.command(Command::TogglePause, at(2000)).unwrap();
    assert_eq!(
        effects,
        [Effect::Pause { at_ns: 2000 * MS }, Effect::Draw(false)]
    );
    machine.set_drawing(true);
    assert!(!machine.state(0).drawing, "no drawing in a pause");
}

#[test]
fn a_cancel_while_selecting_ignores_the_late_answer() {
    let mut machine = selecting(Preset::Annotate);
    assert_eq!(
        machine.command(Command::Cancel, at(10)).unwrap(),
        [Effect::Interrupt]
    );
    assert_eq!(machine.picked(1, Ok(Some(target()))), []);
    assert_eq!(machine.phase(), Phase::Idle);

    machine.command(start(Preset::Record), at(20)).unwrap();
    assert_eq!(machine.picked(1, Ok(None)), []);
    assert_eq!(machine.phase(), Phase::Selecting, "an old answer ended it");
}

#[test]
fn a_cancel_while_recording_deletes_but_while_processing_keeps_the_movie() {
    let mut machine = recording(Preset::Annotate);
    assert_eq!(
        machine.command(Command::Cancel, at(2000)).unwrap(),
        [Effect::Discard]
    );
    assert_eq!(machine.state(0).title, "");

    let mut machine = stopping(Preset::Annotate);
    machine.command(Command::Cancel, at(5100)).unwrap();
    assert_eq!(machine.stopped(1, movie()), [Effect::Settle]);
    let result = machine.state(0).result.unwrap();
    assert_eq!(result.recording, PathBuf::from("/rec/demo.mp4"));
    assert!(result.warning.unwrap().contains("cancelled"));

    let mut machine = analysing();
    machine.command(Command::Cancel, at(5100)).unwrap();
    machine.analysed(1, Err("cancelled".into()));
    let result = machine.state(0).result.unwrap();
    assert_eq!((result.bundle, result.size_bytes), (None, 99));
    assert!(result.warning.unwrap().contains("cancelled"));
}

#[test]
fn a_recorder_that_dies_keeps_what_it_got() {
    let mut machine = recording(Preset::Annotate);
    let effects = machine.died(1, "The window was closed".into(), 5000 * MS);
    assert!(matches!(effects[..], [Effect::Finish { .. }]));
    assert_eq!(machine.stopped(1, movie()), [Effect::Analyse]);
    machine.analysed(1, bundle());
    let result = machine.state(0).result.unwrap();
    assert_eq!(
        result.warning.as_deref(),
        Some("The recording ended early: The window was closed")
    );
    assert!(result.bundle.is_some());

    let mut machine = recording(Preset::Record);
    machine.died(1, "The encoder failed".into(), 5000 * MS);
    machine.stopped(1, Err("No frames".into()));
    assert_eq!(
        machine.state(0).error.as_deref(),
        Some("The encoder failed. No frames")
    );
}

#[test]
fn a_failed_job_never_loses_the_recording() {
    let mut machine = stopping(Preset::Meeting);
    let effects = machine.stopped(1, movie());
    assert!(matches!(
        effects[..],
        [Effect::Job {
            id: 1,
            kind: JobKind::Meeting,
            ..
        }]
    ));
    machine.job_finished(1, Err("inbox is full".into()), true);
    let state = machine.state(0);
    let job = state.job.unwrap();
    assert_eq!(job.phase, JobPhase::Error);
    assert_eq!(job.error.as_deref(), Some("inbox is full"));
    assert_eq!(
        state.result.unwrap().recording,
        PathBuf::from("/rec/demo.mp4")
    );
    assert!(state.actions.contains(&Rename));
}

#[test]
fn a_meeting_stop_overrides_the_preset_and_skips_the_bundle() {
    let mut machine = recording(Preset::Annotate);
    machine
        .command(Command::Stop { meeting: true }, at(5000))
        .unwrap();
    assert!(matches!(
        machine.stopped(1, movie())[..],
        [Effect::Job {
            kind: JobKind::Meeting,
            ..
        }]
    ));
    let moved = JobOutput {
        output: Some("job-1".into()),
        recording: Some("/inbox/1.mp4".into()),
        url: None,
    };
    machine.job_finished(1, Ok(moved), true);
    let state = machine.state(0);
    assert_eq!(
        state.result.unwrap().recording,
        PathBuf::from("/inbox/1.mp4")
    );
    assert_eq!(state.job.unwrap().output.as_deref(), Some("job-1"));
}

#[test]
fn a_recording_without_sound_is_not_handed_over() {
    let mut machine = recording(Preset::Meeting);
    machine.command(STOP, at(5000)).unwrap();
    let silent = movie().map(|(movie, path, size)| {
        let movie = Movie {
            silent: true,
            ..movie
        };
        (movie, path, size)
    });
    assert_eq!(machine.stopped(1, silent), [Effect::Settle]);
    let state = machine.state(0);
    assert_eq!((state.phase, state.job), (Phase::Done, None));
    assert!(state.result.unwrap().warning.unwrap().contains(NO_SOUND));
    assert!(!state.actions.contains(&Action::Meeting));
    assert_eq!(
        machine.command(Command::Meeting, at(6000)).unwrap_err(),
        "The recording has no sound"
    );
}

#[test]
fn the_toolbars_discard_and_skip_do_only_what_they_said() {
    let mut machine = recording(Preset::Annotate);
    assert!(machine.command(Command::SkipBundle, at(4000)).is_err());
    assert_eq!(machine.phase(), Phase::Recording);
    machine.command(STOP, at(5000)).unwrap();
    assert!(machine.command(Command::Discard, at(5100)).is_err());
    let state = machine.state(0);
    assert_eq!(state.phase, Phase::Processing);
    assert!(
        state.actions.contains(&Action::Cancel),
        "nothing was given up"
    );
    let effects = machine.command(Command::SkipBundle, at(5200)).unwrap();
    assert_eq!(effects, [Effect::SkipBundle]);

    let mut machine = recording(Preset::Annotate);
    let effects = machine.command(Command::Discard, at(5000)).unwrap();
    assert_eq!(effects, [Effect::Discard]);
}

#[test]
fn a_card_whose_time_is_up_leaves_an_open_job_alone() {
    let mut machine = publishing();
    assert!(machine.command(Command::Expire, at(9100)).is_err());
    machine.job_finished(1, Err("no network".to_string().into()), true);
    assert!(machine.command(Command::Expire, at(9200)).is_err());
    assert_eq!(
        machine.phase(),
        Phase::Done,
        "its failure is still to be seen"
    );

    let mut machine = publishing();
    machine.job_finished(1, Ok(JobOutput::default()), true);
    machine.command(Command::Expire, at(9100)).unwrap();
    assert_eq!(machine.phase(), Phase::Idle);
    // Whoever closes the card means it.
    let mut machine = publishing();
    machine.command(Command::Dismiss, at(9100)).unwrap();
    assert_eq!(machine.phase(), Phase::Idle);
    let mut machine = failed();
    machine.command(Command::Expire, at(9100)).unwrap();
    assert_eq!(machine.phase(), Phase::Idle);
}

#[test]
fn a_published_link_is_copied_even_after_a_dismissal() {
    let link = || JobOutput {
        output: Some("https://x.test/1".into()),
        url: Some("https://x.test/1".into()),
        recording: None,
    };
    let copy = |of| {
        [Effect::Copy {
            what: Copied::Link("https://x.test/1".into()),
            of,
        }]
    };
    let mut machine = done(Preset::Record);
    machine.command(Command::Publish, at(9000)).unwrap();
    assert_eq!(machine.job_finished(1, Ok(link()), true), copy(1));
    machine.copied(1, Ok(()));
    let result = machine.state(0).result.unwrap();
    assert!(result.copied && result.url.is_some());
    assert_eq!(machine.command(Command::Copy, at(9000)).unwrap(), copy(1));

    let mut machine = done(Preset::Record);
    machine.command(Command::Publish, at(9000)).unwrap();
    machine.command(Command::Dismiss, at(9100)).unwrap();
    assert_eq!(machine.job_finished(1, Ok(link()), true), copy(1));
    assert_eq!(machine.phase(), Phase::Idle);
    assert!(!machine.is_on_show(1));
    // The answer finds it while the next recording is on its way too.
    machine.command(start(Preset::Record), at(9200)).unwrap();
    machine.copied(1, Ok(()));
    machine.command(Command::Cancel, at(9300)).unwrap();
    let last = machine.state(0).last.unwrap();
    assert!(last.copied && last.url.is_some());

    // One that another recording has replaced is copied for nobody.
    let mut machine = done(Preset::Record);
    machine.command(Command::Publish, at(9000)).unwrap();
    machine.command(start(Preset::Record), at(9100)).unwrap();
    machine.picked(2, Ok(Some(target())));
    machine.started(2, Ok(9200 * MS));
    machine.command(STOP, at(9500)).unwrap();
    machine.stopped(2, movie());
    assert_eq!(machine.job_finished(1, Ok(link()), true), copy(0));
    machine.copied(0, Ok(()));
    assert!(!machine.state(0).result.unwrap().copied);
}

#[test]
fn copying_prefers_the_link_then_the_bundle_then_the_movie() {
    let copied = |mut machine: Machine| match &machine.command(Command::Copy, at(0)).unwrap()[..] {
        [Effect::Copy { what, .. }] => what.clone(),
        other => panic!("{other:?}"),
    };
    let movie = Copied::Movie("/rec/demo.mp4".into());
    assert_eq!(copied(done(Preset::Record)), movie);
    let bundle = Copied::Bundle("/captures/1.capture".into());
    assert_eq!(copied(done(Preset::Annotate)), bundle);

    let mut machine = done(Preset::Annotate);
    machine.copied(1, Err("no display".into()));
    let result = machine.state(0).result.unwrap();
    assert!(!result.copied && result.warning.unwrap().contains("no display"));
    machine.copied(1, Ok(()));
    let result = machine.state(0).result.unwrap();
    assert_eq!((result.copied, result.warning), (true, None));
}

#[test]
fn a_recovered_recording_shows_only_when_nothing_else_does() {
    let recovered = |meeting| Recovered {
        info: Info {
            title: "old".into(),
            ..Info::default()
        },
        result: CaptureResult {
            recording: "/rec/old.mp4".into(),
            warning: Some("Recovered".into()),
            ..CaptureResult::default()
        },
        meeting,
        maybe_handed_off: false,
    };
    let mut machine = machine();
    assert_eq!(machine.recovered(recovered(false)), []);
    let state = machine.state(0);
    assert_eq!((state.phase, &*state.title), (Phase::Done, "old"));
    assert_eq!(state.result.unwrap().warning.as_deref(), Some("Recovered"));

    let mut busy = recording(Preset::Record);
    assert_eq!(busy.recovered(recovered(false)), []);
    assert!(matches!(
        &busy.recovered(recovered(true))[..],
        [Effect::Job { kind: JobKind::Meeting, context, .. }] if context.title == "old"
    ));
    assert_eq!(busy.phase(), Phase::Recording);
}

#[test]
fn the_last_recording_stays_at_hand_until_another_is_finished() {
    let mut machine = done(Preset::Annotate);
    machine.copied(1, Ok(()));
    let result = machine.state(0).result;
    machine.command(Command::Dismiss, at(8000)).unwrap();
    let state = machine.state(0);
    assert_eq!((state.result, &state.last), (None, &result));
    assert_eq!((&*state.title, state.job), ("", None));

    // One that was given up on leaves nothing to put in its place.
    let run = |machine: &mut Machine| {
        machine.command(start(Preset::Record), at(9000)).unwrap();
        assert_eq!(machine.state(0).last, None);
        let run = machine.run();
        machine.picked(run, Ok(Some(target())));
        machine.started(run, Ok(9100 * MS));
        run
    };
    run(&mut machine);
    machine.command(Command::Cancel, at(9500)).unwrap();
    assert_eq!(machine.state(0).last, result);

    let next = run(&mut machine);
    machine.command(STOP, at(9500)).unwrap();
    machine.stopped(next, movie());
    machine.command(Command::Dismiss, at(9600)).unwrap();
    let last = machine.state(0).last.unwrap();
    assert_eq!((last.bundle, last.copied), (None, false));

    // Starting puts a recording out of sight as a dismissal does.
    let mut machine = done(Preset::Record);
    let result = machine.state(0).result;
    machine.command(start(Preset::Record), at(9000)).unwrap();
    machine.command(Command::Cancel, at(9001)).unwrap();
    assert_eq!(machine.state(0).last, result);
}

#[test]
fn copying_and_opening_the_last_recording_say_what_became_of_it() {
    let mut machine = dismissed(Preset::Annotate);
    let effects = machine.command(Command::Copy, at(9000)).unwrap();
    assert!(matches!(
        &effects[..],
        [Effect::Copy {
            what: Copied::Bundle(_),
            of: 1
        }]
    ));
    machine.copied(1, Err("no display".into()));
    let last = machine.state(0).last.unwrap();
    assert!(!last.copied && last.warning.unwrap().contains("no display"));
    machine.copied(1, Ok(()));
    let last = machine.state(0).last.unwrap();
    assert_eq!((last.copied, last.warning), (true, None));

    // Its hand-off was still under way, and moved the movie.
    let mut machine = stopping(Preset::Meeting);
    machine.stopped(1, movie());
    machine.command(Command::Dismiss, at(8000)).unwrap();
    let moved = JobOutput {
        recording: Some("/inbox/demo.mp4".into()),
        ..JobOutput::default()
    };
    machine.job_finished(1, Ok(moved), true);
    assert_eq!(
        machine.command(Command::Open, at(9000)).unwrap(),
        [Effect::Open("/inbox/demo.mp4".into())]
    );
    assert_eq!(
        machine.command(Command::OpenFolder, at(9000)).unwrap(),
        [Effect::Open("/inbox".into())]
    );
}

#[test]
fn only_a_meeting_keeps_the_bottom_of_the_screen_free() {
    for preset in [Preset::Annotate, Preset::Record] {
        for (machine, expected) in [
            (machine(), false),
            (selecting(preset), false),
            (starting(preset), false),
            (recording(preset), true),
            (paused(preset), true),
            (stopping(preset), true),
            (done(preset), true),
            (dismissed(preset), false),
        ] {
            assert_eq!(machine.state(0).toolbar, expected, "{preset:?} {machine:?}");
        }
    }
    assert!(analysing().state(0).toolbar);

    for machine in [
        selecting(Preset::Meeting),
        recording(Preset::Meeting),
        paused(Preset::Meeting),
        stopping(Preset::Meeting),
        done(Preset::Meeting),
    ] {
        assert!(!machine.state(0).toolbar, "{machine:?}");
    }
}

#[test]
fn a_meeting_shows_what_went_wrong() {
    let mut failed = stopping(Preset::Meeting);
    failed.stopped(1, Err("the disk is full".into()));
    assert_eq!(failed.phase(), Phase::Error);
    assert!(failed.state(0).toolbar);

    let mut machine = stopping(Preset::Meeting);
    machine.stopped(1, movie());
    assert!(!machine.state(0).toolbar, "it is being handed over");
    machine.job_finished(1, Err("inbox is full".into()), true);
    assert!(machine.state(0).toolbar);
    machine.command(Command::Meeting, at(9000)).unwrap();
    machine.job_finished(2, Ok(JobOutput::default()), true);
    assert!(!machine.state(0).toolbar, "the second try worked");

    let mut machine = recording(Preset::Meeting);
    machine.warn("The microphone went away".into());
    machine.command(STOP, at(5000)).unwrap();
    machine.stopped(1, movie());
    assert!(machine.state(0).toolbar);
    machine.command(Command::Dismiss, at(9000)).unwrap();
    assert!(!machine.state(0).toolbar);
}

#[test]
fn shown_keys_change_for_this_recording_only() {
    let show = |keys| Command::ShowKeys { keys };
    let mut machine = readable(recording(Preset::Annotate));
    assert_eq!(machine.state(0).keys, KeyDisplay::Shortcuts);
    let off = machine.command(show(KeyDisplay::Off), at(2000)).unwrap();
    let (keys, at_ns) = (KeyDisplay::Off, 2000 * MS);
    assert_eq!(off, [Effect::ShowKeys { keys, at_ns }]);
    assert_eq!(machine.state(0).keys, KeyDisplay::Shortcuts, "not yet");
    machine.keys_shown(keys);
    assert_eq!(machine.state(0).keys, KeyDisplay::Off);
    let again = machine.command(show(KeyDisplay::Off), at(2001)).unwrap();
    assert_eq!(again, []);
    let refusal = machine.command(show(KeyDisplay::All), at(2002));
    assert!(refusal.unwrap_err().contains("when a recording starts"));
    assert_eq!(machine.state(0).keys, KeyDisplay::Off);
    assert_eq!(machine.state(0).defaults.keys, KeyDisplay::Shortcuts);

    machine.command(Command::Cancel, at(3000)).unwrap();
    machine.command(start(Preset::Annotate), at(4000)).unwrap();
    assert_eq!(machine.state(0).keys, KeyDisplay::Shortcuts);
}

#[test]
fn a_target_kind_reaches_the_picker() {
    let mut machine = machine();
    let request = StartRequest {
        target: TargetKind::Window,
        output: Some("DP-2".into()),
        ..StartRequest::default()
    };
    assert_eq!(
        machine.command(Command::Start(request), at(0)).unwrap(),
        [Effect::Pick(PickRequest {
            id: 1,
            kind: TargetKind::Window,
            output: Some("DP-2".into())
        })]
    );
}

#[test]
fn every_state_says_what_a_bare_start_would_use() {
    let settings = CaptureSettings {
        keys: KeyDisplay::Off,
        ..CaptureSettings::default()
    };
    for (name, mut machine, ..) in situations() {
        machine.configure(settings.clone());
        let defaults = machine.state(0).defaults;
        assert_eq!(defaults.keys, KeyDisplay::Off, "{name}");
        let audio = |audio: AudioDefaults| (audio.microphone, audio.desktop_audio);
        assert_eq!(audio(defaults.annotate), (true, false), "{name}");
        assert_eq!(audio(defaults.record), (false, false), "{name}");
        assert_eq!(audio(defaults.meeting), (true, true), "{name}");
    }
}

#[test]
fn a_lock_before_the_first_frame_starts_the_recording_paused() {
    for unlocked_again in [false, true] {
        let mut machine = starting(Preset::Annotate);
        assert_eq!(machine.set_locked(true, 500 * MS), []);
        if unlocked_again {
            machine.set_locked(false, 600 * MS);
        }
        let start_ns = 1000 * MS;
        assert_eq!(
            machine.started(1, Ok(start_ns)),
            [
                Effect::Pause { at_ns: start_ns },
                Effect::ShowRecording { start_ns }
            ]
        );
        let state = machine.state(9000 * MS);
        assert_eq!((state.phase, state.elapsed_ms), (Phase::Paused, 0));
        assert_eq!(state.actions.contains(&Resume), unlocked_again);
    }

    // It says nothing about the recording after that.
    let mut machine = starting(Preset::Record);
    machine.hold(500 * MS);
    machine.command(Command::Cancel, at(600)).unwrap();
    machine.command(start(Preset::Record), at(700)).unwrap();
    machine.picked(2, Ok(Some(target())));
    machine.started(2, Ok(1000 * MS));
    assert_eq!(machine.phase(), Phase::Recording);
}

#[test]
fn a_hand_off_can_be_repeated_until_it_succeeds() {
    let mut machine = done(Preset::Annotate);
    for (job, result) in [
        (1, Err("inbox is full".into())),
        (2, Ok(JobOutput::default())),
    ] {
        let effects = machine.command(Command::Meeting, at(9000)).unwrap();
        assert!(matches!(
            &effects[..],
            [Effect::Job { id, kind: JobKind::Meeting, context, .. }]
                if *id == job && context.bundle.is_some()
        ));
        assert!(!machine.actions().contains(&Meeting), "one at a time");
        machine.job_finished(job, result, true);
    }
    assert!(!machine.actions().contains(&Meeting));
}

#[test]
fn an_unknown_hand_off_stays_unknown_after_other_jobs() {
    let mut machine = done(Preset::Annotate);
    machine.command(Command::Meeting, at(9000)).unwrap();
    machine.job_finished(1, Err(Failure::uncertain("It was killed".into())), true);
    let error = machine.state(0).job.unwrap().error.unwrap();
    assert_eq!(
        error,
        "It was killed. It may have taken the recording already"
    );

    machine.command(Command::Publish, at(9100)).unwrap();
    machine.job_finished(2, Ok(JobOutput::default()), true);
    assert!(!machine.actions().contains(&Meeting));
    let refusal = machine.command(Command::Meeting, at(9200)).unwrap_err();
    assert!(refusal.contains("may already"), "{refusal}");

    // It says nothing about the next recording.
    machine.command(start(Preset::Annotate), at(9300)).unwrap();
    machine.picked(2, Ok(Some(target())));
    machine.started(2, Ok(9400 * MS));
    machine.command(STOP, at(9900)).unwrap();
    machine.stopped(2, movie());
    machine.analysed(2, bundle());
    assert!(machine.actions().contains(&Meeting));
}
