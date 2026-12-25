//! The text an agent gets: each keyframe's speech broken up by what happened
//! while it was said, so "this part" sits next to the mark drawn as it was
//! said.
//!
//! Ported from Hex cf8a0e942 `crates/capture/src/agent_context.rs` and
//! `sketch.rs` (MIT; see `LICENSE`).

use std::path::Path;

use super::marks::{mark_label, numbered};
use super::text::{
    CLAUSE_GAP_MS, NAME_CHARS, ends_clause, format_clock, header_value, join_words, normalized,
    one_line, quoted,
};
use crate::capture::model::{
    Annotation, Button, Event, KeyframeReason, Mark, Target, TargetMode, TimedText, WindowSnapshot,
};

/// How far back an item moves to the start of the clause being said.
const CLAUSE_BACK_MS: u64 = 3_000;
/// How far forward it moves to that clause's end when the start is too far.
const CLAUSE_FORWARD_MS: u64 = 1_200;
/// How long before a keyframe the click or app switch it shows can be.
const CAUSE_LEAD_MS: u64 = 1_500;
/// A shorter drag, as a fraction of the capture, says nothing the images don't.
const MIN_DRAG: f32 = 0.15;
/// The same thing done again within this is one line.
const REPEAT_MS: u64 = 3_000;
const DOUBLE_CLICK_MS: u64 = 650;
const DOUBLE_CLICK_REACH: f32 = 0.03;
const SCROLL_PAUSE_MS: u64 = 1_500;
const DRAWING_SLACK_MS: u64 = 50;
/// More windows than this changing at once is a workspace switch.
const WINDOW_BURST: usize = 4;

/// One keyframe's text: `head` goes on its bullet, `lines` under it.
#[derive(Clone, Debug, Default, PartialEq)]
struct FrameText {
    head: String,
    lines: Vec<String>,
}

/// A mark or event placed in the speech.
#[derive(Clone, Debug)]
struct Item {
    t: u64,
    label: String,
    is_mark: bool,
}

impl Item {
    fn mark(mark: &Mark, number: Option<usize>) -> Self {
        Self {
            t: mark.t0,
            label: mark_label(mark, number),
            is_mark: true,
        }
    }
}

/// `summary.md`.
pub fn summary_markdown(annotation: &Annotation, dir: &Path) -> String {
    let mut out = format!("[dictator-capture {}", format_clock(annotation.duration_ms));
    for part in [
        quoted(&header_value(&annotation.title)),
        header_target(&annotation.target),
        dir.display().to_string(),
    ] {
        if !part.is_empty() {
            out.push_str(" · ");
            out.push_str(&part);
        }
    }
    out.push_str("]\n");
    if !annotation.keyframes.is_empty() {
        let sheet = if annotation.contact_sheet.is_empty() {
            String::new()
        } else {
            format!("{} and ", annotation.contact_sheet)
        };
        out.push_str(&format!(
            "Open {sheet}frames/ in that folder before changing anything: the marks and words \
             only make sense on the images, which can show more than the text does.\n"
        ));
    }
    if let Some(crop) = &annotation.autocrop {
        out.push_str(&format!(
            "Cropped to: {}\n",
            one_line(&crop.label, 2 * NAME_CHARS)
        ));
    }
    let transcript = &annotation.transcript;
    if let Some(reason) = &transcript.missing {
        let what = if transcript.text.trim().is_empty() {
            "No transcript"
        } else {
            "Incomplete transcript"
        };
        out.push_str(&format!("{what}: {}\n", one_line(reason, 400)));
    }
    if transcript.estimated {
        out.push_str(
            "Word times are estimated, so words may sit a moment away from what they describe.\n",
        );
    }
    for (keyframe, text) in annotation.keyframes.iter().zip(frame_texts(annotation)) {
        let head = if text.head.is_empty() {
            String::new()
        } else {
            format!(" {}", text.head)
        };
        out.push_str(&format!(
            "- #{} ({}){head}\n",
            keyframe.index,
            format_clock(keyframe.t)
        ));
        for line in text.lines {
            out.push_str(&format!("  {line}\n"));
        }
    }
    if annotation.keyframes.is_empty() {
        let words: Vec<&TimedText> = transcript.words.iter().collect();
        let text = if words.is_empty() {
            unsplit(&transcript.text, &items_without_frames(annotation))
        } else {
            interleave(&words, &items_without_frames(annotation))
        };
        for line in std::iter::once(text.head).chain(text.lines) {
            if !line.is_empty() {
                out.push_str(&format!("{line}\n"));
            }
        }
    }
    out
}

/// What the clipboard gets: the summary, then where to look closer.
pub fn agent_text(annotation: &Annotation, dir: &Path) -> String {
    let mut out = summary_markdown(annotation, dir);
    out.push('\n');
    let path = |name: &str| dir.join(name).display().to_string();
    if !annotation.contact_sheet.is_empty() {
        out.push_str(&format!(
            "Contact sheet, every keyframe in order: {}\n",
            path(&annotation.contact_sheet)
        ));
    }
    if let (Some(first), Some(last)) = (annotation.keyframes.first(), annotation.keyframes.last()) {
        let files = if annotation.keyframes.len() == 1 {
            path(&first.file)
        } else {
            format!("{} to {}", path(&first.file), file_name(&last.file))
        };
        let uncropped = if annotation.keyframes.iter().any(|k| k.crop.is_some()) {
            "; uncropped in frames-full/"
        } else {
            ""
        };
        out.push_str(&format!("Keyframes at full size: {files}{uncropped}\n"));
    }
    if let Some(video) = &annotation.video {
        out.push_str(&format!("Video: {}\n", path(video)));
    }
    out.push_str(&format!(
        "Look closer with `dictator capture zoom {id} --at 0:21` (a time, a phrase that was said, \
         or --mark 2), or the dictator-capture MCP tools get_capture, zoom_capture and \
         get_capture_frames with id {id}.\n",
        id = annotation.id
    ));
    out
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The app and window recorded, or the output and its size.
pub fn header_target(target: &Target) -> String {
    let app = target.app.as_deref().map(header_value).unwrap_or_default();
    let title = target
        .window_title
        .as_deref()
        .map(header_value)
        .filter(|title| *title != app)
        .unwrap_or_default();
    let size = format!(
        "{}×{}",
        (target.frame.width * target.scale).round(),
        (target.frame.height * target.scale).round()
    );
    let place = match target.mode {
        TargetMode::Window => size,
        TargetMode::Region => format!("region {size} of {}", header_value(&target.output)),
        TargetMode::Display => format!("{} {size}", header_value(&target.output)),
    };
    [app, quoted(&title), place]
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn items_without_frames(annotation: &Annotation) -> Vec<Item> {
    let mut items: Vec<Item> = annotation
        .marks
        .iter()
        .map(|mark| Item::mark(mark, None))
        .chain(events(annotation))
        .collect();
    items.sort_by_key(|item| item.t);
    items
}

fn frame_texts(annotation: &Annotation) -> Vec<FrameText> {
    let keyframes = &annotation.keyframes;
    if keyframes.is_empty() {
        return Vec::new();
    }
    let words = frame_words(annotation);
    let starts = frame_starts(annotation, words.as_deref());
    let owner = |t: u64| starts.iter().rposition(|&start| start <= t).unwrap_or(0);

    let mut items: Vec<Vec<Item>> = vec![Vec::new(); keyframes.len()];
    let mut placed: Vec<&str> = Vec::new();
    for (keyframe, items) in keyframes.iter().zip(&mut items) {
        for (mark, number) in numbered(keyframe, &annotation.marks) {
            placed.push(&mark.id);
            items.push(Item::mark(mark, number));
        }
    }
    let unplaced = annotation
        .marks
        .iter()
        .filter(|mark| !placed.contains(&mark.id.as_str()))
        .map(|mark| Item::mark(mark, None));
    for item in unplaced.chain(events(annotation)) {
        items[owner(item.t)].push(item);
    }

    keyframes
        .iter()
        .zip(items)
        .enumerate()
        .map(|(index, (keyframe, mut items))| {
            items.sort_by_key(|item| item.t);
            let mut text = match &words {
                Some(words) => interleave(&words[index], &items),
                None => unsplit(keyframe.said.as_deref().unwrap_or_default(), &items),
            };
            if text.head.is_empty() && text.lines.is_empty() {
                text.head = one_line(&keyframe.event, 200);
            }
            text
        })
        .collect()
}

/// Which timed words each keyframe's `said` was built from: every frame has a
/// run of them, in order. `None` when they don't line up; the speech is then
/// shown whole.
fn frame_words(annotation: &Annotation) -> Option<Vec<Vec<&TimedText>>> {
    let mut words: Vec<&TimedText> = annotation
        .transcript
        .words
        .iter()
        .filter(|word| !word.text.trim().is_empty())
        .collect();
    if words.is_empty() {
        return None;
    }
    words.sort_by_key(|word| word.t0);
    let mut rest = words.into_iter();
    annotation
        .keyframes
        .iter()
        .map(|keyframe| {
            let target = normalized(keyframe.said.as_deref().unwrap_or_default());
            let mut heard = String::new();
            let mut taken = Vec::new();
            while heard.len() < target.len() {
                let word = rest.next()?;
                heard.push_str(&normalized(&word.text));
                taken.push(word);
            }
            (heard == target).then_some(taken)
        })
        .collect()
}

/// When each keyframe's stretch of the recording starts: its first word, its
/// first mark, what caused it or its own moment, whichever came first. The first
/// frame owns everything before it.
fn frame_starts(annotation: &Annotation, words: Option<&[Vec<&TimedText>]>) -> Vec<u64> {
    let mut starts: Vec<u64> = Vec::with_capacity(annotation.keyframes.len());
    for (index, keyframe) in annotation.keyframes.iter().enumerate() {
        let word = words.and_then(|words| words[index].first().map(|word| word.t0));
        let mark = super::marks::marks_on(keyframe, &annotation.marks)
            .first()
            .map(|mark| mark.t0);
        let causes = |event: &&Event| match keyframe.reason {
            KeyframeReason::Click => matches!(event, Event::Click { .. } | Event::Drag { .. }),
            KeyframeReason::SceneChange => matches!(event, Event::AppChange { .. }),
            _ => false,
        };
        let cause = annotation
            .events
            .iter()
            .filter(causes)
            .map(Event::time)
            .filter(|&t| t <= keyframe.t + 200 && keyframe.t.saturating_sub(t) <= CAUSE_LEAD_MS)
            .max();
        let start = [word, mark, cause]
            .into_iter()
            .flatten()
            .fold(keyframe.t, u64::min);
        starts.push(match starts.last() {
            Some(&previous) => start.max(previous),
            None => 0,
        });
    }
    starts
}

/// Something that happened, before repeats are folded. Things with the same
/// `what` in quick succession become one line without their `place`.
struct Happening {
    t: u64,
    last: u64,
    what: String,
    place: String,
    count: usize,
}

impl Happening {
    fn new(t: u64, last: u64, what: String, place: String) -> Self {
        Self {
            t,
            last,
            what,
            place,
            count: 1,
        }
    }
}

fn events(annotation: &Annotation) -> Vec<Item> {
    // The overlay holds the pointer while drawing, so a click during a stroke
    // is the stroke itself.
    let drawing = |t: u64| {
        annotation
            .strokes
            .iter()
            .any(|stroke| stroke.t0 <= t + DRAWING_SLACK_MS && t <= stroke.t1 + DRAWING_SLACK_MS)
    };
    let mut sorted: Vec<Event> = annotation
        .events
        .iter()
        .filter(|event| {
            !matches!(event, Event::Click { .. } | Event::Drag { .. }) || !drawing(event.time())
        })
        .cloned()
        .collect();
    sorted.sort_by_key(Event::time);
    let mut happenings: Vec<Happening> = settled(sorted)
        .iter()
        .filter_map(|(event, clicks)| describe(event, *clicks, &annotation.windows))
        .chain(window_changes(&annotation.windows))
        .collect();
    happenings.sort_by_key(|happening| happening.t);

    let mut folded: Vec<Happening> = Vec::new();
    for next in happenings {
        match folded.last_mut() {
            Some(last)
                if last.what == next.what && next.t.saturating_sub(last.last) < REPEAT_MS =>
            {
                last.last = next.last;
                last.count += 1;
                last.place.clear();
            }
            _ => folded.push(next),
        }
    }
    folded
        .into_iter()
        .map(|happening| {
            let count = if happening.count > 1 {
                format!(" ×{}", happening.count)
            } else {
                String::new()
            };
            Item {
                t: happening.t,
                label: format!(
                    "· {} {}{}{count}",
                    format_clock(happening.t),
                    happening.what,
                    happening.place
                ),
                is_mark: false,
            }
        })
        .collect()
}

/// Joins the clicks of a double click and the steps of one scroll, giving how
/// many clicks each click stands for.
fn settled(events: Vec<Event>) -> Vec<(Event, usize)> {
    let mut out: Vec<(Event, usize)> = Vec::new();
    let mut last_t = 0;
    for event in events {
        let since = event.time().saturating_sub(last_t);
        last_t = event.time();
        match (out.last_mut(), &event) {
            (
                Some((Event::Click { x, y, button, .. }, clicks)),
                Event::Click {
                    x: x1,
                    y: y1,
                    button: button1,
                    ..
                },
            ) if button == button1
                && since <= DOUBLE_CLICK_MS
                && (*x1 - *x).hypot(*y1 - *y) <= DOUBLE_CLICK_REACH =>
            {
                *clicks += 1;
            }
            (
                Some((Event::Scroll { dx, dy, .. }, _)),
                Event::Scroll {
                    dx: dx1, dy: dy1, ..
                },
            ) if since < SCROLL_PAUSE_MS => {
                *dx += dx1;
                *dy += dy1;
            }
            _ => out.push((event, 1)),
        }
    }
    out
}

fn describe(event: &Event, clicks: usize, windows: &[WindowSnapshot]) -> Option<Happening> {
    let at = |x: f32, y: f32| format!(" at x {x:.2}, y {y:.2}");
    let inside = |t: u64, x: f32, y: f32| {
        app_at(windows, t, x, y).map_or_else(String::new, |app| format!(" in {app}"))
    };
    let t = event.time();
    Some(match event {
        Event::Click { x, y, button, .. } => {
            let button = match button {
                Button::Left => "",
                Button::Right => "right-",
                Button::Middle => "middle-",
            };
            let times = match clicks {
                1 => "",
                2 => "double-",
                _ => "triple-",
            };
            Happening::new(
                t,
                t,
                format!("{times}{button}clicked{}", inside(t, *x, *y)),
                at(*x, *y),
            )
        }
        Event::Drag {
            t1, x0, y0, x1, y1, ..
        } => {
            let (dx, dy) = (x1 - x0, y1 - y0);
            if dx.hypot(dy) < MIN_DRAG {
                return None;
            }
            Happening::new(
                t,
                *t1,
                format!("dragged {}{}", direction(dx, dy, 0.04), inside(t, *x0, *y0)),
                format!(" from x {x0:.2}, y {y0:.2} to x {x1:.2}, y {y1:.2}"),
            )
        }
        Event::Scroll { x, y, dx, dy, .. } => Happening::new(
            t,
            t,
            format!("scrolled {}{}", direction(*dx, *dy, 0.0), inside(t, *x, *y)),
            String::new(),
        ),
        Event::Keys { t1, text, .. } => {
            let what = if is_shortcut(text) {
                format!("pressed {}", one_line(text, 200))
            } else {
                format!("typed “{}”", one_line(text, 200))
            };
            Happening::new(t, *t1, what, String::new())
        }
        // Window titles stay in annotation.json: the window may be outside
        // what was recorded.
        Event::AppChange { app, .. } => Happening::new(
            t,
            t,
            format!("switched to {}", one_line(app, NAME_CHARS)),
            String::new(),
        ),
    })
}

/// Whether `text` names keys (`Ctrl+K`, `Esc`, `F5`) rather than being typed.
fn is_shortcut(text: &str) -> bool {
    const MODIFIERS: [&str; 7] = ["ctrl", "alt", "shift", "super", "meta", "altgr", "hyper"];
    const NAMED: [&str; 24] = [
        "enter",
        "return",
        "esc",
        "escape",
        "tab",
        "space",
        "backspace",
        "delete",
        "del",
        "insert",
        "ins",
        "home",
        "end",
        "pageup",
        "pagedown",
        "pgup",
        "pgdn",
        "up",
        "down",
        "left",
        "right",
        "print",
        "menu",
        "capslock",
    ];
    // Keys are written with a capital; "up" in lowercase was typed.
    let named = |token: &str| {
        (token.starts_with(char::is_uppercase) && NAMED.contains(&token.to_lowercase().as_str()))
            || token
                .strip_prefix('F')
                .is_some_and(|n| n.parse::<u8>().is_ok_and(|n| (1..=24).contains(&n)))
            || matches!(token, "←" | "→" | "↑" | "↓" | "⏎" | "⌫" | "⇥" | "␣")
    };
    !text.trim().is_empty()
        && text.split_whitespace().all(|token| {
            let chord = token.split_once('+').is_some_and(|(first, rest)| {
                !rest.is_empty() && MODIFIERS.contains(&first.to_lowercase().as_str())
            });
            let repeat = token
                .strip_prefix('×')
                .is_some_and(|n| n.parse::<u32>().is_ok());
            chord || repeat || named(token)
        })
}

/// The app of the topmost window under a point.
fn app_at(windows: &[WindowSnapshot], t: u64, x: f32, y: f32) -> Option<String> {
    let (x, y) = (f64::from(x), f64::from(y));
    let snapshot = windows.iter().rev().find(|snapshot| snapshot.t <= t)?;
    let window = snapshot.windows.iter().find(|window| {
        let frame = window.frame;
        (frame.x..frame.x + frame.width).contains(&x)
            && (frame.y..frame.y + frame.height).contains(&y)
    })?;
    Some(one_line(&window.app, NAME_CHARS)).filter(|app| !app.is_empty())
}

fn direction(dx: f32, dy: f32, threshold: f32) -> String {
    let across = match dx {
        dx if dx > threshold => "right",
        dx if dx < -threshold => "left",
        _ => "",
    };
    let down = match dy {
        dy if dy > threshold => "down",
        dy if dy < -threshold => "up",
        _ => "",
    };
    let parts = if dx.abs() > 2.0 * dy.abs() {
        ["", across]
    } else if dy.abs() > 2.0 * dx.abs() {
        [down, ""]
    } else {
        [down, across]
    };
    let text = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" and ");
    if text.is_empty() {
        "a little".into()
    } else {
        text
    }
}

fn window_changes(snapshots: &[WindowSnapshot]) -> Vec<Happening> {
    let mut out = Vec::new();
    for pair in snapshots.windows(2) {
        let only_in = |a: &WindowSnapshot, b: &WindowSnapshot| -> Vec<String> {
            a.windows
                .iter()
                .filter(|window| !b.windows.iter().any(|other| other.id == window.id))
                .map(|window| one_line(&window.app, NAME_CHARS))
                .collect()
        };
        let t = pair[1].t;
        let opened = only_in(&pair[1], &pair[0]);
        let closed = only_in(&pair[0], &pair[1]);
        let mut push = |what: String| out.push(Happening::new(t, t, what, String::new()));
        if opened.len() + closed.len() > WINDOW_BURST {
            push(format!(
                "windows changed ({} appeared, {} went away)",
                opened.len(),
                closed.len()
            ));
            continue;
        }
        for app in closed {
            push(format!("{app} window closed"));
        }
        for app in opened {
            push(format!("{app} window opened"));
        }
    }
    out
}

/// Indexes of the words that start a clause.
fn clause_starts(words: &[&TimedText]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut length = 0;
    for (index, word) in words.iter().enumerate() {
        let starts_clause = index == 0 || {
            let previous = words[index - 1];
            ends_clause(&previous.text, length)
                || word.t0.saturating_sub(previous.t1) >= CLAUSE_GAP_MS
        };
        if starts_clause {
            starts.push(index);
            length = 0;
        }
        length += 1;
    }
    starts
}

/// Where the words split for something at `t`: at the start of the clause
/// being said if that is near, else at its end if that is, else at `t`.
fn split_point(t: u64, words: &[&TimedText], clauses: &[usize]) -> u64 {
    let Some(next) = words.iter().position(|word| word.t0 >= t) else {
        return t;
    };
    if clauses.contains(&next) {
        return t;
    }
    let start = clauses
        .iter()
        .rev()
        .find(|&&clause| clause < next)
        .map_or(0, |&clause| clause);
    if t.saturating_sub(words[start].t0) <= CLAUSE_BACK_MS {
        return words[start].t0;
    }
    let end = clauses
        .iter()
        .find(|&&clause| clause > next)
        .map_or(words.len(), |&clause| clause);
    let done = words[end - 1].t1;
    if done.saturating_sub(t) <= CLAUSE_FORWARD_MS {
        words.get(end).map_or(done + 1, |word| word.t0)
    } else {
        t
    }
}

/// Speech before the first item goes on the bullet. Each mark, or run of
/// events with nothing said between them, starts a line, followed by the
/// words said until the next one.
fn interleave(words: &[&TimedText], items: &[Item]) -> FrameText {
    let clauses = clause_starts(words);
    let mut splits: Vec<u64> = items
        .iter()
        .map(|item| split_point(item.t, words, &clauses))
        .collect();
    for index in 1..splits.len() {
        splits[index] = splits[index].max(splits[index - 1]);
    }
    let said = |from: Option<u64>, to: Option<u64>| {
        quoted(&join_words(words.iter().copied().filter(|word| {
            from.is_none_or(|from| word.t0 >= from) && to.is_none_or(|to| word.t0 < to)
        })))
    };
    let head = said(None, splits.first().copied());
    let mut lines: Vec<String> = Vec::new();
    let mut open: Option<String> = None;
    for (index, item) in items.iter().enumerate() {
        let line = match open.take() {
            Some(line) if !item.is_mark => format!("{line} {}", item.label),
            previous => {
                lines.extend(previous);
                item.label.clone()
            }
        };
        let said = said(Some(splits[index]), splits.get(index + 1).copied());
        match (said.is_empty(), item.is_mark) {
            (true, false) => open = Some(line),
            (true, true) => lines.push(line),
            (false, _) => lines.push(format!("{line} {said}")),
        }
    }
    lines.extend(open);
    FrameText { head, lines }
}

/// Without word times the speech stays whole and the items follow it.
fn unsplit(said: &str, items: &[Item]) -> FrameText {
    FrameText {
        head: quoted(said),
        lines: items.iter().map(|item| item.label.clone()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture;
    use super::*;
    use crate::capture::model::{Rect, WindowEntry};

    fn bullets(annotation: &Annotation) -> Vec<String> {
        summary_markdown(annotation, Path::new("/captures/x.capture"))
            .lines()
            .skip_while(|line| !line.starts_with("- "))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn speech_sits_beside_what_was_drawn_and_done_as_it_was_said() {
        let annotation = fixture::annotation();
        let summary = summary_markdown(&annotation, Path::new("/captures/x.capture"));
        assert_eq!(
            summary.lines().next(),
            Some(
                "[dictator-capture 0:12 · “Settings review” · DP-1 1600×900 · /captures/x.capture]"
            )
        );
        assert!(summary.contains("Open contact-sheet.png and frames/"));
        assert!(summary.contains("Cropped to: the activity in Firefox"));
        assert_eq!(
            bullets(&annotation),
            [
                "- #1 (0:03) “Okay, settings page.”",
                "  ✎① 0:02 red circle around x 0.81–0.92, y 0.83–0.93 “The save button is tiny,”",
                "  ✎② 0:03 blue arrow from x 0.80, y 0.80 to x 0.84, y 0.17 “move it up here.”",
                "- #2 (0:06)",
                "  · 0:06 clicked in Firefox at x 0.08, y 0.41 “Then billing opens.”",
                "- #3 (0:08)",
                "  · 0:07 pressed Ctrl+K · 0:07 typed “refund” “Search for refund.”",
                "- #4 (0:09)",
                "  ✎ 0:09 green pin 1 at (x 0.89, y 0.47) “This row has the wrong total.”",
                "- #5 (0:11)",
                "  · 0:10 switched to Slack · 0:10 Slack window opened “Dana said so.”",
            ]
        );
    }

    #[test]
    fn the_clipboard_says_where_everything_is() {
        let text = fixture::clipboard();
        let id = fixture::annotation().id;
        for part in [
            "/contact-sheet.png\n",
            "/frames/frame-01.png to frame-05.png; uncropped in frames-full/\n",
            "/recording.mp4\n",
            &format!("dictator capture zoom {id} --at 0:21"),
            "MCP tools get_capture, zoom_capture and get_capture_frames",
        ] {
            assert!(text.contains(part), "{part:?} is not in:\n{text}");
        }
    }

    #[test]
    fn a_mark_no_keyframe_shows_is_still_named() {
        let mut annotation = fixture::annotation();
        annotation.marks[2].frame = None;
        annotation.keyframes[3].mark_id = None;
        let text = bullets(&annotation).join("\n");
        assert!(text.contains("✎ 0:09 green pin 1"), "{text}");
        annotation.keyframes.clear();
        let text = summary_markdown(&annotation, Path::new("/x"));
        assert_eq!(text.matches('✎').count(), 3, "{text}");
        assert!(text.contains("“move it up here.”"), "{text}");
    }

    #[test]
    fn speech_that_does_not_line_up_stays_whole() {
        let mut annotation = fixture::annotation();
        annotation.keyframes[0].said = Some("Something else entirely.".into());
        assert_eq!(
            bullets(&annotation)[0],
            "- #1 (0:03) “Something else entirely.”"
        );
    }

    fn lines(events: Vec<Event>) -> Vec<String> {
        let mut annotation = fixture::annotation();
        annotation.windows.truncate(1);
        annotation.strokes = vec![annotation.strokes[1].clone()];
        annotation.events = events;
        super::events(&annotation)
            .into_iter()
            .map(|item| item.label)
            .collect()
    }

    fn click(t: u64, x: f32, button: Button) -> Event {
        Event::Click {
            t,
            x,
            y: 0.5,
            button,
        }
    }

    #[test]
    fn repeats_and_jitter_fold_into_one_line() {
        let key = |t| Event::Keys {
            t,
            t1: t,
            text: "Ctrl+Z".into(),
        };
        let scroll = |t, dy| Event::Scroll {
            t,
            x: 0.5,
            y: 0.5,
            dx: 0.0,
            dy,
        };
        let drag = |t, x1| Event::Drag {
            t,
            t1: t + 200,
            x0: 0.2,
            y0: 0.5,
            x1,
            y1: 0.5,
            button: Button::Left,
        };
        assert_eq!(
            lines(vec![
                click(1_000, 0.5, Button::Left),
                click(1_300, 0.5, Button::Left),
                click(3_300, 0.8, Button::Left),
                click(6_000, 0.1, Button::Right),
                click(7_500, 0.9, Button::Right),
                key(12_000),
                key(12_400),
                key(13_000),
                scroll(20_000, 5.0),
                scroll(20_200, 9.0),
                drag(30_000, 0.21),
                drag(31_000, 0.9),
            ]),
            [
                "· 0:01 double-clicked in Firefox at x 0.50, y 0.50",
                "· 0:06 right-clicked in Firefox ×2",
                "· 0:12 pressed Ctrl+Z ×3",
                "· 0:20 scrolled down in Firefox",
                "· 0:31 dragged right in Firefox from x 0.20, y 0.50 to x 0.90, y 0.50",
            ]
        );
    }

    #[test]
    fn typed_text_is_not_mistaken_for_a_shortcut() {
        for text in [
            "Ctrl+K",
            "Super+Shift+4",
            "Esc",
            "F5",
            "Ctrl+K Ctrl+C",
            "Tab ×3",
            "Ctrl++",
        ] {
            assert!(is_shortcut(text), "{text}");
        }
        for text in ["refund", "a+b", "up", "Home page", "F99", "", "alt text"] {
            assert!(!is_shortcut(text), "{text}");
        }
    }

    #[test]
    fn a_workspace_switch_is_one_line() {
        let window = |id: u64| WindowEntry {
            id,
            app: format!("app{id}"),
            title: String::new(),
            frame: Rect::default(),
            floating: false,
            focused: false,
        };
        let snapshot = |t, ids: std::ops::Range<u64>| WindowSnapshot {
            t,
            windows: ids.map(window).collect(),
        };
        let changes = |a, b| -> Vec<String> {
            window_changes(&[snapshot(0, a), snapshot(1, b)])
                .into_iter()
                .map(|change| change.what)
                .collect()
        };
        assert_eq!(
            changes(0..3, 3..6),
            ["windows changed (3 appeared, 3 went away)"]
        );
        assert_eq!(
            changes(0..2, 1..3),
            ["app0 window closed", "app2 window opened"]
        );
    }
}
