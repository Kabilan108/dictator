//! Only accepted aliases rewrite a transcript. Suggested forms are never
//! inserted automatically, and providers receive preferred spellings alone.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use super::{Entry, normalize_term};

/// Spaced and joined digit-by-digit readings, ready for manual acceptance.
pub fn suggestions(term: &str) -> Vec<String> {
    const DIGITS: [&str; 10] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    if !term.contains(|c: char| c.is_ascii_digit()) {
        return Vec::new();
    }
    let mut reading = String::new();
    for c in term.chars() {
        if let Some(n) = c.to_digit(10) {
            reading.push(' ');
            reading.push_str(DIGITS[n as usize]);
            reading.push(' ');
        } else {
            reading.extend(c.to_lowercase());
        }
    }
    let spaced = reading.split_whitespace().collect::<Vec<_>>().join(" ");
    let joined = spaced.replace(' ', "");
    let mut forms = vec![spaced];
    if joined != forms[0] {
        forms.push(joined);
    }
    forms.retain(|form| normalize_term(form).is_ok());
    forms
}

#[derive(Clone, Debug)]
struct Rule {
    phrase: String,
    // None protects an existing multiword term (e.g. "Studio One") from
    // shorter aliases and number formatting without recasing it.
    replacement: Option<String>,
}

/// Leftmost, longest whole phrases. Never scan replacements for more matches.
#[derive(Clone, Debug, Default)]
pub struct Aliases {
    by_initial: HashMap<char, Vec<Rule>>,
}

impl Aliases {
    pub fn new(entries: &[Entry]) -> Self {
        let mut matcher = Self::default();
        for entry in entries {
            let Ok(term) = normalize_term(&entry.term) else {
                continue;
            };
            if term.contains(' ') {
                matcher.insert(&term, None);
            }
            for alias in &entry.aliases {
                matcher.insert(alias, Some(term.clone()));
            }
        }
        for rules in matcher.by_initial.values_mut() {
            rules.sort_by_key(|r| std::cmp::Reverse(r.phrase.len()));
        }
        matcher
    }

    fn insert(&mut self, phrase: &str, replacement: Option<String>) {
        let phrase: String = phrase.chars().flat_map(char::to_lowercase).collect();
        if let Some(first) = phrase.chars().next() {
            self.by_initial.entry(first).or_default().push(Rule {
                phrase,
                replacement,
            });
        }
    }

    /// Return the resolved text and the byte ranges of preferred spellings.
    /// A later pass can read a label like "Claude Opus" without rewriting it.
    pub(crate) fn resolve<'a>(&self, text: &'a str) -> (Cow<'a, str>, Vec<Range<usize>>) {
        let mut protected = Vec::new();
        if self.by_initial.is_empty() {
            return (Cow::Borrowed(text), protected);
        }
        let mut out = String::new();
        let mut cursor = 0;
        for (start, c) in text.char_indices() {
            if start < cursor || text[..start].ends_with(word_char) {
                continue;
            }
            let Some(rules) = self.by_initial.get(&c.to_lowercase().next().unwrap()) else {
                continue;
            };
            for rule in rules {
                let Some(matched) = rule.prefix(&text[start..]) else {
                    continue;
                };
                out.push_str(&text[cursor..start]);
                let from = out.len();
                out.push_str(rule.replacement.as_deref().unwrap_or(matched));
                protected.push(from..out.len());
                cursor = start + matched.len();
                break;
            }
        }
        if cursor == 0 {
            return (Cow::Borrowed(text), protected);
        }
        out.push_str(&text[cursor..]);
        (Cow::Owned(out), protected)
    }
}

fn word_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric() || c.general_category_group() == GeneralCategoryGroup::Mark
}

impl Rule {
    fn prefix<'a>(&self, text: &'a str) -> Option<&'a str> {
        // Count bytes in the original. Lowercasing can change UTF-8 length.
        let mut actual = text.chars();
        let mut expected = self.phrase.chars();
        while !expected.as_str().is_empty() {
            for c in actual.next()?.to_lowercase() {
                if Some(c) != expected.next() {
                    return None;
                }
            }
        }
        let rest = actual.as_str();
        (!rest.starts_with(word_char)).then(|| &text[..text.len() - rest.len()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(term: &str, aliases: &[&str]) -> Entry {
        Entry {
            term: term.into(),
            aliases: aliases.iter().copied().map(String::from).collect(),
        }
    }

    #[test]
    fn suggestions_use_digit_readings_and_skip_invalid_forms() {
        assert_eq!(suggestions("GPT5"), ["gpt five", "gptfive"]);
        assert_eq!(suggestions("IPv6"), ["ipv six", "ipvsix"]);
        assert_eq!(suggestions("S3"), ["s three", "sthree"]);
        assert_eq!(suggestions("2"), ["two"]);
        assert!(suggestions("NixOS").is_empty());
        assert!(suggestions(&"9".repeat(20)).is_empty());
    }

    #[test]
    fn only_whole_phrases_match_once_and_longest_wins() {
        let matcher = Aliases::new(&[
            entry("1Pass", &["one pass"]),
            entry(
                "1Password",
                &["one password", "onepassword", "one pass word"],
            ),
            entry("qEEG", &["cue EEG"]),
            entry("Other", &["1Password vault"]),
        ]);
        let text = "One pass word, ONE PASSWORD vault. 'OnePassWord' cue EEG's. Someone pass, _one pass, one passwords, one, password.";
        assert_eq!(
            matcher.resolve(text).0,
            "1Password, 1Password vault. '1Password' qEEG's. Someone pass, _one pass, one passwords, one, password."
        );
    }

    #[test]
    fn preserve_term_spans_and_apply_other_formatting_to_unmatched_text() {
        let matcher = Aliases::new(&[
            entry("Studio One", &["my studio"]),
            entry("PR", &[]),
            entry("DAW", &["studio"]),
            entry("Kelvin", &["kelvin scale"]),
        ]);
        let text = "Studio One, my studio, studio. PR thirty at Kelvin scale";
        assert_eq!(
            crate::cleanup::format_text(text, &matcher, crate::cleanup::NumberMode::Always),
            "Studio One, Studio One, DAW. PR 30 at Kelvin"
        );
    }
}
