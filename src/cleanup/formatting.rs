//! One immutable snapshot for the preview, final paste or retry. The glossary
//! sent to the provider has no aliases. Only this local formatter sees them.
use std::path::Path;
use std::sync::Arc;

use tracing::warn;

use super::{Cleaner, Job, NumberMode, load_number_mode, numbers};
use crate::glossary::{self, Aliases};
use crate::utils::CleanupStyle;

/// The tester and previews use the same deterministic pass as a dictation.
/// Match aliases first, so even Always can distinguish "one password" from 1.
pub fn format_text(text: &str, aliases: &Aliases, mode: NumberMode) -> String {
    let (resolved, protected) = aliases.resolve(text);
    numbers::format_numbers(&resolved, mode, &protected)
}

#[derive(Default)]
pub(crate) struct Formatting {
    style: Option<CleanupStyle>,
    mode: NumberMode,
    aliases: Aliases,
    terms: Vec<String>,
}

impl Formatting {
    pub(crate) fn load(runtime: &Path, style: Option<CleanupStyle>) -> Self {
        let mode = load_number_mode(runtime).unwrap_or_else(|err| {
            warn!(%err, "ignoring invalid number formatting setting");
            NumberMode::default()
        });
        let entries = glossary::load_entries(&glossary::glossary_path())
            .unwrap_or_else(|err| {
                warn!(%err, "ignoring unreadable glossary");
                None
            })
            .unwrap_or_default();
        Self {
            style,
            mode,
            aliases: Aliases::new(&entries),
            terms: entries.into_iter().map(|entry| entry.term).collect(),
        }
    }

    pub(crate) fn preview(&self, text: &str) -> String {
        format_text(text, &self.aliases, self.mode)
    }

    pub(super) fn finish(&self, cleaner: &Cleaner, text: &str, model: &str) -> Option<String> {
        // Resolve versions before the tagger can interpret them as times.
        let formatted = self.preview(text);
        let cleaned = self.style.and_then(|style| {
            cleaner.clean_with_mode(
                &formatted,
                &Job {
                    style,
                    model,
                    language: "",
                    glossary: &self.terms,
                },
                self.mode,
            )
        });
        let result = cleaned.unwrap_or(formatted);
        (result != text).then_some(result)
    }

    pub(crate) async fn finalize(
        self: Arc<Self>,
        cleaner: Arc<Cleaner>,
        text: &str,
        model: String,
    ) -> Option<String> {
        let text = text.to_owned();
        tokio::task::spawn_blocking(move || self.finish(&cleaner, &text, &model))
            .await
            .unwrap_or_else(|err| {
                warn!(%err, "formatting task failed; keeping the words as heard");
                None
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glossary::Entry;

    #[test]
    fn glossary_matches_supply_context_but_keep_their_own_spelling() {
        let aliases = Aliases::new(&[
            Entry {
                term: "Claude Opus".into(),
                aliases: vec![],
            },
            Entry {
                term: "pull request".into(),
                aliases: vec![],
            },
            Entry {
                term: "PR".into(),
                aliases: vec!["pee are".into()],
            },
            Entry {
                term: "Python".into(),
                aliases: vec!["pie thon".into()],
            },
            Entry {
                term: "Studio One".into(),
                aliases: vec!["my studio".into()],
            },
        ]);
        for (input, expected) in [
            ("Review pull request thirty.", "Review pull request 30."),
            ("Try Claude Opus five five.", "Try Claude Opus 5.5."),
            ("Review pee are thirty.", "Review PR 30."),
            ("Try pie thon three twelve.", "Try Python 3.12."),
            ("my studio and Studio One", "Studio One and Studio One"),
        ] {
            for mode in [NumberMode::Technical, NumberMode::Always] {
                assert_eq!(format_text(input, &aliases, mode), expected);
            }
        }
    }

    #[test]
    fn a_missing_or_disabled_tagger_cannot_disable_aliases_or_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let cleaner = Cleaner::new(dir.path().to_owned());
        let mut formatting = Formatting {
            aliases: Aliases::new(&[Entry {
                term: "1Password".into(),
                aliases: vec!["one password".into()],
            }]),
            ..Default::default()
        };
        let input = "Open one password and review PR thirty.";
        for style in [None, Some(CleanupStyle::Prose)] {
            formatting.style = style;
            for (mode, expected) in [
                (NumberMode::Technical, "Open 1Password and review PR 30."),
                (NumberMode::Always, "Open 1Password and review PR 30."),
                (NumberMode::Original, "Open 1Password and review PR thirty."),
            ] {
                formatting.mode = mode;
                assert_eq!(formatting.preview(input), expected);
                assert_eq!(
                    formatting.finish(&cleaner, input, "mock").as_deref(),
                    Some(expected)
                );
                assert_eq!(formatting.finish(&cleaner, expected, "mock"), None);
            }
        }
    }
}
