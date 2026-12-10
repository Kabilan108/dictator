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
