//! Capture settings: `capture` in `config.json`, with the desktop app's
//! changes on top under `capture` in `runtime.json`, as cleanup does.
//!
//! Capture runs on machines with no dictation daemon, so nothing here needs
//! a usable provider or even a config file. A value that cannot be read
//! falls back to its default and is reported, because a typo in one field
//! must not stop a recording.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::analysis::INK_HOLD_MS;
use super::drawing_keys::{Changes, DrawingKeys};
use super::input::DrawKey;
use super::protocol::KeyDisplay;
use crate::provider::{
    load_override, load_runtime_entry, provider_problem, resolve_active, save_runtime_entry,
};
use crate::utils::{Config, deep_merge, default_config, expand_env_substitutions};

const RUNTIME_KEY: &str = "capture";
/// Names another `config.json`, for machines whose dictation config is not
/// the one capture should read.
pub const CONFIG_ENV: &str = "DICTATOR_CAPTURE_CONFIG";
/// Ink stays long enough for a keyframe to have all of it, and always fades in
/// the end.
pub const INK_HOLD_RANGE: std::ops::RangeInclusive<u64> = 250..=30_000;
pub const FPS_RANGE: std::ops::RangeInclusive<u32> = 1..=240;
const DEFAULT_FPS: u32 = 60;
const DEFAULT_DRAW_KEY: &str = "leftalt";

/// The settings in effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureSettings {
    /// Where movies go, as written; see [`CaptureSettings::directory_path`].
    pub directory: String,
    pub draw_key: String,
    pub drawing_keys: DrawingKeys,
    /// How long a drawing stays once the pen lifts, before it fades.
    pub ink_hold_ms: u64,
    pub keys: KeyDisplay,
    pub fps: u32,
    /// An argument array; empty when no command is set.
    pub meeting_command: Vec<String>,
    pub publish_command: Vec<String>,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            directory: default_directory(),
            draw_key: DEFAULT_DRAW_KEY.to_string(),
            drawing_keys: DrawingKeys::default(),
            ink_hold_ms: INK_HOLD_MS,
            keys: KeyDisplay::Shortcuts,
            fps: DEFAULT_FPS,
            meeting_command: Vec::new(),
            publish_command: Vec::new(),
        }
    }
}

impl CaptureSettings {
    pub fn directory_path(&self) -> PathBuf {
        expand_home(&self.directory)
    }

    /// Checks what the desktop app is about to store.
    pub fn validate(&self) -> Result<()> {
        if !self.directory_path().is_absolute() {
            bail!("The recordings folder must be a full path or start with ~/");
        }
        if !FPS_RANGE.contains(&self.fps) {
            bail!(
                "Frames per second must be between {} and {}",
                FPS_RANGE.start(),
                FPS_RANGE.end()
            );
        }
        if DrawKey::parse(&self.draw_key).is_none() {
            bail!("{} cannot be used as the draw key", self.draw_key);
        }
        if let Err(problem) = self.drawing_keys.validate() {
            bail!(problem);
        }
        if !INK_HOLD_RANGE.contains(&self.ink_hold_ms) {
            bail!(
                "A drawing can stay between {} and {} milliseconds",
                INK_HOLD_RANGE.start(),
                INK_HOLD_RANGE.end()
            );
        }
        if self.keys == KeyDisplay::All {
            bail!("Showing typed text can only be chosen for one recording at a time");
        }
        for command in [&self.meeting_command, &self.publish_command] {
            if command.first().is_some_and(|program| program.is_empty()) {
                bail!("A command needs a program to run");
            }
        }
        Ok(())
    }
}

/// Stored values; an absent one follows whatever is underneath.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Overrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    draw_key: Option<String>,
    #[serde(default, skip_serializing_if = "Changes::is_empty")]
    drawing_keys: Changes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ink_hold_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keys: Option<KeyDisplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    meeting_command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publish_command: Option<Vec<String>>,
}

impl Overrides {
    /// `under` is what the values here change.
    fn read(
        value: &Value,
        source: &str,
        under: &CaptureSettings,
        problems: &mut Vec<String>,
    ) -> Self {
        let empty = Map::new();
        let map = match value {
            Value::Null => &empty,
            Value::Object(map) => map,
            _ => {
                problems.push(format!("`capture` in {source} is not an object"));
                &empty
            }
        };
        let mut read = Self {
            directory: field(map, "directory", source, problems),
            draw_key: field(map, "draw_key", source, problems),
            drawing_keys: field(map, "drawing_keys", source, problems)
                .map(|changes| {
                    under.drawing_keys.read_changes(&changes, |name, why| {
                        problems.push(format!(
                            "`capture.drawing_keys.{name}` in {source} is ignored: {why}"
                        ));
                    })
                })
                .unwrap_or_default(),
            ink_hold_ms: field(map, "ink_hold_ms", source, problems),
            keys: field(map, "keys", source, problems),
            fps: field(map, "fps", source, problems),
            meeting_command: field(map, "meeting_command", source, problems),
            publish_command: field(map, "publish_command", source, problems),
        };
        if read.keys == Some(KeyDisplay::All) {
            problems.push(format!(
                "`capture.keys` in {source} is `all`, which can only be chosen per recording"
            ));
            read.keys = None;
        }
        if read
            .ink_hold_ms
            .is_some_and(|hold| !INK_HOLD_RANGE.contains(&hold))
        {
            problems.push(format!("`capture.ink_hold_ms` in {source} is out of range"));
            read.ink_hold_ms = None;
        }
        if read.fps.is_some_and(|fps| !FPS_RANGE.contains(&fps)) {
            problems.push(format!("`capture.fps` in {source} is out of range"));
            read.fps = None;
        }
        if read
            .directory
            .as_deref()
            .is_some_and(|directory| !expand_home(directory).is_absolute())
        {
            problems.push(format!(
                "`capture.directory` in {source} is not a full path"
            ));
            read.directory = None;
        }
        if read
            .draw_key
            .as_deref()
            .is_some_and(|key| DrawKey::parse(key).is_none())
        {
            problems.push(format!(
                "`capture.draw_key` in {source} is not a key that can draw"
            ));
            read.draw_key = None;
        }
        read
    }

    fn apply(self, mut under: CaptureSettings) -> CaptureSettings {
        under.drawing_keys.apply(&self.drawing_keys);
        CaptureSettings {
            directory: self.directory.unwrap_or(under.directory),
            draw_key: self.draw_key.unwrap_or(under.draw_key),
            drawing_keys: under.drawing_keys,
            ink_hold_ms: self.ink_hold_ms.unwrap_or(under.ink_hold_ms),
            keys: self.keys.unwrap_or(under.keys),
            fps: self.fps.unwrap_or(under.fps),
            meeting_command: self.meeting_command.unwrap_or(under.meeting_command),
            publish_command: self.publish_command.unwrap_or(under.publish_command),
        }
    }

    fn differing(wanted: &CaptureSettings, under: &CaptureSettings) -> Self {
        fn changed<T: Clone + PartialEq>(wanted: &T, under: &T) -> Option<T> {
            (wanted != under).then(|| wanted.clone())
        }
        Self {
            directory: changed(&wanted.directory, &under.directory),
            draw_key: changed(&wanted.draw_key, &under.draw_key),
            drawing_keys: wanted.drawing_keys.changes_from(&under.drawing_keys),
            ink_hold_ms: changed(&wanted.ink_hold_ms, &under.ink_hold_ms),
            keys: changed(&wanted.keys, &under.keys),
            fps: changed(&wanted.fps, &under.fps),
            meeting_command: changed(&wanted.meeting_command, &under.meeting_command),
            publish_command: changed(&wanted.publish_command, &under.publish_command),
        }
    }
}

fn field<T: DeserializeOwned>(
    map: &Map<String, Value>,
    name: &str,
    source: &str,
    problems: &mut Vec<String>,
) -> Option<T> {
    let value = map.get(name).filter(|value| !value.is_null())?;
    match serde_json::from_value(value.clone()) {
        Ok(value) => Some(value),
        Err(error) => {
            problems.push(format!("`capture.{name}` in {source} is ignored: {error}"));
            None
        }
    }
}

pub fn config_path() -> PathBuf {
    std::env::var_os(CONFIG_ENV)
        .filter(|path| !path.is_empty())
        .map_or_else(
            || crate::utils::CONFIG_DIR.join("config.json"),
            PathBuf::from,
        )
}

/// Where capture reads its settings from.
#[derive(Clone, Debug)]
pub struct Sources {
    pub config: PathBuf,
    pub runtime: PathBuf,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            config: config_path(),
            runtime: crate::provider::runtime_path(),
        }
    }
}

/// Settings and what was wrong with the files they came from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Loaded {
    pub settings: CaptureSettings,
    pub problems: Vec<String>,
}

/// Changes whenever one of the files does.
pub type Stamp = [Option<(u64, i64, i64, u64)>; 2];

impl Sources {
    /// Cheap enough to check every few seconds, unlike reading them.
    pub fn stamp(&self) -> Stamp {
        use std::os::unix::fs::MetadataExt;
        [&self.config, &self.runtime].map(|path| {
            let file = std::fs::metadata(path).ok()?;
            Some((file.ino(), file.mtime(), file.mtime_nsec(), file.len()))
        })
    }

    /// `config.json`'s own choices, before the app's changes.
    pub fn configured(&self) -> Loaded {
        let mut problems = Vec::new();
        let source = self.config.display().to_string();
        let value = match read_json(&self.config) {
            Ok(value) => value.get(RUNTIME_KEY).cloned().unwrap_or_default(),
            Err(error) => {
                problems.push(format!("{error:#}"));
                Value::Null
            }
        };
        let usual = CaptureSettings::default();
        Loaded {
            settings: Overrides::read(&value, &source, &usual, &mut problems).apply(usual),
            problems,
        }
    }

    /// The settings in effect now.
    pub fn load(&self) -> Loaded {
        let mut loaded = self.configured();
        match load_runtime_entry(&self.runtime, RUNTIME_KEY) {
            Ok(Some(value)) => {
                let source = self.runtime.display().to_string();
                let Loaded { settings, problems } = &mut loaded;
                *settings =
                    Overrides::read(&value, &source, settings, problems).apply(settings.clone());
            }
            Ok(None) => {}
            Err(error) => loaded.problems.push(format!("{error:#}")),
        }
        loaded
    }

    /// Stores `wanted` in `runtime.json`, keeping only what differs from
    /// `config.json`, and returns what is now in effect.
    pub fn save(&self, wanted: &CaptureSettings) -> Result<Loaded> {
        wanted.validate()?;
        let stored = Overrides::differing(wanted, &self.configured().settings);
        let value = (stored != Overrides::default())
            .then(|| serde_json::to_value(stored))
            .transpose()
            .context("failed to encode capture settings")?;
        save_runtime_entry(&self.runtime, RUNTIME_KEY, value)?;
        Ok(self.load())
    }

    /// The configuration narration is transcribed with. `api.active_provider`
    /// is the provider to use, with its key resolved. `Err` says in a
    /// sentence why there is none; the recording is then kept without a
    /// transcript.
    pub fn narration(&self) -> Result<Config, String> {
        let file = read_json(&self.config).map_err(|error| format!("{error:#}"))?;
        let mut config = match file.get("api") {
            Some(api) => read_api(api).map_err(|error| format!("{error:#}"))?,
            None => default_config(),
        };
        for provider in config.api.providers.values_mut() {
            provider.key = expand_env_substitutions(&provider.key).0;
        }
        let requested = load_override(&self.runtime).unwrap_or_default();
        let (active, _) = resolve_active(&config.api, requested.as_deref());
        let Some(provider) = config.api.providers.get(&active) else {
            return Err(format!(
                "No transcription provider named {active} is set up"
            ));
        };
        if let Some(problem) = provider_problem(provider) {
            return Err(format!(
                "The transcription provider {active} cannot be used: {problem}"
            ));
        }
        config.api.active_provider = active;
        Ok(config)
    }
}

/// The dictation defaults with the file's `api` merged over them, as the
/// daemon merges them.
fn read_api(api: &Value) -> Result<Config> {
    let mut merged =
        serde_json::to_value(default_config()).context("the defaults cannot be read")?;
    deep_merge(&mut merged, json!({ "api": api }));
    let mut config: Config =
        serde_json::from_value(merged).context("the providers in config.json cannot be read")?;
    if config.api.timeout <= 0 {
        config.api.timeout = default_config().api.timeout;
    }
    Ok(config)
}

/// A missing file reads as empty: capture works without one.
fn read_json(path: &Path) -> Result<Value> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("{} is not valid JSON", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Map::new())),
        Err(error) => Err(error).with_context(|| format!("{} cannot be read", path.display())),
    }
}

/// Replaces a leading `~/`, which nothing else does for a path that never
/// passes through a shell.
pub fn expand_home(path: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match (path.strip_prefix('~'), home) {
        (Some(""), Some(home)) => home,
        (Some(rest), Some(home)) if rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    }
}

fn default_directory() -> String {
    std::env::var("XDG_VIDEOS_DIR")
        .ok()
        .filter(|directory| Path::new(directory).is_absolute())
        .unwrap_or_else(|| "~/Videos".to_string())
}

/// Reads a command typed on one line into arguments. Quotes and backslashes
/// group words as in a shell; nothing is expanded, because no shell runs.
pub fn split_command(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(next) = chars.next() {
        match (quote, next) {
            (Some(open), _) if next == open => quote = None,
            (None, '\'' | '"') => {
                quote = Some(next);
                word.get_or_insert_default();
            }
            (None | Some('"'), '\\') => match chars.next() {
                Some(escaped) => word.get_or_insert_default().push(escaped),
                None => return Err("The command ends with a lone backslash".to_string()),
            },
            (None, _) if next.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(next),
        }
    }
    if quote.is_some() {
        return Err("A quote in the command is not closed".to_string());
    }
    words.extend(word);
    Ok(words)
}

/// Writes arguments on one line that [`split_command`] reads back unchanged.
pub fn join_command(arguments: &[String]) -> String {
    let plain = |argument: &str| {
        !argument.is_empty()
            && !argument
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '\'' | '"' | '\\'))
    };
    arguments
        .iter()
        .map(|argument| {
            if plain(argument) {
                argument.clone()
            } else {
                let escaped = argument.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Files {
        _dir: tempfile::TempDir,
        sources: Sources,
    }

    fn files(config: Option<Value>, runtime: Option<Value>) -> Files {
        let dir = tempfile::tempdir().unwrap();
        let sources = Sources {
            config: dir.path().join("config.json"),
            runtime: dir.path().join("runtime.json"),
        };
        for (path, value) in [(&sources.config, config), (&sources.runtime, runtime)] {
            if let Some(value) = value {
                std::fs::write(path, value.to_string()).unwrap();
            }
        }
        Files { _dir: dir, sources }
    }

    fn words(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn capture_works_with_no_config_and_says_why_there_is_no_transcript() {
        let files = files(None, None);
        assert_eq!(files.sources.load(), Loaded::default());
        let reason = files.sources.narration().unwrap_err();
        assert!(reason.contains("openai"), "{reason}");
    }

    #[test]
    fn one_bad_field_leaves_the_others_in_effect() {
        let files = files(
            Some(json!({"capture": {
                "fps": "fast", "ink_hold_ms": 3_600_000, "draw_key": "capslock", "keys": "all",
                "directory": "relative/path",
                "publish_command": ["publish", "{recording}"]
            }})),
            None,
        );
        let loaded = files.sources.load();
        assert_eq!(
            loaded.settings,
            CaptureSettings {
                draw_key: "capslock".into(),
                publish_command: words(&["publish", "{recording}"]),
                ..CaptureSettings::default()
            }
        );
        assert_eq!(loaded.problems.len(), 4, "{:?}", loaded.problems);
    }

    #[test]
    fn ink_stays_long_enough_to_be_seen_and_not_for_good() {
        for (hold, taken) in [(0, false), (250, true), (30_000, true), (30_001, false)] {
            let loaded = files(Some(json!({"capture": {"ink_hold_ms": hold}})), None)
                .sources
                .load();
            assert_eq!(loaded.settings.ink_hold_ms == hold, taken, "{hold}");
            assert_eq!(loaded.problems.is_empty(), taken, "{hold}");
            let wanted = CaptureSettings {
                ink_hold_ms: hold,
                ..CaptureSettings::default()
            };
            assert_eq!(wanted.validate().is_ok(), taken, "{hold}");
        }
    }

    #[test]
    fn drawing_keys_change_one_by_one_in_both_files() {
        let files = files(
            Some(json!({"capture": {"draw_key": "f13", "drawing_keys": {"pin": "n", "red": "!"}}})),
            Some(json!({"version": 1, "capture": {"drawing_keys": {"arrow": "n", "pen": "p"}}})),
        );
        let loaded = files.sources.load();
        let expected = DrawingKeys {
            pin: 'n',
            pen: 'p',
            ..DrawingKeys::default()
        };
        assert_eq!(loaded.settings.drawing_keys, expected);
        assert_eq!(loaded.settings.draw_key, "f13");
        let [red, arrow] = &loaded.problems[..] else {
            panic!("{:?}", loaded.problems);
        };
        assert!(red.contains("`capture.drawing_keys.red`") && red.contains("config.json"));
        assert!(arrow.contains("n is the key for pin") && arrow.contains("runtime.json"));

        let mut wanted = loaded.settings;
        wanted.drawing_keys = DrawingKeys::default();
        assert_eq!(files.sources.save(&wanted).unwrap().settings, wanted);
        let stored = read_json(&files.sources.runtime).unwrap();
        assert_eq!(stored["capture"], json!({"drawing_keys": {"pin": "w"}}));

        wanted.drawing_keys.clear = 'w';
        assert!(files.sources.save(&wanted).is_err());
    }

    #[test]
    fn drawing_keys_that_are_no_list_are_ignored() {
        let settings = json!({"capture": {"drawing_keys": "qwerty", "fps": 30}});
        let loaded = files(Some(settings), None).sources.load();
        assert_eq!(loaded.settings.drawing_keys, DrawingKeys::default());
        assert_eq!((loaded.settings.fps, loaded.problems.len()), (30, 1));
    }

    #[test]
    fn broken_json_still_records_with_defaults() {
        let files = files(None, None);
        std::fs::write(&files.sources.config, b"{").unwrap();
        let loaded = files.sources.load();
        assert_eq!(loaded.settings, CaptureSettings::default());
        assert_eq!(loaded.problems.len(), 1);
        assert!(files.sources.narration().is_err());
    }

    #[test]
    fn the_app_stores_only_what_differs_and_keeps_other_settings() {
        let files = files(
            Some(json!({"capture": {"fps": 30, "meeting_command": ["old-tool"]}})),
            Some(json!({"version": 1, "active_provider": "siren", "cleanup": {"enabled": false}})),
        );
        let mut wanted = files.sources.load().settings;
        wanted.ink_hold_ms = 3_000;
        wanted.meeting_command = words(&["new-tool", "--file={recording}"]);
        let saved = files.sources.save(&wanted).unwrap();
        assert_eq!(saved.settings, wanted);
        let stored = read_json(&files.sources.runtime).unwrap();
        assert_eq!(
            stored,
            json!({
                "version": 1, "active_provider": "siren", "cleanup": {"enabled": false},
                "capture": {
                    "ink_hold_ms": 3_000,
                    "meeting_command": ["new-tool", "--file={recording}"]
                }
            })
        );

        // Turning a configured command off has to survive as an empty list.
        wanted.meeting_command.clear();
        assert_eq!(files.sources.save(&wanted).unwrap().settings, wanted);

        let configured = files.sources.configured().settings;
        files.sources.save(&configured).unwrap();
        assert!(
            read_json(&files.sources.runtime)
                .unwrap()
                .get("capture")
                .is_none()
        );
    }

    #[test]
    fn showing_typed_text_cannot_be_remembered() {
        let files = files(None, None);
        let wanted = CaptureSettings {
            keys: KeyDisplay::All,
            ..CaptureSettings::default()
        };
        assert!(files.sources.save(&wanted).is_err());
        assert!(!files.sources.runtime.exists());
    }

    #[test]
    fn narration_uses_the_runtime_provider_when_the_default_is_unusable() {
        let api = json!({"api": {"active_provider": "openai", "timeout": 9, "providers": {
            "openai": {"endpoint": "https://a.test", "key": "${env:DICTATOR_TEST_UNSET}"},
            "siren": {"endpoint": "https://b.test", "key": "k", "model": "m"}
        }}});
        let without = files(Some(api.clone()), None);
        let reason = without.sources.narration().unwrap_err();
        assert!(reason.contains("DICTATOR_TEST_UNSET"), "{reason}");

        let with = files(
            Some(api),
            Some(json!({"version": 1, "active_provider": "siren"})),
        );
        let config = with.sources.narration().unwrap();
        assert_eq!(config.api.active_provider, "siren");
        assert_eq!(config.api.timeout, 9);
    }

    #[test]
    fn a_provider_with_only_a_key_keeps_its_default_endpoint_and_model() {
        let api = json!({"api": {"providers": {"openai": {"key": "k"}}}});
        let config = files(Some(api), None).sources.narration().unwrap();
        let provider = &config.api.providers["openai"];
        assert_eq!(provider.key, "k");
        assert!(provider.endpoint.starts_with("https://api.openai.com/"));
        assert!(!provider.model.is_empty());
    }

    #[test]
    fn commands_survive_being_shown_on_one_line() {
        for command in [
            words(&[
                "tool",
                "--title={title}",
                "a b",
                "",
                "it's",
                "say \"hi\"",
                "c:\\x",
            ]),
            words(&["/bin/tool"]),
            Vec::new(),
        ] {
            assert_eq!(split_command(&join_command(&command)).unwrap(), command);
        }
        assert_eq!(
            split_command("tool  'one two' three\\ four").unwrap(),
            words(&["tool", "one two", "three four"])
        );
        assert!(split_command("tool 'open").is_err());
        assert!(split_command("tool \\").is_err());
    }
}
