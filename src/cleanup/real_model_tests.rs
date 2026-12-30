//! Opt-in checks against the published schema-3 bundle, through the warm
//! worker the daemon uses:
//!
//! ```sh
//! DICTATOR_CLEANUP_MODEL_DIR=/path/to/cleanup-v3 \
//!     cargo test cleanup::real_model -- --ignored --nocapture
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::*;

const WHISPER: &str = "whisper-large-v3-turbo";
const PARAKEET: &str = "parakeet-tdt-0.6b-v3";
const COHERE: &str = "cohere-transcribe-03-2026";
const STYLES: [CleanupStyle; 3] = [
    CleanupStyle::Prose,
    CleanupStyle::Casual,
    CleanupStyle::Notes,
];

fn bundle() -> PathBuf {
    let folder = std::env::var_os(MODEL_DIR_ENV)
        .filter(|folder| !folder.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {MODEL_DIR_ENV} to the unpacked cleanup-v3 bundle"));
    assert_eq!(bundle_problem(&folder), None, "{}", folder.display());
    folder
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

struct Warm {
    cleaner: Cleaner,
    glossary: Vec<String>,
}

impl Warm {
    fn new() -> Self {
        let cleaner = Cleaner::new(bundle());
        cleaner.warm();
        let started = Instant::now();
        while !cleaner.loaded() {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the model did not load"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        println!("warmed in {} ms", started.elapsed().as_millis());
        Self {
            cleaner,
            glossary: vec!["useState".into(), "CloudSync".into()],
        }
    }

    /// The text as pasted, timed against the warm budget's cap.
    fn clean(&self, text: &str, model: &str, style: CleanupStyle) -> String {
        let job = Job {
            style,
            model,
            language: "",
            glossary: &self.glossary,
        };
        let started = Instant::now();
        let cleaned = self.cleaner.clean(text, &job);
        let elapsed = started.elapsed();
        let pasted = cleaned.unwrap_or_else(|| text.to_owned());
        println!(
            "{model} {style:?} {:>4} ms: {text:?} -> {pasted:?}",
            elapsed.as_millis()
        );
        assert!(elapsed < budget::WARM_CAP + Duration::from_millis(50));
        pasted
    }
}

#[test]
#[ignore = "needs DICTATOR_CLEANUP_MODEL_DIR pointing at the published schema-3 bundle"]
fn the_published_bundle_loads_with_every_projection_folded() {
    let started = Instant::now();
    let runtime = v3::runtime::Runtime::load(&bundle()).expect("the bundle loads");
    println!(
        "loaded and warmed up in {} ms",
        started.elapsed().as_millis()
    );
    assert_eq!(runtime.config.expected_folded_matmuls, 45);
}

#[test]
#[ignore = "needs DICTATOR_CLEANUP_MODEL_DIR pointing at the published schema-3 bundle"]
fn a_cold_cleaner_answers_within_the_loading_budget() {
    let cleaner = Cleaner::new(bundle());
    let job = Job {
        style: CleanupStyle::Prose,
        model: WHISPER,
        language: "",
        glossary: &[],
    };
    let started = Instant::now();
    let cleaned = cleaner.clean("Um, so we can, uh, ship today.", &job);
    println!(
        "cold clean in {} ms: {cleaned:?}",
        started.elapsed().as_millis()
    );
    assert!(cleaned.is_some(), "the cold load overran its budget");
}

#[test]
#[ignore = "needs DICTATOR_CLEANUP_MODEL_DIR pointing at the published schema-3 bundle"]
fn the_real_model_removes_disfluencies_and_keeps_what_matters() {
    let warm = Warm::new();

    let text = warm.clean(
        "Um, so we can, uh, ship today.",
        WHISPER,
        CleanupStyle::Prose,
    );
    let heard = words(&text);
    assert!(!heard.contains(&"um".into()) && !heard.contains(&"uh".into()));
    assert!(text.contains("ship today"));

    let text = warm.clean(
        "Send the report on Tuesday, no wait, Wednesday.",
        WHISPER,
        CleanupStyle::Prose,
    );
    assert!(text.contains("Wednesday") && !text.contains("Tuesday"));

    let text = warm.clean(
        "Let's meet at two thirty tomorrow.",
        WHISPER,
        CleanupStyle::Prose,
    );
    assert!(text.contains("2:30"));

    let said = "Keep useState and --no-verify unchanged.";
    assert_eq!(warm.clean(said, WHISPER, CleanupStyle::Prose), said);

    let said = "We shipped it on Thursday.";
    assert_eq!(warm.clean(said, WHISPER, CleanupStyle::Prose), said);

    warm.clean("Let's meet at 1830.", WHISPER, CleanupStyle::Prose);
    warm.clean(
        "Switch the Cloud sync client to version two point one.",
        WHISPER,
        CleanupStyle::Prose,
    );

    let spanish = Job {
        style: CleanupStyle::Prose,
        model: WHISPER,
        language: "es",
        glossary: &[],
    };
    assert_eq!(warm.cleaner.clean("Um, so we ship.", &spanish), None);
}

#[test]
#[ignore = "needs DICTATOR_CLEANUP_MODEL_DIR pointing at the published schema-3 bundle"]
fn style_and_asr_policy_change_the_answer() {
    let warm = Warm::new();
    let unpunctuated = "um so the build is green we can ship today";
    let parakeet_prose = warm.clean(unpunctuated, PARAKEET, CleanupStyle::Prose);
    let parakeet_casual = warm.clean(unpunctuated, PARAKEET, CleanupStyle::Casual);
    let whisper_prose = warm.clean(unpunctuated, WHISPER, CleanupStyle::Prose);
    let whisper_casual = warm.clean(unpunctuated, WHISPER, CleanupStyle::Casual);
    for text in [
        &parakeet_prose,
        &parakeet_casual,
        &whisper_prose,
        &whisper_casual,
    ] {
        assert!(!words(text).contains(&"um".into()), "{text}");
    }
    assert_ne!(parakeet_prose, whisper_prose, "Parakeet text is punctuated");
    assert_ne!(parakeet_prose, parakeet_casual, "prose and casual differ");
}

/// Each line's first letter.
fn line_starts(text: &str) -> Vec<char> {
    text.lines()
        .filter_map(|line| line.chars().find(|c| c.is_alphabetic()))
        .collect()
}

#[test]
#[ignore = "needs DICTATOR_CLEANUP_MODEL_DIR pointing at the published schema-3 bundle"]
fn each_style_writes_the_tagged_text_its_own_way() {
    let warm = Warm::new();
    let said = [
        (
            COHERE,
            "Yeah, I'll text John about the iPhone order tomorrow.",
        ),
        (
            WHISPER,
            "Um, so I'm gonna call the dentist. Then, uh, buy milk. And book the flights.",
        ),
        (COHERE, "Shopping list: eggs, milk, and bread."),
        (
            PARAKEET,
            "um so the build is green we can ship today i'll tag the release",
        ),
        (
            PARAKEET,
            "i'm gonna call the dentist then buy milk and book the flights",
        ),
    ];
    for (model, text) in said {
        let [prose, casual, notes] = STYLES.map(|style| warm.clean(text, model, style));
        for styled in [&prose, &casual, &notes] {
            assert!(!words(styled).contains(&"um".into()), "{styled}");
        }

        assert!(
            line_starts(&prose).iter().all(|c| c.is_uppercase()),
            "{prose}"
        );
        assert!(prose.ends_with(['.', '!', '?', ':']), "{prose}");
        assert!(!words(&prose).contains(&"gonna".into()), "{prose}");
        assert!(!prose.contains("i'"), "{prose}");

        assert!(
            line_starts(&casual).iter().all(|c| c.is_lowercase()),
            "{casual}"
        );
        assert!(!casual.ends_with('.'), "{casual}");
        assert!(!casual.contains("I'"), "{casual}");

        assert!(!notes.ends_with('.'), "{notes}");
        assert!(
            line_starts(&notes).iter().all(|c| c.is_uppercase()),
            "{notes}"
        );
    }

    // An already-clean transcript the tagger leaves alone is still styled.
    let clean = "Yeah, I'll text John about the iPhone order tomorrow.";
    assert_eq!(
        warm.clean(clean, COHERE, CleanupStyle::Casual),
        "yeah i'll text John about the iPhone order tomorrow"
    );
    assert_eq!(
        warm.clean(
            "Shopping list: eggs, milk, and bread.",
            COHERE,
            CleanupStyle::Notes
        ),
        "Shopping list:\n- Eggs\n- Milk\n- Bread"
    );
    let notes = warm.clean(said[1].1, WHISPER, CleanupStyle::Notes);
    assert!(
        notes.lines().count() >= 2 && notes.lines().all(|line| line.starts_with("- ")),
        "{notes}"
    );
}

#[test]
#[ignore = "needs DICTATOR_CLEANUP_MODEL_DIR pointing at the published schema-3 bundle"]
fn formatted_versions_survive_cleanup_and_original_preserves_spoken_numbers() {
    use crate::glossary::{Aliases, Entry};
    let warm = Warm::new();
    let aliases = Aliases::new(&[Entry {
        term: "1Password".into(),
        aliases: vec!["one password".into()],
    }]);
    let terms = ["1Password".to_owned()];
    for model in [COHERE, WHISPER] {
        let job = Job {
            style: CleanupStyle::Prose,
            model,
            language: "",
            glossary: &terms,
        };
        for (spoken, expected, mode) in [
            (
                "Use Python three twelve for this.",
                "Python 3.12",
                NumberMode::Technical,
            ),
            (
                "Store it in one password.",
                "1Password",
                NumberMode::Technical,
            ),
            (
                "Let's meet at two thirty tomorrow.",
                "2:30",
                NumberMode::Technical,
            ),
            (
                "Let's meet at two thirty tomorrow.",
                "two thirty",
                NumberMode::Original,
            ),
            (
                "Use Python three twelve for this.",
                "Python three twelve",
                NumberMode::Original,
            ),
        ] {
            let formatted = format_text(spoken, &aliases, mode);
            let text = warm
                .cleaner
                .clean_with_mode(&formatted, &job, mode)
                .unwrap_or(formatted);
            assert!(text.contains(expected), "{model}: {spoken:?} -> {text:?}");
        }
    }
}
