//! The cleanup choices in effect: `config.json`'s `cleanup`, with the
//! desktop app's switches on top. Home Manager usually owns `config.json`,
//! so a change made from the app is kept in `runtime.json` beside the
//! provider override:
//!
//! ```json
//! {"version": 1, "cleanup": {"enabled": false, "style": "casual"}}
//! ```
//!
//! Only choices that differ from the config are stored, so a later change
//! to the config takes effect for the rest. The daemon reads this when a
//! recording or retry starts, so a change applies from the next one.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::NumberMode;
use crate::provider::{load_runtime_entry, save_runtime_entry};
use crate::utils::{CleanupConfig, CleanupStyle};

const RUNTIME_KEY: &str = "cleanup";

const NUMBER_KEY: &str = "number_mode";

pub fn load_number_mode(path: &Path) -> Result<NumberMode> {
    load_runtime_entry(path, NUMBER_KEY)?
        .map(serde_json::from_value)
        .transpose()
        .with_context(|| format!("invalid number mode in {}", path.display()))
        .map(Option::unwrap_or_default)
}

pub fn save_number_mode(path: &Path, mode: NumberMode) -> Result<NumberMode> {
    let value = (mode != NumberMode::default())
        .then(|| serde_json::to_value(mode))
        .transpose()?;
    save_runtime_entry(path, NUMBER_KEY, value)?;
    load_number_mode(path)
}

/// Whether cleanup runs, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupSettings {
    pub enabled: bool,
    pub style: CleanupStyle,
}

/// The stored switches; an absent one follows the config.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Override {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    style: Option<CleanupStyle>,
}

impl Override {
    fn is_empty(self) -> bool {
        self == Self::default()
    }
}

impl CleanupSettings {
    /// The config's own choices, with no switch stored.
    pub fn from_config(config: &CleanupConfig) -> Self {
        Self {
            enabled: config.enabled,
            style: config.style,
        }
    }
}

/// The choices in effect, reading the switches stored at `path`.
pub fn load_settings(config: &CleanupConfig, path: &Path) -> Result<CleanupSettings> {
    let stored = match load_runtime_entry(path, RUNTIME_KEY)? {
        Some(value) => serde_json::from_value::<Override>(value)
            .with_context(|| format!("invalid cleanup settings in {}", path.display()))?,
        None => Override::default(),
    };
    Ok(CleanupSettings {
        enabled: stored.enabled.unwrap_or(config.enabled),
        style: stored.style.unwrap_or(config.style),
    })
}

/// The choices in effect for the daemon and `dictator retry`, with the
/// switches stored at `path` (see [`crate::provider::runtime_path`]).
/// Unreadable switches are logged and the config's choices used.
pub fn effective_settings(config: &CleanupConfig, path: &Path) -> CleanupSettings {
    load_settings(config, path).unwrap_or_else(|err| {
        warn!(err = %format!("{err:#}"), "ignoring the stored cleanup settings");
        CleanupSettings::from_config(config)
    })
}

/// Stores `wanted` at `path`, keeping only the choices that differ from the
/// config, and returns what is now in effect.
pub fn save_settings(
    path: &Path,
    config: &CleanupConfig,
    wanted: CleanupSettings,
) -> Result<CleanupSettings> {
    let stored = Override {
        enabled: (wanted.enabled != config.enabled).then_some(wanted.enabled),
        style: (wanted.style != config.style).then_some(wanted.style),
    };
    let value = (!stored.is_empty())
        .then(|| serde_json::to_value(stored))
        .transpose()
        .context("failed to encode cleanup settings")?;
    save_runtime_entry(path, RUNTIME_KEY, value)?;
    load_settings(config, path)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn numbers_are_independent_of_cleanup_and_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.json");
        assert_eq!(load_number_mode(&path).unwrap(), NumberMode::Technical);
        let other = json!({"version":1,"active_provider":"mock","cleanup":{"enabled":false}});
        std::fs::write(&path, other.to_string()).unwrap();
        for mode in [
            NumberMode::Original,
            NumberMode::Always,
            NumberMode::Technical,
        ] {
            assert_eq!(save_number_mode(&path, mode).unwrap(), mode);
            assert_eq!(load_number_mode(&path).unwrap(), mode);
        }
        assert_eq!(stored(&path), other);
    }

    fn config(enabled: bool, style: CleanupStyle) -> CleanupConfig {
        CleanupConfig {
            enabled,
            style,
            model_dir: None,
        }
    }

    fn stored(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn switches_follow_the_config_until_they_differ_from_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.json");
        let defaults = config(true, CleanupStyle::Prose);
        assert_eq!(
            load_settings(&defaults, &path).unwrap(),
            CleanupSettings {
                enabled: true,
                style: CleanupStyle::Prose
            }
        );

        let off = CleanupSettings {
            enabled: false,
            style: CleanupStyle::Casual,
        };
        assert_eq!(save_settings(&path, &defaults, off).unwrap(), off);
        assert_eq!(
            stored(&path),
            json!({"version": 1, "cleanup": {"enabled": false, "style": "casual"}})
        );

        // A config that now agrees makes the stored switch redundant for it.
        let agreeing = config(false, CleanupStyle::Prose);
        assert_eq!(load_settings(&agreeing, &path).unwrap(), off);
        let back = CleanupSettings {
            enabled: false,
            style: CleanupStyle::Prose,
        };
        save_settings(&path, &agreeing, back).unwrap();
        assert!(!path.exists(), "nothing differs from the config");
    }

    #[test]
    fn saving_keeps_the_provider_override_and_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.json");
        std::fs::write(
            &path,
            br#"{"version": 1, "active_provider": "openai", "later": true}"#,
        )
        .unwrap();
        let defaults = config(true, CleanupStyle::Prose);
        let casual = CleanupSettings {
            enabled: true,
            style: CleanupStyle::Casual,
        };
        save_settings(&path, &defaults, casual).unwrap();
        assert_eq!(
            stored(&path),
            json!({
                "version": 1,
                "active_provider": "openai",
                "later": true,
                "cleanup": {"style": "casual"}
            })
        );
        crate::provider::save_override(&path, Some("siren")).unwrap();
        assert_eq!(load_settings(&defaults, &path).unwrap(), casual);
        save_settings(&path, &defaults, CleanupSettings::from_config(&defaults)).unwrap();
        assert_eq!(
            stored(&path),
            json!({"version": 1, "active_provider": "siren", "later": true})
        );
    }

    #[test]
    fn invalid_stored_switches_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.json");
        std::fs::write(&path, br#"{"version": 1, "cleanup": {"style": "shouty"}}"#).unwrap();
        let defaults = config(true, CleanupStyle::Prose);
        assert!(load_settings(&defaults, &path).is_err());
        // Saving replaces them.
        let casual = CleanupSettings {
            enabled: true,
            style: CleanupStyle::Casual,
        };
        assert_eq!(save_settings(&path, &defaults, casual).unwrap(), casual);
    }
}
