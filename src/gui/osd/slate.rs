//! The slate: the live transcript's own component, a readout that undocks
//! from behind the pill when the first preview arrives and docks back when
//! the dictation moves on. It is written like a typewriter page. Lines are
//! broken from a fixed word, so the words already shown never reflow when
//! more arrive; a full slate rolls up a row, and the caret comes up with the
//! new line at the start of the write row. Each preview is a new transcription of the newest
//! audio, so the layout is carried over by finding the top line's words in
//! the new text.

use std::collections::VecDeque;

use rune::Spring;

use super::model::PreviewText;
use super::motion::Track;

/// The rows a slate shows; older lines roll out of it.
pub(super) const ROWS: usize = 2;
/// How many of the top line's words are looked for in a new preview.
const ANCHOR_WINDOW: usize = 6;
/// How faint a word starts before it inks in.
pub(super) const INK_FLOOR: f32 = 0.35;

const UNDOCK: Spring = Spring::new(0.46, 0.2);
const DOCK: Spring = Spring::new(0.26, 0.0);
/// Rows and the roll share one spring, so a line and the edge it rides stay
/// locked together.
const ROLL: Spring = Spring::new(0.38, 0.0);
const CARET: Spring = Spring::new(0.28, 0.0);
const INK: Spring = Spring::new(0.32, 0.0);
const DIM: Spring = Spring::new(0.3, 0.0);

/// The text column a slate breaks its lines to.
pub(super) struct Column<'a> {
    pub(super) width: f32,
    /// The advance of a string set on one line, in points.
    pub(super) advance: &'a dyn Fn(&str) -> f32,
}

/// A piece of text that stays on one line.
#[derive(Clone, Debug, PartialEq)]
struct Token {
    text: String,
    /// The form compared across previews: "Hello," and "hello" are one word.
    key: String,
    /// A space comes before it unless it starts a line.
    spaced: bool,
    settled: bool,
}

impl Token {
    fn new(text: &str, spaced: bool, settled: bool) -> Self {
        let key: String = text
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect();
        Self {
            key: if key.is_empty() { text.to_owned() } else { key },
            text: text.to_owned(),
            spaced,
            settled,
        }
    }
}

/// One line of the slate.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Line {
    /// Its row in the whole transcript; the slate shows consecutive ones.
    pub(super) number: i64,
    pub(super) text: String,
    /// The byte its unsettled words start at.
    pub(super) tentative: usize,
    /// The byte the words that came with the newest preview start at.
    pub(super) fresh: usize,
    pub(super) width: f32,
    /// Where the unsettled words start, in points.
    pub(super) tentative_x: f32,
    tokens: Vec<Token>,
}

impl Line {
    fn new(number: i64, tokens: Vec<Token>, fresh_from: usize, column: &Column) -> Self {
        let mut text = String::new();
        let (mut tentative, mut fresh) = (None, None);
        for (index, token) in tokens.iter().enumerate() {
            if token.spaced && index > 0 {
                text.push(' ');
            }
            if !token.settled && tentative.is_none() {
                tentative = Some(text.len());
            }
            if index >= fresh_from && fresh.is_none() {
                fresh = Some(text.len());
            }
            text.push_str(&token.text);
        }
        let tentative = tentative.unwrap_or(text.len());
        Self {
            number,
            width: (column.advance)(&text),
            tentative_x: (column.advance)(&text[..tentative]),
            fresh: fresh.unwrap_or(text.len()),
            tentative,
            text,
            tokens,
        }
    }
}

/// Scripts written without spaces, where a line may break at any character.
fn ideographic(c: char) -> bool {
    matches!(
        u32::from(c),
        0x2E80..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
            | 0x20000..=0x3FFFF
    )
}

/// Marks that never start a line.
fn closes(c: char) -> bool {
    "、。，．！？：；）］｝」』】〉》〕’”ーゃゅょっャュョッ,.!?:;)]}".contains(c)
}

/// Marks that never end one.
fn opens(c: char) -> bool {
    "（［｛「『【〈《〔‘“([{".contains(c)
}

/// A word cut where a line may break inside it.
fn pieces(word: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut previous: Option<char> = None;
    for (index, c) in word.char_indices() {
        if let Some(before) = previous
            && (ideographic(before) || ideographic(c))
            && !closes(c)
            && !opens(before)
        {
            pieces.push(&word[start..index]);
            start = index;
        }
        previous = Some(c);
    }
    pieces.push(&word[start..]);
    pieces
}

fn tokens(preview: &PreviewText) -> Vec<Token> {
    let mut tokens = Vec::new();
    for (segment, settled) in [(&preview.stable, true), (&preview.tentative, false)] {
        for word in segment.split_whitespace() {
            let mut spaced = true;
            for piece in pieces(word) {
                tokens.push(Token::new(piece, spaced, settled));
                spaced = false;
            }
        }
    }
    tokens
}

/// The longest start of `text` that fits `width`: at least one character.
fn widest_prefix(text: &str, column: &Column) -> usize {
    let ends: Vec<usize> = text
        .char_indices()
        .map(|(index, c)| index + c.len_utf8())
        .collect();
    let (mut fits, mut over) = (0, ends.len());
    while fits + 1 < over {
        let middle = (fits + over) / 2;
        if (column.advance)(&text[..ends[middle]]) <= column.width {
            fits = middle;
        } else {
            over = middle;
        }
    }
    ends[fits]
}

/// Fills lines in order, so a line's breaks depend only on the words before
/// them. A token wider than the column is cut to fill lines.
fn break_lines(tokens: Vec<Token>, column: &Column) -> Vec<Vec<Token>> {
    let mut lines = Vec::new();
    let mut line: Vec<Token> = Vec::new();
    let mut text = String::new();
    let mut queue: VecDeque<Token> = tokens.into();
    while let Some(token) = queue.pop_front() {
        let joint = if token.spaced && !line.is_empty() {
            " "
        } else {
            ""
        };
        let candidate = format!("{text}{joint}{}", token.text);
        if (column.advance)(&candidate) <= column.width {
            text = candidate;
            line.push(token);
        } else if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            text.clear();
            queue.push_front(token);
        } else {
            let (head, rest) = token.text.split_at(widest_prefix(&token.text, column));
            lines.push(vec![Token::new(head, token.spaced, token.settled)]);
            if !rest.is_empty() {
                queue.push_front(Token::new(rest, false, token.settled));
            }
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// The most of the end of `tokens` that fits one line: the line before a
/// line whose start is known.
fn fill_back(tokens: &[Token], column: &Column) -> Vec<Token> {
    let mut text = String::new();
    let mut start = tokens.len();
    while start > 0 {
        let token = &tokens[start - 1];
        let joint = if start < tokens.len() && tokens[start].spaced {
            " "
        } else {
            ""
        };
        let candidate = format!("{}{joint}{text}", token.text);
        if (column.advance)(&candidate) > column.width {
            break;
        }
        text = candidate;
        start -= 1;
    }
    tokens[start..].to_vec()
}

/// How many leading tokens read the same.
fn unchanged(old: &[Token], new: &[Token]) -> usize {
    old.iter()
        .zip(new)
        .take_while(|(before, now)| before.text == now.text)
        .count()
}

/// Where the words `old` starts with sit in `new`: the place most of its
/// first few words line up, so a revised word or two does not lose it.
fn anchor(old: &[Token], new: &[Token]) -> Option<usize> {
    let window = old.len().min(ANCHOR_WINDOW);
    if window == 0 {
        return None;
    }
    let needed = window.div_ceil(2);
    let mut best = (0, 0);
    for start in 0..new.len() {
        let matched = old[..window]
            .iter()
            .zip(&new[start..])
            .filter(|(before, now)| before.key == now.key)
            .count();
        if matched > best.0 {
            best = (matched, start);
        }
    }
    (best.0 >= needed).then_some(best.1)
}

pub(super) struct Slate {
    /// 0 docked behind the pill and gone, 1 out; overshoots on the way out.
    pub(super) presence: Track,
    /// How many rows tall it is. It only grows during a dictation.
    pub(super) rows: Track,
    /// Rows the lines sit below their place, while they roll up into it.
    pub(super) roll: Track,
    /// The caret: how far along the newest line it is, in points. It slides
    /// along a line as words arrive and starts a new line at its end.
    pub(super) caret_x: Track,
    /// 0 as new words arrive, 1 once they have inked in.
    pub(super) ink: Track,
    /// 0 to 1 as the line above the write row recedes into history.
    pub(super) recede: Track,
    /// 0 while recording, 1 once the words only wait for the final pass.
    pub(super) dim: Track,
    /// 0 to 1: older words have rolled out above the top line.
    pub(super) rolled: Track,
    /// The lines shown, top first.
    pub(super) lines: Vec<Line>,
    /// Lines that rolled out, drawn until the roll settles.
    pub(super) gone: Vec<Line>,
    generation: Option<u64>,
    seq: Option<u64>,
    reached: usize,
    /// The lines are leaving: the next preview is laid out from nothing.
    stale: bool,
}

impl Default for Slate {
    fn default() -> Self {
        Self {
            presence: Track::at(0.0),
            rows: Track::at(1.0),
            roll: Track::at(0.0),
            caret_x: Track::at(0.0),
            ink: Track::at(1.0),
            recede: Track::at(1.0),
            dim: Track::at(0.0),
            rolled: Track::at(0.0),
            lines: Vec::new(),
            gone: Vec::new(),
            generation: None,
            seq: None,
            reached: 0,
            stale: false,
        }
    }
}

impl Slate {
    /// A slate out and still, showing `preview`.
    pub(super) fn settled(preview: &PreviewText, column: &Column) -> Self {
        let mut slate = Self::default();
        slate.write(preview, column);
        slate.presence = Track::at(1.0);
        slate.generation = Some(1);
        slate.seq = Some(preview.seq);
        slate
    }

    /// Whether it has docked, with nothing left to draw.
    pub(super) fn docked(&self) -> bool {
        self.presence.target == 0.0 && self.presence.x < 0.02
    }

    pub(super) fn leaving(&self) -> bool {
        self.presence.target == 0.0
    }

    /// The number of the top line shown.
    pub(super) fn top(&self) -> i64 {
        self.lines.first().map_or(0, |line| line.number)
    }

    /// Advances one frame. `generation` identifies the active recording so a
    /// batched restart resets the slate even if no frame observes `preview=None`.
    /// `ready` says the pill is open for the slate to undock from; `held` that
    /// the recording is over and the words wait for the final pass. Returns
    /// whether anything still moves.
    pub(super) fn step(
        &mut self,
        generation: u64,
        preview: Option<&PreviewText>,
        held: bool,
        ready: bool,
        dt: f32,
        column: &Column,
    ) -> bool {
        if self.generation != Some(generation) {
            self.stale = true;
            self.seq = None;
            self.generation = Some(generation);
        }
        match preview {
            Some(preview) if self.seq != Some(preview.seq) => {
                self.write(preview, column);
                self.seq = Some(preview.seq);
            }
            Some(_) => {}
            // Whatever comes next is another recording's, or this one's
            // after the slate has docked: it starts clean.
            None => {
                self.stale = true;
                self.seq = None;
            }
        }
        let shown = preview.is_some() && !self.stale && !self.lines.is_empty();
        self.presence.target = if shown { 1.0 } else { 0.0 };
        if !shown || self.presence.x > 0.0 || ready {
            self.presence.step(if shown { UNDOCK } else { DOCK }, dt);
            self.presence.x = self.presence.x.max(0.0);
        }
        self.dim.target = if held { 1.0 } else { 0.0 };
        self.rows.step(ROLL, dt);
        self.roll.step(ROLL, dt);
        self.caret_x.step(CARET, dt);
        self.ink.step(INK, dt);
        self.recede.step(ROLL, dt);
        self.dim.step(DIM, dt);
        self.rolled.step(DIM, dt);
        if self.roll.settled(0.01) {
            self.gone.clear();
        }
        !self.presence.settled(1e-3)
            || !self.rows.settled(1e-3)
            || !self.roll.settled(1e-3)
            || !self.caret_x.settled(0.05)
            || !self.ink.settled(1e-3)
            || !self.recede.settled(1e-3)
            || !self.dim.settled(1e-3)
            || !self.rolled.settled(1e-3)
    }

    /// Lays `preview` out, carrying the lines shown over when their words
    /// are found in it: from the top line's start, or else the write row's.
    /// Text that matches neither is laid out afresh in their place.
    fn write(&mut self, preview: &PreviewText, column: &Column) {
        let new = tokens(preview);
        if new.is_empty() {
            return;
        }
        let first = self.stale || self.lines.is_empty();
        if first {
            let mut lines = break_lines(new, column);
            let skipped = lines.len().saturating_sub(ROWS);
            let lines: Vec<Line> = lines
                .drain(skipped..)
                .enumerate()
                .map(|(row, tokens)| Line::new(row as i64, tokens, usize::MAX, column))
                .collect();
            let rolled = preview.truncated || skipped > 0;
            *self = Self {
                presence: self.presence,
                dim: self.dim,
                generation: self.generation,
                rows: Track::at(lines.len() as f32),
                caret_x: Track::at(lines.last().map_or(0.0, |line| line.width)),
                rolled: Track::at(if rolled { 1.0 } else { 0.0 }),
                reached: lines.len(),
                lines,
                ..Self::default()
            };
            return;
        }

        let (old_top, old_bottom) = (self.top(), self.lines[self.lines.len() - 1].number);
        let shown: Vec<Token> = self
            .lines
            .iter()
            .flat_map(|line| line.tokens.iter().cloned())
            .collect();
        let write_row = &self.lines[self.lines.len() - 1].tokens;
        // The lines, the number of the first, the first token new to this
        // preview and whether words before the lines are left out.
        let (laid, first_number, fresh, cut) = if let Some(start) = anchor(&shown, &new) {
            let fresh = unchanged(&shown, &new[start..]);
            let laid = break_lines(new[start..].to_vec(), column);
            (laid, Some(old_top), fresh, start > 0)
        } else if let Some(start) = anchor(write_row, &new).filter(|_| self.lines.len() > 1) {
            let before = fill_back(&new[..start], column);
            let fresh = before.len() + unchanged(write_row, &new[start..]);
            let cut = before.len() < start;
            let number = old_bottom - i64::from(!before.is_empty());
            let mut laid = break_lines(new[start..].to_vec(), column);
            if !before.is_empty() {
                laid.insert(0, before);
            }
            (laid, Some(number), fresh, cut)
        } else {
            (break_lines(new, column), None, 0, false)
        };
        let skipped = laid.len().saturating_sub(ROWS);
        let first_number = first_number.unwrap_or(old_top - skipped as i64);
        let mut before = 0;
        let mut lines = Vec::with_capacity(ROWS);
        for (row, tokens) in laid.into_iter().enumerate() {
            let count = tokens.len();
            if row >= skipped {
                let number = first_number + row as i64;
                lines.push(Line::new(
                    number,
                    tokens,
                    fresh.saturating_sub(before),
                    column,
                ));
            }
            before += count;
        }

        let top = lines[0].number;
        let advanced = (top - old_top).clamp(0, ROWS as i64);
        if advanced > 0 {
            self.roll.x += advanced as f32;
            let leaving = self.lines.iter().filter(|line| line.number < top).cloned();
            self.gone.extend(leaving);
        }
        let starting = Track {
            x: 0.0,
            v: 0.0,
            target: 1.0,
        };
        let newest = &lines[lines.len() - 1];
        if newest.number > old_bottom {
            self.recede = starting;
        }
        if newest.number == old_bottom {
            self.caret_x.target = newest.width;
        } else {
            self.caret_x = Track::at(newest.width);
        }
        if lines.iter().any(|line| line.fresh < line.text.len()) {
            self.ink = starting;
        }
        let rolled = preview.truncated || cut || skipped > 0;
        self.reached = self.reached.max(lines.len());
        self.rows.target = self.reached as f32;
        self.rolled.target = if rolled { 1.0 } else { 0.0 };
        self.lines = lines;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: f32 = 1.0 / 120.0;
    /// Twenty characters to a line.
    const WIDTH: f32 = 200.0;

    fn monospace(text: &str) -> f32 {
        text.chars().count() as f32 * 10.0
    }

    fn column() -> Column<'static> {
        Column {
            width: WIDTH,
            advance: &monospace,
        }
    }

    fn preview(seq: u64, stable: &str, tentative: &str, truncated: bool) -> PreviewText {
        PreviewText {
            seq,
            stable: stable.into(),
            tentative: tentative.into(),
            truncated,
        }
    }

    fn run(slate: &mut Slate, preview: &PreviewText, seconds: f32) {
        let mut t = 0.0;
        while t < seconds {
            slate.step(1, Some(preview), false, true, FRAME, &column());
            t += FRAME;
        }
    }

    fn shown(slate: &Slate) -> Vec<&str> {
        slate.lines.iter().map(|line| line.text.as_str()).collect()
    }

    #[test]
    fn a_short_preview_is_one_line_with_its_unsettled_words_marked() {
        let slate = Slate::settled(&preview(1, "Okay, so", "the plan", false), &column());
        assert_eq!(shown(&slate), ["Okay, so the plan"]);
        let line = &slate.lines[0];
        assert_eq!(&line.text[line.tentative..], "the plan");
        assert_eq!(line.tentative_x, 90.0);
        assert_eq!(slate.rows.x, 1.0);
        assert_eq!(slate.caret_x.x, 170.0);
        assert_eq!(slate.rolled.x, 0.0);

        let settled = Slate::settled(&preview(1, "All settled.", "", false), &column());
        let line = &settled.lines[0];
        assert_eq!(line.tentative, line.text.len());
    }

    #[test]
    fn words_arriving_never_reflow_the_words_already_shown() {
        let mut slate = Slate::settled(&preview(1, "one two three", "four", false), &column());
        run(&mut slate, &preview(1, "one two three", "four", false), 0.1);
        let grown = preview(2, "one two three four five", "six seven", false);
        run(&mut slate, &grown, 1.0);
        assert_eq!(shown(&slate), ["one two three four", "five six seven"]);
        assert_eq!(slate.top(), 0);
        assert_eq!(slate.rows.x, 2.0, "it grew a row");
        assert_eq!(slate.caret_x.x, 140.0);
        assert!(
            slate.gone.is_empty() && slate.roll.x == 0.0,
            "nothing rolled"
        );

        let more = preview(3, "one two three four five six seven", "eight", false);
        run(&mut slate, &more, 1.0);
        assert_eq!(
            shown(&slate),
            ["one two three four", "five six seven eight"],
            "the top line stayed as it was"
        );
    }

    #[test]
    fn a_full_slate_rolls_up_a_row_and_marks_the_history() {
        let mut slate = Slate::settled(
            &preview(1, "one two three four five six", "seven", false),
            &column(),
        );
        assert_eq!(shown(&slate), ["one two three four", "five six seven"]);
        let more = preview(
            2,
            "one two three four five six seven eight",
            "nine ten",
            false,
        );
        slate.step(1, Some(&more), false, true, FRAME, &column());
        assert_eq!(shown(&slate), ["five six seven eight", "nine ten"]);
        assert_eq!(slate.top(), 1);
        assert!(slate.roll.x > 0.9, "the lines start a row low");
        assert_eq!(slate.gone.len(), 1);
        assert_eq!(slate.gone[0].text, "one two three four");
        assert_eq!(
            slate.caret_x.x, 80.0,
            "the caret starts the new line at its end"
        );
        run(&mut slate, &more, 1.0);
        assert!(slate.roll.x == 0.0 && slate.gone.is_empty());
        assert_eq!(slate.rolled.x, 1.0);
        assert_eq!(slate.rows.x, 2.0, "never more than two rows");
    }

    #[test]
    fn a_rolling_window_keeps_the_write_row_when_the_top_line_is_cut() {
        let mut slate = Slate::settled(
            &preview(1, "one two three four five six", "seven", false),
            &column(),
        );
        // The window moved on: the text now starts inside the top line, and
        // one of its words was revised.
        let moved = preview(2, "three For five six seven", "eight", true);
        run(&mut slate, &moved, 1.0);
        assert_eq!(shown(&slate), ["three For", "five six seven eight"]);
        assert_eq!(slate.top(), 0, "the write row kept its place");
        assert!(slate.gone.is_empty());
        assert_eq!(slate.rolled.x, 1.0);

        let again = preview(3, "For five six seven eight", "nine", true);
        slate.step(1, Some(&again), false, true, FRAME, &column());
        assert_eq!(shown(&slate), ["five six seven eight", "nine"]);
        assert_eq!(slate.top(), 1);
        assert_eq!(slate.gone[0].text, "three For");
    }

    #[test]
    fn text_that_cannot_be_found_is_laid_out_afresh_in_place() {
        let mut slate = Slate::settled(&preview(1, "one two three", "four", false), &column());
        let other = preview(
            2,
            "completely different words now, enough for three whole lines of them",
            "",
            false,
        );
        run(&mut slate, &other, 1.0);
        assert_eq!(slate.lines.len(), ROWS);
        assert!(slate.lines.last().unwrap().text.ends_with("of them"));
        assert!(slate.gone.is_empty(), "replaced, not rolled");
        assert_eq!(slate.rolled.x, 1.0, "its start is left out");
    }

    #[test]
    fn only_the_words_new_to_a_preview_ink_in() {
        let mut slate = Slate::settled(&preview(1, "one two", "three", false), &column());
        assert_eq!(slate.ink.x, 1.0);
        let next = preview(2, "one two three", "four", false);
        slate.step(1, Some(&next), false, true, FRAME, &column());
        let line = &slate.lines[0];
        assert_eq!(&line.text[line.fresh..], "four");
        assert!(slate.ink.x < 0.2);
        let revised = preview(3, "one two", "free fall", false);
        slate.step(1, Some(&revised), false, true, FRAME, &column());
        let line = &slate.lines[0];
        assert_eq!(&line.text[line.fresh..], "free fall");
    }

    #[test]
    fn an_unbroken_run_is_cut_to_the_column() {
        let long = "a".repeat(47);
        let slate = Slate::settled(&preview(1, &format!("see {long}"), "", false), &column());
        assert_eq!(slate.lines.len(), ROWS);
        for line in slate.lines.iter().chain(&slate.gone) {
            assert!(line.width <= WIDTH, "{} overflows", line.text);
        }
        assert_eq!(slate.lines[1].text, "a".repeat(7), "the newest end shows");

        let cjk = "今日は良い天気ですね。明日の予定を確認して、チームに送ります。";
        let slate = Slate::settled(&preview(1, cjk, "", false), &column());
        assert_eq!(slate.lines.len(), 2);
        assert!(slate.lines.iter().all(|line| line.width <= WIDTH));
        assert!(
            slate
                .lines
                .iter()
                .all(|line| !line.text.starts_with(['。', '、'])),
            "a line never starts with a closing mark"
        );
        assert!(!slate.lines.iter().any(|line| line.text.contains(' ')));
    }

    #[test]
    fn it_undocks_once_the_pill_is_ready_and_docks_when_the_preview_goes() {
        let mut slate = Slate::default();
        let words = preview(1, "Okay", "so", false);
        for _ in 0..30 {
            slate.step(1, Some(&words), false, false, FRAME, &column());
        }
        assert_eq!(slate.presence.x, 0.0, "waits for the pill");
        run(&mut slate, &words, 1.5);
        assert!((slate.presence.x - 1.0).abs() < 1e-3);

        let mut t = 0.0;
        while t < 1.0 {
            slate.step(1, None, false, true, FRAME, &column());
            t += FRAME;
        }
        assert!(slate.docked());
        assert!(!slate.lines.is_empty(), "the leaving slate keeps its words");
    }

    #[test]
    fn a_new_recording_starts_on_a_clean_slate() {
        let mut slate = Slate::settled(
            &preview(4, "one two three four five six", "seven", true),
            &column(),
        );
        slate.step(1, None, false, true, FRAME, &column());
        assert_eq!(slate.presence.target, 0.0);
        let fresh = preview(1, "", "one two", false);
        slate.step(2, Some(&fresh), false, true, FRAME, &column());
        assert_eq!(shown(&slate), ["one two"]);
        assert_eq!(slate.top(), 0);
        assert_eq!((slate.rows.x, slate.rolled.x), (1.0, 0.0));
        assert_eq!(slate.presence.target, 1.0);

        // A generation bump resets even when no frame observes `preview=None`
        // and the new recording starts at the same `seq`.
        let restarted = preview(1, "", "batched restart", false);
        slate.step(3, Some(&restarted), false, true, FRAME, &column());
        assert_eq!(shown(&slate), ["batched restart"]);
        assert_eq!(slate.top(), 0);
        assert_eq!((slate.rows.x, slate.rolled.x), (1.0, 0.0));
    }

    #[test]
    fn the_final_pass_dims_it() {
        let words = preview(1, "Okay so", "", false);
        let mut slate = Slate::settled(&words, &column());
        let mut t = 0.0;
        while t < 1.0 {
            slate.step(1, Some(&words), true, true, FRAME, &column());
            t += FRAME;
        }
        assert_eq!(slate.dim.x, 1.0);
        assert!((slate.presence.x - 1.0).abs() < 1e-3);
    }
}
