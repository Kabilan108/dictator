//! Titles, file names, labels and audio defaults, decided once here so no
//! client works them out for itself.

use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::capture::model::{Target, TargetMode};
use crate::capture::protocol::Preset;

const MAX_TITLE_CHARS: usize = 120;
/// Leaves room under the 255-byte limit for " 999", an extension and the
/// name a partial export has while it is written.
const MAX_TITLE_BYTES: usize = 200;

pub fn default_title(now: DateTime<Local>) -> String {
    now.format("%Y.%m.%d-%H.%M.%S").to_string()
}

/// A title that is also a safe file name. Falls back to `fallback` when
/// nothing usable is left.
pub fn safe_title(title: &str, fallback: &str) -> String {
    let spaced: String = title
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let mut cleaned = String::new();
    for word in spaced.split_whitespace() {
        if !cleaned.is_empty() {
            cleaned.push(' ');
        }
        cleaned.push_str(word);
    }
    // A leading dot would hide the recording from file managers, and a leading
    // dash would make `{title}` an option of the command it is passed to.
    let cleaned = cleaned.trim_start_matches(['.', '-', ' ']);
    let mut end = 0;
    for (count, (at, c)) in cleaned.char_indices().enumerate() {
        if count == MAX_TITLE_CHARS || at + c.len_utf8() > MAX_TITLE_BYTES {
            break;
        }
        end = at + c.len_utf8();
    }
    match cleaned[..end].trim_end() {
        "" => fallback.to_string(),
        title => title.to_string(),
    }
}

/// The first of `title.ext`, `title 2.ext`, … that does not exist.
pub fn unique_path(directory: &Path, title: &str, extension: &str) -> io::Result<PathBuf> {
    (1..1000)
        .map(|index| match index {
            1 => directory.join(format!("{title}.{extension}")),
            _ => directory.join(format!("{title} {index}.{extension}")),
        })
        // A dangling link still holds the name.
        .find(|path| path.symlink_metadata().is_err())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "every name for this recording is taken",
            )
        })
}

/// Moves `from` to a free name built from `title`, never over another file.
pub fn rename_unique(from: &Path, title: &str) -> io::Result<PathBuf> {
    let directory = from.parent().unwrap_or(Path::new("."));
    let extension = from
        .extension()
        .map_or_else(|| "mp4".into(), |extension| extension.to_string_lossy());
    if from.file_stem().is_some_and(|stem| stem == title) {
        return Ok(from.to_path_buf());
    }
    loop {
        let to = unique_path(directory, title, &extension)?;
        match rename_without_replacing(from, &to) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            result => return result.map(|()| to),
        }
    }
}

/// A hard link refuses an existing name, which `rename` would replace.
/// Filesystems without links fall back to `rename`.
pub(super) fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::hard_link(from, to) {
        Ok(()) => std::fs::remove_file(from),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
            ) =>
        {
            Err(error)
        }
        Err(_) => std::fs::rename(from, to),
    }
}

pub fn title_of(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// What is recorded, ready to show: `DP-1 1280×720`, or the app's name for a
/// window.
pub fn label(target: &Target) -> String {
    let pixels = |length: f64| (length * target.scale.max(f64::MIN_POSITIVE)).round() as u64;
    let name = match target.mode {
        TargetMode::Window => target
            .app
            .as_deref()
            .filter(|app| !app.is_empty())
            .unwrap_or(&target.output),
        TargetMode::Region | TargetMode::Display => &target.output,
    };
    format!(
        "{name} {}×{}",
        pixels(target.frame.width),
        pixels(target.frame.height)
    )
    .trim_start()
    .to_string()
}

/// `(microphone, desktop audio)` for a start that does not say.
pub fn audio_defaults(preset: Preset) -> (bool, bool) {
    match preset {
        Preset::Annotate => (true, false),
        Preset::Record => (false, false),
        Preset::Meeting => (true, true),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackRole {
    Mixed,
    Desktop,
    Microphone,
}

/// One audio track in the movie, as `{audio_tracks}` describes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrack {
    pub index: usize,
    pub role: TrackRole,
    /// `desktop`, `microphone` or both.
    pub sources: Vec<TrackRole>,
}

/// With both sources, track 0 is the mix that players use and the separate
/// tracks keep the two apart for meeting processing.
pub fn audio_tracks(microphone: bool, desktop_audio: bool) -> Vec<AudioTrack> {
    let sources: Vec<TrackRole> = [
        (TrackRole::Desktop, desktop_audio),
        (TrackRole::Microphone, microphone),
    ]
    .into_iter()
    .filter_map(|(role, wanted)| wanted.then_some(role))
    .collect();
    let mut layout: Vec<(TrackRole, Vec<TrackRole>)> =
        sources.iter().map(|role| (*role, vec![*role])).collect();
    if sources.len() == 2 {
        layout.insert(0, (TrackRole::Mixed, sources));
    }
    layout
        .into_iter()
        .enumerate()
        .map(|(index, (role, sources))| AudioTrack {
            index,
            role,
            sources,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::capture::model::Rect;

    #[test]
    fn titles_become_safe_file_names() {
        for (title, expected) in [
            ("  Demo\n of  the/new\\panel ", "Demo of the new panel"),
            ("../../etc/passwd", "etc passwd"),
            (".hidden", "hidden"),
            ("--delete all", "delete all"),
            ("///", "fallback"),
            ("", "fallback"),
            ("..", "fallback"),
        ] {
            assert_eq!(safe_title(title, "fallback"), expected, "{title:?}");
        }
        assert_eq!(safe_title(&"a".repeat(500), "").chars().count(), 120);
        let wide = safe_title(&"界".repeat(500), "");
        assert!(wide.len() <= MAX_TITLE_BYTES && !wide.is_empty());
    }

    #[test]
    fn renaming_never_replaces_another_recording() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        std::fs::write(path("a.mp4"), "a").unwrap();
        std::fs::write(path("b.mp4"), "b").unwrap();
        std::os::unix::fs::symlink("gone", path("b 2.mp4")).unwrap();

        let renamed = rename_unique(&path("a.mp4"), "b").unwrap();
        assert_eq!(renamed, path("b 3.mp4"));
        assert_eq!(std::fs::read(path("b.mp4")).unwrap(), b"b");
        assert_eq!(std::fs::read(&renamed).unwrap(), b"a");
        assert!(!path("a.mp4").exists());

        assert_eq!(rename_unique(&renamed, "b 3").unwrap(), renamed);
        assert!(rename_unique(&path("missing.mp4"), "c").is_err());
    }

    #[test]
    fn labels_give_the_size_in_pixels() {
        let mut target = Target {
            mode: TargetMode::Region,
            output: "DP-1".into(),
            frame: Rect {
                width: 853.333,
                height: 480.0,
                ..Rect::default()
            },
            scale: 1.5,
            ..Target::default()
        };
        assert_eq!(label(&target), "DP-1 1280×720");
        target.mode = TargetMode::Window;
        assert_eq!(label(&target), "DP-1 1280×720");
        target.app = Some("firefox".into());
        assert_eq!(label(&target), "firefox 1280×720");
    }

    #[test]
    fn two_sources_keep_a_mix_first_and_stay_apart_behind_it() {
        assert_eq!(audio_tracks(false, false), []);
        assert_eq!(
            serde_json::to_value(audio_tracks(true, false)).unwrap(),
            json!([{"index": 0, "role": "microphone", "sources": ["microphone"]}])
        );
        assert_eq!(
            serde_json::to_value(audio_tracks(true, true)).unwrap(),
            json!([
                {"index": 0, "role": "mixed", "sources": ["desktop", "microphone"]},
                {"index": 1, "role": "desktop", "sources": ["desktop"]},
                {"index": 2, "role": "microphone", "sources": ["microphone"]}
            ])
        );
    }
}
