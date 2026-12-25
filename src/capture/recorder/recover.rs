//! Finishes the movie of a recording whose process was killed.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use ffmpeg_sys_next as ff;

use super::decode::{Input, MovieInfo, probe};
use super::ffi::{Options, Output, Packet};

/// How much shorter a copied track may look, by rounding and the encoder's
/// lead-in. More means the copy went wrong.
const TOLERATED_LOSS_MS: u64 = 100;

/// Turns the fragments a killed recording left into an ordinary movie, in
/// place. A movie that is finished already is left alone. The original is only
/// replaced by a complete, checked copy, so an error or another kill never
/// costs what was recorded. Do not call it on a recording in progress.
pub fn recover(movie: &Path) -> Result<MovieInfo> {
    let movie = &std::path::absolute(movie)?;
    if !is_unfinished(movie).with_context(|| format!("read {}", movie.display()))? {
        return probe(movie);
    }
    let copy = Copy::beside(movie)?;
    let read = remux(movie, &copy.0)?;
    let written = Input::open(&copy.0)
        .and_then(|mut copy| copy.stream_ends())
        .context("check the recovered movie")?;
    ensure!(
        read.len() == written.len()
            && read
                .iter()
                .zip(&written)
                .all(|(read, written)| written + TOLERATED_LOSS_MS >= *read),
        "the recovered movie is incomplete; the original is untouched"
    );
    // On the disk before it takes the original's place.
    File::open(&copy.0)?.sync_all()?;
    std::fs::rename(&copy.0, movie)
        .with_context(|| format!("could not replace {}", movie.display()))?;
    if let Some(directory) = movie.parent() {
        File::open(directory)?.sync_all()?;
    }
    probe(movie)
}

/// Fragments lie open in the file until finishing hides them.
fn is_unfinished(movie: &Path) -> std::io::Result<bool> {
    let mut file = File::open(movie)?;
    let length = file.metadata()?.len();
    let mut at = 0;
    while at + 8 <= length {
        file.seek(SeekFrom::Start(at))?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let [a, b, c, d, kind @ ..] = header;
        if &kind == b"moof" {
            return Ok(true);
        }
        let size = match u32::from_be_bytes([a, b, c, d]) {
            // To the end of the file.
            0 => return Ok(false),
            1 => {
                let mut size = [0; 8];
                if at + 16 > length {
                    return Ok(false);
                }
                file.read_exact(&mut size)?;
                u64::from_be_bytes(size)
            }
            size => u64::from(size),
        };
        if size < 8 {
            return Ok(false);
        }
        at = at.saturating_add(size);
    }
    Ok(false)
}

/// Copies every complete packet, and returns when each track's last one ends.
/// The file's own idea of its length counts what was never written.
fn remux(from: &Path, to: &Path) -> Result<Vec<u64>> {
    let mut input = Input::open(from)?;
    let mut output = Output::create(super::create_private(to)?, "mp4")?;
    for index in 0..input.stream_count() {
        // SAFETY: the stream belongs to the open input.
        unsafe { output.copy_stream(input.stream(index)) }?;
    }
    output.begin(&Options::default())?;
    let mut packet = Packet::new()?;
    let mut ends = vec![0; input.stream_count()];
    while input.read(&mut packet)? {
        // SAFETY: the packet was just read.
        let torn = unsafe { (*packet.as_ptr()).flags & ff::AV_PKT_FLAG_CORRUPT != 0 };
        if !torn {
            let end = &mut ends[packet.stream()];
            *end = input.end_of(&packet).max(*end);
            let packet = std::mem::replace(&mut packet, Packet::new()?);
            output.write(packet.stream(), packet)?;
        }
    }
    output.finish()?;
    Ok(ends)
}

/// Deleted unless it was renamed away.
struct Copy(PathBuf);

impl Copy {
    fn beside(movie: &Path) -> Result<Self> {
        let name = movie.file_name().context("the movie needs a file name")?;
        let copy = movie.with_file_name(format!(".{}.recovering", name.to_string_lossy()));
        // Left by a recovery that was itself killed.
        match std::fs::remove_file(&copy) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                Err(err).with_context(|| format!("delete {}", copy.display()))
            }
            _ => Ok(Self(copy)),
        }
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
