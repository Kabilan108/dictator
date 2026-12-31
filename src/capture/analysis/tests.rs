//! The whole analysis over synthetic recordings.

use super::testing::{circle, click, draw_ink, fill, solid, spoken, stroke, target};
use super::*;
use crate::capture::model::{
    Button, Frame, KeyframeReason, Rect, Shape, TargetMode, Tool, WindowEntry, WindowSnapshot,
};

fn window(id: u64, app: &str, x: f64, width: f64) -> WindowEntry {
    WindowEntry {
        id,
        app: app.into(),
        title: String::new(),
        frame: Rect {
            x,
            y: 0.0,
            width,
            height: 1.0,
        },
        floating: false,
        focused: id == 1,
    }
}

/// Lines of "text" down the part of the screen between two columns.
fn text(frame: &mut Frame, x0: f32, x1: f32, shift: f32) {
    for row in 0..28 {
        let y = 0.03 + row as f32 * 0.034 + shift;
        let end = x0 + (x1 - x0) * (0.6 + 0.05 * ((row * 7) % 8) as f32);
        let mut x = x0;
        while x < end {
            fill(frame, [x, y, x + 0.012, y + 0.012], [40, 40, 40], 1.0);
            x += 0.016;
        }
    }
}

/// Two tiled windows on a 1920×1080 monitor: the user circles something on the
/// left, points an arrow at the right, then the left scrolls.
fn session() -> Session {
    Session {
        duration_ms: 14_000,
        target: target(TargetMode::Display, 1920.0, 1080.0),
        strokes: vec![
            circle(1_500, 2_400, [0.2, 0.4], [0.08, 0.1]),
            stroke(Tool::Arrow, 5_000, 5_600, &[[0.6, 0.3], [0.8, 0.5]]),
        ],
        // The compositor may still report the button that drew the arrow.
        events: vec![
            Event::Drag {
                t: 5_000,
                t1: 5_600,
                x0: 0.6,
                y0: 0.3,
                x1: 0.8,
                y1: 0.5,
                button: Button::Left,
            },
            Event::Scroll {
                t: 9_000,
                x: 0.2,
                y: 0.5,
                dx: 0.0,
                dy: 30.0,
            },
        ],
        windows: vec![WindowSnapshot {
            t: 0,
            windows: vec![
                window(1, "Editor", 0.0, 0.498),
                window(2, "Browser", 0.502, 0.498),
            ],
        }],
        ..Session::default()
    }
}

fn recorded(session: &Session) -> Candidates {
    let mut candidates = Candidates::new(&session.target);
    for i in 0..=session.duration_ms / CANDIDATE_INTERVAL_MS {
        let t = i * CANDIDATE_INTERVAL_MS;
        let mut frame = solid(t, 640, 360, 245);
        text(&mut frame, 0.02, 0.45, if t >= 9_200 { 0.017 } else { 0.0 });
        text(&mut frame, 0.52, 0.95, 0.0);
        draw_ink(&mut frame, &session.strokes);
        candidates.push(&frame);
    }
    candidates
}

#[test]
fn each_mark_and_the_scroll_get_a_keyframe_cropped_to_their_window() {
    let session = session();
    let transcript = spoken(&[
        (1_400, "This"),
        (1_700, "is"),
        (1_900, "wrong."),
        (5_100, "Move"),
        (5_300, "it"),
        (5_600, "there."),
        (9_100, "Now"),
        (9_400, "scroll."),
    ]);
    let analysis = analyse(
        &session,
        &transcript,
        &recorded(&session),
        &Options::default(),
    );
    let shapes: Vec<_> = analysis.marks.iter().map(|m| m.shape).collect();
    assert_eq!(shapes, [Shape::Circle, Shape::Arrow]);

    let said: Vec<_> = analysis
        .keyframes
        .iter()
        .map(|k| (k.reason, k.said.as_deref().unwrap_or_default()))
        .collect();
    assert_eq!(
        said,
        [
            (KeyframeReason::Mark, "This is wrong."),
            (KeyframeReason::Mark, "Move it there."),
            (KeyframeReason::Speech, "Now scroll."),
        ]
    );
    let drawn = ink::drawn(&session.strokes, &session.pauses, INK_HOLD_MS);
    for (mark, keyframe) in analysis.marks.iter().zip(&analysis.keyframes) {
        assert!(mark_on_keyframe(mark, keyframe));
        for &s in &mark.strokes {
            assert_eq!(drawn[s].opacity(keyframe.t), 1.0);
        }
        let [x0, y0, x1, y1] = keyframe.crop.unwrap();
        let ink = mark.box_norm;
        assert!(x0 < ink[0] && y0 < ink[1] && x1 > ink[2] && y1 > ink[3]);
    }
    assert_eq!(analysis.crops.len(), 3);
    let apps: Vec<_> = analysis.crops.iter().map(|c| c.apps.join("+")).collect();
    assert_eq!(apps, ["Editor", "Browser", "Editor"]);
    let label = analysis.autocrop.map(|a| a.label);
    assert_eq!(label.as_deref(), Some("Editor + Browser"));
}

/// The second click, or the first of a double-click, comes before the midpoint between the two
/// keyframes.
#[test]
fn each_click_is_cropped_in_its_own_keyframe() {
    let first = click(900, 0.1, 0.1);
    clicks_are_cropped_apart(vec![first.clone(), click(1_300, 0.9, 0.9)]);
    clicks_are_cropped_apart(vec![first, click(1_220, 0.9, 0.9), click(1_370, 0.9, 0.9)]);
}

fn clicks_are_cropped_apart(events: Vec<Event>) {
    let session = Session {
        duration_ms: 3_000,
        target: target(TargetMode::Display, 1920.0, 1080.0),
        events,
        ..Session::default()
    };
    let mut candidates = Candidates::new(&session.target);
    for i in 0..=15 {
        let t = i * CANDIDATE_INTERVAL_MS;
        let mut frame = solid(t, 640, 360, 245);
        if t >= 1_000 {
            fill(&mut frame, [0.02, 0.02, 0.32, 0.32], [20; 3], 1.0);
        }
        if t >= 1_400 {
            fill(&mut frame, [0.68, 0.68, 0.98, 0.98], [20; 3], 1.0);
        }
        candidates.push(&frame);
    }
    let options = Options::default();
    let analysis = analyse(&session, &Transcript::default(), &candidates, &options);
    let times: Vec<_> = analysis.keyframes.iter().map(|k| k.t).collect();
    assert_eq!(times, [1_200, 1_600]);
    let crops: Vec<_> = analysis.crops.iter().map(|c| c.rect).collect();
    assert!(crops[0][0] < 0.1 && crops[0][2] < 0.6, "{crops:?}");
    assert!(crops[1][2] > 0.9 && crops[1][0] > 0.4, "{crops:?}");
}

#[test]
fn auto_crop_can_be_off_and_leaves_window_recordings_alone() {
    let mut session = session();
    let candidates = recorded(&session);
    let off = Options {
        autocrop: false,
        ..Options::default()
    };
    let uncropped = |analysis: Analysis| {
        analysis.keyframes.len() == 3
            && analysis.keyframes.iter().all(|k| k.crop.is_none())
            && analysis.crops.is_empty()
            && analysis.autocrop.is_none()
    };
    let transcript = Transcript::default();
    assert!(uncropped(analyse(&session, &transcript, &candidates, &off)));
    session.target.mode = TargetMode::Window;
    let options = Options::default();
    assert!(uncropped(analyse(
        &session,
        &transcript,
        &candidates,
        &options
    )));
}

#[test]
fn a_recording_without_frames_still_names_its_marks() {
    let session = session();
    let empty = Candidates::new(&session.target);
    let analysis = analyse(
        &session,
        &Transcript::default(),
        &empty,
        &Options::default(),
    );
    assert_eq!(analysis.marks.len(), 2);
    assert!(analysis.keyframes.is_empty() && analysis.autocrop.is_none());
}

#[test]
fn clicks_made_while_drawing_are_not_actions() {
    let session = session();
    let events = [
        click(1_480, 0.1, 0.1),
        click(3_000, 0.1, 0.1),
        session.events[0].clone(),
        session.events[1].clone(),
    ];
    let kept: Vec<_> = without_drawing(&events, &session.strokes)
        .iter()
        .map(Event::time)
        .collect();
    assert_eq!(kept, [3_000, 9_000]);
}

/// Run in release: `cargo test --release --features capture --lib
/// capture::analysis::tests::five_minutes -- --ignored --nocapture`.
#[test]
#[ignore = "a timing, meaningful only in release"]
fn five_minutes_are_analysed_in_seconds() {
    let target = target(TargetMode::Display, 2560.0, 1440.0);
    let strokes: Vec<_> = (0..40)
        .map(|i| circle(i * 7_000 + 1_000, i * 7_000 + 2_000, [0.3, 0.4], [0.1, 0.1]))
        .collect();
    let events: Vec<_> = (0..150).map(|i| click(i * 2_000 + 300, 0.7, 0.5)).collect();
    let views: Vec<Frame> = (0..4)
        .map(|i| {
            let mut frame = solid(0, 1_280, 720, 245 - i * 20);
            text(&mut frame, 0.02, 0.95, 0.004 * f32::from(i));
            frame
        })
        .collect();
    let session = Session {
        duration_ms: 300_000,
        target,
        strokes,
        events,
        ..Session::default()
    };
    let mut candidates = Candidates::new(&session.target);
    let started = std::time::Instant::now();
    for i in 0..1_500_usize {
        candidates.push(&Frame {
            t: i as u64 * CANDIDATE_INTERVAL_MS,
            ..views[i / 90 % 4].clone()
        });
    }
    let sampled = started.elapsed();
    let started = std::time::Instant::now();
    let analysis = analyse(
        &session,
        &Transcript::default(),
        &candidates,
        &Options::default(),
    );
    let analysed = started.elapsed();
    println!(
        "sampled in {sampled:?}, analysed in {analysed:?}, {} keyframes",
        analysis.keyframes.len()
    );
    // Sampling is spread over decoding, about 4 ms a frame on a busy machine.
    assert!(analysed < std::time::Duration::from_secs(2));
    assert!(sampled < std::time::Duration::from_secs(15));
}
