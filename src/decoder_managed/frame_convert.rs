//! Decoded-frame -> pixel-buffer driver.
//!
//! [`ManagedAvifDecoder::convert_to_image`] is the one place a rav1d `Frame`
//! (plus an optional alpha frame) becomes a [`PixelBuf`]: it applies the
//! CICP precedence, builds the [`ImageInfo`], dispatches by depth / sampling
//! / matrix into the [`super::plane_convert`] kernels, then crops, rescales
//! and attaches alpha.

use super::ManagedAvifDecoder;
use super::cicp_map::{
    color_fields_from_container, convert_chroma_sampling, convert_color_range,
    resolved_matrix_from_nclx, to_our_yuv_range,
};
use super::metadata::MetadataSource;
use super::plane_convert::{
    ConvertCtx, convert_8bit_identity, convert_8bit_monochrome, convert_8bit_monochrome_gray,
    convert_8bit_planar, convert_16bit_identity, convert_16bit_monochrome,
    convert_16bit_monochrome_gray, convert_16bit_planar,
};
use crate::cicp_resolve::ResolvedMatrix;
use crate::convert::{
    add_alpha8, add_alpha16, downscale_to_8bit, scale_pixels_to_u16, state_widened_depth,
};
use crate::error::{Error, Result};
use crate::image::{AvifDepthMap, AvifGainMap, ChromaSampling, ImageInfo};
use crate::pixel::PixelBufExt as _;
use enough::Stop;
use rav1d_safe::{Frame, PixelLayout, Planes};
use whereat::at;
use zenpixels::PixelBuf;

/// Container-level color & spatial properties needed to build [`ImageInfo`]
/// and drive color conversion for an AV1 frame.
#[derive(Clone, Copy)]
pub(crate) struct ContainerProps<'a> {
    pub(crate) nclx: Option<&'a zenavif_parse::ColorInformation>,
    pub(crate) color: Option<&'a zenavif_parse::ColorInformation>,
    pub(crate) premultiplied_alpha: bool,
    pub(crate) spatial: crate::AnimationSpatialMetadata,
    pub(crate) content_light_level: Option<zenavif_parse::ContentLightLevel>,
    pub(crate) mastering_display: Option<zenavif_parse::MasteringDisplayColourVolume>,
}

impl<'a> ContainerProps<'a> {
    pub(crate) fn from_parser(
        parser: &'a zenavif_parse::AvifParser<'_>,
        source: MetadataSource,
    ) -> Self {
        let (nclx, color, premultiplied_alpha, spatial) = match source {
            MetadataSource::Primary => (
                parser.nclx_color_info(),
                parser.color_info(),
                parser.premultiplied_alpha(),
                crate::AnimationSpatialMetadata {
                    rotation: parser.rotation().copied(),
                    mirror: parser.mirror().copied(),
                    clean_aperture: parser.clean_aperture().copied(),
                    pixel_aspect_ratio: parser.pixel_aspect_ratio().copied(),
                },
            ),
            MetadataSource::Animation => (
                parser.animation_nclx_color_info(),
                parser.animation_color_info(),
                parser.animation_premultiplied_alpha().unwrap_or(false),
                parser
                    .animation_info()
                    .map(|a| a.spatial)
                    .unwrap_or_default(),
            ),
        };
        Self {
            nclx,
            color,
            premultiplied_alpha,
            spatial,
            content_light_level: parser.content_light_level().copied(),
            mastering_display: parser.mastering_display().copied(),
        }
    }

    pub(crate) fn from_sparse(meta: &'a zenavif_parse::SparseAvifMeta) -> Self {
        Self {
            nclx: meta.nclx_color_info(),
            color: meta.color_info(),
            premultiplied_alpha: meta.premultiplied_alpha(),
            spatial: crate::AnimationSpatialMetadata {
                rotation: meta.rotation().copied(),
                mirror: meta.mirror().copied(),
                clean_aperture: meta.clean_aperture().copied(),
                pixel_aspect_ratio: meta.pixel_aspect_ratio().copied(),
            },
            content_light_level: meta.content_light_level().copied(),
            mastering_display: meta.mastering_display().copied(),
        }
    }

    pub(crate) fn from_overlay_layer(
        layer: &'a zenavif_parse::OverlayLayerRef<'_, '_>,
        fallback: Self,
    ) -> Self {
        Self {
            nclx: layer.nclx_color_info().or(fallback.nclx),
            color: layer.color_info().or(fallback.color),
            premultiplied_alpha: layer.premultiplied_alpha(),
            spatial: crate::AnimationSpatialMetadata {
                rotation: layer.rotation().copied(),
                mirror: layer.mirror().copied(),
                clean_aperture: layer.clean_aperture().copied(),
                pixel_aspect_ratio: fallback.spatial.pixel_aspect_ratio,
            },
            content_light_level: fallback.content_light_level,
            mastering_display: fallback.mastering_display,
        }
    }

    pub(crate) fn from_sparse_overlay_layer(
        layer: &'a zenavif_parse::SparseOverlayLayer,
        fallback: Self,
    ) -> Self {
        Self {
            nclx: layer.nclx_color_info().or(fallback.nclx),
            color: layer.color_info().or(fallback.color),
            premultiplied_alpha: layer.premultiplied_alpha(),
            spatial: crate::AnimationSpatialMetadata {
                rotation: layer.rotation().copied(),
                mirror: layer.mirror().copied(),
                clean_aperture: layer.clean_aperture().copied(),
                pixel_aspect_ratio: fallback.spatial.pixel_aspect_ratio,
            },
            content_light_level: fallback.content_light_level,
            mastering_display: fallback.mastering_display,
        }
    }
}

/// Optional auxiliary payloads attached onto [`ImageInfo`].
#[derive(Default)]
pub(crate) struct FrameSupplements {
    pub(crate) exif: Option<Vec<u8>>,
    pub(crate) xmp: Option<Vec<u8>>,
    pub(crate) gain_map: Option<AvifGainMap>,
    pub(crate) depth_map: Option<AvifDepthMap>,
}

/// Conversion options shared across managed and sans-I/O frame conversion.
#[derive(Clone, Copy)]
pub(crate) struct FrameConvertOpts {
    pub(crate) prefer_8bit: bool,
    pub(crate) native_gray: bool,
    pub(crate) apply_clean_aperture: bool,
    pub(crate) alloc_pref: crate::alloc_util::AllocPref,
}

impl ManagedAvifDecoder {
    pub(super) fn convert_to_image_from(
        &self,
        primary: Frame,
        alpha: Option<Frame>,
        source: MetadataSource,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(PixelBuf, ImageInfo)> {
        let props = ContainerProps::from_parser(&self.parser, source);
        let sup = FrameSupplements {
            exif: self.exif_for(source),
            xmp: self.xmp_for(source)?,
            gain_map: self.extract_gain_map(),
            depth_map: self.extract_depth_map(),
        };
        let mut opts = self.convert_opts();
        if matches!(source, MetadataSource::Animation) {
            opts.apply_clean_aperture = false;
        }
        convert_rav1d_to_image(primary, alpha, props, sup, opts, stop)
    }
}

/// Crop an image to the specified dimensions.
pub(crate) fn crop_image(
    image: PixelBuf,
    width: usize,
    height: usize,
    alloc_pref: crate::alloc_util::AllocPref,
) -> Result<PixelBuf> {
    let descriptor = image.format().clone();
    let bpp = descriptor.layout().bytes_per_pixel();
    let src_w = image.width() as usize;
    let src_h = image.height() as usize;
    let copy_w = width.min(src_w);
    let copy_bytes = copy_w * bpp;

    let alloc_size = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(bpp))
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    // Full crop destination, sized from the display dimensions → fallible
    // by default.
    let mut data = crate::alloc_util::alloc_zeroed::<u8>(alloc_pref, true, alloc_size)?;
    let src = image.as_view();
    for y in 0..height.min(src_h) {
        let src_row = src.row(y as u32);
        let dst_start = y * width * bpp;
        data[dst_start..dst_start + copy_bytes].copy_from_slice(&src_row[..copy_bytes]);
    }

    PixelBuf::from_bytes(data, width as u32, height as u32, descriptor).map_err(|_| {
        at!(Error::Decode {
            code: -1,
            msg: "failed to create cropped buffer",
        })
    })
}

/// Reject an alpha frame whose coded dims differ from the primary's
/// display dims (either direction — a shorter alpha would silently leave
/// bottom rows opaque, a taller one hides coded data).
pub(crate) fn check_rav1d_alpha_dims(
    alpha_frame: &Frame,
    display_width: usize,
    display_height: usize,
) -> Result<()> {
    if alpha_frame.width() as usize != display_width
        || alpha_frame.height() as usize != display_height
    {
        return Err(at!(Error::Malformed(
            "alpha item dimensions do not match the primary item"
        )));
    }
    Ok(())
}

/// Build [`ImageInfo`] from a decoded rav1d frame plus container properties.
pub(crate) fn build_rav1d_frame_info(
    primary: &Frame,
    has_alpha: bool,
    props: ContainerProps<'_>,
    sup: FrameSupplements,
) -> ImageInfo {
    let raw = primary.raw_color_info();
    let matrix_coefficients = crate::image::MatrixCoefficients(raw.matrix_coefficients);
    let color_range = if raw.full_range {
        crate::image::ColorRange::Full
    } else {
        crate::image::ColorRange::Limited
    };
    let (color_primaries, transfer_characteristics, icc_profile) = color_fields_from_container(
        props.nclx,
        props.color,
        crate::image::ColorPrimaries(raw.primaries),
        crate::image::TransferCharacteristics(raw.transfer_characteristics),
    );
    let layout = primary.pixel_layout();
    ImageInfo {
        width: primary.width(),
        height: primary.height(),
        bit_depth: primary.bit_depth(),
        has_alpha,
        premultiplied_alpha: props.premultiplied_alpha,
        monochrome: matches!(layout, PixelLayout::I400),
        color_primaries,
        transfer_characteristics,
        matrix_coefficients,
        color_range,
        chroma_sampling: convert_chroma_sampling(layout),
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
    }
}

/// Convert a decoded rav1d primary (+ optional alpha) frame to a [`PixelBuf`].
pub(crate) fn convert_rav1d_to_image(
    primary: Frame,
    alpha: Option<Frame>,
    props: ContainerProps<'_>,
    sup: FrameSupplements,
    opts: FrameConvertOpts,
    stop: &(impl Stop + ?Sized),
) -> Result<(PixelBuf, ImageInfo)> {
    let mut info = build_rav1d_frame_info(&primary, alpha.is_some(), props, sup);
    let bit_depth = info.bit_depth;
    let (cropped_w, cropped_h, clap_crop) = crate::clap::CleanApertureCrop::resolve_dims(
        info.width,
        info.height,
        info.clean_aperture,
        info.chroma_sampling,
        opts.apply_clean_aperture,
    )?;

    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

    let resolved = if info.chroma_sampling == ChromaSampling::Monochrome {
        None
    } else {
        Some(resolved_matrix_from_nclx(
            info.matrix_coefficients,
            info.color_primaries,
            props.nclx,
        )?)
    };
    let mut pixels = match bit_depth {
        8 => convert_8bit(primary, alpha, &info, resolved, opts, stop),
        10 | 12 => convert_16bit(primary, alpha, &info, resolved, opts, stop),
        _ => Err(at!(Error::Unsupported(
            "unsupported bit depth (AV1 spec only defines 8/10/12)"
        ))),
    }?;

    if let Some(crop) = clap_crop {
        pixels = crop.apply(pixels, opts.alloc_pref, stop)?;
        info.width = cropped_w;
        info.height = cropped_h;
    }

    if opts.prefer_8bit && bit_depth > 8 {
        pixels = downscale_to_8bit(pixels);
    }

    // Alpha attachment and depth conversion can allocate a fresh typed
    // buffer. Describe the resulting samples after all such conversions.
    let descriptor = crate::convert::descriptor_with_cicp(pixels.format(), &info);
    Ok((pixels.retag(descriptor), info))
}

/// Convert 8-bit frame to RGB using yuv crate bulk conversion (zero-copy)
fn convert_8bit(
    primary: Frame,
    alpha: Option<Frame>,
    info: &ImageInfo,
    resolved: Option<ResolvedMatrix>,
    opts: FrameConvertOpts,
    stop: &(impl Stop + ?Sized),
) -> Result<PixelBuf> {
    let Planes::Depth8(planes) = primary.planes() else {
        return Err(at!(Error::Decode {
            code: -1,
            msg: "frame reports 8-bit depth but the decoder produced 16-bit planes; \
                   bit depth is inconsistent between the sequence header and the frame",
        }));
    };

    // Use buffer dimensions for YUV conversion (actual buffer size)
    // Then crop to displayed dimensions if needed
    let buffer_width = planes.y().width();
    let buffer_height = planes.y().height();
    let display_width = info.width as usize;
    let display_height = info.height as usize;
    let needs_crop = buffer_width != display_width || buffer_height != display_height;
    let has_alpha = alpha.is_some();
    let yuv_range = to_our_yuv_range(info.color_range);
    let buffer_pixel_count = buffer_width
        .checked_mul(buffer_height)
        .ok_or_else(|| at!(Error::OutOfMemory))?;

    let ctx = ConvertCtx {
        buffer_width,
        buffer_height,
        buffer_pixel_count,
        has_alpha,
        yuv_range,
        alloc_pref: opts.alloc_pref,
    };
    let mut image = match (info.chroma_sampling, resolved) {
        (ChromaSampling::Monochrome, _) if opts.native_gray && !ctx.has_alpha => {
            convert_8bit_monochrome_gray(&planes, ctx)?
        }
        (ChromaSampling::Monochrome, _) => convert_8bit_monochrome(&planes, ctx)?,
        (ChromaSampling::Cs444, Some(ResolvedMatrix::Identity)) => {
            convert_8bit_identity(&planes, ctx)?
        }
        (_, Some(ResolvedMatrix::Identity)) => {
            return Err(at!(Error::Unsupported(
                "matrix_coefficients=0 (identity/GBR) requires 4:4:4 chroma; \
                 subsampled identity has no defined reconstruction"
            )));
        }
        (sampling, Some(resolved)) => convert_8bit_planar(&planes, sampling, info, resolved, ctx)?,
        (_, None) => unreachable!("resolved matrix checked for non-monochrome frames"),
    };

    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

    // Crop to display dimensions if needed
    if needs_crop {
        image = crop_image(image, display_width, display_height, opts.alloc_pref)?;
    }

    // Handle alpha channel if present
    if let Some(alpha_frame) = alpha {
        check_rav1d_alpha_dims(&alpha_frame, display_width, display_height)?;
        let Planes::Depth8(alpha_planes) = alpha_frame.planes() else {
            return Err(at!(Error::Decode {
                code: -1,
                msg: "Expected 8-bit alpha plane",
            }));
        };

        let alpha_range = convert_color_range(alpha_frame.color_info().color_range);

        add_alpha8(
            &mut image,
            alpha_planes.y().rows(),
            display_width,
            display_height,
            alpha_range,
            info.premultiplied_alpha,
        )?;
    }

    Ok(image)
}

/// Convert 10/12-bit frame to RGB using yuv crate bulk conversion (zero-copy)
fn convert_16bit(
    primary: Frame,
    alpha: Option<Frame>,
    info: &ImageInfo,
    resolved: Option<ResolvedMatrix>,
    opts: FrameConvertOpts,
    stop: &(impl Stop + ?Sized),
) -> Result<PixelBuf> {
    let Planes::Depth16(planes) = primary.planes() else {
        return Err(at!(Error::Decode {
            code: -1,
            msg: "Expected 16-bit planes",
        }));
    };

    // Use buffer dimensions for YUV conversion (actual buffer size)
    // Then crop to displayed dimensions if needed
    let buffer_width = planes.y().width();
    let buffer_height = planes.y().height();
    let display_width = info.width as usize;
    let display_height = info.height as usize;
    let needs_crop = buffer_width != display_width || buffer_height != display_height;
    let has_alpha = alpha.is_some();
    let yuv_range = to_our_yuv_range(info.color_range);
    let buffer_pixel_count = buffer_width
        .checked_mul(buffer_height)
        .ok_or_else(|| at!(Error::OutOfMemory))?;

    let ctx = ConvertCtx {
        buffer_width,
        buffer_height,
        buffer_pixel_count,
        has_alpha,
        yuv_range,
        alloc_pref: opts.alloc_pref,
    };
    let mut image = match (info.chroma_sampling, resolved) {
        (ChromaSampling::Monochrome, _) if opts.native_gray && !ctx.has_alpha => {
            convert_16bit_monochrome_gray(&planes, info.bit_depth, ctx)?
        }
        (ChromaSampling::Monochrome, _) => convert_16bit_monochrome(&planes, info.bit_depth, ctx)?,
        (ChromaSampling::Cs444, Some(ResolvedMatrix::Identity)) => {
            convert_16bit_identity(&planes, info.bit_depth, ctx)?
        }
        (_, Some(ResolvedMatrix::Identity)) => {
            return Err(at!(Error::Unsupported(
                "matrix_coefficients=0 (identity/GBR) requires 4:4:4 chroma; \
                 subsampled identity has no defined reconstruction"
            )));
        }
        (sampling, Some(resolved)) => {
            convert_16bit_planar(&planes, sampling, info.bit_depth, resolved, ctx)?
        }
        (_, None) => unreachable!("resolved matrix checked for non-monochrome frames"),
    };

    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

    // Scale from native bit depth (e.g. 0–1023 for 10-bit) to full u16 (0–65535).
    // Must happen before alpha attachment so unpremultiply uses correct 16-bit range.
    scale_pixels_to_u16(&mut image, info.bit_depth);

    // Crop to display dimensions if needed
    if needs_crop {
        image = crop_image(image, display_width, display_height, opts.alloc_pref)?;
    }

    // Handle alpha channel if present
    if let Some(alpha_frame) = alpha {
        check_rav1d_alpha_dims(&alpha_frame, display_width, display_height)?;
        let Planes::Depth16(alpha_planes) = alpha_frame.planes() else {
            return Err(at!(Error::Decode {
                code: -1,
                msg: "Expected 16-bit alpha plane",
            }));
        };

        let alpha_range = convert_color_range(alpha_frame.color_info().color_range);

        add_alpha16(
            &mut image,
            alpha_planes.y().rows(),
            display_width,
            display_height,
            alpha_range,
            info.bit_depth,
            info.premultiplied_alpha,
        )?;
        if info.premultiplied_alpha {
            return Ok(image);
        }
    }

    // AVIF requires the alpha image to match the color image's coded depth.
    if info.bit_depth < 16 {
        state_widened_depth(&mut image, info.bit_depth, info.bit_depth);
    }

    Ok(image)
}
