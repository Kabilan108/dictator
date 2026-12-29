//! Converts a finished movie to a format for sharing.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use ffmpeg_sys_next as ff;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::decode::{VideoReader, probe};
use super::ffi::{Codec, Frame, Graph, Options, Output};
use crate::capture::protocol::ExportFormat;

const GIF_FPS: u32 = 15;

/// Writes `movie` to `output` as `format`, without sound. `progress` gets the
/// fraction done, rising from 0 to 1. `output` only appears once complete, so
/// an error, which `cancel` causes too, leaves nothing behind.
pub fn export(
    movie: &Path,
    format: ExportFormat,
    output: &Path,
    cancel: &CancellationToken,
    mut progress: impl FnMut(f32),
) -> Result<()> {
    let mut job = Job {
        cancel,
        progress: &mut progress,
        from: 0.0,
        share: 1.0,
    };
    let partial = PartialFile::beside(output)?;
    match format {
        ExportFormat::Gif => gif(movie, &partial.file, &mut job)?,
        ExportFormat::Webm => webm(movie, &partial.file, &mut job)?,
    }
    job.check()?;
    std::fs::rename(&partial.path, output)
        .with_context(|| format!("could not write {}", output.display()))?;
    progress(1.0);
    Ok(())
}

/// Who to tell how far the export is, and whether it is still wanted.
struct Job<'a> {
    cancel: &'a CancellationToken,
    progress: &'a mut dyn FnMut(f32),
    /// Where the running pass starts, and how much of the whole it is.
    from: f32,
    share: f32,
}

impl Job<'_> {
    fn check(&self) -> Result<()> {
        ensure!(!self.cancel.is_cancelled(), "the export was cancelled");
        Ok(())
    }

    fn report(&mut self, done: f32) -> Result<()> {
        (self.progress)(self.from + done.clamp(0.0, 1.0) * self.share);
        self.check()
    }
}

/// A new file only the user can read, deleted unless it was renamed away.
struct PartialFile {
    path: PathBuf,
    file: File,
}

impl PartialFile {
    fn beside(output: &Path) -> Result<Self> {
        let output = std::path::absolute(output)?;
        let name = output
            .file_name()
            .context("the export needs a file name")?
            .to_string_lossy();
        let path = output.with_file_name(format!(".{name}.{}.partial", Uuid::new_v4().simple()));
        let file = super::create_private(&path)
            .with_context(|| format!("could not write to {}", path.display()))?;
        Ok(Self { path, file })
    }
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Two passes: the first finds the 256 colours that suit the whole movie.
fn gif(movie: &Path, output: &File, job: &mut Job<'_>) -> Result<()> {
    job.share = 0.4;
    let palette = filter_movie(
        movie,
        |source| format!("{source}[in];[in]fps={GIF_FPS},palettegen,buffersink@out"),
        None,
        job,
    )?;
    (job.from, job.share) = (0.4, 0.6);
    encode_movie(
        movie,
        |source| {
            format!(
                "{source}[in];\
                 buffer@palette=video_size=16x16:pix_fmt=bgra:time_base=1/{GIF_FPS}[palette];\
                 [in]fps={GIF_FPS}[pictures];\
                 [pictures][palette]paletteuse,format=pal8,buffersink@out"
            )
        },
        Some(palette.context("the movie has no pictures")?),
        job,
        |frame, time_base| {
            let (mut codec, encoder) = Codec::encoder("gif")?;
            set_picture(&mut codec, frame, time_base);
            codec.open(encoder, &Options::default(), "open the GIF encoder")?;
            Encoding::begin(output, "gif", codec)
        },
    )
}

fn webm(movie: &Path, output: &File, job: &mut Job<'_>) -> Result<()> {
    encode_movie(
        movie,
        |source| format!("{source}[in];[in]format=yuv420p,buffersink@out"),
        None,
        job,
        |frame, time_base| {
            let (mut codec, encoder) = Codec::encoder("libvpx-vp9")?;
            set_picture(&mut codec, frame, time_base);
            let threads = std::thread::available_parallelism().map_or(1, |count| count.get());
            // SAFETY: the context is not open yet.
            unsafe {
                (*codec.as_ptr()).bit_rate = 0;
                (*codec.as_ptr()).gop_size = 240;
                (*codec.as_ptr()).thread_count = threads.min(16) as i32;
            }
            // The encoder's own default speed takes minutes per minute of a
            // full screen.
            let options = Options::new(&[
                ("crf", "32"),
                ("row-mt", "1"),
                ("deadline", "good"),
                ("cpu-used", "4"),
            ])?;
            codec.open(encoder, &options, "open the VP9 encoder")?;
            Encoding::begin(output, "webm", codec)
        },
    )
}

fn set_picture(codec: &mut Codec, frame: &Frame, time_base: ff::AVRational) {
    // SAFETY: both are valid, and the codec is not open yet.
    unsafe {
        let (context, frame) = (codec.as_ptr(), frame.as_ptr());
        (*context).width = (*frame).width;
        (*context).height = (*frame).height;
        (*context).pix_fmt = std::mem::transmute::<i32, ff::AVPixelFormat>((*frame).format);
        (*context).time_base = time_base;
        (*context).colorspace = (*frame).colorspace;
        (*context).color_range = (*frame).color_range;
        (*context).color_primaries = (*frame).color_primaries;
        (*context).color_trc = (*frame).color_trc;
    }
}

struct Encoding {
    codec: Codec,
    output: Output,
}

impl Encoding {
    fn begin(file: &File, muxer: &str, codec: Codec) -> Result<Self> {
        let mut output = Output::create(file.try_clone()?, muxer)?;
        output.add_stream(&codec, None)?;
        output.begin(&Options::default())?;
        Ok(Self { codec, output })
    }

    fn encode(&mut self, frame: &Frame) -> Result<()> {
        self.codec.send_frame(Some(frame))?;
        while self.write_next()? {}
        Ok(())
    }

    /// Whether the encoder had a packet to write.
    fn write_next(&mut self) -> Result<bool> {
        let packet = self.codec.receive_packet()?;
        let written = packet.is_some();
        if let Some(packet) = packet {
            self.output.write(0, packet)?;
        }
        Ok(written)
    }
}

/// Filters a movie and encodes every frame that comes out. `open` makes the
/// encoder once the first frame tells its size and format.
fn encode_movie(
    movie: &Path,
    describe: impl FnOnce(&str) -> String,
    palette: Option<Frame>,
    job: &mut Job<'_>,
    open: impl Fn(&Frame, ff::AVRational) -> Result<Encoding>,
) -> Result<()> {
    let mut encoding = None;
    run_filter(
        movie,
        describe,
        palette,
        job,
        &mut |mut frame, time_base| {
            // SAFETY: the frame is valid. A type left by the decoder would force
            // the encoder's choice of keyframes.
            unsafe { (*frame.as_ptr()).pict_type = ff::AVPictureType::AV_PICTURE_TYPE_NONE };
            if frame.pts() == ff::AV_NOPTS_VALUE {
                frame.set_pts(0);
            }
            let encoding = match &mut encoding {
                Some(encoding) => encoding,
                empty => empty.insert(open(&frame, time_base)?),
            };
            encoding.encode(&frame)
        },
    )?;
    let Some(mut encoding) = encoding else {
        bail!("the movie has no pictures");
    };
    encoding.codec.send_frame(None)?;
    while encoding.write_next()? {
        job.check()?;
    }
    encoding.output.finish()
}

/// Filters a movie down to its last output frame.
fn filter_movie(
    movie: &Path,
    describe: impl FnOnce(&str) -> String,
    palette: Option<Frame>,
    job: &mut Job<'_>,
) -> Result<Option<Frame>> {
    let mut last = None;
    run_filter(movie, describe, palette, job, &mut |frame, _| {
        last = Some(frame);
        Ok(())
    })?;
    Ok(last)
}

fn run_filter(
    movie: &Path,
    describe: impl FnOnce(&str) -> String,
    palette: Option<Frame>,
    job: &mut Job<'_>,
    each: &mut dyn FnMut(Frame, ff::AVRational) -> Result<()>,
) -> Result<()> {
    let duration_ms = probe(movie)?.duration_ms.max(1);
    let mut reader = VideoReader::open(movie)?;
    let first = reader.next_frame()?.context("the movie has no pictures")?;
    let time_base = reader.time_base();
    // SAFETY: the frame is valid.
    let (colorspace, range) = unsafe {
        let frame = &*first.as_ptr();
        (frame.colorspace as i32, frame.color_range as i32)
    };
    let mut graph = Graph::parse(&describe(&format!(
        "buffer@movie=video_size={}x{}:pix_fmt={}:time_base={}/{}:colorspace={colorspace}:range={range}",
        first.width(),
        first.height(),
        first.format(),
        time_base.num,
        time_base.den,
    )))?;
    if let Some(palette) = &palette {
        graph.push("buffer@palette", Some(palette))?;
        graph.push("buffer@palette", None)?;
    }
    let out_time_base = graph.out_time_base()?;
    let mut next = Some(first);
    while let Some(frame) = next {
        graph.push("buffer@movie", Some(&frame))?;
        while let Some(filtered) = graph.pull()? {
            each(filtered, out_time_base)?;
        }
        job.report(reader.time_ms(&frame) as f32 / duration_ms as f32)?;
        next = reader.next_frame()?;
    }
    graph.push("buffer@movie", None)?;
    while let Some(filtered) = graph.pull()? {
        job.check()?;
        each(filtered, out_time_base)?;
    }
    Ok(())
}
