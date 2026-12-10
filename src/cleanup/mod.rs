//! On-device transcript cleanup with Hex Cleanup Tagger v3.1.
//!
//! Ported from Hex (<https://github.com/anomalyco/hex>,
//! `src/dictation/cleanup/`), Copyright (c) 2026 Christopher Langton, under
//! the MIT License in `LICENSE` next to this file. Only the schema-3 ONNX path
//! is ported: no schema-2 decoding, Core ML bridge, evaluator or downloader.
//!
//! A small encoder reads each line of an English transcript and tags
//! fillers, false starts and self-corrections for deletion, punctuation and
//! casing edits at the seams they leave, and spoken numbers, emails, links,
//! units and code for closed-grammar formatting. Permanent safety vetoes keep
//! glossary terms, negations, digits and code whatever the model says, and
//! deterministic passes then join glossary compounds and tidy emails and
//! developer tokens. Hex's rule-based dictation style (`style`) then writes
//! the tagged text as Prose, Casual or Notes, whether or not the tagger
//! changed it. A missing model, a late answer or any failure keeps the
//! transcript exactly as heard, with no style applied.

mod atoms;
mod bpe;
mod budget;
mod clock;
mod crf;
mod decode;
mod guard;
mod itn;
mod onnx;
mod post;
mod safety;
mod settings;
mod style;
mod tagger;
mod v3;

#[cfg(test)]
mod real_model_tests;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::utils::{CleanupConfig, CleanupStyle, DATA_DIR};
use atoms::Atoms;
use budget::Budget;
use decode::Action;
use guard::ProtectedTerms;

pub use settings::{CleanupSettings, effective_settings, load_settings, save_settings};
pub use v3::config::Asr;

/// Overrides where the model bundle is read from.
pub const MODEL_DIR_ENV: &str = "DICTATOR_CLEANUP_MODEL_DIR";

/// How long a loaded model may sit unused before it is freed.
const IDLE_UNLOAD: Duration = Duration::from_secs(5 * 60);

/// The bundle folder: `DICTATOR_CLEANUP_MODEL_DIR`, then
/// `cleanup.model_dir`, then `$XDG_DATA_HOME/dictator/models/cleanup-v3`.
pub fn model_dir(config: &CleanupConfig) -> PathBuf {
    resolve_model_dir(
        std::env::var_os(MODEL_DIR_ENV),
        config.model_dir.as_deref(),
        &DATA_DIR,
    )
}

fn resolve_model_dir(env: Option<OsString>, configured: Option<&str>, data_dir: &Path) -> PathBuf {
    if let Some(folder) = env.filter(|folder| !folder.is_empty()) {
        return PathBuf::from(folder);
    }
    if let Some(folder) = configured
        .map(str::trim)
        .filter(|folder| !folder.is_empty())
    {
        return PathBuf::from(folder);
    }
    data_dir.join("models").join("cleanup-v3")
}

/// Why the bundle in `folder` cannot load, or `None` when its files are in
/// place and its `runtime.json` is a schema-3 config this decoder reads.
pub fn bundle_problem(folder: &Path) -> Option<String> {
    use v3::runtime::{MODEL, RUNTIME, TOKENIZER};
    let missing: Vec<&str> = [RUNTIME, TOKENIZER, MODEL]
        .into_iter()
        .filter(|name| !folder.join(name).is_file())
        .collect();
    if missing.len() == 3 {
        return Some("the cleanup model is not installed".to_string());
    }
    if !missing.is_empty() {
        return Some(format!(
            "the cleanup model folder is missing {}",
            missing.join(", ")
        ));
    }
    match std::fs::read_to_string(folder.join(RUNTIME)) {
        Ok(json) => v3::config::Config::parse(&json).err(),
        Err(error) => Some(format!("could not read the cleanup {RUNTIME}: {error}")),
    }
}

/// Parakeet transcribes without punctuation. Every other provider model
/// (Whisper, gpt-4o-transcribe, Cohere Transcribe) punctuates as it goes, so
/// it gets the conservative punctuated-ASR policy Hex calls `qwen3`.
pub fn asr_for_model(model: &str) -> Asr {
    if model.to_ascii_lowercase().contains("parakeet") {
        Asr::Parakeet
    } else {
        Asr::Qwen3
    }
}

/// Whether the tagger reads a transcript in `language`. It only knows
/// English: an empty language (the provider's default, English for
/// dictation) or an `en` tag runs it; any other language stays as heard.
pub fn applies_to(language: &str) -> bool {
    let language = language.trim();
    language.is_empty()
        || language
            .split(['-', '_'])
            .next()
            .is_some_and(|primary| primary.eq_ignore_ascii_case("en"))
}

/// The glossary's terms, which cleanup protects and joins. A missing or
/// unreadable glossary protects nothing.
pub fn glossary_terms() -> Vec<String> {
    match crate::glossary::load(&crate::glossary::glossary_path()) {
        Ok(terms) => terms.unwrap_or_default(),
        Err(error) => {
            warn!(err = %format!("{error:#}"), "cleanup ignores the unreadable glossary");
            Vec::new()
        }
    }
}

/// Whether cleanup can run, as the process that runs it sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupStatus {
    pub enabled: bool,
    pub style: CleanupStyle,
    pub model_dir: String,
    /// Why the model cannot load; empty when its files are in place.
    #[serde(default)]
    pub problem: String,
    /// Whether the model is loaded and warm.
    #[serde(default)]
    pub loaded: bool,
}

/// One transcript's cleanup, as the recording's settings asked for it.
pub struct Job<'a> {
    pub style: CleanupStyle,
    /// The provider's model id, which picks the punctuation policy.
    pub model: &'a str,
    /// The language the provider was asked for; empty means English.
    pub language: &'a str,
    pub glossary: &'a [String],
}

/// Why a transcript that asked for a cleanup stays as heard.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Skip {
    /// The model's answer was not there by the deadline.
    Late,
    /// The model folder does not hold the bundle.
    NotInstalled,
    /// The model could not load or run.
    Failed(String),
}

impl Skip {
    fn reason(&self) -> String {
        match self {
            Self::Late => "the cleanup exceeded its time budget".into(),
            Self::NotInstalled => "the cleanup model is not installed".into(),
            Self::Failed(why) => why.clone(),
        }
    }
}

/// The cleanup model on its warm worker thread.
pub struct Cleaner {
    folder: PathBuf,
    tagger: tagger::Tagger<Onnx>,
}

impl Cleaner {
    pub fn new(folder: PathBuf) -> Self {
        Self {
            tagger: tagger::Tagger::new(Onnx {
                folder: folder.clone(),
            }),
            folder,
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Loads the model in the background, so the next transcript finds it
    /// warm. Returns at once.
    pub fn warm(&self) {
        self.tagger.warm();
    }

    /// Frees the loaded model once the worker finishes what it is doing.
    pub fn release(&self) {
        self.tagger.release();
    }

    pub fn loaded(&self) -> bool {
        self.tagger.loaded()
    }

    pub fn status(&self, settings: CleanupSettings) -> CleanupStatus {
        CleanupStatus {
            enabled: settings.enabled,
            style: settings.style,
            model_dir: self.folder.display().to_string(),
            problem: bundle_problem(&self.folder).unwrap_or_default(),
            loaded: self.loaded(),
        }
    }

    /// A dictation's transcript from `model` cleaned in `style`, with the
    /// glossary as it is now, or `None` when it stays as heard. Dictator asks
    /// providers for their default language, which the tagger reads as
    /// English.
    pub fn clean_dictation(&self, text: &str, style: CleanupStyle, model: &str) -> Option<String> {
        let glossary = glossary_terms();
        self.clean(
            text,
            &Job {
                style,
                model,
                language: "",
                glossary: &glossary,
            },
        )
    }

    /// The cleaned and styled transcript, or `None` when it stays as heard:
    /// not English, nothing said, nothing to change, or no answer in time.
    /// Blocks for at most the time budget.
    pub fn clean(&self, text: &str, job: &Job<'_>) -> Option<String> {
        if !applies_to(job.language) {
            debug!(
                language = job.language,
                "cleanup skipped for a language other than English"
            );
            return None;
        }
        if text.trim().is_empty() {
            return None;
        }
        let terms = job.glossary.iter().map(String::as_str);
        let protected = ProtectedTerms::new(terms.clone());
        let compounds = post::CompoundVocabulary::new(terms);
        let budget = Budget::for_text(text, self.tagger.loaded());
        let asr = asr_for_model(job.model);
        let casual = job.style == CleanupStyle::Casual;
        let cleaned = clean_with_lines(text, &protected, &compounds, budget, |lines, deadline| {
            self.tagger.score(
                lines
                    .into_iter()
                    .map(|text| Input { text, asr, casual })
                    .collect(),
                deadline,
            )
        })
        .ok()?;
        styled(text, &cleaned, job)
    }
}

/// The tagger's answer in the job's style, or `None` when that reads as
/// heard (spaces around the transcript aside). Runs on every answer, so a
/// transcript the tagger left alone is still styled.
fn styled(heard: &str, tagged: &str, job: &Job<'_>) -> Option<String> {
    let styled = style::format(tagged, job.style, style_language(job.language));
    (styled != heard.trim()).then_some(styled)
}

/// The language the style pass reads: Dictator's default (empty) language is
/// English, which the style's English-only rules need named.
fn style_language(language: &str) -> &str {
    let language = language.trim();
    if language.is_empty() { "en" } else { language }
}

/// One line for the model, with the policy it is read under.
struct Input {
    text: String,
    asr: Asr,
    casual: bool,
}

/// One line's answer: each atom's logits, and how to decode them.
struct Scored {
    logits: Vec<v3::Logits>,
    config: Arc<v3::config::Config>,
    asr: Asr,
}

impl Scored {
    fn render(
        &self,
        text: &str,
        protected: &ProtectedTerms,
        compounds: &post::CompoundVocabulary,
    ) -> Result<(String, Vec<Action>, usize), String> {
        let (rendered, states, restored) = v3::decode(
            &Atoms::new(text),
            &self.logits,
            &self.config,
            self.asr,
            protected,
        )?;
        let actions = states.into_iter().map(v3::action).collect();
        Ok((compounds.join(&rendered), actions, restored))
    }
}

/// The schema-3 bundle in one folder, run through Tract.
#[derive(Clone)]
struct Onnx {
    folder: PathBuf,
}

impl tagger::Runtime for Onnx {
    type Model = v3::runtime::Runtime;
    type Input = Input;
    type Output = Scored;

    fn load(&self) -> Result<Self::Model, Skip> {
        let started = Instant::now();
        match v3::runtime::Runtime::load(&self.folder) {
            Ok(model) => {
                info!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    folder = %self.folder.display(),
                    "cleanup model loaded"
                );
                Ok(model)
            }
            Err(Skip::Failed(error)) => {
                warn!(%error, folder = %self.folder.display(), "could not load the cleanup model");
                Err(Skip::Failed(error))
            }
            Err(skip) => Err(skip),
        }
    }

    fn run_before(model: &Self::Model, input: &Input, deadline: Instant) -> Result<Scored, String> {
        let words = Atoms::new(&input.text).model_words();
        let logits = model.score(&words, input.asr, input.casual, Some(deadline))?;
        Ok(Scored {
            logits,
            config: model.config.clone(),
            asr: input.asr,
        })
    }

    fn idle(&self) -> Option<Duration> {
        Some(IDLE_UNLOAD)
    }
}

/// How many words one cleanup removed, by what they were, and how many the
/// guards kept.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Removed {
    fillers: usize,
    openers: usize,
    restarts: usize,
    corrections: usize,
    protected: usize,
}

/// One cleanup with its model and time budget handed in: the cleaned text,
/// or why the words stay as heard. `score` answers each line by the
/// deadline it is given. Logs counts and timing, never the words.
fn clean_with_lines(
    text: &str,
    protected: &ProtectedTerms,
    compounds: &post::CompoundVocabulary,
    budget: Budget,
    score: impl FnOnce(Vec<String>, Instant) -> Result<Vec<Scored>, Skip>,
) -> Result<String, String> {
    let started = Instant::now();
    let deadline = started + budget.duration();
    let outcome = tagged(text, protected, compounds, deadline, score);
    let latency_ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok((cleaned, words, changed, removed)) => {
            info!(
                latency_ms,
                words,
                changed_lines = changed,
                fillers = removed.fillers,
                openers = removed.openers,
                restarts = removed.restarts,
                corrections = removed.corrections,
                protected = removed.protected,
                "dictation cleanup completed"
            );
            Ok(cleaned)
        }
        Err(skip) => {
            let reason = match skip {
                Skip::Late => budget.late(),
                _ => skip.reason(),
            };
            let budget_ms = budget.duration().as_millis() as u64;
            if skip == Skip::NotInstalled {
                debug!(%reason, "dictation cleanup kept the words as heard");
            } else {
                warn!(
                    latency_ms,
                    budget_ms,
                    %reason,
                    "dictation cleanup kept the words as heard"
                );
            }
            Err(reason)
        }
    }
}

/// The cleaned text, how many words were heard, how many lines changed,
/// and what went. Each line is cleaned on its own and keeps the space
/// around it, so line breaks stay where they are.
fn tagged(
    text: &str,
    protected: &ProtectedTerms,
    compounds: &post::CompoundVocabulary,
    deadline: Instant,
    score: impl FnOnce(Vec<String>, Instant) -> Result<Vec<Scored>, Skip>,
) -> Result<(String, usize, usize, Removed), Skip> {
    let lines: Vec<(&str, usize)> = text
        .split('\n')
        .map(|line| (line, line.split_whitespace().count()))
        .collect();
    let asked: Vec<String> = lines
        .iter()
        .filter(|(_, words)| *words != 0)
        .map(|(line, _)| (*line).to_owned())
        .collect();
    let heard = lines.iter().map(|(_, words)| *words).sum();
    if asked.is_empty() {
        return Ok((text.to_owned(), 0, 0, Removed::default()));
    }
    let count = asked.len();
    let scores = score(asked, deadline)?;
    if scores.len() != count {
        return Err(Skip::Failed(
            "the cleanup model answered fewer lines than it was given".into(),
        ));
    }
    let mut scores = scores.into_iter();
    let mut removed = Removed::default();
    let mut changed = 0;
    let mut cleaned = Vec::with_capacity(lines.len());
    for (line, words) in &lines {
        if *words == 0 {
            cleaned.push((*line).to_owned());
            continue;
        }
        let Some(scored) = scores.next() else {
            return Err(Skip::Failed(
                "the cleanup model answered fewer words than it was given".into(),
            ));
        };
        let (rendered, actions, restored) = scored
            .render(line, protected, compounds)
            .map_err(Skip::Failed)?;
        removed.protected += restored;
        for action in actions {
            match action {
                Action::Keep => {}
                Action::DeleteFiller => removed.fillers += 1,
                Action::DeleteOpener => removed.openers += 1,
                Action::DeleteRestart => removed.restarts += 1,
                Action::DeleteCorrection => removed.corrections += 1,
            }
        }
        changed += usize::from(rendered != *line);
        cleaned.push(rendered);
    }
    let joined = cleaned.join("\n");
    let developer = finish(&joined);
    if developer != joined {
        changed = changed.max(1);
    }
    Ok((developer, heard, changed, removed))
}

/// The deterministic passes over the whole cleaned text.
fn finish(text: &str) -> String {
    post::normalize_developer_tokens(&post::align_email_handles(
        &post::normalize_mixed_dot_emails(text),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tagger sure that each atom in `delete`, read without its
    /// punctuation, is a filler, and sure of nothing else.
    fn deleting(delete: &[&str], lines: &[String]) -> Vec<Scored> {
        let mut config = v3::test_config();
        config.punct_pair.bias[0] = 20.;
        let config = Arc::new(config);
        lines
            .iter()
            .map(|line| Scored {
                logits: Atoms::new(line)
                    .items
                    .iter()
                    .map(|atom| {
                        let mut row = v3::Logits::default();
                        row.action[if delete.contains(&itn::norm(atom.core).as_str()) {
                            3
                        } else {
                            0
                        }] = 20.;
                        row.case[0] = 20.;
                        row.span[0] = 20.;
                        row
                    })
                    .collect(),
                config: config.clone(),
                asr: Asr::Qwen3,
            })
            .collect()
    }

    fn cleaned(text: &str, terms: &[&str], delete: &'static [&'static str]) -> String {
        let protected = ProtectedTerms::new(terms.iter().copied());
        let compounds = post::CompoundVocabulary::new(terms.iter().copied());
        clean_with_lines(
            text,
            &protected,
            &compounds,
            Budget::Warm(Duration::from_secs(5)),
            |lines, _| Ok(deleting(delete, &lines)),
        )
        .unwrap()
    }

    #[test]
    fn each_line_is_cleaned_and_its_spacing_and_breaks_stay() {
        let text = cleaned(
            "Hi Sam,\n\nUm, the build is green.\n  We can, uh, ship today.  \nThanks",
            &[],
            &["um", "uh"],
        );
        assert_eq!(
            text,
            "Hi Sam,\n\nThe build is green.\n  We can, ship today.  \nThanks"
        );
        // A clean dictation comes back exactly, spacing included.
        let said = "  Ship it on  Thursday.\n\nThanks!  ";
        assert_eq!(cleaned(said, &[], &[]), said);
    }

    /// Permanent safety keeps glossary terms (including names), digits, and
    /// negations, however sure the model is.
    #[test]
    fn the_guard_keeps_what_the_model_may_not_remove() {
        let said = "Tell Priya the kubectl rollout did not finish by 5pm.";
        let text = cleaned(
            said,
            &["Priya", "kubectl"],
            &["priya", "kubectl", "not", "5pm"],
        );
        assert_eq!(text, said);
    }

    #[test]
    fn post_tagger_joins_glossary_compounds_and_aligns_intra_utterance_emails() {
        let text = cleaned(
            "Hi Elena Morales, um, switch the stream kit client to Cloud sync and email elena.morals@example.com.",
            &["CloudSync", "stream-kit"],
            &["um"],
        );
        assert_eq!(
            text,
            "Hi Elena Morales, switch the stream-kit client to CloudSync and email elena.morales@example.com."
        );
    }

    #[test]
    fn post_tagger_normalizes_mixed_dot_emails() {
        let text = cleaned(
            "Hi Elena Morales, email Elena.morals at example.com.",
            &[],
            &[],
        );
        assert_eq!(text, "Hi Elena Morales, email elena.morales@example.com.");
    }

    #[test]
    fn a_missing_late_or_failing_model_keeps_the_words_as_heard() {
        let said = "Um, so we go";
        let protected = ProtectedTerms::default();
        let compounds = post::CompoundVocabulary::default();
        for (skip, why) in [
            (Skip::NotInstalled, "the cleanup model is not installed"),
            (Skip::Late, "the cleanup took longer than 350 ms"),
            (Skip::Failed("no model".into()), "no model"),
        ] {
            let result = clean_with_lines(
                said,
                &protected,
                &compounds,
                Budget::Warm(budget::WARM),
                |_, _| Err(skip),
            );
            assert_eq!(result, Err(why.to_string()));
        }
        // A model still loading past the cold budget says so.
        let result = clean_with_lines(said, &protected, &compounds, Budget::Loading, |_, _| {
            Err(Skip::Late)
        });
        assert_eq!(result, Err(Budget::Loading.late()));
        // An answer of the wrong shape is no answer.
        let result = clean_with_lines(
            said,
            &protected,
            &compounds,
            Budget::Warm(Duration::from_secs(5)),
            |lines, _| {
                let mut scored = deleting(&["um"], &lines);
                scored[0].logits.pop();
                Ok(scored)
            },
        );
        assert!(result.is_err());
        let result = clean_with_lines(
            said,
            &protected,
            &compounds,
            Budget::Warm(Duration::from_secs(5)),
            |_, _| Ok(Vec::new()),
        );
        assert!(result.is_err());
        // Nothing said asks nothing.
        let result = clean_with_lines(
            " \n ",
            &protected,
            &compounds,
            Budget::Warm(Duration::from_secs(5)),
            |_, _| panic!("asked about no words"),
        );
        assert_eq!(result.as_deref(), Ok(" \n "));
    }

    fn job(style: CleanupStyle, language: &str) -> Job<'_> {
        Job {
            style,
            model: "cohere-transcribe",
            language,
            glossary: &[],
        }
    }

    /// The style runs on every tagger answer, including one that changed
    /// nothing, and a transcript already in its style stays as heard.
    #[test]
    fn the_style_pass_follows_the_tagger_even_when_it_changed_nothing() {
        let said = "Yeah, I'll text John about the iPhone order tomorrow.";
        let tagged = cleaned(said, &[], &[]);
        assert_eq!(tagged, said);
        assert_eq!(styled(said, &tagged, &job(CleanupStyle::Prose, "")), None);
        assert_eq!(
            styled(said, &tagged, &job(CleanupStyle::Casual, "")).as_deref(),
            Some("yeah i'll text John about the iPhone order tomorrow")
        );
        assert_eq!(
            styled(said, &tagged, &job(CleanupStyle::Notes, "")).as_deref(),
            Some("I'll text John about the iPhone order tomorrow")
        );

        let said = "um so buy milk. call the dentist. i'm gonna book the flights";
        let tagged = cleaned(said, &[], &["um"]);
        assert_eq!(
            styled(said, &tagged, &job(CleanupStyle::Prose, "")).as_deref(),
            Some("So buy milk. Call the dentist. I'm going to book the flights.")
        );
        assert_eq!(
            styled(said, &tagged, &job(CleanupStyle::Notes, "en-US")).as_deref(),
            Some("- So buy milk\n- Call the dentist\n- I'm gonna book the flights")
        );

        // Spaces around the transcript alone are no cleanup.
        assert_eq!(
            styled(
                " We meet at noon.\n",
                "We meet at noon.",
                &job(CleanupStyle::Prose, "")
            ),
            None
        );
    }

    #[test]
    fn the_default_language_is_styled_as_english() {
        assert_eq!(style_language(""), "en");
        assert_eq!(style_language("  "), "en");
        assert_eq!(style_language("en-GB"), "en-GB");
        assert_eq!(
            styled(
                "i'm gonna go",
                "i'm gonna go",
                &job(CleanupStyle::Prose, "")
            )
            .as_deref(),
            Some("I'm going to go.")
        );
        // A language named other than English keeps the English-only rules
        // out (the tagger never reads one, so this is the style alone).
        assert_eq!(
            styled(
                "i'm gonna go",
                "i'm gonna go",
                &job(CleanupStyle::Prose, "de")
            )
            .as_deref(),
            Some("I'm gonna go.")
        );
    }

    #[test]
    fn the_model_folder_comes_from_the_environment_then_config_then_data_dir() {
        let data = Path::new("/data/dictator");
        assert_eq!(
            resolve_model_dir(Some("/env/model".into()), Some("/config/model"), data),
            PathBuf::from("/env/model")
        );
        assert_eq!(
            resolve_model_dir(Some(OsString::new()), Some("/config/model"), data),
            PathBuf::from("/config/model")
        );
        for configured in [None, Some(""), Some("  ")] {
            assert_eq!(
                resolve_model_dir(None, configured, data),
                PathBuf::from("/data/dictator/models/cleanup-v3")
            );
        }
    }

    #[test]
    fn only_english_and_the_default_language_are_cleaned() {
        for language in ["", " ", "en", "EN", "en-US", "en_GB", " en "] {
            assert!(applies_to(language), "{language:?}");
        }
        for language in ["es", "de", "auto", "eng", "es-en", "zh-Hant"] {
            assert!(!applies_to(language), "{language:?}");
        }
    }

    #[test]
    fn parakeet_models_get_the_unpunctuated_policy_and_others_the_punctuated_one() {
        for model in [
            "parakeet-tdt-0.6b-v3",
            "nvidia/Parakeet-TDT-1.1b",
            "PARAKEET",
        ] {
            assert_eq!(asr_for_model(model), Asr::Parakeet, "{model}");
        }
        for model in [
            "gpt-4o-transcribe",
            "whisper-large-v3-turbo",
            "cohere-transcribe",
            "",
        ] {
            assert_eq!(asr_for_model(model), Asr::Qwen3, "{model}");
        }
    }

    #[test]
    fn a_bundle_needs_all_three_files_and_a_schema_three_config() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        assert_eq!(
            bundle_problem(folder).as_deref(),
            Some("the cleanup model is not installed")
        );
        assert_eq!(
            bundle_problem(&folder.join("absent")).as_deref(),
            Some("the cleanup model is not installed")
        );
        std::fs::write(folder.join(v3::runtime::TOKENIZER), "{}").unwrap();
        std::fs::write(folder.join(v3::runtime::MODEL), []).unwrap();
        assert_eq!(
            bundle_problem(folder).as_deref(),
            Some("the cleanup model folder is missing runtime.json")
        );
        std::fs::write(folder.join(v3::runtime::RUNTIME), v3::test_fixture()).unwrap();
        assert_eq!(bundle_problem(folder), None);
        for bad in ["{", r#"{"schema_version":3}"#, r#"{"schema_version":2}"#] {
            std::fs::write(folder.join(v3::runtime::RUNTIME), bad).unwrap();
            assert!(bundle_problem(folder).is_some(), "{bad}");
        }
    }

    #[test]
    fn a_cleaner_without_a_model_keeps_the_words_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let cleaner = Cleaner::new(dir.path().join("cleanup-v3"));
        let job = Job {
            style: CleanupStyle::Prose,
            model: "gpt-4o-transcribe",
            language: "",
            glossary: &[],
        };
        assert_eq!(cleaner.clean("um so we ship", &job), None);
        let status = cleaner.status(CleanupSettings {
            enabled: true,
            style: CleanupStyle::Casual,
        });
        assert_eq!(status.problem, "the cleanup model is not installed");
        assert!(status.enabled && !status.loaded);
        assert_eq!(status.style, CleanupStyle::Casual);
        cleaner.release();
    }
}
