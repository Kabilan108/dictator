//! Deterministic English number formatting, shared by previews and final text.
//! Read a complete number or leave it alone. In particular, the cleanup
//! tagger's clock grammar must never parse a version like "Python three twelve".

use std::ops::Range;

use super::itn;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NumberMode {
    Original,
    #[default]
    Technical,
    Always,
}

#[derive(Clone, Copy, PartialEq)]
enum Context {
    Prose,
    Label,
    Ambiguous,
    Version,
    Software,
}

const OPEN: &[char] = &['(', '[', '"', '“', '‘'];
const CLOSE: &[char] = &[',', '.', '!', '?', ':', ';', ')', ']', '"', '”', '’'];
const SPACE: &[char] = &[' ', '\t'];

fn context(before: &str) -> Context {
    // Never look back across a newline or sentence boundary.
    let mut words = before
        .rsplit(SPACE)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_start_matches(OPEN));
    let mut label = words.next();
    let numbered = label == Some("number");
    if numbered {
        label = words.next();
    }
    match label {
        Some("version" | "v" | "section") => Context::Version,
        Some("python" | "opus") => Context::Software,
        Some("request") if words.next() == Some("pull") => Context::Label,
        // "Give the user one password" describes a quantity, not a user ID.
        Some("user")
            if !numbered && matches!(words.next(), Some("the" | "a" | "each" | "every")) =>
        {
            Context::Prose
        }
        Some("issue" | "port" | "step" | "figure") if !numbered => {
            // "We need to port three" uses a verb. "Connect to port
            // eighty" and "go to issue twelve" still name references.
            match words.next() {
                Some(
                    "i" | "we" | "you" | "they" | "can" | "will" | "could" | "should" | "would"
                    | "must" | "let's" | "let’s" | "please",
                ) => Context::Prose,
                Some("to")
                    if matches!(
                        words.next(),
                        Some("need" | "want" | "have" | "plan" | "going" | "trying" | "able")
                    ) =>
                {
                    Context::Prose
                }
                _ => Context::Ambiguous,
            }
        }
        Some("user") if !numbered => Context::Ambiguous,
        Some(
            "pr" | "issue" | "port" | "sop" | "level" | "step" | "figure" | "paragraph" | "user"
            | "beta",
        ) => Context::Label,
        _ => Context::Prose,
    }
}

fn scale(word: &str) -> bool {
    matches!(word, "hundred" | "thousand" | "million" | "billion")
}

fn tens(word: &str) -> bool {
    itn::TENS.iter().any(|&(name, _)| name == word)
}

fn cardinal(word: &str) -> bool {
    itn::ones(word).is_some()
        || tens(word)
        || scale(word)
        || word
            .split_once('-')
            .is_some_and(|(left, right)| tens(left) && matches!(itn::ones(right), Some(1..=9)))
}

fn digits(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit())
}

/// A component of a version or identifier. Digits spoken individually
/// preserve leading zeroes. Only the integer grammar runs here.
fn component(words: &[String]) -> Option<String> {
    if let [word] = words
        && digits(word)
    {
        return Some(word.clone());
    }
    if words.len() > 1 && words.iter().all(|w| itn::is_digit_word(w)) {
        return words
            .iter()
            .map(|w| itn::ones(w).map(|n| char::from(b'0' + n as u8)))
            .collect();
    }
    itn::int_words(words).map(|n| n.to_string())
}

fn render(words: &[String], context: Context) -> Option<String> {
    if words.iter().any(|w| matches!(w.as_str(), "point" | "dot")) {
        let mut parts = words.split(|w| matches!(w.as_str(), "point" | "dot"));
        let major = component(parts.next()?)?;
        let mut result = major;
        for part in parts {
            // A scale applies to the whole amount. "Two point five million"
            // must never become "2.5000000".
            if part.iter().any(|w| scale(w)) {
                return None;
            }
            result.push('.');
            if matches!(part, [w] if w == "oh") {
                result.push('0');
            } else {
                result.push_str(&component(part)?);
            }
        }
        return Some(result);
    }
    // Only product names admit an implicit separator. "three twelve" in
    // prose may be a time, and "PR three one" is an identifier.
    if context == Context::Software
        && words.len() > 1
        && matches!(itn::ones(&words[0]), Some(1..=9))
        && !scale(&words[1])
    {
        let major = component(&words[..1])?;
        let minor = component(&words[1..])?;
        return Some(format!("{major}.{minor}"));
    }
    if context == Context::Prose {
        return itn::int_words(words).map(|n| n.to_string());
    }
    component(words)
}

// A possessive or an unsupported separator on the last word must not
// turn "PR thirty two's" into a reference to PR 30.
fn partial_number(token: &str) -> bool {
    token
        .split_once(|c: char| !c.is_alphanumeric())
        .is_some_and(|(first, _)| cardinal(first) || digits(first))
}

/// Returns the consumed length and replacement, if unambiguous. Consuming
/// even an invalid sequence prevents rewriting just its tail in Always mode.
fn candidate(text: &str, context: Context, mode: NumberMode) -> (usize, Option<String>) {
    let mut words = Vec::<String>::new();
    let mut end = 0;
    let mut range = false;
    let version = matches!(context, Context::Version | Context::Software);
    let mut iter = text.split(SPACE).filter(|w| !w.is_empty()).peekable();
    while let Some(token) = iter.next() {
        let word = token.trim_end_matches(CLOSE);
        let next = iter.peek().map(|s| s.trim_end_matches(CLOSE));
        let join =
            word == "and" && words.last().is_some_and(|w| scale(w)) && next.is_some_and(cardinal);
        let separator = (word == "point" || version && word == "dot")
            && next.is_some_and(|w| cardinal(w) || digits(w));
        // A shared scale makes "five to ten thousand" ambiguous. Consume
        // the whole range as one unsupported expression so neither end changes.
        let shared_scale = mode == NumberMode::Always
            && matches!(word, "or" | "to" | "and")
            && iter
                .clone()
                .map(|w| w.trim_end_matches(CLOSE))
                .take_while(|w| cardinal(w) || digits(w) || *w == "point")
                .any(scale);
        range |= shared_scale;
        if !cardinal(word) && !join && !separator && !shared_scale && !digits(word) {
            if partial_number(word)
                || matches!(word, "point" | "dot" | "and") && next.is_some_and(partial_number)
            {
                return (end, None);
            }
            // Don't convert just the first quantity in "issue two or three".
            if mode == NumberMode::Technical
                && context == Context::Ambiguous
                && matches!(word, "or" | "and" | "to")
                && next.is_some_and(|w| cardinal(w) || word != "to" && digits(w))
            {
                return (end, None);
            }
            // "Issue two refunds" uses a verb. Only format a possible
            // label before a clear break or a likely reference continuation.
            if mode == NumberMode::Technical
                && (context == Context::Ambiguous
                    || context == Context::Software && words.len() == 1)
                && !matches!(
                    word,
                    "and"
                        | "or"
                        | "is"
                        | "was"
                        | "in"
                        | "on"
                        | "from"
                        | "to"
                        | "for"
                        | "of"
                        | "before"
                        | "after"
                        | "please"
                )
            {
                return (end, None);
            }
            if context != Context::Prose
                && (matches!(word, "of" | "at") && words.len() == 1 && words[0] == "one"
                    || matches!(
                        word,
                        "more"
                            | "dot"
                            | "time"
                            | "times"
                            | "day"
                            | "days"
                            | "week"
                            | "weeks"
                            | "ago"
                            | "another"
                    ))
            {
                return (end, None);
            }
            break;
        }
        let tail = &text[end..];
        end += tail.len() - tail.trim_start_matches(SPACE).len() + word.len();
        words.extend(word.split('-').map(str::to_owned));
        if word.len() != token.len() {
            break;
        }
    }
    let replacement = if range
        || words.iter().all(|w| digits(w))
        || matches!(&words[..], [n, s, ..] if digits(n) && scale(s))
    {
        None
    } else {
        render(&words, context)
    };
    (end, replacement)
}

pub(super) fn format_numbers(text: &str, mode: NumberMode, protected: &[Range<usize>]) -> String {
    if mode == NumberMode::Original {
        return text.to_owned();
    }
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut base = 0;
    for line in lower.split_inclusive(['\n', '\r']) {
        let line_len = line.len();
        let line = line.trim_end_matches(['\n', '\r']);
        let mut offset = 0;
        let mut skip_amount = false;
        while offset < line.len() {
            let rest = line[offset..].trim_start_matches(SPACE);
            let Some(token) = rest.split(SPACE).next().filter(|t| !t.is_empty()) else {
                break;
            };
            let start = line.len() - rest.len();
            offset = start + token.len();
            let token = token.trim_start_matches(OPEN);
            let word = token.trim_end_matches(CLOSE);
            let from = offset - token.len();
            // Keep both endpoints of a range. "Between two thousand and
            // three thousand" is not one cardinal. Also skip unsupported
            // amounts as a whole ("point five million", "a hundred and twenty").
            if mode == NumberMode::Always
                && (matches!(word, "between" | "point")
                    || scale(word)
                    || skip_amount
                        && (cardinal(word) || digits(word) || matches!(word, "and" | "or" | "to")))
            {
                skip_amount = word == token;
                continue;
            }
            skip_amount = false;
            if (!cardinal(word) && !digits(word)) || word == "oh" || scale(word) {
                continue;
            }
            let before = &line[..start];
            let context = context(before);
            if context == Context::Prose && mode == NumberMode::Technical {
                continue;
            }
            let (consumed, replacement) = candidate(&line[from..], context, mode);
            offset = offset.max(from + consumed);
            // A standalone "one" is often a pronoun. Look for a unit,
            // range or list. "At one point ..." can also introduce a clause.
            if context == Context::Prose && word == "one" {
                let mut following = rest.split_ascii_whitespace().skip(1);
                let next = following.next().map(|s| s.trim_end_matches(CLOSE));
                let mut previous = before.split_ascii_whitespace().rev();
                let pronoun = matches!(
                    previous.next(),
                    Some("this" | "that" | "no" | "the" | "which")
                ) || previous.next() == Some("the");
                let quantity =
                    |w: &str| digits(w) || (cardinal(w) && !matches!(w, "one" | "oh") && !scale(w));
                let count = match (token, next) {
                    _ if pronoun => false,
                    ("one,", Some(w)) => quantity(w),
                    ("one", Some("or" | "to" | "in" | "and")) => following
                        .next()
                        .is_some_and(|s| quantity(s.trim_end_matches(CLOSE))),
                    ("one", Some(w)) => itn::is_amount_word(w),
                    _ => false,
                };
                if consumed == word.len() && !count
                    || next == Some("point")
                        && before
                            .split_ascii_whitespace()
                            .next_back()
                            .is_some_and(|w| w.trim_start_matches(OPEN) == "at")
                {
                    continue;
                }
            }
            // "Use the Python one" picks an alternative, not a release.
            if mode == NumberMode::Technical
                && context == Context::Software
                && word == "one"
                && consumed == word.len()
                && before.split_ascii_whitespace().rev().nth(1) == Some("the")
            {
                continue;
            }
            if let Some(value) = replacement {
                // Preserve the compact spelling of "v two dot one" used
                // by the cleanup model's developer-token pass.
                let compact = context == Context::Version
                    && value.contains('.')
                    && line[..from].ends_with("v ");
                let start = base + from - usize::from(compact);
                let next = protected.partition_point(|span| span.end <= start);
                if protected
                    .get(next)
                    .is_some_and(|span| span.start < base + from + consumed)
                {
                    continue;
                }
                out.push_str(&text[copied..start]);
                out.push_str(&value);
                copied = base + from + consumed;
            }
        }
        base += line_len;
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format_numbers(text: &str, mode: NumberMode) -> String {
        super::format_numbers(text, mode, &[])
    }

    #[test]
    fn technical_references() {
        for (spoken, written) in [
            (
                "Review PR thirty and close issue twelve.",
                "Review PR 30 and close issue 12.",
            ),
            (
                "PR number thirty two, pull request twenty-eight",
                "PR number 32, pull request 28",
            ),
            ("Step two: SOP thirty six", "Step 2: SOP 36"),
            ("level one and level 2", "level 1 and level 2"),
            ("Run on port eight thousand eighty.", "Run on port 8080."),
            ("Port eight oh eight zero", "Port 8080"),
            (
                "Connect to port eighty or port four four three.",
                "Connect to port 80 or port 443.",
            ),
            ("Go to issue twelve.", "Go to issue 12."),
            ("Forward port eighty to 8080.", "Forward port 80 to 8080."),
            ("user forty four", "user 44"),
            (
                "Open “PR\ttwenty eight.”\r\nSection seven point two.",
                "Open “PR\t28.”\r\nSection 7.2.",
            ),
            ("Try Python three twelve.", "Try Python 3.12."),
            ("Opus Five Five", "Opus 5.5"),
            ("version one point four", "version 1.4"),
            ("version two point oh", "version 2.0"),
            ("Python three point oh", "Python 3.0"),
            (
                "issue number two needs review",
                "issue number 2 needs review",
            ),
            ("Step two is to restart.", "Step 2 is to restart."),
            ("v two dot one", "v2.1"),
            (
                "section seven point two of the guide",
                "section 7.2 of the guide",
            ),
            ("version 2 dot twenty one dot zero", "version 2.21.0"),
            ("Python three point eleven", "Python 3.11"),
            ("PR zero two seven", "PR 027"),
            ("PR one hundred and twenty-four", "PR 124"),
        ] {
            assert_eq!(format_numbers(spoken, NumberMode::Original), spoken);
            for mode in [NumberMode::Technical, NumberMode::Always] {
                assert_eq!(format_numbers(spoken, mode), written, "{spoken}");
                assert_eq!(format_numbers(written, mode), written);
            }
        }
    }

    #[test]
    fn technical_leaves_prose_and_ambiguous_numbers_alone() {
        for spoken in [
            "Can you review PR one more time?",
            "Please issue one of these.",
            "We need to port three modules.",
            "We need to port three to Rust.",
            "Can you issue one or two refunds?",
            "Show a new user two or three screens.",
            "Step two or three feet to the left.",
            "Issue two to four refunds.",
            "I figure ten is enough.",
            "Let's issue one before Friday.",
            "We will issue two in the morning.",
            "version one point five thousand",
            "Can you issue two refunds?",
            "I figure ten people will come.",
            "Step two feet to the left.",
            "Show a new user three screens.",
            "Write a Python one liner.",
            "Check each section one at a time.",
            "Try the Python one.",
            "Give the user one password per account.",
            "v two dot com",
            "I closed the issue two days ago.",
            "Open one password and one pass.",
            "Meet me at three twelve.",
            "I have three options and two examples.",
            "PR: thirty. PR, three. PR\nthirty.",
            "Only the third, all three and one of them.",
            "PR30 and PR 30. Python 3.12. 1Password.",
            "prerelease thirty or .pr thirty",
            "PR twelve thirty",
            "PR thirty-year-old",
            "Mail pr@one.com or open https://one.dev",
        ] {
            assert_eq!(format_numbers(spoken, NumberMode::Technical), spoken);
        }
    }

    #[test]
    fn unsupported_endings_do_not_leave_partial_numbers() {
        for text in [
            "Merge PR thirty two's branch.",
            "PR thirty two—the big one",
            "PR thirty two/three",
            "PR thirty two…",
            "PR one hundred and twenty-four’s diff",
            "version one point four's notes",
            "version one point four-beta",
            "Python three twelve's typing",
        ] {
            for mode in [NumberMode::Technical, NumberMode::Always] {
                assert_eq!(format_numbers(text, mode), text);
            }
        }
    }

    #[test]
    fn always_keeps_pronouns_and_numeric_scales() {
        for text in [
            "No one knows.",
            "Take the big one.",
            "That's the one I want.",
            "One of them.",
            "Help one another.",
            "20 million users",
            "I like this one better than that one.",
            "Which one should I pick?",
            "Use the second one instead.",
            "The big one is broken.",
            "At one point two people left.",
            "(At one point two people left.)",
            "The loan is at one point five percent.",
            "We are at one point two million users.",
            "We raised two point five million dollars.",
            "Three point two billion.",
            "First, fix this one. Second, restart the daemon.",
            "Use the big one, second only to mine.",
            "Two or three hundred people.",
            "Five to ten thousand dollars.",
            "Five to ten thousand.",
            "A hundred and twenty people.",
            "Point five million dollars.",
            "Between two thousand and three thousand dollars.",
            "Between five hundred and two thousand people.",
            "Between five and ten thousand dollars.",
            "The big one in 2024 failed.",
            "One to one mapping.",
            "One and one.",
            "Take that one, oh wait.",
            "Send that one to 8080.",
            "Two to three point five million dollars.",
            "Two point five to three point five million dollars.",
            "A hundred or two people.",
        ] {
            assert_eq!(format_numbers(text, NumberMode::Always), text);
        }
        assert_eq!(
            format_numbers("Please wait one hour.", NumberMode::Always),
            "Please wait 1 hour."
        );
    }

    #[test]
    fn always_formats_bare_cardinals_without_damaging_existing_numbers() {
        assert_eq!(
            format_numbers(
                "Two examples, five hundred and one things, twenty-five! One point zero five.",
                NumberMode::Always
            ),
            "2 examples, 501 things, 25! 1.05."
        );
        assert_eq!(
            format_numbers(
                "One, two, three. One or two days. One in ten users.",
                NumberMode::Always
            ),
            "1, 2, 3. 1 or 2 days. 1 in 10 users."
        );
        assert_eq!(
            format_numbers(
                "Send this one to two people. No one in ten years.",
                NumberMode::Always
            ),
            "Send this one to 2 people. No one in 10 years."
        );
        let preserved =
            "Meet me at three twelve. 003, --one, version 1.2.3, 10:30, x_two, one@example.org";
        assert_eq!(format_numbers(preserved, NumberMode::Always), preserved);
    }
}
