//! The bundle folder on disk: private files, a manifest published last, and a
//! reader that trusts nothing a manifest says about paths.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use super::canvas::decode_png;
use super::summary::summary_markdown;
use crate::capture::model::{
    Annotation, CursorSample, Event, FORMAT_VERSION, Frame, Keyframe, Mark, Stroke, WindowSnapshot,
};

pub const SUFFIX: &str = ".capture";
pub const MANIFEST: &str = "annotation.json";
pub const SUMMARY: &str = "summary.md";
pub const CONTACT_SHEET: &str = "contact-sheet.png";

const MAX_MANIFEST_BYTES: u64 = 64 << 20;
const MAX_IMAGE_BYTES: u64 = 128 << 20;

/// The folder captures are kept in.
#[derive(Clone, Debug)]
pub struct Library {
    root: PathBuf,
}

impl Default for Library {
    fn default() -> Self {
        Self::new(crate::utils::DATA_DIR.join("captures"))
    }
}

impl Library {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Makes the folder for a new capture. It is not listed until its
    /// manifest is published, so the service may record straight into it.
    pub fn create(&self, created_at_ms: u64) -> Result<PathBuf> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.root)
            .with_context(|| format!("could not create {}", self.root.display()))?;
        loop {
            let random = uuid::Uuid::new_v4().simple().to_string();
            let dir = self
                .root
                .join(format!("{created_at_ms}-{}{SUFFIX}", &random[..12]));
            match DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(dir),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("could not create {}", dir.display()));
                }
            }
        }
    }

    /// Finished captures, newest first. Folders without a readable manifest
    /// are left out: they are still being written, or never finished.
    pub fn captures(&self) -> impl Iterator<Item = Bundle> {
        let mut dirs: Vec<(u64, PathBuf)> = fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let stem = name.strip_suffix(SUFFIX)?;
                let created = stem.split('-').next()?.parse().unwrap_or(0);
                Some((created, entry.path()))
            })
            .collect();
        dirs.sort_by(|a, b| b.cmp(a));
        dirs.into_iter()
            .filter_map(|(_, dir)| Bundle::open(&dir).ok())
    }

    pub fn latest(&self) -> Result<Bundle> {
        self.captures()
            .next()
            .with_context(|| format!("there are no captures in {}", self.root.display()))
    }

    /// A capture by its id, or `latest`. Never takes a path, so an agent
    /// cannot point it at another folder.
    pub fn by_id(&self, id: &str) -> Result<Bundle> {
        let id = id.trim();
        if id == "latest" {
            return self.latest();
        }
        let id = id.strip_suffix(SUFFIX).unwrap_or(id);
        ensure!(
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "“{id}” is not a capture id"
        );
        let dir = self.root.join(format!("{id}{SUFFIX}"));
        if dir.is_dir() {
            return Bundle::open(&dir);
        }
        self.captures()
            .find(|bundle| bundle.annotation.id == id)
            .ok_or_else(|| anyhow!("there is no capture {id}"))
    }

    /// What a person types: an id, `latest`, or the path of a bundle.
    pub fn resolve(&self, name: &str) -> Result<Bundle> {
        let path = Path::new(name);
        if name.contains('/') || (path.is_dir() && path.join(MANIFEST).is_file()) {
            let dir = if path.is_file() {
                path.parent().unwrap_or(path)
            } else {
                path
            };
            return Bundle::open(dir);
        }
        self.by_id(name)
    }
}

/// A finished capture.
#[derive(Clone, Debug)]
pub struct Bundle {
    pub dir: PathBuf,
    pub annotation: Annotation,
    /// `annotation.json` as it is, with the fields this version doesn't know.
    pub manifest: Value,
}

impl Bundle {
    pub fn open(dir: &Path) -> Result<Self> {
        let dir = dir
            .canonicalize()
            .with_context(|| format!("could not open {}", dir.display()))?;
        let path = dir.join(MANIFEST);
        let bytes = read_limited(&path, MAX_MANIFEST_BYTES)
            .with_context(|| format!("{} is not a finished capture", dir.display()))?;
        let manifest: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("{} is not valid JSON", path.display()))?;
        let annotation =
            parse(&manifest).with_context(|| format!("could not read {}", path.display()))?;
        Ok(Self {
            dir,
            annotation,
            manifest,
        })
    }

    /// The path of a file the manifest names, if it is inside the bundle.
    pub fn file(&self, name: &str) -> Result<PathBuf> {
        let relative = Path::new(name);
        ensure!(
            !name.is_empty()
                && relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
            "“{name}” is not a file in this capture"
        );
        let path = self
            .dir
            .join(relative)
            .canonicalize()
            .with_context(|| format!("this capture has no {name}"))?;
        ensure!(
            path.starts_with(&self.dir) && path.is_file(),
            "“{name}” is not a file in this capture"
        );
        Ok(path)
    }

    pub fn image(&self, name: &str) -> Result<Frame> {
        let bytes = read_limited(&self.file(name)?, MAX_IMAGE_BYTES)?;
        decode_png(&bytes).with_context(|| format!("could not read {name}"))
    }

    pub fn video(&self) -> Result<PathBuf> {
        let name = self
            .annotation
            .video
            .as_deref()
            .context("this capture has no video")?;
        self.file(name)
    }

    /// Changes the annotation and publishes it with its summary, keeping
    /// every field this version doesn't know.
    pub fn update(&mut self, change: impl FnOnce(&mut Annotation)) -> Result<()> {
        let before = serde_json::to_value(&self.annotation)?;
        let mut annotation = self.annotation.clone();
        change(&mut annotation);
        let after = serde_json::to_value(&annotation)?;
        let mut manifest = self.manifest.clone();
        let slot = manifest
            .get_mut("annotation")
            .context("the manifest has no annotation")?;
        *slot = merge(slot.take(), &before, after);
        write_private(
            &self.dir.join(SUMMARY),
            summary_markdown(&annotation, &self.dir).as_bytes(),
        )?;
        write_manifest(&self.dir, &manifest)?;
        self.annotation = annotation;
        self.manifest = manifest;
        Ok(())
    }

    /// The bundle's own folder for sheets and frames made on request.
    pub fn zoom_dir(&self, name: Option<&str>) -> Result<PathBuf> {
        let mut dir = self.dir.clone();
        for part in std::iter::once("zoom").chain(name) {
            dir.push(part);
            private_subdir(&dir)?;
        }
        Ok(dir)
    }
}

pub(super) fn private_subdir(dir: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            // A link here would send the files somewhere else.
            ensure!(
                fs::symlink_metadata(dir)?.is_dir(),
                "{} is not a folder",
                dir.display()
            );
            Ok(())
        }
        made => made.with_context(|| format!("could not create {}", dir.display())),
    }
}

/// `raw` changed the way `before` became `after`. Whatever `raw` holds that
/// `before` lacks is unknown to this version and stays.
fn merge(raw: Value, before: &Value, after: Value) -> Value {
    if *before == after {
        return raw;
    }
    match (raw, before, after) {
        (Value::Object(mut raw), Value::Object(before), Value::Object(after)) => {
            raw.retain(|key, _| after.contains_key(key) || !before.contains_key(key));
            for (key, value) in after {
                let merged = match (raw.remove(&key), before.get(&key)) {
                    (Some(old), Some(before)) => merge(old, before, value),
                    // A field the file leaves out for its default.
                    (None, Some(before)) if *before == value => continue,
                    _ => value,
                };
                raw.insert(key, merged);
            }
            Value::Object(raw)
        }
        (Value::Array(raw), Value::Array(before), Value::Array(after))
            if raw.len() == before.len() && before.len() == after.len() =>
        {
            raw.into_iter()
                .zip(before)
                .zip(after)
                .map(|((raw, before), after)| merge(raw, before, after))
                .collect()
        }
        (_, _, after) => after,
    }
}

fn parse(manifest: &Value) -> Result<Annotation> {
    let version = manifest
        .get("formatVersion")
        .and_then(Value::as_u64)
        .context("it has no formatVersion")?;
    ensure!(
        version == u64::from(FORMAT_VERSION),
        "it has format {version}, and this version reads {FORMAT_VERSION}"
    );
    let mut annotation = manifest
        .get("annotation")
        .and_then(Value::as_object)
        .context("it has no annotation")?
        .clone();
    drop_unknown::<Mark>(&mut annotation, "marks");
    drop_unknown::<Event>(&mut annotation, "events");
    drop_unknown::<Keyframe>(&mut annotation, "keyframes");
    drop_unknown::<WindowSnapshot>(&mut annotation, "windows");
    drop_unknown::<CursorSample>(&mut annotation, "cursor");
    // Marks point at strokes by position, so one that can't be read is
    // emptied rather than removed.
    if let Some(Value::Array(strokes)) = annotation.get_mut("strokes") {
        for stroke in strokes {
            if reads::<Stroke>(stroke) {
                continue;
            }
            *stroke = json!({"t0": 0, "t1": 0, "points": []});
        }
    }
    serde_json::from_value(Value::Object(annotation)).context("its annotation is not valid")
}

fn reads<T: DeserializeOwned>(value: &Value) -> bool {
    T::deserialize(value).is_ok()
}

/// A newer version may add kinds of marks and events; the rest of the
/// capture is still worth reading.
fn drop_unknown<T: DeserializeOwned>(annotation: &mut Map<String, Value>, key: &str) {
    if let Some(Value::Array(items)) = annotation.get_mut(key) {
        items.retain(reads::<T>);
    }
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "{} is not a file",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        bail!("{} is larger than {} MB", path.display(), limit >> 20);
    }
    Ok(bytes)
}

/// Writes the manifest, which makes the bundle a finished capture. Everything
/// it names must be on disk first.
pub fn publish(dir: &Path, annotation: &Annotation) -> Result<()> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Manifest<'a> {
        format_version: u32,
        annotation: &'a Annotation,
    }
    write_manifest(
        dir,
        &serde_json::to_value(Manifest {
            format_version: FORMAT_VERSION,
            annotation,
        })?,
    )
}

fn write_manifest(dir: &Path, manifest: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(manifest)?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST_BYTES,
        "the capture's data is larger than {} MB",
        MAX_MANIFEST_BYTES >> 20
    );
    write_private(&dir.join(MANIFEST), &bytes)
}

/// Replaces `path` in one step with a file only the user can read.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("the file has no folder")?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("the file has no name")?;
    let temporary = parent.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.with_context(|| format!("could not write {}", path.display()))
}

/// Puts `source` into the bundle as `name` without touching the original.
/// Costs no space when both are on one filesystem.
pub fn adopt(source: &Path, dir: &Path, name: &str) -> Result<()> {
    let source = source
        .canonicalize()
        .with_context(|| format!("could not find {}", source.display()))?;
    let target = dir.join(name);
    if target.canonicalize().is_ok_and(|target| target == source) {
        return Ok(());
    }
    if fs::hard_link(&source, &target).is_err() {
        let mut from =
            File::open(&source).with_context(|| format!("could not open {}", source.display()))?;
        let mut to = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&target)
            .with_context(|| format!("could not write {}", target.display()))?;
        std::io::copy(&mut from, &mut to)
            .and_then(|_| to.sync_all())
            .with_context(|| format!("could not copy {}", source.display()))?;
    }
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Value {
        json!({
            "formatVersion": 1,
            "futureEnvelope": {"a": 1},
            "annotation": {
                "id": "17-abc", "createdAtMs": 17, "durationMs": 4_000,
                "futureField": [1, 2],
                "target": {"mode": "region", "output": "DP-1", "scale": 1.0,
                    "frame": {"x": 0.0, "y": 0.0, "width": 10.0, "height": 10.0}, "hdr": true},
                "strokes": [
                    {"t0": 1, "t1": 2, "tool": "hologram", "points": []},
                    {"t0": 5, "t1": 9, "tool": "arrow", "color": "blue", "points": []}],
                "marks": [
                    {"id": "m1", "strokes": [1], "t0": 5, "t1": 9, "boxNorm": [0.0, 0.0, 1.0, 1.0],
                     "shape": "arrow", "description": "blue arrow", "confidence": 0.5},
                    {"id": "m2", "strokes": [], "t0": 5, "t1": 9, "boxNorm": [0.0, 0.0, 1.0, 1.0],
                     "shape": "spiral", "description": "?"}],
                "events": [{"kind": "telepathy", "t": 3}, {"kind": "keys", "t": 1, "t1": 2, "text": "Esc"}],
                "contactSheet": "contact-sheet.png", "video": "../../secret.mp4"
            }
        })
    }

    fn on_disk(manifest: &Value) -> (tempfile::TempDir, Library, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let library = Library::new(root.path().join("captures"));
        let dir = library.create(17).unwrap();
        write_manifest(&dir, manifest).unwrap();
        (root, library, dir)
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn bundles_are_private_and_listed_only_once_published() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::new(root.path().join("captures"));
        assert!(library.latest().is_err());
        let dir = library.create(1_792_933_491_953).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(library.captures().count(), 0);
        write_manifest(&dir, &manifest()).unwrap();
        assert_eq!(mode(&dir.join(MANIFEST)), 0o600);
        assert_eq!(library.captures().count(), 1);
        let leftovers: Vec<_> = fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");

        let older = library.create(5).unwrap();
        write_manifest(&older, &manifest()).unwrap();
        assert_eq!(library.latest().unwrap().dir, dir.canonicalize().unwrap());
    }

    #[test]
    fn what_a_newer_version_added_is_skipped_but_survives_an_update() {
        let (_root, library, dir) = on_disk(&manifest());
        let mut bundle = Bundle::open(&dir).unwrap();
        assert_eq!(bundle.annotation.marks.len(), 1);
        assert_eq!(bundle.annotation.events.len(), 1);
        assert_eq!(bundle.annotation.strokes.len(), 2, "marks index strokes");
        bundle
            .update(|annotation| {
                annotation.title = "Broken header".into();
                annotation.video = None;
            })
            .unwrap();

        let saved = library.by_id("17-abc").unwrap();
        assert_eq!(saved.annotation.title, "Broken header");
        let mut expected = manifest();
        expected["annotation"]["title"] = json!("Broken header");
        expected["annotation"]
            .as_object_mut()
            .unwrap()
            .remove("video");
        assert_eq!(saved.manifest, expected);
        assert!(
            fs::read_to_string(dir.join(SUMMARY))
                .unwrap()
                .contains("“Broken header”")
        );
    }

    #[test]
    fn an_update_inside_a_list_keeps_that_items_unknown_fields() {
        let (_root, _, dir) = on_disk(&manifest());
        let mut bundle = Bundle::open(&dir).unwrap();
        bundle.manifest["annotation"]["marks"]
            .as_array_mut()
            .unwrap()
            .pop();
        bundle
            .update(|annotation| annotation.marks[0].description = "red arrow".into())
            .unwrap();
        let mark = &Bundle::open(&dir).unwrap().manifest["annotation"]["marks"][0];
        assert_eq!(mark["description"], "red arrow");
        assert_eq!(mark["confidence"], 0.5);
    }

    #[test]
    fn a_manifest_cannot_name_files_outside_its_folder() {
        let (root, _, dir) = on_disk(&manifest());
        fs::write(root.path().join("secret.mp4"), b"secret").unwrap();
        std::os::unix::fs::symlink(root.path().join("secret.mp4"), dir.join("link.mp4")).unwrap();
        fs::write(dir.join("inside.mp4"), b"ok").unwrap();
        let bundle = Bundle::open(&dir).unwrap();
        assert!(bundle.video().is_err());
        for name in [
            "../../secret.mp4",
            "/etc/passwd",
            "link.mp4",
            "./../x",
            "",
            "frames",
        ] {
            assert!(bundle.file(name).is_err(), "{name}");
        }
        assert!(bundle.file("inside.mp4").is_ok());

        std::os::unix::fs::symlink(root.path(), dir.join("zoom")).unwrap();
        assert!(bundle.zoom_dir(None).is_err());
    }

    #[test]
    fn unusable_manifests_say_why() {
        let (_root, library, dir) = on_disk(&manifest());
        for (bytes, why) in [
            (b"{".to_vec(), "not valid JSON"),
            (
                br#"{"formatVersion":2,"annotation":{}}"#.to_vec(),
                "format 2",
            ),
            (br#"{"annotation":{}}"#.to_vec(), "no formatVersion"),
            (br#"{"formatVersion":1}"#.to_vec(), "no annotation"),
        ] {
            fs::write(dir.join(MANIFEST), bytes).unwrap();
            let error = format!("{:#}", Bundle::open(&dir).unwrap_err());
            assert!(error.contains(why), "{error}");
            assert_eq!(library.captures().count(), 0);
        }
        let file = File::create(dir.join(MANIFEST)).unwrap();
        file.set_len(MAX_MANIFEST_BYTES + 1).unwrap();
        let error = format!("{:#}", Bundle::open(&dir).unwrap_err());
        assert!(error.contains("larger than 64 MB"), "{error}");
        fs::remove_file(dir.join(MANIFEST)).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", dir.join(MANIFEST)).unwrap();
        assert!(Bundle::open(&dir).is_err());
    }

    #[test]
    fn ids_are_not_paths() {
        let (_root, library, dir) = on_disk(&manifest());
        for id in ["../captures", "/etc", "a/b", "..", ""] {
            assert!(library.by_id(id).is_err(), "{id}");
        }
        let stem = dir.file_stem().unwrap().to_str().unwrap().to_owned();
        for name in [&stem, "17-abc", "latest", dir.to_str().unwrap()] {
            assert!(library.resolve(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn a_recording_is_taken_in_without_losing_the_original() {
        let (root, _, dir) = on_disk(&manifest());
        let movie = root.path().join("movie.mp4");
        fs::write(&movie, b"frames").unwrap();
        adopt(&movie, &dir, "recording.mp4").unwrap();
        adopt(&dir.join("recording.mp4"), &dir, "recording.mp4").unwrap();
        assert_eq!(fs::read(dir.join("recording.mp4")).unwrap(), b"frames");
        assert_eq!(mode(&dir.join("recording.mp4")), 0o600);
        assert!(movie.exists());
        assert!(adopt(&root.path().join("gone"), &dir, "x.mp4").is_err());
    }
}
