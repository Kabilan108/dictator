//! What a crash must not lose. Each recording has a private folder under the
//! state directory from before its first frame until its result is safe; a
//! folder found at startup is a recording to recover.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::machine::After;
use super::ports::{Collected, Movie, RecordingSpec};
use crate::capture::model::Stroke;
use crate::utils::create_private_dir;

const JOURNAL: &str = "journal.json";
const ABANDONED: &str = "abandoned.json";
const NARRATION: &str = "narration.wav";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reached {
    /// The movie was still being written.
    Recording,
    /// The movie is finished and `movie` describes it.
    Finished,
    /// The meeting command was started, and may have done its work.
    HandingOff,
    /// The user cancelled it. All that is left is to delete it.
    Discarded,
}

/// Which file a path meant, so that another one that took its name is left
/// alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileId {
    device: u64,
    inode: u64,
}

impl FileId {
    pub fn of(path: &Path) -> Option<Self> {
        let file = fs::symlink_metadata(path).ok()?;
        Some(Self {
            device: file.dev(),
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
    /// `None` until the collector has said what it saw.
    pub collected: Option<Collected>,
    /// The movie to delete, once `reached` is `Discarded`.
    #[serde(default)]
    pub discarded: Option<FileId>,
}

pub struct Entry {
    folder: PathBuf,
    pub journal: Journal,
}

impl Entry {
    pub fn save(&self) -> Result<()> {
        let temporary = self.folder.join(format!(".{JOURNAL}.tmp"));
        let mut file = private_file(&temporary)?;
        serde_json::to_writer(&mut file, &self.journal)
            .context("failed to encode the recording's journal")?;
        file.flush()
            .and_then(|()| file.get_ref().sync_all())
            .and_then(|()| fs::rename(&temporary, self.folder.join(JOURNAL)))
            .and_then(|()| File::open(&self.folder)?.sync_all())
            .with_context(|| format!("failed to write {}", self.folder.display()))
    }

    /// Saves without failing the recording it is there to protect.
    pub fn save_or_warn(&self) {
        if let Err(error) = self.save() {
            warn!(error = %format!("{error:#}"), "the recording could not be recovered after a crash");
        }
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

    /// Stops trying to recover this one, keeping what there is.
    pub fn abandon(self) {
        let from = self.folder.join(JOURNAL);
        if let Err(error) = fs::rename(&from, self.folder.join(ABANDONED)) {
            warn!(%error, path = %from.display(), "failed to set a journal aside");
        }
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
                collected: None,
                discarded: None,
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
                let journal = read(&folder.join(JOURNAL))?;
                Some(Entry { folder, journal })
            })
            .collect();
        found.sort_by_key(|entry| entry.journal.spec.created_at_ms);
        found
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
