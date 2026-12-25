//! What the picker is doing, with no window system in it. Every output's
//! surface feeds one [`Session`], because the pointer may be on one output
//! while the compositor sends the keys to another.

use crate::capture::model::{Rect, Target, TargetMode};
use crate::capture::protocol::TargetKind;

use super::geometry::{Grab, Grid, Px};
use super::{Choice, Output, Window};

/// Travel, in logical units, that turns a press into a drag.
const SLOP: f64 = 5.0;
/// Pixels an arrow key moves a held region with Ctrl.
const LEAP: i32 = 10;

pub(super) struct Screen {
    pub(super) name: String,
    pub(super) grid: Grid,
}

/// The visible part of a window on one output.
#[derive(Clone, Copy, Debug)]
struct Pane {
    window: usize,
    screen: usize,
    px: Px,
}

#[derive(Clone, Copy, Debug)]
enum Gesture {
    None,
    /// Down, and not yet a drag. With `lets_go` it was outside a held region,
    /// and a click only lets that region go.
    Pressed {
        screen: usize,
        at: [f64; 2],
        lets_go: bool,
    },
    Region {
        screen: usize,
        anchor: [i32; 2],
        px: Px,
    },
    Adjust {
        screen: usize,
        grab: Grab,
        start: [i32; 2],
        from: Px,
        px: Px,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key {
    FocusedWindow,
    WholeOutput,
    Confirm,
    Cancel,
    Arrow {
        by: [i32; 2],
        resize: bool,
        leap: bool,
    },
}

/// Something the picker could not do, said in its hint line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Notice {
    /// The focused window, whose place niri does not report.
    NoPosition(String),
    /// The focused window has too little on screen to record.
    OutOfSight(String),
    NoFocus,
    NoWindowHere,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Region,
    Held,
    Window,
    Output,
}

/// What one output shows.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Scene {
    /// What a click, release or Enter would record, left undimmed.
    pub(super) target: Option<(Px, Kind)>,
    pub(super) label: Option<Label>,
    /// The grid lines the crosshair is on.
    pub(super) crosshair: Option<[i32; 2]>,
    pub(super) foot: Option<Foot>,
    pub(super) pointer: Pointer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Label {
    pub(super) name: String,
    pub(super) title: String,
    pub(super) size: [i32; 2],
    /// The grid point the label sits beside; centred on the target without.
    pub(super) beside: Option<[i32; 2]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Foot {
    Hint(TargetKind),
    Adjusting,
    Notice(Notice),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pointer {
    Cross,
    Hand,
    Grab(Grab),
}

pub(super) struct Session {
    kind: TargetKind,
    pub(super) screens: Vec<Screen>,
    windows: Vec<Window>,
    /// Front to back.
    panes: Vec<Pane>,
    /// Where the keys apply until the pointer has been seen.
    home: usize,
    pointer: Option<(usize, [f64; 2])>,
    gesture: Gesture,
    held: Option<(usize, Px)>,
    notice: Option<Notice>,
}

impl Session {
    /// `outputs` with the mode each one reports, when known.
    pub(super) fn new(
        kind: TargetKind,
        outputs: Vec<(Output, Option<(u32, u32)>)>,
        mut windows: Vec<Window>,
        focused_output: Option<&str>,
    ) -> Self {
        let screens: Vec<Screen> = outputs
            .into_iter()
            .map(|(output, mode)| Screen {
                grid: Grid::new(output.frame, output.scale, mode),
                name: output.name,
            })
            .collect();
        let home = screens
            .iter()
            .position(|screen| Some(screen.name.as_str()) == focused_output)
            .unwrap_or(0);
        // niri draws floating windows over tiled ones, and the focused one
        // over its neighbours.
        windows.sort_by_key(|window| (!window.floating, !window.focused));
        let panes = windows
            .iter()
            .enumerate()
            .filter_map(|(index, window)| Some((index, window.frame?)))
            .flat_map(|(window, frame)| {
                screens
                    .iter()
                    .enumerate()
                    .filter_map(move |(screen, on)| {
                        let px = on.grid.clip(frame)?;
                        Some(Pane { window, screen, px })
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut session = Self {
            kind,
            screens,
            windows,
            panes,
            home,
            pointer: None,
            gesture: Gesture::None,
            held: None,
            notice: None,
        };
        if kind == TargetKind::Window && session.focused_pane().is_none() {
            session.notice = session.missing_focus().filter(|n| *n != Notice::NoFocus);
        }
        session
    }

    pub(super) fn moved(&mut self, screen: usize, at: [f64; 2]) {
        self.pointer = Some((screen, at));
        let Some(grid) = self.screens.get(screen).map(|s| &s.grid) else {
            return;
        };
        match &mut self.gesture {
            Gesture::None => {}
            Gesture::Pressed {
                screen: on,
                at: from,
                ..
            } => {
                let far = (at[0] - from[0]).hypot(at[1] - from[1]) >= SLOP;
                if *on == screen && far && self.kind != TargetKind::Monitor {
                    let anchor = grid.snap(*from);
                    self.held = None;
                    self.gesture = Gesture::Region {
                        screen,
                        anchor,
                        px: grid.region(anchor, grid.snap(at)),
                    };
                }
            }
            Gesture::Region {
                screen: on,
                anchor,
                px,
            } => {
                if *on == screen {
                    *px = grid.region(*anchor, grid.snap(at));
                }
            }
            Gesture::Adjust {
                screen: on,
                grab,
                start,
                from,
                px,
            } => {
                if *on == screen {
                    let to = grid.snap(at);
                    *px = grid.adjust(*from, *grab, [to[0] - start[0], to[1] - start[1]]);
                }
            }
        }
    }

    pub(super) fn pressed(&mut self, screen: usize, at: [f64; 2]) {
        self.pointer = Some((screen, at));
        self.notice = None;
        let Some(grid) = self.screens.get(screen).map(|s| &s.grid) else {
            return;
        };
        let taken = self
            .held
            .filter(|(on, _)| *on == screen)
            .and_then(|(_, px)| Some((px, grid.grab(px, at)?)));
        self.gesture = match taken {
            Some((px, grab)) => Gesture::Adjust {
                screen,
                grab,
                start: grid.snap(at),
                from: px,
                px,
            },
            None => Gesture::Pressed {
                screen,
                at,
                lets_go: self.held.is_some(),
            },
        };
    }

    /// `hold` keeps a dragged region on screen to adjust instead of
    /// confirming it.
    pub(super) fn released(&mut self, screen: usize, at: [f64; 2], hold: bool) -> Option<Choice> {
        self.moved(screen, at);
        match std::mem::replace(&mut self.gesture, Gesture::None) {
            Gesture::None => None,
            Gesture::Pressed { lets_go: true, .. } => {
                self.held = None;
                None
            }
            Gesture::Pressed { screen, at, .. } => self.click(screen, at),
            Gesture::Region { screen, px, .. } if hold => {
                self.held = Some((screen, px));
                None
            }
            Gesture::Region { screen, px, .. } => Some(self.region(screen, px)),
            Gesture::Adjust { screen, px, .. } => {
                self.held = Some((screen, px));
                None
            }
        }
    }

    /// The compositor took the pointer away: nothing was chosen.
    pub(super) fn interrupted(&mut self) {
        self.gesture = Gesture::None;
    }

    pub(super) fn key(&mut self, key: Key) -> Option<Choice> {
        if key == Key::Cancel {
            return Some(Choice::Cancelled);
        }
        if !matches!(self.gesture, Gesture::None) {
            return match (key, self.gesture) {
                (Key::Confirm, Gesture::Region { screen, px, .. })
                | (Key::Confirm, Gesture::Adjust { screen, px, .. }) => {
                    Some(self.region(screen, px))
                }
                _ => None,
            };
        }
        self.notice = None;
        match key {
            Key::Cancel => Some(Choice::Cancelled),
            Key::WholeOutput => Some(self.output(self.active())),
            Key::FocusedWindow => {
                let Some(pane) = self.focused_pane() else {
                    self.notice = self.missing_focus();
                    return None;
                };
                Some(self.window(pane))
            }
            Key::Confirm => match (self.held, self.kind) {
                (Some((screen, px)), _) => Some(self.region(screen, px)),
                (None, TargetKind::Monitor) => Some(self.output(self.active())),
                (None, _) => self.hovered().map(|pane| self.window(pane)),
            },
            Key::Arrow { by, resize, leap } => {
                let (screen, px) = self.held?;
                let grab = Grab {
                    right: resize,
                    bottom: resize,
                    ..Grab::default()
                };
                let by = by.map(|v| if leap { v * LEAP } else { v });
                self.held = Some((screen, self.screens[screen].grid.adjust(px, grab, by)));
                None
            }
        }
    }

    fn click(&mut self, screen: usize, at: [f64; 2]) -> Option<Choice> {
        if self.kind == TargetKind::Monitor {
            return Some(self.output(screen));
        }
        let Some(pane) = self.pane_at(screen, at) else {
            self.notice = Some(Notice::NoWindowHere);
            return None;
        };
        Some(self.window(pane))
    }

    /// The output the keys apply to.
    fn active(&self) -> usize {
        self.pointer.map_or(self.home, |(screen, _)| screen)
    }

    fn pane_at(&self, screen: usize, at: [f64; 2]) -> Option<Pane> {
        let grid = &self.screens.get(screen)?.grid;
        self.panes
            .iter()
            .find(|pane| pane.screen == screen && grid.contains(pane.px, at))
            .copied()
    }

    fn hovered(&self) -> Option<Pane> {
        let (screen, at) = self.pointer?;
        self.pane_at(screen, at)
    }

    /// The focused window where most of it shows.
    fn focused_pane(&self) -> Option<Pane> {
        self.panes
            .iter()
            .filter(|pane| self.windows[pane.window].focused)
            .max_by_key(|pane| pane.px.area())
            .copied()
    }

    /// Why Space has nothing to take.
    fn missing_focus(&self) -> Option<Notice> {
        let Some(window) = self.windows.iter().find(|window| window.focused) else {
            return Some(Notice::NoFocus);
        };
        let name = window.name().to_owned();
        Some(if window.frame.is_none() {
            Notice::NoPosition(name)
        } else {
            Notice::OutOfSight(name)
        })
    }

    fn target(&self, mode: TargetMode, screen: usize, frame: Rect) -> Target {
        let on = &self.screens[screen];
        Target {
            mode,
            output: on.name.clone(),
            frame,
            scale: on.grid.scale(),
            ..Target::default()
        }
    }

    fn region(&self, screen: usize, px: Px) -> Choice {
        let frame = self.screens[screen].grid.frame(px);
        Choice::Target(self.target(TargetMode::Region, screen, frame))
    }

    fn output(&self, screen: usize) -> Choice {
        let grid = &self.screens[screen].grid;
        let frame = grid.frame(grid.full());
        Choice::Target(self.target(TargetMode::Display, screen, frame))
    }

    fn window(&self, pane: Pane) -> Choice {
        let window = &self.windows[pane.window];
        let frame = self.screens[pane.screen].grid.frame(pane.px);
        let said = |text: &str| (!text.is_empty()).then(|| text.to_owned());
        Choice::Target(Target {
            app: said(&window.app),
            window_title: said(&window.title),
            window_id: Some(window.id),
            ..self.target(TargetMode::Window, pane.screen, frame)
        })
    }

    pub(super) fn scenes(&self) -> Vec<Scene> {
        (0..self.screens.len()).map(|s| self.scene(s)).collect()
    }

    pub(super) fn scene(&self, screen: usize) -> Scene {
        let here = self.pointer.filter(|(on, _)| *on == screen);
        let shaping = match self.gesture {
            Gesture::Region { screen: on, px, .. } => Some((on, px, Kind::Region)),
            Gesture::Adjust { screen: on, px, .. } => Some((on, px, Kind::Held)),
            _ => self.held.map(|(on, px)| (on, px, Kind::Held)),
        };
        let mut scene = Scene {
            target: None,
            label: None,
            crosshair: None,
            foot: self.foot(screen),
            pointer: Pointer::Cross,
        };
        if let Some((on, px, kind)) = shaping {
            if on != screen {
                return scene;
            }
            let grid = &self.screens[screen].grid;
            scene.target = Some((px, kind));
            scene.label = Some(Label {
                name: String::new(),
                title: String::new(),
                size: [px.w, px.h],
                beside: Some(match here {
                    Some((_, at)) if kind == Kind::Region => grid.snap(at),
                    _ => [px.x + px.w, px.y + px.h],
                }),
            });
            if kind == Kind::Held {
                scene.pointer = match self.gesture {
                    Gesture::Adjust { grab, .. } => Pointer::Grab(grab),
                    _ => here
                        .and_then(|(_, at)| grid.grab(px, at))
                        .map_or(Pointer::Cross, Pointer::Grab),
                };
            }
            return scene;
        }
        let Some((_, at)) = here else {
            return scene;
        };
        let grid = &self.screens[screen].grid;
        if self.kind == TargetKind::Monitor {
            let full = grid.full();
            scene.target = Some((full, Kind::Output));
            scene.label = Some(Label {
                name: self.screens[screen].name.clone(),
                title: String::new(),
                size: [full.w, full.h],
                beside: None,
            });
            scene.pointer = Pointer::Hand;
            return scene;
        }
        if let Some(pane) = self.pane_at(screen, at) {
            let window = &self.windows[pane.window];
            let title = if window.title == window.name() {
                ""
            } else {
                &window.title
            };
            scene.target = Some((pane.px, Kind::Window));
            scene.label = Some(Label {
                name: window.name().to_owned(),
                title: title.to_owned(),
                size: [pane.px.w, pane.px.h],
                beside: None,
            });
        }
        if self.kind == TargetKind::Region {
            scene.crosshair = Some(grid.snap(at));
        } else if scene.target.is_some() {
            scene.pointer = Pointer::Hand;
        }
        scene
    }

    /// The hint line, on the output in use and out of the way of a drag.
    fn foot(&self, screen: usize) -> Option<Foot> {
        let dragging = matches!(
            self.gesture,
            Gesture::Region { .. } | Gesture::Adjust { .. }
        );
        if dragging || screen != self.active() {
            return None;
        }
        Some(match (&self.notice, self.held) {
            (Some(notice), _) => Foot::Notice(notice.clone()),
            (None, Some(_)) => Foot::Adjusting,
            (None, None) => Foot::Hint(self.kind),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::geometry::MIN_SIDE;
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn output(name: &str, frame: Rect, scale: f64) -> (Output, Option<(u32, u32)>) {
        let output = Output {
            name: name.into(),
            frame,
            scale,
        };
        (output, None)
    }

    fn window(id: u64, frame: Option<Rect>) -> Window {
        Window {
            id,
            app: format!("app{id}"),
            title: format!("title{id}"),
            frame,
            floating: false,
            focused: false,
        }
    }

    /// DP-1 at the origin, scale 1; DP-2 above and left of it, scale 1.5.
    fn session(kind: TargetKind, windows: Vec<Window>) -> Session {
        let outputs = vec![
            output("DP-1", rect(0.0, 0.0, 1000.0, 800.0), 1.0),
            output("DP-2", rect(-1200.0, -600.0, 1200.0, 600.0), 1.5),
        ];
        Session::new(kind, outputs, windows, Some("DP-1"))
    }

    fn tiled() -> Vec<Window> {
        vec![
            window(1, Some(rect(0.0, 0.0, 500.0, 800.0))),
            window(2, Some(rect(500.0, 0.0, 500.0, 800.0))),
            window(3, Some(rect(-1100.0, -500.0, 400.0, 300.0))),
        ]
    }

    fn target(choice: Option<Choice>) -> Target {
        match choice {
            Some(Choice::Target(target)) => target,
            other => panic!("expected a target, got {other:?}"),
        }
    }

    fn click(s: &mut Session, screen: usize, at: [f64; 2]) -> Option<Choice> {
        s.moved(screen, at);
        s.pressed(screen, at);
        s.released(screen, at, false)
    }

    fn drag(
        s: &mut Session,
        screen: usize,
        from: [f64; 2],
        to: [f64; 2],
        hold: bool,
    ) -> Option<Choice> {
        s.moved(screen, from);
        s.pressed(screen, from);
        s.moved(screen, to);
        s.released(screen, to, hold)
    }

    const ENTER: Key = Key::Confirm;

    #[test]
    fn a_drag_is_recorded_on_release() {
        let mut s = session(TargetKind::Region, tiled());
        let chosen = target(drag(&mut s, 0, [100.0, 100.0], [400.0, 300.0], false));
        assert_eq!(chosen.mode, TargetMode::Region);
        assert_eq!(chosen.output, "DP-1");
        assert_eq!(chosen.frame, rect(100.0, 100.0, 300.0, 200.0));
        assert_eq!((chosen.app, chosen.window_id), (None, None));
    }

    #[test]
    fn a_region_on_an_output_left_and_above_has_negative_global_pixels() {
        let mut s = session(TargetKind::Region, Vec::new());
        let chosen = target(drag(&mut s, 1, [100.2, 50.1], [500.4, 350.3], false));
        assert_eq!((chosen.output.as_str(), chosen.scale), ("DP-2", 1.5));
        assert_eq!(chosen.frame.x, -1200.0 + 150.0 / 1.5);
        assert_eq!(chosen.frame.y, -600.0 + 75.0 / 1.5);
        assert_eq!(chosen.frame.width * 1.5, 601.0);
        assert_eq!(chosen.frame.height * 1.5, 450.0);
    }

    #[test]
    fn a_drag_past_the_edge_stops_at_it() {
        let mut s = session(TargetKind::Region, Vec::new());
        let chosen = target(drag(&mut s, 0, [900.0, 700.0], [1800.0, 1500.0], false));
        assert_eq!(chosen.frame, rect(900.0, 700.0, 100.0, 100.0));
    }

    #[test]
    fn a_shaky_click_still_takes_the_window() {
        let mut s = session(TargetKind::Region, tiled());
        let chosen = target(drag(&mut s, 0, [600.0, 100.0], [603.0, 102.0], false));
        assert_eq!(chosen.mode, TargetMode::Window);
        assert_eq!(chosen.window_id, Some(2));
        assert_eq!(chosen.app.as_deref(), Some("app2"));
        assert_eq!(chosen.window_title.as_deref(), Some("title2"));
        assert_eq!(chosen.frame, rect(500.0, 0.0, 500.0, 800.0));
    }

    #[test]
    fn a_drag_that_comes_back_is_a_small_region_not_a_click() {
        let mut s = session(TargetKind::Region, tiled());
        s.pressed(0, [600.0, 100.0]);
        s.moved(0, [700.0, 200.0]);
        let chosen = target(s.released(0, [601.0, 101.0], false));
        assert_eq!(chosen.mode, TargetMode::Region);
        assert_eq!(chosen.frame.width, f64::from(MIN_SIDE));
    }

    #[test]
    fn what_is_shown_is_what_a_click_takes() {
        for kind in [TargetKind::Region, TargetKind::Window, TargetKind::Monitor] {
            for screen in [0, 1] {
                for step in 0..40 {
                    let at = [f64::from(step) * 24.7, f64::from(step) * 14.9];
                    let mut s = session(kind, tiled());
                    s.moved(screen, at);
                    let shown = s.scene(screen).target.map(|(px, _)| px);
                    let grid = s.screens[screen].grid.clone();
                    let taken = click(&mut s, screen, at);
                    assert_eq!(
                        shown.map(|px| grid.frame(px)),
                        taken.map(|choice| target(Some(choice)).frame),
                        "{kind:?} at {at:?} on {screen}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_click_on_no_window_keeps_the_picker_open_and_says_so() {
        let mut s = session(TargetKind::Region, Vec::new());
        assert_eq!(click(&mut s, 0, [300.0, 300.0]), None);
        assert_eq!(s.scene(0).foot, Some(Foot::Notice(Notice::NoWindowHere)));
        s.pressed(0, [300.0, 300.0]);
        assert_eq!(s.scene(0).foot, Some(Foot::Hint(TargetKind::Region)));
    }

    #[test]
    fn floating_windows_are_in_front_then_the_focused_one() {
        let mut windows = vec![
            window(1, Some(rect(0.0, 0.0, 600.0, 600.0))),
            window(2, Some(rect(0.0, 0.0, 600.0, 600.0))),
            window(3, Some(rect(100.0, 100.0, 200.0, 200.0))),
        ];
        windows[1].focused = true;
        windows[2].floating = true;
        let mut s = session(TargetKind::Window, windows.clone());
        assert_eq!(target(click(&mut s, 0, [150.0, 150.0])).window_id, Some(3));
        let mut s = session(TargetKind::Window, windows);
        assert_eq!(target(click(&mut s, 0, [50.0, 50.0])).window_id, Some(2));
    }

    #[test]
    fn space_takes_the_focused_window_wherever_the_pointer_is() {
        let mut windows = tiled();
        windows[2].focused = true;
        for kind in [TargetKind::Region, TargetKind::Window] {
            let mut s = session(kind, windows.clone());
            s.moved(0, [600.0, 100.0]);
            let chosen = target(s.key(Key::FocusedWindow));
            assert_eq!(chosen.window_id, Some(3));
            assert_eq!(chosen.output, "DP-2");
            assert_eq!(chosen.frame, rect(-1100.0, -500.0, 400.0, 300.0));
        }
    }

    #[test]
    fn a_focused_window_across_two_outputs_is_taken_where_most_of_it_is() {
        let mut across = window(9, Some(rect(-300.0, -200.0, 1000.0, 700.0)));
        across.focused = true;
        let mut s = session(TargetKind::Region, vec![across]);
        let chosen = target(s.key(Key::FocusedWindow));
        assert_eq!(chosen.output, "DP-1");
        assert_eq!(chosen.frame, rect(0.0, 0.0, 700.0, 500.0));
    }

    #[test]
    fn space_says_why_there_is_no_window_to_take() {
        let mut lost = window(1, None);
        lost.focused = true;
        let mut away = window(1, Some(rect(5000.0, 0.0, 500.0, 500.0)));
        away.focused = true;
        for (windows, notice) in [
            (vec![lost], Notice::NoPosition("app1".into())),
            (vec![away], Notice::OutOfSight("app1".into())),
            (tiled(), Notice::NoFocus),
        ] {
            let mut s = session(TargetKind::Region, windows);
            assert_eq!(s.key(Key::FocusedWindow), None);
            assert_eq!(s.scene(0).foot, Some(Foot::Notice(notice)));
        }
    }

    #[test]
    fn window_mode_opens_saying_the_focused_window_cannot_be_offered() {
        let mut windows = tiled();
        windows.push(Window {
            focused: true,
            ..window(7, None)
        });
        let s = session(TargetKind::Window, windows.clone());
        let notice = Foot::Notice(Notice::NoPosition("app7".into()));
        assert_eq!(s.scene(0).foot, Some(notice));
        let s = session(TargetKind::Region, windows);
        assert_eq!(s.scene(0).foot, Some(Foot::Hint(TargetKind::Region)));
    }

    #[test]
    fn a_window_with_no_position_is_not_offered() {
        let mut s = session(TargetKind::Window, vec![window(1, None)]);
        s.moved(0, [10.0, 10.0]);
        assert_eq!(s.scene(0).target, None);
        assert_eq!(s.key(ENTER), None);
    }

    #[test]
    fn whole_output_is_the_focused_one_until_the_pointer_shows_another() {
        let mut s = session(TargetKind::Region, tiled());
        let chosen = target(s.key(Key::WholeOutput));
        assert_eq!(chosen.mode, TargetMode::Display);
        assert_eq!(chosen.output, "DP-1");
        let mut s = session(TargetKind::Region, tiled());
        s.moved(1, [5.0, 5.0]);
        let chosen = target(s.key(Key::WholeOutput));
        assert_eq!(chosen.output, "DP-2");
        assert_eq!(chosen.frame, rect(-1200.0, -600.0, 1200.0, 600.0));
    }

    #[test]
    fn enter_takes_what_is_shown() {
        let mut s = session(TargetKind::Region, tiled());
        assert_eq!(s.key(ENTER), None);
        s.moved(0, [600.0, 100.0]);
        assert_eq!(target(s.key(ENTER)).window_id, Some(2));

        let mut s = session(TargetKind::Region, tiled());
        s.pressed(0, [100.0, 100.0]);
        s.moved(0, [300.0, 300.0]);
        assert_eq!(target(s.key(ENTER)).frame, rect(100.0, 100.0, 200.0, 200.0));

        let mut s = session(TargetKind::Monitor, tiled());
        assert_eq!(target(s.key(ENTER)).output, "DP-1");
    }

    #[test]
    fn monitor_mode_takes_the_output_even_from_a_drag() {
        let mut s = session(TargetKind::Monitor, tiled());
        let chosen = target(drag(&mut s, 1, [10.0, 10.0], [500.0, 500.0], false));
        assert_eq!(chosen.mode, TargetMode::Display);
        assert_eq!(chosen.output, "DP-2");
    }

    #[test]
    fn escape_cancels_from_every_state() {
        let mut idle = session(TargetKind::Region, tiled());
        let mut dragging = session(TargetKind::Region, tiled());
        dragging.pressed(0, [100.0, 100.0]);
        dragging.moved(0, [300.0, 300.0]);
        let mut held = session(TargetKind::Region, tiled());
        drag(&mut held, 0, [100.0, 100.0], [300.0, 300.0], true);
        for s in [&mut idle, &mut dragging, &mut held] {
            assert_eq!(s.key(Key::Cancel), Some(Choice::Cancelled));
        }
    }

    #[test]
    fn keys_that_choose_something_else_wait_for_a_drag_to_end() {
        let mut windows = tiled();
        windows[0].focused = true;
        let mut s = session(TargetKind::Region, windows);
        s.pressed(0, [100.0, 100.0]);
        s.moved(0, [300.0, 300.0]);
        assert_eq!(s.key(Key::FocusedWindow), None);
        assert_eq!(s.key(Key::WholeOutput), None);
        let chosen = target(s.released(0, [300.0, 300.0], false));
        assert_eq!(chosen.mode, TargetMode::Region);
    }

    #[test]
    fn an_interrupted_drag_chooses_nothing() {
        let mut s = session(TargetKind::Region, tiled());
        s.pressed(0, [100.0, 100.0]);
        s.moved(0, [300.0, 300.0]);
        s.interrupted();
        assert_eq!(s.released(0, [300.0, 300.0], false), None);
        assert_eq!(s.scene(0).target.map(|t| t.1), Some(Kind::Window));
    }

    #[test]
    fn a_held_region_is_adjusted_then_confirmed() {
        let mut s = session(TargetKind::Region, tiled());
        assert_eq!(drag(&mut s, 0, [100.0, 100.0], [300.0, 300.0], true), None);
        assert_eq!(s.scene(0).foot, Some(Foot::Adjusting));
        drag(&mut s, 0, [200.0, 200.0], [250.0, 210.0], false);
        drag(&mut s, 0, [350.0, 200.0], [400.0, 200.0], false);
        s.key(Key::Arrow {
            by: [0, 1],
            resize: false,
            leap: true,
        });
        s.key(Key::Arrow {
            by: [1, 0],
            resize: true,
            leap: false,
        });
        assert_eq!(target(s.key(ENTER)).frame, rect(150.0, 120.0, 251.0, 200.0));
    }

    #[test]
    fn a_click_outside_a_held_region_lets_it_go_and_a_drag_replaces_it() {
        let mut s = session(TargetKind::Region, tiled());
        drag(&mut s, 0, [100.0, 100.0], [300.0, 300.0], true);
        assert_eq!(click(&mut s, 0, [700.0, 700.0]), None);
        assert_eq!(s.scene(0).target.map(|t| t.1), Some(Kind::Window));

        drag(&mut s, 0, [100.0, 100.0], [300.0, 300.0], true);
        let chosen = target(drag(&mut s, 1, [100.0, 100.0], [300.0, 300.0], false));
        assert_eq!(chosen.output, "DP-2");
    }

    #[test]
    fn only_the_output_with_the_pointer_shows_a_target_and_a_hint() {
        let mut s = session(TargetKind::Region, tiled());
        s.moved(1, [200.0, 200.0]);
        assert!(s.scene(1).target.is_some() && s.scene(1).foot.is_some());
        let other = s.scene(0);
        assert_eq!(
            (other.target, other.label, other.crosshair, other.foot),
            (None, None, None, None)
        );
        s.moved(0, [600.0, 200.0]);
        assert!(s.scene(0).target.is_some() && s.scene(1).target.is_none());
    }

    #[test]
    fn the_size_shown_is_in_physical_pixels() {
        let mut s = session(TargetKind::Region, Vec::new());
        s.pressed(1, [100.0, 100.0]);
        s.moved(1, [300.0, 200.0]);
        assert_eq!(s.scene(1).label.map(|l| l.size), Some([300, 150]));
        assert_eq!(s.scene(1).foot, None);
    }
}
