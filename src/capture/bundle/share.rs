//! The files an agent gets, for a chat to upload to wherever its agent runs:
//! `summary.md`, `transcript.md`, the contact sheet, and a zip with everything
//! else.

use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

use super::said::{TRANSCRIPT, transcript_markdown};
use super::store::{Bundle, SUMMARY, inside, open_plain, stage_with, sync_folder, write_private};
use crate::capture::model::Annotation;

pub const DETAILS: &str = "details.zip";
/// A larger movie is left out, because chats refuse large files.
const MOVIE_LIMIT: u64 = 40_000_000;

/// The movie's name, if it goes into the zip.
pub(super) fn shared_movie<'a>(dir: &Path, annotation: &'a Annotation) -> Option<&'a str> {
    let name = annotation.video.as_deref()?;
    let file = inside(dir, name).ok()?.metadata().ok()?;
    (file.is_file() && file.len() <= MOVIE_LIMIT).then_some(name)
}

/// Writes the zip, unless there is nothing to put in it.
pub(super) fn pack(dir: &Path, annotation: &Annotation) -> Result<()> {
    let keyframes = annotation.keyframes.iter().map(|k| k.file.as_str());
    let is_there = |name: &&str| inside(dir, name).is_ok_and(|path| path.is_file());
    let names: Vec<&str> = keyframes
        .chain(shared_movie(dir, annotation))
        .filter(is_there)
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    // Pictures and movies are compressed already.
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o600);
    stage_with(&dir.join(DETAILS), |file| {
        let mut zip = ZipWriter::new(file);
        for name in names {
            let mut from = open_plain(&inside(dir, name)?)?;
            zip.start_file(name, options)?;
            io::copy(&mut from, &mut zip).with_context(|| format!("could not pack {name}"))?;
        }
        zip.finish()?;
        Ok(())
    })?
    .replace()?;
    sync_folder(dir)
}

/// Writes what was said on its own, unless nothing was or it is there. Returns
/// whether anything was said.
pub(super) fn write_transcript(dir: &Path, annotation: &Annotation) -> Result<bool> {
    let Some(text) = transcript_markdown(annotation) else {
        return Ok(false);
    };
    let path = inside(dir, TRANSCRIPT)?;
    if std::fs::read(&path).ok().as_deref() != Some(text.as_bytes()) {
        write_private(&path, text.as_bytes())?;
    }
    Ok(true)
}

impl Bundle {
    /// The files to hand over, none of which names a path of this machine. A
    /// bundle from before there was a zip or a transcript gets them now.
    pub fn attachments(&self) -> Result<Vec<PathBuf>> {
        self.share_summary()?;
        if self.file(DETAILS).is_err() {
            pack(&self.dir, &self.annotation)?;
        }
        let said = write_transcript(&self.dir, &self.annotation)?;
        let transcript = if said { TRANSCRIPT } else { "" };
        let named = [SUMMARY, transcript, &self.annotation.contact_sheet, DETAILS];
        Ok(named
            .into_iter()
            .filter(|name| !name.is_empty())
            .filter_map(|name| self.file(name).ok())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    use super::super::fixture;
    use super::*;

    const ALL: [&str; 4] = [SUMMARY, TRANSCRIPT, "contact-sheet.png", DETAILS];

    fn contents(path: &Path) -> Vec<(String, Vec<u8>)> {
        let mut zip = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        (0..zip.len())
            .map(|index| {
                let mut entry = zip.by_index(index).unwrap();
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                (entry.name().unwrap().into_owned(), bytes)
            })
            .collect()
    }

    fn names(files: &[PathBuf]) -> Vec<&str> {
        let names = files.iter().map(|file| file.file_name().unwrap());
        names.map(|name| name.to_str().unwrap()).collect()
    }

    #[test]
    fn the_zip_has_every_keyframe_and_a_movie_that_is_not_too_large() {
        let (_root, bundle) = fixture::on_disk();
        let files = bundle.attachments().unwrap();
        assert_eq!(names(&files), ALL);
        let packed = contents(&files[3]);
        let mut expected: Vec<String> = (1..=5)
            .map(|index| format!("frames/frame-{index:02}.png"))
            .collect();
        expected.push("recording.mp4".into());
        let packed_names: Vec<&String> = packed.iter().map(|(name, _)| name).collect();
        assert_eq!(packed_names, expected.iter().collect::<Vec<_>>());
        for (name, bytes) in &packed {
            assert_eq!(*bytes, std::fs::read(bundle.dir.join(name)).unwrap());
        }

        let movie = File::options()
            .write(true)
            .open(bundle.dir.join("recording.mp4"))
            .unwrap();
        for (length, included) in [(MOVIE_LIMIT, true), (MOVIE_LIMIT + 1, false)] {
            movie.set_len(length).unwrap();
            let shared = shared_movie(&bundle.dir, &bundle.annotation);
            assert_eq!(shared.is_some(), included, "{length}");
        }
        pack(&bundle.dir, &bundle.annotation).unwrap();
        assert_eq!(contents(&files[3]).len(), 5);
        let bundle = Bundle::open(&bundle.dir).unwrap();
        let summary = std::fs::read_to_string(bundle.dir.join(SUMMARY)).unwrap();
        assert!(!summary.contains("recording.mp4"), "{summary}");
    }

    #[test]
    fn an_old_bundle_gets_the_files_it_lacks_and_a_summary_without_paths() {
        let (_root, bundle) = fixture::on_disk();
        for made in [DETAILS, TRANSCRIPT] {
            std::fs::remove_file(bundle.dir.join(made)).unwrap();
        }
        let old = format!("[dictator-capture 0:12 · {}]\n", bundle.dir.display());
        std::fs::write(bundle.dir.join(SUMMARY), old).unwrap();

        let files = Bundle::open(&bundle.dir).unwrap().attachments().unwrap();
        assert_eq!(names(&files), ALL);
        for made in &files[1..] {
            let mode = made.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let summary = std::fs::read_to_string(&files[0]).unwrap();
        assert!(!summary.contains(bundle.dir.to_str().unwrap()), "{summary}");
    }

    /// A bundle with an event from a newer version, and this `summary.md`.
    fn partly_known(summary: &str) -> (tempfile::TempDir, Bundle, Vec<u8>) {
        let (root, bundle) = fixture::on_disk();
        let mut manifest = bundle.manifest.clone();
        let events = manifest["annotation"]["events"].as_array_mut().unwrap();
        events.push(serde_json::json!({"kind": "telepathy", "t": 3}));
        let manifest = serde_json::to_vec(&manifest).unwrap();
        write_private(&bundle.dir.join("annotation.json"), &manifest).unwrap();
        write_private(&bundle.dir.join(SUMMARY), summary.as_bytes()).unwrap();
        let bundle = Bundle::open(&bundle.dir).unwrap();
        (root, bundle, manifest)
    }

    #[test]
    fn a_partly_known_bundle_is_handed_over_only_with_a_summary_without_paths() {
        let read = |path: &Path| std::fs::read(path).unwrap();
        let old = "[dictator-capture 0:12 · /home/someone/x.capture]\n- #1 (0:03)\n";
        let (_root, bundle, manifest) = partly_known(old);
        let files = bundle.attachments().unwrap();
        let summary = String::from_utf8(read(&files[0])).unwrap();
        assert!(!summary.contains("someone") && summary.contains("Settings review"));
        assert_eq!(read(&bundle.dir.join("annotation.json")), manifest);

        // What a newer version wrote says more than this one could.
        let new = "[dictator-capture 0:12 · 17-abc]\n- #1 (0:03) “/help”\n  ✶ telepathy\n";
        let (_root, bundle, _) = partly_known(new);
        let files = bundle.attachments().unwrap();
        assert_eq!(read(&files[0]), new.as_bytes());
    }

    #[test]
    fn a_summary_that_cannot_be_made_portable_is_not_handed_over() {
        let (_root, bundle) = fixture::on_disk();
        let summary = bundle.dir.join(SUMMARY);
        std::fs::remove_file(&summary).unwrap();
        // Something in its place that no file can replace.
        std::fs::create_dir_all(summary.join("full")).unwrap();
        let bundle = Bundle::open(&bundle.dir).unwrap();
        let error = format!("{:#}", bundle.attachments().unwrap_err());
        assert!(error.contains("its summary could not"), "{error}");
    }

    #[test]
    fn what_a_bundle_does_not_have_is_not_handed_over() {
        let (_root, mut bundle) = fixture::on_disk();
        std::fs::remove_file(bundle.dir.join(DETAILS)).unwrap();
        bundle
            .update(|annotation| {
                annotation.keyframes.clear();
                annotation.contact_sheet.clear();
                annotation.transcript = Default::default();
                annotation.video = None;
            })
            .unwrap();
        assert_eq!(names(&bundle.attachments().unwrap()), [SUMMARY]);
        let summary = std::fs::read_to_string(bundle.dir.join(SUMMARY)).unwrap();
        assert!(!summary.contains(DETAILS) && !summary.contains(TRANSCRIPT));
    }
}
