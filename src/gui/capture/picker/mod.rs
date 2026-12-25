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
mod turns;
mod view;

use std::collections::HashMap;
use std::sync::Arc;

use rune::{
    AppHandle, Availability, Cursor, Cx, DisplayId, DisplayTarget, El, KeyEvent, KeyPolicy,
    OverlayHandle, OverlayInput, OverlayOptions, OverlayPlacement, OverlaySpec, Phase, el,
};
use tokio::sync::oneshot;

use super::super::controls::Paint;
use crate::capture::model::{Rect, Target};
use crate::capture::protocol::TargetKind;
use geometry::Grab;
use state::{Key, Pointer, Session};
use turns::{Connected, Gone, Host, Live, Pane, Stage, lock};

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
            let host = Host {
                make: Box::new(move || Arc::new(app.overlay(|| (surface(), Surface::default())))),
                connected: Box::new(connected),
                wake: Arc::new(|| {}),
                stages: HashMap::new(),
                live: None,
                waiting: None,
            };
            // Never shown. It is where picks are started, and its display
            // hook is what keeps `rune::displays` current.
            let spec = OverlaySpec::new(HOST, (1.0, 1.0), |_: &Host, _| el())
                .on_displays(|host: &mut Host, _, _, _| host.displays_changed());
            (spec, host)
        });
        let handle = host.clone();
        host.update_if(move |host, _| {
            host.wake = Arc::new(move || {
                handle.update_if(|host, _| {
                    host.advance();
                    false
                });
            });
            host.warm();
            false
        });
        Self { host }
    }

    /// Opens the picker and sends one [`Choice`] once it is off the screen.
    /// An open picker is cancelled and leaves the screen first. With one
    /// output, choosing a monitor shows nothing. A pick cancelled before it
    /// opened answers at once, so the screen is clear only after a target.
    /// `unstarted` is dropped when it opens or is cancelled, which never happens
    /// if the UI hangs.
    pub fn pick(
        &self,
        request: PickRequest,
        unstarted: impl Send + 'static,
    ) -> oneshot::Receiver<Choice> {
        let (reply, choice) = oneshot::channel();
        self.host.update_if(move |host, _| {
            host.pick(request, reply, Box::new(unstarted));
            false
        });
        choice
    }

    /// Closes an open picker as Escape would.
    pub fn cancel(&self) {
        self.host.update_if(|host, _| {
            host.cancel();
            false
        });
    }
}

fn connected() -> Vec<Connected> {
    rune::displays()
        .into_iter()
        .filter_map(|display| {
            Some(Connected {
                name: display.name?,
                id: display.id?,
                size: display.size,
            })
        })
        .collect()
}

#[derive(Default)]
struct Surface {
    pane: Option<Pane>,
    /// Its own handle, to ask why it failed.
    handle: Option<OverlayHandle<Surface>>,
}

impl Surface {
    /// Forgets `live`, unless a newer pick has this surface by now.
    fn leave(&mut self, live: &Arc<Live>) {
        self.pane.take_if(|pane| Arc::ptr_eq(&pane.live, live));
    }

    fn act(&mut self, step: impl FnOnce(&mut Session, usize) -> Option<Choice>) {
        if let Some(Pane { live, screen }) = self.pane.clone() {
            live.act(screen, step);
        }
    }

    fn failed(&self) {
        if let (Some(pane), Some(handle)) = (&self.pane, &self.handle) {
            let why = handle
                .failure()
                .unwrap_or_else(|| "the compositor closed it".into());
            let why = format!("could not show the picker: {why}");
            pane.live.finish(Choice::Failed(why));
        }
    }
}

impl Stage for OverlayHandle<Surface> {
    fn usable(&self) -> bool {
        self.availability() != Availability::Unavailable
    }

    fn show(&self, pane: Pane, display: DisplayId) {
        self.set_display(DisplayTarget::Id(display));
        let handle = self.clone();
        self.update(move |surface, _| {
            surface.pane = Some(pane);
            surface.handle = Some(handle);
        });
        OverlayHandle::show(self);
        // On every output: niri gives the keys only to a surface on the
        // output it has active.
        self.request_keys();
        // `on_availability` tells only of changes, and prewarming may have
        // used one up before there was a pane to hear it. An output that is
        // asleep commits nothing either, so ask whether the surface failed,
        // after Rune has recorded it.
        let handle = self.clone();
        self.after_committed(move |_, outcome, _| {
            if outcome.is_not_committed() {
                let shown = handle.clone();
                handle.update_if(move |surface, _| {
                    if !shown.usable() {
                        surface.failed();
                    }
                    false
                });
            }
        });
    }

    fn hide(&self, gone: Gone) {
        OverlayHandle::hide(self);
        self.after_hidden(move |surface, _| {
            surface.leave(&gone.0);
            drop(gone);
        });
    }

    fn redraw(&self) {
        self.update(|_, _| {});
    }

    fn close(&self) {
        OverlayHandle::close(self);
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
            if availability == Availability::Unavailable {
                surface.failed();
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
