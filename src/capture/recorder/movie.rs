//! The movie file: one H.264 picture track and any number of AAC tracks.

use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::{Result, ensure};
use ffmpeg_sys_next as ff;

use super::cuda::Cuda;
use super::disk::Storage;
use super::ffi::{
    Codec, Frame, Mark, NS_TIME_BASE, Options, Output, Packet, VIDEO_TIME_BASE, check, quiet_log,
    rescale,
};
use super::gpu::GpuPicture;
use super::video::{Encoder, VideoEncoder, VideoFormat};

pub(super) const SAMPLE_RATE: u32 = 48_000;
const AAC_FRAME: usize = 1024;
/// What a kill can cost besides what is still on its way here.
const FRAGMENT_US: &str = "200000";

pub(super) struct AudioFormat<'a> {
    pub channels: usize,
    pub title: &'a str,
}

/// Writes fragments while recording and turns the file into an ordinary MP4
/// when finished, so a crash or kill leaves everything but the last moments
/// playable, and a clean stop needs no second copy of the file. Each track is
/// written as it comes: sound takes longer to get here than pictures do.
pub(super) struct Movie {
    output: Output,
    video: VideoEncoder,
    video_stream: usize,
    /// Encoded but not in the file, so that a stop or pause that comes a little
    /// late can still take them back. The last waits for the next picture,
    /// which decides how long it is shown.
    held: VecDeque<Packet>,
    last_pts: Option<i64>,
    /// Up to when pictures are in the file.
    written_pts: i64,
    audio: Vec<AudioTrack>,
    pub pictures: u64,
    /// The encoder remembers every GPU picture it was given until it closes, so
    /// these go last.
    kept: Vec<Arc<GpuPicture>>,
}

impl Movie {
    pub fn create(
        file: impl Storage,
        format: VideoFormat,
        encoders: &[Encoder],
        cuda: Option<&Cuda>,
        audio: &[AudioFormat<'_>],
    ) -> Result<Self> {
        quiet_log();
        let mut output = Output::create(file, "mp4")?;
        let global_header = output.wants_global_header();
        let video = VideoEncoder::open(format, encoders, cuda, global_header)?;
        let video_stream = output.add_stream(&video.codec, None)?;
        let audio = audio
            .iter()
            .map(|format| AudioTrack::add(&mut output, format, global_header))
            .collect::<Result<_>>()?;
        output.begin(&Options::new(&[
            (
                "movflags",
                "+hybrid_fragmented+delay_moov+default_base_moof",
            ),
            ("frag_duration", FRAGMENT_US),
        ])?)?;
        Ok(Self {
            output,
            video,
            video_stream,
            held: VecDeque::new(),
            last_pts: None,
            written_pts: 0,
            audio,
            pictures: 0,
            kept: Vec::new(),
        })
    }

    pub fn encoder(&self) -> Encoder {
        self.video.kind
    }

    /// Keeps `pictures` for as long as the encoder is open.
    pub fn keep(&mut self, pictures: Vec<Arc<GpuPicture>>) {
        self.kept = pictures;
    }

    /// Pictures have to be in the CUDA memory `create` was given.
    pub fn is_on_gpu(&self) -> bool {
        self.video.on_gpu
    }

    /// Shows `picture` from `at_ns` of capture time until the next one.
    pub fn show(&mut self, picture: &Frame, at_ns: u64) -> Result<()> {
        let mut pts = to_pts(at_ns);
        if let Some(last) = self.last_pts {
            // A frame can be stamped with a refresh still to come; one right
            // after a pause can then map to the same moment or just before.
            pts = pts.max(last + 1);
        }
        self.last_pts = Some(pts);
        self.pictures += 1;
        self.video.encode(picture, pts)?;
        self.drain_video()
    }

    fn drain_video(&mut self) -> Result<()> {
        while let Some(packet) = self.video.receive()? {
            if let Some(last) = self.held.back_mut() {
                last.set_duration(packet.pts() - last.pts());
            }
            self.held.push_back(packet);
        }
        Ok(())
    }

    /// Puts the pictures that were over by `before_ns` of capture time in the
    /// file.
    pub fn release(&mut self, before_ns: u64) -> Result<()> {
        let before = to_pts(before_ns);
        while self.held.get(1).is_some_and(|next| next.pts() <= before) {
            self.write_next()?;
        }
        Ok(())
    }

    fn write_next(&mut self) -> Result<()> {
        if let Some(packet) = self.held.pop_front() {
            self.written_pts = packet.pts() + packet.duration();
            self.output.write_now(self.video_stream, &packet)?;
        }
        Ok(())
    }

    /// Drops the pictures from `end_ns` on that are not in the file yet.
    /// Another picture can follow.
    pub fn take_back(&mut self, end_ns: u64) {
        let end = to_pts(end_ns);
        while self.held.back().is_some_and(|last| last.pts() >= end) {
            self.held.pop_back();
            self.pictures -= 1;
            // What comes next cannot build on a picture that is gone.
            self.video.restart();
        }
        self.last_pts = self.last_pts.map(|last| last.min(end - 1));
    }

    /// The last picture is still to be written, and can be shown for as long as
    /// it takes.
    pub fn is_open_ended(&self) -> bool {
        !self.held.is_empty()
    }

    /// Up to when the file has pictures already.
    pub fn written_ns(&self) -> u64 {
        rescale(self.written_pts, VIDEO_TIME_BASE, NS_TIME_BASE) as u64
    }

    /// Appends interleaved samples to an audio track.
    pub fn hear(&mut self, track: usize, samples: &[f32]) -> Result<()> {
        self.audio[track].push(samples, &mut self.output)
    }

    /// Puts everything up to `end_ns` of capture time in the file, before a
    /// pause. The next picture comes at that time or later.
    pub fn flush(&mut self, end_ns: u64) -> Result<()> {
        self.release_held(end_ns)?;
        // Before that the file has no header, which describes every track.
        if self.pictures > 0 && self.audio.iter().all(|track| track.written) {
            self.output.end_fragment()?;
        }
        Ok(())
    }

    /// Writes the pictures from before `end_ns`, the last shown up to there.
    fn release_held(&mut self, end_ns: u64) -> Result<()> {
        self.take_back(end_ns);
        if let Some(last) = self.held.back_mut() {
            last.set_duration((to_pts(end_ns) - last.pts()).max(1));
        }
        while !self.held.is_empty() {
            self.write_next()?;
        }
        Ok(())
    }

    /// Ends the movie at `end_ns` of capture time.
    pub fn finish(&mut self, end_ns: u64) -> Result<()> {
        self.write_the_rest(end_ns)?;
        self.output.finish()
    }

    /// Writes what is left from before `end_ns` but leaves the file in
    /// fragments, and tells where they are.
    pub fn finish_in_fragments(mut self, end_ns: u64) -> Vec<Mark> {
        let written = self
            .write_the_rest(end_ns)
            .and_then(|()| self.output.end_fragment());
        if let Err(err) = written {
            // Then the file ends with an earlier fragment.
            tracing::warn!(err = %err, "the end of a movie was not written");
        }
        self.output.marks().to_vec()
    }

    fn write_the_rest(&mut self, end_ns: u64) -> Result<()> {
        self.video.finish()?;
        self.drain_video()?;
        self.release_held(end_ns)?;
        for track in &mut self.audio {
            track.finish(&mut self.output)?;
        }
        Ok(())
    }
}

fn to_pts(ns: u64) -> i64 {
    rescale(ns as i64, NS_TIME_BASE, VIDEO_TIME_BASE)
}

struct AudioTrack {
    codec: Codec,
    stream: usize,
    channels: usize,
    pending: Vec<f32>,
    pts: i64,
    /// The file has some of this track.
    written: bool,
}

impl AudioTrack {
    fn add(output: &mut Output, format: &AudioFormat<'_>, global_header: bool) -> Result<Self> {
        ensure!((1..=2).contains(&format.channels), "mono or stereo only");
        let (mut codec, encoder) = Codec::encoder("aac")?;
        // SAFETY: the context is ours and not open yet.
        unsafe {
            let context = codec.as_ptr();
            (*context).sample_fmt = ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP;
            (*context).sample_rate = SAMPLE_RATE as i32;
            ff::av_channel_layout_default(&mut (*context).ch_layout, format.channels as i32);
            (*context).bit_rate = 96_000 * format.channels as i64;
            (*context).time_base = ff::AVRational {
                num: 1,
                den: SAMPLE_RATE as i32,
            };
            if global_header {
                (*context).flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            }
        }
        codec.open(encoder, &Options::default(), "open the AAC encoder")?;
        let stream = output.add_stream(&codec, Some(format.title))?;
        Ok(Self {
            codec,
            stream,
            channels: format.channels,
            pending: Vec::new(),
            pts: 0,
            written: false,
        })
    }

    fn push(&mut self, samples: &[f32], output: &mut Output) -> Result<()> {
        self.pending.extend_from_slice(samples);
        let frame = AAC_FRAME * self.channels;
        let whole = self.pending.len() / frame * frame;
        let ready: Vec<f32> = self.pending.drain(..whole).collect();
        for samples in ready.chunks_exact(frame) {
            self.encode(samples, output)?;
        }
        Ok(())
    }

    fn finish(&mut self, output: &mut Output) -> Result<()> {
        let rest = std::mem::take(&mut self.pending);
        if !rest.is_empty() {
            self.encode(&rest, output)?;
        }
        self.codec.send_frame(None)?;
        self.drain(output)
    }

    fn encode(&mut self, samples: &[f32], output: &mut Output) -> Result<()> {
        let count = samples.len() / self.channels;
        let mut frame = Frame::new()?;
        // SAFETY: the frame gets `count` samples per channel in one plane per
        // channel, and exactly those are written.
        unsafe {
            let raw = frame.as_ptr();
            (*raw).nb_samples = count as i32;
            (*raw).format = ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP as i32;
            (*raw).sample_rate = SAMPLE_RATE as i32;
            ff::av_channel_layout_default(&mut (*raw).ch_layout, self.channels as i32);
            check(ff::av_frame_get_buffer(raw, 0), "allocate audio")?;
            for channel in 0..self.channels {
                let plane =
                    std::slice::from_raw_parts_mut((*raw).data[channel].cast::<f32>(), count);
                for (to, from) in plane
                    .iter_mut()
                    .zip(samples[channel..].iter().step_by(self.channels))
                {
                    *to = *from;
                }
            }
        }
        frame.set_pts(self.pts);
        self.pts += count as i64;
        self.codec.send_frame(Some(&frame))?;
        self.drain(output)
    }

    fn drain(&mut self, output: &mut Output) -> Result<()> {
        while let Some(packet) = self.codec.receive_packet()? {
            output.write_now(self.stream, &packet)?;
            self.written = true;
        }
        Ok(())
    }
}
