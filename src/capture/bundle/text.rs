//! Clock times, joined words and app-provided names as the summary writes them.
//!
//! Ported from Hex cf8a0e942 `crates/router/src/model.rs`,
//! `crates/capture/src/{keyframes,transcribe}.rs` and
//! `crates/capture/src/sketch/summary_text.rs` (MIT; see `LICENSE`).

use crate::capture::model::TimedText;

/// Longest app or window title the summary shows.
const NAME_CHARS: usize = 60;

/// A pause this long ends a clause.
pub const CLAUSE_GAP_MS: u64 = 1_500;

const SENTENCE_END: [char; 10] = ['.', '!', '?', ';', ':', '。', '！', '？', '；', '：'];

/// `M:SS`.
pub fn format_clock(ms: u64) -> String {
    let seconds = ms / 1_000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// `M:SS.mmm`.
pub fn format_clock_ms(ms: u64) -> String {
    format!("{}.{:03}", format_clock(ms), ms % 1_000)
}

/// Reads `M:SS`, `H:MM:SS`, `SS`, `SS.mmm`, `12s` or `1500ms`, with or without
/// a fraction on the seconds.
pub fn parse_clock_ms(input: &str) -> Option<u64> {
    let input = input.trim();
    if let Some((rest, seconds)) = input.rsplit_once(':') {
        let minutes = match rest.split_once(':') {
            Some((hours, minutes)) => hours
                .parse::<u64>()
                .ok()?
                .checked_mul(60)?
                .checked_add(minutes.parse().ok()?)?,
            None => rest.parse().ok()?,
        };
        return minutes
            .checked_mul(60_000)?
            .checked_add(seconds_ms(seconds)?);
    }
    if let Some(ms) = input.strip_suffix("ms") {
        return ms.trim().parse().ok();
    }
    seconds_ms(input.strip_suffix('s').unwrap_or(input))
}

fn seconds_ms(seconds: &str) -> Option<u64> {
    let ms = (seconds.parse::<f64>().ok()? * 1_000.0).round();
    (ms.is_finite() && ms >= 0.0 && ms < u64::MAX as f64).then_some(ms as u64)
}

/// Text from outside on one line, cut to `max` characters, with brackets
/// escaped so a window title can't forge the summary's `[…]` header.
pub fn one_line(raw: &str, max: usize) -> String {
    let line: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let squashed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let escaped = squashed.replace('[', "\\[").replace(']', "\\]");
    if escaped.chars().count() <= max {
        return escaped;
    }
    let cut: String = escaped.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// An app's name or a window's title.
pub fn name(raw: &str) -> String {
    one_line(raw, NAME_CHARS)
}

fn without_closers(word: &str) -> &str {
    word.trim_end_matches(['"', '\'', '”', '’', ')', ']'])
}

pub fn ends_sentence(word: &str) -> bool {
    without_closers(word).ends_with(SENTENCE_END)
}

/// Whether `word`, the `clause_words`th of its clause, ends that clause.
pub fn ends_clause(word: &str, clause_words: usize) -> bool {
    ends_sentence(word) || (clause_words >= 3 && without_closers(word).ends_with(','))
}

/// Whether a transcript unit joins the text before it without a space: a
/// punctuation token, or a split contraction such as `'s`.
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

pub fn join_words<'a>(words: impl IntoIterator<Item = &'a TimedText>) -> String {
    let mut text = String::new();
    for word in words {
        let unit = word.text.trim();
        if unit.is_empty() {
            continue;
        }
        if !text.is_empty() && !closes_previous_word(unit) && !text.ends_with(['(', '[', '“']) {
            text.push(' ');
        }
        text.push_str(unit);
    }
    text
}

/// Letters and digits only, lowercase, for matching text to words.
pub fn normalized(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub fn quoted(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        String::new()
    } else {
        format!("“{text}”")
    }
}

/// Whether `text` holds an absolute path. Links to servers and words such as
/// "and/or" are none.
pub fn names_a_path(text: &str) -> bool {
    text.match_indices('/').any(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + 1..]);
        if before.ends_with("file:") {
            return true;
        }
        let in_a_link = before.ends_with(":/") || before.ends_with(':') && after.starts_with('/');
        let starts = before
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && !"-_.%)]}".contains(c));
        let goes_on = after.chars().next().is_some_and(|c| !c.is_whitespace());
        starts && goes_on && !in_a_link
    })
}

/// Why there is no transcript, for a text that leaves this machine. Where a
/// path ends in a sentence cannot be told, so nothing of one that has any is
/// kept.
pub fn shared_reason(reason: &str) -> &str {
    if names_a_path(reason) {
        "transcription could not start or finish. The details are on the machine it was recorded on"
    } else {
        reason
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_are_taken_for_paths() {
        for path in [
            "/home/a b/config.json is not valid JSON",
            "could not read ~/x",
            "open “/etc/x”: denied",
            "unix:/run/user/1000/bus",
            "see file:///tmp/a",
            "config: (/a)",
        ] {
            assert!(names_a_path(path), "{path}");
            assert!(!shared_reason(path).contains('/'));
        }
        for other in [
            "",
            "the provider refused the API key (status 401/403)",
            "error sending request for url (https://api.test/v1/audio)",
            "and/or, 3 / 4",
        ] {
            assert!(!names_a_path(other), "{other}");
            assert_eq!(shared_reason(other), other);
        }
    }

    #[test]
    fn clocks_parse_in_every_form_an_agent_writes() {
        for (text, ms) in [
            ("0:12", 12_000),
            ("1:02.5", 62_500),
            ("1:00:01", 3_601_000),
            ("21", 21_000),
            ("21.25", 21_250),
            ("3s", 3_000),
            ("1500ms", 1_500),
        ] {
            assert_eq!(parse_clock_ms(text), Some(ms), "{text}");
        }
        for text in [
            "",
            "-1",
            "NaN",
            "inf",
            "the width",
            "1:x",
            "99999999999999999999:00",
        ] {
            assert_eq!(parse_clock_ms(text), None, "{text}");
        }
    }

    #[test]
    fn names_stay_on_one_line_and_cannot_close_the_header() {
        assert_eq!(name("a\nb\t[c]"), "a b \\[c\\]");
        assert_eq!(one_line(&"é".repeat(70), 60).chars().count(), 60);
    }

    #[test]
    fn split_punctuation_and_contractions_join_the_word_before() {
        let words: Vec<TimedText> = ["It", "'s", "here", ",", "in", ".env", "."]
            .iter()
            .map(|text| TimedText {
                t0: 0,
                t1: 0,
                text: (*text).into(),
            })
            .collect();
        assert_eq!(join_words(&words), "It's here, in .env.");
    }
}
