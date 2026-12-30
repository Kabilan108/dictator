//! `dictator-capture serve`: the service with its overlay and picker.
//!
//! Rune needs the main thread. The overlay and the picker can be driven from
//! any other, so one bridge thread answers the service's requests and passes
//! on what the user does, and may block while the UI finishes a stroke.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use rune::{App, AppHandle, AppSpec, El, el};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::sync::{Notify, oneshot};

use super::overlay::{self, CaptureOverlay, KeyLabel, Output, Setup};
use super::picker::{self, Choice, Picker};
use crate::capture::input::{self, Desktop, DesktopWindow, Live, LiveFeed};
use crate::capture::model::{Rect, Stroke};
use crate::capture::parts::{Bundles, ScreenRecorder};
use crate::capture::protocol::{Command, Phase, State, TargetKind};
use crate::capture::recorder;
use crate::capture::service::client::Client;
use crate::capture::service::desktop::SessionDesktop;
use crate::capture::service::input::SessionInput;
use crate::capture::service::ports::{Parts, PickRequest, Picked};
use crate::capture::service::ui::{Reply, UiInbox, UiRequest, ui_channel};
use crate::capture::service::{Options, Service, ServiceHandle};

const APP_ID: &str = "org.dictator.Capture";

type PickReply = Reply<Result<Option<Picked>, String>>;

/// A pick the user has not finished.
struct Picking {
    id: u64,
    choice: oneshot::Receiver<Choice>,
    reply: PickReply,
    /// Every output's name and rectangle when the picker opened.
    outputs: Vec<(String, Rect)>,
}

/// Runs the capture service until it is told to stop.
pub fn serve(options: Options) -> Result<()> {
    // The graphics driver cannot be opened from two threads at once, and Rune
    // opens it on threads of its own.
    recorder::prepare();
    rune::set_app_id(APP_ID);
    let (port, inbox) = ui_channel();
    let mut app = App::new(spec()).windowless();
    let handle = app.handle();
    let (sender, outputs) = unbounded_channel();
    let overlay = overlay::install(&mut app, None, sender);
    let picker = Picker::install(&handle);

    let ui = Arc::new(port.clone());
    let parts = Parts {
        picker: ui.clone(),
        overlay: ui,
        recorder: Arc::new(ScreenRecorder),
        input: Arc::new(SessionInput),
        pipeline: Arc::new(Bundles::default()),
        desktop: Arc::new(SessionDesktop),
    };
    let socket = options.socket.clone();
    let service = Service::start(parts, options, move |ended| {
        if let Err(stuck) = ended {
            eprintln!("{stuck}");
            // The UI may be what hangs, so nothing is left to it. An
            // unsuccessful end makes systemd start the service again.
            // SAFETY: ends the process at once; nothing after it runs.
            unsafe { libc::_exit(1) }
        }
        port.quit();
    })?;
    service.stop_on_signals()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .context("failed to start the bridge to the overlay")?;
    let bridge = std::thread::Builder::new()
        .name("capture-ui".into())
        .spawn(move || {
            // The app must end even if the bridge does not end well, or the
            // service could never be restarted.
            let _quit = QuitOnDrop(handle);
            runtime.block_on(Bridge::new(inbox, overlay, picker, socket).run(outputs));
        })
        .context("failed to start the bridge to the overlay")?;

    let ended = service.run_beside(|| app.try_run().map_err(|error| anyhow!(error)));
    let bridged = bridge
        .join()
        .map_err(|_| anyhow!("the bridge to the overlay failed"));
    let ended = ended.and(bridged);
    if let Err(error) = &ended {
        eprintln!("{error:#}");
    }
    // Rune may still be building pipelines on its threads, and the graphics
    // driver crashes when its exit handlers run under them. Everything worth
    // keeping is on disk by now.
    // A failure makes systemd start the service again, which recovers what this
    // one could not finish.
    // SAFETY: ends the process at once; nothing after it runs.
    unsafe { libc::_exit(ended.is_err().into()) }
}

struct QuitOnDrop(AppHandle<()>);

impl Drop for QuitOnDrop {
    fn drop(&mut self) {
        self.0.quit();
    }
}

/// The app only carries the overlays; its own window never opens.
fn spec() -> AppSpec<()> {
    AppSpec {
        title: "Dictator Capture".into(),
        size: (1.0, 1.0),
        min_size: None,
        init: || (),
        view: |(), _| -> El { el() },
        scenes: &[],
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        setup: None,
        poll: None,
        on_key: None,
    }
}

/// One recording while the ink is up.
struct Shown {
    service: ServiceHandle,
    feed: LiveFeed,
    strokes: BTreeMap<u64, Stroke>,
}

struct Bridge {
    inbox: UiInbox,
    overlay: CaptureOverlay,
    picker: Picker,
    wake: Arc<Notify>,
    picking: Option<Picking>,
    shown: Option<Shown>,
    /// For the toolbar's buttons, from when the overlay opens until its card is
    /// gone.
    service: Option<ServiceHandle>,
    socket: PathBuf,
}

impl Bridge {
    fn new(inbox: UiInbox, overlay: CaptureOverlay, picker: Picker, socket: PathBuf) -> Self {
        let wake = Arc::new(Notify::new());
        inbox.set_waker(waker(&wake));
        Self {
            inbox,
            overlay,
            picker,
            wake,
            picking: None,
            shown: None,
            service: None,
            socket,
        }
    }

    /// Works until the service quits.
    async fn run(mut self, mut outputs: UnboundedReceiver<Output>) {
        let wake = Arc::clone(&self.wake);
        loop {
            // What the user did goes out before a request that ends the
            // recording is answered.
            while let Ok(output) = outputs.try_recv() {
                self.output(output);
            }
            self.pass_on_input();
            while let Some(request) = self.inbox.next() {
                if matches!(request, UiRequest::Quit) {
                    return;
                }
                self.request(request);
            }
            tokio::select! {
                () = wake.notified() => {}
                Some(output) = outputs.recv() => self.output(output),
                choice = chosen(&mut self.picking) => self.picked(choice),
            }
        }
    }

    fn request(&mut self, request: UiRequest) {
        match request {
            UiRequest::Pick { request, reply } => self.pick(&request, reply),
            UiRequest::StopPicking { id } => {
                // It may have been answered, and another one opened since.
                if self.picking.take_if(|picking| picking.id == id).is_some() {
                    self.picker.cancel();
                }
            }
            UiRequest::Show {
                setup,
                service,
                reply,
            } => {
                setup.feed.set_waker(waker(&self.wake));
                self.service = Some(service.clone());
                self.shown = Some(Shown {
                    service,
                    feed: setup.feed,
                    strokes: BTreeMap::new(),
                });
                self.overlay.show(
                    Setup {
                        target: setup.target,
                        output: setup.output,
                        clock: setup.clock,
                        keys: setup.keys,
                        can_draw: setup.can_draw,
                        drawing_keys: setup.drawing_keys,
                    },
                    move |opened| reply.send(opened),
                );
            }
            UiRequest::Clear { reply } => self.overlay.clear(move || reply.send(())),
            UiRequest::State(state) => {
                if ends_the_card(&state) {
                    self.service = None;
                }
                self.overlay.send(overlay::Input::State(state));
            }
            UiRequest::Draw(on) => self.overlay.send(overlay::Input::Draw(Some(on))),
            UiRequest::Pause { at_ns } => self.overlay.send(overlay::Input::Pause { at_ns }),
            UiRequest::Resume { at_ns } => self.overlay.send(overlay::Input::Resume { at_ns }),
            UiRequest::Finish { reply } => {
                self.shown = None;
                // Unanswered, the service falls back to the strokes it was
                // sent along the way.
                if let Some(strokes) = self.overlay.finish() {
                    reply.send(strokes);
                }
            }
            UiRequest::Quit => {}
        }
    }

    fn pick(&mut self, request: &PickRequest, mut reply: PickReply) {
        // Gone before the answer to this one can start a recording.
        if self.picking.take().is_some() {
            self.picker.cancel();
        }
        let desktop = match Desktop::read() {
            Ok(desktop) => desktop,
            Err(error) => {
                reply.send(Err(format!("niri could not be asked: {error}")));
                return;
            }
        };
        let offered = match on_offer(&desktop, request) {
            Ok(offered) => offered,
            Err(error) => {
                reply.send(Err(error));
                return;
            }
        };
        let outputs = offered
            .outputs
            .iter()
            .map(|output| (output.name.clone(), output.frame))
            .collect();
        let unstarted = reply.until_taken();
        self.picking = Some(Picking {
            id: request.id,
            choice: self.picker.pick(offered, unstarted),
            reply,
            outputs,
        });
    }

    fn picked(&mut self, choice: Option<Choice>) {
        let Some(picking) = self.picking.take() else {
            return;
        };
        picking.reply.send(answer(choice, &picking.outputs));
    }

    fn output(&mut self, output: Output) {
        if let Output::Command(command) = output {
            self.command(command);
            return;
        }
        let Some(shown) = &mut self.shown else {
            return;
        };
        match output {
            Output::Stroke { id, stroke } => {
                shown.strokes.insert(id, stroke);
                shown.report_strokes();
            }
            Output::Removed(ids) => {
                shown.strokes.retain(|id, _| !ids.contains(id));
                shown.report_strokes();
            }
            Output::Drawing { active, pen } => shown.service.set_drawing(active, pen),
            Output::PointerTaken(taken) => shown.service.set_pointer_taken(taken),
            Output::Command(_) => {}
        }
    }

    /// The toolbar also shows how a recording ended that never had an overlay,
    /// such as one that could not start. Nothing gave this a handle for such a
    /// one, so it asks the way every other client does.
    fn command(&self, command: Command) {
        if let Some(service) = &self.service {
            service.send(command);
            return;
        }
        let socket = self.socket.clone();
        let asking = std::thread::Builder::new().name("capture-command".into());
        let asked = asking.spawn(move || {
            let sent = Client::connect(&socket)
                .map_err(anyhow::Error::from)
                .and_then(|mut client| client.send(command));
            if let Err(error) = sent {
                tracing::warn!("a capture command was refused: {error:#}");
            }
        });
        if let Err(error) = asked {
            tracing::warn!("a capture command could not be sent: {error}");
        }
    }

    fn pass_on_input(&self) {
        let Some(shown) = &self.shown else {
            return;
        };
        for live in shown.feed.drain() {
            if let Some(input) = overlay_input(live) {
                self.overlay.send(input);
            }
        }
    }
}

impl Shown {
    fn report_strokes(&self) {
        self.service
            .strokes(self.strokes.values().cloned().collect());
    }
}

/// Whether the last recording has nothing on screen any more.
fn ends_the_card(state: &State) -> bool {
    matches!(state.phase, Phase::Idle | Phase::Selecting)
}

fn waker(wake: &Arc<Notify>) -> Arc<dyn Fn() + Send + Sync> {
    let wake = Arc::clone(wake);
    // One waiter; a wake with nobody waiting is kept for the next wait.
    Arc::new(move || wake.notify_one())
}

/// The picker's answer, or never when nothing is being picked.
async fn chosen(picking: &mut Option<Picking>) -> Option<Choice> {
    match picking {
        Some(picking) => (&mut picking.choice).await.ok(),
        None => std::future::pending().await,
    }
}

fn answer(choice: Option<Choice>, outputs: &[(String, Rect)]) -> Result<Option<Picked>, String> {
    let target = match choice {
        Some(Choice::Target(target)) => target,
        Some(Choice::Cancelled) => return Ok(None),
        Some(Choice::Failed(why)) => return Err(why),
        None => return Err("the picker went away".into()),
    };
    let output = outputs
        .iter()
        .find(|(name, _)| *name == target.output)
        .map(|&(_, frame)| frame)
        .ok_or_else(|| format!("the monitor {} is gone", target.output))?;
    Ok(Some(Picked { target, output }))
}

fn overlay_input(live: Live) -> Option<overlay::Input> {
    Some(match live {
        Live::Pointer(position) => overlay::Input::Pointer(position?.global),
        Live::Button {
            button,
            pressed,
            at,
        } => overlay::Input::Button {
            button,
            pressed,
            at: at.global,
        },
        Live::DrawKey { pressed, at_ns } => overlay::Input::DrawKey { pressed, at_ns },
        Live::DrawKeyCancelled { at_ns } => overlay::Input::DrawKeyCancelled { at_ns },
        Live::Keys(item) => overlay::Input::Key(KeyLabel {
            id: item.id,
            text: item.text,
            count: item.count,
        }),
    })
}

fn offered_output(output: &input::Output) -> picker::Output {
    picker::Output {
        name: output.name.clone(),
        frame: output.frame,
        scale: output.scale,
    }
}

fn offered_window(window: DesktopWindow) -> picker::Window {
    picker::Window {
        id: window.id,
        app: window.app,
        title: window.title,
        frame: Some(window.frame),
        floating: window.floating,
        focused: window.focused,
    }
}

/// What the picker lets the user choose from. A monitor is settled already, and
/// goes through the picker all the same: only it knows when an earlier one has
/// left the screen.
fn on_offer(desktop: &Desktop, request: &PickRequest) -> Result<picker::PickRequest, String> {
    let named = request.output.as_deref();
    let (outputs, windows) = if request.kind == TargetKind::Monitor {
        (vec![monitor(desktop, named)?], Vec::new())
    } else {
        (
            desktop.outputs().iter().map(offered_output).collect(),
            desktop.windows().into_iter().map(offered_window).collect(),
        )
    };
    let focused = || desktop.focused_output().map(|output| output.name.clone());
    Ok(picker::PickRequest {
        kind: request.kind,
        outputs,
        windows,
        focused_output: named.map(str::to_owned).or_else(focused),
    })
}

/// The named output, or the focused one.
fn monitor(desktop: &Desktop, name: Option<&str>) -> Result<picker::Output, String> {
    match name {
        Some(name) => desktop
            .output(name)
            .map(offered_output)
            .ok_or_else(|| format!("There is no monitor called {name}.")),
        None => desktop
            .focused_output()
            .map(offered_output)
            .ok_or_else(|| "No monitor is focused.".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::input::PointerPosition;
    use crate::capture::model::Target;

    #[test]
    fn a_pointer_that_left_says_nothing_to_the_overlay() {
        assert!(overlay_input(Live::Pointer(None)).is_none());
        let at = PointerPosition {
            at_ns: 1,
            global: (-20.0, 40.0),
            fraction: (0.5, 0.5),
        };
        assert!(matches!(
            overlay_input(Live::Pointer(Some(at))),
            Some(overlay::Input::Pointer((-20.0, 40.0)))
        ));
    }

    #[test]
    fn an_answer_carries_the_whole_monitor_the_choice_is_on() {
        let frame = |x| Rect {
            x,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let outputs = [
            ("DP-1".to_string(), frame(0.0)),
            ("DP-2".into(), frame(1920.0)),
        ];
        let on = |output: &str| {
            Some(Choice::Target(Target {
                output: output.into(),
                ..Target::default()
            }))
        };
        let picked = answer(on("DP-2"), &outputs).unwrap().unwrap();
        assert_eq!(picked.output, frame(1920.0));
        assert!(answer(on("DP-9"), &outputs).is_err());
        assert!(answer(None, &outputs).is_err());
        assert!(answer(Some(Choice::Cancelled), &outputs).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_wake_before_the_wait_is_not_lost() {
        let wake = Arc::new(Notify::new());
        waker(&wake)();
        tokio::time::timeout(std::time::Duration::from_secs(1), wake.notified())
            .await
            .unwrap();
    }
}
