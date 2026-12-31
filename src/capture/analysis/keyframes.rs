// Ported from Hex `crates/capture/src/keyframes.rs`, revision cf8a0e942 (MIT; see `LICENSE`).
//! Which moments of a recording to keep, and what was said at each.
//!
//! Hex draws ink on its keyframes afterwards, so one frame can hold every mark
//! made on a screen. Here ink is in the video and fades, so a mark's keyframe
//! is timed by its ink, and marks share one only when some moment shows them all.

use super::candidates::{Candidates, Grid, THUMB_HEIGHT, THUMB_WIDTH};
use super::ink::{self, Drawn, Mask, Overlay};
use super::sketch::{describe_event, describe_mark, settled_events};
use crate::capture::model::{Event, Keyframe, KeyframeReason, Mark, Transcript};

const BASE_KEYFRAMES: usize = 6;
pub const MAX_KEYFRAMES: usize = 12;
const FRAME_GAP_MS: u64 = 750;

/// Keyframes a recording of this length may use: `BASE_KEYFRAMES` up to 40 s, then one more per
/// 20 s, up to `MAX_KEYFRAMES` at 2:20. Marks may exceed it.
pub fn keyframe_budget(duration_ms: u64) -> usize {
    (BASE_KEYFRAMES + duration_ms.saturating_sub(20_000) as usize / 20_000).min(MAX_KEYFRAMES)
}

/// How far two thumbnails differ, from 0 to 1, without the cells either mask covers.
///
/// Combines global luma diff with localized `8×6`-block diff (using the 4th-highest block
/// so a moving cursor straddling up to a 2×2 block corner in a small region capture never
/// false-triggers, while real UI transitions across ≥4 blocks register cleanly).
fn scene_transition_diff(a: &Thumbnail, b: &Thumbnail) -> f32 {
    const COLS: usize = 8;
    const ROWS: usize = 6;
    const BW: usize = THUMB_WIDTH / COLS;
    const BH: usize = THUMB_HEIGHT / ROWS;
    let covered = |i: usize| {
        a.mask.as_ref().is_some_and(|m| m.covered[i])
            || b.mask.as_ref().is_some_and(|m| m.covered[i])
    };
    let mut top = [0.0_f32; 4];
    let (mut total, mut seen) = (0_u32, 0_u32);
    for by in 0..ROWS {
        for bx in 0..COLS {
            let (mut sum, mut count) = (0_u32, 0_u32);
            for y in (by * BH)..((by + 1) * BH) {
                for x in (bx * BW)..((bx + 1) * BW) {
                    let i = y * THUMB_WIDTH + x;
                    if !covered(i) {
                        sum += u32::from(a.pixels[i].abs_diff(b.pixels[i]));
                        count += 1;
                    }
                }
            }
            total += sum;
            seen += count;
            // A few cells between strokes say little about their block.
            if count as usize * 4 < BW * BH {
                continue;
            }
            let block = sum as f32 / count as f32 / 255.0;
            if block > top[3] {
                top[3] = block;
                top.sort_by(|x, y| y.total_cmp(x));
            }
        }
    }
    let global = total as f32 / seen.max(1) as f32 / 255.0;
    global.max((top[3] * 1.4).clamp(0.0, 1.0))
}

struct Thumbnail<'a> {
    pixels: &'a [u8],
    mask: Option<Mask>,
}

/// The share of cells inside `rect` (normalized `[x0, y0, x1, y1]`) whose luma changed, of those
/// the overlay leaves visible.
fn region_diff(a: &Grid, b: &Grid, rect: [f32; 4], overlay: Option<&Mask>) -> f32 {
    if (a.columns, a.rows) != (b.columns, b.rows) || a.cells.is_empty() {
        return 1.0;
    }
    let span = |lo: f32, hi: f32, n: usize| {
        let lo = ((lo * n as f32) as usize).min(n - 1);
        lo..((hi * n as f32).ceil() as usize).clamp(lo + 1, n)
    };
    let columns = span(rect[0], rect[2], a.columns);
    let (mut changed, mut total) = (0_u32, 0_u32);
    for y in span(rect[1], rect[3], a.rows) {
        for i in columns.clone().map(|x| y * a.columns + x) {
            if overlay.is_none_or(|mask| !mask.covered[i]) {
                total += 1;
                changed += u32::from(a.cells[i].abs_diff(b.cells[i]) > CELL_CHANGE);
            }
        }
    }
    changed as f32 / total.max(1) as f32
}

/// A keyframe and the sample nearest to it.
#[derive(Clone, Debug)]
pub(super) struct Selected {
    pub keyframe: Keyframe,
    pub screen: usize,
    /// The click or drag that called for it.
    pub action: Option<Event>,
}

struct Candidate {
    /// The moment to keep. Marks have exact ones; the rest are samples.
    t: u64,
    screen: usize,
    span: (u64, u64),
    score: f32,
    reason: KeyframeReason,
    marks: Vec<usize>,
    event: String,
    action: Option<Event>,
    /// The time of the event it shows, which for a new scene is what led to it.
    cause: Option<u64>,
    /// A spoken cue that found the change it points at.
    snapped: bool,
}

impl Candidate {
    fn anchor(&self) -> u64 {
        self.span.0.min(self.t)
    }
}

/// Speech that starts a new thought: after clause punctuation, a pause, or a recognizer segment.
const CLAUSE_GAP_MS: u64 = 1_500;
/// A spoken cue only cuts a keyframe if its image differs from every keyframe already chosen.
const CUE_NOVELTY: f32 = 0.03;
/// How long before a change of scene the key press or app switch behind it can be.
const CAUSE_LEAD_MS: u64 = 1_500;
/// A difference this big between two samples is a transition.
const TRANSITION: f32 = 0.08;
/// Two samples closer than this show the same view, apart from video noise.
const NOISE: f32 = 0.004;
/// Marks share a keyframe while the screen around their ink (`INK_CONTEXT` beyond it, as a
/// fraction of the frame) differs from the latest one's by less than this.
const SAME_SCREEN: f32 = 0.05;
const INK_CONTEXT: f32 = 0.08;
const CELL_CHANGE: u8 = 10;
/// A keyframe holds at most this much ink, drawn over at most this long, unless the budget is
/// short, so it stays legible and its words stay near its ink.
const GROUP_STROKES: usize = 12;
const GROUP_MS: u64 = 20_000;
/// A keyframe owns too much when its stretch holds more words or time than this; a frame from
/// inside the stretch is added if the screen changed there.
const COVERAGE_WORDS: f32 = 100.0;
const COVERAGE_MS: f32 = 35_000.0;

/// What keyframes are chosen from.
pub(super) struct Recording<'a> {
    pub candidates: &'a Candidates,
    pub overlay: &'a Overlay<'a>,
    pub transcript: &'a Transcript,
    pub duration_ms: u64,
}

impl Recording<'_> {
    fn time(&self, screen: usize) -> u64 {
        self.candidates.screens[screen].t
    }

    fn nearest(&self, t: u64) -> usize {
        let screens = &self.candidates.screens;
        let after = screens.partition_point(|screen| screen.t < t);
        if after == 0 {
            return 0;
        }
        if after == screens.len()
            || screens[after].t.abs_diff(t) >= screens[after - 1].t.abs_diff(t)
        {
            return after - 1;
        }
        after
    }

    fn end(&self) -> u64 {
        let last = self.candidates.screens.last().map_or(0, |screen| screen.t);
        self.duration_ms.max(last)
    }

    fn strokes_of(&self, marks: &[Mark], group: &[usize]) -> Vec<Drawn<'_>> {
        group
            .iter()
            .flat_map(|&i| &marks[i].strokes)
            .filter_map(|&j| self.overlay.strokes.get(j).copied())
            .collect()
    }

    /// When to look at a group of marks.
    fn view_time(&self, marks: &[Mark], group: &[usize]) -> u64 {
        let strokes = self.strokes_of(marks, group);
        let t = match ink::fully_shown(&strokes) {
            Some(span) => ink::settled_in(span),
            None => ink::best_moment(&strokes, self.overlay.size),
        };
        t.min(self.end())
    }

    /// Whether some moment shows all the ink of these marks, the last of it settled.
    fn shown_together(&self, marks: &[Mark], group: &[usize]) -> bool {
        ink::fully_shown(&self.strokes_of(marks, group))
            .is_some_and(|(from, until)| from + ink::SETTLE_MS <= until)
    }

    /// Marks in drawing order, grouped while one moment shows them all on the same screen with no
    /// click or drag (`actions`, sorted times) between them; then neighbouring groups that still
    /// share a moment and a screen merge until they fit `budget`, those with the least ink first.
    /// The budget is soft: showing each mark's ink takes precedence.
    fn group_marks(&self, marks: &[Mark], actions: &[u64], budget: usize) -> Vec<Vec<usize>> {
        let at: Vec<usize> = (0..marks.len())
            .map(|i| self.nearest(self.view_time(marks, &[i])))
            .collect();
        let ink = |group: &[usize]| group.iter().map(|&i| marks[i].strokes.len()).sum::<usize>();
        // Whether the screen around each mark's ink, as it was drawn, is still there for the last.
        let same_screen = |group: &[usize]| {
            let last = &self.candidates.screens[at[group[group.len() - 1]]];
            group.iter().all(|&j| {
                let own = &self.candidates.screens[at[j]];
                if own.t == last.t {
                    return true;
                }
                let [x0, y0, x1, y1] = marks[j].box_norm;
                let around = [
                    (x0 - INK_CONTEXT).max(0.0),
                    (y0 - INK_CONTEXT).max(0.0),
                    (x1 + INK_CONTEXT).min(1.0),
                    (y1 + INK_CONTEXT).min(1.0),
                ];
                let mask = self
                    .overlay
                    .mask(&[own.t, last.t], own.grid.columns, own.grid.rows);
                region_diff(&own.grid, &last.grid, around, mask.as_ref()) < SAME_SCREEN
            })
        };
        let fits = |group: &[usize]| self.shown_together(marks, group) && same_screen(group);
        let mut order: Vec<usize> = (0..marks.len()).collect();
        order.sort_by_key(|&i| marks[i].t1);
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for i in order {
            let acted = |j: usize| {
                actions.partition_point(|&t| t <= marks[j].t1)
                    < actions.partition_point(|&t| t < marks[i].t0)
            };
            if let Some(group) = groups.last_mut()
                && ink(group) + marks[i].strokes.len() <= GROUP_STROKES
                && marks[i].t1.saturating_sub(marks[group[0]].t0) <= GROUP_MS
                && !acted(group[group.len() - 1])
            {
                group.push(i);
                if fits(group) {
                    continue;
                }
                group.pop();
            }
            groups.push(vec![i]);
        }
        while groups.len() > budget {
            let Some(k) = (1..groups.len())
                .filter_map(|k| {
                    let merged = [&groups[k - 1][..], &groups[k]].concat();
                    fits(&merged).then(|| (ink(&merged), k))
                })
                .min()
                .map(|(_, k)| k)
            else {
                break;
            };
            let later = groups.remove(k);
            groups[k - 1].extend(later);
        }
        groups
    }
}

const SENTENCE_END: [char; 10] = ['.', '!', '?', ';', ':', '。', '！', '？', '；', '：'];

/// Words that point at the screen. The strong ones are deliberate cues ("now", "look");
/// the rest are just as often filler ("I see why", "here and there", "that's weird"), so they
/// rank with ordinary scene changes and only break ties when they coincide with one.
/// Every language's cues match at once, whatever the dictation language, so auto-detected and
/// mixed speech work too.
fn spoken_cue(word: &str) -> Option<(&'static str, f32, bool)> {
    let word = word
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase()
        // Turkish İ lowercases to i + a combining dot; drop the dot so "İşte" matches "işte".
        .replace('\u{307}', "");
    SPOKEN_CUES.iter().copied().find(|(cue, _, _)| *cue == word)
}

const SPOKEN_CUES: &[(&str, f32, bool)] = &[
    // English
    ("now", 58.0, true),
    ("here", 56.0, true),
    ("look", 58.0, true),
    ("watch", 58.0, true),
    ("see", 44.0, false),
    ("there", 44.0, false),
    ("this", 44.0, false),
    ("these", 44.0, false),
    ("that", 42.0, false),
    ("those", 42.0, false),
    // Spanish
    ("ahora", 58.0, true),
    ("aquí", 56.0, true),
    ("aqui", 56.0, true),
    ("mira", 58.0, true),
    ("mire", 58.0, true),
    ("miren", 58.0, true),
    ("fíjate", 58.0, true),
    ("fijate", 58.0, true),
    ("esto", 44.0, false),
    ("esta", 44.0, false),
    ("está", 44.0, false),
    ("este", 44.0, false),
    ("estos", 44.0, false),
    ("estas", 44.0, false),
    ("eso", 42.0, false),
    ("esa", 42.0, false),
    ("ese", 42.0, false),
    ("ahí", 44.0, false),
    ("allí", 44.0, false),
    ("ves", 44.0, false),
    // French
    ("maintenant", 58.0, true),
    ("ici", 56.0, true),
    ("regarde", 58.0, true),
    ("regardez", 58.0, true),
    ("voilà", 58.0, true),
    ("voila", 58.0, true),
    ("voici", 56.0, true),
    ("ceci", 44.0, false),
    ("cela", 42.0, false),
    ("ça", 42.0, false),
    ("là", 44.0, false),
    ("vois", 44.0, false),
    // German
    ("jetzt", 58.0, true),
    // Also French for "yesterday", so it only counts as a weak cue.
    ("hier", 44.0, false),
    ("schau", 58.0, true),
    ("schauen", 58.0, true),
    ("guck", 58.0, true),
    ("guckt", 58.0, true),
    ("dies", 44.0, false),
    ("diese", 44.0, false),
    ("dieses", 44.0, false),
    ("dieser", 44.0, false),
    ("dort", 44.0, false),
    ("siehst", 44.0, false),
    // Portuguese
    ("agora", 58.0, true),
    ("olha", 58.0, true),
    ("olhe", 58.0, true),
    ("veja", 58.0, true),
    ("isto", 44.0, false),
    ("isso", 42.0, false),
    ("aí", 44.0, false),
    ("ali", 44.0, false),
    ("vê", 44.0, false),
    // Italian
    ("ora", 58.0, true),
    ("adesso", 58.0, true),
    // Also French for "who", so it only counts as a weak cue.
    ("qui", 44.0, false),
    ("qua", 56.0, true),
    ("guarda", 58.0, true),
    ("guardate", 58.0, true),
    ("ecco", 58.0, true),
    ("questo", 44.0, false),
    ("questa", 44.0, false),
    ("questi", 44.0, false),
    ("quello", 42.0, false),
    ("quella", 42.0, false),
    ("vedi", 44.0, false),
    // Turkish: exact words, so the common inflected forms are listed.
    ("şimdi", 58.0, true),
    ("bak", 58.0, true),
    ("bakın", 58.0, true),
    ("bakalım", 58.0, true),
    ("işte", 58.0, true),
    ("dikkat", 58.0, true),
    ("burada", 56.0, true),
    ("burası", 56.0, true),
    ("buraya", 56.0, true),
    ("bu", 44.0, false),
    ("bunu", 44.0, false),
    ("burayı", 44.0, false),
    ("orada", 44.0, false),
    ("şurada", 44.0, false),
    ("şurası", 44.0, false),
    ("şu", 42.0, false),
    ("şunu", 42.0, false),
];

fn ends_clause(text: &str, clause_words: usize) -> bool {
    let trimmed = text.trim_end_matches(['"', '\'', '”', '’', ')', ']']);
    trimmed.ends_with(SENTENCE_END) || (clause_words >= 3 && trimmed.ends_with(','))
}

fn word_count(text: &str) -> usize {
    text.split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .count()
        .max(1)
}

/// The words that belong to keyframes at `times`, or `None` for one without any.
///
/// Each keyframe's text runs from the start of the clause in progress at its anchor (when its
/// action began, or the cue word; its own time where `anchors` has none) until the next
/// keyframe's start, so the transcript is partitioned in order with nothing repeated or dropped.
/// Speech before the first keyframe belongs to it.
pub fn said_per_keyframe(
    times: &[u64],
    anchors: &[u64],
    transcript: &Transcript,
) -> Vec<Option<String>> {
    if times.is_empty() {
        return Vec::new();
    }
    let mut units: Vec<(u64, u64, &str)> = if transcript.words.is_empty() {
        transcript
            .segments
            .iter()
            .map(|s| (s.t0, s.t1, s.text.as_str()))
            .collect()
    } else {
        transcript
            .words
            .iter()
            .map(|w| (w.t0, w.t1, w.text.as_str()))
            .collect()
    };
    units.retain(|unit| !unit.2.trim().is_empty());
    units.sort_by_key(|unit| unit.0);

    let mut clauses: Vec<(u64, u64)> = Vec::new();
    let mut previous: Option<(u64, &str)> = None;
    let mut clause_words = 0_usize;
    for &(t0, t1, text) in &units {
        let segment_start = transcript.segments.iter().any(|s| s.t0.abs_diff(t0) <= 20);
        let new_clause = previous.is_none_or(|(end, prev)| {
            ends_clause(prev, clause_words)
                || t0.saturating_sub(end) >= CLAUSE_GAP_MS
                || segment_start
        });
        match clauses.last_mut() {
            Some(clause) if !new_clause => {
                clause.1 = clause.1.max(t1);
                clause_words += word_count(text);
            }
            _ => {
                clauses.push((t0, t1));
                clause_words = word_count(text);
            }
        }
        previous = Some((t1, text));
    }
    let clause_start = |anchor: u64| {
        clauses
            .iter()
            .find(|(t0, t1)| *t0 <= anchor && anchor <= *t1)
            .map_or(anchor, |clause| clause.0)
    };
    let mut starts: Vec<u64> = Vec::with_capacity(times.len());
    for (i, &t) in times.iter().enumerate() {
        let anchor = anchors.get(i).copied().unwrap_or(t);
        let mut start = clause_start(anchor);
        if let Some(&prev) = starts.last()
            && start <= prev
        {
            // Two keyframes in one clause: the later one takes the words from its own moment.
            start = anchor.max(prev + 1);
        }
        starts.push(start);
    }

    let mut text = vec![String::new(); times.len()];
    for (t0, _, unit) in units {
        let unit = unit.trim();
        let mut index = starts
            .iter()
            .rposition(|&start| start <= t0.saturating_add(50))
            .unwrap_or(0);
        // ASR words normally include their punctuation; separate punctuation tokens
        // and contractions should still produce natural text. A word that merely
        // starts with a mark ('Save', .env, :hover) is a word of its own.
        let attached = closes_previous_word(unit);
        // A separate punctuation token at a keyframe's start ends the one before.
        if attached && text[index].is_empty() && index > 0 {
            index -= 1;
        }
        let open = text[index].ends_with(['(', '[', '“']);
        if !text[index].is_empty() && !attached && !open {
            text[index].push(' ');
        }
        text[index].push_str(unit);
    }
    // Some transcribers supply full text without timings.
    if text.iter().all(String::is_empty) && !transcript.text.trim().is_empty() {
        text[0] = transcript.text.trim().to_owned();
    }
    text.into_iter()
        .map(|text| if text.is_empty() { None } else { Some(text) })
        .collect()
}

/// Whether a transcript unit joins the text before it without a space: a
/// standalone punctuation token or a split contraction suffix such as `'s`.
fn closes_previous_word(unit: &str) -> bool {
    if !unit.contains(char::is_alphanumeric) {
        return unit.starts_with(SENTENCE_END)
            || unit.starts_with([',', '、', '’', '\'', ')', ']', '”']);
    }
    let suffix = unit
        .trim_end_matches(SENTENCE_END)
        .trim_end_matches(',')
        .strip_prefix(['’', '\''])
        .map(str::to_ascii_lowercase);
    matches!(
        suffix.as_deref(),
        Some("s" | "d" | "m" | "t" | "ve" | "re" | "ll")
    )
}

/// Selects representative moments and sets each mark's `frame`. `max_keyframes` is a soft limit
/// (see `keyframe_budget`): every mark keeps a keyframe that shows it even past it. Zero asks for
/// none. `events` are the ones that may call for a keyframe.
pub(super) fn select_keyframes(
    recording: &Recording,
    marks: &mut [Mark],
    events: &[Event],
    max_keyframes: usize,
) -> Vec<Selected> {
    for mark in marks.iter_mut() {
        mark.frame = None;
    }
    let screens = &recording.candidates.screens;
    if screens.is_empty() || max_keyframes == 0 {
        return Vec::new();
    }
    let thumbnails: Vec<Thumbnail> = screens
        .iter()
        .map(|screen| Thumbnail {
            pixels: &screen.thumbnail,
            mask: recording
                .overlay
                .mask(&[screen.t], THUMB_WIDTH, THUMB_HEIGHT),
        })
        .collect();
    let differ = |a: usize, b: usize| scene_transition_diff(&thumbnails[a], &thumbnails[b]);
    let settled = settled_events(events);
    let actions: Vec<u64> = settled
        .iter()
        .filter(|event| matches!(event, Event::Click { .. } | Event::Drag { .. }))
        .map(Event::time)
        .collect();
    let deltas: Vec<f32> = (1..screens.len()).map(|i| differ(i - 1, i)).collect();
    // Leave a third of the ordinary budget for navigation, compressing redundant ink first.
    let navigation_slots = if !actions.is_empty() || deltas.iter().any(|&d| d > TRANSITION) {
        max_keyframes.div_ceil(3)
    } else {
        0
    };
    // Ink fading over a later moment would point at something it wasn't drawn on, so other
    // keyframes wait for it to go if the screen stays the same until then.
    let clear_of_ink = |screen: usize| {
        let t = screens[screen].t;
        let last = t + recording.overlay.ink_stays_ms() + 2 * ink::SETTLE_MS;
        (screen..screens.len())
            .take_while(|&i| screens[i].t <= last && differ(screen, i) < CUE_NOVELTY)
            .find(|&i| recording.overlay.is_clear_of_ink(screens[i].t))
            .unwrap_or(screen)
    };
    let sample = |screen: usize, span, score, reason, event| {
        let screen = clear_of_ink(screen);
        Candidate {
            t: screens[screen].t,
            screen,
            span,
            score,
            reason,
            marks: Vec::new(),
            event,
            action: None,
            cause: None,
            snapped: false,
        }
    };
    let scene = |screen: usize, span, diff: f32| {
        let reason = KeyframeReason::SceneChange;
        sample(
            screen,
            span,
            40.0 + 40.0 * diff,
            reason,
            "scene changed".into(),
        )
    };
    let mut candidates: Vec<Candidate> = recording
        .group_marks(marks, &actions, max_keyframes - navigation_slots)
        .into_iter()
        .map(|group| {
            let t = recording.view_time(marks, &group);
            for &i in &group {
                let strokes = recording.strokes_of(marks, &[i]);
                marks[i].description = describe_mark(&marks[i]);
                if let Some(missing) = ink::missing_ink(&strokes, t) {
                    marks[i].description.push_str(&format!(" ({missing})"));
                }
            }
            Candidate {
                t,
                screen: recording.nearest(t),
                span: (marks[group[0]].t0, marks[group[group.len() - 1]].t1),
                score: 100.0,
                reason: KeyframeReason::Mark,
                event: group
                    .iter()
                    .map(|&i| marks[i].description.as_str())
                    .collect::<Vec<_>>()
                    .join("; "),
                marks: group,
                action: None,
                cause: None,
                snapped: false,
            }
        })
        .collect();
    for event in &settled {
        let (t, end) = match event {
            Event::Click { t, .. } => (*t, *t),
            Event::Drag { t, t1, .. } => (*t, *t1),
            _ => continue,
        };
        let before = screens
            .partition_point(|screen| screen.t < t)
            .saturating_sub(1);
        // A short delay captures the result of the action rather than the
        // mouse-down state. Prefer an actual post-action frame when present.
        let first_after = screens.partition_point(|screen| screen.t < end);
        let after = recording
            .nearest(end.saturating_add(250))
            .max(first_after.min(screens.len() - 1));
        let score = 60.0 + 30.0 * differ(before, after);
        let reason = KeyframeReason::Click;
        let mut candidate = sample(after, (t, end), score, reason, describe_event(event));
        candidate.action = Some(event.clone());
        candidate.cause = Some(event.time());
        if first_after == screens.len() {
            // The last sample is from before the action, but the video goes on.
            candidate.t = end.saturating_add(250).min(recording.end());
        }
        candidates.push(candidate);
    }
    let transitions = transitions(recording, &deltas);
    // An app switch is often the work of a key or a click, which then says more.
    let cause = |change: &Transition| {
        let near = |event: &&Event| {
            let end = match event {
                Event::Drag { t1, .. } | Event::Keys { t1, .. } => *t1,
                _ => event.time(),
            };
            event.time() <= change.span.1 && end + CAUSE_LEAD_MS >= change.span.0
        };
        let done = |event: &&Event| {
            matches!(
                event,
                Event::Click { .. } | Event::Drag { .. } | Event::Keys { .. }
            )
        };
        let switched = |event: &&Event| matches!(event, Event::AppChange { .. });
        let recent = || settled.iter().rev().filter(near);
        recent()
            .find(done)
            .or_else(|| recent().find(switched))
            .map(Event::time)
    };
    // A mark group's keyframe already shows the screen its marks were drawn on.
    let drawing: Vec<(u64, u64)> = candidates
        .iter()
        .filter(|c| !c.marks.is_empty())
        .map(|c| c.span)
        .collect();
    for change in &transitions {
        let t = change.span.1;
        if !drawing.iter().any(|&(t0, t1)| t0 <= t && t <= t1) {
            candidates.push(Candidate {
                cause: cause(change),
                ..scene(change.settled, change.span, change.diff)
            });
        }
    }
    // A pointing word is a deliberate cue ("if I say now, find the right image"). It looks for
    // a transition that starts around the word; otherwise it takes what was on screen as it
    // was said. Speech alone never cuts a keyframe over an unchanged screen: cues must show
    // something new (checked during selection), and pauses never cut at all.
    let words = match recording.transcript.estimated {
        true => &[][..],
        false => &recording.transcript.words[..],
    };
    for word in words {
        let Some((cue, score, strong)) = spoken_cue(&word.text) else {
            continue;
        };
        // The cue lands where the transition settles, so a long, multi-frame scroll that
        // starts on time but settles far later would caption a view that no longer shows
        // what was meant. A one-step change always counts: when sampling is coarse, its
        // end is a whole sampling interval after its start however quick it really was.
        let snapped = transitions
            .iter()
            .filter(|change| {
                let (start, end) = change.span;
                let one_step = recording.time(change.settled - 1) == start;
                start.saturating_add(300) >= word.t0
                    && start <= word.t0 + 1_200
                    && (one_step || end <= word.t0.saturating_add(2_000))
            })
            .min_by_key(|change| change.span.0.abs_diff(word.t0));
        let (screen, score, event) = match snapped {
            Some(change) => (
                change.settled,
                score.max(40.0 + 40.0 * change.diff) + if strong { 6.0 } else { 1.0 },
                format!("said “{cue}” as the screen changed"),
            ),
            None => (
                recording.nearest(word.t0 + 150),
                score,
                format!("said “{cue}”"),
            ),
        };
        let span = (word.t0, word.t0);
        candidates.push(Candidate {
            snapped: snapped.is_some(),
            cause: snapped.and_then(cause),
            ..sample(screen, span, score, KeyframeReason::Speech, event)
        });
    }
    if candidates.is_empty() {
        let mid = screens.len() / 2;
        let span = (screens[mid].t, screens[mid].t);
        let event = "initial view".into();
        candidates.push(sample(mid, span, 0.0, KeyframeReason::Initial, event));
    }
    let loose_speech = |c: &Candidate| c.reason == KeyframeReason::Speech && !c.snapped;
    candidates.sort_by(|a, b| {
        a.marks
            .is_empty()
            .cmp(&b.marks.is_empty())
            .then_with(|| loose_speech(a).cmp(&loose_speech(b)))
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.t.cmp(&b.t))
    });
    let admissible = |candidate: &Candidate, selected: &[Candidate]| {
        if !candidate.marks.is_empty() {
            return true;
        }
        // Too close to a chosen frame, or among the marks drawn into one, whose screen it repeats.
        let t = candidate.t;
        let new_to = |other: &Candidate| differ(other.screen, candidate.screen) >= CUE_NOVELTY;
        if selected.iter().any(|other| {
            (other.t.abs_diff(t) < FRAME_GAP_MS
                || (!other.marks.is_empty() && other.span.0 <= t && t <= other.span.1))
                && !new_to(other)
        }) {
            return false;
        }
        !matches!(
            candidate.reason,
            KeyframeReason::Speech | KeyframeReason::SceneChange
        ) || selected.iter().all(new_to)
    };
    let mark_count = candidates.partition_point(|c| !c.marks.is_empty());
    let mut pending: Vec<Option<Candidate>> = candidates.into_iter().map(Some).collect();
    let mut selected: Vec<Candidate> = pending[..mark_count]
        .iter_mut()
        .filter_map(Option::take)
        .collect();
    // Marks may overflow the soft budget. Never discard their ink; the contact sheet has an
    // overflow layout. Navigation still gets its reserved slots.
    let max_keyframes = max_keyframes.max(mark_count + navigation_slots);
    let navigation_end = mark_count + navigation_slots;
    for slot in &mut pending {
        if selected.len() >= navigation_end {
            break;
        }
        if let Some(candidate) = slot.take_if(|c| {
            (matches!(
                c.reason,
                KeyframeReason::Click | KeyframeReason::SceneChange
            ) || c.snapped)
                && admissible(c, &selected)
        }) {
            selected.push(candidate);
        }
    }
    cover_long_stretches(
        recording,
        &mut selected,
        &mut pending,
        max_keyframes,
        &admissible,
    );
    // Past the base, keyframes are only for marks and coverage.
    let base = max_keyframes.min(BASE_KEYFRAMES.max(navigation_end));
    for slot in pending.iter_mut() {
        if selected.len() >= base {
            break;
        }
        if let Some(candidate) = slot.take_if(|c| admissible(c, &selected)) {
            selected.push(candidate);
        }
    }
    // Order-independent novelty pass: if a speech cue duplicates the screen of any visual/input
    // keyframe selected after it, drop the redundant speech cue (keeping at least one frame).
    let shown: Vec<usize> = selected
        .iter()
        .filter(|c| c.reason != KeyframeReason::Speech)
        .map(|c| c.screen)
        .collect();
    selected.retain(|c| {
        c.reason != KeyframeReason::Speech
            || shown
                .iter()
                .all(|&other| differ(other, c.screen) >= CUE_NOVELTY)
    });
    selected.sort_by_key(|candidate| candidate.t);
    // Output that grows a line at a time never registers as a transition, yet it can end far from
    // every chosen frame. With a slot to spare, keep the view where the screen last settled:
    // since when it has looked as it does at the end, however small the steps towards that were.
    let last = screens.len() - 1;
    if selected.len() < base
        && let Some(settled) = (0..last)
            .rev()
            .find(|&i| differ(i, last) > NOISE)
            .map(|i| i + 1)
        && selected
            .last()
            .is_some_and(|last| last.t < screens[settled].t)
    {
        // Steps too small to tell from noise can still add up to a new view by the very end. Words
        // said since it settled go with either.
        let t = screens[settled].t;
        let result = [settled, last]
            .map(|screen| scene(screen, (t, t), 0.0))
            .into_iter()
            .find(|result| admissible(result, &selected));
        selected.extend(result);
    }
    let times: Vec<u64> = selected.iter().map(|c| c.t).collect();
    let anchors: Vec<u64> = selected.iter().map(Candidate::anchor).collect();
    let said = said_per_keyframe(&times, &anchors, recording.transcript);
    selected
        .into_iter()
        .zip(said)
        .enumerate()
        .map(|(i, (candidate, said))| {
            let index = i + 1;
            let file = format!("frames/frame-{index:02}.png");
            for &j in &candidate.marks {
                marks[j].frame = Some(file.clone());
            }
            Selected {
                screen: candidate.screen,
                action: candidate.action,
                keyframe: Keyframe {
                    index,
                    t: candidate.t,
                    reason: candidate.reason,
                    file,
                    event: candidate.event,
                    action_t: candidate.cause,
                    said,
                    mark_id: candidate.marks.first().map(|&j| marks[j].id.clone()),
                    crop: None,
                },
            }
        })
        .collect()
}

/// A run of changing samples.
struct Transition {
    /// Its last changed sample, never the first of the recording.
    settled: usize,
    span: (u64, u64),
    diff: f32,
}

/// A run of changing frames is one transition. Its last changed frame is the settled view,
/// avoiding several near-identical animation keyframes. `deltas[i]` is how far sample `i + 1`
/// is from the one before.
fn transitions(recording: &Recording, deltas: &[f32]) -> Vec<Transition> {
    let mut out: Vec<Transition> = Vec::new();
    for (i, &diff) in deltas.iter().enumerate() {
        if diff <= TRANSITION {
            continue;
        }
        let t = recording.time(i + 1);
        match out.last_mut() {
            Some(run) if run.settled == i => {
                run.settled = i + 1;
                run.span.1 = t;
                run.diff = run.diff.max(diff);
            }
            _ => out.push(Transition {
                settled: i + 1,
                span: (recording.time(i), t),
                diff,
            }),
        }
    }
    out
}

/// Splits stretches a keyframe owns that hold more than `COVERAGE_WORDS` or `COVERAGE_MS`, with a
/// frame from inside them when the screen changed there: the best-ranked candidate that leaves no
/// part above three quarters of the stretch, else the most even split. Like the transcript, the
/// first keyframe's stretch starts at the beginning; but a frame added before it must also split
/// that lead-in evenly, so it lands mid-gap rather than beside the first keyframe.
fn cover_long_stretches(
    recording: &Recording,
    selected: &mut Vec<Candidate>,
    pending: &mut [Option<Candidate>],
    max_keyframes: usize,
    admissible: &dyn Fn(&Candidate, &[Candidate]) -> bool,
) {
    let transcript = recording.transcript;
    let mut words: Vec<(u64, usize)> = if transcript.words.is_empty() {
        transcript
            .segments
            .iter()
            .map(|s| (s.t0, word_count(&s.text)))
            .collect()
    } else {
        transcript
            .words
            .iter()
            .filter(|w| w.text.chars().any(char::is_alphanumeric))
            .map(|w| (w.t0, 1))
            .collect()
    };
    words.sort_unstable();
    let counted: Vec<usize> = std::iter::once(0)
        .chain(words.iter().scan(0, |sum, &(_, n)| {
            *sum += n;
            Some(*sum)
        }))
        .collect();
    let end = recording.end().max(words.last().map_or(0, |w| w.0)) + 1;
    let size = |(a, b): (u64, u64)| {
        let said = counted[words.partition_point(|w| w.0 < b)]
            - counted[words.partition_point(|w| w.0 < a)];
        (said as f32 / COVERAGE_WORDS).max((b - a) as f32 / COVERAGE_MS)
    };
    // What each keyframe owns, or (`seen`) what each frame shows until the next, with the lead-in
    // apart.
    let stretches = |anchors: &[u64], seen: bool| -> Vec<(u64, u64)> {
        let bounds: Vec<u64> = std::iter::once(0)
            .chain(anchors.iter().skip(usize::from(!seen)).copied())
            .chain([end])
            .collect();
        bounds.windows(2).map(|pair| (pair[0], pair[1])).collect()
    };
    let worst_within = |pieces: Vec<(u64, u64)>, (a, b): (u64, u64)| {
        pieces
            .into_iter()
            .filter(|&(s, e)| s >= a && e <= b)
            .map(size)
            .fold(0.0, f32::max)
    };
    // The best-ranked frame goes first, as it would without coverage.
    if selected.is_empty()
        && let Some(slot) = pending
            .iter_mut()
            .find(|slot| slot.as_ref().is_some_and(|c| admissible(c, selected)))
    {
        selected.extend(slot.take());
    }
    let mut rejected = vec![false; pending.len()];
    while selected.len() < max_keyframes {
        let mut anchors: Vec<u64> = selected.iter().map(Candidate::anchor).collect();
        anchors.sort_unstable();
        let mut long: Vec<(f32, (u64, u64))> = stretches(&anchors, false)
            .into_iter()
            .map(|stretch| (size(stretch), stretch))
            .filter(|(size, _)| *size > 1.0)
            .collect();
        long.sort_by(|x, y| y.0.total_cmp(&x.0));
        let mut pick = None;
        'stretches: for (whole, (a, b)) in long {
            // (uneven, worst part, worst part of what was seen, rank)
            let mut options: Vec<(bool, f32, f32, usize)> = Vec::new();
            for (i, slot) in pending.iter().enumerate() {
                let Some(candidate) = slot.as_ref().filter(|_| !rejected[i]) else {
                    continue;
                };
                let x = candidate.anchor();
                let Err(at) = anchors.binary_search(&x) else {
                    continue;
                };
                if x < a || x >= b {
                    continue;
                }
                let mut with = anchors.clone();
                with.insert(at, x);
                let worst = worst_within(stretches(&with, false), (a, b));
                let gap = stretches(&anchors, true)
                    .into_iter()
                    .find(|&(s, e)| s <= x && x < e)
                    .unwrap_or((a, b));
                let seen = worst_within(stretches(&with, true), gap);
                if worst < whole {
                    let uneven = worst > 0.75 * whole || seen > 0.75 * size(gap);
                    options.push((uneven, worst, seen, i));
                }
            }
            options.sort_by(|p, q| {
                p.0.cmp(&q.0).then_with(|| {
                    if p.0 {
                        p.1.total_cmp(&q.1).then(p.2.total_cmp(&q.2))
                    } else {
                        p.3.cmp(&q.3)
                    }
                })
            });
            for (_, _, _, i) in options {
                if pending[i].as_ref().is_some_and(|c| admissible(c, selected)) {
                    pick = Some(i);
                    break 'stretches;
                }
                rejected[i] = true;
            }
        }
        let Some(i) = pick else { break };
        selected.extend(pending[i].take());
    }
}

#[cfg(test)]
mod tests {
    use super::super::overlay_of;
    use super::super::testing::{
        circle, click, draw_ink, fill, pin, solid, spoken, stroke, target,
    };
    use super::super::{OverlayLook, marks_of};
    use super::*;
    use crate::capture::model::{Frame, Pause, Session, Stroke, TargetMode, TimedText, Tool};

    const SIZE: [f32; 2] = [640.0, 360.0];

    fn frame(t: u64, gray: u8) -> Frame {
        solid(t, 64, 36, gray)
    }

    /// Selects from `frames` with these strokes drawn over them.
    fn select_with(
        frames: &[Frame],
        strokes: &[Stroke],
        events: &[Event],
        transcript: &Transcript,
        budget: usize,
    ) -> (Vec<Keyframe>, Vec<Mark>) {
        let end = frames.last().map_or(0, |f| f.t);
        select_until(end, frames, strokes, events, transcript, budget)
    }

    fn select_until(
        duration_ms: u64,
        frames: &[Frame],
        strokes: &[Stroke],
        events: &[Event],
        transcript: &Transcript,
        budget: usize,
    ) -> (Vec<Keyframe>, Vec<Mark>) {
        let session = Session {
            duration_ms,
            strokes: strokes.to_vec(),
            events: events.to_vec(),
            ..Session::default()
        };
        select_in(&session, frames, transcript, budget)
    }

    fn select_in(
        session: &Session,
        frames: &[Frame],
        transcript: &Transcript,
        budget: usize,
    ) -> (Vec<Keyframe>, Vec<Mark>) {
        let mut candidates = Candidates::new(&target(TargetMode::Display, 640.0, 360.0));
        candidates.extend(frames);
        let look = OverlayLook::default();
        let recording = Recording {
            candidates: &candidates,
            overlay: &overlay_of(session, &look, SIZE),
            transcript,
            duration_ms: session.duration_ms,
        };
        let mut marks = marks_of(&session.strokes, SIZE);
        let selected = select_keyframes(&recording, &mut marks, &session.events, budget);
        (selected.into_iter().map(|s| s.keyframe).collect(), marks)
    }

    fn select(
        frames: &[Frame],
        events: &[Event],
        transcript: &Transcript,
        budget: usize,
    ) -> Vec<Keyframe> {
        select_with(frames, &[], events, transcript, budget).0
    }

    /// Each keyframe's brightness and words.
    fn captions<'a>(frames: &[Frame], keyframes: &'a [Keyframe]) -> Vec<(u8, Option<&'a str>)> {
        keyframes
            .iter()
            .map(|k| {
                let shown = frames.iter().find(|f| f.t == k.t).unwrap();
                (shown.rgba[0], k.said.as_deref())
            })
            .collect()
    }

    fn times(keyframes: &[Keyframe]) -> Vec<u64> {
        keyframes.iter().map(|k| k.t).collect()
    }

    fn silent() -> Transcript {
        Transcript::default()
    }

    #[test]
    fn output_that_grows_a_line_at_a_time_keeps_its_final_view() {
        // A terminal prints a line every 440 ms after Run, each too small to count as a change.
        let frames: Vec<_> = (0_u64..=36)
            .map(|i| frame(i * 220, 40 + (i.saturating_sub(5) / 2).min(12) as u8 * 4))
            .collect();
        let transcript = spoken(&[
            (900, "Running"),
            (1_100, "it."),
            (6_500, "The"),
            (6_700, "build"),
            (6_900, "failed."),
        ]);
        let clicked = [click(880, 0.5, 0.5)];
        let selected = select(&frames, &clicked, &transcript, BASE_KEYFRAMES);
        let captions = captions(&frames, &selected);
        assert_eq!(
            captions,
            [(40, Some("Running it.")), (88, Some("The build failed.")),]
        );
        assert_eq!(select(&frames, &clicked, &transcript, 1).len(), 1);
        let still: Vec<_> = (0_u64..=36).map(|i| frame(i * 220, 40)).collect();
        let selected = select(&still, &[click(880, 0.5, 0.5)], &transcript, BASE_KEYFRAMES);
        assert_eq!(selected.len(), 1);
    }

    #[test]
    fn scene_changes_select_the_settled_view() {
        let frames = vec![
            frame(0, 0),
            frame(1000, 80),
            frame(1250, 160),
            frame(1500, 255),
            frame(1750, 255),
        ];
        let selected = select(&frames, &[], &Transcript::default(), MAX_KEYFRAMES);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].reason, KeyframeReason::SceneChange);
        assert_eq!(selected[0].t, 1500);
    }

    #[test]
    fn spoken_cues_never_duplicate_an_unchanged_screen() {
        let frames: Vec<_> = (0..=20).map(|i| frame(i * 250, 90)).collect();
        let transcript = spoken(&[
            (500, "Look"),
            (700, "at"),
            (900, "this."),
            (3000, "Now"),
            (3200, "it's"),
            (3400, "stuck."),
        ]);
        let selected = select(&frames, &[], &transcript, MAX_KEYFRAMES);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].reason, KeyframeReason::Speech);
        assert_eq!(
            selected[0].said.as_deref(),
            Some("Look at this. Now it's stuck.")
        );

        // Even when a scene change (score < 58) settles onto a screen and a strong unsnapped
        // cue ("Look", score 58) is spoken later over that same settled screen, cue novelty
        // must be enforced order-independently so the settled screen is not duplicated.
        let mut changing: Vec<_> = (0..=20).map(|i| frame(i * 250, 40)).collect();
        for f in changing.iter_mut().filter(|f| f.t >= 1_000) {
            *f = frame(f.t, 90);
        }
        let cue_after_change = spoken(&[(3_500, "Look"), (3_700, "here.")]);
        let selected2 = select(&changing, &[], &cue_after_change, MAX_KEYFRAMES);
        assert_eq!(selected2.len(), 1);
        assert_eq!(selected2[0].reason, KeyframeReason::SceneChange);
    }

    #[test]
    fn short_comma_lead_in_stays_with_its_clause() {
        let frames: Vec<_> = (0..=24).map(|i| frame(i * 250, 128)).collect();
        let transcript = spoken(&[
            (200, "The"),
            (400, "message"),
            (600, "was"),
            (800, "received."),
            (2_000, "Um,"),
            (2_300, "Or"),
            (2_500, "it"),
            (2_700, "should"),
            (2_900, "appear."),
        ]);
        let selected = select(
            &frames,
            &[click(500, 0.5, 0.5), click(2_600, 0.5, 0.5)],
            &transcript,
            MAX_KEYFRAMES,
        );
        assert_eq!(selected.len(), 2);
        assert_eq!(
            selected[0].said.as_deref(),
            Some("The message was received.")
        );
        assert_eq!(
            selected[1].said.as_deref(),
            Some("Um, Or it should appear.")
        );
    }

    #[test]
    fn a_spoken_cue_finds_the_change_it_points_at() {
        // The screen changes 0.6 s after "now"; the cue picks the settled view, and its clause
        // starts that keyframe's text.
        let mut frames: Vec<_> = (0..=24).map(|i| frame(i * 250, 40)).collect();
        for f in frames.iter_mut().filter(|f| f.t >= 3_250) {
            *f = frame(f.t, 220);
        }
        let transcript = spoken(&[
            (200, "Here's"),
            (400, "the"),
            (600, "list."),
            (2_400, "Watch"),
            (2_600, "it"),
            (2_800, "now."),
        ]);
        let selected = select(&frames, &[click(500, 0.5, 0.5)], &transcript, MAX_KEYFRAMES);
        assert_eq!(
            selected.len(),
            2,
            "{:?}",
            selected.iter().map(|k| &k.event).collect::<Vec<_>>()
        );
        assert_eq!(selected[1].t, 3_250);
        assert_eq!(selected[1].reason, KeyframeReason::Speech);
        assert_eq!(selected[0].said.as_deref(), Some("Here's the list."));
        assert_eq!(selected[1].said.as_deref(), Some("Watch it now."));
    }

    #[test]
    fn a_spoken_cue_still_finds_a_change_when_sampling_is_coarse() {
        // A long capture thins to one frame every 3.52 s, so a quick change right after "now"
        // only settles 3.5 s after it starts. It is still one step, so the cue snaps to it.
        let frames: Vec<_> = (0..=6)
            .map(|i| frame(i * 3_520, if i < 2 { 40 } else { 220 }))
            .collect();
        let transcript = spoken(&[
            (200, "Here's"),
            (400, "the"),
            (600, "list."),
            (2_800, "Watch"),
            (3_000, "it"),
            (3_200, "now."),
        ]);
        let selected = select(&frames, &[click(500, 0.5, 0.5)], &transcript, MAX_KEYFRAMES);
        assert_eq!(
            selected.len(),
            2,
            "{:?}",
            selected.iter().map(|k| &k.event).collect::<Vec<_>>()
        );
        assert_eq!(selected[1].t, 7_040);
        assert_eq!(selected[1].reason, KeyframeReason::Speech);
        assert!(selected[1].event.ends_with("as the screen changed"));
        assert_eq!(selected[1].said.as_deref(), Some("Watch it now."));
    }

    #[test]
    fn a_spoken_cue_does_not_follow_a_long_scroll_away_from_what_it_meant() {
        // "Look" is said over the first view; a 3.5 s scroll starts just after and settles
        // on a different view, which belongs to the next sentence instead.
        let frames: Vec<_> = (0..=33)
            .map(|i| {
                let gray = match i {
                    0..=9 => 40,
                    10..=24 if i % 2 == 0 => 200,
                    10..=24 => 90,
                    _ => 150,
                };
                frame(i * 220, gray)
            })
            .collect();
        let transcript = spoken(&[
            (1_100, "Look"),
            (1_300, "at"),
            (1_500, "the"),
            (1_700, "failed"),
            (1_900, "build."),
            (5_900, "The"),
            (6_100, "rest"),
            (6_300, "passed."),
        ]);
        let selected = select(&frames, &[], &transcript, BASE_KEYFRAMES);
        let captions = captions(&frames, &selected);
        assert_eq!(
            captions,
            [
                (40, Some("Look at the failed build.")),
                (150, Some("The rest passed.")),
            ]
        );
    }

    #[test]
    fn spoken_cues_count_in_other_languages() {
        assert_eq!(spoken_cue("¡Mira!"), Some(("mira", 58.0, true)));
        assert_eq!(spoken_cue("esto"), Some(("esto", 44.0, false)));
        assert_eq!(spoken_cue("Aquí,"), Some(("aquí", 56.0, true)));
        assert_eq!(spoken_cue("¿Ves?"), Some(("ves", 44.0, false)));
        assert_eq!(spoken_cue("Regarde"), Some(("regarde", 58.0, true)));
        assert_eq!(spoken_cue("lista"), None);
    }

    #[test]
    fn turkish_spoken_cues_match_with_a_dotted_capital_i() {
        assert_eq!(spoken_cue("İşte"), Some(("işte", 58.0, true)));
        assert_eq!(spoken_cue("Şimdi,"), Some(("şimdi", 58.0, true)));
        assert_eq!(spoken_cue("burası…"), Some(("burası", 56.0, true)));
        assert_eq!(spoken_cue("şunu"), Some(("şunu", 42.0, false)));
        assert_eq!(spoken_cue("bakış"), None);
    }

    #[test]
    fn estimated_word_times_do_not_cut_keyframes() {
        let mut frames: Vec<_> = (0..=8).map(|i| frame(i * 250, 40)).collect();
        frames.push(frame(2_500, 220));
        let transcript = Transcript {
            estimated: true,
            ..spoken(&[(1_000, "now")])
        };
        let selected = select(&frames, &[], &transcript, MAX_KEYFRAMES);
        assert!(selected.iter().all(|k| k.reason != KeyframeReason::Speech));
    }

    #[test]
    fn an_action_mid_sentence_takes_the_sentence_from_its_start() {
        let frames: Vec<_> = (0..=24).map(|i| frame(i * 250, 128)).collect();
        let transcript = spoken(&[
            (100, "First"),
            (300, "the"),
            (500, "header."),
            (2_000, "When"),
            (2_200, "I"),
            (2_400, "tap"),
            (2_600, "it,"),
            (2_800, "nothing."),
        ]);
        let events = [click(400, 0.5, 0.5), click(2_450, 0.5, 0.5)];
        let selected = select(&frames, &events, &transcript, MAX_KEYFRAMES);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].said.as_deref(), Some("First the header."));
        assert_eq!(selected[1].said.as_deref(), Some("When I tap it, nothing."));
    }

    #[test]
    fn long_talk_over_a_changing_screen_gets_more_than_one_frame() {
        // Two minutes of steady talk. Small changes at 0:30 and 1:00, then bigger ones at the end
        // that outrank them: ranked alone, the first keyframe would own a minute and a half.
        let gray = |t: u64| match t {
            ..30_000 => 20,
            30_000..60_000 => 50,
            60_000..90_000 => 80,
            90_000..100_000 => 180,
            100_000..110_000 => 250,
            110_000..115_000 => 140,
            _ => 220,
        };
        let frames: Vec<_> = (0..=240).map(|i| frame(i * 500, gray(i * 500))).collect();
        let talk: Vec<(u64, &str)> = (0..240).map(|i| (i * 500, "word")).collect();
        let transcript = spoken(&talk);
        let selected = select(&frames, &[], &transcript, 4);
        let at: Vec<_> = selected.iter().map(|k| k.t).collect();
        assert_eq!(at.len(), 4, "{at:?}");
        assert!(at[0] <= 30_000 && at[1] <= 60_000, "{at:?}");
        // The first keyframe owns the lead-in too: a minute here, not a minute and a half.
        let most = selected
            .iter()
            .map(|k| word_count(k.said.as_deref().unwrap_or("")))
            .max();
        assert!(most <= Some(120), "{most:?}");

        // The same talk over an unchanged screen stays one frame.
        let still: Vec<_> = (0..=240).map(|i| frame(i * 500, 90)).collect();
        assert_eq!(select(&still, &[], &transcript, MAX_KEYFRAMES).len(), 1);
    }

    #[test]
    fn a_long_lead_in_is_split_near_its_middle() {
        // One strong late change ranks first; of the small earlier ones, coverage takes the one
        // nearest the middle of the lead-in, not the one beside the late frame.
        let gray = |t: u64| match t {
            ..30_000 => 20,
            30_000..70_000 => 50,
            70_000..130_000 => 80,
            130_000..138_000 => 110,
            _ => 210,
        };
        let frames: Vec<_> = (0..=300).map(|i| frame(i * 500, gray(i * 500))).collect();
        let selected = select(&frames, &[], &Transcript::default(), 2);
        let at: Vec<_> = selected.iter().map(|k| k.t).collect();
        assert_eq!(at, [70_000, 138_000]);
    }

    #[test]
    fn the_budget_grows_with_duration() {
        let budget: Vec<_> = [8_000, 39_999, 40_000, 67_600, 140_000, 268_000]
            .map(keyframe_budget)
            .into();
        assert_eq!(budget, [6, 6, 7, 8, 12, 12]);
    }

    #[test]
    fn a_punctuation_token_at_a_keyframes_start_ends_the_one_before() {
        let transcript = spoken(&[
            (0, "Lots"),
            (500, "of"),
            (900, "glitches"),
            (5_000, "."),
            (5_200, "Yeah"),
        ]);
        assert_eq!(
            said_per_keyframe(&[1_000, 5_000], &[], &transcript),
            [Some("Lots of glitches.".into()), Some("Yeah".into())]
        );
    }

    #[test]
    fn full_width_sentence_marks_end_the_caption_they_follow() {
        // A full stop timed on its own at a keyframe joins the caption it ends.
        let transcript = spoken(&[(0, "完了"), (800, "。"), (1_000, "次へ")]);
        assert_eq!(
            said_per_keyframe(&[0, 800], &[], &transcript),
            [Some("完了。".into()), Some("次へ".into())]
        );
        // A full stop inside a word ends its clause, so the next sentence stays whole.
        let transcript = spoken(&[(0, "完了。"), (400, "Next"), (900, "screen")]);
        assert_eq!(
            said_per_keyframe(&[0, 900], &[], &transcript),
            [Some("完了。".into()), Some("Next screen".into())]
        );
    }

    #[test]
    fn a_word_starting_with_a_mark_stays_with_its_own_caption() {
        for name in ["'Save'", ".env", ":hover"] {
            let transcript = spoken(&[
                (0, "Cancel"),
                (1_200, "works."),
                (2_600, name),
                (3_300, "fails."),
            ]);
            assert_eq!(
                said_per_keyframe(&[500, 3_250], &[250, 3_000], &transcript),
                [Some("Cancel works.".into()), Some(format!("{name} fails."))]
            );
        }
        // A split contraction still joins the word before it.
        let transcript = spoken(&[(0, "It"), (200, "'s"), (400, "done.")]);
        assert_eq!(
            said_per_keyframe(&[0, 200], &[], &transcript),
            [Some("It's".into()), Some("done.".into())]
        );
    }

    #[test]
    fn distinct_marked_screens_overflow_the_budget() {
        let frames: Vec<_> = (0..15)
            .map(|i| frame(i * 1_000, if i % 2 == 0 { 0 } else { 255 }))
            .collect();
        let strokes: Vec<_> = (0..15).map(|i| pin(i * 1_000)).collect();
        let (selected, marks) = select_with(&frames, &strokes, &[], &silent(), 1);
        assert_eq!(selected.len(), 15);
        for (mark, key) in marks.iter().zip(&selected) {
            assert_eq!(mark.frame.as_deref(), Some(key.file.as_str()));
            assert!((mark.t1..=mark.t1 + ink::INK_HOLD_MS).contains(&key.t));
        }
    }

    #[test]
    fn dense_ink_keeps_distinct_click_and_navigation_screens() {
        let mut frames: Vec<_> = (0..30).map(|i| frame(i * 1_000, 40)).collect();
        frames.extend([
            frame(31_000, 160),
            frame(32_000, 160),
            frame(34_000, 255),
            frame(35_000, 255),
        ]);
        let strokes: Vec<_> = (1..29).map(|i| pin(i * 1_000)).collect();
        let events = [click(30_750, 0.5, 0.5)];
        let (selected, marks) = select_with(&frames, &strokes, &events, &silent(), 3);
        assert!(marks.iter().all(|m| m.frame.is_some()));
        assert!(
            selected
                .iter()
                .any(|k| k.reason == KeyframeReason::Click && k.t == 31_000)
        );
        // Two reserved slots keep both the click and the subsequent navigation transition.
        let (selected, _) = select_with(&frames, &strokes, &events, &silent(), 6);
        assert!(
            selected
                .iter()
                .any(|k| k.reason == KeyframeReason::SceneChange && k.t == 34_000)
        );
    }

    #[test]
    fn marks_share_a_keyframe_only_while_all_their_ink_is_visible() {
        let frames: Vec<_> = (0..=30).map(|i| frame(i * 200, 128)).collect();
        let strokes = [2_000, 2_500, 3_000, 3_600, 4_300].map(pin);
        let (selected, marks) = select_with(&frames, &strokes, &[], &silent(), 1);
        // Each of the first four holds the ones before it; the last comes after they began to
        // fade, on the same screen or not.
        assert_eq!(times(&selected), [3_720, 4_420]);
        assert_eq!(marks[0].frame, marks[3].frame);
        assert_ne!(marks[3].frame, marks[4].frame);
        assert_eq!(selected[0].mark_id.as_deref(), Some("m1"));
        assert_eq!(selected[0].event.matches("pin 1").count(), 4);
        assert!(!selected[0].event.contains("in its frame"));
    }

    #[test]
    fn drawing_without_a_pause_still_splits_after_a_while() {
        let frames: Vec<_> = (0..=150).map(|i| frame(i * 200, 128)).collect();
        // Five boxes of five seconds each: all still solid at the end, but 26 s of talk.
        let strokes: Vec<_> = (0..5)
            .map(|i| {
                let t = i * 5_300;
                stroke(Tool::Rectangle, t, t + 5_000, &[[0.2, 0.2], [0.6, 0.6]])
            })
            .collect();
        let (selected, _) = select_with(&frames, &strokes, &[], &silent(), 12);
        assert_eq!(times(&selected), [15_720, 26_320]);
    }

    #[test]
    fn marks_close_in_time_split_at_a_click_or_a_new_screen() {
        let strokes = [pin(2_000), pin(2_400)];
        let still: Vec<_> = (0..=40).map(|i| frame(i * 100, 128)).collect();
        let together = |frames: &[Frame], events: &[Event]| {
            let marks = select_with(frames, &strokes, events, &silent(), 12).1;
            marks[0].frame == marks[1].frame
        };
        assert!(together(&still, &[]));
        assert!(!together(&still, &[click(2_200, 0.1, 0.1)]));
        let changing: Vec<_> = (0..=40)
            .map(|i| frame(i * 100, if i < 23 { 40 } else { 200 }))
            .collect();
        assert!(!together(&changing, &[]));
    }

    #[test]
    fn a_marks_keyframe_shows_all_its_ink_even_between_samples() {
        // Sampled once every 3 s: no sample falls inside the ink's life.
        let frames: Vec<_> = (0..=4).map(|i| frame(i * 3_000, 128)).collect();
        let strokes = [
            stroke(Tool::Pen, 3_500, 4_000, &[[0.2, 0.5], [0.6, 0.5]]),
            stroke(
                Tool::Pen,
                4_200,
                4_400,
                &[[0.55, 0.45], [0.6, 0.5], [0.55, 0.55]],
            ),
        ];
        let (selected, marks) = select_with(&frames, &strokes, &[], &silent(), 6);
        assert_eq!(marks.len(), 1);
        assert_eq!(selected[0].t, 4_520);
        assert!(
            ink::drawn(&strokes, &[], ink::INK_HOLD_MS)
                .iter()
                .all(|drawn| drawn.opacity(selected[0].t) == 1.0)
        );
        assert!(!marks[0].description.contains("in its frame"));
    }

    #[test]
    fn ink_drawn_too_far_apart_is_recorded_as_missing() {
        let frames: Vec<_> = (0..=30).map(|i| frame(i * 200, 128)).collect();
        // An underline, then a second one that starts within a mark's pause but ends long after
        // the first has gone.
        let strokes = [
            stroke(Tool::Pen, 500, 1_000, &[[0.1, 0.3], [0.8, 0.3]]),
            stroke(Tool::Pen, 2_100, 3_000, &[[0.1, 0.5], [0.8, 0.5]]),
        ];
        let (selected, marks) = select_with(&frames, &strokes, &[], &silent(), 6);
        assert_eq!((marks.len(), selected.len()), (1, 1));
        assert_eq!(selected[0].t, 3_120);
        assert!(
            marks[0]
                .description
                .ends_with("in red (in its frame, stroke 1 not visible)"),
            "{}",
            marks[0].description
        );
        assert_eq!(selected[0].event, marks[0].description);
    }

    #[test]
    fn a_mark_made_after_the_last_sample_keeps_its_keyframe() {
        let frames: Vec<_> = (0..=10).map(|i| frame(i * 200, 128)).collect();
        let strokes = [pin(500), pin(2_050)];
        let (selected, _) = select_until(2_190, &frames, &strokes, &[], &silent(), 6);
        assert_eq!(times(&selected), [620, 2_170]);
    }

    #[test]
    fn a_click_after_the_last_sample_is_kept_from_after_it_happened() {
        let frames: Vec<_> = (0..=5).map(|i| frame(i * 200, 128)).collect();
        let drag = Event::Drag {
            t: 900,
            t1: 1_050,
            x0: 0.2,
            y0: 0.2,
            x1: 0.5,
            y1: 0.5,
            button: crate::capture::model::Button::Left,
        };
        for event in [click(1_050, 0.5, 0.5), drag] {
            let at = |duration| {
                let events = [event.clone()];
                times(&select_until(duration, &frames, &[], &events, &silent(), 6).0)
            };
            assert_eq!(at(1_190), [1_190]);
            assert_eq!(at(5_000), [1_300]);
        }
    }

    /// Output that grows a few cells at a time, then video noise until the end.
    #[test]
    fn slow_output_keeps_its_final_view_from_when_it_settled() {
        let painted = |i: u64| {
            let mut frame = frame(i * 200, 40);
            let rgba = std::sync::Arc::make_mut(&mut frame.rgba);
            for (n, pixel) in rgba.chunks_mut(4).enumerate() {
                if n < 4 * i.min(200) as usize {
                    pixel[..3].fill(220);
                }
                if i > 200 && (n as u64 + i).is_multiple_of(5) {
                    pixel[..3].iter_mut().for_each(|c| *c += 1);
                }
            }
            frame
        };
        let frames: Vec<_> = (0..=260).map(painted).collect();
        let transcript = spoken(&[(300, "Running."), (43_000, "It"), (43_300, "failed.")]);
        let selected = select(&frames, &[click(100, 0.9, 0.9)], &transcript, 6);
        assert_eq!(selected.len(), 2, "{:?}", times(&selected));
        assert!(
            (39_000..=40_200).contains(&selected[1].t),
            "{:?}",
            times(&selected)
        );
        assert_eq!(selected[1].said.as_deref(), Some("It failed."));
        // Noise alone is nothing new.
        let still = select(&frames[201..], &[click(40_300, 0.9, 0.9)], &silent(), 6);
        assert_eq!(still.len(), 1);
    }

    /// A line one cell high grows across four of the blocks screens are compared by. The view
    /// from which only noise-sized changes remain is still too like the first one to keep.
    #[test]
    fn a_slowly_drawn_line_is_kept_once_finished() {
        let frames: Vec<_> = (0..=60_u64)
            .map(|i| {
                let mut frame = frame(i * 200, 40);
                let rgba = std::sync::Arc::make_mut(&mut frame.rgba);
                let painted = i.saturating_sub(3).min(32) as usize;
                for pixel in rgba.chunks_mut(4).take(painted) {
                    pixel[..3].fill(220);
                }
                frame
            })
            .collect();
        let transcript = spoken(&[(300, "Drawing."), (8_000, "Finished.")]);
        let selected = select(&frames, &[click(100, 0.9, 0.9)], &transcript, 6);
        assert_eq!(selected.len(), 2, "{:?}", times(&selected));
        assert!(selected[1].t >= 7_000, "{:?}", times(&selected));
        assert_eq!(selected[1].said.as_deref(), Some("Finished."));
    }

    #[test]
    fn a_mark_finished_as_the_recording_stops_uses_its_last_moment() {
        let frames: Vec<_> = (0..=10).map(|i| frame(i * 200, 128)).collect();
        let (selected, _) = select_with(&frames, &[pin(1_950)], &[], &silent(), 6);
        assert_eq!(times(&selected), [2_000]);
    }

    /// The first arrow went during a pause of the recording, so no picture shows both.
    #[test]
    fn marks_around_a_pause_get_a_picture_each() {
        let frames: Vec<_> = (0..=20).map(|i| frame(i * 200, 128)).collect();
        let arrow = |t0, t1, y| stroke(Tool::Arrow, t0, t1, &[[0.2, y], [0.6, y]]);
        let strokes = [arrow(500, 1_000, 0.3), arrow(1_500, 2_100, 0.6)];
        for (lasted_ms, expected) in [(0, &[2_220][..]), (4_000, &[1_120, 2_220][..])] {
            let session = Session {
                duration_ms: 4_000,
                strokes: strokes.to_vec(),
                pauses: vec![Pause {
                    t: 1_300,
                    lasted_ms,
                }],
                ..Session::default()
            };
            let (selected, marks) = select_in(&session, &frames, &silent(), 6);
            assert_eq!(times(&selected), expected);
            assert!(
                marks
                    .iter()
                    .all(|mark| !mark.description.contains("in its frame"))
            );
        }
    }

    /// Without the mask, each of these is a change big enough to cut a keyframe.
    #[test]
    fn fading_ink_ripples_and_key_labels_are_not_scene_changes() {
        let strokes = [circle(1_000, 2_000, [0.5, 0.45], [0.4, 0.35])];
        let keys = Event::Keys {
            t: 6_000,
            t1: 6_500,
            text: "Ctrl+Shift+P".into(),
        };
        let events = [click(9_000, 0.5, 0.4), keys];
        let blank = |t: u64| solid(t, 320, 180, 250);
        let mut frames: Vec<_> = (0..=60).map(|i| blank(i * 200)).collect();
        for f in &mut frames {
            draw_ink(f, &strokes);
            if (6_000..7_500).contains(&f.t) {
                fill(f, [0.033, 0.852, 0.593, 0.942], [10, 10, 10], 1.0);
            }
            if (9_000..9_600).contains(&f.t) {
                fill(f, [0.465, 0.34, 0.535, 0.46], [10, 10, 10], 1.0);
            }
        }
        let (selected, _) = select_with(&frames, &strokes, &events, &silent(), 12);
        let reasons: Vec<_> = selected.iter().map(|k| k.reason).collect();
        assert_eq!(reasons, [KeyframeReason::Mark, KeyframeReason::Click]);

        let mut candidates = Candidates::new(&target(TargetMode::Display, 640.0, 360.0));
        candidates.extend(&frames);
        let look = OverlayLook::default();
        let differ = |a: usize, b: usize, events: &[Event], strokes: &[Stroke]| {
            let overlay = Overlay::new(strokes, &[], events, &[], &look, SIZE);
            let thumbnail = |i: usize| Thumbnail {
                pixels: &candidates.screens[i].thumbnail,
                mask: overlay.mask(&[candidates.screens[i].t], THUMB_WIDTH, THUMB_HEIGHT),
            };
            scene_transition_diff(&thumbnail(a), &thumbnail(b))
        };
        for (before, after) in [(4, 10), (10, 20), (29, 30), (40, 45)] {
            assert_eq!(differ(before, after, &events, &strokes), 0.0, "{after}");
        }
        assert!(differ(4, 10, &[], &[]) > CUE_NOVELTY);
        assert!(differ(29, 30, &[], &[]) > TRANSITION);
    }

    /// The labels are where the overlay put them, at the bottom left or over
    /// the dictation island, and a panel right next to them is no label.
    #[test]
    fn a_panel_beside_a_key_label_is_still_seen() {
        let at_the_bottom = ([0.033, 0.852, 0.3, 0.942], [0.03, 0.55, 0.5, 0.8]);
        let over_the_island = ([0.033, 0.288, 0.3, 0.378], [0.03, 0.5, 0.5, 0.95]);
        let rect = |x, y, width, height| crate::capture::model::Rect {
            x,
            y,
            width,
            height,
        };
        let raised = Some(rect(0.0, 0.0, 1_280.0, 720.0));
        for (output, (label, panel)) in [(None, at_the_bottom), (raised, over_the_island)] {
            let mut target = target(TargetMode::Region, 640.0, 360.0);
            target.frame = rect(320.0, 360.0, 640.0, 360.0);
            let session = Session {
                duration_ms: 12_000,
                target,
                output,
                events: vec![Event::Keys {
                    t: 6_000,
                    t1: 6_050,
                    text: "Ctrl+J".into(),
                }],
                ..Session::default()
            };
            for with_panel in [false, true] {
                let mut frames: Vec<_> = (0..=60).map(|i| solid(i * 200, 320, 180, 250)).collect();
                for f in &mut frames {
                    if (6_000..7_600).contains(&f.t) {
                        fill(f, label, [10, 10, 10], 1.0);
                    }
                    if with_panel && (6_100..7_900).contains(&f.t) {
                        fill(f, panel, [30, 60, 160], 1.0);
                    }
                }
                let (selected, _) = select_in(&session, &frames, &silent(), 12);
                let seen = times(&selected).iter().any(|t| (6_100..7_900).contains(t));
                assert_eq!(seen, with_panel, "{output:?}: {:?}", times(&selected));
            }
        }
    }

    #[test]
    fn a_real_change_under_the_ink_is_still_seen() {
        let strokes = [circle(1_000, 2_000, [0.5, 0.45], [0.4, 0.35])];
        let mut frames: Vec<_> = (0..=30)
            .map(|i| solid(i * 200, 320, 180, if i < 12 { 40 } else { 200 }))
            .collect();
        for f in &mut frames {
            draw_ink(f, &strokes);
        }
        let (selected, _) = select_with(&frames, &strokes, &[], &silent(), 12);
        let reasons: Vec<_> = selected.iter().map(|k| k.reason).collect();
        assert_eq!(reasons, [KeyframeReason::Mark, KeyframeReason::SceneChange]);
        // The new screen is kept once the old screen's ink has gone from it.
        assert!(selected[1].t >= 3_300, "{}", selected[1].t);
    }

    #[test]
    fn transcript_words_partition_without_duplicates_or_gaps() {
        let frames = [frame(1_000, 0), frame(4_000, 255), frame(8_000, 255)];
        let transcript = Transcript {
            segments: vec![TimedText {
                t0: 0,
                t1: 7_100,
                text: "Make this smaller, and move that.".into(),
            }],
            ..spoken(&[
                (0, "Make"),
                (1_000, "this"),
                (2_000, "smaller"),
                (2_100, ","),
                (3_000, "and"),
                (4_000, "move"),
                (7_000, "that."),
            ])
        };
        let strokes = [pin(1_000), pin(4_000)];
        let (selected, _) = select_with(&frames, &strokes, &[], &transcript, MAX_KEYFRAMES);
        assert_eq!(selected[0].said.as_deref(), Some("Make this smaller,"));
        assert_eq!(selected[1].said.as_deref(), Some("and move that."));
    }

    #[test]
    fn words_said_while_drawing_belong_to_the_mark() {
        let frames = [frame(600, 0), frame(5_000, 255), frame(6_000, 255)];
        let strokes = [
            pin(600),
            stroke(Tool::Rectangle, 1_800, 5_000, &[[0.2, 0.2], [0.6, 0.6]]),
        ];
        let transcript = spoken(&[
            (400, "First."),
            (2_000, "Started"),
            (2_600, "drawing"),
            (4_800, "this."),
        ]);
        let (selected, _) = select_with(&frames, &strokes, &[], &transcript, MAX_KEYFRAMES);
        assert_eq!(selected[0].said.as_deref(), Some("First."));
        assert_eq!(selected[1].said.as_deref(), Some("Started drawing this."));
    }

    #[test]
    fn segments_without_word_times_are_assigned_once() {
        let segment = |t0, t1, text: &str| TimedText {
            t0,
            t1,
            text: text.into(),
        };
        let transcript = Transcript {
            segments: vec![
                segment(0, 2_000, "First thought."),
                segment(4_000, 6_000, "Second thought."),
            ],
            ..Transcript::default()
        };
        let frames = [frame(1_000, 0), frame(5_000, 0)];
        let events = [click(1_000, 0.5, 0.5), click(5_000, 0.5, 0.5)];
        let selected = select(&frames, &events, &transcript, MAX_KEYFRAMES);
        let said: Vec<_> = selected.iter().map(|k| k.said.as_deref()).collect();
        assert_eq!(said, [Some("First thought."), Some("Second thought.")]);
        // Speech alone over a static screen cuts nothing.
        let selected = select(&frames, &[], &transcript, MAX_KEYFRAMES);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].reason, KeyframeReason::Initial);
    }

    #[test]
    fn nearby_clicks_on_one_screen_are_one_keyframe() {
        let frames: Vec<_> = (0..=12).map(|i| frame(i * 250, 128)).collect();
        let events = [1_000, 1_100, 2_300].map(|t| click(t, 0.5, 0.5));
        let selected = select(&frames, &events, &silent(), MAX_KEYFRAMES);
        assert_eq!(selected.len(), 2);
        assert!(selected[1].t - selected[0].t >= FRAME_GAP_MS);
        assert_eq!(selected[0].index, 1);
        assert_eq!(selected[1].file, "frames/frame-02.png");
    }

    #[test]
    fn a_still_recording_gives_its_middle_and_no_frames_give_nothing() {
        let frames = [frame(0, 0), frame(1_000, 0), frame(2_000, 0)];
        let selected = select(&frames, &[], &silent(), MAX_KEYFRAMES);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].reason, KeyframeReason::Initial);
        assert_eq!(selected[0].t, 1_000);
        assert!(select(&frames, &[], &silent(), 0).is_empty());
        assert!(select(&[], &[], &silent(), MAX_KEYFRAMES).is_empty());
    }
}
