//! The text an agent gets: each keyframe's speech broken up by what happened
//! while it was said, so "this part" sits next to the mark drawn as it was
//! said.
//!
//! Ported from Hex cf8a0e942 `crates/capture/src/agent_context.rs` and
//! `sketch.rs` (MIT; see `LICENSE`).

use std::path::Path;

use super::marks::{mark_label, numbered};
use super::said::{TRANSCRIPT, transcript_markdown};
use super::share::DETAILS;
use super::text::{
    CLAUSE_GAP_MS, ends_clause, format_clock, join_words, name, normalized, one_line, quoted,
    shared_reason,
};
use crate::capture::analysis::{
    COALESCE_MS, describe_event, marks_on, pressed, settled_events, times,
};
use crate::capture::model::{
    Annotation, Event, Keyframe, KeyframeReason, Mark, Target, TargetMode, TimedText,
    WindowSnapshot,
};

/// How far back an item moves to the start of the clause being said.
const CLAUSE_BACK_MS: u64 = 3_000;
/// How far forward it moves to that clause's end when the start is too far.
const CLAUSE_FORWARD_MS: u64 = 1_200;
/// How long before a keyframe the action it shows can be, where the analysis
/// did not say which that was.
const CAUSE_LEAD_MS: u64 = 1_500;
/// The same thing done again within this is one line.
const REPEAT_MS: u64 = 3_000;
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

/// `summary.md`, which goes to agents on other machines too, so it names what
/// was sent along and no path on this one. `movie` is what the zip calls it.
pub fn summary_markdown(annotation: &Annotation, movie: Option<&str>) -> String {
    let mut pictures = String::new();
    if !annotation.keyframes.is_empty() {
        let sheet = with_sheet(annotation);
        pictures = open_first(&format!("{sheet}the full-size frames/ in {DETAILS}"));
    }
    if let Some(movie) = movie {
        pictures.push_str(&format!("The recording is {movie} in {DETAILS}.\n"));
    }
    if transcript_markdown(annotation).is_some() {
        pictures.push_str(&format!(
            "What was said, without the marks: {TRANSCRIPT}.\n"
        ));
    }
    summary(annotation, &annotation.id, &pictures, shared_reason)
}

/// The summary for an agent on this machine, which can read the folder.
pub fn local_summary(annotation: &Annotation, dir: &Path) -> String {
    let mut pictures = String::new();
    if !annotation.keyframes.is_empty() {
        let sheet = with_sheet(annotation);
        pictures = open_first(&format!("{sheet}frames/ in that folder"));
    }
    summary(
        annotation,
        &dir.display().to_string(),
        &pictures,
        |reason| reason,
    )
}

fn with_sheet(annotation: &Annotation) -> String {
    match annotation.contact_sheet.as_str() {
        "" => String::new(),
        sheet => format!("{sheet} and "),
    }
}

fn open_first(pictures: &str) -> String {
    format!(
        "Open {pictures} before changing anything: the marks and words only make sense on the \
         images, which can show more than the text does.\n"
    )
}

fn summary(
    annotation: &Annotation,
    place: &str,
    pictures: &str,
    reason_for: impl Fn(&str) -> &str,
) -> String {
    let mut out = format!("[dictator-capture {}", format_clock(annotation.duration_ms));
    for part in [
        &quoted(&name(&annotation.title)),
        &header_target(&annotation.target),
        place,
    ] {
        if !part.is_empty() {
            out.push_str(" · ");
            out.push_str(part);
        }
    }
    out.push_str("]\n");
    out.push_str(pictures);
    if let Some(crop) = &annotation.autocrop {
        out.push_str(&format!("Cropped to: {}\n", one_line(&crop.label, 200)));
    }
    let transcript = &annotation.transcript;
    if let Some(reason) = &transcript.missing {
        let what = if transcript.text.trim().is_empty() {
            "No transcript"
        } else {
            "Incomplete transcript"
        };
        out.push_str(&format!("{what}: {}\n", one_line(reason_for(reason), 400)));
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

/// What a terminal gets: the summary, then where the files are on this machine.
pub fn agent_text(annotation: &Annotation, dir: &Path) -> String {
    let mut out = local_summary(annotation, dir);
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
    if dir.join(TRANSCRIPT).is_file() {
        out.push_str(&format!("What was said: {}\n", path(TRANSCRIPT)));
    }
    // A time inside this capture, so the command works as it stands.
    let example = annotation.keyframes.last().map_or(0, |keyframe| keyframe.t);
    out.push_str(&format!(
        "Look closer with `dictator capture zoom {id} --at {at}` (a time, a phrase that was said, \
         or --mark 2).\n",
        id = annotation.id,
        at = format_clock(example)
    ));
    out
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The app or output recorded and its size. A window's title may be private
/// and stays in annotation.json.
pub fn header_target(target: &Target) -> String {
    let app = target.app.as_deref().map(name).unwrap_or_default();
    let size = format!(
        "{}×{}",
        (target.frame.width * target.scale).round(),
        (target.frame.height * target.scale).round()
    );
    let place = match target.mode {
        TargetMode::Window => size,
        TargetMode::Region => format!("region {size} of {}", name(&target.output)),
        TargetMode::Display => format!("{} {size}", name(&target.output)),
    };
    [app, place]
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
    let actions = actions(annotation);
    let shown = shown_actions(keyframes, &actions);
    let starts = frame_starts(annotation, words.as_deref(), &actions, &shown);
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
    for item in unplaced {
        items[owner(item.t)].push(item);
    }

    // What a keyframe was chosen to show is told there, wherever the time
    // of it falls; repeats are folded only once each has its keyframe.
    let mut happenings: Vec<Vec<Happening>> = Vec::new();
    happenings.resize_with(keyframes.len(), Vec::new);
    for (index, action) in actions.iter().enumerate() {
        let frame = shown
            .iter()
            .position(|shown| *shown == Some(index))
            .unwrap_or_else(|| owner(action.first));
        happenings[frame].push(describe(action, &annotation.windows));
    }
    for change in window_changes(&annotation.windows) {
        happenings[owner(change.t)].push(change);
    }
    for (items, happenings) in items.iter_mut().zip(happenings) {
        items.extend(folded(happenings));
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
            let told = actions
                .iter()
                .any(|action| describe_event(&action.event) == keyframe.event);
            if text.head.is_empty() && text.lines.is_empty() && !told {
                text.head = keyframe.event.clone();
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

/// The action each keyframe was picked to show, each on one keyframe. The
/// analysis records it; keyframes of older captures, and new scenes it found
/// no reason for, are matched by wording and time.
fn shown_actions(keyframes: &[Keyframe], actions: &[Action]) -> Vec<Option<usize>> {
    let mut shown: Vec<Option<usize>> = vec![None; keyframes.len()];
    let mut claim = |index: usize, wanted: &dyn Fn(&Action) -> bool| {
        if shown[index].is_none() {
            shown[index] = (0..actions.len())
                .rev()
                .find(|&action| wanted(&actions[action]) && !shown.contains(&Some(action)));
        }
    };
    let clicks = |keyframe: &Keyframe| keyframe.reason == KeyframeReason::Click;
    // A click and the scene it opened may both name the click.
    for first in [true, false] {
        for (index, keyframe) in keyframes.iter().enumerate() {
            if let Some(t) = keyframe.action_t
                && clicks(keyframe) == first
            {
                claim(index, &|action| action.event.time() == t);
            }
        }
    }
    let unnamed = || {
        keyframes
            .iter()
            .enumerate()
            .filter(|(_, keyframe)| keyframe.action_t.is_none())
    };
    for (index, keyframe) in unnamed().filter(|(_, keyframe)| clicks(keyframe)) {
        claim(index, &|action| {
            action.is_pointer()
                && action.last() <= keyframe.t
                && describe_event(&action.event) == keyframe.event
        });
    }
    for (index, keyframe) in unnamed() {
        let t = keyframe.t;
        let recent = |action: &Action| t.saturating_sub(action.last()) <= CAUSE_LEAD_MS;
        match keyframe.reason {
            KeyframeReason::Click => claim(index, &|action| {
                action.is_pointer() && action.last() <= t && recent(action)
            }),
            KeyframeReason::SceneChange => {
                claim(index, &|action| {
                    matches!(action.event, Event::Keys { .. })
                        && action.first <= t
                        && recent(action)
                });
                claim(index, &|action| {
                    matches!(action.event, Event::AppChange { .. })
                        && action.first <= t + 200
                        && recent(action)
                });
            }
            _ => {}
        }
    }
    shown
}

/// When each keyframe's stretch of the recording starts: its first word, its
/// first mark, what caused it or its own moment, whichever came first. The first
/// frame owns everything before it.
fn frame_starts(
    annotation: &Annotation,
    words: Option<&[Vec<&TimedText>]>,
    actions: &[Action],
    shown: &[Option<usize>],
) -> Vec<u64> {
    let mut starts: Vec<u64> = Vec::with_capacity(annotation.keyframes.len());
    for (index, keyframe) in annotation.keyframes.iter().enumerate() {
        let word = words.and_then(|words| words[index].first().map(|word| word.t0));
        let mark = marks_on(keyframe, &annotation.marks)
            .first()
            .map(|mark| mark.t0);
        let cause = shown[index].map(|action| begun(actions, shown, action));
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

/// When what caused a keyframe began: a shortcut can take several presses in a
/// row, as `Ctrl+K` `Ctrl+S` does.
fn begun(actions: &[Action], shown: &[Option<usize>], cause: usize) -> u64 {
    let is_keys = |action: &Action| matches!(action.event, Event::Keys { .. });
    let pressed = actions[cause].first;
    let mut first = cause;
    while first > 0
        && is_keys(&actions[first])
        && is_keys(&actions[first - 1])
        && pressed.saturating_sub(actions[first - 1].last()) <= CAUSE_LEAD_MS
        && !shown.contains(&Some(first - 1))
    {
        first -= 1;
    }
    actions[first].first
}

/// An event with the ones the analysis joins into it: the clicks of a double
/// click, or the steps of one scroll.
struct Action {
    /// When the first of them happened.
    first: u64,
    event: Event,
    count: usize,
}

impl Action {
    fn is_pointer(&self) -> bool {
        matches!(self.event, Event::Click { .. } | Event::Drag { .. })
    }

    fn last(&self) -> u64 {
        match self.event {
            Event::Drag { t1, .. } | Event::Keys { t1, .. } => t1,
            _ => self.event.time(),
        }
    }
}

/// Everything done, as the analysis settles it. [`settled_events`] says what
/// belongs together but not how many there were, so it is asked pair by pair.
fn actions(annotation: &Annotation) -> Vec<Action> {
    // The overlay holds the pointer while drawing, so a click during a stroke
    // is the stroke itself.
    let drawing = |t: u64| {
        annotation
            .strokes
            .iter()
            .any(|stroke| stroke.t0 <= t + DRAWING_SLACK_MS && t <= stroke.t1 + DRAWING_SLACK_MS)
    };
    let mut events: Vec<&Event> = annotation
        .events
        .iter()
        .filter(|event| {
            !matches!(event, Event::Click { .. } | Event::Drag { .. }) || !drawing(event.time())
        })
        .collect();
    events.sort_by_key(|event| event.time());

    let mut actions: Vec<Action> = Vec::new();
    for event in events {
        let joins = matches!(event, Event::Click { .. } | Event::Scroll { .. });
        let joined = actions
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, action)| event.time() - action.event.time() < COALESCE_MS)
            .filter(|_| joins)
            .find_map(|(index, action)| {
                let mut settled = settled_events(&[action.event.clone(), event.clone()]);
                (settled.len() == 1).then(|| (index, settled.remove(0)))
            });
        let action = match joined {
            Some((index, settled)) => {
                let earlier = actions.remove(index);
                Action {
                    first: earlier.first,
                    event: settled,
                    count: earlier.count + 1,
                }
            }
            None => Action {
                first: event.time(),
                event: event.clone(),
                count: 1,
            },
        };
        actions.push(action);
    }
    actions
}

/// Something that happened, before repeats are folded. Things with the same
/// `what` in quick succession become one line without their `place`.
struct Happening {
    t: u64,
    last: u64,
    what: String,
    place: String,
    count: usize,
    /// Pressed keys, which come with a count of their own.
    keys: bool,
}

impl Happening {
    fn new(t: u64, last: u64, what: String, place: String) -> Self {
        Self {
            t,
            last,
            what,
            place,
            count: 1,
            keys: false,
        }
    }
}

/// Everything that happened besides marks, for a capture without keyframes.
fn events(annotation: &Annotation) -> Vec<Item> {
    folded(
        actions(annotation)
            .iter()
            .map(|action| describe(action, &annotation.windows))
            .chain(window_changes(&annotation.windows))
            .collect(),
    )
}

/// Makes one line of the same thing done again soon after.
fn folded(mut happenings: Vec<Happening>) -> Vec<Item> {
    happenings.sort_by_key(|happening| happening.t);
    let mut folded: Vec<Happening> = Vec::new();
    for next in happenings {
        match folded.last_mut() {
            Some(last)
                if last.what == next.what && next.t.saturating_sub(last.last) < REPEAT_MS =>
            {
                last.last = next.last;
                last.count += next.count;
                last.place.clear();
            }
            _ => folded.push(next),
        }
    }
    folded
        .into_iter()
        .map(|happening| {
            let count = match happening.count {
                1 => String::new(),
                count if happening.keys => times(count),
                count => format!(" ×{count}"),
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

fn describe(action: &Action, windows: &[WindowSnapshot]) -> Happening {
    let (t, last) = (action.first, action.last());
    let text = describe_event(&action.event);
    let (x, y) = match action.event {
        Event::Click { x, y, .. } | Event::Scroll { x, y, .. } => (x, y),
        Event::Drag { x0, y0, .. } => (x0, y0),
        Event::Keys {
            text: ref shown, ..
        } => {
            let Some((keys, count)) = pressed(shown) else {
                return Happening::new(t, last, text, String::new());
            };
            let once = Event::Keys {
                t,
                t1: last,
                text: keys.to_owned(),
            };
            return Happening {
                count,
                keys: true,
                ..Happening::new(t, last, describe_event(&once), String::new())
            };
        }
        // Window titles stay in annotation.json: the window may be outside
        // what was recorded.
        Event::AppChange { ref app, .. } => {
            let what = format!("switched to {}", name(app));
            return Happening::new(t, last, what, String::new());
        }
    };
    // Positions change between repeats of the same thing, so they are kept
    // apart from what was done.
    let (what, place) = match text.split_once(" (") {
        Some((what, place)) => (what, format!(" ({place}")),
        None => (text.as_str(), String::new()),
    };
    let what = match (&action.event, action.count) {
        (Event::Click { .. }, 2) => format!("double-{what}"),
        (Event::Click { .. }, 3) => format!("triple-{what}"),
        (Event::Click { .. }, 4..) => format!("{what} {} times", action.count),
        _ => what.to_owned(),
    };
    let inside = app_at(windows, t, x, y).map_or_else(String::new, |app| format!(" in {app}"));
    Happening::new(t, last, what + &inside, place)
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
    Some(name(&window.app)).filter(|app| !app.is_empty())
}

fn window_changes(snapshots: &[WindowSnapshot]) -> Vec<Happening> {
    let mut out = Vec::new();
    for pair in snapshots.windows(2) {
        let only_in = |a: &WindowSnapshot, b: &WindowSnapshot| -> Vec<String> {
            a.windows
                .iter()
                .filter(|window| !b.windows.iter().any(|other| other.id == window.id))
                .map(|window| name(&window.app))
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
    use super::super::canvas::Canvas;
    use super::super::fixture;
    use super::*;
    use crate::capture::analysis::{Candidates, Options, analyse};
    use crate::capture::model::{Button, Rect, Session, WindowEntry};

    fn bullets(annotation: &Annotation) -> Vec<String> {
        local_summary(annotation, Path::new("/captures/x.capture"))
            .lines()
            .skip_while(|line| !line.starts_with("- "))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn speech_sits_beside_what_was_drawn_and_done_as_it_was_said() {
        let annotation = fixture::annotation();
        let summary = local_summary(&annotation, Path::new("/captures/x.capture"));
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
                "  ✎① 0:02 circled region x 0.81–0.92, y 0.83–0.93 in red “The save button is tiny,”",
                "  ✎② 0:03 drew an arrow from x 0.80, y 0.80 pointing to x 0.84, y 0.17 in blue “move it up here.”",
                "- #2 (0:06)",
                "  · 0:06 clicked in Firefox (x 0.08, y 0.41) “Then billing opens.”",
                "- #3 (0:08)",
                "  · 0:07 pressed Ctrl+K · 0:07 typed “refund” “Search for refund.”",
                "- #4 (0:09)",
                "  ✎ 0:09 pin 1 at x 0.89, y 0.47 in green “This row has the wrong total.”",
                "- #5 (0:11)",
                "  · 0:10 switched to Slack · 0:10 Slack window opened “Dana said so.”",
            ]
        );
    }

    #[test]
    fn the_clipboard_says_where_everything_is() {
        let annotation = fixture::annotation();
        let text = agent_text(&annotation, Path::new("/captures/x.capture"));
        let id = &annotation.id;
        for part in [
            "/contact-sheet.png\n",
            "/frames/frame-01.png to frame-05.png; uncropped in frames-full/\n",
            "/recording.mp4\n",
            &format!("dictator capture zoom {id} --at 0:11`"),
        ] {
            assert!(text.contains(part), "{part:?} is not in:\n{text}");
        }
        assert!(
            !text.contains("MCP") && !text.contains("get_capture"),
            "{text}"
        );
    }

    #[test]
    fn the_summary_that_is_sent_along_names_only_what_is_sent_along() {
        let mut annotation = fixture::annotation();
        let head = |annotation: &Annotation, movie| -> Vec<String> {
            let summary = summary_markdown(annotation, movie);
            assert!(!summary.contains("/captures"), "{summary}");
            let head = summary.lines().take_while(|line| !line.starts_with("- "));
            head.map(str::to_owned).collect()
        };
        let lines = head(&annotation, Some("recording.mp4"));
        let id = &annotation.id;
        assert_eq!(
            lines[0],
            format!("[dictator-capture 0:12 · “Settings review” · DP-1 1600×900 · {id}]")
        );
        assert!(
            lines[1].starts_with(
                "Open contact-sheet.png and the full-size frames/ in details.zip before"
            )
        );
        assert_eq!(
            lines[2..4],
            [
                "The recording is recording.mp4 in details.zip.",
                "What was said, without the marks: transcript.md.",
            ]
        );

        let without_movie = head(&annotation, None).join("\n");
        assert!(!without_movie.contains("recording"), "{without_movie}");
        annotation.keyframes.clear();
        annotation.contact_sheet.clear();
        annotation.transcript = Default::default();
        let bare = head(&annotation, None).join("\n");
        assert_eq!(
            bare.matches(".md").count() + bare.matches(".zip").count(),
            0
        );
    }

    #[test]
    fn why_there_is_no_transcript_is_sent_along_without_a_path() {
        let mut annotation = fixture::annotation();
        let reason = "/home/someone/config.json is not valid JSON: at line 1";
        annotation.transcript.missing = Some(reason.into());
        let shared = [
            summary_markdown(&annotation, None),
            transcript_markdown(&annotation).unwrap(),
        ];
        for text in shared {
            assert!(!text.contains("someone"), "{text}");
            assert!(text.contains("transcription could not start"), "{text}");
        }
        assert!(agent_text(&annotation, Path::new("/x")).contains(reason));
    }

    #[test]
    fn a_window_title_stays_in_the_manifest() {
        let mut annotation = fixture::annotation();
        annotation.target.mode = TargetMode::Window;
        annotation.target.app = Some("Firefox".into());
        annotation.target.window_title = Some("Payroll 2026".into());
        let text = agent_text(&annotation, Path::new("/x"));
        assert!(
            text.starts_with("[dictator-capture 0:12 · “Settings review” · Firefox 1600×900 ·")
        );
        assert!(!text.contains("Payroll"), "{text}");
    }

    #[test]
    fn a_mark_no_keyframe_shows_is_still_named() {
        let mut annotation = fixture::annotation();
        annotation.marks[2].frame = None;
        annotation.keyframes[3].mark_id = None;
        let text = bullets(&annotation).join("\n");
        assert!(text.contains("✎ 0:09 pin 1 at"), "{text}");
        annotation.keyframes.clear();
        let text = local_summary(&annotation, Path::new("/x"));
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
    fn repeats_fold_into_one_line() {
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
                Event::Keys {
                    t: 13_500,
                    t1: 13_900,
                    text: "Ctrl+Z ×2".into(),
                },
                Event::Keys {
                    t: 17_000,
                    t1: 17_300,
                    text: "Escape ×2".into(),
                },
                scroll(20_000, 5.0),
                scroll(20_200, 9.0),
                drag(30_000, 0.21),
                drag(31_000, 0.9),
            ]),
            [
                "· 0:01 double-clicked in Firefox (x 0.50, y 0.50)",
                "· 0:06 right-clicked in Firefox ×2",
                "· 0:12 pressed Ctrl+Z 5 times",
                "· 0:17 pressed Escape twice",
                "· 0:20 scrolled down in Firefox",
                "· 0:30 dragged a little in Firefox (x 0.20, y 0.50 → x 0.21, y 0.50)",
                "· 0:31 dragged right in Firefox (x 0.20, y 0.50 → x 0.90, y 0.50)",
            ]
        );
    }

    fn drag(t: u64, x1: f32) -> Event {
        Event::Drag {
            t,
            t1: t + 500,
            x0: 0.2,
            y0: 0.5,
            x1,
            y1: 0.5,
            button: Button::Left,
        }
    }

    /// The summary of nothing but `events`, on keyframes that each show the
    /// event given, as the analysis words it, or a new scene without one.
    fn told(events: Vec<Event>, keyframes: &[(u64, Option<Event>)]) -> Vec<String> {
        let mut annotation = fixture::annotation();
        annotation.windows.clear();
        annotation.strokes.clear();
        annotation.marks.clear();
        annotation.transcript = Default::default();
        annotation.events = events;
        annotation.keyframes = keyframes
            .iter()
            .enumerate()
            .map(|(index, (t, event))| {
                let mut keyframe = annotation.keyframes[0].clone();
                keyframe.index = index + 1;
                keyframe.t = *t;
                keyframe.file = format!("frames/frame-{:02}.png", index + 1);
                keyframe.said = None;
                keyframe.mark_id = None;
                (keyframe.reason, keyframe.event) = match event {
                    Some(event) => (KeyframeReason::Click, describe_event(event)),
                    None => (KeyframeReason::SceneChange, "scene changed".into()),
                };
                keyframe
            })
            .collect();
        bullets(&annotation)
    }

    #[test]
    fn a_double_click_is_told_once_on_the_keyframe_that_shows_it() {
        let (first, second) = (
            click(7_079, 0.57, Button::Left),
            click(7_190, 0.57, Button::Left),
        );
        let middle = click(5_572, 0.45, Button::Middle);
        assert_eq!(
            told(
                vec![middle.clone(), first, second.clone()],
                &[(5_800, Some(middle)), (7_400, Some(second))],
            ),
            [
                "- #1 (0:05)",
                "  · 0:05 middle-clicked (x 0.45, y 0.50)",
                "- #2 (0:07)",
                "  · 0:07 double-clicked (x 0.57, y 0.50)",
            ]
        );
    }

    #[test]
    fn every_press_of_a_quick_run_is_counted() {
        for (presses, what) in [
            (3, "triple-clicked"),
            (4, "clicked 4 times"),
            (7, "clicked 7 times"),
        ] {
            let run: Vec<Event> = (0..presses)
                .map(|n| click(7_000 + n * 300, 0.5, Button::Left))
                .collect();
            let last = run[run.len() - 1].clone();
            let before = click(2_000, 0.1, Button::Left);
            let events = std::iter::once(before.clone()).chain(run).collect();
            let shown = last.time() + 250;
            assert_eq!(
                told(events, &[(2_250, Some(before)), (shown, Some(last))])[2..],
                [
                    format!("- #2 ({})", format_clock(shown)),
                    format!("  · 0:07 {what} (x 0.50, y 0.50)"),
                ]
            );
        }
    }

    #[test]
    fn a_double_click_split_by_a_keyframe_is_told_once() {
        let (first, second) = (
            click(7_000, 0.5, Button::Left),
            click(7_400, 0.5, Button::Left),
        );
        // A new scene between the presses, and one right after them.
        assert_eq!(
            told(
                vec![first, second.clone()],
                &[
                    (1_000, None),
                    (7_200, None),
                    (7_650, Some(second)),
                    (7_700, None),
                ],
            ),
            [
                "- #1 (0:01) scene changed",
                "- #2 (0:07) scene changed",
                "- #3 (0:07)",
                "  · 0:07 double-clicked (x 0.50, y 0.50)",
                "- #4 (0:07) scene changed",
            ]
        );
    }

    #[test]
    fn a_click_and_the_drag_after_it_are_told_apart() {
        let (press, drag) = (click(3_000, 0.2, Button::Left), drag(3_200, 0.9));
        assert_eq!(
            told(
                vec![press.clone(), drag.clone()],
                &[(3_250, Some(press)), (3_950, Some(drag))],
            ),
            [
                "- #1 (0:03)",
                "  · 0:03 clicked (x 0.20, y 0.50)",
                "- #2 (0:03)",
                "  · 0:03 dragged right (x 0.20, y 0.50 → x 0.90, y 0.50)",
            ]
        );
    }

    #[test]
    fn repeats_shown_on_their_own_keyframes_stay_there() {
        let clicks = [1_000, 2_500, 4_000].map(|t| click(t, 0.5, Button::Left));
        let keyframes = clicks
            .clone()
            .map(|click| (click.time() + 250, Some(click)));
        assert_eq!(
            told(clicks.to_vec(), &keyframes),
            [
                "- #1 (0:01)",
                "  · 0:01 clicked (x 0.50, y 0.50)",
                "- #2 (0:02)",
                "  · 0:02 clicked (x 0.50, y 0.50)",
                "- #3 (0:04)",
                "  · 0:04 clicked (x 0.50, y 0.50)",
            ]
        );
        assert_eq!(
            told(clicks.to_vec(), &[(500, None)])[1..],
            ["  · 0:01 clicked ×3"]
        );
    }

    #[test]
    fn an_action_told_on_one_keyframe_is_not_repeated_by_another() {
        let press = click(3_000, 0.5, Button::Left);
        assert_eq!(
            told(
                vec![press.clone()],
                &[(3_250, Some(press.clone())), (3_600, Some(press))],
            ),
            [
                "- #1 (0:03)",
                "  · 0:03 clicked (x 0.50, y 0.50)",
                "- #2 (0:03)",
            ]
        );
    }

    /// The summary after the real analysis has picked the keyframes. The
    /// screen changes at `changes` and is sampled at `samples`.
    fn picked(events: Vec<Event>, changes: &[u64], samples: &[u64]) -> Vec<String> {
        let mut annotation = fixture::annotation();
        annotation.windows.clear();
        annotation.strokes.clear();
        annotation.transcript = Default::default();
        let session = Session {
            duration_ms: samples[samples.len() - 1] + 200,
            target: annotation.target.clone(),
            events: events.clone(),
            ..Session::default()
        };
        let mut candidates = Candidates::new(&session.target);
        for &t in samples {
            let gray = 60 * changes.iter().filter(|&&change| change <= t).count() as u8;
            candidates.push(&Canvas::solid(320, 180, [gray, gray, gray, 255]).into_frame(t));
        }
        let options = Options {
            autocrop: false,
            ..Options::default()
        };
        let found = analyse(&session, &annotation.transcript, &candidates, &options);
        annotation.events = events;
        annotation.marks = found.marks;
        annotation.keyframes = found.keyframes;
        annotation.autocrop = None;
        bullets(&annotation)
    }

    fn every(step: usize, until: u64) -> Vec<u64> {
        (0..until).step_by(step).collect()
    }

    #[test]
    fn two_like_drags_are_told_on_their_own_keyframes() {
        let like = |t, t1| Event::Drag {
            t,
            t1,
            x0: 0.2,
            y0: 0.5,
            x1: 0.6,
            y1: 0.5,
            button: Button::Left,
        };
        let drag = "dragged right (x 0.20, y 0.50 → x 0.60, y 0.50)";
        assert_eq!(
            picked(
                vec![like(1_000, 1_200), like(1_550, 1_960)],
                &[1_200, 2_000],
                &every(200, 4_000),
            ),
            [
                "- #1 (0:01)".to_owned(),
                format!("  · 0:01 {drag}"),
                "- #2 (0:02)".to_owned(),
                format!("  · 0:01 {drag}"),
            ]
        );
    }

    #[test]
    fn a_shortcut_is_told_on_the_keyframe_of_what_it_opened() {
        let keys = Event::Keys {
            t: 4_900,
            t1: 4_900,
            text: "Ctrl+K".into(),
        };
        assert_eq!(
            picked(
                vec![click(1_000, 0.5, Button::Left), keys],
                &[1_100, 5_000],
                &every(200, 8_000),
            ),
            [
                "- #1 (0:01)",
                "  · 0:01 clicked (x 0.50, y 0.50)",
                "- #2 (0:05)",
                "  · 0:04 pressed Ctrl+K",
            ]
        );
    }

    #[test]
    fn a_shortcut_of_several_presses_is_told_on_one_keyframe() {
        let keys = |t, text: &str| Event::Keys {
            t,
            t1: t,
            text: text.into(),
        };
        let events = vec![
            click(1_000, 0.5, Button::Left),
            keys(2_000, "Ctrl+Z"),
            keys(4_600, "Ctrl+K"),
            keys(4_900, "Ctrl+S"),
        ];
        // A long recording is looked at less often, so its pictures come later.
        for (every_ms, second) in [(200, "- #2 (0:05)"), (1_600, "- #2 (0:06)")] {
            let told = picked(events.clone(), &[1_100, 5_000], &every(every_ms, 12_800));
            let from = told.iter().position(|line| line == second);
            let from = from.unwrap_or_else(|| panic!("{told:?}"));
            assert_eq!(
                told[from - 1..],
                [
                    "  · 0:02 pressed Ctrl+Z",
                    second,
                    "  · 0:04 pressed Ctrl+K",
                    "  · 0:04 pressed Ctrl+S",
                ]
            );
        }
    }

    #[test]
    fn a_click_long_before_its_keyframe_is_still_told_there() {
        assert_eq!(
            picked(
                vec![
                    click(3_300, 0.1, Button::Left),
                    click(16_050, 0.5, Button::Left),
                ],
                &[3_400, 16_100],
                &every(1_600, 24_000),
            ),
            [
                "- #1 (0:04)",
                "  · 0:03 clicked (x 0.10, y 0.50)",
                "- #2 (0:17)",
                "  · 0:16 clicked (x 0.50, y 0.50)",
            ]
        );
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
