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
use tracing::{debug, warn};

use super::canvas::decode_png;
use super::share::shared_movie;
use super::summary::summary_markdown;
use super::text::names_a_path;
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
                // Doesn't follow links, which could lead out of the library.
                if !entry.file_type().ok()?.is_dir() {
                    return None;
                }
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

    /// A capture by its id, or `latest`. Never takes a path and never follows
    /// a link, so an agent cannot reach another folder.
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
        if fs::symlink_metadata(&dir).is_ok_and(|entry| entry.is_dir()) {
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
    /// Whether all of the manifest could be read.
    whole: bool,
}

impl Bundle {
    /// Opens a bundle anywhere. One whose manifest names a file outside its
    /// folder, or through a link, is refused.
    pub fn open(dir: &Path) -> Result<Self> {
        let dir = dir
            .canonicalize()
            .with_context(|| format!("could not open {}", dir.display()))?;
        let path = dir.join(MANIFEST);
        let bytes = read_limited(&path, MAX_MANIFEST_BYTES)
            .with_context(|| format!("{} is not a finished capture", dir.display()))?;
        let manifest: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("{} is not valid JSON", path.display()))?;
        let (annotation, whole) =
            parse(&manifest).with_context(|| format!("could not read {}", path.display()))?;
        let named = [&annotation.contact_sheet]
            .into_iter()
            .chain(&annotation.video)
            .chain(&annotation.audio)
            .chain(annotation.keyframes.iter().map(|keyframe| &keyframe.file))
            .chain(annotation.marks.iter().filter_map(|m| m.frame.as_ref()));
        for name in named.filter(|name| !name.is_empty()) {
            inside(&dir, name)?;
        }
        let bundle = Self {
            dir,
            annotation,
            manifest,
            whole,
        };
        // What a newer version wrote about things this one can't read stays.
        if whole && let Err(error) = bundle.repair_summary() {
            debug!(err = %format!("{error:#}"), "the summary could not be brought up to date");
        }
        Ok(bundle)
    }

    /// Rewrites `summary.md` when it says something else than the manifest: an
    /// update was cut short between the two, or an older version wrote it.
    fn repair_summary(&self) -> Result<()> {
        let path = self.dir.join(SUMMARY);
        let movie = shared_movie(&self.dir, &self.annotation);
        let summary = summary_markdown(&self.annotation, movie);
        if read_limited(&path, MAX_MANIFEST_BYTES).is_ok_and(|old| old == summary.as_bytes()) {
            return Ok(());
        }
        // Another process may have updated both files since the manifest was
        // read, and its summary is the right one.
        let manifest = read_limited(&self.dir.join(MANIFEST), MAX_MANIFEST_BYTES)?;
        ensure!(
            serde_json::from_slice::<Value>(&manifest)? == self.manifest,
            "the capture was changed just now"
        );
        write_private(&path, summary.as_bytes())
    }

    /// Makes sure that `summary.md` can leave this machine. One by a newer
    /// version says more than this one could, and stays unless it names a path.
    pub(super) fn share_summary(&self) -> Result<()> {
        if !self.whole {
            let summary = read_limited(&self.dir.join(SUMMARY), MAX_MANIFEST_BYTES);
            let summary = summary.unwrap_or_default();
            let is_ours = |line: &&str| !line.starts_with(['-', ' ']);
            let summary = String::from_utf8_lossy(&summary);
            if !summary.is_empty() && !summary.lines().filter(is_ours).any(names_a_path) {
                return Ok(());
            }
        }
        self.repair_summary()
            .context("its summary could not be brought up to date")
    }

    /// The path of a file the manifest names, if it is inside the bundle.
    pub fn file(&self, name: &str) -> Result<PathBuf> {
        let path = inside(&self.dir, name)?;
        ensure!(path.is_file(), "this capture has no {name}");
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
    /// every field this version doesn't know. The manifest is what counts: a
    /// summary that did not follow it is rebuilt when the bundle is opened.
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
        // Both are on disk before either is replaced, so running out of space
        // changes nothing.
        let summary = stage(
            &self.dir.join(SUMMARY),
            summary_markdown(&annotation, shared_movie(&self.dir, &annotation)).as_bytes(),
        )?;
        stage(&self.dir.join(MANIFEST), &manifest_bytes(&manifest)?)?.replace()?;
        if let Err(error) = summary.replace() {
            warn!(err = %format!("{error:#}"), "the summary does not follow the capture yet");
        }
        sync_folder(&self.dir)?;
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

/// The path of `name` in `dir`, reached without going up or through a link.
/// It need not exist.
pub(super) fn inside(dir: &Path, name: &str) -> Result<PathBuf> {
    let refuse = || anyhow!("“{name}” is not a file in this capture");
    let mut path = dir.to_owned();
    for part in Path::new(name).components() {
        let Component::Normal(part) = part else {
            return Err(refuse());
        };
        path.push(part);
        if fs::symlink_metadata(&path).is_ok_and(|entry| entry.is_symlink()) {
            return Err(refuse());
        }
    }
    Ok(path)
}

/// The annotation, and whether all of it could be read.
fn parse(manifest: &Value) -> Result<(Annotation, bool)> {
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
    let mut dropped = drop_unknown::<Mark>(&mut annotation, "marks")
        + drop_unknown::<Event>(&mut annotation, "events")
        + drop_unknown::<Keyframe>(&mut annotation, "keyframes")
        + drop_unknown::<WindowSnapshot>(&mut annotation, "windows")
        + drop_unknown::<CursorSample>(&mut annotation, "cursor");
    // Marks point at strokes by position, so one that can't be read is
    // emptied rather than removed.
    if let Some(Value::Array(strokes)) = annotation.get_mut("strokes") {
        for stroke in strokes {
            if reads::<Stroke>(stroke) {
                continue;
            }
            *stroke = json!({"t0": 0, "t1": 0, "points": []});
            dropped += 1;
        }
    }
    let annotation =
        serde_json::from_value(Value::Object(annotation)).context("its annotation is not valid")?;
    Ok((annotation, dropped == 0))
}

fn reads<T: DeserializeOwned>(value: &Value) -> bool {
    T::deserialize(value).is_ok()
}

/// A newer version may add kinds of marks and events; the rest of the
/// capture is still worth reading. Gives how many were dropped.
fn drop_unknown<T: DeserializeOwned>(annotation: &mut Map<String, Value>, key: &str) -> usize {
    let Some(Value::Array(items)) = annotation.get_mut(key) else {
        return 0;
    };
    let count = items.len();
    items.retain(reads::<T>);
    count - items.len()
}

/// Opens a plain file, and never through a link.
pub(super) fn open_plain(path: &Path) -> Result<File> {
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
    Ok(file)
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = open_plain(path)?;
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
    write_private(&dir.join(MANIFEST), &manifest_bytes(manifest)?)
}

fn manifest_bytes(manifest: &Value) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(manifest)?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST_BYTES,
        "the capture's data is larger than {} MB",
        MAX_MANIFEST_BYTES >> 20
    );
    Ok(bytes)
}

/// Replaces `path` in one step with a file only the user can read.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    stage(path, bytes)?.replace()?;
    sync_folder(path.parent().context("the file has no folder")?)
}

/// Has the folder's names on disk, after a file took a new one.
pub(super) fn sync_folder(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// A finished file waiting to take its name; removed if it never does.
pub(super) struct Staged {
    temporary: PathBuf,
    path: PathBuf,
}

fn stage(path: &Path, bytes: &[u8]) -> Result<Staged> {
    stage_with(path, |file| Ok(file.write_all(bytes)?))
}

pub(super) fn stage_with(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<Staged> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("the file has no name")?;
    let staged = Staged {
        temporary: path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple())),
        path: path.to_owned(),
    };
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged.temporary)
        .map_err(anyhow::Error::from)
        .and_then(|mut file| {
            write(&mut file)?;
            Ok(file.sync_all()?)
        })
        .with_context(|| format!("could not write {}", path.display()))?;
    Ok(staged)
}

impl Staged {
    pub(super) fn replace(self) -> Result<()> {
        fs::rename(&self.temporary, &self.path)
            .with_context(|| format!("could not write {}", self.path.display()))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temporary);
    }
}

/// Puts `source` into the bundle as `name` without touching the original.
/// Costs no space when both are on one filesystem.
pub fn adopt(source: &Path, dir: &Path, name: &str) -> Result<()> {
    let source = source
        .canonicalize()
        .with_context(|| format!("could not find {}", source.display()))?;
    let target = dir.join(name);
    let in_place = fs::symlink_metadata(&target).is_ok_and(|entry| entry.is_file())
        && target.canonicalize().is_ok_and(|target| target == source);
    if !in_place && fs::hard_link(&source, &target).is_err() {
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
    use std::os::unix::fs::symlink;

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
                "contactSheet": "contact-sheet.png", "video": "recording.mp4"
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
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, [MANIFEST], "and no temporary files");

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
    fn a_linked_folder_is_not_in_the_library() {
        let (root, library, dir) = on_disk(&manifest());
        let outside = root.path().join("outside.capture");
        fs::rename(&dir, &outside).unwrap();
        let link = root.path().join("captures/99-link.capture");
        symlink(&outside, &link).unwrap();
        assert_eq!(library.captures().count(), 0);
        for id in ["99-link", "17-abc", "latest"] {
            assert!(library.by_id(id).is_err(), "{id}");
        }
        // Someone typing a path means that bundle, wherever it is.
        for path in [&outside, &link] {
            assert!(library.resolve(path.to_str().unwrap()).is_ok());
        }
    }

    #[test]
    fn a_linked_file_inside_a_bundle_is_refused_even_when_it_stays_inside() {
        let (_root, library, dir) = on_disk(&manifest());
        fs::write(dir.join("other.png"), b"x").unwrap();
        symlink("other.png", dir.join("contact-sheet.png")).unwrap();
        assert!(library.latest().is_err());
        fs::remove_file(dir.join("contact-sheet.png")).unwrap();
        let bundle = library.latest().unwrap();
        fs::create_dir(dir.join("real")).unwrap();
        fs::write(dir.join("real/a.png"), b"x").unwrap();
        symlink("real", dir.join("frames")).unwrap();
        assert!(bundle.file("real/a.png").is_ok());
        assert!(bundle.file("frames/a.png").is_err());
    }

    #[test]
    fn a_manifest_that_leads_outside_its_bundle_is_not_opened() {
        for (field, value) in [
            ("video", json!("../../secret.mp4")),
            ("audio", json!("/etc/passwd")),
            ("contactSheet", json!("a/../../b.png")),
            (
                "keyframes",
                json!([{"index": 1, "t": 1, "reason": "click", "event": "", "file": "../x.png"}]),
            ),
        ] {
            let mut manifest = manifest();
            manifest["annotation"][field] = value;
            let (_root, library, dir) = on_disk(&manifest);
            assert_eq!(library.captures().count(), 0, "{field}");
            let error = library.resolve(dir.to_str().unwrap()).unwrap_err();
            assert!(
                format!("{error:#}").contains("is not a file in"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn a_failed_update_leaves_the_summary_and_manifest_as_they_were() {
        let (_root, _, dir) = on_disk(&manifest());
        fs::write(dir.join(SUMMARY), b"old summary").unwrap();
        let mut bundle = Bundle::open(&dir).unwrap();
        // A folder in the manifest's place cannot be replaced by a file.
        fs::remove_file(dir.join(MANIFEST)).unwrap();
        fs::create_dir_all(dir.join(MANIFEST).join("full")).unwrap();
        assert!(bundle.update(|a| a.title = "New".into()).is_err());
        assert_eq!(fs::read(dir.join(SUMMARY)).unwrap(), b"old summary");
        assert_eq!(bundle.annotation.title, "");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "no stray files");

        fs::remove_file(dir.join(SUMMARY)).unwrap();
        assert!(bundle.update(|a| a.title = "New".into()).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no new summary");
    }

    #[test]
    fn opening_repairs_a_summary_an_interrupted_update_left_behind() {
        let (_root, library, dir) = on_disk(&manifest());
        fs::write(dir.join(SUMMARY), b"by a newer version").unwrap();
        let mut bundle = library.latest().unwrap();
        assert_eq!(
            fs::read(dir.join(SUMMARY)).unwrap(),
            b"by a newer version",
            "which knows marks this one can't read"
        );
        let annotation = &mut bundle.manifest["annotation"];
        for key in ["strokes", "marks", "events"] {
            annotation[key] = json!([]);
        }
        write_manifest(&dir, &bundle.manifest).unwrap();
        let mut bundle = library.latest().unwrap();
        bundle.update(|a| a.title = "Before".into()).unwrap();
        let before = fs::read(dir.join(SUMMARY)).unwrap();
        bundle.update(|a| a.title = "After".into()).unwrap();
        // As if the machine died between replacing the two files.
        fs::write(dir.join(SUMMARY), before).unwrap();
        library.latest().unwrap();
        let summary = fs::read_to_string(dir.join(SUMMARY)).unwrap();
        assert!(summary.contains("“After”"), "{summary}");
        assert_eq!(mode(&dir.join(SUMMARY)), 0o600);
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
        fs::set_permissions(dir.join("recording.mp4"), fs::Permissions::from_mode(0o644)).unwrap();
        adopt(&dir.join("recording.mp4"), &dir, "recording.mp4").unwrap();
        assert_eq!(mode(&dir.join("recording.mp4")), 0o600, "already in place");
        assert!(adopt(&root.path().join("gone"), &dir, "x.mp4").is_err());
    }
}
