//! Finishes the movie of a recording whose process was killed.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use ffmpeg_sys_next as ff;
use tracing::warn;

use super::decode::{Input, MovieInfo, probe};
use super::ffi::{
    MS_TIME_BASE, Mark, Options, Output, Packet, VIDEO_TIME_BASE, is_out_of_space, rescale, to_pts,
};

/// What rounding to milliseconds can make of the same time.
const ROUNDING_MS: u64 = 1;
/// How much shorter a sound track may look, by its encoder's lead-in.
const LEAD_IN_MS: u64 = 22;
/// How much earlier than a cut sound can end: two packets of 1024 samples.
const SOUND_SHORT_MS: u64 = 43;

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

/// The part of a movie in fragments to keep.
#[derive(Clone, Copy)]
struct Part {
    until_ns: u64,
    /// The last fragment that is needed for it.
    needed: Mark,
}

impl Part {
    /// Whether this is all that should have been read. Reading stops at damage
    /// as it does at the end, so what was read does not tell by itself.
    fn is_all(&self, kept: &Kept) -> bool {
        let until = to_pts(self.until_ns).min(self.needed.picture_end);
        let until_ms = rescale(until, VIDEO_TIME_BASE, MS_TIME_BASE) as u64;
        let sound_ms = self.until_ns.min(self.needed.sound_ns) / 1_000_000;
        kept.tracks.iter().all(|track| {
            if track.is_sound {
                track.end_ms + SOUND_SHORT_MS + ROUNDING_MS >= sound_ms
            } else {
                track.end_ms + ROUNDING_MS >= until_ms
            }
        })
    }
}

/// Replaces a movie in fragments with a finished one, and returns what that
/// has. On an error the original is still in place.
fn replace_by_copy(movie: &Path, part: Option<Part>) -> Result<Kept> {
    let copy = Copy::beside(movie)?;
    let kept = remux(movie, &copy.0, part.map(|part| part.until_ns))?;
    ensure!(
        part.is_none_or(|part| part.is_all(&kept)),
        "a part of the movie cannot be read; the original is untouched"
    );
    let written = Input::open(&copy.0)
        .and_then(|mut copy| copy.stream_ends())
        .context("check the finished movie")?;
    // A track nothing was left of is not in the file.
    let filled: Vec<&Track> = kept
        .tracks
        .iter()
        .filter(|track| track.packets > 0)
        .collect();
    ensure!(
        filled.len() == written.len()
            && filled.iter().zip(&written).all(|(track, written)| {
                let lead_in = if track.is_sound { LEAD_IN_MS } else { 0 };
                written + lead_in + ROUNDING_MS >= track.end_ms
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
    Ok(kept)
}

/// What is left of a movie that was cut.
pub(super) struct Cut {
    pub info: MovieInfo,
    pub pictures: u64,
    /// For each sound track there was, whether there is anything of it.
    pub sounds: Vec<bool>,
    /// Why this is less than it should be.
    pub failure: Option<anyhow::Error>,
}

/// Finishes a movie in fragments, which end at `marks`, without anything from
/// `end_ns` on. Pictures are exact. A sound packet that tells of sound past the
/// end goes as a whole, so sound can end up to 43 ms early, and of less than
/// that there is none. This costs one copy of the movie; without room for that,
/// or if it fails, the movie is cut to its last fragment from before the end
/// instead, and left unfinished.
pub(super) fn cut(movie: &Path, marks: &[Mark], end_ns: u64) -> Result<Cut> {
    cut_with(movie, marks, end_ns, |movie, part| {
        replace_by_copy(movie, Some(part))
    })
}

fn cut_with(
    movie: &Path,
    marks: &[Mark],
    end_ns: u64,
    finish: impl FnOnce(&Path, Part) -> Result<Kept>,
) -> Result<Cut> {
    let file = File::options().write(true).open(movie)?;
    let length = file.metadata()?.len();
    // Later fragments never made it to the disk.
    let marks = &marks[..marks.partition_point(|mark| mark.length <= length)];
    let last = marks.last().context("no part of it is complete")?;
    // First, so that a kill from here on leaves next to nothing from after the
    // end.
    let needed = *marks
        .iter()
        .find(|mark| mark.covers(end_ns))
        .unwrap_or(last);
    file.set_len(needed.length)?;
    let part = Part {
        until_ns: end_ns,
        needed,
    };
    let (kept, failure) = match finish(movie, part) {
        Ok(kept) => (kept, None),
        Err(err) => {
            warn!(err = format!("{err:#}"), "a movie ends a little early");
            let whole = marks
                .iter()
                .rev()
                .find(|mark| mark.is_within(end_ns) && mark.length <= needed.length);
            file.set_len(whole.map_or(0, |mark| mark.length))?;
            whole.context("no complete part of it is from before the end")?;
            // Damage can keep readers from getting even that far.
            (read_through(movie, None, |_| Ok(()))?, Some(err))
        }
    };
    let mut info = probe(movie)?;
    if failure.is_some()
        && let Some(video) = kept.tracks.iter().find(|track| !track.is_sound)
    {
        info.duration_ms = video.end_ms;
    }
    Ok(Cut {
        info,
        pictures: kept
            .tracks
            .iter()
            .filter(|track| !track.is_sound)
            .map(|track| track.packets)
            .sum(),
        sounds: kept
            .tracks
            .iter()
            .filter(|track| track.is_sound)
            .map(|track| track.packets > 0)
            .collect(),
        failure,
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

/// What was read of a movie.
struct Kept {
    tracks: Vec<Track>,
}

#[derive(Clone, Default)]
struct Track {
    is_sound: bool,
    packets: u64,
    /// When the last packet ends.
    end_ms: u64,
}

/// Copies every complete packet. The file's own idea of its length counts what
/// was never written. With `until_ns`, nothing from after that is copied.
fn remux(from: &Path, to: &Path, until_ns: Option<u64>) -> Result<Kept> {
    let input = Input::open(from)?;
    let mut output = Output::create(super::create_private(to)?, "mp4")?;
    for index in 0..input.stream_count() {
        // SAFETY: the stream belongs to the open input.
        unsafe { output.copy_stream(input.stream(index)) }?;
    }
    drop(input);
    output.begin(&Options::default())?;
    let kept = read_through(from, until_ns, |packet| {
        output.write(packet.stream(), packet)
    })?;
    output.finish()?;
    Ok(kept)
}

/// Gives every complete packet from before `until_ns` to `each`.
fn read_through(
    movie: &Path,
    until_ns: Option<u64>,
    mut each: impl FnMut(Packet) -> Result<()>,
) -> Result<Kept> {
    let mut input = Input::open(movie)?;
    let mut tracks = vec![Track::default(); input.stream_count()];
    for index in input.sounds() {
        tracks[index].is_sound = true;
    }
    let mut packet = Packet::new()?;
    while input.read(&mut packet)? {
        // SAFETY: the packet was just read.
        let torn = unsafe { (*packet.as_ptr()).flags & ff::AV_PKT_FLAG_CORRUPT != 0 };
        if !torn && until_ns.is_none_or(|until| input.trim(&mut packet, until)) {
            let track = &mut tracks[packet.stream()];
            track.packets += 1;
            track.end_ms = track.end_ms.max(input.end_of(&packet));
            each(std::mem::replace(&mut packet, Packet::new()?))?;
        }
    }
    Ok(Kept { tracks })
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
