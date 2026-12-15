//! Animated AVIF decoding.
//!
//! Two entry points: [`ManagedAvifDecoder::decode_animation`] eagerly decodes
//! every frame, while [`AnimationDecoder`] yields them one at a time. Both
//! share `decode_anim_frame`, the non-flushing single-frame decode that keeps
//! the reference frames inter prediction needs.

use super::ManagedAvifDecoder;
use super::cicp_map::color_fields_from_container;
use super::decoder::ManagedRav1d;
use super::frame_backend::{Av1FrameBackend, DecodedAv1Frame};
use super::frame_convert::{ContainerProps, FrameConvertOpts, FrameSupplements};
use super::metadata::MetadataSource;
use crate::config::DecoderConfig;
use crate::error::{Error, Result, error_from_rav1d};
use crate::image::{
    AnimationFrameTiming, ChromaSampling, ColorPrimaries, ColorRange, DecodedAnimation,
    DecodedAnimationInfo, DecodedFrame, ImageInfo, MatrixCoefficients, TransferCharacteristics,
};
use enough::Stop;
use rav1d_safe::{Decoder as Rav1dDecoder, Frame, Settings};
use std::io::{Read, Seek};
use whereat::at;

impl ManagedAvifDecoder {
    fn animation_rav1d_settings(&self) -> Settings {
        let mut settings = Settings::default();
        settings.threads = self.threads;
        settings.apply_grain = self.apply_grain;
        settings.frame_size_limit = self.frame_size_limit;
        settings
    }

    fn decoded_animation_info(
        &self,
    ) -> Result<(zenavif_parse::AnimationInfo, DecodedAnimationInfo)> {
        let anim_info = self
            .parser
            .animation_info()
            .ok_or_else(|| at!(Error::InvalidParameters("not an animated AVIF".into())))?;
        let info = DecodedAnimationInfo {
            exif: self.exif_for(MetadataSource::Animation),
            xmp: self.xmp_for(MetadataSource::Animation)?,
            frame_count: anim_info.frame_count,
            loop_count: anim_info.loop_count,
            hdr: anim_info.hdr,
            spatial: anim_info.spatial,
            has_alpha: anim_info.has_alpha,
            timescale: anim_info.timescale,
        };
        Ok((anim_info, info))
    }

    /// Exact timing for a frame, without decoding pixels or advancing playback.
    pub fn frame_timing(&self, index: usize) -> Result<AnimationFrameTiming> {
        self.parser
            .frame_timing(index)
            .map_err(|e| e.map_error(Error::Parse))
    }

    /// Decode an animated AVIF, returning all frames with timing info.
    ///
    /// Returns [`Error::Unsupported`] if the file is not animated.
    /// Each frame's AV1 color (and optional alpha) data is decoded through
    /// the configured AV1 backend and converted to RGB/RGBA at the source bit depth.
    ///
    /// For memory-efficient frame-by-frame decoding, use [`AnimationDecoder`]
    /// instead.
    ///
    /// Color and alpha tracks use separate decoder instances because
    /// inter-predicted frames depend on prior reference frames within
    /// the same track. Restart an interrupted animation with a new decoder
    /// after an unwind.
    pub fn decode_animation(&mut self, stop: &(impl Stop + ?Sized)) -> Result<DecodedAnimation> {
        // AnimationDecoder can't reuse our parser (it owns its own),
        // so we implement the loop directly here to avoid a redundant parse.
        let (anim_info, info) = self.decoded_animation_info()?;
        let frame_count = info.frame_count;
        // The frame count comes from the (untrusted) container sample
        // tables; reserve fallibly so an absurd declared count degrades to
        // a graceful error instead of an allocator abort (zenavif#21).
        let mut frames = crate::alloc_util::vec_with_capacity(self.alloc_pref, true, frame_count)?;

        let mut alpha_decoder = if anim_info.has_alpha {
            Some(
                Rav1dDecoder::with_settings(self.animation_rav1d_settings()).map_err(|e| {
                    e.map_error(|re| error_from_rav1d(re, "Failed to create alpha decoder"))
                        .at()
                })?,
            )
        } else {
            None
        };

        // `ManagedAvifDecoder::decode_animation` historically ran on rav1d-safe
        // even when `DecodeBackend::Zenav1Aom` was configured (supporting
        // multi-sequence-header and 10-bit animations that `aom_decode`'s
        // concatenated `decode_frames_with` rejects). Create a rav1d-safe
        // decoder lazily here if the primary backend is not rav1d-safe.
        let mut lazy_rav1d = if self.backend.rav1d_mut().is_none() {
            let decoder =
                Rav1dDecoder::with_settings(self.animation_rav1d_settings()).map_err(|e| {
                    e.map_error(|re| error_from_rav1d(re, "Failed to create animation decoder"))
                        .at()
                })?;
            Some(super::decoder::ManagedRav1d::new(decoder))
        } else {
            None
        };

        for i in 0..frame_count {
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

            let frame_ref = self
                .parser
                .frame(i)
                .map_err(|e| e.map_error(Error::Parse))?;

            let rav1d = self
                .backend
                .rav1d_mut()
                .or(lazy_rav1d.as_mut())
                .expect("either primary backend is Rav1dSafe or lazy_rav1d was created");
            let primary_frame = rav1d.with_decoder(&enough::Unstoppable, |decoder| {
                Self::decode_anim_frame(
                    decoder,
                    &frame_ref.data,
                    "Failed to decode animation frame",
                )
            })?;

            let alpha_frame = match (&mut alpha_decoder, &frame_ref.alpha_data) {
                (Some(dec), Some(alpha_data)) => Some(Self::decode_anim_frame(
                    dec,
                    alpha_data,
                    "Failed to decode animation alpha frame",
                )?),
                _ => None,
            };

            let (pixels, _info) = self.convert_to_image_from(
                primary_frame,
                alpha_frame,
                MetadataSource::Animation,
                stop,
            )?;

            frames.push(DecodedFrame {
                pixels,
                duration_ms: frame_ref.duration_ms,
                timing: self.frame_timing(i)?,
            });
        }

        Ok(DecodedAnimation { frames, info })
    }

    /// Decode a single frame within an animation sequence.
    ///
    /// Unlike [`decode_frame`], this does NOT flush the decoder, preserving
    /// reference frames needed by subsequent inter-predicted frames.
    fn decode_anim_frame(
        decoder: &mut Rav1dDecoder,
        data: &[u8],
        context: &'static str,
    ) -> Result<Frame> {
        match decoder.decode(data) {
            Ok(Some(frame)) => return Ok(frame),
            Ok(None) => {}
            Err(e) => {
                return Err(e.map_error(|re| error_from_rav1d(re, context)).at());
            }
        }

        // Frame not returned immediately — drain via get_frame. Capture the
        // last real error (instead of discarding it, per `error_from_rav1d`)
        // so a genuine rav1d-safe fault classifies correctly; exhausting all
        // 10,000 polls without an error or a frame is its own (rare, internal)
        // condition, distinct from any classified cause.
        let mut last_err = None;
        for _ in 0..10_000 {
            match decoder.get_frame() {
                Ok(Some(frame)) => return Ok(frame),
                Ok(None) => std::thread::yield_now(),
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }

        Err(match last_err {
            Some(e) => e.map_error(|re| error_from_rav1d(re, context)).at(),
            None => at!(Error::Decode {
                code: -1,
                msg: context,
            }),
        })
    }
}

/// Frame-by-frame animation decoder.
///
/// Yields one [`DecodedFrame`] at a time instead of loading the entire
/// animation into memory, making it suitable for large animations.
///
/// # Example
///
/// ```no_run
/// use zenavif::{AnimationDecoder, DecoderConfig};
/// use enough::Unstoppable;
///
/// let data = std::fs::read("animation.avif").unwrap();
/// let mut decoder = AnimationDecoder::new(&data, &DecoderConfig::default()).unwrap();
/// while let Some(frame) = decoder.next_frame(&Unstoppable).unwrap() {
///     println!("frame {}x{}, {}ms", frame.pixels.width(), frame.pixels.height(), frame.duration_ms);
/// }
/// ```
/// One eagerly decoded aom animation frame: (color, optional alpha),
/// consumed exactly once in display order.
#[cfg(feature = "zenav1-aom")]
type AomAnimFrame = (
    aom_decode::frame::FrameDecode,
    Option<aom_decode::frame::FrameDecode>,
);

trait SeekableAnimationSource: Send {
    fn animation_info(&self) -> zenavif_parse::AnimationInfo;
    fn animation_dimensions(&self) -> (u32, u32);
    fn animation_av1_config(&self) -> Option<&zenavif_parse::AV1Config>;
    fn animation_color_info(&self) -> Option<&zenavif_parse::ColorInformation>;
    fn animation_nclx_color_info(&self) -> Option<&zenavif_parse::ColorInformation>;
    fn animation_premultiplied_alpha(&self) -> bool;
    fn frame_timing(&self, index: usize) -> Result<AnimationFrameTiming>;
    fn read_frame(&mut self, index: usize) -> Result<zenavif_parse::OwnedAnimationFrame>;
}

impl<R: Read + Seek + Send> SeekableAnimationSource for zenavif_parse::SeekableAnimationParser<R> {
    fn animation_info(&self) -> zenavif_parse::AnimationInfo {
        Self::animation_info(self)
    }

    fn animation_dimensions(&self) -> (u32, u32) {
        Self::animation_dimensions(self)
    }

    fn animation_av1_config(&self) -> Option<&zenavif_parse::AV1Config> {
        Self::animation_av1_config(self)
    }

    fn animation_color_info(&self) -> Option<&zenavif_parse::ColorInformation> {
        Self::animation_color_info(self)
    }

    fn animation_nclx_color_info(&self) -> Option<&zenavif_parse::ColorInformation> {
        Self::animation_nclx_color_info(self)
    }

    fn animation_premultiplied_alpha(&self) -> bool {
        Self::animation_premultiplied_alpha(self)
    }

    fn frame_timing(&self, index: usize) -> Result<AnimationFrameTiming> {
        Self::frame_timing(self, index).map_err(|e| e.map_error(Error::Parse))
    }

    fn read_frame(&mut self, index: usize) -> Result<zenavif_parse::OwnedAnimationFrame> {
        Self::read_frame(self, index).map_err(|e| e.map_error(Error::Parse))
    }
}

enum AnimDecoderBackend {
    Buffered {
        inner: Box<ManagedAvifDecoder>,
        /// Eagerly decoded frames for the buffered aom backend (`decode_frames`
        /// needs the whole temporal-unit stream for DPB/CDF state).
        #[cfg(feature = "zenav1-aom")]
        aom_frames: Option<Vec<Option<AomAnimFrame>>>,
    },
    Seekable {
        parser: Box<dyn SeekableAnimationSource>,
        color_decoder: Option<ManagedRav1d>,
        backend: crate::DecodeBackend,
        prefer_8bit: bool,
        alloc_pref: crate::alloc_util::AllocPref,
        frame_size_limit: u32,
        #[cfg(feature = "zenav1-aom")]
        cached_seq_obu: Option<Vec<u8>>,
        #[cfg(feature = "zenav1-aom")]
        cached_alpha_seq_obu: Option<Vec<u8>>,
    },
}

pub struct AnimationDecoder {
    backend: AnimDecoderBackend,
    /// Separate decoder for the alpha track (inter-prediction needs its own state)
    alpha_decoder: Option<Rav1dDecoder>,
    /// Animation metadata
    info: DecodedAnimationInfo,
    /// Index of the next frame to decode
    frame_index: usize,
}

#[cfg(feature = "zenav1-aom")]
fn write_uleb128(out: &mut Vec<u8>, mut value: usize) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// Returns `(obu_type, has_ext, has_size, payload_rel_start, total_span)`.
#[cfg(feature = "zenav1-aom")]
fn parse_obu_header_detail(data: &[u8]) -> Option<(u8, bool, bool, usize, usize)> {
    let b0 = *data.first()?;
    let has_ext = (b0 & 0x04) != 0;
    let has_size = (b0 & 0x02) != 0;
    let obu_type = (b0 >> 3) & 0x0F;
    let mut pos = if has_ext { 2 } else { 1 };
    if pos > data.len() {
        return None;
    }
    if !has_size {
        return Some((obu_type, has_ext, false, pos, data.len()));
    }
    let mut size: u64 = 0;
    for i in 0..8u32 {
        let byte = *data.get(pos)?;
        pos += 1;
        size |= u64::from(byte & 0x7F) << (i * 7);
        if (byte & 0x80) == 0 {
            let size_usize = usize::try_from(size).ok()?;
            let end = pos.checked_add(size_usize)?;
            return (end <= data.len()).then_some((obu_type, has_ext, true, pos, end));
        }
    }
    None
}

#[cfg(feature = "zenav1-aom")]
fn append_normalized_obu(
    out: &mut Vec<u8>,
    obu: &[u8],
    has_ext: bool,
    has_size: bool,
    hdr_end: usize,
) {
    if has_size {
        out.extend_from_slice(obu);
    } else {
        out.push(obu[0] | 0x02);
        if has_ext {
            out.push(obu[1]);
        }
        write_uleb128(out, obu.len() - hdr_end);
        out.extend_from_slice(&obu[hdr_end..]);
    }
}

#[cfg(feature = "zenav1-aom")]
fn append_normalized_obus(out: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    let mut cur = 0usize;
    while cur < data.len() {
        let Some((_, has_ext, has_size, hdr_end, len)) = parse_obu_header_detail(&data[cur..])
        else {
            return Err(at!(Error::Malformed(
                "truncated or out-of-bounds OBU inside animation sample",
            )));
        };
        append_normalized_obu(out, &data[cur..cur + len], has_ext, has_size, hdr_end);
        cur += len;
    }
    Ok(())
}

#[cfg(feature = "zenav1-aom")]
fn prepare_keyframe_obus_with_seq<'a>(
    data: &'a [u8],
    cached_seq: &mut Option<Vec<u8>>,
    scratch: &'a mut Vec<u8>,
) -> Result<&'a [u8]> {
    let mut pos = 0usize;
    let mut has_seq = false;
    let mut needs_size_patch = false;
    while pos < data.len() {
        let Some((obu_type, has_ext, has_size, hdr_end, len)) =
            parse_obu_header_detail(&data[pos..])
        else {
            return Err(at!(Error::Malformed(
                "truncated or out-of-bounds OBU inside animation sample",
            )));
        };
        if !has_size {
            needs_size_patch = true;
        }
        if obu_type == 1 {
            has_seq = true;
            if cached_seq.is_none() {
                let mut seq = Vec::new();
                append_normalized_obu(&mut seq, &data[pos..pos + len], has_ext, has_size, hdr_end);
                *cached_seq = Some(seq);
            }
        }
        pos += len;
    }

    if has_seq && !needs_size_patch {
        return Ok(data);
    }
    if !has_seq && cached_seq.is_none() && !needs_size_patch {
        return Ok(data);
    }

    scratch.clear();
    if !has_seq && let Some(seq) = cached_seq.as_ref() {
        scratch.extend_from_slice(seq);
    }
    append_normalized_obus(scratch, data)?;
    Ok(scratch.as_slice())
}

fn is_aom_backend(backend: crate::DecodeBackend) -> bool {
    #[cfg(feature = "zenav1-aom")]
    if backend == crate::DecodeBackend::Zenav1Aom {
        return true;
    }
    let _ = backend;
    false
}

impl AnimationDecoder {
    /// Create a new frame-by-frame animation decoder from an in-memory buffer.
    ///
    /// Returns [`Error::Unsupported`] / [`Error::InvalidParameters`] if the file is not animated.
    pub fn new(data: &[u8], config: &DecoderConfig) -> Result<Self> {
        Self::new_with_pulse(data, config, None, &enough::Unstoppable)
    }

    pub(crate) fn new_with_pulse(
        data: &[u8],
        config: &DecoderConfig,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Self> {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        let inner = ManagedAvifDecoder::new_for_animation(data, config)?;

        let anim_info = inner
            .parser
            .animation_info()
            .ok_or_else(|| at!(Error::InvalidParameters("not an animated AVIF".into())))?;

        let alpha_decoder = if anim_info.has_alpha && !is_aom_backend(config.decode_backend) {
            let mut settings = Settings::default();
            settings.threads = config.threads;
            settings.apply_grain = config.apply_grain;
            settings.frame_size_limit = config.frame_size_limit;
            Some(Rav1dDecoder::with_settings(settings).map_err(|e| {
                e.map_error(|re| error_from_rav1d(re, "Failed to create alpha decoder"))
                    .at()
            })?)
        } else {
            None
        };

        let info = DecodedAnimationInfo {
            exif: inner.exif_for(MetadataSource::Animation),
            xmp: inner.xmp_for(MetadataSource::Animation)?,
            frame_count: anim_info.frame_count,
            loop_count: anim_info.loop_count,
            hdr: anim_info.hdr,
            spatial: anim_info.spatial,
            has_alpha: anim_info.has_alpha,
            timescale: anim_info.timescale,
        };

        #[cfg(feature = "zenav1-aom")]
        let aom_frames = if config.decode_backend == crate::DecodeBackend::Zenav1Aom {
            Some(Self::decode_all_frames_aom(&inner, &info, pulse, stop)?)
        } else {
            let _ = (pulse, stop);
            None
        };
        #[cfg(not(feature = "zenav1-aom"))]
        let _ = (pulse, stop);

        Ok(Self {
            backend: AnimDecoderBackend::Buffered {
                inner: Box::new(inner),
                #[cfg(feature = "zenav1-aom")]
                aom_frames,
            },
            alpha_decoder,
            info,
            frame_index: 0,
        })
    }

    /// Create a streaming, seekable animation decoder over `Read + Seek`.
    ///
    /// Parses only `ftyp` and `moov` up front without reading `mdat` payloads
    /// into RAM, reading each frame's sample bytes on demand in [`Self::next_frame`].
    ///
    /// Supports both [`DecodeBackend::Rav1dSafe`](crate::DecodeBackend::Rav1dSafe)
    /// (all frames including inter-predicted) and all-intra / keyframe animations on
    /// `Zenav1Aom` (inter-predicted frames return [`Error::Unsupported`] on `Zenav1Aom`).
    pub fn from_reader<R: Read + Seek + Send + 'static>(
        reader: R,
        config: &DecoderConfig,
    ) -> Result<Self> {
        let mut parse_config = zenavif_parse::DecodeConfig::default();
        if let Some(mem) = config.parser_peak_memory_limit {
            parse_config = parse_config.with_peak_memory_limit(mem);
        }
        if let Some(mp) = config.parser_total_megapixels_limit {
            parse_config = parse_config.with_total_megapixels_limit(mp);
        }
        if let Some(frames) = config.parser_max_animation_frames {
            parse_config = parse_config.with_max_animation_frames(frames);
        }

        let mut parser = zenavif_parse::SeekableAnimationParser::new_with_max_input_bytes(
            reader,
            &parse_config,
            config.max_input_bytes,
            &enough::Unstoppable,
        )
        .map_err(|e| e.map_error(Error::Parse))?;
        let anim_info = parser.animation_info();

        let (stsd_w, stsd_h) = parser.animation_dimensions();
        if config.frame_size_limit > 0 && stsd_w > 0 && stsd_h > 0 {
            let total = stsd_w.saturating_mul(stsd_h);
            if total > config.frame_size_limit {
                return Err(at!(Error::ImageTooLarge {
                    width: stsd_w,
                    height: stsd_h,
                }));
            }
        }

        let exif = parser
            .animation_exif()
            .transpose()
            .map_err(|e| e.map_error(Error::Parse))?;
        let xmp = parser
            .animation_xmp()
            .transpose()
            .map_err(|e| e.map_error(Error::Parse))?;

        let info = DecodedAnimationInfo {
            exif,
            xmp,
            frame_count: anim_info.frame_count,
            loop_count: anim_info.loop_count,
            hdr: anim_info.hdr,
            spatial: anim_info.spatial,
            has_alpha: anim_info.has_alpha,
            timescale: anim_info.timescale,
        };

        let make_rav1d = |msg: &'static str| -> Result<Rav1dDecoder> {
            let mut settings = Settings::default();
            settings.threads = config.threads;
            settings.apply_grain = config.apply_grain;
            settings.frame_size_limit = config.frame_size_limit;
            Rav1dDecoder::with_settings(settings)
                .map_err(|e| e.map_error(|re| error_from_rav1d(re, msg)).at())
        };

        let is_aom = is_aom_backend(config.decode_backend);

        let color_decoder = if is_aom {
            None
        } else {
            Some(ManagedRav1d::new(make_rav1d(
                "Failed to create animation decoder",
            )?))
        };
        let alpha_decoder = if anim_info.has_alpha && !is_aom {
            Some(make_rav1d("Failed to create alpha decoder")?)
        } else {
            None
        };

        Ok(Self {
            backend: AnimDecoderBackend::Seekable {
                parser: Box::new(parser),
                color_decoder,
                backend: config.decode_backend,
                prefer_8bit: config.prefer_8bit,
                alloc_pref: config.alloc_pref,
                frame_size_limit: config.frame_size_limit,
                #[cfg(feature = "zenav1-aom")]
                cached_seq_obu: None,
                #[cfg(feature = "zenav1-aom")]
                cached_alpha_seq_obu: None,
            },
            alpha_decoder,
            info,
            frame_index: 0,
        })
    }

    /// Probe animation track [`ImageInfo`] for the codec adapter without reading
    /// all frames (when seekable, uses `stsd` metadata directly and only peeks
    /// frame 0 if `stsd` lacked dimensions or `av1C`).
    pub(crate) fn probe_animation_info(&mut self) -> Result<ImageInfo> {
        match &mut self.backend {
            AnimDecoderBackend::Buffered { inner, .. } => inner.probe_animation_info(),
            AnimDecoderBackend::Seekable { parser, .. } => {
                let anim = parser.animation_info();
                let (mut width, mut height) = parser.animation_dimensions();
                let av1c = parser.animation_av1_config().cloned();
                let color_info = parser.animation_color_info().cloned();
                let nclx = parser.animation_nclx_color_info().cloned();
                let premultiplied_alpha = parser.animation_premultiplied_alpha();

                let frame0_meta = if width == 0 || height == 0 || av1c.is_none() || nclx.is_none() {
                    let f0 = parser.read_frame(0)?;
                    zenavif_parse::AV1Metadata::parse_av1_bitstream(&f0.data).ok()
                } else {
                    None
                };
                if (width == 0 || height == 0)
                    && let Some(ref m) = frame0_meta
                {
                    width = m.max_frame_width.get();
                    height = m.max_frame_height.get();
                }
                if width == 0 || height == 0 {
                    return Err(at!(Error::Malformed(
                        "animation dimensions missing from stsd and frame 0",
                    )));
                }
                let bit_depth = av1c
                    .as_ref()
                    .map(|c| c.bit_depth)
                    .or_else(|| frame0_meta.as_ref().map(|m| m.bit_depth))
                    .unwrap_or(8);
                let chroma_sampling = if let Some(ref c) = av1c {
                    if c.monochrome {
                        ChromaSampling::Monochrome
                    } else if c.chroma_subsampling_x != 0 && c.chroma_subsampling_y != 0 {
                        ChromaSampling::Cs420
                    } else if c.chroma_subsampling_x != 0 {
                        ChromaSampling::Cs422
                    } else {
                        ChromaSampling::Cs444
                    }
                } else if let Some(ref m) = frame0_meta {
                    if m.monochrome {
                        ChromaSampling::Monochrome
                    } else if m.chroma_subsampling.horizontal && m.chroma_subsampling.vertical {
                        ChromaSampling::Cs420
                    } else if m.chroma_subsampling.horizontal {
                        ChromaSampling::Cs422
                    } else {
                        ChromaSampling::Cs444
                    }
                } else {
                    ChromaSampling::Cs420
                };

                let fallback_primaries = frame0_meta
                    .as_ref()
                    .map(|m| ColorPrimaries(m.color_primaries))
                    .unwrap_or(ColorPrimaries::BT709);
                let fallback_transfer = frame0_meta
                    .as_ref()
                    .map(|m| TransferCharacteristics(m.transfer_characteristics))
                    .unwrap_or(TransferCharacteristics::SRGB);
                let (color_primaries, transfer_characteristics, icc_profile) =
                    color_fields_from_container(
                        nclx.as_ref(),
                        color_info.as_ref(),
                        fallback_primaries,
                        fallback_transfer,
                    );
                let (matrix_coefficients, color_range) = match (&nclx, &frame0_meta) {
                    (
                        Some(zenavif_parse::ColorInformation::Nclx {
                            matrix_coefficients,
                            full_range,
                            ..
                        }),
                        _,
                    ) => (
                        MatrixCoefficients(
                            u8::try_from(*matrix_coefficients)
                                .unwrap_or(MatrixCoefficients::UNKNOWN.0),
                        ),
                        if *full_range {
                            ColorRange::Full
                        } else {
                            ColorRange::Limited
                        },
                    ),
                    (_, Some(m)) => (
                        MatrixCoefficients(m.matrix_coefficients),
                        if m.full_range {
                            ColorRange::Full
                        } else {
                            ColorRange::Limited
                        },
                    ),
                    _ => (MatrixCoefficients::BT601, ColorRange::Full),
                };

                Ok(ImageInfo {
                    width,
                    height,
                    bit_depth,
                    has_alpha: anim.has_alpha,
                    premultiplied_alpha,
                    monochrome: chroma_sampling == ChromaSampling::Monochrome,
                    color_primaries,
                    transfer_characteristics,
                    matrix_coefficients,
                    color_range,
                    chroma_sampling,
                    icc_profile,
                    rotation: self.info.spatial.rotation,
                    mirror: self.info.spatial.mirror,
                    clean_aperture: self.info.spatial.clean_aperture,
                    pixel_aspect_ratio: self.info.spatial.pixel_aspect_ratio,
                    content_light_level: self.info.hdr.content_light_level,
                    mastering_display: self.info.hdr.mastering_display,
                    exif: self.info.exif.clone(),
                    xmp: self.info.xmp.clone(),
                    gain_map: None,
                    depth_map: None,
                })
            }
        }
    }

    /// Eagerly decode the whole animation through zenav1-aom (buffered path).
    #[cfg(feature = "zenav1-aom")]
    fn decode_all_frames_aom(
        inner: &ManagedAvifDecoder,
        info: &DecodedAnimationInfo,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Vec<Option<AomAnimFrame>>> {
        let config = crate::DecoderConfig {
            frame_size_limit: inner.frame_size_limit,
            alloc_pref: inner.alloc_pref,
            ..crate::DecoderConfig::default()
        };
        let mut color_stream = Vec::new();
        let mut alpha_stream: Option<Vec<u8>> = info.has_alpha.then(Vec::new);
        for i in 0..info.frame_count {
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
            let fr = inner
                .parser
                .frame(i)
                .map_err(|e| e.map_error(Error::Parse))?;
            append_normalized_obus(&mut color_stream, &fr.data)?;
            if let (Some(buf), Some(ad)) = (alpha_stream.as_mut(), fr.alpha_data.as_ref()) {
                append_normalized_obus(buf, ad)?;
            }
        }
        let stream_count = 1 + usize::from(alpha_stream.is_some());
        let mut batch = super::frame_backend::AomBatchPulse::new(
            pulse.map(|p| p.as_pulse()),
            stream_count,
            "stream",
        );
        let aom_stop = crate::cancel::Stops(pulse, Some(stop));
        let base_aom = crate::decode_av1::aom_config_from(&config).with_stop(&aom_stop);
        let color = batch.next_item(|p| {
            let cfg = if let Some(p) = p {
                base_aom.clone().with_pulse(p)
            } else {
                base_aom.clone()
            };
            aom_decode::frame::decode_frames_with(&color_stream, &cfg)
                .map_err(crate::decode_av1::map_aom_error)
        })?;
        if color.len() != info.frame_count {
            return Err(at!(Error::Unsupported(
                "zenav1-aom decoded a different frame count than the container declares \
                 (unshown-frame packing outside the current envelope)"
            )));
        }
        let alpha = match alpha_stream {
            Some(stream) => {
                let a = batch.next_item(|p| {
                    let cfg = if let Some(p) = p {
                        base_aom.clone().with_pulse(p)
                    } else {
                        base_aom.clone()
                    };
                    aom_decode::frame::decode_frames_with(&stream, &cfg)
                        .map_err(crate::decode_av1::map_aom_error)
                })?;
                if a.len() != info.frame_count {
                    return Err(at!(Error::Unsupported(
                        "zenav1-aom alpha track frame count does not match the container"
                    )));
                }
                Some(a)
            }
            None => None,
        };
        let mut alpha_iter = alpha.map(|v| v.into_iter());
        Ok(color
            .into_iter()
            .map(|c| {
                Some((
                    c,
                    alpha_iter
                        .as_mut()
                        .map(|it| it.next().expect("len checked")),
                ))
            })
            .collect())
    }

    /// Animation metadata (frame count, loop count, etc.).
    pub fn info(&self) -> &DecodedAnimationInfo {
        &self.info
    }

    /// Exact timing for any frame, without decoding or advancing playback.
    /// Returns an error if the index or container timing is invalid.
    pub fn frame_timing(&self, index: usize) -> Result<AnimationFrameTiming> {
        match &self.backend {
            AnimDecoderBackend::Buffered { inner, .. } => inner.frame_timing(index),
            AnimDecoderBackend::Seekable { parser, .. } => parser.frame_timing(index),
        }
    }

    /// Decode and return the next frame, or `None` if all frames have been decoded.
    /// Restart playback with a new decoder after an unwind.
    pub fn next_frame(&mut self, stop: &(impl Stop + ?Sized)) -> Result<Option<DecodedFrame>> {
        self.next_frame_with_pulse(None, stop)
    }

    pub(crate) fn next_frame_with_pulse(
        &mut self,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Option<DecodedFrame>> {
        if self.frame_index >= self.info.frame_count {
            if pulse.is_some() {
                self.clear_pulse();
            }
            return Ok(None);
        }

        let conv_stop = crate::cancel::Stops(pulse, Some(stop));
        conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        let timing = self.frame_timing(self.frame_index)?;

        match &mut self.backend {
            AnimDecoderBackend::Buffered {
                inner,
                #[cfg(feature = "zenav1-aom")]
                aom_frames,
            } => {
                #[cfg(feature = "zenav1-aom")]
                if let Some(frames) = aom_frames.as_mut() {
                    let (fd, fd_alpha) = frames[self.frame_index]
                        .take()
                        .expect("animation frames are consumed exactly once in order");
                    let duration_ms = inner
                        .parser
                        .frame(self.frame_index)
                        .map_err(|e| e.map_error(Error::Parse))?
                        .duration_ms;
                    let (pixels, _info) = inner.convert_backend_frame_from(
                        DecodedAv1Frame::Zenav1Aom(fd),
                        fd_alpha.map(DecodedAv1Frame::Zenav1Aom),
                        MetadataSource::Animation,
                        &conv_stop,
                    )?;
                    self.frame_index += 1;
                    return Ok(Some(DecodedFrame {
                        pixels,
                        duration_ms,
                        timing,
                    }));
                }

                let frame_ref = inner
                    .parser
                    .frame(self.frame_index)
                    .map_err(|e| e.map_error(Error::Parse))?;

                let primary_frame = inner
                    .backend
                    .rav1d_mut()
                    .ok_or_else(|| {
                        at!(Error::Unsupported(
                            "AnimationDecoder frame path requires Rav1dSafe backend"
                        ))
                    })?
                    .with_decoder_pulse(pulse, stop, |decoder| {
                        ManagedAvifDecoder::decode_anim_frame(
                            decoder,
                            &frame_ref.data,
                            "Failed to decode animation frame",
                        )
                    })?;

                let alpha_frame = match (&mut self.alpha_decoder, &frame_ref.alpha_data) {
                    (Some(dec), Some(alpha_data)) => Some(ManagedAvifDecoder::decode_anim_frame(
                        dec,
                        alpha_data,
                        "Failed to decode animation alpha frame",
                    )?),
                    _ => None,
                };

                let (pixels, _info) = inner.convert_to_image_from(
                    primary_frame,
                    alpha_frame,
                    MetadataSource::Animation,
                    &conv_stop,
                )?;

                let duration_ms = frame_ref.duration_ms;
                self.frame_index += 1;

                Ok(Some(DecodedFrame {
                    pixels,
                    duration_ms,
                    timing,
                }))
            }
            AnimDecoderBackend::Seekable {
                parser,
                color_decoder,
                backend,
                prefer_8bit,
                alloc_pref,
                frame_size_limit,
                #[cfg(feature = "zenav1-aom")]
                cached_seq_obu,
                #[cfg(feature = "zenav1-aom")]
                cached_alpha_seq_obu,
            } => {
                let frame = parser.read_frame(self.frame_index)?;
                let duration_ms = frame.duration_ms;
                let props = ContainerProps {
                    nclx: parser.animation_nclx_color_info(),
                    color: parser.animation_color_info(),
                    premultiplied_alpha: parser.animation_premultiplied_alpha(),
                    spatial: self.info.spatial,
                    content_light_level: self.info.hdr.content_light_level,
                    mastering_display: self.info.hdr.mastering_display,
                };
                let sup = FrameSupplements {
                    exif: self.info.exif.clone(),
                    xmp: self.info.xmp.clone(),
                    gain_map: None,
                    depth_map: None,
                };
                let opts = FrameConvertOpts {
                    prefer_8bit: *prefer_8bit,
                    native_gray: false,
                    // Preserve animation frame crop policy matching buffered AnimationDecoder.
                    apply_clean_aperture: false,
                    alloc_pref: *alloc_pref,
                };

                let (primary_decoded, alpha_decoded) = match backend {
                    #[cfg(feature = "zenav1-aom")]
                    crate::DecodeBackend::Zenav1Aom => {
                        if !frame.is_sync {
                            return Err(at!(Error::Unsupported(
                                "inter-predicted animation frames are not supported on streaming \
                                 Zenav1Aom backend; use Rav1dSafe or buffered decode"
                            )));
                        }
                        let mut scratch = Vec::new();
                        let color_obus = prepare_keyframe_obus_with_seq(
                            &frame.data,
                            cached_seq_obu,
                            &mut scratch,
                        )?;
                        let p = super::aom::decode_item_aom_with_pulse(
                            color_obus,
                            *frame_size_limit,
                            *alloc_pref,
                            pulse.map(|p| p.as_pulse()),
                            stop,
                        )
                        .map_err(|e| {
                            if matches!(e.error(), Error::Decode { .. }) {
                                at!(Error::Unsupported(
                                    "inter-predicted or non-keyframe animation sample is not \
                                     supported on streaming Zenav1Aom backend"
                                ))
                            } else {
                                e
                            }
                        })?;
                        let a = if let Some(ref alpha_bytes) = frame.alpha_data {
                            let mut a_scratch = Vec::new();
                            let a_obus = prepare_keyframe_obus_with_seq(
                                alpha_bytes,
                                cached_alpha_seq_obu,
                                &mut a_scratch,
                            )?;
                            Some(
                                super::aom::decode_item_aom_with_pulse(
                                    a_obus,
                                    *frame_size_limit,
                                    *alloc_pref,
                                    None,
                                    stop,
                                )
                                .map(DecodedAv1Frame::Zenav1Aom)?,
                            )
                        } else {
                            None
                        };
                        (DecodedAv1Frame::Zenav1Aom(p), a)
                    }
                    _ => {
                        let _ = frame_size_limit;
                        let rav1d = color_decoder.as_mut().ok_or_else(|| {
                            at!(Error::Unsupported(
                                "AnimationDecoder frame path requires Rav1dSafe backend"
                            ))
                        })?;
                        let p = rav1d.with_decoder_pulse(pulse, stop, |decoder| {
                            ManagedAvifDecoder::decode_anim_frame(
                                decoder,
                                &frame.data,
                                "Failed to decode animation frame",
                            )
                        })?;
                        let a = match (&mut self.alpha_decoder, &frame.alpha_data) {
                            (Some(dec), Some(alpha_data)) => Some(DecodedAv1Frame::Rav1dSafe(
                                ManagedAvifDecoder::decode_anim_frame(
                                    dec,
                                    alpha_data,
                                    "Failed to decode animation alpha frame",
                                )?,
                            )),
                            _ => None,
                        };
                        (DecodedAv1Frame::Rav1dSafe(p), a)
                    }
                };

                let (pixels, _info) = Av1FrameBackend::convert_to_image(
                    primary_decoded,
                    alpha_decoded,
                    props,
                    sup,
                    opts,
                    &conv_stop,
                )?;
                self.frame_index += 1;

                Ok(Some(DecodedFrame {
                    pixels,
                    duration_ms,
                    timing,
                }))
            }
        }
    }

    /// Number of frames remaining (not yet decoded).
    pub fn remaining_frames(&self) -> usize {
        self.info.frame_count.saturating_sub(self.frame_index)
    }

    /// Index of the next frame that will be decoded (0-based).
    pub fn frame_index(&self) -> usize {
        self.frame_index
    }

    pub(crate) fn clear_pulse(&mut self) {
        match &mut self.backend {
            AnimDecoderBackend::Buffered { inner, .. } => inner.clear_decoder_pulse(),
            AnimDecoderBackend::Seekable { color_decoder, .. } => {
                if let Some(rav1d) = color_decoder.as_mut() {
                    rav1d.clear_pulse();
                }
            }
        }
    }
}

impl Drop for AnimationDecoder {
    fn drop(&mut self) {
        self.clear_pulse();
    }
}

#[test]
fn native_animation_metadata_retains_maximum_finite_count() {
    use zenavif_serialize::animated::{AnimFrame, AnimatedImage, RepetitionCount};

    // Pixel decoding is deliberately not invoked, but construction checks the
    // sequence header against frame limits. Use the real libavif 1.3.0
    // colors-animated-8bpc first sample (150x150), not placeholder AV1 bytes.
    // Both native decoder entry points must retain the full version-1 count.
    let sample: &[u8] = &[
        0x12, 0, 0x0a, 0x0e, 0, 0, 0, 3, 0xbc, 0xac, 0xa9, 0xb5, 0xf2, 0x20, 0x21, 0xa0, 0xd0,
        0x80, 0x32, 0x13, 0x10, 0, 0x83, 0x80, 0, 0, 0x80, 0, 0, 0, 0xeb, 0xc5, 0xa6, 0x2e, 0x0c,
        0x0d, 0xd1, 0x51, 0x40,
    ];
    let mut image = AnimatedImage::new();
    image.set_repetition_count(RepetitionCount::Finite(u32::MAX));
    let data = image
        .try_serialize(
            150,
            150,
            &[AnimFrame::new(sample, 1).with_sync(true)],
            &sample[2..18],
            None,
        )
        .unwrap();
    let config = DecoderConfig::new();
    let decoder = AnimationDecoder::new(&data, &config).unwrap();
    assert_eq!(decoder.info().loop_count, 4_294_967_296);
    let managed = ManagedAvifDecoder::new(&data, &config).unwrap();
    assert_eq!(managed.animation_info().unwrap().loop_count, 4_294_967_296);
}

#[cfg(test)]
#[test]
fn animation_fallback_preserves_threads_and_apply_grain_settings() {
    let data = include_bytes!("../../zenavif-parse/tests/colors-animated-8bpc.avif");
    let cfg = DecoderConfig::new()
        .threads(1)
        .apply_grain(false)
        .frame_size_limit(4096 * 4096);
    let dec = ManagedAvifDecoder::new(data, &cfg).unwrap();
    let settings = dec.animation_rav1d_settings();
    assert_eq!(settings.threads, 1);
    assert!(!settings.apply_grain);
    assert_eq!(settings.frame_size_limit, 4096 * 4096);

    #[cfg(feature = "zenav1-aom")]
    {
        let aom_cfg = DecoderConfig::new()
            .decode_backend(crate::DecodeBackend::Zenav1Aom)
            .threads(1)
            .apply_grain(false);
        let mut aom_dec = ManagedAvifDecoder::new(data, &aom_cfg).unwrap();
        let aom_settings = aom_dec.animation_rav1d_settings();
        assert_eq!(aom_settings.threads, 1);
        assert!(!aom_settings.apply_grain);
        let anim = aom_dec.decode_animation(&enough::Unstoppable).unwrap();
        assert!(!anim.frames.is_empty());
    }
}

#[cfg(all(test, feature = "zenav1-aom"))]
#[test]
fn aom_animation_obu_normalizer_rejects_oversized_obu_past_sample_boundary() {
    // Sample 0 has an OBU header with obu_has_size_field=1 and obu_size=50,
    // extending far past sample0.len() (5 bytes). Must return Error::Malformed
    // rather than appending raw bytes before concatenating sample 1.
    let sample0 = [0x32, 50, 0xAA, 0xBB, 0xCC];
    let mut out = Vec::new();
    let err = append_normalized_obus(&mut out, &sample0).unwrap_err();
    assert!(
        matches!(err.error(), Error::Malformed(_)),
        "expected Malformed for truncated/oversized OBU in sample, got {err}"
    );
    assert!(out.is_empty());

    let mut cached_seq = None;
    let mut scratch = Vec::new();
    let err2 = prepare_keyframe_obus_with_seq(&sample0, &mut cached_seq, &mut scratch).unwrap_err();
    assert!(matches!(err2.error(), Error::Malformed(_)));
}
