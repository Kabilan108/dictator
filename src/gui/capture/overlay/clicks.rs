//! Ripples where real clicks land, and a ring that stays while a button is
//! held.
//!
//! Dark rings between white edges: the dark shows on a light page, the edges on
//! a dark one, and neither is taken for ink. The left button is a filled disc and one ring, the right button a
//! hollow ring and two, the middle button a ring around a dot.

use rune::{Color, El, LineCap, Shape, canvas};

use crate::capture::model::Button;

/// The ring's radius under a held button and at the end of the ripple.
const HELD: f32 = 13.0;
const SPREAD: f32 = 30.0;
/// How long the ring takes to appear, and the ripple to spread and go.
const PRESS: f64 = 0.09;
const RIPPLE: f64 = 0.46;
/// How far the right button's second ring runs behind its first.
const SECOND: f64 = 0.1;
const LINE: f32 = 2.25;
const LINE_ALPHA: f32 = 0.78;
const EDGE: f32 = 1.5;
const EDGE_ALPHA: f32 = 0.92;
/// The pressed disc: a grey that darkens a light page and lifts a dark one.
const DISC: f32 = 0.42;
/// Clicks shown at once. Past this the oldest goes.
const MOST: usize = 12;
/// Half the canvas a click is drawn in.
const REACH: f32 = SPREAD + LINE + EDGE + 2.0;

#[derive(Clone, Copy, Debug)]
struct Click {
    button: Button,
    at: [f32; 2],
    down: f64,
    up: Option<f64>,
}

impl Click {
    /// When the ripple starts: a quick click still shows its press first.
    fn released(&self) -> Option<f64> {
        self.up.map(|up| up.max(self.down + PRESS))
    }

    fn over(&self, now: f64) -> bool {
        let last_ring = match self.button {
            Button::Right => SECOND,
            Button::Left | Button::Middle => 0.0,
        };
        self.released()
            .is_some_and(|at| now >= at + RIPPLE + last_ring)
    }

    fn moving(&self, now: f64) -> bool {
        self.up.is_some() || now < self.down + PRESS
    }
}

#[derive(Debug, Default)]
pub(super) struct Clicks {
    clicks: Vec<Click>,
}

impl Clicks {
    pub(super) fn press(&mut self, button: Button, at: [f32; 2], now: f64) {
        self.release(button, now);
        if self.clicks.len() >= MOST {
            self.clicks.remove(0);
        }
        self.clicks.push(Click {
            button,
            at,
            down: now,
            up: None,
        });
    }

    /// Says whether a press of this button was showing.
    pub(super) fn release(&mut self, button: Button, now: f64) -> bool {
        let mut any = false;
        for click in &mut self.clicks {
            if click.button == button && click.up.is_none() {
                click.up = Some(now);
                any = true;
            }
        }
        any
    }

    pub(super) fn release_all(&mut self, now: f64) {
        for click in &mut self.clicks {
            click.up.get_or_insert(now);
        }
    }

    /// The ring under a held button follows a drag. Says whether one moved.
    pub(super) fn pointer(&mut self, at: [f32; 2]) -> bool {
        let mut any = false;
        for click in self.clicks.iter_mut().filter(|click| click.up.is_none()) {
            any |= click.at != at;
            click.at = at;
        }
        any
    }

    pub(super) fn advance(&mut self, now: f64) {
        self.clicks.retain(|click| !click.over(now));
    }

    pub(super) fn moving(&self, now: f64) -> bool {
        self.clicks.iter().any(|click| click.moving(now))
    }

    pub(super) fn wipe(&mut self) {
        self.clicks.clear();
    }

    pub(super) fn view(&self, now: f64) -> impl Iterator<Item = El> + '_ {
        self.clicks.iter().enumerate().map(move |(index, click)| {
            canvas(shape(click, now))
                .key(format!("click{index}"))
                .pin(
                    Some(click.at[0] - REACH),
                    Some(click.at[1] - REACH),
                    None,
                    None,
                )
                .size(REACH * 2.0, REACH * 2.0)
                .a11y_hidden()
        })
    }
}

fn ease_out(t: f64) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0) as f32).powi(3)
}

fn shape(click: &Click, now: f64) -> Shape {
    let pressed = ease_out((now - click.down) / PRESS);
    let since = click.released().map_or(0.0, |at| (now - at).max(0.0));
    let mut shape = Shape::new();
    // The press fades as the ripple leaves it.
    let press = pressed * (1.0 - ease_out(since / (RIPPLE * 0.6)));
    let radius = HELD * (0.55 + 0.45 * pressed);
    match click.button {
        Button::Left => {
            let grey = Color::BLACK.mix(Color::WHITE, 0.55);
            shape = disc(shape, radius, grey.alpha(DISC * press));
        }
        Button::Right => {}
        Button::Middle => {
            shape = disc(shape, 3.5 + EDGE, Color::WHITE.alpha(EDGE_ALPHA * press));
            shape = disc(shape, 3.5, Color::BLACK.alpha(LINE_ALPHA * press));
        }
    }
    let rings: &[f64] = match click.button {
        Button::Right => &[0.0, SECOND],
        Button::Left | Button::Middle => &[0.0],
    };
    for (index, delay) in rings.iter().enumerate() {
        let t = ((since - delay) / RIPPLE).clamp(0.0, 1.0);
        let start = radius - index as f32 * 6.0;
        let radius = start + (SPREAD - start) * ease_out(t);
        let strength = pressed * (1.0 - t as f32).powf(1.4);
        shape = ring(shape, radius, strength);
    }
    shape
}

fn disc(shape: Shape, radius: f32, color: Color) -> Shape {
    if color.a < 0.004 {
        return shape;
    }
    shape.segment(
        [REACH, REACH],
        [REACH + 0.01, REACH],
        radius * 2.0,
        LineCap::Round,
        color,
    )
}

fn ring(shape: Shape, radius: f32, strength: f32) -> Shape {
    if strength < 0.004 {
        return shape;
    }
    const SIDES: usize = 48;
    let points: Vec<[f32; 2]> = (0..SIDES)
        .map(|k| {
            let (sin, cos) = (k as f32 / SIDES as f32 * std::f32::consts::TAU).sin_cos();
            [REACH + radius * cos, REACH + radius * sin]
        })
        .collect();
    shape
        .stroke_with(
            points.clone(),
            true,
            LINE + EDGE * 2.0,
            LineCap::Round,
            Color::WHITE.alpha(EDGE_ALPHA * strength),
        )
        .stroke_with(
            points,
            true,
            LINE,
            LineCap::Round,
            Color::BLACK.alpha(LINE_ALPHA * strength),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_button_rests_until_it_is_let_go() {
        let mut clicks = Clicks::default();
        clicks.press(Button::Left, [10.0, 10.0], 1.0);
        assert!(clicks.moving(1.05));
        clicks.advance(30.0);
        assert!(!clicks.moving(30.0), "nothing to repaint while it is held");
        assert_eq!(clicks.view(30.0).count(), 1);
        assert!(clicks.release(Button::Left, 30.0));
        assert!(clicks.moving(30.1));
        clicks.advance(31.0);
        assert_eq!(clicks.view(31.0).count(), 0);
        assert!(!clicks.moving(31.0));
    }

    #[test]
    fn the_ring_follows_a_drag_and_stays_where_it_was_let_go() {
        let mut clicks = Clicks::default();
        clicks.press(Button::Left, [10.0, 10.0], 0.0);
        assert!(clicks.pointer([50.0, 60.0]));
        assert!(!clicks.pointer([50.0, 60.0]));
        clicks.release(Button::Left, 1.0);
        assert!(
            !clicks.pointer([90.0, 90.0]),
            "an idle pointer costs nothing"
        );
        assert_eq!(clicks.clicks[0].at, [50.0, 60.0]);
    }

    #[test]
    fn a_lost_release_does_not_leave_a_second_ring() {
        let mut clicks = Clicks::default();
        clicks.press(Button::Left, [0.0, 0.0], 0.0);
        clicks.press(Button::Left, [5.0, 5.0], 1.0);
        clicks.press(Button::Right, [5.0, 5.0], 1.0);
        clicks.release(Button::Left, 1.2);
        clicks.advance(2.0);
        assert_eq!(clicks.clicks.len(), 1, "only the held right button");
        clicks.release_all(2.0);
        clicks.advance(3.0);
        assert!(clicks.clicks.is_empty());
    }

    #[test]
    fn no_ripple_leaves_its_canvas() {
        for t in 0..200 {
            let k = ease_out(f64::from(t) / 100.0);
            let radius = HELD + (SPREAD - HELD) * k;
            assert!(radius + LINE / 2.0 + EDGE < REACH);
        }
    }
}
