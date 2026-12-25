//! Chooses the region, window or monitor to record.
//!
//! A layer surface on every output dims it, and one shared
//! [`state::Session`] decides what the pointer and the keys do. The choice is
//! sent only after every surface is gone from the compositor, because
//! recording starts on it at once.
//!
//! [`Picker::install`] adds the picker to a running Rune app; [`Picker::pick`]
//! opens it.

pub mod demo;
mod geometry;
mod state;
mod view;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rune::{
    AppHandle, Availability, Cursor, Cx, DisplayTarget, El, KeyEvent, KeyPolicy, OverlayHandle,
    OverlayInput, OverlayOptions, OverlayPlacement, OverlaySpec, Phase, el,
};
use tokio::sync::oneshot;

use super::super::controls::Paint;
use crate::capture::model::{Rect, Target, TargetMode};
use crate::capture::protocol::TargetKind;
use geometry::Grab;
use state::{Key, Pointer, Session};

/// The layer-shell namespace, for compositor rules.
const NAMESPACE: &str = "dictator-picker";
const HOST: &str = "dictator-picker-host";

/// An output that can be recorded.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// The connector name, such as `DP-1`.
    pub name: String,
    /// In niri's global logical coordinates.
    pub frame: Rect,
    pub scale: f64,
}

/// A window on a visible workspace.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub id: u64,
    pub app: String,
    pub title: String,
    /// In niri's global logical coordinates; `None` when niri does not
    /// report it.
    pub frame: Option<Rect>,
    pub floating: bool,
    pub focused: bool,
}

impl Window {
    fn name(&self) -> &str {
        match (self.app.as_str(), self.title.as_str()) {
            ("", "") => "the focused window",
            ("", title) => title,
            (app, _) => app,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PickRequest {
    pub kind: TargetKind,
    pub outputs: Vec<Output>,
    /// Where windows overlap, floating ones are taken to be in front, then
    /// the focused one, then the earlier one.
    pub windows: Vec<Window>,
    /// Where Ctrl+A and Enter apply until the pointer moves.
    pub focused_output: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Choice {
    Target(Target),
    Cancelled,
    /// The picker could not be shown.
    Failed(String),
}

/// Opens the picker from any thread.
#[derive(Clone)]
pub struct Picker {
    host: OverlayHandle<Host>,
}

impl Picker {
    /// Adds the picker to `app`, before it runs or while it does.
    pub fn install<S: 'static>(app: &AppHandle<S>) -> Self {
        let app = app.clone();
        let host = app.clone().overlay(move || {
            let make: MakeSurface =
                Box::new(move || app.overlay(|| (surface(), Surface::default())));
            let host = Host {
                make,
                surfaces: HashMap::new(),
                live: None,
            };
            // Never shown. It is where picks are started, and its display
            // hook is what keeps `rune::displays` current.
            let spec = OverlaySpec::new(HOST, (1.0, 1.0), |_: &Host, _| el())
                .on_displays(|host: &mut Host, _, _, _| host.displays_changed());
            (spec, host)
        });
        host.update_if(|host, _| {
            host.warm();
            false
        });
        Self { host }
    }

    /// Opens the picker and sends one [`Choice`] once it is off the screen.
    /// An open picker is cancelled first. With one output, choosing a monitor
    /// needs no picker and answers at once.
    pub fn pick(&self, request: PickRequest) -> oneshot::Receiver<Choice> {
        let (reply, choice) = oneshot::channel();
        self.host.update_if(move |host, _| {
            host.open(request, reply);
            false
        });
        choice
    }

    /// Closes an open picker as Escape would.
    pub fn cancel(&self) {
        self.host.update_if(|host, _| {
            if let Some(live) = &host.live {
                live.finish(Choice::Cancelled);
            }
            false
        });
    }
}

type MakeSurface = Box<dyn Fn() -> OverlayHandle<Surface> + Send>;

struct Host {
    make: MakeSurface,
    /// By output name. Kept between picks, so that opening does not build
    /// a renderer.
    surfaces: HashMap<String, OverlayHandle<Surface>>,
    /// The latest pick, which may be over.
    live: Option<Arc<Live>>,
}

impl Host {
    fn warm(&mut self) {
        for name in rune::displays().into_iter().filter_map(|d| d.name) {
            self.surface(&name);
        }
    }

    fn surface(&mut self, name: &str) -> OverlayHandle<Surface> {
        self.surfaces
            .entry(name.to_owned())
            .or_insert_with(|| (self.make)())
            .clone()
    }

    fn displays_changed(&mut self) {
        if let Some(live) = &self.live {
            // The rectangles it was given no longer describe the desktop.
            live.finish(Choice::Cancelled);
        }
        let connected: Vec<String> = rune::displays()
            .into_iter()
            .filter_map(|d| d.name)
            .collect();
        self.surfaces.retain(|name, surface| {
            let keep = connected.contains(name);
            if !keep {
                surface.close();
            }
            keep
        });
        self.warm();
    }

    fn open(&mut self, request: PickRequest, reply: oneshot::Sender<Choice>) {
        if let Some(live) = self.live.take() {
            live.supersede();
        }
        if request.kind == TargetKind::Monitor
            && let [only] = request.outputs.as_slice()
        {
            let _ = reply.send(Choice::Target(whole(only)));
            return;
        }
        let displays = rune::displays();
        let mut outputs = Vec::new();
        let mut surfaces = Vec::new();
        for output in request.outputs {
            let Some((id, size)) = displays
                .iter()
                .find(|display| display.name.as_deref() == Some(&output.name))
                .and_then(|display| Some((display.id.clone()?, display.size)))
            else {
                continue;
            };
            let surface = self.surface(&output.name);
            surface.set_display(DisplayTarget::Id(id));
            surfaces.push(surface);
            outputs.push((output, Some(size)));
        }
        if surfaces.is_empty() {
            let _ = reply.send(Choice::Failed("no output to choose from".into()));
            return;
        }
        let live = Arc::new(Live {
            session: Mutex::new(Session::new(
                request.kind,
                outputs,
                request.windows,
                request.focused_output.as_deref(),
            )),
            ending: Mutex::new(Ending {
                reply: Some(reply),
                choice: None,
                on_screen: surfaces.len(),
            }),
            surfaces,
        });
        for (screen, surface) in live.surfaces.iter().enumerate() {
            let pane = Pane {
                live: live.clone(),
                screen,
            };
            surface.update(move |surface, _| surface.pane = Some(pane));
            surface.show();
            // On every output: niri gives the keys only to a surface on the
            // output it has active.
            surface.request_keys();
        }
        self.live = Some(live);
    }
}

/// The choice of a whole output, made without showing anything.
fn whole(output: &Output) -> Target {
    Target {
        mode: TargetMode::Display,
        output: output.name.clone(),
        frame: output.frame,
        scale: output.scale,
        ..Target::default()
    }
}

/// One open picker, shared by its surfaces.
struct Live {
    session: Mutex<Session>,
    surfaces: Vec<OverlayHandle<Surface>>,
    ending: Mutex<Ending>,
}

struct Ending {
    reply: Option<oneshot::Sender<Choice>>,
    /// Set once: what to send when nothing is on screen.
    choice: Option<Choice>,
    on_screen: usize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Live {
    fn finish(self: &Arc<Self>, choice: Choice) {
        {
            let mut ending = lock(&self.ending);
            if ending.choice.is_some() {
                return;
            }
            ending.choice = Some(choice);
        }
        for surface in &self.surfaces {
            let gone = Gone(self.clone());
            surface.hide();
            surface.after_hidden(move |surface, _| {
                surface.leave(&gone.0);
                drop(gone);
            });
        }
    }

    /// Ends this pick for a newer one, which may use the same surfaces.
    fn supersede(&self) {
        let reply = {
            let mut ending = lock(&self.ending);
            ending.choice.get_or_insert(Choice::Cancelled);
            ending.reply.take()
        };
        for surface in &self.surfaces {
            surface.hide();
        }
        if let Some(reply) = reply {
            let _ = reply.send(Choice::Cancelled);
        }
    }

    fn one_gone(&self) {
        let mut ending = lock(&self.ending);
        ending.on_screen = ending.on_screen.saturating_sub(1);
        if ending.on_screen == 0
            && let (Some(reply), Some(choice)) = (ending.reply.take(), ending.choice.clone())
        {
            let _ = reply.send(choice);
        }
    }
}

/// Counts one surface off the screen when dropped. Rune drops a hide's
/// callback unrun when the surface or the connection is lost, and the caller
/// must hear back then too.
struct Gone(Arc<Live>);

impl Drop for Gone {
    fn drop(&mut self) {
        self.0.one_gone();
    }
}

/// One output's part in an open picker.
#[derive(Clone)]
struct Pane {
    live: Arc<Live>,
    screen: usize,
}

#[derive(Default)]
struct Surface {
    pane: Option<Pane>,
}

impl Surface {
    /// Forgets `live`, unless a newer pick has this surface by now.
    fn leave(&mut self, live: &Arc<Live>) {
        self.pane.take_if(|pane| Arc::ptr_eq(&pane.live, live));
    }

    fn act(&mut self, step: impl FnOnce(&mut Session, usize) -> Option<Choice>) {
        let Some(Pane { live, screen }) = self.pane.clone() else {
            return;
        };
        let (choice, stale) = {
            let mut session = lock(&live.session);
            let before = session.scenes();
            let choice = step(&mut session, screen);
            let after = session.scenes();
            let stale: Vec<usize> = (0..after.len())
                .filter(|&other| other != screen && before[other] != after[other])
                .collect();
            (choice, stale)
        };
        if let Some(choice) = choice {
            live.finish(choice);
            return;
        }
        for other in stale {
            live.surfaces[other].update(|_, _| {});
        }
    }
}

fn surface() -> OverlaySpec<Surface> {
    // The compositor sizes a full-screen surface; this is only a first guess.
    OverlaySpec::new(NAMESPACE, (1280.0, 720.0), view)
        .options(OverlayOptions {
            placement: Some(OverlayPlacement::FullScreen),
            keys: KeyPolicy::Exclusive,
            input: OverlayInput::All,
            prewarm: true,
            ..OverlayOptions::default()
        })
        .on_key(|surface: &mut Surface, event, _| {
            let Some(key) = key(event) else {
                return false;
            };
            surface.act(|session, _| session.key(key));
            true
        })
        .on_availability(|surface: &mut Surface, availability, _| {
            if availability != Availability::Unavailable {
                return;
            }
            if let Some(Pane { live, screen }) = &surface.pane {
                let why = live.surfaces[*screen]
                    .failure()
                    .unwrap_or_else(|| "the compositor closed it".into());
                live.finish(Choice::Failed(format!("could not show the picker: {why}")));
            }
        })
}

fn key(event: &KeyEvent) -> Option<Key> {
    use rune::Key as K;
    let arrow = |x, y| Key::Arrow {
        by: [x, y],
        resize: event.mods.shift,
        leap: event.mods.ctrl,
    };
    Some(match &event.key {
        K::Escape => Key::Cancel,
        K::Enter => Key::Confirm,
        K::Text(typed) if typed == " " => Key::FocusedWindow,
        K::Left => arrow(-1, 0),
        K::Right => arrow(1, 0),
        K::Up => arrow(0, -1),
        K::Down => arrow(0, 1),
        _ if event.is_command('a') => Key::WholeOutput,
        _ => return None,
    })
}

fn cursor(pointer: Pointer) -> Cursor {
    match pointer {
        Pointer::Cross => Cursor::Crosshair,
        Pointer::Hand => Cursor::Pointer,
        Pointer::Grab(Grab {
            left,
            right,
            top,
            bottom,
        }) => match (left, right, top, bottom) {
            (true, _, true, _) | (_, true, _, true) => Cursor::ResizeNwse,
            (true, _, _, true) | (_, true, true, _) => Cursor::ResizeNesw,
            (true, ..) | (_, true, ..) => Cursor::ResizeEw,
            (_, _, true, _) | (_, _, _, true) => Cursor::ResizeNs,
            _ => Cursor::Move,
        },
    }
}

fn point(x: f32, y: f32) -> [f64; 2] {
    [f64::from(x), f64::from(y)]
}

fn view(surface: &Surface, cx: &mut Cx<Surface>) -> El {
    let (w, h) = cx.window_size();
    let root = el().key("picker").size(w, h);
    let Some(pane) = &surface.pane else {
        return root;
    };
    let p = Paint::new(cx.system_dark(), cx.env().scale);
    let session = lock(&pane.live.session);
    let scene = session.scene(pane.screen);
    let grid = &session.screens[pane.screen].grid;
    root.cursor(cursor(scene.pointer))
        .on_pointer_move_local(|surface: &mut Surface, event, tx| {
            tx.instant();
            surface.act(|session, screen| {
                session.moved(screen, point(event.x, event.y));
                None
            });
        })
        .on_drag(|surface: &mut Surface, drag, tx| {
            tx.instant();
            let at = point(drag.x, drag.y);
            let hold = tx.mods().shift;
            surface.act(|session, screen| match drag.phase {
                Phase::Down => {
                    session.pressed(screen, at);
                    None
                }
                Phase::Move => {
                    session.moved(screen, at);
                    None
                }
                // Rune takes the Escape that ends a drag, so it never
                // reaches `on_key`.
                Phase::Up if drag.escaped() => session.key(Key::Cancel),
                Phase::Up if drag.cancelled() => {
                    session.interrupted();
                    None
                }
                Phase::Up => session.released(screen, at, hold),
            });
        })
        .on_secondary_press_local(|surface: &mut Surface, _, _| {
            surface.act(|session, _| session.key(Key::Cancel));
        })
        .child(view::draw(p, &scene, grid, [w, h]))
}
