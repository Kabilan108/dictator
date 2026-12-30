use std::os::unix::fs::PermissionsExt;

use clap::CommandFactory;

use super::super::fakes::{Act, Fakes};
use super::super::{Options, Service};
use super::*;
use crate::capture::config::Sources;
use crate::capture::protocol::{Action, CaptureResult};

fn parse(line: &str) -> Commands {
    Cli::parse_from(line.split_whitespace()).command
}

#[test]
fn the_command_line_is_consistent() {
    Cli::command().debug_assert();
}

#[test]
fn a_start_passes_on_only_what_was_said() {
    let request = |line: &str| match parse(line) {
        Commands::Start(start) => start.request(),
        _ => panic!("not a start"),
    };
    assert_eq!(request("dictator-capture start"), StartRequest::default());
    assert_eq!(
        request(
            "dictator-capture start --preset meeting --target monitor --output DP-1 \
             --title demo --no-microphone --desktop-audio --keys all"
        ),
        StartRequest {
            preset: Preset::Meeting,
            target: TargetKind::Monitor,
            output: Some("DP-1".into()),
            title: Some("demo".into()),
            microphone: Some(false),
            desktop_audio: Some(true),
            keys: Some(KeyDisplay::All),
        }
    );
    // The last word wins, so a binding can be overridden on the spot.
    let request = request("dictator-capture start --no-microphone --microphone");
    assert_eq!(request.microphone, Some(true));
}

#[test]
fn reading_captures_needs_no_service() {
    for line in [
        "dictator-capture list",
        "dictator-capture show",
        "dictator-capture inspect --marks --json",
        "dictator-capture zoom --at 3.5",
        "dictator-capture skill",
        "dictator-capture mcp",
    ] {
        let mut read = false;
        run(
            line.split_whitespace().map(OsString::from).collect(),
            || panic!("the service was started"),
            |_| {
                read = true;
                Ok(())
            },
        );
        assert!(read, "{line}");
    }
}

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = serde_json::json!({"capture": {"directory": dir.path().join("rec")}});
        std::fs::write(dir.path().join("config.json"), config.to_string()).unwrap();
        Self { dir }
    }

    fn serve(&self, fakes: &Fakes) -> Service {
        let options = Options {
            socket: self.dir.path().join("capture.sock"),
            sources: Sources {
                config: self.dir.path().join("config.json"),
                runtime: self.dir.path().join("runtime.json"),
            },
            journals: self.dir.path().join("journals"),
            guard: crate::capture::service::guard::Guard::Off,
            limits: Default::default(),
        };
        Service::start(fakes.parts(), options, |_| {}).unwrap()
    }

    /// `systemctl` stands in for systemd and notes how it was called.
    fn remote(&self, systemctl: &str) -> Remote {
        let program = self.dir.path().join("systemctl");
        let calls = self.dir.path().join("calls");
        let body = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n{systemctl}\n",
            calls.display()
        );
        std::fs::write(&program, body).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        Remote {
            socket: self.dir.path().join("capture.sock"),
            systemctl: program,
        }
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default()
    }
}

fn output(remote: &Remote, line: &str) -> Result<String> {
    let mut out = Vec::new();
    control(remote, parse(line), &mut out)?;
    Ok(String::from_utf8(out)?)
}

#[test]
fn start_says_how_to_start_a_service_that_is_not_installed() {
    let rig = Rig::new();
    let remote = rig.remote("exit 1");
    let error = output(&remote, "dictator-capture start").unwrap_err();
    assert!(
        error.to_string().contains("dictator-capture serve"),
        "{error}"
    );
    assert_eq!(rig.calls(), format!("--user cat {UNIT}\n"));

    let error = output(&remote, "dictator-capture stop").unwrap_err();
    assert_eq!(error.to_string(), NOT_RUNNING);
    assert_eq!(rig.calls().lines().count(), 1, "only a start starts it");
}

#[test]
fn start_starts_an_installed_service_and_waits_for_it() {
    let rig = Rig::new();
    let started = rig.dir.path().join("started");
    let remote = rig.remote(&format!(
        "[ \"$2\" = start ] && : > '{}'; exit 0",
        started.display()
    ));
    let fakes = Fakes::default();
    fakes.script().pick = Act::Hang;
    std::thread::scope(|scope| {
        let service = scope.spawn(|| {
            while !started.exists() {
                std::thread::sleep(Duration::from_millis(2));
            }
            rig.serve(&fakes)
        });
        output(&remote, "dictator-capture start").unwrap();
        let service = service.join().unwrap();
        let status = output(&remote, "dictator-capture status --json").unwrap();
        let state: Message = serde_json::from_str(&status).unwrap();
        assert!(matches!(state, Message::State(state) if state.phase == Phase::Selecting));
        let error = output(&remote, "dictator-capture start").unwrap_err();
        assert!(error.to_string().contains("already under way"));
        output(&remote, "dictator-capture cancel").unwrap();
        drop(service);
    });
    assert_eq!(
        rig.calls(),
        format!("--user cat {UNIT}\n--user start {UNIT}\n")
    );
}

#[test]
fn shown_keys_are_turned_on_off_and_over() {
    let rig = Rig::new();
    let remote = rig.remote("exit 1");
    let fakes = Fakes::default();
    fakes.script().readable.set(true);
    let _service = rig.serve(&fakes);
    output(&remote, "dictator-capture start --keys all").unwrap();
    let keys = |remote: &Remote| remote.connect().unwrap().state().unwrap();
    let deadline = Instant::now() + START_LIMIT;
    while !keys(&remote).actions.contains(&Action::ShowKeys) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    for (line, shown) in [
        ("show-keys", KeyDisplay::Off),
        ("show-keys", KeyDisplay::Shortcuts),
        ("show-keys off", KeyDisplay::Off),
        ("show-keys on", KeyDisplay::Shortcuts),
    ] {
        output(&remote, &format!("dictator-capture {line}")).unwrap();
        assert_eq!(keys(&remote).keys, shown, "{line}");
    }
}

#[test]
fn following_ends_with_the_service() {
    let rig = Rig::new();
    let remote = rig.remote("exit 1");
    let service = rig.serve(&Fakes::default());
    std::thread::scope(|scope| {
        let following = scope.spawn(|| {
            let mut out = Vec::new();
            let ended = status(&remote, false, true, &mut out);
            (ended, String::from_utf8(out).unwrap())
        });
        std::thread::sleep(Duration::from_millis(200));
        drop(service);
        let (ended, out) = following.join().unwrap();
        assert!(ended.unwrap_err().to_string().contains("has ended"));
        assert!(
            out.starts_with("{\"type\":\"state\",\"phase\":\"idle\""),
            "{out}"
        );
    });
}

#[test]
fn a_status_reads_as_a_short_summary() {
    let mut state = State::default();
    assert_eq!(describe(&state), "idle\n");
    state.last = Some(CaptureResult {
        recording: "/rec/demo.mp4".into(),
        ..CaptureResult::default()
    });
    assert_eq!(describe(&state), "idle\n  last recording: /rec/demo.mp4\n");
    state = State {
        phase: Phase::Done,
        title: "demo".into(),
        label: "DP-1 1280×720".into(),
        elapsed_ms: 65_000,
        result: Some(CaptureResult {
            recording: "/rec/demo.mp4".into(),
            warning: Some("There is no transcript".into()),
            ..CaptureResult::default()
        }),
        ..State::default()
    };
    assert_eq!(
        describe(&state),
        "done  demo  1:05\n  target: DP-1 1280×720\n  recording: /rec/demo.mp4\n  \
         warning: There is no transcript\n"
    );
}
