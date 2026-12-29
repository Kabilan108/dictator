//! Owning wrappers over the parts of FFmpeg's C API the recorder uses, so the
//! rest of the module neither frees nor leaks by hand.

use std::ffi::{CStr, CString, c_int};
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, bail};
use ffmpeg_sys_next as ff;

use super::disk::{DiskFile, Storage};

/// The movie's video clock: fine enough for any refresh rate, and the one
/// players expect.
pub(super) const VIDEO_TIME_BASE: ff::AVRational = ff::AVRational {
    num: 1,
    den: 90_000,
};
pub(super) const NS_TIME_BASE: ff::AVRational = ff::AVRational {
    num: 1,
    den: 1_000_000_000,
};
pub(super) const MS_TIME_BASE: ff::AVRational = ff::AVRational { num: 1, den: 1_000 };

pub(super) const EAGAIN: c_int = -libc::EAGAIN;

pub(super) fn rescale(value: i64, from: ff::AVRational, to: ff::AVRational) -> i64 {
    // SAFETY: a pure function of its arguments.
    unsafe { ff::av_rescale_q(value, from, to) }
}

/// A failed FFmpeg call.
#[derive(Debug)]
struct Failure {
    code: c_int,
    text: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Failure {}

/// Capture time on the movie's video clock.
pub(super) fn to_pts(ns: u64) -> i64 {
    rescale(ns as i64, NS_TIME_BASE, VIDEO_TIME_BASE)
}

pub(super) fn check(code: c_int, what: &str) -> Result<c_int> {
    if code >= 0 {
        return Ok(code);
    }
    let mut text = [0; 128];
    // SAFETY: `text` is writable for its length and always NUL-terminated.
    let message = unsafe {
        ff::av_strerror(code, text.as_mut_ptr(), text.len());
        CStr::from_ptr(text.as_ptr()).to_string_lossy().into_owned()
    };
    let text = format!("{what}: {message}");
    Err(Failure { code, text }.into())
}

/// Something failed because the disk has no more room for this user or file.
pub(super) fn is_out_of_space(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let code = if let Some(failure) = cause.downcast_ref::<Failure>() {
            Some(-failure.code)
        } else {
            cause
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error)
        };
        matches!(code, Some(libc::ENOSPC | libc::EDQUOT | libc::EFBIG))
    })
}

/// Something failed because of what is in the file, and will fail again.
pub(super) fn is_damage(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<Failure>())
        .any(|failure| {
            matches!(
                failure.code,
                ff::AVERROR_INVALIDDATA | ff::AVERROR_EOF | ff::AVERROR_STREAM_NOT_FOUND
            )
        })
}

pub(super) fn c_path(path: &Path) -> Result<CString> {
    use std::os::unix::ffi::OsStrExt as _;
    // The `file:` protocol keeps a name with a colon from being read as a URL.
    let mut bytes = b"file:".to_vec();
    bytes.extend_from_slice(path.as_os_str().as_bytes());
    CString::new(bytes).context("a path contains a NUL byte")
}

/// Keeps FFmpeg's own log to errors; it writes to stderr behind our back.
pub(super) fn quiet_log() {
    // SAFETY: sets one global integer.
    unsafe { ff::av_log_set_level(ff::AV_LOG_ERROR as c_int) };
}

#[derive(Default)]
pub(super) struct Options(Vec<(CString, CString)>);

impl Options {
    pub fn new(pairs: &[(&str, &str)]) -> Result<Self> {
        pairs
            .iter()
            .map(|(key, value)| Ok((CString::new(*key)?, CString::new(*value)?)))
            .collect::<Result<_>>()
            .map(Self)
    }

    /// Runs `open` with the options and fails if it left one unused, which
    /// means a misspelt or unsupported option.
    pub fn with(
        &self,
        what: &str,
        open: impl FnOnce(*mut *mut ff::AVDictionary) -> c_int,
    ) -> Result<()> {
        let mut dict = ptr::null_mut();
        for (key, value) in &self.0 {
            // SAFETY: both strings are NUL-terminated and copied.
            unsafe { ff::av_dict_set(&mut dict, key.as_ptr(), value.as_ptr(), 0) };
        }
        let code = open(&mut dict);
        // SAFETY: `dict` is null or a dictionary FFmpeg handed back.
        let unused = unsafe {
            let entry = ff::av_dict_iterate(dict, ptr::null());
            let unused = (!entry.is_null())
                .then(|| CStr::from_ptr((*entry).key).to_string_lossy().into_owned());
            ff::av_dict_free(&mut dict);
            unused
        };
        check(code, what)?;
        match unused {
            Some(option) => bail!("{what}: unknown option {option}"),
            None => Ok(()),
        }
    }
}

pub(super) struct Frame(*mut ff::AVFrame);

// SAFETY: an AVFrame has no thread affinity, and buffer references are atomic.
unsafe impl Send for Frame {}

impl Frame {
    pub fn new() -> Result<Self> {
        // SAFETY: plain allocation.
        let frame = unsafe { ff::av_frame_alloc() };
        if frame.is_null() {
            bail!("out of memory for a frame");
        }
        Ok(Self(frame))
    }

    pub fn video(width: u32, height: u32, format: ff::AVPixelFormat) -> Result<Self> {
        let frame = Self::new()?;
        // SAFETY: the frame is ours, and its size and format are set first.
        unsafe {
            (*frame.0).width = width as c_int;
            (*frame.0).height = height as c_int;
            (*frame.0).format = format as c_int;
            check(ff::av_frame_get_buffer(frame.0, 0), "allocate a frame")?;
        }
        Ok(frame)
    }

    pub fn as_ptr(&self) -> *mut ff::AVFrame {
        self.0
    }

    /// Nobody else refers to these pixels.
    pub fn is_unshared(&self) -> bool {
        // SAFETY: the frame is valid.
        unsafe { ff::av_frame_is_writable(self.0) > 0 }
    }

    /// Another reference to the same pixels.
    pub fn share(&self) -> Result<Self> {
        let copy = Self::new()?;
        // SAFETY: both frames are valid and `copy` is empty.
        check(unsafe { ff::av_frame_ref(copy.0, self.0) }, "share a frame")?;
        Ok(copy)
    }

    pub fn width(&self) -> u32 {
        // SAFETY: the frame is valid.
        unsafe { (*self.0).width as u32 }
    }

    pub fn height(&self) -> u32 {
        // SAFETY: the frame is valid.
        unsafe { (*self.0).height as u32 }
    }

    pub fn format(&self) -> c_int {
        // SAFETY: the frame is valid.
        unsafe { (*self.0).format }
    }

    pub fn pts(&self) -> i64 {
        // SAFETY: the frame is valid.
        unsafe { (*self.0).pts }
    }

    pub fn set_pts(&mut self, pts: i64) {
        // SAFETY: the frame is valid.
        unsafe { (*self.0).pts = pts };
    }

    /// The first plane's rows, without the padding between them.
    pub fn rows(&self, bytes_per_row: usize) -> impl Iterator<Item = &[u8]> {
        // SAFETY: plane 0 holds `height` rows of `linesize` bytes, and callers
        // pass a row length within it.
        let (data, stride) = unsafe { ((*self.0).data[0], (*self.0).linesize[0] as usize) };
        assert!(!data.is_null() && bytes_per_row <= stride);
        (0..self.height() as usize).map(move |y| unsafe {
            std::slice::from_raw_parts(data.add(y * stride), bytes_per_row)
        })
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: the frame is ours.
        unsafe { ff::av_frame_free(&mut self.0) };
    }
}

pub(super) struct Packet(*mut ff::AVPacket);

// SAFETY: as for `Frame`.
unsafe impl Send for Packet {}

impl Packet {
    pub fn new() -> Result<Self> {
        // SAFETY: plain allocation.
        let packet = unsafe { ff::av_packet_alloc() };
        if packet.is_null() {
            bail!("out of memory for a packet");
        }
        Ok(Self(packet))
    }

    pub fn as_ptr(&self) -> *mut ff::AVPacket {
        self.0
    }

    pub fn pts(&self) -> i64 {
        // SAFETY: the packet is valid.
        unsafe { (*self.0).pts }
    }

    /// Another reference to the same data.
    pub fn share(&self) -> Result<Self> {
        let copy = Self::new()?;
        // SAFETY: both packets are valid and `copy` is empty.
        check(
            unsafe { ff::av_packet_ref(copy.0, self.0) },
            "share a packet",
        )?;
        Ok(copy)
    }

    /// Moves the packet in time.
    pub fn set_pts(&mut self, pts: i64) {
        // SAFETY: the packet is valid. Without reordered pictures both times
        // are the same.
        unsafe {
            (*self.0).pts = pts;
            (*self.0).dts = pts;
        }
    }

    pub fn is_key(&self) -> bool {
        // SAFETY: the packet is valid.
        unsafe { (*self.0).flags & ff::AV_PKT_FLAG_KEY != 0 }
    }

    pub fn duration(&self) -> i64 {
        // SAFETY: the packet is valid.
        unsafe { (*self.0).duration }
    }

    pub fn set_duration(&mut self, duration: i64) {
        // SAFETY: the packet is valid.
        unsafe { (*self.0).duration = duration };
    }

    pub fn stream(&self) -> usize {
        // SAFETY: the packet is valid.
        unsafe { (*self.0).stream_index as usize }
    }

    pub fn unref(&mut self) {
        // SAFETY: the packet is valid.
        unsafe { ff::av_packet_unref(self.0) };
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: the packet is ours.
        unsafe { ff::av_packet_free(&mut self.0) };
    }
}

/// An encoder or decoder.
pub(super) struct Codec(*mut ff::AVCodecContext);

// SAFETY: a codec context may move between threads; it is only used from one
// at a time through `&mut self`.
unsafe impl Send for Codec {}

impl Codec {
    pub fn encoder(name: &str) -> Result<(Self, *const ff::AVCodec)> {
        let c_name = CString::new(name)?;
        // SAFETY: the name is NUL-terminated.
        let codec = unsafe { ff::avcodec_find_encoder_by_name(c_name.as_ptr()) };
        if codec.is_null() {
            bail!("this FFmpeg has no {name} encoder");
        }
        Ok((Self::alloc(codec)?, codec))
    }

    pub fn alloc(codec: *const ff::AVCodec) -> Result<Self> {
        // SAFETY: `codec` is a registered codec.
        let context = unsafe { ff::avcodec_alloc_context3(codec) };
        if context.is_null() {
            bail!("out of memory for a codec");
        }
        Ok(Self(context))
    }

    pub fn as_ptr(&self) -> *mut ff::AVCodecContext {
        self.0
    }

    pub fn open(&mut self, codec: *const ff::AVCodec, options: &Options, what: &str) -> Result<()> {
        // SAFETY: the context was allocated for `codec` and is not open yet.
        options.with(what, |dict| unsafe {
            ff::avcodec_open2(self.0, codec, dict)
        })
    }

    pub fn send_frame(&mut self, frame: Option<&Frame>) -> Result<()> {
        let frame = frame.map_or(ptr::null(), |frame| frame.0.cast_const());
        // SAFETY: the context is open; a null frame starts draining.
        check(
            unsafe { ff::avcodec_send_frame(self.0, frame) },
            "encode a frame",
        )?;
        Ok(())
    }

    /// The next encoded packet, or `None` until more input arrives.
    pub fn receive_packet(&mut self) -> Result<Option<Packet>> {
        let packet = Packet::new()?;
        // SAFETY: the context is open and the packet empty.
        match unsafe { ff::avcodec_receive_packet(self.0, packet.0) } {
            EAGAIN | ff::AVERROR_EOF => Ok(None),
            code => {
                check(code, "read an encoded packet")?;
                Ok(Some(packet))
            }
        }
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        // SAFETY: the context is ours.
        unsafe { ff::avcodec_free_context(&mut self.0) };
    }
}

/// Converts size, pixel format and colour space, reading all three from the
/// frames it is given.
pub(super) struct Scaler(*mut ff::SwsContext);

// SAFETY: used from one thread at a time through `&mut self`.
unsafe impl Send for Scaler {}

impl Scaler {
    pub fn new(threads: usize) -> Result<Self> {
        // SAFETY: plain allocation, then field writes on it.
        let context = unsafe { ff::sws_alloc_context() };
        if context.is_null() {
            bail!("out of memory for a scaler");
        }
        // SAFETY: the context was just allocated.
        unsafe {
            // Area averaging keeps text legible in small frames.
            (*context).flags = ff::SwsFlags::SWS_AREA as u32
                | ff::SwsFlags::SWS_ACCURATE_RND as u32
                | ff::SwsFlags::SWS_FULL_CHR_H_INT as u32;
            (*context).threads = threads as c_int;
        }
        Ok(Self(context))
    }

    pub fn convert(&mut self, from: &Frame, to: &mut Frame) -> Result<()> {
        // SAFETY: both frames have their size and format set and `to` its buffers.
        check(
            unsafe { ff::sws_scale_frame(self.0, to.0, from.0) },
            "convert a frame",
        )?;
        Ok(())
    }
}

impl Drop for Scaler {
    fn drop(&mut self) {
        // SAFETY: the context is ours.
        unsafe { ff::sws_free_context(&mut self.0) };
    }
}

/// A filter graph with named `buffer@…` sources and one `buffersink@out`.
pub(super) struct Graph(*mut ff::AVFilterGraph);

impl Graph {
    pub fn parse(description: &str) -> Result<Self> {
        // SAFETY: plain allocation.
        let graph = Self(unsafe { ff::avfilter_graph_alloc() });
        if graph.0.is_null() {
            bail!("out of memory for a filter graph");
        }
        let c_description = CString::new(description)?;
        let (mut inputs, mut outputs) = (ptr::null_mut(), ptr::null_mut());
        // SAFETY: the graph is ours; both lists are freed below.
        let parsed = unsafe {
            let code = ff::avfilter_graph_parse2(
                graph.0,
                c_description.as_ptr(),
                &mut inputs,
                &mut outputs,
            );
            ff::avfilter_inout_free(&mut inputs);
            ff::avfilter_inout_free(&mut outputs);
            code
        };
        check(parsed, "build a filter graph")?;
        // SAFETY: the graph is ours and parsed.
        check(
            unsafe { ff::avfilter_graph_config(graph.0, ptr::null_mut()) },
            "configure a filter graph",
        )?;
        Ok(graph)
    }

    fn filter(&self, name: &str) -> Result<*mut ff::AVFilterContext> {
        let c_name = CString::new(name)?;
        // SAFETY: the graph is valid and the name NUL-terminated.
        let filter = unsafe { ff::avfilter_graph_get_filter(self.0, c_name.as_ptr()) };
        if filter.is_null() {
            bail!("the filter graph has no {name}");
        }
        Ok(filter)
    }

    /// Feeds a frame, or the end of input, to `source`.
    pub fn push(&mut self, source: &str, frame: Option<&Frame>) -> Result<()> {
        let source = self.filter(source)?;
        let frame = frame.map_or(ptr::null_mut(), |frame| frame.0);
        // SAFETY: KEEP_REF leaves the caller's reference alone.
        check(
            unsafe {
                ff::av_buffersrc_add_frame_flags(
                    source,
                    frame,
                    ff::AV_BUFFERSRC_FLAG_KEEP_REF as c_int,
                )
            },
            "filter a frame",
        )?;
        Ok(())
    }

    /// The next filtered frame, or `None` until more input arrives.
    pub fn pull(&mut self) -> Result<Option<Frame>> {
        let sink = self.filter("buffersink@out")?;
        let frame = Frame::new()?;
        // SAFETY: the sink belongs to this graph and the frame is empty.
        match unsafe { ff::av_buffersink_get_frame(sink, frame.0) } {
            EAGAIN | ff::AVERROR_EOF => Ok(None),
            code => {
                check(code, "read a filtered frame")?;
                Ok(Some(frame))
            }
        }
    }

    pub fn out_time_base(&self) -> Result<ff::AVRational> {
        // SAFETY: the sink belongs to this graph.
        Ok(unsafe { ff::av_buffersink_get_time_base(self.filter("buffersink@out")?) })
    }
}

impl Drop for Graph {
    fn drop(&mut self) {
        // SAFETY: the graph is ours.
        unsafe { ff::avfilter_graph_free(&mut self.0) };
    }
}

/// A file being written.
pub(super) struct Output {
    context: *mut ff::AVFormatContext,
    time_bases: Vec<ff::AVRational>,
    /// For a file in fragments, where each ended.
    marks: Vec<Mark>,
    written: Written,
    ended: bool,
    /// What `context` writes to; boxed because FFmpeg holds its address.
    sink: Box<Sink>,
}

// SAFETY: used from one thread at a time through `&mut self`.
unsafe impl Send for Output {}

/// The end of a fragment, up to which the file is whole.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Mark {
    pub length: u64,
    /// Up to when there are pictures, in [`VIDEO_TIME_BASE`].
    pub picture_end: i64,
    /// Up to when every sound track has sound; `u64::MAX` without any.
    pub sound_ns: u64,
    /// No sound track tells of anything from after this time.
    pub no_sound_after_ns: u64,
}

impl Mark {
    /// The file has all there is from before `end_ns`.
    pub fn covers(&self, end_ns: u64) -> bool {
        self.picture_end >= to_pts(end_ns) && self.sound_ns >= end_ns
    }

    /// The file has nothing from `end_ns` on.
    pub fn is_within(&self, end_ns: u64) -> bool {
        // Sound times are rounded to a nanosecond.
        self.picture_end <= to_pts(end_ns) && self.no_sound_after_ns <= end_ns + 1
    }
}

/// What a file in fragments was given so far.
#[derive(Clone, Debug, Default)]
struct Written {
    picture_end: i64,
    /// Up to when each sound track goes, by stream.
    sounds_ns: Vec<Option<u64>>,
    no_sound_after_ns: u64,
}

/// A muxer's view of a [`DiskFile`]: it seeks back to fill in sizes.
struct Sink {
    file: Option<DiskFile>,
    at: u64,
    length: u64,
    /// How much of the file was last marked as complete.
    marked: u64,
}

unsafe extern "C" fn sink_write(
    opaque: *mut libc::c_void,
    data: *const u8,
    length: c_int,
) -> c_int {
    // SAFETY: `opaque` is the output's sink, used by one thread at a time, and
    // `data` holds `length` bytes.
    let (sink, bytes) = unsafe {
        (
            &mut *opaque.cast::<Sink>(),
            std::slice::from_raw_parts(data, length as usize),
        )
    };
    let Some(file) = &sink.file else {
        return -libc::EBADF;
    };
    if let Err(err) = file.write_at(sink.at, bytes) {
        return -err.raw_os_error().unwrap_or(libc::EIO);
    }
    sink.at += bytes.len() as u64;
    sink.length = sink.length.max(sink.at);
    length
}

unsafe extern "C" fn sink_seek(opaque: *mut libc::c_void, offset: i64, whence: c_int) -> i64 {
    // SAFETY: as for `sink_write`.
    let sink = unsafe { &mut *opaque.cast::<Sink>() };
    let from = match whence & !(ff::AVSEEK_FORCE as c_int) {
        libc::SEEK_SET => 0,
        libc::SEEK_CUR => sink.at as i64,
        libc::SEEK_END => sink.length as i64,
        size if size == ff::AVSEEK_SIZE as c_int => return sink.length as i64,
        _ => return i64::from(-libc::EINVAL),
    };
    match u64::try_from(from + offset) {
        Ok(at) => {
            sink.at = at;
            at as i64
        }
        Err(_) => i64::from(-libc::EINVAL),
    }
}

impl Output {
    pub fn create(file: impl Storage, muxer: &str) -> Result<Self> {
        const BUFFER: usize = 1 << 16;
        let muxer = CString::new(muxer)?;
        let mut output = Self {
            context: ptr::null_mut(),
            time_bases: Vec::new(),
            marks: Vec::new(),
            written: Written::default(),
            ended: false,
            sink: Box::new(Sink {
                file: Some(DiskFile::new(file)?),
                at: 0,
                length: 0,
                marked: 0,
            }),
        };
        // SAFETY: the name is NUL-terminated, `context` an out pointer, and the
        // sink outlives the context, which `drop` frees.
        unsafe {
            check(
                ff::avformat_alloc_output_context2(
                    &mut output.context,
                    ptr::null(),
                    muxer.as_ptr(),
                    ptr::null(),
                ),
                "prepare the movie",
            )?;
            let buffer = ff::av_malloc(BUFFER);
            if buffer.is_null() {
                bail!("out of memory for the movie");
            }
            let io = ff::avio_alloc_context(
                buffer.cast(),
                BUFFER as c_int,
                1,
                ptr::from_mut(&mut *output.sink).cast(),
                None,
                Some(sink_write),
                Some(sink_seek),
            );
            if io.is_null() {
                ff::av_free(buffer);
                bail!("out of memory for the movie");
            }
            (*output.context).pb = io;
            (*output.context).flags |= ff::AVFMT_FLAG_CUSTOM_IO as c_int;
        }
        Ok(output)
    }

    /// The muxer wants codec headers beside the stream, not inside it.
    pub fn wants_global_header(&self) -> bool {
        // SAFETY: the context always has an output format.
        unsafe { (*(*self.context).oformat).flags & ff::AVFMT_GLOBALHEADER as c_int != 0 }
    }

    /// Adds a stream encoded by `codec`, which must be open.
    pub fn add_stream(&mut self, codec: &Codec, name: Option<&str>) -> Result<usize> {
        // SAFETY: the context is valid, the codec open, and FFmpeg copies strings.
        unsafe {
            let stream = ff::avformat_new_stream(self.context, ptr::null());
            if stream.is_null() {
                bail!("out of memory for a stream");
            }
            check(
                ff::avcodec_parameters_from_context((*stream).codecpar, codec.as_ptr()),
                "describe a stream",
            )?;
            (*stream).time_base = (*codec.as_ptr()).time_base;
            (*stream).avg_frame_rate = (*codec.as_ptr()).framerate;
            if let Some(name) = name {
                let name = CString::new(name)?;
                for key in [c"title", c"handler_name"] {
                    ff::av_dict_set(&mut (*stream).metadata, key.as_ptr(), name.as_ptr(), 0);
                }
            }
            self.time_bases.push((*codec.as_ptr()).time_base);
            Ok((*stream).index as usize)
        }
    }

    /// Adds a stream whose packets are copied from `from`.
    ///
    /// # Safety
    /// `from` must belong to an open input.
    pub unsafe fn copy_stream(&mut self, from: *const ff::AVStream) -> Result<()> {
        // SAFETY: both streams are valid, and FFmpeg copies what they hold.
        unsafe {
            let stream = ff::avformat_new_stream(self.context, ptr::null());
            if stream.is_null() {
                bail!("out of memory for a stream");
            }
            check(
                ff::avcodec_parameters_copy((*stream).codecpar, (*from).codecpar),
                "describe a stream",
            )?;
            // The other file's name for the codec may not suit this one.
            (*(*stream).codecpar).codec_tag = 0;
            (*stream).time_base = (*from).time_base;
            (*stream).avg_frame_rate = (*from).avg_frame_rate;
            (*stream).disposition = (*from).disposition;
            check(
                ff::av_dict_copy(&mut (*stream).metadata, (*from).metadata, 0),
                "name a stream",
            )?;
            self.time_bases.push((*from).time_base);
        }
        Ok(())
    }

    pub fn begin(&mut self, options: &Options) -> Result<()> {
        // SAFETY: the context has its streams and I/O.
        options.with("start the movie", |dict| unsafe {
            ff::avformat_write_header(self.context, dict)
        })?;
        // SAFETY: the I/O context is ours.
        unsafe { ff::avio_flush((*self.context).pb) };
        self.written.sounds_ns = (0..self.time_bases.len())
            .map(|stream| (!self.is_video(stream)).then_some(0))
            .collect();
        // That much is no movie yet, so nothing to fall back on.
        self.sink.marked = self.sink.length;
        Ok(())
    }

    /// Writes a packet in order with those of the other streams, which may have
    /// to wait for them.
    pub fn write(&mut self, stream: usize, packet: Packet) -> Result<()> {
        self.address(stream, &packet);
        // SAFETY: the header is written; the muxer takes the packet's contents
        // and leaves it empty.
        check(
            unsafe { ff::av_interleaved_write_frame(self.context, packet.0) },
            "write the movie",
        )?;
        Ok(())
    }

    /// Writes a packet to a fragmented file whatever the other streams are at.
    /// A fragment that this completes goes to the file at once.
    pub fn write_now(&mut self, stream: usize, packet: &Packet) -> Result<()> {
        // A packet that ends a fragment is the first of the next one.
        let before = self.written.clone();
        let end = packet.pts() + packet.duration();
        if self.is_video(stream) {
            self.written.picture_end = rescale(end, self.time_bases[stream], VIDEO_TIME_BASE);
        } else {
            let to_ns = |pts| rescale(pts, self.time_bases[stream], NS_TIME_BASE).max(0) as u64;
            self.written.sounds_ns[stream] = Some(to_ns(end));
            // The codec spreads sound over two packets, so one tells of the
            // next stretch too.
            let told = to_ns(end + packet.duration());
            self.written.no_sound_after_ns = self.written.no_sound_after_ns.max(told);
        }
        self.address(stream, packet);
        self.write_through(packet.0, &before)
    }

    fn is_video(&self, stream: usize) -> bool {
        // SAFETY: `stream` came from `add_stream`.
        unsafe {
            let stream = *(*self.context).streams.add(stream);
            (*(*stream).codecpar).codec_type == ff::AVMediaType::AVMEDIA_TYPE_VIDEO
        }
    }

    /// Ends the current fragment here. Every stream must have had a packet.
    pub fn end_fragment(&mut self) -> Result<()> {
        if self.marks.is_empty() {
            // The first flush only writes the header. Without a fragment that
            // is no movie, so it is no mark either.
            self.hand_over(ptr::null_mut())?;
            self.sink.marked = self.sink.length;
        }
        let written = self.written.clone();
        self.write_through(ptr::null_mut(), &written)
    }

    /// Hands a packet to the muxer. If that puts a fragment in the file, it
    /// holds what was `written`.
    fn write_through(&mut self, packet: *mut ff::AVPacket, written: &Written) -> Result<()> {
        self.hand_over(packet)?;
        if self.sink.length != self.sink.marked {
            self.sink.marked = self.sink.length;
            if let Some(file) = &self.sink.file {
                file.mark(self.sink.length);
            }
            self.marks.push(Mark {
                length: self.sink.length,
                picture_end: written.picture_end,
                sound_ns: written
                    .sounds_ns
                    .iter()
                    .flatten()
                    .copied()
                    .min()
                    .unwrap_or(u64::MAX),
                no_sound_after_ns: written.no_sound_after_ns,
            });
        }
        Ok(())
    }

    fn hand_over(&mut self, packet: *mut ff::AVPacket) -> Result<()> {
        if self.ended {
            bail!("the movie has ended");
        }
        // SAFETY: the header is written, and the packet null or valid.
        let result = unsafe {
            let result = ff::av_write_frame(self.context, packet);
            // Fragments are put together in memory, so the file only ever gets
            // whole ones.
            ff::avio_flush((*self.context).pb);
            result.min((*(*self.context).pb).error)
        };
        check(result, "write the movie")?;
        Ok(())
    }

    pub fn marks(&self) -> &[Mark] {
        &self.marks
    }

    fn address(&self, stream: usize, packet: &Packet) {
        // SAFETY: `stream` came from `add_stream` and the packet is valid.
        unsafe {
            let to = (**(*self.context).streams.add(stream)).time_base;
            ff::av_packet_rescale_ts(packet.0, self.time_bases[stream], to);
            (*packet.0).stream_index = stream as c_int;
        }
    }

    /// Completes the file and waits until it is on its way to the disk.
    pub fn finish(&mut self) -> Result<()> {
        self.ended = true;
        // SAFETY: the header is written and the I/O context ours.
        let (trailer, written) = unsafe {
            let trailer = ff::av_write_trailer(self.context);
            ff::avio_flush((*self.context).pb);
            (trailer, (*(*self.context).pb).error)
        };
        let saved = self
            .sink
            .file
            .take()
            .map_or(Ok(()), |mut file| file.finish());
        saved.context("save the movie")?;
        check(trailer, "finish the movie")?;
        check(written, "save the movie")?;
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if self.context.is_null() {
            return;
        }
        // SAFETY: the context and its I/O, if it got one, are ours. The buffer
        // may have been replaced, so it is freed through the I/O context.
        unsafe {
            let io = &mut (*self.context).pb;
            if !io.is_null() {
                ff::av_freep(ptr::from_mut(&mut (**io).buffer).cast());
                ff::avio_context_free(io);
            }
            ff::avformat_free_context(self.context);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_in_the_file_counts_as_damage() {
        let is_damage = |code| is_damage(&check(code, "read").unwrap_err().context("probe"));
        assert!(is_damage(ff::AVERROR_INVALIDDATA));
        for code in [libc::EMFILE, libc::ENOMEM, libc::EIO, libc::EACCES] {
            assert!(!is_damage(-code), "{code}");
        }
    }
}
