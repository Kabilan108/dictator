//! Reads movies back: what they contain and what was on screen at a time.

use std::path::Path;
use std::ptr;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use ffmpeg_sys_next as ff;

use super::ffi::{
    Codec, EAGAIN, Frame, MS_TIME_BASE, NS_TIME_BASE, Options, Packet, Scaler, c_path, check,
    is_damage, quiet_log, rescale,
};
use super::recover::scan;
use crate::capture::model;

/// Requests further apart than this seek instead of decoding everything
/// between them; the recorder writes a keyframe every two seconds.
const SEEK_BEYOND_MS: i64 = 2_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MovieInfo {
    /// How long the picture lasts.
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub video_codec: String,
    pub audio: Vec<AudioInfo>,
    /// Still in the fragments a cut-off recording leaves. It plays, though some
    /// players cannot tell its length; `recover` finishes it once there is
    /// room for a copy.
    pub unfinished: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioInfo {
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u32,
    pub duration_ms: u64,
    /// The track's name, such as "Microphone".
    pub title: Option<String>,
}

/// What a movie contains.
pub fn probe(movie: &Path) -> Result<MovieInfo> {
    let mut input = Input::open(movie)?;
    let ends = input.stream_ends()?;
    // SAFETY: the input stays open while its streams are read.
    unsafe {
        let video = &*(*input.stream(input.video)).codecpar;
        let audio = (0..input.stream_count())
            .filter(|&index| {
                (*(*input.stream(index)).codecpar).codec_type == ff::AVMediaType::AVMEDIA_TYPE_AUDIO
            })
            .map(|index| {
                let stream = &*input.stream(index);
                let parameters = &*stream.codecpar;
                AudioInfo {
                    codec: codec_name(parameters.codec_id),
                    sample_rate: parameters.sample_rate as u32,
                    channels: parameters.ch_layout.nb_channels as u32,
                    duration_ms: ends[index],
                    title: metadata(stream.metadata, c"title")
                        .or_else(|| metadata(stream.metadata, c"handler_name")),
                }
            })
            .collect();
        Ok(MovieInfo {
            duration_ms: ends[input.video],
            width: video.width as u32,
            height: video.height as u32,
            video_codec: codec_name(video.codec_id),
            audio,
            unfinished: scan(movie)
                .with_context(|| format!("read {}", movie.display()))?
                .unfinished,
        })
    }
}

/// Whether nothing in the movie plays, and never will. One that cannot be read
/// now, for whatever reason, is not.
pub fn is_broken(movie: &Path) -> bool {
    // FFmpeg takes a read that failed for the end of the file.
    let read = std::fs::File::open(movie)
        .and_then(|mut file| std::io::copy(&mut file, &mut std::io::sink()));
    read.is_ok() && probe(movie).is_err_and(|error| is_damage(&error))
}

/// The picture on screen at each of `times_ms`, in the order asked, stamped
/// with the time asked for. A time past the end gets the last frame.
/// `max_edge` shrinks frames to fit that many pixels; 0 keeps their size.
pub fn frames_at(movie: &Path, times_ms: &[u64], max_edge: u32) -> Result<Vec<model::Frame>> {
    if times_ms.is_empty() {
        return Ok(Vec::new());
    }
    let mut order: Vec<usize> = (0..times_ms.len()).collect();
    order.sort_by_key(|&index| times_ms[index]);

    let mut reader = VideoReader::open(movie)?;
    let mut converter = RgbaConverter::new(max_edge)?;
    let mut shown: Option<Frame> = None;
    let mut next = reader.next_frame()?;
    let mut converted: Option<model::Frame> = None;
    let mut frames: Vec<Option<model::Frame>> = vec![None; times_ms.len()];
    for index in order {
        let time = times_ms[index];
        let target = i64::try_from(time).unwrap_or(i64::MAX);
        if let Some(upcoming) = &next
            && target.saturating_sub(reader.time_ms(upcoming)) > SEEK_BEYOND_MS
        {
            reader.seek(target)?;
            shown = None;
            converted = None;
            next = reader.next_frame()?;
        }
        while let Some(upcoming) = &next
            && (shown.is_none() || reader.time_ms(upcoming) <= target)
        {
            shown = next.take();
            converted = None;
            next = reader.next_frame()?;
        }
        let current = shown.as_ref().context("the movie has no pictures")?;
        let frame = match &converted {
            Some(frame) => model::Frame {
                t: time,
                ..frame.clone()
            },
            None => converter.convert(current, time)?,
        };
        converted = Some(frame.clone());
        frames[index] = Some(frame);
    }
    Ok(frames.into_iter().flatten().collect())
}

/// The picture at 0, `step_ms`, twice that and so on to the movie's end.
pub fn frames_every(movie: &Path, step_ms: u64, max_edge: u32) -> Result<Vec<model::Frame>> {
    ensure!(step_ms > 0, "the step between frames must not be zero");
    let duration = probe(movie)?.duration_ms.max(1);
    let times: Vec<u64> = (0..duration).step_by(step_ms as usize).collect();
    frames_at(movie, &times, max_edge)
}

fn codec_name(id: ff::AVCodecID) -> String {
    // SAFETY: returns a static string for every id.
    unsafe { std::ffi::CStr::from_ptr(ff::avcodec_get_name(id)) }
        .to_string_lossy()
        .into_owned()
}

/// # Safety
/// `dictionary` must be null or valid.
unsafe fn metadata(dictionary: *const ff::AVDictionary, key: &std::ffi::CStr) -> Option<String> {
    // SAFETY: the caller's dictionary and a NUL-terminated key.
    unsafe {
        let entry = ff::av_dict_get(dictionary, key.as_ptr(), ptr::null(), 0);
        (!entry.is_null()).then(|| {
            std::ffi::CStr::from_ptr((*entry).value)
                .to_string_lossy()
                .into_owned()
        })
    }
}

/// `width` by `height` shrunk so its longer side is at most `max_edge`.
fn fit(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let long = width.max(height);
    if max_edge == 0 || long <= max_edge {
        return (width, height);
    }
    let scale = f64::from(max_edge) / f64::from(long);
    let side = |pixels: u32| ((f64::from(pixels) * scale).round() as u32).max(1);
    (side(width), side(height))
}

struct RgbaConverter {
    max_edge: u32,
    scaler: Scaler,
}

impl RgbaConverter {
    fn new(max_edge: u32) -> Result<Self> {
        Ok(Self {
            max_edge,
            scaler: Scaler::new(4)?,
        })
    }

    fn convert(&mut self, frame: &Frame, t: u64) -> Result<model::Frame> {
        let (width, height) = fit(frame.width(), frame.height(), self.max_edge);
        let mut rgba = Frame::video(width, height, ff::AVPixelFormat::AV_PIX_FMT_RGBA)?;
        self.scaler.convert(frame, &mut rgba)?;
        let row = width as usize * 4;
        let mut pixels = Vec::with_capacity(row * height as usize);
        for line in rgba.rows(row) {
            pixels.extend_from_slice(line);
        }
        Ok(model::Frame {
            t,
            width,
            height,
            rgba: Arc::new(pixels),
        })
    }
}

pub(super) struct Input {
    context: *mut ff::AVFormatContext,
    video: usize,
}

impl Input {
    pub fn open(path: &Path) -> Result<Self> {
        quiet_log();
        let c_path = c_path(path)?;
        let mut context = ptr::null_mut();
        // SAFETY: an out pointer and a NUL-terminated path.
        check(
            unsafe {
                ff::avformat_open_input(&mut context, c_path.as_ptr(), ptr::null(), ptr::null_mut())
            },
            &format!("open {}", path.display()),
        )?;
        let mut input = Self { context, video: 0 };
        // SAFETY: the context is open.
        unsafe {
            check(
                ff::avformat_find_stream_info(context, ptr::null_mut()),
                &format!("read {}", path.display()),
            )?;
            let video = ff::av_find_best_stream(
                context,
                ff::AVMediaType::AVMEDIA_TYPE_VIDEO,
                -1,
                -1,
                ptr::null_mut(),
                0,
            );
            let video = check(video, &format!("find the video in {}", path.display()))?;
            input.video = video as usize;
        }
        Ok(input)
    }

    pub fn stream_count(&self) -> usize {
        // SAFETY: the context is open.
        unsafe { (*self.context).nb_streams as usize }
    }

    pub fn stream(&self, index: usize) -> *mut ff::AVStream {
        assert!(index < self.stream_count());
        // SAFETY: the context is open and the index in range.
        unsafe { *(*self.context).streams.add(index) }
    }

    fn time_base(&self, index: usize) -> ff::AVRational {
        // SAFETY: the stream belongs to the open context.
        unsafe { (*self.stream(index)).time_base }
    }

    pub fn read(&mut self, packet: &mut Packet) -> Result<bool> {
        packet.unref();
        // SAFETY: the context is open and the packet empty.
        match unsafe { ff::av_read_frame(self.context, packet.as_ptr()) } {
            ff::AVERROR_EOF => Ok(false),
            // A recording cut off by a crash ends in half a fragment.
            ff::AVERROR_INVALIDDATA => Ok(false),
            code => check(code, "read the movie").map(|_| true),
        }
    }

    fn seek(&mut self, ms: i64) -> Result<()> {
        let to = rescale(ms, MS_TIME_BASE, self.time_base(self.video));
        // SAFETY: the context is open and the stream index valid.
        check(
            unsafe {
                ff::av_seek_frame(
                    self.context,
                    self.video as i32,
                    to,
                    ff::AVSEEK_FLAG_BACKWARD,
                )
            },
            "seek in the movie",
        )?;
        Ok(())
    }

    /// When each stream's last packet ends. The header of a fragmented file
    /// left by a crash only knows its first fragment, so read on from the last
    /// keyframe it lists.
    pub fn stream_ends(&mut self) -> Result<Vec<u64>> {
        let count = self.stream_count();
        let mut ends = vec![0i64; count];
        for (index, end) in ends.iter_mut().enumerate() {
            // SAFETY: the stream belongs to the open context.
            let (stream, file) =
                unsafe { ((*self.stream(index)).duration, (*self.context).duration) };
            // Some movies only give the length of the whole file.
            *end = if stream != ff::AV_NOPTS_VALUE {
                rescale(stream, self.time_base(index), MS_TIME_BASE)
            } else if file != ff::AV_NOPTS_VALUE {
                file / (ff::AV_TIME_BASE as i64 / 1_000)
            } else {
                0
            };
        }
        if ends[self.video] > 0 {
            self.seek(ends[self.video])?;
        }
        let mut packet = Packet::new()?;
        while self.read(&mut packet)? {
            let index = packet.stream();
            if index < count {
                ends[index] = ends[index].max(self.end_of(&packet) as i64);
            }
        }
        Ok(ends.into_iter().map(|end| end.max(0) as u64).collect())
    }

    /// Whether a packet has nothing from after `until_ns`, once a picture is
    /// shown no longer than to there.
    pub fn trim(&self, packet: &mut Packet, until_ns: u64) -> bool {
        let stream = packet.stream();
        let until = rescale(until_ns as i64, NS_TIME_BASE, self.time_base(stream));
        if stream == self.video {
            packet.set_duration(packet.duration().min(until - packet.pts()));
            return packet.pts() < until;
        }
        // The codec spreads each stretch of sound over two packets, so one
        // tells of as much sound again after its own.
        packet.pts() + 2 * packet.duration() <= until
    }

    /// The sound tracks, in the order of the movie's own list of them.
    pub fn sounds(&self) -> Vec<usize> {
        (0..self.stream_count())
            .filter(|&index| {
                // SAFETY: the stream belongs to the open context.
                let kind = unsafe { (*(*self.stream(index)).codecpar).codec_type };
                kind == ff::AVMediaType::AVMEDIA_TYPE_AUDIO
            })
            .collect()
    }

    /// When a packet of this input ends, in milliseconds.
    pub fn end_of(&self, packet: &Packet) -> u64 {
        if packet.pts() == ff::AV_NOPTS_VALUE {
            return 0;
        }
        let end = packet.pts() + packet.duration();
        rescale(end, self.time_base(packet.stream()), MS_TIME_BASE).max(0) as u64
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        // SAFETY: the context is ours.
        unsafe { ff::avformat_close_input(&mut self.context) };
    }
}

/// Decodes a movie's pictures in order.
pub(super) struct VideoReader {
    input: Input,
    codec: Codec,
    packet: Packet,
    drained: bool,
}

impl VideoReader {
    pub fn open(movie: &Path) -> Result<Self> {
        let input = Input::open(movie)?;
        // SAFETY: the stream belongs to the open input.
        let codec = unsafe {
            let parameters = (*input.stream(input.video)).codecpar;
            let decoder = ff::avcodec_find_decoder((*parameters).codec_id);
            if decoder.is_null() {
                bail!(
                    "this FFmpeg cannot decode {}",
                    codec_name((*parameters).codec_id)
                );
            }
            let mut codec = Codec::alloc(decoder)?;
            let context = codec.as_ptr();
            check(
                ff::avcodec_parameters_to_context(context, parameters),
                "read the video format",
            )?;
            (*context).pkt_timebase = input.time_base(input.video);
            (*context).thread_count =
                std::thread::available_parallelism().map_or(1, |count| count.get().min(8)) as i32;
            codec.open(decoder, &Options::default(), "open the video decoder")?;
            codec
        };
        Ok(Self {
            input,
            codec,
            packet: Packet::new()?,
            drained: false,
        })
    }

    pub fn time_base(&self) -> ff::AVRational {
        self.input.time_base(self.input.video)
    }

    pub fn time_ms(&self, frame: &Frame) -> i64 {
        rescale(frame.pts(), self.time_base(), MS_TIME_BASE)
    }

    pub fn next_frame(&mut self) -> Result<Option<Frame>> {
        loop {
            let mut frame = Frame::new()?;
            // SAFETY: the decoder is open and the frame empty.
            match unsafe { ff::avcodec_receive_frame(self.codec.as_ptr(), frame.as_ptr()) } {
                EAGAIN if !self.drained => self.feed()?,
                EAGAIN | ff::AVERROR_EOF => return Ok(None),
                code => {
                    check(code, "decode the movie")?;
                    // SAFETY: the frame was just filled in.
                    let pts = unsafe { (*frame.as_ptr()).best_effort_timestamp };
                    frame.set_pts(if pts == ff::AV_NOPTS_VALUE { 0 } else { pts });
                    return Ok(Some(frame));
                }
            }
        }
    }

    fn feed(&mut self) -> Result<()> {
        loop {
            if !self.input.read(&mut self.packet)? {
                self.drained = true;
                // SAFETY: the decoder is open; a null packet starts draining.
                check(
                    unsafe { ff::avcodec_send_packet(self.codec.as_ptr(), ptr::null()) },
                    "finish decoding",
                )?;
                return Ok(());
            }
            if self.packet.stream() == self.input.video {
                // SAFETY: the decoder is open and asked for input.
                let sent =
                    unsafe { ff::avcodec_send_packet(self.codec.as_ptr(), self.packet.as_ptr()) };
                check(sent, "decode the movie")?;
                return Ok(());
            }
        }
    }

    /// Goes to the last keyframe at or before `ms`.
    pub fn seek(&mut self, ms: i64) -> Result<()> {
        self.input.seek(ms)?;
        // SAFETY: the decoder is open.
        unsafe { ff::avcodec_flush_buffers(self.codec.as_ptr()) };
        self.drained = false;
        Ok(())
    }
}
