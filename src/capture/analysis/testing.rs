//! Synthetic recordings: solid screens with the overlay painted in as it
//! would be in the video.

use std::sync::Arc;

use super::ink;
use crate::capture::model::{
    Button, Event, Frame, InkColor, Rect, Stroke, StrokePoint, Target, TargetMode, TimedText, Tool,
    Transcript,
};

pub fn target(mode: TargetMode, width: f64, height: f64) -> Target {
    Target {
        mode,
        frame: Rect {
            width,
            height,
            ..Rect::default()
        },
        scale: 1.0,
        ..Target::default()
    }
}

pub fn solid(t: u64, width: u32, height: u32, gray: u8) -> Frame {
    Frame {
        t,
        width,
        height,
        rgba: Arc::new([gray, gray, gray, 255].repeat((width * height) as usize)),
    }
}

/// Fills `[x0, y0, x1, y1]`, in fractions, mixing `color` in by `alpha`.
pub fn fill(frame: &mut Frame, [x0, y0, x1, y1]: [f32; 4], color: [u8; 3], alpha: f32) {
    let (w, h) = (frame.width as f32, frame.height as f32);
    let rgba = Arc::make_mut(&mut frame.rgba);
    let span = |lo: f32, hi: f32, n: f32| {
        let from = (lo * n).round().clamp(0.0, n - 1.0) as usize;
        from..((hi * n).round().clamp(0.0, n) as usize).max(from + 1)
    };
    for y in span(y0, y1, h) {
        for x in span(x0, x1, w) {
            let i = (y * frame.width as usize + x) * 4;
            for (c, &value) in color.iter().enumerate() {
                let under = f32::from(rgba[i + c]);
                rgba[i + c] = (under + (f32::from(value) - under) * alpha) as u8;
            }
        }
    }
}

/// Draws the part of each stroke that is on screen at the frame's time.
pub fn draw_ink(frame: &mut Frame, strokes: &[Stroke]) {
    let t = frame.t;
    let radius = [3.0 / frame.width as f32, 3.0 / frame.height as f32];
    for drawn in ink::drawn(strokes, &[], ink::INK_HOLD_MS)
        .iter()
        .filter(|d| d.stroke.t0 <= t)
    {
        let stroke = drawn.stroke;
        let alpha = if t < stroke.t1 { 1.0 } else { drawn.opacity(t) };
        for pair in stroke.points.windows(2) {
            for step in 0..=60 {
                let f = step as f32 / 60.0;
                let x = pair[0].x + (pair[1].x - pair[0].x) * f;
                let y = pair[0].y + (pair[1].y - pair[0].y) * f;
                if pair[0].t <= t {
                    let dot = [x - radius[0], y - radius[1], x + radius[0], y + radius[1]];
                    fill(frame, dot, [255, 40, 40], alpha);
                }
            }
        }
    }
}

pub fn stroke(tool: Tool, t0: u64, t1: u64, points: &[[f32; 2]]) -> Stroke {
    let last = points.len().max(2) as u64 - 1;
    Stroke {
        t0,
        t1,
        tool,
        color: InkColor::Red,
        pin: None,
        points: points
            .iter()
            .enumerate()
            .map(|(i, &[x, y])| StrokePoint {
                t: t0 + (t1 - t0) * i as u64 / last,
                x,
                y,
            })
            .collect(),
    }
}

/// Pins are the one stroke that never joins another into a mark.
pub fn pin(t: u64) -> Stroke {
    Stroke {
        pin: Some(1),
        ..stroke(Tool::Pin, t, t, &[[0.5, 0.5]])
    }
}

pub fn circle(t0: u64, t1: u64, [x, y]: [f32; 2], [rx, ry]: [f32; 2]) -> Stroke {
    let points: Vec<_> = (0..=40)
        .map(|i| {
            let a = std::f32::consts::TAU * i as f32 / 40.0;
            [x + rx * a.cos(), y + ry * a.sin()]
        })
        .collect();
    stroke(Tool::Pen, t0, t1, &points)
}

pub fn click(t: u64, x: f32, y: f32) -> Event {
    Event::Click {
        t,
        x,
        y,
        button: Button::Left,
    }
}

/// Words 200 ms long, starting at the given times.
pub fn spoken(words: &[(u64, &str)]) -> Transcript {
    Transcript {
        words: words
            .iter()
            .map(|&(t, text)| TimedText {
                t0: t,
                t1: t + 200,
                text: text.into(),
            })
            .collect(),
        ..Transcript::default()
    }
}
