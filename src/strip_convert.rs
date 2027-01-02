//! Cache-optimal strip-based YUV→RGB(A)/Gray conversion.
//!
//! [`StripConverter`] holds decoded YUV frames (from `rav1d-safe` or
//! `zenav1-aom`) and converts them to RGB(A)/Gray in cache-friendly strips
//! rather than allocating a full-frame output buffer. Supports 8-bit, 10-bit,
//! and 12-bit planar YUV (4:2:0, 4:2:2, 4:4:4) as well as monochrome (4:0:0),
//! optional alpha + premultiplication, `prefer_8bit`, `native_gray`, and `clap`
//! cropping.

#![deny(unsafe_code)]

use crate::alloc_util::{AllocPref, alloc_zeroed};
use crate::convert::{
    full_range_code_map, limited_to_full_8, limited_to_full_16, nearest_u8, state_widened_depth,
    unpremultiply8, unpremultiply16,
};
use crate::error::{Error, Result};
use crate::image::{ChromaSampling, ColorRange};
use crate::yuv_convert::{self, ChromaSubsampling, YuvMatrix, YuvRange};
use rav1d_safe::{Frame, Planes};
use rgb::{Gray, Rgb, Rgba};
use whereat::at;
use zenpixels::{PixelBuf, PixelFormat, SampleLayout};

/// Decoded primary + optional alpha frame source held by [`StripConverter`].
#[allow(clippy::large_enum_variant)]
pub(crate) enum StripFrameSource {
    Rav1d {
        primary: Frame,
        alpha: Option<Frame>,
    },
    #[cfg(feature = "zenav1-aom")]
    Aom {
        primary: Box<aom_decode::frame::FrameDecode>,
        alpha: Option<Box<aom_decode::frame::FrameDecode>>,
    },
}

/// Parameters controlling per-strip conversion.
#[derive(Clone, Copy)]
pub(crate) struct StripConfig {
    pub(crate) chroma_sampling: ChromaSampling,
    pub(crate) bit_depth: u8,
    pub(crate) yuv_range: YuvRange,
    pub(crate) yuv_matrix: YuvMatrix,
    pub(crate) is_identity: bool,
    pub(crate) alpha_range: ColorRange,
    pub(crate) alpha_bit_depth: u8,
    pub(crate) premultiplied: bool,
    pub(crate) native_gray: bool,
    pub(crate) prefer_8bit: bool,
    pub(crate) buffer_width: usize,
    pub(crate) buffer_height: usize,
    pub(crate) pre_clap_width: usize,
    pub(crate) pre_clap_height: usize,
    pub(crate) crop_x: usize,
    pub(crate) crop_y: usize,
    pub(crate) display_width: usize,
    pub(crate) display_height: usize,
    pub(crate) alloc_pref: AllocPref,
}

/// Holds decoded YUV frames and converts strips on demand.
pub(crate) struct StripConverter {
    state: ConversionState,
    scratch: yuv_convert::YuvScratch,
    descriptor: PixelFormat,
    display_width: usize,
    display_height: usize,
}

#[allow(clippy::large_enum_variant)]
enum ConversionState {
    /// True per-strip YUV→RGB(A)/Gray conversion (8/10/12-bit, planar or mono).
    Streaming {
        source: StripFrameSource,
        cfg: StripConfig,
    },
    /// Fallback (e.g. GBR identity matrix or FFI backend): slice from converted buffer.
    FullPixels(PixelBuf),
}

impl StripConverter {
    /// Create a streaming strip converter for 8/10/12-bit planar or monochrome frames.
    ///
    /// Returns `Err(source)` if the frame planes do not match the expected
    /// depth/layout so the caller can fall back cleanly.
    #[allow(clippy::result_large_err)]
    pub fn try_new_from_source(
        source: StripFrameSource,
        cfg: StripConfig,
        descriptor: PixelFormat,
    ) -> Result<Self, StripFrameSource> {
        if !matches!(cfg.bit_depth, 8 | 10 | 12) {
            return Err(source);
        }
        if cfg.is_identity && cfg.chroma_sampling != ChromaSampling::Cs444 {
            return Err(source);
        }
        if !validate_source_planes(&source, cfg.bit_depth, cfg.chroma_sampling) {
            return Err(source);
        }
        Ok(StripConverter {
            state: ConversionState::Streaming { source, cfg },
            scratch: yuv_convert::YuvScratch::default(),
            descriptor,
            display_width: cfg.display_width,
            display_height: cfg.display_height,
        })
    }

    /// Create a strip converter from already-converted pixels (fallback path).
    pub fn new_from_pixels(pixels: PixelBuf) -> Self {
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let desc = pixels.format().clone();
        StripConverter {
            state: ConversionState::FullPixels(pixels),
            scratch: yuv_convert::YuvScratch::default(),
            descriptor: desc,
            display_width: w,
            display_height: h,
        }
    }

    pub fn descriptor(&self) -> PixelFormat {
        self.descriptor.clone()
    }

    pub fn display_width(&self) -> usize {
        self.display_width
    }

    pub fn display_height(&self) -> usize {
        self.display_height
    }

    /// Returns true if this converter converts strips on demand rather than
    /// slicing from a pre-materialized full pixel buffer.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_true_streaming(&self) -> bool {
        matches!(self.state, ConversionState::Streaming { .. })
    }

    /// Bytes retained by a full-raster `PixelBuf` inside this converter (`0` when true streaming).
    pub(crate) fn retained_raster_bytes(&self) -> u64 {
        match &self.state {
            ConversionState::Streaming { .. } => 0,
            ConversionState::FullPixels(pixels) => u64::from(pixels.width())
                .saturating_mul(u64::from(pixels.height()))
                .saturating_mul(pixels.format().layout().bytes_per_pixel() as u64),
        }
    }

    /// Compute optimal strip height for L2 cache efficiency (~256 KB working set).
    /// For YUV420, strip height is rounded to an even number.
    pub fn optimal_strip_height(&self) -> usize {
        let width = self.display_width;
        let bpp = self.descriptor.layout().bytes_per_pixel();
        let row_bytes_out = width * bpp;
        let in_sample_bytes = match &self.state {
            ConversionState::Streaming { cfg, .. } if cfg.bit_depth > 8 => 2,
            _ => 1,
        };
        let row_bytes_in = width * 2 * in_sample_bytes;
        let total_per_row = row_bytes_out + row_bytes_in;

        let target_bytes: usize = 256 * 1024;
        let mut h = target_bytes.checked_div(total_per_row).unwrap_or(16);
        h = h.clamp(2, 64);

        if let ConversionState::Streaming {
            cfg:
                StripConfig {
                    chroma_sampling: ChromaSampling::Cs420,
                    ..
                },
            ..
        } = &self.state
        {
            h &= !1;
            if h == 0 {
                h = 2;
            }
        }
        h
    }

    /// Convert `strip_height` rows starting at `y_start` into `out_buf`.
    pub fn convert_strip(
        &mut self,
        y_start: usize,
        strip_height: usize,
        out_buf: &mut PixelBuf,
    ) -> Result<()> {
        if strip_height == 0 {
            return Ok(());
        }
        if y_start
            .checked_add(strip_height)
            .is_none_or(|end| end > self.display_height)
        {
            return Err(at!(Error::InvalidBuffer(
                "strip row range exceeds display height".into(),
            )));
        }
        if (out_buf.width() as usize) < self.display_width
            || (out_buf.height() as usize) < strip_height
        {
            return Err(at!(Error::InvalidBuffer(
                "strip output buffer is smaller than strip dimensions".into(),
            )));
        }

        match &self.state {
            ConversionState::Streaming { source, cfg } => convert_streaming_strip(
                source,
                *cfg,
                &mut self.scratch,
                y_start,
                strip_height,
                out_buf,
            ),
            ConversionState::FullPixels(pixels) => {
                let bpp = pixels.format().layout().bytes_per_pixel();
                let src_slice = pixels.as_view();
                let mut dst = out_buf.as_view_mut();
                let copy_bytes = self.display_width * bpp;
                for row in 0..strip_height {
                    let src_row = src_slice.row((y_start + row) as u32);
                    let dst_row = dst.row_mut(row as u32);
                    dst_row[..copy_bytes].copy_from_slice(&src_row[..copy_bytes]);
                }
                Ok(())
            }
        }
    }
}

fn validate_source_planes(
    source: &StripFrameSource,
    bit_depth: u8,
    chroma: ChromaSampling,
) -> bool {
    match source {
        StripFrameSource::Rav1d { primary, alpha } => {
            let primary_ok = match (bit_depth, primary.planes()) {
                (8, Planes::Depth8(p)) => {
                    matches!(chroma, ChromaSampling::Monochrome)
                        || (p.u().is_some() && p.v().is_some())
                }
                (10 | 12, Planes::Depth16(p)) => {
                    matches!(chroma, ChromaSampling::Monochrome)
                        || (p.u().is_some() && p.v().is_some())
                }
                _ => false,
            };
            let alpha_ok = match alpha {
                None => true,
                Some(a) if bit_depth == 8 => matches!(a.planes(), Planes::Depth8(_)),
                Some(a) => matches!(a.planes(), Planes::Depth16(_)),
            };
            primary_ok && alpha_ok
        }
        #[cfg(feature = "zenav1-aom")]
        StripFrameSource::Aom { primary, alpha } => {
            let _ = alpha;
            matches!(chroma, ChromaSampling::Monochrome)
                || (!matches!(chroma, ChromaSampling::Cs444)
                    || (primary.width_uv >= primary.width
                        && primary.u.len() >= primary.width_uv * primary.height
                        && primary.v.len() >= primary.width_uv * primary.height))
        }
    }
}

fn to_chroma_subsampling(sampling: ChromaSampling) -> Option<ChromaSubsampling> {
    match sampling {
        ChromaSampling::Cs420 => Some(ChromaSubsampling::Cs420),
        ChromaSampling::Cs422 => Some(ChromaSubsampling::Cs422),
        ChromaSampling::Cs444 => Some(ChromaSubsampling::Cs444),
        ChromaSampling::Monochrome => None,
    }
}

fn has_alpha_source(source: &StripFrameSource) -> bool {
    match source {
        StripFrameSource::Rav1d { alpha, .. } => alpha.is_some(),
        #[cfg(feature = "zenav1-aom")]
        StripFrameSource::Aom { alpha, .. } => alpha.is_some(),
    }
}

fn convert_streaming_strip(
    source: &StripFrameSource,
    cfg: StripConfig,
    scratch: &mut yuv_convert::YuvScratch,
    y_start: usize,
    strip_height: usize,
    out_buf: &mut PixelBuf,
) -> Result<()> {
    let has_alpha = has_alpha_source(source);
    let src_y_start = cfg.crop_y + y_start;
    let direct_out = cfg.buffer_width == cfg.display_width
        && cfg.crop_x == 0
        && !(cfg.prefer_8bit && cfg.bit_depth > 8);
    let bw = cfg.buffer_width;
    let dw = cfg.display_width;

    if cfg.bit_depth == 8 {
        if cfg.chroma_sampling == ChromaSampling::Monochrome && cfg.native_gray && !has_alpha {
            if direct_out {
                let mut view = out_buf.as_view_mut();
                let mut img =
                    crate::pixel::as_imgref_mut::<Gray<u8>>(&mut view).ok_or_else(|| {
                        at!(Error::InvalidBuffer("expected GRAY8 strip buffer".into()))
                    })?;
                let out = &mut img.buf_mut()[..dw * strip_height];
                mono8_to_gray8(source, cfg, src_y_start, strip_height, out)?;
            } else {
                let mut tmp = alloc_zeroed::<Gray<u8>>(cfg.alloc_pref, true, bw * strip_height)?;
                mono8_to_gray8(source, cfg, src_y_start, strip_height, &mut tmp)?;
                copy_cropped_bytes(
                    bytemuck::cast_slice(&tmp),
                    SampleLayout::GRAY8,
                    bw,
                    cfg.crop_x,
                    dw,
                    strip_height,
                    out_buf,
                )?;
            }
            return Ok(());
        }
        if has_alpha {
            if direct_out {
                let mut view = out_buf.as_view_mut();
                let mut img =
                    crate::pixel::as_imgref_mut::<Rgba<u8>>(&mut view).ok_or_else(|| {
                        at!(Error::InvalidBuffer("expected RGBA8 strip buffer".into()))
                    })?;
                let out = &mut img.buf_mut()[..dw * strip_height];
                yuv8_to_pixels::<Rgba<u8>>(source, cfg, scratch, src_y_start, strip_height, out)?;
                attach_alpha8_strip(source, cfg, src_y_start, strip_height, out)?;
            } else {
                let mut tmp = alloc_zeroed::<Rgba<u8>>(cfg.alloc_pref, true, bw * strip_height)?;
                yuv8_to_pixels::<Rgba<u8>>(
                    source,
                    cfg,
                    scratch,
                    src_y_start,
                    strip_height,
                    &mut tmp,
                )?;
                attach_alpha8_strip(source, cfg, src_y_start, strip_height, &mut tmp)?;
                copy_cropped_bytes(
                    bytemuck::cast_slice(&tmp),
                    SampleLayout::RGBA8,
                    bw,
                    cfg.crop_x,
                    dw,
                    strip_height,
                    out_buf,
                )?;
            }
            return Ok(());
        }
        if direct_out {
            let mut view = out_buf.as_view_mut();
            let mut img = crate::pixel::as_imgref_mut::<Rgb<u8>>(&mut view)
                .ok_or_else(|| at!(Error::InvalidBuffer("expected RGB8 strip buffer".into())))?;
            let out = &mut img.buf_mut()[..dw * strip_height];
            yuv8_to_pixels::<Rgb<u8>>(source, cfg, scratch, src_y_start, strip_height, out)?;
        } else {
            let mut tmp = alloc_zeroed::<Rgb<u8>>(cfg.alloc_pref, true, bw * strip_height)?;
            yuv8_to_pixels::<Rgb<u8>>(source, cfg, scratch, src_y_start, strip_height, &mut tmp)?;
            copy_cropped_bytes(
                bytemuck::cast_slice(&tmp),
                SampleLayout::RGB8,
                bw,
                cfg.crop_x,
                dw,
                strip_height,
                out_buf,
            )?;
        }
        return Ok(());
    }

    // 10-bit or 12-bit path: native-depth u16 -> widened full u16 -> alpha -> optional prefer_8bit / crop.
    let widen = full_range_code_map(cfg.bit_depth, 16);
    let max_native = u16::MAX >> (16 - cfg.bit_depth);
    let wmap = |v: u16| widen.map_code(v.min(max_native));

    if cfg.chroma_sampling == ChromaSampling::Monochrome && cfg.native_gray && !has_alpha {
        if direct_out {
            let mut view = out_buf.as_view_mut();
            let mut img = crate::pixel::as_imgref_mut::<Gray<u16>>(&mut view)
                .ok_or_else(|| at!(Error::InvalidBuffer("expected GRAY16 strip buffer".into())))?;
            let out = &mut img.buf_mut()[..dw * strip_height];
            mono16_to_gray16(source, cfg, src_y_start, strip_height, out)?;
            for px in out.iter_mut() {
                *px = Gray::new(wmap(px.value()));
            }
        } else {
            let mut tmp = alloc_zeroed::<Gray<u16>>(cfg.alloc_pref, true, bw * strip_height)?;
            mono16_to_gray16(source, cfg, src_y_start, strip_height, &mut tmp)?;
            for px in tmp.iter_mut() {
                *px = Gray::new(wmap(px.value()));
            }
            if cfg.prefer_8bit {
                downscale_cropped_u16_to_u8(
                    bytemuck::cast_slice(&tmp),
                    SampleLayout::GRAY8,
                    bw,
                    cfg.crop_x,
                    dw,
                    strip_height,
                    out_buf,
                )?;
            } else {
                copy_cropped_bytes(
                    bytemuck::cast_slice(&tmp),
                    SampleLayout::GRAY16,
                    bw,
                    cfg.crop_x,
                    dw,
                    strip_height,
                    out_buf,
                )?;
            }
        }
    } else if has_alpha {
        if direct_out {
            let mut view = out_buf.as_view_mut();
            let mut img = crate::pixel::as_imgref_mut::<Rgba<u16>>(&mut view)
                .ok_or_else(|| at!(Error::InvalidBuffer("expected RGBA16 strip buffer".into())))?;
            let out = &mut img.buf_mut()[..dw * strip_height];
            yuv16_to_pixels::<Rgba<u16>>(source, cfg, scratch, src_y_start, strip_height, out)?;
            for px in out.iter_mut() {
                px.r = wmap(px.r);
                px.g = wmap(px.g);
                px.b = wmap(px.b);
            }
            attach_alpha16_strip(source, cfg, src_y_start, strip_height, out)?;
        } else {
            let mut tmp = alloc_zeroed::<Rgba<u16>>(cfg.alloc_pref, true, bw * strip_height)?;
            yuv16_to_pixels::<Rgba<u16>>(
                source,
                cfg,
                scratch,
                src_y_start,
                strip_height,
                &mut tmp,
            )?;
            for px in tmp.iter_mut() {
                px.r = wmap(px.r);
                px.g = wmap(px.g);
                px.b = wmap(px.b);
            }
            attach_alpha16_strip(source, cfg, src_y_start, strip_height, &mut tmp)?;
            if cfg.prefer_8bit {
                downscale_cropped_u16_to_u8(
                    bytemuck::cast_slice(&tmp),
                    SampleLayout::RGBA8,
                    bw,
                    cfg.crop_x,
                    dw,
                    strip_height,
                    out_buf,
                )?;
            } else {
                copy_cropped_bytes(
                    bytemuck::cast_slice(&tmp),
                    SampleLayout::RGBA16,
                    bw,
                    cfg.crop_x,
                    dw,
                    strip_height,
                    out_buf,
                )?;
            }
        }
    } else if direct_out {
        let mut view = out_buf.as_view_mut();
        let mut img = crate::pixel::as_imgref_mut::<Rgb<u16>>(&mut view)
            .ok_or_else(|| at!(Error::InvalidBuffer("expected RGB16 strip buffer".into())))?;
        let out = &mut img.buf_mut()[..dw * strip_height];
        yuv16_to_pixels::<Rgb<u16>>(source, cfg, scratch, src_y_start, strip_height, out)?;
        for px in out.iter_mut() {
            px.r = wmap(px.r);
            px.g = wmap(px.g);
            px.b = wmap(px.b);
        }
    } else {
        let mut tmp = alloc_zeroed::<Rgb<u16>>(cfg.alloc_pref, true, bw * strip_height)?;
        yuv16_to_pixels::<Rgb<u16>>(source, cfg, scratch, src_y_start, strip_height, &mut tmp)?;
        for px in tmp.iter_mut() {
            px.r = wmap(px.r);
            px.g = wmap(px.g);
            px.b = wmap(px.b);
        }
        if cfg.prefer_8bit {
            downscale_cropped_u16_to_u8(
                bytemuck::cast_slice(&tmp),
                SampleLayout::RGB8,
                bw,
                cfg.crop_x,
                dw,
                strip_height,
                out_buf,
            )?;
        } else {
            copy_cropped_bytes(
                bytemuck::cast_slice(&tmp),
                SampleLayout::RGB16,
                bw,
                cfg.crop_x,
                dw,
                strip_height,
                out_buf,
            )?;
        }
    }

    if !cfg.prefer_8bit && (!has_alpha || !cfg.premultiplied) {
        let alpha_bits = if has_alpha {
            cfg.alpha_bit_depth
        } else {
            cfg.bit_depth
        };
        state_widened_depth(out_buf, cfg.bit_depth, alpha_bits);
    }

    Ok(())
}

#[inline(never)]
fn copy_cropped_bytes(
    src: &[u8],
    expected_layout: SampleLayout,
    src_stride: usize,
    crop_x: usize,
    dst_width: usize,
    strip_height: usize,
    out_buf: &mut PixelBuf,
) -> Result<()> {
    let mut dst_view = out_buf.as_view_mut();
    if dst_view.format().layout() != expected_layout {
        return Err(at!(Error::InvalidBuffer(
            "strip output pixel layout mismatch".into()
        )));
    }
    let bpp = expected_layout.bytes_per_pixel();
    let copy_bytes = dst_width * bpp;
    let src_row_bytes = src_stride * bpp;
    let crop_bytes = crop_x * bpp;
    for row in 0..strip_height {
        let s = &src[row * src_row_bytes + crop_bytes..][..copy_bytes];
        let d = &mut dst_view.row_mut(row as u32)[..copy_bytes];
        d.copy_from_slice(s);
    }
    Ok(())
}

#[inline(never)]
fn downscale_cropped_u16_to_u8(
    src: &[u16],
    expected_layout: SampleLayout,
    src_stride: usize,
    crop_x: usize,
    dst_width: usize,
    strip_height: usize,
    out_buf: &mut PixelBuf,
) -> Result<()> {
    let mut dst_view = out_buf.as_view_mut();
    if dst_view.format().layout() != expected_layout {
        return Err(at!(Error::InvalidBuffer(
            "strip output pixel layout mismatch".into()
        )));
    }
    let channels = expected_layout.bytes_per_pixel();
    let copy_ch = dst_width * channels;
    let src_row_ch = src_stride * channels;
    let crop_ch = crop_x * channels;
    for row in 0..strip_height {
        let s = &src[row * src_row_ch + crop_ch..][..copy_ch];
        let d = &mut dst_view.row_mut(row as u32)[..copy_ch];
        for (dp, &sp) in d.iter_mut().zip(s.iter()) {
            *dp = nearest_u8(sp);
        }
    }
    Ok(())
}

fn expand_identity_8(v: u16, limited: bool) -> u16 {
    if limited {
        let c = u32::from(v.saturating_sub(16)).min(219);
        ((c * 255 + 109) / 219) as u16
    } else {
        v
    }
}

fn expand_identity_16(v: u16, bit_depth: u8, limited: bool) -> u16 {
    if limited {
        let max = (1u32 << bit_depth) - 1;
        let smin = 16u32 << (bit_depth - 8);
        let span = 219u32 << (bit_depth - 8);
        let c = u32::from(v).saturating_sub(smin).min(span);
        ((c * max + span / 2) / span) as u16
    } else {
        v
    }
}

enum SourcePlanes8<'a> {
    Mono8 {
        y: &'a [u8],
        y_stride: usize,
    },
    Yuv8 {
        sampling: ChromaSubsampling,
        y: &'a [u8],
        y_stride: usize,
        u: &'a [u8],
        u_stride: usize,
        v: &'a [u8],
        v_stride: usize,
    },
    #[cfg(feature = "zenav1-aom")]
    Mono16 {
        y: &'a [u16],
        y_stride: usize,
    },
    #[cfg(feature = "zenav1-aom")]
    Yuv16 {
        sampling: ChromaSubsampling,
        y: &'a [u16],
        y_stride: usize,
        u: &'a [u16],
        u_stride: usize,
        v: &'a [u16],
        v_stride: usize,
    },
}

enum SourcePlanes16<'a> {
    Mono {
        y: &'a [u16],
        y_stride: usize,
    },
    Yuv {
        sampling: ChromaSubsampling,
        y: &'a [u16],
        y_stride: usize,
        u: &'a [u16],
        u_stride: usize,
        v: &'a [u16],
        v_stride: usize,
    },
}

#[inline(never)]
fn with_planes_8(
    source: &StripFrameSource,
    cfg: StripConfig,
    f: &mut dyn FnMut(SourcePlanes8<'_>) -> Result<()>,
) -> Result<()> {
    match source {
        StripFrameSource::Rav1d { primary, .. } => {
            let Planes::Depth8(planes) = primary.planes() else {
                return Err(at!(Error::Decode {
                    code: -1,
                    msg: "Expected 8-bit planes",
                }));
            };
            let y_view = planes.y();
            let Some(sampling) = to_chroma_subsampling(cfg.chroma_sampling) else {
                return f(SourcePlanes8::Mono8 {
                    y: y_view.as_slice(),
                    y_stride: y_view.stride(),
                });
            };
            let u_view = planes
                .u()
                .ok_or_else(|| at!(Error::Malformed("Missing U plane")))?;
            let v_view = planes
                .v()
                .ok_or_else(|| at!(Error::Malformed("Missing V plane")))?;
            f(SourcePlanes8::Yuv8 {
                sampling,
                y: y_view.as_slice(),
                y_stride: y_view.stride(),
                u: u_view.as_slice(),
                u_stride: u_view.stride(),
                v: v_view.as_slice(),
                v_stride: v_view.stride(),
            })
        }
        #[cfg(feature = "zenav1-aom")]
        StripFrameSource::Aom { primary, .. } => {
            let Some(sampling) = to_chroma_subsampling(cfg.chroma_sampling) else {
                return f(SourcePlanes8::Mono16 {
                    y: &primary.y,
                    y_stride: cfg.buffer_width,
                });
            };
            f(SourcePlanes8::Yuv16 {
                sampling,
                y: &primary.y,
                y_stride: cfg.buffer_width,
                u: &primary.u,
                u_stride: primary.width_uv,
                v: &primary.v,
                v_stride: primary.width_uv,
            })
        }
    }
}

#[inline(never)]
fn with_planes_16(
    source: &StripFrameSource,
    cfg: StripConfig,
    f: &mut dyn FnMut(SourcePlanes16<'_>) -> Result<()>,
) -> Result<()> {
    match source {
        StripFrameSource::Rav1d { primary, .. } => {
            let Planes::Depth16(planes) = primary.planes() else {
                return Err(at!(Error::Decode {
                    code: -1,
                    msg: "Expected 16-bit planes",
                }));
            };
            let y_view = planes.y();
            let Some(sampling) = to_chroma_subsampling(cfg.chroma_sampling) else {
                return f(SourcePlanes16::Mono {
                    y: y_view.as_slice(),
                    y_stride: y_view.stride(),
                });
            };
            let u_view = planes
                .u()
                .ok_or_else(|| at!(Error::Malformed("Missing U plane")))?;
            let v_view = planes
                .v()
                .ok_or_else(|| at!(Error::Malformed("Missing V plane")))?;
            f(SourcePlanes16::Yuv {
                sampling,
                y: y_view.as_slice(),
                y_stride: y_view.stride(),
                u: u_view.as_slice(),
                u_stride: u_view.stride(),
                v: v_view.as_slice(),
                v_stride: v_view.stride(),
            })
        }
        #[cfg(feature = "zenav1-aom")]
        StripFrameSource::Aom { primary, .. } => {
            let Some(sampling) = to_chroma_subsampling(cfg.chroma_sampling) else {
                return f(SourcePlanes16::Mono {
                    y: &primary.y,
                    y_stride: cfg.buffer_width,
                });
            };
            f(SourcePlanes16::Yuv {
                sampling,
                y: &primary.y,
                y_stride: cfg.buffer_width,
                u: &primary.u,
                u_stride: primary.width_uv,
                v: &primary.v,
                v_stride: primary.width_uv,
            })
        }
    }
}

/// Dedicated monochrome 8-bit → `Gray<u8>` path so `Gray<u8>` never instantiates
/// the full 4:2:0/4:2:2/4:4:4 YUV→RGB converter.
#[inline(never)]
fn mono8_to_gray8(
    source: &StripFrameSource,
    cfg: StripConfig,
    y_start: usize,
    strip_height: usize,
    out: &mut [Gray<u8>],
) -> Result<()> {
    with_planes_8(source, cfg, &mut |planes| {
        match planes {
            SourcePlanes8::Mono8 { y, y_stride } | SourcePlanes8::Yuv8 { y, y_stride, .. } => {
                yuv_convert::yuv400_to_rgbx_strip::<u8, Gray<u8>>(
                    y,
                    y_stride,
                    cfg.buffer_width,
                    y_start,
                    strip_height,
                    cfg.yuv_range,
                    8,
                    out,
                );
            }
            #[cfg(feature = "zenav1-aom")]
            SourcePlanes8::Mono16 { y, y_stride } | SourcePlanes8::Yuv16 { y, y_stride, .. } => {
                yuv_convert::yuv400_to_rgbx_strip::<u16, Gray<u8>>(
                    y,
                    y_stride,
                    cfg.buffer_width,
                    y_start,
                    strip_height,
                    cfg.yuv_range,
                    8,
                    out,
                );
            }
        }
        Ok(())
    })
}

/// Dedicated monochrome 10/12-bit → `Gray<u16>` path so `Gray<u16>` never
/// instantiates the full 4:2:0/4:2:2/4:4:4 YUV→RGB converter.
#[inline(never)]
fn mono16_to_gray16(
    source: &StripFrameSource,
    cfg: StripConfig,
    y_start: usize,
    strip_height: usize,
    out: &mut [Gray<u16>],
) -> Result<()> {
    with_planes_16(source, cfg, &mut |planes| {
        let (y, y_stride) = match planes {
            SourcePlanes16::Mono { y, y_stride } | SourcePlanes16::Yuv { y, y_stride, .. } => {
                (y, y_stride)
            }
        };
        yuv_convert::yuv400_to_rgbx_strip::<u16, Gray<u16>>(
            y,
            y_stride,
            cfg.buffer_width,
            y_start,
            strip_height,
            cfg.yuv_range,
            cfg.bit_depth,
            out,
        );
        Ok(())
    })
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn gbr8_identity_to_pixels<P: yuv_convert::StripPixel>(
    y: &[u8],
    y_stride: usize,
    u: &[u8],
    u_stride: usize,
    v: &[u8],
    v_stride: usize,
    w: usize,
    y_start: usize,
    strip_height: usize,
    limited: bool,
    out: &mut [P],
) {
    for row in 0..strip_height {
        let sy = y_start + row;
        let g_row = &y[sy * y_stride..][..w];
        let b_row = &u[sy * u_stride..][..w];
        let r_row = &v[sy * v_stride..][..w];
        let out_row = &mut out[row * w..][..w];
        for x in 0..w {
            out_row[x] = P::from_rgb16(
                expand_identity_8(u16::from(r_row[x]), limited),
                expand_identity_8(u16::from(g_row[x]), limited),
                expand_identity_8(u16::from(b_row[x]), limited),
                255,
            );
        }
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn gbr16_identity_to_pixels<P: yuv_convert::StripPixel>(
    y: &[u16],
    y_stride: usize,
    u: &[u16],
    u_stride: usize,
    v: &[u16],
    v_stride: usize,
    w: usize,
    y_start: usize,
    strip_height: usize,
    bit_depth: u8,
    limited: bool,
    out: &mut [P],
) {
    let max = ((1u32 << bit_depth) - 1) as u16;
    for row in 0..strip_height {
        let sy = y_start + row;
        let g_row = &y[sy * y_stride..][..w];
        let b_row = &u[sy * u_stride..][..w];
        let r_row = &v[sy * v_stride..][..w];
        let out_row = &mut out[row * w..][..w];
        if bit_depth == 8 {
            for x in 0..w {
                out_row[x] = P::from_rgb16(
                    expand_identity_8(r_row[x], limited) & 0xFF,
                    expand_identity_8(g_row[x], limited) & 0xFF,
                    expand_identity_8(b_row[x], limited) & 0xFF,
                    255,
                );
            }
        } else {
            for x in 0..w {
                out_row[x] = P::from_rgb16(
                    expand_identity_16(r_row[x], bit_depth, limited),
                    expand_identity_16(g_row[x], bit_depth, limited),
                    expand_identity_16(b_row[x], bit_depth, limited),
                    max,
                );
            }
        }
    }
}

fn yuv8_to_pixels<P: yuv_convert::StripPixel>(
    source: &StripFrameSource,
    cfg: StripConfig,
    scratch: &mut yuv_convert::YuvScratch,
    y_start: usize,
    strip_height: usize,
    out: &mut [P],
) -> Result<()> {
    let limited = matches!(cfg.yuv_range, YuvRange::Limited);
    with_planes_8(source, cfg, &mut |planes| {
        match planes {
            SourcePlanes8::Mono8 { y, y_stride } => {
                yuv_convert::yuv400_to_rgbx_strip::<u8, P>(
                    y,
                    y_stride,
                    cfg.buffer_width,
                    y_start,
                    strip_height,
                    cfg.yuv_range,
                    8,
                    out,
                );
            }
            SourcePlanes8::Yuv8 {
                sampling,
                y,
                y_stride,
                u,
                u_stride,
                v,
                v_stride,
            } => {
                if cfg.is_identity {
                    gbr8_identity_to_pixels(
                        y,
                        y_stride,
                        u,
                        u_stride,
                        v,
                        v_stride,
                        cfg.buffer_width,
                        y_start,
                        strip_height,
                        limited,
                        out,
                    );
                    return Ok(());
                }
                if !matches!(sampling, ChromaSubsampling::Cs444) {
                    scratch.try_prepare(cfg.buffer_width, 8, cfg.alloc_pref)?;
                }
                yuv_convert::yuv8_to_rgbx_strip_with_scratch::<P>(
                    sampling,
                    y,
                    y_stride,
                    u,
                    u_stride,
                    v,
                    v_stride,
                    cfg.buffer_width,
                    cfg.buffer_height,
                    y_start,
                    strip_height,
                    cfg.yuv_range,
                    cfg.yuv_matrix,
                    out,
                    scratch,
                );
            }
            #[cfg(feature = "zenav1-aom")]
            SourcePlanes8::Mono16 { y, y_stride } => {
                yuv_convert::yuv400_to_rgbx_strip::<u16, P>(
                    y,
                    y_stride,
                    cfg.buffer_width,
                    y_start,
                    strip_height,
                    cfg.yuv_range,
                    8,
                    out,
                );
            }
            #[cfg(feature = "zenav1-aom")]
            SourcePlanes8::Yuv16 {
                sampling,
                y,
                y_stride,
                u,
                u_stride,
                v,
                v_stride,
            } => {
                if cfg.is_identity {
                    gbr16_identity_to_pixels(
                        y,
                        y_stride,
                        u,
                        u_stride,
                        v,
                        v_stride,
                        cfg.buffer_width,
                        y_start,
                        strip_height,
                        8,
                        limited,
                        out,
                    );
                    return Ok(());
                }
                if !matches!(sampling, ChromaSubsampling::Cs444) {
                    scratch.try_prepare(cfg.buffer_width, 8, cfg.alloc_pref)?;
                }
                yuv_convert::yuv16_to_rgbx_strip_with_scratch::<P>(
                    sampling,
                    y,
                    y_stride,
                    u,
                    u_stride,
                    v,
                    v_stride,
                    cfg.buffer_width,
                    cfg.buffer_height,
                    y_start,
                    strip_height,
                    cfg.yuv_range,
                    cfg.yuv_matrix,
                    8,
                    out,
                    scratch,
                );
            }
        }
        Ok(())
    })
}

fn yuv16_to_pixels<P: yuv_convert::StripPixel>(
    source: &StripFrameSource,
    cfg: StripConfig,
    scratch: &mut yuv_convert::YuvScratch,
    y_start: usize,
    strip_height: usize,
    out: &mut [P],
) -> Result<()> {
    let limited = matches!(cfg.yuv_range, YuvRange::Limited);
    with_planes_16(source, cfg, &mut |planes| {
        match planes {
            SourcePlanes16::Mono { y, y_stride } => {
                yuv_convert::yuv400_to_rgbx_strip::<u16, P>(
                    y,
                    y_stride,
                    cfg.buffer_width,
                    y_start,
                    strip_height,
                    cfg.yuv_range,
                    cfg.bit_depth,
                    out,
                );
            }
            SourcePlanes16::Yuv {
                sampling,
                y,
                y_stride,
                u,
                u_stride,
                v,
                v_stride,
            } => {
                if cfg.is_identity {
                    gbr16_identity_to_pixels(
                        y,
                        y_stride,
                        u,
                        u_stride,
                        v,
                        v_stride,
                        cfg.buffer_width,
                        y_start,
                        strip_height,
                        cfg.bit_depth,
                        limited,
                        out,
                    );
                    return Ok(());
                }
                if !matches!(sampling, ChromaSubsampling::Cs444) {
                    scratch.try_prepare(cfg.buffer_width, cfg.bit_depth, cfg.alloc_pref)?;
                }
                yuv_convert::yuv16_to_rgbx_strip_with_scratch::<P>(
                    sampling,
                    y,
                    y_stride,
                    u,
                    u_stride,
                    v,
                    v_stride,
                    cfg.buffer_width,
                    cfg.buffer_height,
                    y_start,
                    strip_height,
                    cfg.yuv_range,
                    cfg.yuv_matrix,
                    cfg.bit_depth,
                    out,
                    scratch,
                );
            }
        }
        Ok(())
    })
}

fn attach_alpha8_strip(
    source: &StripFrameSource,
    cfg: StripConfig,
    y_start: usize,
    strip_height: usize,
    out_rgba: &mut [Rgba<u8>],
) -> Result<()> {
    let bw = cfg.buffer_width;
    let active_w = cfg.pre_clap_width.min(bw);
    match source {
        StripFrameSource::Rav1d {
            alpha: Some(alpha_frame),
            ..
        } => {
            let Planes::Depth8(alpha_planes) = alpha_frame.planes() else {
                return Err(at!(Error::Decode {
                    code: -1,
                    msg: "Expected 8-bit alpha plane",
                }));
            };
            let alpha_y = alpha_planes.y();
            for row in 0..strip_height {
                let src_y = y_start + row;
                if src_y >= alpha_y.height() || src_y >= cfg.pre_clap_height {
                    break;
                }
                let alpha_row = &alpha_y.row(src_y)[..active_w.min(alpha_y.width())];
                let out_row = &mut out_rgba[row * bw..][..alpha_row.len()];
                for (px, &a) in out_row.iter_mut().zip(alpha_row.iter()) {
                    px.a = match cfg.alpha_range {
                        ColorRange::Full => a,
                        ColorRange::Limited => limited_to_full_8(a),
                    };
                }
                if cfg.premultiplied {
                    unpremultiply8(out_row);
                }
            }
            Ok(())
        }
        #[cfg(feature = "zenav1-aom")]
        StripFrameSource::Aom {
            alpha: Some(alpha_frame),
            ..
        } => {
            for row in 0..strip_height {
                let src_y = y_start + row;
                if src_y >= alpha_frame.height || src_y >= cfg.pre_clap_height {
                    break;
                }
                let alpha_row =
                    &alpha_frame.y[src_y * alpha_frame.width..][..active_w.min(alpha_frame.width)];
                let out_row = &mut out_rgba[row * bw..][..alpha_row.len()];
                for (px, &a16) in out_row.iter_mut().zip(alpha_row.iter()) {
                    let a = a16 as u8;
                    px.a = match cfg.alpha_range {
                        ColorRange::Full => a,
                        ColorRange::Limited => limited_to_full_8(a),
                    };
                }
                if cfg.premultiplied {
                    unpremultiply8(out_row);
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn attach_alpha16_strip(
    source: &StripFrameSource,
    cfg: StripConfig,
    y_start: usize,
    strip_height: usize,
    out_rgba: &mut [Rgba<u16>],
) -> Result<()> {
    let bw = cfg.buffer_width;
    let active_w = cfg.pre_clap_width.min(bw);
    let alpha_bd = cfg.alpha_bit_depth;
    let map = full_range_code_map(alpha_bd, 16);
    let max = u16::MAX >> (16 - alpha_bd);
    let write_row = |out_row: &mut [Rgba<u16>], alpha_row: &[u16]| {
        for (px, &y) in out_row.iter_mut().zip(alpha_row.iter()) {
            let a = match cfg.alpha_range {
                ColorRange::Full => y,
                ColorRange::Limited => limited_to_full_16(y, alpha_bd),
            };
            px.a = map.map_code(a.min(max));
        }
        if cfg.premultiplied {
            unpremultiply16(out_row);
        }
    };

    match source {
        StripFrameSource::Rav1d {
            alpha: Some(alpha_frame),
            ..
        } => {
            let Planes::Depth16(alpha_planes) = alpha_frame.planes() else {
                return Err(at!(Error::Decode {
                    code: -1,
                    msg: "Expected 16-bit alpha plane",
                }));
            };
            let alpha_y = alpha_planes.y();
            for row in 0..strip_height {
                let src_y = y_start + row;
                if src_y >= alpha_y.height() || src_y >= cfg.pre_clap_height {
                    break;
                }
                let alpha_row = &alpha_y.row(src_y)[..active_w.min(alpha_y.width())];
                let out_row = &mut out_rgba[row * bw..][..alpha_row.len()];
                write_row(out_row, alpha_row);
            }
            Ok(())
        }
        #[cfg(feature = "zenav1-aom")]
        StripFrameSource::Aom {
            alpha: Some(alpha_frame),
            ..
        } => {
            for row in 0..strip_height {
                let src_y = y_start + row;
                if src_y >= alpha_frame.height || src_y >= cfg.pre_clap_height {
                    break;
                }
                let alpha_row =
                    &alpha_frame.y[src_y * alpha_frame.width..][..active_w.min(alpha_frame.width)];
                let out_row = &mut out_rgba[row * bw..][..alpha_row.len()];
                write_row(out_row, alpha_row);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yuv_convert::{YuvMatrix, YuvRange};
    use rgb::RGB8;

    /// Verify that strip conversion produces identical output to full-frame.
    #[test]
    fn strip_matches_full_frame_420() {
        let width = 24;
        let height = 16;
        let chroma_w = width / 2;
        let chroma_h = height / 2;

        let mut y_plane = vec![0u8; width * height];
        let mut u_plane = vec![128u8; chroma_w * chroma_h];
        let mut v_plane = vec![128u8; chroma_w * chroma_h];

        for y in 0..height {
            for x in 0..width {
                y_plane[y * width + x] = ((x * 10 + y * 7) % 256) as u8;
            }
        }
        for y in 0..chroma_h {
            for x in 0..chroma_w {
                u_plane[y * chroma_w + x] = ((x * 13 + y * 11 + 64) % 256) as u8;
                v_plane[y * chroma_w + x] = ((x * 17 + y * 3 + 96) % 256) as u8;
            }
        }

        let full = crate::yuv_convert::yuv420_to_rgb8(
            &y_plane,
            width,
            &u_plane,
            chroma_w,
            &v_plane,
            chroma_w,
            width,
            height,
            YuvRange::Full,
            YuvMatrix::Bt709,
        );

        for strip_h in [2, 4, 6, 8, 16] {
            let mut strip_result = vec![RGB8::default(); width * height];
            let mut y_start = 0;
            while y_start < height {
                let h = strip_h.min(height - y_start);
                let strip_out = &mut strip_result[y_start * width..(y_start + h) * width];
                crate::yuv_convert::yuv420_to_rgb8_strip(
                    &y_plane,
                    width,
                    &u_plane,
                    chroma_w,
                    &v_plane,
                    chroma_w,
                    width,
                    height,
                    y_start,
                    h,
                    YuvRange::Full,
                    YuvMatrix::Bt709,
                    strip_out,
                );
                y_start += h;
            }

            assert_eq!(
                full.buf(),
                strip_result.as_slice(),
                "Strip conversion (h={strip_h}) doesn't match full-frame"
            );
        }
    }

    #[test]
    fn rgba_strip_has_alpha_255() {
        let width = 8;
        let height = 4;
        let y_plane = vec![128u8; width * height];
        let u_plane = vec![128u8; (width / 2) * (height / 2)];
        let v_plane = vec![128u8; (width / 2) * (height / 2)];

        let mut out = vec![
            Rgba {
                r: 0,
                g: 0,
                b: 0,
                a: 0
            };
            width * height
        ];
        crate::yuv_convert::yuv420_to_rgba8_strip(
            &y_plane,
            width,
            &u_plane,
            width / 2,
            &v_plane,
            width / 2,
            width,
            height,
            0,
            height,
            YuvRange::Full,
            YuvMatrix::Bt709,
            &mut out,
        );

        for px in &out {
            assert_eq!(px.a, 255, "Alpha should be 255");
        }
    }
}
