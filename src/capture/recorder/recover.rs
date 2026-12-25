//! Finishes the movie of a recording whose process was killed.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use ffmpeg_sys_next as ff;
use tracing::warn;

use super::decode::{Input, MovieInfo, probe};
use super::ffi::{Mark, Options, Output, Packet, is_out_of_space};

/// How much shorter a copied track may look, by rounding, the encoder's lead-in
/// and the sound packets that reach past a cut. More means the copy went wrong.
const TOLERATED_LOSS_MS: u64 = 150;

/// Turns the fragments a killed recording left into an ordinary movie, in
/// place. A movie that is finished already is left alone. The original is only
/// replaced by a complete, checked copy, so an error or another kill never
/// costs what was recorded. Without room for a copy, a torn end is cut off
/// instead, which leaves a movie that plays but is
/// [`unfinished`](MovieInfo::unfinished); try again when there is room. Do not
/// call it on a recording in progress.
pub fn recover(movie: &Path) -> Result<MovieInfo> {
    recover_with(movie, |movie| replace_by_copy(movie, None).map(drop))
}

fn recover_with(movie: &Path, finish: impl Fn(&Path) -> Result<()>) -> Result<MovieInfo> {
    let movie = &std::path::absolute(movie)?;
    let boxes = scan(movie).with_context(|| format!("read {}", movie.display()))?;
    if boxes.unfinished {
        match finish(movie) {
            Err(err) if is_out_of_space(&err) && boxes.complete > 0 => {
                warn!(err = format!("{err:#}"), "no room to finish a movie");
                let file = File::options().write(true).open(movie)?;
                if file.metadata()?.len() > boxes.complete {
                    file.set_len(boxes.complete)?;
                    file.sync_all()?;
                }
            }
            finished => finished?,
        }
    }
    probe(movie)
}

/// The part of a movie to keep.
#[derive(Clone, Copy)]
struct Part {
    until_ns: u64,
    /// Every track has something up to here.
    all_ns: u64,
}

/// Replaces a movie in fragments with a finished one, and returns how many
/// pictures that has. On an error the original is still in place.
fn replace_by_copy(movie: &Path, part: Option<Part>) -> Result<u64> {
    let copy = Copy::beside(movie)?;
    let kept = remux(movie, &copy.0, part.map(|part| part.until_ns))?;
    let written = Input::open(&copy.0)
        .and_then(|mut copy| copy.stream_ends())
        .context("check the finished movie")?;
    // Reading stops at damage as it does at the end, so what was read is no
    // measure of what there was.
    let expected_ms = part.map_or(0, |part| part.all_ns.min(part.until_ns) / 1_000_000);
    ensure!(
        kept.ends.len() == written.len()
            && kept.ends.iter().zip(&written).all(|(kept, written)| {
                written + TOLERATED_LOSS_MS >= *kept && kept + TOLERATED_LOSS_MS >= expected_ms
            }),
        "the finished movie is incomplete; the original is untouched"
    );
    // On the disk before it takes the original's place.
    File::open(&copy.0)?.sync_all()?;
    std::fs::rename(&copy.0, movie)
        .with_context(|| format!("could not replace {}", movie.display()))?;
    // The movie is whole whichever name survives a power cut.
    if let Some(directory) = movie.parent()
        && let Err(err) = File::open(directory).and_then(|directory| directory.sync_all())
    {
        warn!(err = %err, "could not sync the folder of a movie");
    }
    Ok(kept.pictures)
}

/// What is left of a movie that was cut.
pub(super) struct Cut {
    pub info: MovieInfo,
    pub pictures: u64,
}

/// Finishes a movie in fragments, which end at `marks`, without anything from
/// `end_ns` on. Pictures are exact. A sound packet that tells of sound past the
/// end goes as a whole, so sound can end up to 43 ms early. This costs one copy
/// of the movie; without room for that, or if it fails, the movie is cut to its
/// last fragment from before the end instead, and left unfinished.
pub(super) fn cut(movie: &Path, marks: &[Mark], end_ns: u64) -> Result<Cut> {
    cut_with(movie, marks, end_ns, |movie, part| {
        replace_by_copy(movie, Some(part))
    })
}

fn cut_with(
    movie: &Path,
    marks: &[Mark],
    end_ns: u64,
    finish: impl FnOnce(&Path, Part) -> Result<u64>,
) -> Result<Cut> {
    let file = File::options().write(true).open(movie)?;
    let length = file.metadata()?.len();
    // Later fragments never made it to the disk.
    let marks = &marks[..marks.partition_point(|mark| mark.length <= length)];
    let last = marks.last().context("no part of it is complete")?;
    // First, so that a kill from here on leaves next to nothing from after the
    // end.
    let needed = marks.iter().find(|mark| mark.all_ns >= end_ns);
    let needed = needed.unwrap_or(last);
    file.set_len(needed.length)?;
    let part = Part {
        until_ns: end_ns,
        all_ns: needed.all_ns,
    };
    let pictures = match finish(movie, part) {
        Ok(pictures) => pictures,
        Err(err) => {
            warn!(err = format!("{err:#}"), "a movie ends a little early");
            let whole = marks.iter().rev().find(|mark| {
                // Movie clocks are coarser than nanoseconds.
                mark.none_after_ns <= end_ns + 12_000 && mark.length <= needed.length
            });
            file.set_len(whole.map_or(0, |mark| mark.length))?;
            whole
                .context("no complete part of it is from before the end")?
                .pictures
        }
    };
    Ok(Cut {
        info: probe(movie)?,
        pictures,
    })
}

/// What a movie file's outermost boxes tell.
#[derive(Default)]
pub(super) struct Boxes {
    /// Fragments lie open in the file, which finishing it would hide.
    pub unfinished: bool,
    /// Where the last fragment that is all there ends.
    pub complete: u64,
}

pub(super) fn scan(movie: &Path) -> std::io::Result<Boxes> {
    let mut file = File::open(movie)?;
    let length = file.metadata()?.len();
    let mut boxes = Boxes::default();
    let mut at = 0u64;
    while at + 8 <= length {
        file.seek(SeekFrom::Start(at))?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let [a, b, c, d, kind @ ..] = header;
        let size = match u32::from_be_bytes([a, b, c, d]) {
            1 if at + 16 <= length => {
                let mut size = [0; 8];
                file.read_exact(&mut size)?;
                u64::from_be_bytes(size)
            }
            size => u64::from(size),
        };
        // Smaller sizes mean "to the end" or nonsense.
        let end = if size >= 8 {
            at.saturating_add(size)
        } else {
            u64::MAX
        };
        match &kind {
            b"moof" => boxes.unfinished = true,
            b"mdat" if boxes.unfinished && end <= length => boxes.complete = end,
            _ => {}
        }
        at = end;
    }
    Ok(boxes)
}

struct Kept {
    /// When each track's last packet ends, in milliseconds.
    ends: Vec<u64>,
    pictures: u64,
}

/// Copies every complete packet, and returns what those were.
/// The file's own idea of its length counts what was never written. With
/// `until_ns`, nothing from after that is copied.
fn remux(from: &Path, to: &Path, until_ns: Option<u64>) -> Result<Kept> {
    let mut input = Input::open(from)?;
    let mut output = Output::create(super::create_private(to)?, "mp4")?;
    for index in 0..input.stream_count() {
        // SAFETY: the stream belongs to the open input.
        unsafe { output.copy_stream(input.stream(index)) }?;
    }
    output.begin(&Options::default())?;
    let mut packet = Packet::new()?;
    let mut kept = Kept {
        ends: vec![0; input.stream_count()],
        pictures: 0,
    };
    while input.read(&mut packet)? {
        // SAFETY: the packet was just read.
        let torn = unsafe { (*packet.as_ptr()).flags & ff::AV_PKT_FLAG_CORRUPT != 0 };
        if !torn && until_ns.is_none_or(|until| input.trim(&mut packet, until)) {
            let end = &mut kept.ends[packet.stream()];
            *end = input.end_of(&packet).max(*end);
            kept.pictures += u64::from(input.is_picture(&packet));
            let packet = std::mem::replace(&mut packet, Packet::new()?);
            output.write(packet.stream(), packet)?;
        }
    }
    output.finish()?;
    Ok(kept)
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

#[cfg(test)]
pub(super) fn recover_on_a_full_disk(movie: &Path) -> Result<MovieInfo> {
    recover_with(movie, |_| {
        Err(std::io::Error::from_raw_os_error(libc::ENOSPC)).context("write the movie")
    })
}

#[cfg(test)]
pub(super) fn cut_without_room(movie: &Path, marks: &[Mark], end_ns: u64) -> Result<Cut> {
    cut_with(movie, marks, end_ns, |_, _| {
        Err(std::io::Error::from_raw_os_error(libc::ENOSPC).into())
    })
}
