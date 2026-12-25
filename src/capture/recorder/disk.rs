//! Files written behind the encoder's back.
//!
//! A write to a busy disk can block for seconds, during which the encoder
//! would drop pictures. Here writes only queue; a thread does the waiting.

use std::fs::File;
use std::os::unix::fs::FileExt as _;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};

/// Minutes of recording. Only a disk that stopped for that long holds the
/// encoder up.
const MOST_QUEUED: usize = 256 << 20;

pub(super) struct DiskFile {
    writes: Option<Sender<(u64, Vec<u8>)>>,
    state: Arc<State>,
    thread: Option<JoinHandle<()>>,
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
    pub fn new(file: File) -> Result<Self> {
        let (writes, queue) = channel();
        let state = Arc::new(State::default());
        let thread = std::thread::Builder::new()
            .name("capture-disk".into())
            .spawn({
                let state = Arc::clone(&state);
                move || write_all(&file, &queue, &state)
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
        self.writes
            .as_ref()
            .and_then(|writes| writes.send((at, bytes.to_vec())).ok())
            .ok_or_else(|| std::io::Error::other("the writing thread ended"))
    }

    /// Waits until everything is written.
    pub fn finish(mut self) -> Result<()> {
        self.join()?;
        match self.lock().failed.take() {
            Some(err) => Err(err.into()),
            None => Ok(()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.state
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn join(&mut self) -> Result<()> {
        self.writes = None;
        match self.thread.take().map(JoinHandle::join) {
            Some(Err(_)) => Err(anyhow!("the writing thread panicked")),
            _ => Ok(()),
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

fn write_all(file: &File, queue: &Receiver<(u64, Vec<u8>)>, state: &State) {
    for (at, bytes) in queue {
        let result = file.write_all_at(&bytes, at);
        let mut progress = state
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        progress.queued -= bytes.len();
        let failed = result.is_err();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_land_in_order_where_they_belong() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        let file = DiskFile::new(File::create(&path).unwrap()).unwrap();
        file.write_at(0, b"....").unwrap();
        file.write_at(4, b"tail").unwrap();
        file.write_at(0, b"head").unwrap();
        file.finish().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"headtail");
    }

    #[test]
    fn a_failed_write_is_reported() {
        let full = File::options().write(true).open("/dev/full").unwrap();
        let file = DiskFile::new(full).unwrap();
        file.write_at(0, b"lost").unwrap();
        let err = file.finish().unwrap_err();
        assert!(err.to_string().contains("No space left"), "{err}");
    }
}
