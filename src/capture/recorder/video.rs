//! H.264 encoding on the GPU when it can, on the CPU when it can't.

use std::ptr;

use anyhow::{Context, Result, anyhow, bail};
use ffmpeg_sys_next as ff;
use tracing::{info, warn};

use super::cuda::Cuda;
use super::ffi::{Codec, EAGAIN, Frame, Options, Packet, Scaler, VIDEO_TIME_BASE, check};

/// A keyframe at least this often keeps seeking quick, however rarely the
/// screen changes.
const KEYFRAME_EVERY: i64 = 2 * VIDEO_TIME_BASE.den as i64;
const CONVERT_THREADS: usize = 4;
const X264_THREADS: usize = 12;

/// GPUs refuse small pictures, each below another size (NVENC 145x49). Under
/// this, encoding on the CPU costs next to nothing.
const SMALLEST_FOR_GPU: u32 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    Nvenc,
    Vaapi,
    X264,
}

impl Encoder {
    /// The order they are tried in.
    pub const ALL: [Self; 3] = [Self::Nvenc, Self::Vaapi, Self::X264];

    /// `wanted` in the order to try for a picture of this size.
    pub(super) fn order(wanted: &[Self], (width, height): (u32, u32)) -> Vec<Self> {
        let mut order = wanted.to_vec();
        if width.min(height) < SMALLEST_FOR_GPU {
            order.sort_by_key(|&encoder| encoder != Self::X264);
        }
        order
    }

    /// FFmpeg's name for it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Vaapi => "h264_vaapi",
            Self::X264 => "libx264",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct VideoFormat {
    pub width: u32,
    pub height: u32,
    /// What [`VideoEncoder::encode`] will be given, in system memory.
    pub pixels: ff::AVPixelFormat,
    pub fps: u32,
}

pub(super) struct VideoEncoder {
    pub kind: Encoder,
    /// Takes pictures in the CUDA memory it was offered.
    pub on_gpu: bool,
    pub codec: Codec,
    /// Between the captured pixels and what the encoder takes, if they differ.
    converter: Option<Converter>,
    last_key: Option<i64>,
    pixels: ff::AVPixelFormat,
}

struct Converter {
    scaler: Scaler,
    format: ff::AVPixelFormat,
    /// Uploads to the GPU after converting.
    upload: bool,
    /// The last converted picture, reused once the encoder is done with it.
    last: Option<Frame>,
}

impl VideoEncoder {
    /// Opens the first of `order` that works, on `cuda` memory if it can.
    pub fn open(
        format: VideoFormat,
        order: &[Encoder],
        cuda: Option<&Cuda>,
        global_header: bool,
    ) -> Result<Self> {
        let mut failures = Vec::new();
        let attempts = order.iter().flat_map(|&kind| {
            let on_gpu = cuda.filter(|_| kind == Encoder::Nvenc).map(Some);
            on_gpu
                .into_iter()
                .chain([None])
                .map(move |cuda| (kind, cuda))
        });
        for (kind, cuda) in attempts {
            match Self::open_one(kind, format, cuda, global_header) {
                Ok(encoder) => {
                    info!(
                        encoder = kind.name(),
                        on_gpu = encoder.on_gpu,
                        "video encoder opened"
                    );
                    return Ok(encoder);
                }
                Err(err) => {
                    warn!(encoder = kind.name(), err = %err, "video encoder unavailable");
                    failures.push(format!("{err:#}"));
                }
            }
        }
        Err(anyhow!("no video encoder works: {}", failures.join("; ")))
    }

    fn open_one(
        kind: Encoder,
        format: VideoFormat,
        cuda: Option<&Cuda>,
        global_header: bool,
    ) -> Result<Self> {
        let (mut codec, encoder) = Codec::encoder(kind.name())?;
        let (pixels, conversion) = match kind {
            // The GPU converts RGB itself, so no CPU time goes into it.
            Encoder::Nvenc => (format.pixels, None),
            Encoder::Vaapi => (
                ff::AVPixelFormat::AV_PIX_FMT_VAAPI,
                Some((ff::AVPixelFormat::AV_PIX_FMT_NV12, true)),
            ),
            Encoder::X264 => (
                ff::AVPixelFormat::AV_PIX_FMT_YUV420P,
                Some((ff::AVPixelFormat::AV_PIX_FMT_YUV420P, false)),
            ),
        };
        // SAFETY: the context is ours and not open yet.
        unsafe {
            let context = codec.as_ptr();
            (*context).width = format.width as i32;
            (*context).height = format.height as i32;
            (*context).pix_fmt = pixels;
            (*context).time_base = VIDEO_TIME_BASE;
            (*context).framerate = ff::AVRational {
                num: format.fps as i32,
                den: 1,
            };
            (*context).gop_size = (format.fps * 10) as i32;
            // Reordered frames would delay the file's newest second.
            (*context).max_b_frames = 0;
            (*context).colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
            (*context).color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            (*context).color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            (*context).color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
            if global_header {
                (*context).flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            }
        }
        if let Some(cuda) = cuda {
            cuda.attach(codec.as_ptr())?;
        }
        let options = match kind {
            Encoder::Nvenc => Options::new(&[
                ("preset", "p4"),
                ("tune", "hq"),
                ("profile", "high"),
                ("rc", "vbr"),
                ("cq", "23"),
                ("b", "0"),
                ("spatial-aq", "1"),
                ("forced-idr", "1"),
                ("delay", "0"),
            ])?,
            Encoder::Vaapi => {
                attach_vaapi_frames(&mut codec, format)?;
                Options::new(&[
                    ("rc_mode", "CQP"),
                    ("qp", "22"),
                    ("profile", "high"),
                    ("async_depth", "1"),
                ])?
            }
            Encoder::X264 => {
                let cores = std::thread::available_parallelism().map_or(1, |count| count.get());
                // SAFETY: the context is not open yet.
                unsafe { (*codec.as_ptr()).thread_count = cores.min(X264_THREADS) as i32 };
                // Above 2560x1440 "superfast" cannot be relied on for 60 fps.
                let fast = u64::from(format.width) * u64::from(format.height) <= 2560 * 1440;
                Options::new(&[
                    ("preset", if fast { "superfast" } else { "ultrafast" }),
                    // Threads share each picture instead of holding back one
                    // each, which a kill would lose.
                    ("tune", "zerolatency"),
                    ("crf", "23"),
                    ("forced-idr", "1"),
                ])?
            }
        };
        codec.open(encoder, &options, &format!("open {}", kind.name()))?;
        let converter = conversion
            .map(|(format, upload)| {
                anyhow::Ok(Converter {
                    scaler: Scaler::new(CONVERT_THREADS)?,
                    format,
                    upload,
                    last: None,
                })
            })
            .transpose()?;
        Ok(Self {
            kind,
            on_gpu: cuda.is_some(),
            codec,
            converter,
            last_key: None,
            pixels: format.pixels,
        })
    }

    /// Encodes `picture` as shown from `pts` on, in [`VIDEO_TIME_BASE`].
    pub fn encode(&mut self, picture: &Frame, pts: i64) -> Result<()> {
        let mut frame = match &mut self.converter {
            Some(converter) => converter.convert(picture, &self.codec)?,
            None => picture.share()?,
        };
        frame.set_pts(pts);
        let key = self
            .last_key
            .is_none_or(|last| pts - last >= KEYFRAME_EVERY);
        if key {
            self.last_key = Some(pts);
        }
        // SAFETY: the frame is valid.
        unsafe {
            (*frame.as_ptr()).pict_type = if key {
                ff::AVPictureType::AV_PICTURE_TYPE_I
            } else {
                ff::AVPictureType::AV_PICTURE_TYPE_NONE
            };
        }
        self.codec.send_frame(Some(&frame))
    }

    /// Makes the next picture one that needs no other.
    pub fn restart(&mut self) {
        self.last_key = None;
    }

    /// The last picture of `packets`, which this encoder made and which begin
    /// with a key frame, ready to be encoded again.
    pub fn decode_last<'a>(&self, packets: impl Iterator<Item = &'a Packet>) -> Result<Frame> {
        let mut last = None;
        // SAFETY: the encoder is open, so it can describe what it makes, and
        // the decoder is ours.
        unsafe {
            let decoder = ff::avcodec_find_decoder((*self.codec.as_ptr()).codec_id);
            if decoder.is_null() {
                bail!("this FFmpeg cannot decode H.264");
            }
            let mut codec = Codec::alloc(decoder)?;
            let mut parameters = ff::avcodec_parameters_alloc();
            if parameters.is_null() {
                bail!("out of memory for a video format");
            }
            let described = check(
                ff::avcodec_parameters_from_context(parameters, self.codec.as_ptr()),
                "describe the video",
            )
            .and_then(|_| {
                (*parameters).format = ff::AVPixelFormat::AV_PIX_FMT_NONE as i32;
                check(
                    ff::avcodec_parameters_to_context(codec.as_ptr(), parameters),
                    "describe the video",
                )
            });
            ff::avcodec_parameters_free(&mut parameters);
            described?;
            codec.open(decoder, &Options::default(), "open the video decoder")?;
            for packet in packets.map(Some).chain([None]) {
                let packet = packet.map_or(ptr::null_mut(), Packet::as_ptr);
                check(
                    ff::avcodec_send_packet(codec.as_ptr(), packet),
                    "decode a picture",
                )?;
                loop {
                    let frame = Frame::new()?;
                    match ff::avcodec_receive_frame(codec.as_ptr(), frame.as_ptr()) {
                        EAGAIN | ff::AVERROR_EOF => break,
                        code => check(code, "decode a picture")?,
                    };
                    last = Some(frame);
                }
            }
        }
        let decoded = last.context("there is no picture to decode")?;
        let mut picture = Frame::video(decoded.width(), decoded.height(), self.pixels)?;
        Scaler::new(CONVERT_THREADS)?.convert(&decoded, &mut picture)?;
        if !self.on_gpu {
            return Ok(picture);
        }
        let uploaded = Frame::new()?;
        // SAFETY: an encoder on the GPU carries the pool its pictures fit in.
        unsafe {
            let pool = (*self.codec.as_ptr()).hw_frames_ctx;
            check(
                ff::av_hwframe_get_buffer(pool, uploaded.as_ptr(), 0),
                "get a GPU picture",
            )?;
            check(
                ff::av_hwframe_transfer_data(uploaded.as_ptr(), picture.as_ptr(), 0),
                "upload a picture",
            )?;
        }
        Ok(uploaded)
    }

    pub fn finish(&mut self) -> Result<()> {
        self.codec.send_frame(None)
    }

    pub fn receive(&mut self) -> Result<Option<Packet>> {
        self.codec.receive_packet()
    }
}

impl Converter {
    fn convert(&mut self, picture: &Frame, codec: &Codec) -> Result<Frame> {
        let mut converted = match self.last.take() {
            Some(last) if last.is_unshared() => last,
            _ => Frame::video(picture.width(), picture.height(), self.format)?,
        };
        // SAFETY: both frames are valid; the scaler reads these fields.
        unsafe {
            let frame = converted.as_ptr();
            (*frame).colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
            (*frame).color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            (*frame).color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            (*frame).color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
        }
        self.scaler.convert(picture, &mut converted)?;
        if !self.upload {
            self.last = Some(converted.share()?);
            return Ok(converted);
        }
        let uploaded = Frame::new()?;
        // SAFETY: the codec carries the frame pool its surfaces come from.
        unsafe {
            check(
                ff::av_hwframe_get_buffer((*codec.as_ptr()).hw_frames_ctx, uploaded.as_ptr(), 0),
                "get a GPU surface",
            )?;
            check(
                ff::av_hwframe_transfer_data(uploaded.as_ptr(), converted.as_ptr(), 0),
                "upload a frame",
            )?;
        }
        self.last = Some(converted);
        Ok(uploaded)
    }
}

/// Gives `codec` a pool of NV12 surfaces on the default render device.
fn attach_vaapi_frames(codec: &mut Codec, format: VideoFormat) -> Result<()> {
    let mut device = ptr::null_mut();
    // SAFETY: `device` is an out pointer; each reference is released here or
    // handed to the codec, which releases it.
    unsafe {
        check(
            ff::av_hwdevice_ctx_create(
                &mut device,
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                ptr::null(),
                ptr::null_mut(),
                0,
            ),
            "open VA-API",
        )?;
        let mut frames = ff::av_hwframe_ctx_alloc(device);
        ff::av_buffer_unref(&mut device);
        if frames.is_null() {
            bail!("out of memory for GPU surfaces");
        }
        let context = (*frames).data.cast::<ff::AVHWFramesContext>();
        (*context).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
        (*context).sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
        (*context).width = format.width as i32;
        (*context).height = format.height as i32;
        (*context).initial_pool_size = 8;
        if let Err(err) = check(ff::av_hwframe_ctx_init(frames), "allocate GPU surfaces") {
            ff::av_buffer_unref(&mut frames);
            return Err(err);
        }
        (*codec.as_ptr()).hw_frames_ctx = frames;
    }
    Ok(())
}
