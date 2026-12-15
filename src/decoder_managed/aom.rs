//! The `zenav1-aom`-gated still/grid decode path.
//!
//! Everything in this file is behind `#[cfg(feature = "zenav1-aom")]` via
//! the `mod aom;` declaration in [`super`], so the items themselves carry no
//! feature gates.

use super::cicp_map::{color_fields_from_container, resolved_matrix_from_nclx};
use super::frame_convert::{ContainerProps, FrameConvertOpts, FrameSupplements};
use crate::cicp_resolve::ResolvedMatrix;
use crate::convert::{
    add_alpha8, add_alpha16, downscale_to_8bit, scale_pixels_to_u16, state_widened_depth,
};
use crate::error::{Error, Result};
use crate::image::{
    ChromaSampling, ColorPrimaries, ColorRange, ImageInfo, MatrixCoefficients,
    TransferCharacteristics,
};
use crate::pixel::PixelBufExt as _;
use crate::yuv_convert::{YuvMatrix as OurYuvMatrix, YuvRange as OurYuvRange};
use enough::Stop;
use rgb::{Rgb, Rgba};
use whereat::at;
use zenpixels::PixelBuf;

/// Decode a single AV1 item payload via `zenav1-aom`.
#[allow(dead_code)]
pub(crate) fn decode_item_aom(
    data: &[u8],
    frame_size_limit: u32,
    alloc_pref: crate::alloc_util::AllocPref,
    stop: &(impl Stop + ?Sized),
) -> Result<aom_decode::frame::FrameDecode> {
    decode_item_aom_with_pulse(data, frame_size_limit, alloc_pref, None, stop)
}

/// Decode a single AV1 item payload via `zenav1-aom` with optional `Pulse` progress/cancellation.
pub(crate) fn decode_item_aom_with_pulse(
    data: &[u8],
    frame_size_limit: u32,
    alloc_pref: crate::alloc_util::AllocPref,
    pulse: Option<&dyn zencodec::Pulse>,
    stop: &(impl Stop + ?Sized),
) -> Result<aom_decode::frame::FrameDecode> {
    let config = crate::DecoderConfig {
        frame_size_limit,
        alloc_pref,
        ..crate::DecoderConfig::default()
    };
    let mut aom_config = crate::decode_av1::aom_config_from(&config).with_stop(&stop);
    if let Some(p) = pulse {
        aom_config = aom_config.with_pulse(p);
    }
    aom_decode::frame::decode_frame_obus_with(data, &aom_config)
        .map_err(crate::decode_av1::map_aom_error)
}

/// Build [`ImageInfo`] from a decoded `zenav1-aom` frame plus container properties.
pub(crate) fn build_aom_frame_info(
    fd: &aom_decode::frame::FrameDecode,
    has_alpha: bool,
    props: ContainerProps<'_>,
    sup: FrameSupplements,
) -> Result<ImageInfo> {
    let bit_depth = fd.bit_depth as u8;
    if !matches!(bit_depth, 8 | 10 | 12) {
        return Err(at!(Error::Unsupported(
            "unsupported bit depth (AV1 spec only defines 8/10/12)"
        )));
    }
    let chroma_sampling = if fd.monochrome {
        ChromaSampling::Monochrome
    } else {
        match (fd.subsampling_x, fd.subsampling_y) {
            (0, 0) => ChromaSampling::Cs444,
            (1, 0) => ChromaSampling::Cs422,
            _ => ChromaSampling::Cs420,
        }
    };
    let matrix_coefficients = MatrixCoefficients(u8::try_from(fd.matrix_coefficients).unwrap_or(2));
    let color_range = if fd.full_range {
        ColorRange::Full
    } else {
        ColorRange::Limited
    };
    let (color_primaries, transfer_characteristics, icc_profile) = color_fields_from_container(
        props.nclx,
        props.color,
        ColorPrimaries(u8::try_from(fd.color_primaries).unwrap_or(2)),
        TransferCharacteristics(u8::try_from(fd.transfer_characteristics).unwrap_or(2)),
    );

    Ok(ImageInfo {
        width: fd.width as u32,
        height: fd.height as u32,
        bit_depth,
        has_alpha,
        premultiplied_alpha: props.premultiplied_alpha,
        monochrome: fd.monochrome,
        color_primaries,
        transfer_characteristics,
        matrix_coefficients,
        color_range,
        chroma_sampling,
        icc_profile,
        rotation: props.spatial.rotation,
        mirror: props.spatial.mirror,
        clean_aperture: props.spatial.clean_aperture,
        pixel_aspect_ratio: props.spatial.pixel_aspect_ratio,
        content_light_level: props.content_light_level,
        mastering_display: props.mastering_display,
        exif: sup.exif,
        xmp: sup.xmp,
        gain_map: sup.gain_map,
        depth_map: sup.depth_map,
    })
}

/// Mirror of `convert_rav1d_to_image` over an aom `FrameDecode`: identical CICP
/// precedence (container colr > AV1 bitstream > AVIF defaults; MC + range
/// always from the bitstream), identical `ImageInfo` shape, and the same
/// in-house kernels — driven through the depth-generic u16 entries
/// (`FrameDecode` planes are u16 at every depth; the canonical recipe is
/// depth-parameterized, so d=8 through the u16 kernels is byte-identical
/// to the u8 kernels the rav1d path runs).
pub(crate) fn convert_aom_to_image(
    fd: aom_decode::frame::FrameDecode,
    fd_alpha: Option<aom_decode::frame::FrameDecode>,
    props: ContainerProps<'_>,
    sup: FrameSupplements,
    opts: FrameConvertOpts,
    stop: &(impl Stop + ?Sized),
) -> Result<(PixelBuf, ImageInfo)> {
    let mut info = build_aom_frame_info(&fd, fd_alpha.is_some(), props, sup)?;
    let (width, height) = (fd.width, fd.height);
    let bit_depth = info.bit_depth;
    let has_alpha = info.has_alpha;
    let chroma_sampling = info.chroma_sampling;
    let color_range = info.color_range;
    let (cropped_w, cropped_h, clap_crop) = crate::clap::CleanApertureCrop::resolve_dims(
        info.width,
        info.height,
        info.clean_aperture,
        info.chroma_sampling,
        opts.apply_clean_aperture,
    )?;
    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

    let our_range = match color_range {
        ColorRange::Full => OurYuvRange::Full,
        ColorRange::Limited => OurYuvRange::Limited,
    };
    let wide_out = bit_depth > 8;
    let mut image = if fd.monochrome {
        aom_mono_to_buffer(&fd, our_range, bit_depth, wide_out, has_alpha, opts)?
    } else {
        let resolved =
            resolved_matrix_from_nclx(info.matrix_coefficients, info.color_primaries, props.nclx)?;
        match resolved {
            ResolvedMatrix::Identity if chroma_sampling == ChromaSampling::Cs444 => {
                aom_identity_to_buffer(
                    &fd,
                    our_range,
                    bit_depth,
                    wide_out,
                    has_alpha,
                    opts.alloc_pref,
                )?
            }
            ResolvedMatrix::Identity => {
                return Err(at!(Error::Unsupported(
                    "matrix_coefficients=0 (identity/GBR) requires 4:4:4 chroma; \
                     subsampled identity has no defined reconstruction"
                )));
            }
            _ => {
                let matrix = resolved
                    .to_our()
                    .expect("identity guarded before planar conversion");
                let sampling = match chroma_sampling {
                    ChromaSampling::Cs444 => crate::yuv_convert::ChromaSubsampling::Cs444,
                    ChromaSampling::Cs422 => crate::yuv_convert::ChromaSubsampling::Cs422,
                    _ => crate::yuv_convert::ChromaSubsampling::Cs420,
                };
                aom_planar_to_buffer(
                    &fd,
                    sampling,
                    our_range,
                    matrix,
                    bit_depth,
                    wide_out,
                    has_alpha,
                    opts.alloc_pref,
                )?
            }
        }
    };
    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

    // Scale native-depth values (0..2^bd-1) to full u16 — same order as
    // the rav1d path: before alpha attachment so unpremultiply runs on
    // the correct 16-bit range.
    if wide_out {
        scale_pixels_to_u16(&mut image, bit_depth);
    }

    // Widened color stays on its code grid unless it gets unpremultiplied.
    let mut widened_alpha_bits = Some(bit_depth);

    if let Some(af) = fd_alpha {
        if af.width != width || af.height != height {
            return Err(at!(Error::Unsupported(
                "alpha item dimensions do not match the primary item"
            )));
        }
        let alpha_range = if af.full_range {
            ColorRange::Full
        } else {
            ColorRange::Limited
        };
        let premul = props.premultiplied_alpha;
        widened_alpha_bits = (!premul).then_some(af.bit_depth as u8);
        if wide_out {
            add_alpha16(
                &mut image,
                af.y.chunks(af.width),
                width,
                height,
                alpha_range,
                af.bit_depth as u8,
                premul,
            )?;
        } else {
            // Narrow the u16-carried 8-bit alpha samples to the u8 rows
            // `add_alpha8` consumes (exact: bd8 samples are <= 255).
            let a8: Vec<u8> = af.y.iter().map(|&s| s as u8).collect();
            add_alpha8(
                &mut image,
                a8.chunks(af.width),
                width,
                height,
                alpha_range,
                premul,
            )?;
        }
    }

    if let Some(crop) = clap_crop {
        image = crop.apply(image, opts.alloc_pref, stop)?;
        info.width = cropped_w;
        info.height = cropped_h;
    }

    if opts.prefer_8bit && bit_depth > 8 {
        image = downscale_to_8bit(image);
    } else if wide_out
        && bit_depth < 16
        && let Some(alpha_bits) = widened_alpha_bits
    {
        state_widened_depth(&mut image, bit_depth, alpha_bits);
    }
    let descriptor = crate::convert::descriptor_with_cicp(image.format(), &info);
    Ok((image.retag(descriptor), info))
}

fn aom_mono_to_buffer(
    fd: &aom_decode::frame::FrameDecode,
    range: OurYuvRange,
    bit_depth: u8,
    wide_out: bool,
    has_alpha: bool,
    opts: FrameConvertOpts,
) -> Result<PixelBuf> {
    let (w, h) = (fd.width, fd.height);
    let px = w.checked_mul(h).ok_or_else(|| at!(Error::OutOfMemory))?;
    macro_rules! mono {
        ($pix:ty) => {{
            let mut out = crate::alloc_util::alloc_zeroed::<$pix>(opts.alloc_pref, true, px)?;
            crate::yuv_convert::yuv400_to_rgbx_strip::<u16, $pix>(
                &fd.y, w, w, 0, h, range, bit_depth, &mut out,
            );
            crate::pixel::from_pixels(out, w as u32, h as u32).map_err(|_| at!(Error::OutOfMemory))
        }};
    }
    match (wide_out, opts.native_gray && !has_alpha, has_alpha) {
        (false, true, _) => mono!(rgb::Gray<u8>),
        (true, true, _) => mono!(rgb::Gray<u16>),
        (false, _, true) => mono!(Rgba<u8>),
        (false, _, false) => mono!(Rgb<u8>),
        (true, _, true) => mono!(rgb::Rgba<u16>),
        (true, _, false) => mono!(rgb::Rgb<u16>),
    }
}

/// Identity (MC=0, 4:4:4) reorder for the aom path: planes are (G,B,R);
/// limited range expands to full, exactly like `convert_8bit_identity` /
/// `convert_16bit_identity` on the rav1d path.
fn aom_identity_to_buffer(
    fd: &aom_decode::frame::FrameDecode,
    range: OurYuvRange,
    bit_depth: u8,
    wide_out: bool,
    has_alpha: bool,
    alloc_pref: crate::alloc_util::AllocPref,
) -> Result<PixelBuf> {
    let (w, h) = (fd.width, fd.height);
    let px = w.checked_mul(h).ok_or_else(|| at!(Error::OutOfMemory))?;
    let limited = matches!(range, OurYuvRange::Limited);
    let max = (1u32 << bit_depth) - 1;
    let smin = 16u32 << (bit_depth - 8);
    let span = 219u32 << (bit_depth - 8);
    let expand = |v: u16| -> u16 {
        if limited {
            let c = (v as u32).saturating_sub(smin).min(span);
            ((c * max + span / 2) / span) as u16
        } else {
            v
        }
    };
    // Alpha attachment needs RGBA storage for identity just as for YUV.
    macro_rules! reorder {
        ($sample:ty, $pixel:ty, $make:expr) => {{
            let mut out = crate::alloc_util::vec_with_capacity(alloc_pref, true, px)?;
            for i in 0..px {
                let make: fn($sample, $sample, $sample) -> $pixel = $make;
                out.push(make(
                    expand(fd.v[i]) as $sample,
                    expand(fd.y[i]) as $sample,
                    expand(fd.u[i]) as $sample,
                ));
            }
            crate::pixel::from_pixels(out, w as u32, h as u32).map_err(|_| at!(Error::OutOfMemory))
        }};
    }
    match (wide_out, has_alpha) {
        (true, true) => reorder!(u16, rgb::Rgba<u16>, |r, g, b| rgb::Rgba::new(r, g, b, 0)),
        (true, false) => reorder!(u16, Rgb<u16>, Rgb::new),
        (false, true) => reorder!(u8, rgb::Rgba<u8>, |r, g, b| rgb::Rgba::new(r, g, b, 0)),
        (false, false) => reorder!(u8, Rgb<u8>, Rgb::new),
    }
}

/// Planar YUV -> RGB(A) for the aom path via the depth-generic u16 kernel
/// entries (same canonical recipe as the rav1d path's kernels).
#[expect(clippy::too_many_arguments, reason = "internal conversion helper")]
fn aom_planar_to_buffer(
    fd: &aom_decode::frame::FrameDecode,
    sampling: crate::yuv_convert::ChromaSubsampling,
    range: OurYuvRange,
    matrix: OurYuvMatrix,
    bit_depth: u8,
    wide_out: bool,
    has_alpha: bool,
    alloc_pref: crate::alloc_util::AllocPref,
) -> Result<PixelBuf> {
    let (w, h) = (fd.width, fd.height);
    let px = w.checked_mul(h).ok_or_else(|| at!(Error::OutOfMemory))?;
    macro_rules! planar {
        ($pix:ty) => {{
            let mut out = crate::alloc_util::alloc_zeroed::<$pix>(alloc_pref, true, px)?;
            crate::yuv_convert::yuv16_to_rgbx_strip::<$pix>(
                sampling,
                &fd.y,
                w,
                &fd.u,
                fd.width_uv,
                &fd.v,
                fd.width_uv,
                w,
                h,
                0,
                h,
                range,
                matrix,
                bit_depth,
                &mut out,
            );
            crate::pixel::from_pixels(out, w as u32, h as u32).map_err(|_| at!(Error::OutOfMemory))
        }};
    }
    match (wide_out, has_alpha) {
        (false, false) => planar!(Rgb<u8>),
        (false, true) => planar!(Rgba<u8>),
        (true, false) => planar!(rgb::Rgb<u16>),
        (true, true) => planar!(rgb::Rgba<u16>),
    }
}
