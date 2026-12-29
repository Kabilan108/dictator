//! Files written behind the encoder's back.
//!
//! A write to a busy disk can block for seconds, during which the encoder
//! would drop pictures. Here writes only queue; a thread does the waiting.
//!
//! When a write fails, most likely because the disk is full, the file is cut
//! back to the last point its writer said was complete. That needs no space
//! and leaves a file that ends well.

use std::fs::File;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use tracing::warn;

/// Minutes of recording. Only a disk that stopped for that long holds the
/// encoder up.
const MOST_QUEUED: usize = 256 << 20;

/// What a [`DiskFile`] writes to.
pub(super) trait Storage: Send + 'static {
    fn write_all_at(&self, bytes: &[u8], at: u64) -> std::io::Result<()>;
    fn set_len(&self, length: u64) -> std::io::Result<()>;
    fn len(&self) -> std::io::Result<u64>;
}

impl Storage for File {
    fn write_all_at(&self, bytes: &[u8], at: u64) -> std::io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(self, bytes, at)
    }

    fn set_len(&self, length: u64) -> std::io::Result<()> {
        Self::set_len(self, length)
    }

    fn len(&self) -> std::io::Result<u64> {
        self.metadata().map(|metadata| metadata.len())
    }
}

enum Work {
    Write {
        at: u64,
        bytes: Vec<u8>,
    },
    /// The file is complete up to here once everything before is written.
    Mark(u64),
}

pub(super) struct DiskFile {
    writes: Option<Sender<Work>>,
    state: Arc<State>,
    thread: Option<JoinHandle<Box<dyn Storage>>>,
}

#[derive(Default)]
struct State {
    progress: Mutex<Progress>,
    changed: Condvar,
}

#[derive(Default)]
struct Progress {
    queued: usize,
    failed: Option<std::io::Error>,
}

impl DiskFile {
    pub fn new(file: impl Storage) -> Result<Self> {
        let (writes, queue) = channel();
        let state = Arc::new(State::default());
        let thread = std::thread::Builder::new()
            .name("capture-disk".into())
            .spawn({
                let state = Arc::clone(&state);
                move || {
                    write_all(&file, &queue, &state);
                    Box::new(file) as Box<dyn Storage>
                }
            })
            .context("could not start a writing thread")?;
        Ok(Self {
            writes: Some(writes),
            state,
            thread: Some(thread),
        })
    }

    /// Queues `bytes` for `at`. Fails once an earlier write has.
    pub fn write_at(&self, at: u64, bytes: &[u8]) -> std::io::Result<()> {
        let progress = self.lock();
        let mut progress = self
            .state
            .changed
            .wait_while(progress, |progress| {
                progress.queued > MOST_QUEUED && progress.failed.is_none()
            })
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(err) = &progress.failed {
            return Err(copy(err));
        }
        progress.queued += bytes.len();
        drop(progress);
        let bytes = bytes.to_vec();
        self.writes
            .as_ref()
            .and_then(|writes| writes.send(Work::Write { at, bytes }).ok())
            .ok_or_else(|| std::io::Error::other("the writing thread ended"))
    }

    /// Says that what was written so far is a complete file of `length` bytes,
    /// to fall back on when a later write fails.
    pub fn mark(&self, length: u64) {
        if let Some(writes) = &self.writes {
            // A thread that ended has failed, which the next write reports.
            let _ = writes.send(Work::Mark(length));
        }
    }

    /// Waits until everything is written.
    pub fn finish(&mut self) -> Result<()> {
        self.finish_with(|_| Ok(()))
    }

    /// The same, and then lets `last` change the file, whether or not every
    /// write before worked.
    pub fn finish_with(
        &mut self,
        last: impl FnOnce(&dyn Storage) -> std::io::Result<()>,
    ) -> Result<()> {
        let changed = match self.join()? {
            Some(file) => last(&*file),
            None => Ok(()),
        };
        match self.lock().failed.take() {
            Some(err) => Err(err.into()),
            None => Ok(changed?),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.state
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn join(&mut self) -> Result<Option<Box<dyn Storage>>> {
        self.writes = None;
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(file)) => Ok(Some(file)),
            Some(Err(_)) => Err(anyhow!("the writing thread panicked")),
            None => Ok(None),
        }
    }
}

impl Drop for DiskFile {
    fn drop(&mut self) {
        let _ = self.join();
    }
}

fn copy(err: &std::io::Error) -> std::io::Error {
    match err.raw_os_error() {
        Some(code) => std::io::Error::from_raw_os_error(code),
        None => std::io::Error::other(err.to_string()),
    }
}

fn write_all(file: &impl Storage, queue: &Receiver<Work>, state: &State) {
    let mut complete = 0;
    for work in queue {
        let (result, size) = match work {
            Work::Write { at, bytes } => (file.write_all_at(&bytes, at), bytes.len()),
            Work::Mark(length) => {
                complete = length;
                continue;
            }
        };
        let failed = result.is_err();
        if failed && let Err(err) = file.set_len(complete) {
            warn!(err = %err, "could not cut an incomplete file");
        }
        let mut progress = state
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        progress.queued -= size;
        if let Err(err) = result {
            progress.failed = Some(err);
        }
        drop(progress);
        state.changed.notify_all();
        if failed {
            return;
        }
    }
}

/// A file on a disk with room for `room` bytes.
#[cfg(test)]
pub(super) struct SmallDisk {
    pub file: File,
    pub room: u64,
}

#[cfg(test)]
impl Storage for SmallDisk {
    fn write_all_at(&self, bytes: &[u8], at: u64) -> std::io::Result<()> {
        let fits = (self.room.saturating_sub(at) as usize).min(bytes.len());
        Storage::write_all_at(&self.file, &bytes[..fits], at)?;
        if fits < bytes.len() {
            return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
        }
        Ok(())
    }

    fn set_len(&self, length: u64) -> std::io::Result<()> {
        self.file.set_len(length)
    }

    fn len(&self) -> std::io::Result<u64> {
        Storage::len(&self.file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_leaves_the_last_complete_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        let file = File::create(&path).unwrap();
        let mut disk = DiskFile::new(SmallDisk { file, room: 10 }).unwrap();
        disk.write_at(0, b"whole").unwrap();
        disk.mark(5);
        let _ = disk.write_at(5, b"half of this fits");
        disk.mark(22);
        let _ = disk.write_at(22, b"more");
        assert!(disk.finish().is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"whole");
    }

    #[test]
    fn writes_land_in_order_where_they_belong() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        let mut file = DiskFile::new(File::create(&path).unwrap()).unwrap();
        file.write_at(0, b"....").unwrap();
        file.write_at(4, b"tail").unwrap();
        file.write_at(0, b"head").unwrap();
        file.finish().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"headtail");
    }

    #[test]
    fn a_failed_write_is_reported() {
        let full = File::options().write(true).open("/dev/full").unwrap();
        let mut file = DiskFile::new(full).unwrap();
        file.write_at(0, b"lost").unwrap();
        let err = file.finish().unwrap_err();
        assert!(err.to_string().contains("No space left"), "{err}");
    }
}
