//! `transcript.md`: only what was said, for reading on its own.

use super::text::{ends_sentence, format_clock, join_words, one_line, shared_reason};
use crate::capture::model::{Annotation, TimedText};

pub const TRANSCRIPT: &str = "transcript.md";
/// A pause this long starts a paragraph.
const PAUSE_MS: u64 = 2_000;
/// From this many characters on, the next sentence starts one.
const LONG_CHARS: usize = 400;

/// `None` when nothing was said.
pub fn transcript_markdown(annotation: &Annotation) -> Option<String> {
    let transcript = &annotation.transcript;
    let units = if transcript.words.is_empty() {
        &transcript.segments
    } else {
        &transcript.words
    };
    let mut parts: Vec<String> = paragraphs(units)
        .into_iter()
        .map(|part| format!("**{}** {}", format_clock(part[0].t0), join_words(part)))
        .collect();
    let text = transcript.text.trim();
    if parts.is_empty() && !text.is_empty() {
        parts.push(text.to_owned());
    }
    if parts.is_empty() {
        return None;
    }
    let title = match one_line(&annotation.title, 200) {
        title if title.is_empty() => "Recording".to_owned(),
        title => title,
    };
    let mut head = vec![format!("# {title}")];
    if let Some(reason) = &transcript.missing {
        head.push(format!(
            "This transcript is incomplete: {}",
            one_line(shared_reason(reason), 400)
        ));
    }
    Some([head, parts].concat().join("\n\n") + "\n")
}

/// Parts of the speech, each with something in it.
fn paragraphs(units: &[TimedText]) -> Vec<&[TimedText]> {
    let mut parts = Vec::new();
    let (mut start, mut length) = (0, 0);
    for (index, unit) in units.iter().enumerate() {
        if index > start {
            let last = &units[index - 1];
            let paused = unit.t0.saturating_sub(last.t1) >= PAUSE_MS;
            if paused || length >= LONG_CHARS && ends_sentence(&last.text) {
                parts.push(&units[start..index]);
                (start, length) = (index, 0);
            }
        }
        length += unit.text.chars().count() + 1;
    }
    parts.push(&units[start..]);
    parts.retain(|part| part.iter().any(|unit| !unit.text.trim().is_empty()));
    parts
}

#[cfg(test)]
mod tests {
    use super::super::fixture;
    use super::*;

    fn unit(t0: u64, text: &str) -> TimedText {
        TimedText {
            t0,
            t1: t0 + 200,
            text: text.into(),
        }
    }

    #[test]
    fn what_was_said_reads_as_paragraphs_with_their_times() {
        let mut annotation = fixture::annotation();
        annotation.transcript.words = [
            (400, "Okay,"),
            (700, "settings."),
            (1_000, "Next"),
            (65_000, "Then"),
            (65_300, "billing."),
        ]
        .map(|(t0, text)| unit(t0, text))
        .to_vec();
        assert_eq!(
            transcript_markdown(&annotation).unwrap(),
            "# Settings review\n\n**0:00** Okay, settings. Next\n\n**1:05** Then billing.\n"
        );
    }

    #[test]
    fn long_speech_is_split_after_a_sentence_and_loses_no_word() {
        let mut annotation = fixture::annotation();
        annotation.transcript.words = (0..400)
            .map(|n| unit(n * 250, if n % 10 == 9 { "end." } else { "word" }))
            .collect();
        let text = transcript_markdown(&annotation).unwrap();
        let parts: Vec<&str> = text.trim_end().split("\n\n").skip(1).collect();
        assert!(parts.len() > 3, "{text}");
        for part in &parts {
            assert!(part.ends_with("end."), "{part}");
            assert!(part.len() < LONG_CHARS + 80, "{part}");
        }
        let count = |what: &str| text.matches(what).count();
        assert_eq!((count("word"), count("end.")), (360, 40));
    }

    #[test]
    fn a_gap_is_said_at_the_top_and_silence_makes_no_file() {
        let mut annotation = fixture::annotation();
        annotation.title.clear();
        annotation.transcript.missing = Some("the provider timed out".into());
        let text = transcript_markdown(&annotation).unwrap();
        let mut lines = text.lines().filter(|line| !line.is_empty());
        assert_eq!(lines.next(), Some("# Recording"));
        let warning = "This transcript is incomplete: the provider timed out";
        assert_eq!(lines.next(), Some(warning));
        assert!(lines.next().unwrap().starts_with("**0:00** Okay,"));

        annotation.transcript.words.clear();
        annotation.transcript.segments.clear();
        let untimed = transcript_markdown(&annotation).unwrap();
        assert!(untimed.contains(annotation.transcript.text.trim()));
        annotation.transcript.text = " ".into();
        assert_eq!(transcript_markdown(&annotation), None);
    }
}
