//! What a crash must not lose. Each recording has a private folder under the
//! state directory from before its first frame until its result is safe; a
//! folder found at startup is a recording to recover.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::machine::After;
use super::ports::{Collected, Movie, RecordingSpec};
use crate::capture::model::{Pause, Stroke};
use crate::utils::create_private_dir;

const JOURNAL: &str = "journal.json";
const ABANDONED: &str = "abandoned.json";
const NARRATION: &str = "narration.wav";
const UNREADABLE_KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reached {
    /// The movie was still being written.
    Recording,
    /// The movie is finished and `movie` describes it.
    Finished,
    /// The meeting command was started, and may have done its work.
    HandingOff,
    /// Everything is done, but the movie is still to be finished once there is
    /// room.
    Unpolished,
    /// The user cancelled it. All that is left is to delete it.
    Discarded,
}

/// Which file a path meant, so that another one that took its name is left
/// alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileId {
    filesystem: u64,
    inode: u64,
}

impl FileId {
    pub fn of(path: &Path) -> Option<Self> {
        let file = fs::symlink_metadata(path).ok()?;
        Some(Self {
            filesystem: filesystem_of(path)?,
            inode: file.ino(),
        })
    }
}

/// Its events can hold typed text, so it has no `Debug`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Journal {
    pub reached: Reached,
    pub after: After,
    /// The service went down on purpose and left the rest for later.
    pub clean: bool,
    /// Recoveries that ended in a crash themselves.
    pub attempts: u32,
    pub spec: RecordingSpec,
    pub movie: Option<Movie>,
    pub strokes: Vec<Stroke>,
    #[serde(default)]
    pub pauses: Vec<Pause>,
    /// `None` until the collector has said what it saw.
    pub collected: Option<Collected>,
    /// Capture time when the stop arrived; nothing after it counts.
    #[serde(default)]
    pub end_ms: Option<u64>,
    /// The movie to delete, once `reached` is `Discarded`.
    #[serde(default)]
    pub discarded: Option<FileId>,
    /// The bundle's folder, from before anything was put in it.
    #[serde(default)]
    pub bundle: Option<PathBuf>,
    /// The filesystem the movie is on, to tell a drive that is away from a
    /// movie that is gone, and a file on the drive from one that shows in its
    /// place while it is away.
    #[serde(default)]
    pub filesystem: Option<u64>,
}

/// What is left of a recording's movie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Content {
    Some,
    /// Empty, or deleted from a folder that is there.
    None,
    /// The drive it is on is not mounted, or cannot be read.
    Unreachable,
}

impl Journal {
    pub fn content(&self) -> Content {
        let movie = &self.spec.movie;
        let found = fs::metadata(movie);
        let looked_in = match &found {
            Ok(_) => filesystem_of(movie),
            Err(_) => movie.parent().and_then(filesystem_of),
        };
        let elsewhere = self.filesystem.is_some() && looked_in != self.filesystem;
        match found {
            _ if elsewhere || looked_in.is_none() => Content::Unreachable,
            Ok(file) if file.len() > 0 => Content::Some,
            Ok(_) => Content::None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Content::None,
            Err(_) => Content::Unreachable,
        }
    }

    /// The movie is somewhere else from now on.
    pub fn moved_to(&mut self, movie: PathBuf) {
        self.filesystem = filesystem_of(&movie).or(self.filesystem);
        self.spec.movie = movie;
    }
}

/// The filesystem's own identifier. Device numbers are handed out anew at every
/// boot, which would make every recording look out of reach after one.
fn filesystem_of(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs is plain data, `path` ends in NUL and both live through
    // the call, which fills the struct when it returns 0.
    unsafe {
        let mut found: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &raw mut found) == 0).then_some(found.f_fsid)
    }
}

pub struct Entry {
    folder: PathBuf,
    pub journal: Journal,
}

impl Entry {
    /// Survives this process, whatever ends it. It does not wait for the disk,
    /// which can take many seconds on a busy machine, and the engine has to
    /// hear of a lock meanwhile; see [`Entry::sync`].
    pub fn save(&self) -> Result<()> {
        let temporary = self.folder.join(format!(".{JOURNAL}.tmp"));
        let mut file = private_file(&temporary)?;
        serde_json::to_writer(&mut file, &self.journal)
            .context("failed to encode the recording's journal")?;
        file.flush()
            .and_then(|()| fs::rename(&temporary, self.folder.join(JOURNAL)))
            .with_context(|| format!("failed to write {}", self.folder.display()))
    }

    /// Makes the last save survive a power cut as well. Not for the engine's
    /// thread.
    pub fn sync(&self) -> Result<()> {
        File::open(self.folder.join(JOURNAL))
            .and_then(|file| file.sync_all())
            .and_then(|()| File::open(&self.folder)?.sync_all())
            .with_context(|| format!("failed to write {}", self.folder.display()))
    }

    /// Saves without failing the recording it is there to protect.
    /// Whether it was saved.
    pub fn save_or_warn(&self) -> bool {
        let saved = self.save();
        if let Err(error) = &saved {
            warn!(error = %format!("{error:#}"), "the recording could not be recovered after a crash");
        }
        saved.is_ok()
    }

    /// Makes sure that nothing brings a cancelled recording back, before it
    /// is deleted.
    pub fn mark_discarded(&mut self) -> Result<()> {
        self.journal.reached = Reached::Discarded;
        self.journal.discarded = FileId::of(&self.journal.spec.movie);
        self.save().or_else(|error| {
            // Without a journal there is nothing to recover either.
            match fs::remove_file(self.folder.join(JOURNAL)) {
                Err(also) if also.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            }
        })
    }

    /// Finishes a cancel that a crash interrupted.
    pub fn finish_discard(self) {
        if self.journal.content() == Content::Unreachable {
            return;
        }
        let movie = &self.journal.spec.movie;
        if self.journal.discarded.is_some()
            && FileId::of(movie) == self.journal.discarded
            && let Err(error) = fs::remove_file(movie)
        {
            warn!(%error, path = %movie.display(), "failed to delete a cancelled recording");
            return;
        }
        self.remove();
    }

    pub fn remove(self) {
        if let Err(error) = fs::remove_dir_all(&self.folder) {
            warn!(%error, folder = %self.folder.display(), "failed to remove a finished journal");
        }
    }

    /// The recording is dealt with. Its journal goes, unless the movie is
    /// still to be finished.
    pub fn retire(mut self) -> Option<Self> {
        let unfinished = matches!(&self.journal.movie, Some(movie) if movie.unfinished);
        if !unfinished || self.journal.content() == Content::None {
            self.remove();
            return None;
        }
        self.journal.reached = Reached::Unpolished;
        self.journal.attempts = 0;
        self.journal.collected = None;
        self.save_or_warn();
        self.forget_narration();
        Some(self)
    }

    fn forget_narration(&self) {
        match fs::remove_file(self.folder.join(NARRATION)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                warn!(%error, folder = %self.folder.display(), "failed to delete a narration");
            }
            _ => {}
        }
    }

    /// Stops trying to recover this one. The journal stays to say where the
    /// movie is, without the keys and the voice, which nobody will use.
    pub fn abandon(mut self) {
        self.journal.collected = None;
        let stripped = self.save().and_then(|()| {
            Ok(fs::rename(
                self.folder.join(JOURNAL),
                self.folder.join(ABANDONED),
            )?)
        });
        if let Err(error) = stripped {
            warn!(error = %format!("{error:#}"), folder = %self.folder.display(), "removing a journal that could not be set aside");
            self.remove();
            return;
        }
        self.forget_narration();
    }
}

#[derive(Clone, Debug)]
pub struct Journals {
    root: PathBuf,
}

impl Journals {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn narration_path(&self, id: &str) -> PathBuf {
        self.root.join(id).join(NARRATION)
    }

    pub fn create(&self, spec: RecordingSpec, after: After) -> Result<Entry> {
        let folder = self.root.join(&spec.id);
        create_private_dir(&self.root)
            .and_then(|()| create_private_dir(&folder))
            .with_context(|| format!("failed to create {}", folder.display()))?;
        let filesystem = spec.movie.parent().and_then(filesystem_of);
        let entry = Entry {
            folder,
            journal: Journal {
                reached: Reached::Recording,
                after,
                clean: false,
                attempts: 0,
                spec,
                movie: None,
                strokes: Vec::new(),
                pauses: Vec::new(),
                collected: None,
                end_ms: None,
                discarded: None,
                bundle: None,
                filesystem,
            },
        };
        entry.save()?;
        Ok(entry)
    }

    /// Recordings an earlier process left, oldest first. Only one service
    /// runs at a time, so none of them is still going.
    pub fn unfinished(&self) -> Vec<Entry> {
        let Ok(folders) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut found: Vec<Entry> = folders
            .filter_map(|folder| {
                let folder = folder.ok()?.path();
                let Some(journal) = read(&folder.join(JOURNAL)) else {
                    forget_unreadable(&folder);
                    return None;
                };
                Some(Entry { folder, journal })
            })
            .collect();
        found.sort_by_key(|entry| entry.journal.spec.created_at_ms);
        found
    }
}

/// A journal from another version may still be read after going back to it,
/// but what it holds is not kept for ever.
fn forget_unreadable(folder: &Path) {
    let age = fs::metadata(folder.join(JOURNAL))
        .and_then(|file| file.modified())
        .ok()
        .and_then(|written| written.elapsed().ok());
    if age.is_some_and(|age| age > UNREADABLE_KEPT)
        && let Err(error) = fs::remove_dir_all(folder)
    {
        warn!(%error, folder = %folder.display(), "failed to delete an old journal");
    }
}

fn read(path: &Path) -> Option<Journal> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes)
        // The error itself can quote the journal, and with it typed text.
        .inspect_err(|error| {
            warn!(line = error.line(), column = error.column(), path = %path.display(), "unreadable journal");
        })
        .ok()
}

fn private_file(path: &Path) -> Result<std::io::BufWriter<File>> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map(std::io::BufWriter::new)
        .with_context(|| format!("failed to create {}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    #[test]
    fn an_unreadable_journal_is_kept_for_a_week() {
        let root = tempfile::tempdir().unwrap();
        let journals = Journals::new(root.path().to_path_buf());
        for (name, days) in [("new", 1), ("old", 8)] {
            let folder = root.path().join(name);
            fs::create_dir(&folder).unwrap();
            let file = File::create(folder.join(JOURNAL)).unwrap();
            let written = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
            file.set_modified(written).unwrap();
        }
        assert!(journals.unfinished().is_empty());
        assert!(root.path().join("new").exists());
        assert!(!root.path().join("old").exists());
    }

    #[test]
    fn a_file_in_place_of_a_missing_drive_is_not_the_movie() {
        let root = tempfile::tempdir().unwrap();
        let movie = root.path().join("demo.mp4");
        let spec = RecordingSpec {
            id: "1".into(),
            created_at_ms: 1,
            preset: Default::default(),
            title: "demo".into(),
            target: Default::default(),
            output: Default::default(),
            movie: movie.clone(),
            narration: None,
            microphone: false,
            desktop_audio: false,
            tracks: Vec::new(),
            keys: Default::default(),
            ink_hold_ms: 650,
            fps: 60,
        };
        let mut older = serde_json::to_value(&spec).unwrap();
        older.as_object_mut().unwrap().remove("ink_hold_ms");
        assert_eq!(
            serde_json::from_value::<RecordingSpec>(older).unwrap(),
            spec
        );
        let journals = Journals::new(root.path().join("journals"));
        let mut journal = journals.create(spec, After::Keep).unwrap().journal;
        assert_eq!(journal.content(), Content::None);
        for text in ["", "frames"] {
            fs::write(&movie, text).unwrap();
            let there = if text.is_empty() {
                Content::None
            } else {
                Content::Some
            };
            assert_eq!(journal.content(), there);
            let real = journal.filesystem;
            journal.filesystem = real.map(|id| id ^ 1);
            assert_eq!(journal.content(), Content::Unreachable);
            journal.filesystem = real;
        }
    }
}
