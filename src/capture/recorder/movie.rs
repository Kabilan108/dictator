//! The movie file: one H.264 picture track and any number of AAC tracks.

use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::{Result, ensure};
use ffmpeg_sys_next as ff;

use super::cuda::Cuda;
use super::disk::Storage;
use super::ffi::{Codec, Frame, Mark, Options, Output, Packet, check, quiet_log, to_pts};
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
    held: VecDeque<(Packet, Timing)>,
    /// Everything since the last key frame in the file, from which the last
    /// picture can be had again.
    group: VecDeque<Packet>,
    /// The last picture in the file, once nothing else is left of it. A movie
    /// has no gaps, so it is shown again until the next one.
    rest: Option<Frame>,
    /// When the pictures inside the encoder are to be shown, unless they were
    /// taken back.
    encoding: VecDeque<Option<Timing>>,
    /// The encoder's own clock, which only ever goes forward.
    encoder_pts: i64,
    last_pts: Option<i64>,
    /// When the first picture was on screen.
    first_own: Option<i64>,
    /// The same for the last one in the file.
    written_own: i64,
    /// Up to when pictures are in the file.
    written_pts: i64,
    audio: Vec<AudioTrack>,
    pub pictures: u64,
    /// The encoder remembers every GPU picture it was given until it closes, so
    /// these go last.
    kept: Vec<Arc<GpuPicture>>,
}

/// When a picture is shown, and where it comes from. Times are on the movie's
/// video clock.
#[derive(Clone, Copy, Debug)]
struct Timing {
    pts: i64,
    /// When it was on screen. It is shown at another time if it begins the
    /// movie or came after a later one, and a repeat has its picture's.
    own: i64,
    /// Not from the screen, but shown to go on with the last one.
    is_repeat: bool,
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
            group: VecDeque::new(),
            rest: None,
            encoding: VecDeque::new(),
            encoder_pts: 0,
            last_pts: None,
            first_own: None,
            written_own: 0,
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

    /// Shows `picture`, which was on screen at `own_ns` of capture time, from
    /// then until the next one. The first begins the movie.
    pub fn show(&mut self, picture: &Frame, own_ns: u64) -> Result<()> {
        let own = to_pts(own_ns);
        // Repeats are made up as time goes by, so one can be ahead of a picture
        // that took long to get here.
        self.take_back_if(|timing| timing.is_repeat && timing.pts >= own);
        let pts = if self.pictures == 0 { 0 } else { own };
        self.hold_until(pts)?;
        if self.pictures == 0 {
            self.first_own = Some(own);
        }
        self.show_at(
            picture,
            Timing {
                pts,
                own,
                is_repeat: false,
            },
        )
    }

    /// Shows the last picture again from `at_ns`.
    pub fn repeat(&mut self, picture: &Frame, own_ns: u64, at_ns: u64) -> Result<()> {
        self.hold_until(to_pts(at_ns))?;
        self.show_at(
            picture,
            Timing {
                pts: to_pts(at_ns),
                own: to_pts(own_ns),
                is_repeat: true,
            },
        )
    }

    fn show_at(&mut self, picture: &Frame, mut timing: Timing) -> Result<()> {
        if let Some(last) = self.last_pts {
            // One right after a pause can map to the same moment, and after a
            // pause that came too late to take pictures back, to before them.
            timing.pts = timing.pts.max(last + 1);
            self.encoder_pts += timing.pts - last;
        }
        self.last_pts = Some(timing.pts);
        self.pictures += 1;
        self.encoding.push_back(Some(timing));
        self.video.encode(picture, self.encoder_pts)?;
        self.drain_video()
    }

    fn drain_video(&mut self) -> Result<()> {
        while let Some(mut packet) = self.video.receive()? {
            let Some(timing) = self.encoding.pop_front().flatten() else {
                continue;
            };
            packet.set_pts(timing.pts);
            if let Some((last, _)) = self.held.back_mut() {
                last.set_duration(timing.pts - last.pts());
            }
            self.rest = None;
            self.group.push_back(packet.share()?);
            self.held.push_back((packet, timing));
        }
        Ok(())
    }

    /// Puts the pictures that were over by `before_ns` of capture time in the
    /// file.
    pub fn release(&mut self, before_ns: u64) -> Result<()> {
        let before = to_pts(before_ns);
        while self
            .held
            .get(1)
            .is_some_and(|(next, _)| next.pts() <= before)
        {
            self.write_next()?;
        }
        Ok(())
    }

    fn write_next(&mut self) -> Result<()> {
        if let Some((packet, timing)) = self.held.pop_front() {
            if packet.is_key() {
                while self
                    .group
                    .front()
                    .is_some_and(|old| old.pts() < packet.pts())
                {
                    self.group.pop_front();
                }
            }
            self.written_own = timing.own;
            self.written_pts = packet.pts() + packet.duration();
            // Nothing can go before the end of what is in the file.
            self.last_pts = self.last_pts.max(Some(self.written_pts - 1));
            self.output.write_now(self.video_stream, &packet)?;
        }
        Ok(())
    }

    /// Drops the pictures that are shown or were on screen from `end_ns` on and
    /// are not in the file yet. Another picture can follow.
    pub fn take_back(&mut self, end_ns: u64) {
        let end = to_pts(end_ns);
        self.take_back_if(|timing| timing.pts >= end || timing.own >= end);
    }

    /// Drops the last pictures for as long as `goes` says so.
    fn take_back_if(&mut self, goes: impl Fn(&Timing) -> bool) {
        let mut taken = 0;
        for timing in self.encoding.iter_mut().rev() {
            if timing.as_ref().is_some_and(|timing| !goes(timing)) {
                break;
            }
            taken += u64::from(timing.take().is_some());
        }
        if self.encoding.iter().all(Option::is_none) {
            while self.held.back().is_some_and(|(_, timing)| goes(timing)) {
                self.held.pop_back();
                self.group.pop_back();
                taken += 1;
            }
        }
        if taken == 0 {
            return;
        }
        self.pictures -= taken;
        // What comes next cannot build on a picture that is gone.
        self.video.restart();
        // The next picture follows the last one left; what is in the file
        // stays, and nothing can go before its end.
        let left = self.encoding.iter().rev().find_map(|timing| *timing);
        let left = left.or(self.held.back().map(|(_, timing)| *timing));
        self.last_pts = Some(left.map_or(self.written_pts - 1, |timing| timing.pts));
    }

    /// Has a picture that was on screen before `end_ns`.
    pub fn has_any_before(&self, end_ns: u64) -> bool {
        self.pictures > 0 && self.first_own.is_some_and(|own| own < to_pts(end_ns))
    }

    /// Goes on showing the last picture there is up to `end_ns`.
    pub fn hold_last(&mut self, end_ns: u64) -> Result<()> {
        self.hold_until(to_pts(end_ns))
    }

    fn hold_until(&mut self, end: i64) -> Result<()> {
        // While the last picture is not in the file, its end is still open.
        let is_written = self.held.is_empty() && !self.group.is_empty();
        if is_written && self.written_pts < end {
            let picture = match self.rest.take() {
                Some(picture) => picture,
                None => self.video.decode_last(self.group.iter())?,
            };
            self.show_at(
                &picture,
                Timing {
                    pts: self.written_pts,
                    own: self.written_own,
                    is_repeat: true,
                },
            )?;
        }
        Ok(())
    }

    /// The file has pictures that are shown after `end_ns`.
    pub fn is_past(&self, end_ns: u64) -> bool {
        self.written_pts > to_pts(end_ns)
    }

    /// Appends interleaved samples to an audio track.
    pub fn hear(&mut self, track: usize, samples: &[f32]) -> Result<()> {
        self.audio[track].push(samples, &mut self.output)
    }

    /// Puts everything up to `end_ns` of capture time in the file, before a
    /// pause. The next picture comes at that time or later. `last` is the last
    /// picture before the pause, if it is still at hand.
    pub fn flush(&mut self, end_ns: u64, last: Option<&Frame>) -> Result<()> {
        self.release_held(end_ns)?;
        // Before that the file has no header, which describes every track.
        if self.pictures > 0 && self.audio.iter().all(|track| track.written) {
            self.output.end_fragment()?;
        }
        // Now there is time to have it ready for when recording goes on.
        self.rest = match last {
            Some(last) => Some(last.share()?),
            None if self.group.is_empty() => None,
            None => Some(self.video.decode_last(self.group.iter())?),
        };
        Ok(())
    }

    /// Writes the pictures from before `end_ns`, the last shown up to there.
    fn release_held(&mut self, end_ns: u64) -> Result<()> {
        self.take_back(end_ns);
        if let Some((last, _)) = self.held.back_mut() {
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
    /// fragments. Tells where they are, and what went wrong, which only costs
    /// what it concerns.
    pub fn finish_in_fragments(mut self, end_ns: u64) -> (Vec<Mark>, Result<()>) {
        let written = self.write_the_rest(end_ns);
        let ended = self.output.end_fragment();
        (self.output.marks().to_vec(), written.and(ended))
    }

    #[cfg(test)]
    pub fn finish_encoder(&mut self) {
        self.video.finish().unwrap();
        self.drain_video().unwrap();
    }

    /// Does as much of it as works, and returns the first error.
    fn write_the_rest(&mut self, end_ns: u64) -> Result<()> {
        let mut result = self.video.finish().and_then(|()| self.drain_video());
        // An encoder that failed does not make its earlier pictures worse.
        result = result.and(self.release_held(end_ns));
        for track in &mut self.audio {
            result = result.and(track.finish(&mut self.output));
        }
        result
    }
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
