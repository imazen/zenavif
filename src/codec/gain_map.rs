//! Gain maps: ISO 21496-1 metadata to [`zencodec::GainMapInfo`] /
//! [`zencodec::GainMapPresence`] conversion, the `zenpixels-convert`
//! [`ReconstructHdr`](zencodec::GainMapRender::ReconstructHdr) apply shared by
//! the buffered and streaming paths, and the MaxCLL/MaxFALL measurement of the
//! reconstructed linear pixels.

use crate::pixel::PixelBufExt as _;
use enough::Stop;
use whereat::{At, at};
use zencodec::gainmap::{GainMapInfo, GainMapMetadata, GainMapPresence};

use crate::error::Error;

pub(super) struct GainMapDecodeEstimate {
    pub width: u32,
    pub height: u32,
    pub pixels: u64,
    pub yuv_bytes: u64,
    pub raster_bytes: u64,
    pub decode_peak_bytes: u64,
}

struct FootprintSpec {
    width: u32,
    height: u32,
    bit_depth: u8,
    monochrome: bool,
    sub_h: bool,
    sub_v: bool,
    is_identity: bool,
    backend: crate::DecodeBackend,
}

fn estimate_footprint(spec: FootprintSpec) -> GainMapDecodeEstimate {
    let FootprintSpec {
        width,
        height,
        bit_depth,
        monochrome,
        sub_h,
        sub_v,
        is_identity,
        backend,
    } = spec;
    let pixels = u64::from(width) * u64::from(height);
    let channels: u64 = if monochrome { 1 } else { 3 };
    let is_aom = {
        #[cfg(feature = "zenav1-aom")]
        {
            matches!(backend, crate::DecodeBackend::Zenav1Aom)
        }
        #[cfg(not(feature = "zenav1-aom"))]
        {
            let _ = backend;
            false
        }
    };
    let yuv_sample_bytes: u64 = if bit_depth > 8 || is_aom { 2 } else { 1 };
    let raster_sample_bytes: u64 = if bit_depth > 8 { 2 } else { 1 };
    let y_bytes = pixels.saturating_mul(yuv_sample_bytes);
    let uv_bytes = if monochrome {
        0
    } else {
        let uv_w = if sub_h {
            u64::from(width).div_ceil(2)
        } else {
            u64::from(width)
        };
        let uv_h = if sub_v {
            u64::from(height).div_ceil(2)
        } else {
            u64::from(height)
        };
        uv_w.saturating_mul(uv_h)
            .saturating_mul(2)
            .saturating_mul(yuv_sample_bytes)
    };
    let yuv_bytes = y_bytes.saturating_add(uv_bytes);
    let raster_bytes = pixels
        .saturating_mul(channels)
        .saturating_mul(raster_sample_bytes);
    let needs_aom_strip_scratch =
        is_aom && bit_depth <= 8 && (monochrome || !is_identity || sub_h || sub_v);
    let aom_scratch_bytes = if needs_aom_strip_scratch {
        u64::from(width)
            .saturating_mul(u64::from(height.min(16)))
            .saturating_mul(channels)
            .saturating_mul(2)
    } else {
        0
    };
    let decode_peak_bytes = yuv_bytes
        .saturating_add(raster_bytes)
        .saturating_add(aom_scratch_bytes);
    GainMapDecodeEstimate {
        width,
        height,
        pixels,
        yuv_bytes,
        raster_bytes,
        decode_peak_bytes,
    }
}

fn estimate_av1_footprint(
    meta: &zenavif_parse::AV1Metadata,
    backend: crate::DecodeBackend,
) -> GainMapDecodeEstimate {
    let is_identity = !meta.monochrome
        && matches!(
            crate::cicp_resolve::resolve(
                meta.matrix_coefficients,
                meta.color_primaries,
                Some(crate::cicp_resolve::AVIF_DEFAULT_MC),
            ),
            Ok(crate::cicp_resolve::ResolvedMatrix::Identity)
        );
    estimate_footprint(FootprintSpec {
        width: meta.max_frame_width.get(),
        height: meta.max_frame_height.get(),
        bit_depth: meta.bit_depth,
        monochrome: meta.monochrome,
        sub_h: meta.chroma_subsampling.horizontal,
        sub_v: meta.chroma_subsampling.vertical,
        is_identity,
        backend,
    })
}

/// Parse the AV1 sequence header of a gain map and return its dimensions and
/// estimated decoded raster and conversion-peak footprint in bytes.
pub(super) fn estimate_gain_map_decode(
    av1: &[u8],
    backend: crate::DecodeBackend,
) -> Result<GainMapDecodeEstimate, At<Error>> {
    let meta = zenavif_parse::AV1Metadata::parse_av1_bitstream(av1)
        .map_err(|e| e.map_error(Error::Parse))?;
    Ok(estimate_av1_footprint(&meta, backend))
}

/// Enforce dimension, pixel-count, and combined memory budgets for decoding a
/// gain map while `already_allocated_bytes` are live, and return a
/// `DecoderConfig` whose `parser_peak_memory_limit` reflects the remaining
/// budget.
pub(super) fn prepare_gain_map_config(
    gm: &crate::image::AvifGainMap,
    base_pixels: u64,
    already_allocated_bytes: u64,
    extra_peak_bytes: u64,
    will_bake_orientation: bool,
    limits: &zencodec::ResourceLimits,
    config: &crate::DecoderConfig,
) -> Result<crate::DecoderConfig, At<Error>> {
    let est = estimate_gain_map_decode(&gm.gain_map_data, config.decode_backend)?;
    limits
        .check_dimensions(est.width, est.height)
        .map_err(|_| {
            at!(Error::ImageTooLarge {
                width: est.width,
                height: est.height,
            })
        })?;
    if config.frame_size_limit > 0 && est.pixels > u64::from(config.frame_size_limit) {
        return Err(at!(Error::ImageTooLarge {
            width: est.width,
            height: est.height,
        }));
    }
    limits
        .check_total_pixels(base_pixels.saturating_add(est.pixels))
        .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;
    // Enforce peak live memory across all three stages:
    // (a) gain-map decode+convert (`already_allocated_bytes + yuv + raster`),
    // (b) HDR reconstruction (`already_allocated_bytes + raster + hdr`), and
    // (c) non-identity orientation bake after HDR reconstruction (`raster + 2*hdr`,
    //     since `base_buf` is dropped inside `reconstruct_hdr_pixels` while
    //     `reconstructed_gm`, input `RGBAF32`, and rotated `RGBAF32` are live).
    let stage_a = already_allocated_bytes.saturating_add(est.decode_peak_bytes);
    let stage_b = already_allocated_bytes
        .saturating_add(est.raster_bytes)
        .saturating_add(extra_peak_bytes);
    let stage_c = if extra_peak_bytes > 0 && will_bake_orientation {
        est.raster_bytes
            .saturating_add(extra_peak_bytes.saturating_mul(2))
    } else {
        0
    };
    let total_mem = stage_a.max(stage_b).max(stage_c);
    limits
        .check_memory(total_mem)
        .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;

    let mut gm_cfg = config.clone();
    gm_cfg.parser_peak_memory_limit =
        match (limits.max_memory_bytes, config.parser_peak_memory_limit) {
            (Some(a), Some(b)) => Some(a.min(b).saturating_sub(already_allocated_bytes)),
            (Some(a), None) => Some(a.saturating_sub(already_allocated_bytes)),
            (None, Some(b)) => Some(b.saturating_sub(already_allocated_bytes)),
            (None, None) => None,
        };
    Ok(gm_cfg)
}

pub(super) fn decode_gain_map_pixels(
    av1: &[u8],
    config: &crate::DecoderConfig,
    stop: &dyn Stop,
) -> Result<zenpixels::PixelBuf, At<Error>> {
    use zenpixels::{AlphaMode, ColorSpace, PixelBuf, PixelFormat, SampleLayout};

    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
    let meta = zenavif_parse::AV1Metadata::parse_av1_bitstream(av1)
        .map_err(|e| e.map_error(Error::Parse))?;
    let est = estimate_av1_footprint(&meta, config.decode_backend);
    if config.frame_size_limit > 0 && est.pixels > u64::from(config.frame_size_limit) {
        return Err(at!(Error::ImageTooLarge {
            width: est.width,
            height: est.height,
        }));
    }
    if let Some(mem_limit) = config.parser_peak_memory_limit
        && est.decode_peak_bytes > mem_limit
    {
        return Err(at!(Error::ResourceLimit(format!(
            "gain-map decode+conversion requires {} bytes ({} YUV + {} raster), exceeding remaining {mem_limit}-byte memory budget",
            est.decode_peak_bytes, est.yuv_bytes, est.raster_bytes
        ))));
    }
    let format = |layout, channels| {
        PixelFormat::new_const(layout, ColorSpace::untagged(channels, AlphaMode::None))
    };
    let bad_buffer = |_| at!(Error::Malformed("invalid gain-map pixel buffer"));
    if meta.bit_depth == 8 {
        let (bytes, w, h, channels) =
            crate::decode_av1::decode_av1_obu_with_config(av1, config, stop)?;
        let layout = if channels == 1 {
            SampleLayout::GRAY8
        } else {
            SampleLayout::RGB8
        };
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        return PixelBuf::from_bytes(bytes, w, h, format(layout, channels)).map_err(bad_buffer);
    }

    // Keep high-depth gain codes through the same AV1 matrix and range
    // conversion used for the base, then normalize them to full U16.
    use crate::yuv_convert as yc;
    let frame = crate::decode_av1_obu_yuv_with(av1, config.decode_backend, config, stop)?;
    let (w, h) = (frame.width, frame.height);
    let depth = frame.bit_depth as u8;
    let range = if meta.full_range {
        yc::YuvRange::Full
    } else {
        yc::YuvRange::Limited
    };
    let mut pixels = if frame.monochrome {
        let mut gray = crate::alloc_util::alloc_zeroed::<rgb::Gray<u16>>(
            config.alloc_pref,
            true,
            frame.y.len(),
        )?;
        yc::yuv400_to_rgbx_strip(&frame.y, w, w, 0, h, range, depth, &mut gray);
        crate::pixel::from_pixels(gray, w as u32, h as u32)
            .map(|pixels| pixels.retag(format(SampleLayout::GRAY16, 1)))
    } else {
        let matrix = crate::cicp_resolve::resolve(
            meta.matrix_coefficients,
            meta.color_primaries,
            Some(crate::cicp_resolve::AVIF_DEFAULT_MC),
        )?;
        let mut rgb = crate::alloc_util::alloc_zeroed::<rgb::Rgb<u16>>(
            config.alloc_pref,
            true,
            frame.y.len(),
        )?;
        if let Some(matrix) = matrix.to_our() {
            let sampling = match (frame.subsampling_x, frame.subsampling_y) {
                (0, 0) => yc::ChromaSubsampling::Cs444,
                (1, 0) => yc::ChromaSubsampling::Cs422,
                _ => yc::ChromaSubsampling::Cs420,
            };
            yc::yuv16_to_rgbx_strip(
                sampling,
                &frame.y,
                w,
                &frame.u,
                frame.width_uv,
                &frame.v,
                frame.width_uv,
                w,
                h,
                0,
                h,
                range,
                matrix,
                depth,
                &mut rgb,
            );
        } else {
            if (frame.subsampling_x, frame.subsampling_y) != (0, 0) {
                return Err(at!(Error::Malformed("subsampled identity gain-map image")));
            }
            let start = 16u32 << (depth - 8);
            let span = 219u32 << (depth - 8);
            let max = (1u32 << depth) - 1;
            let expand = |code: u16| {
                if meta.full_range {
                    code
                } else {
                    let limited = u32::from(code).saturating_sub(start).min(span);
                    ((limited * max + span / 2) / span) as u16
                }
            };
            for (i, pixel) in rgb.iter_mut().enumerate() {
                *pixel = rgb::Rgb::new(expand(frame.v[i]), expand(frame.y[i]), expand(frame.u[i]));
            }
        }
        crate::pixel::from_pixels(rgb, w as u32, h as u32)
            .map(|pixels| pixels.retag(format(SampleLayout::RGB16, 3)))
    }
    .map_err(bad_buffer)?;
    crate::convert::scale_pixels_to_u16(&mut pixels, depth);
    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
    Ok(pixels)
}

/// Convert native AVIF gain map metadata to zencodec's `GainMapPresence`.
///
/// Parses the AV1 sequence header from the gain map data to extract dimensions,
/// then converts the ISO 21496-1 metadata to zencodec's canonical representation.
pub(super) fn convert_gain_map_presence(native: &crate::image::ImageInfo) -> GainMapPresence {
    let gm = match native.gain_map.as_ref() {
        Some(gm) => gm,
        None => return GainMapPresence::Absent,
    };

    match convert_gain_map_info(gm) {
        Some(info) => GainMapPresence::Available(Box::new(info)),
        // If we can't parse the OBU, we know a gain map exists but can't
        // extract its dimensions — report as Unknown rather than lying.
        None => GainMapPresence::Unknown,
    }
}

/// Convert an [`AvifGainMap`](crate::image::AvifGainMap) to zencodec's
/// [`GainMapInfo`](zencodec::GainMapInfo).
///
/// Parses the AV1 sequence header to extract dimensions, converts the
/// ISO 21496-1 metadata fields, and optionally converts alt color info
/// to a [`Cicp`](zencodec::Cicp). Returns `None` if the AV1 bitstream
/// cannot be parsed.
/// Apply the gain map to a decoded SDR base, producing linear f32 RGBA
/// HDR pixels (1.0 = SDR white / 203 nits, base image's primaries) plus
/// the measured (MaxCLL, MaxFALL). Shared by the buffered and streaming
/// decode paths so both honor [`zencodec::GainMapRender::ReconstructHdr`]
/// identically. Call only when `native_info.gain_map` is `Some`.
pub(super) fn reconstruct_hdr_pixels(
    pixels: zenpixels::PixelBuf,
    native_info: &crate::image::ImageInfo,
    target_headroom: Option<f32>,
    decode_config: &crate::DecoderConfig,
    limits: &zencodec::ResourceLimits,
    will_bake_orientation: bool,
    stop: &dyn Stop,
) -> Result<(zenpixels::PixelBuf, (u16, u16), zenpixels::PixelBuf), At<Error>> {
    let gm = native_info
        .gain_map
        .as_ref()
        .expect("reconstruct_hdr_pixels: gain map presence checked by caller");
    // This AVIF adapter qualifies only the opaque, 8-bit base path.
    // Components retains the higher-depth base or real alpha for a caller
    // that supplies its own renderer.
    if native_info.has_alpha {
        return Err(at!(Error::Unsupported(
            "ReconstructHdr with an alpha channel is unsupported; use GainMapRender::Components",
        )));
    }
    if !matches!(
        pixels.format().layout(),
        zenpixels::SampleLayout::RGB8 | zenpixels::SampleLayout::RGBA8
    ) {
        return Err(at!(Error::Unsupported(
            "ReconstructHdr requires an 8-bit base (10/12-bit not yet supported); use GainMapRender::Components",
        )));
    }
    if super::color::native_source_color(native_info).has_hdr_transfer() {
        return Err(at!(Error::Unsupported(
            "ReconstructHdr of a PQ or HLG base is unsupported; use GainMapRender::Components",
        )));
    }
    let metadata = convert_gain_map_info(gm).ok_or_else(|| {
        at!(Error::Malformed(
            "gain map present but its ISO 21496-1 metadata failed to parse"
        ))
    })?;
    let params = &metadata.params;
    stop.check().map_err(|r| at!(Error::Cancelled(r)))?;
    let base_pixels_count = u64::from(pixels.width()).saturating_mul(u64::from(pixels.height()));
    let base_bytes =
        base_pixels_count.saturating_mul(pixels.format().layout().bytes_per_pixel() as u64);
    // HDR reconstruction produces an RGBAF32 (16 bpp) buffer while both `base_pixels`
    // and `gm_buf` are live.
    let hdr_bytes = base_pixels_count.saturating_mul(16);
    let gm_cfg = prepare_gain_map_config(
        gm,
        base_pixels_count,
        base_bytes,
        hdr_bytes,
        will_bake_orientation,
        limits,
        decode_config,
    )?;
    let gm_buf = decode_gain_map_pixels(&gm.gain_map_data, &gm_cfg, stop)?;
    let alternate_color = resolve_alternate_color(&metadata)?;
    let base_origin = pixels.origin().clone();
    let base_hdr = pixels.hdr();
    let base_pixels = normalize_base_color_for_gainmap(pixels);
    let dual = zenpixels::GainMapView::new(
        base_pixels
            .as_view()
            .with_orientation(zenpixels::Orientation::Identity),
        gm_buf
            .as_view()
            .with_orientation(zenpixels::Orientation::Identity),
        params.clone(),
        alternate_color,
    )
    .map_err(|_| at!(Error::Malformed("invalid gain-map layers")))?;
    // None = exact full alternate reconstruction; Some(boost) renders for a
    // display with boost× SDR-white capability (log2 stops).
    let target = match target_headroom {
        Some(boost) => zenpixels_convert::gainmap::GainMapTarget::HeadroomStops(
            zenpixels_convert::gainmap::display_boost_to_headroom_stops(boost),
        ),
        None => zenpixels_convert::gainmap::GainMapTarget::AlternateRendition,
    };
    let base_config = zenpixels_convert::gainmap::GainMapApplyConfig::alternate_rendition()
        .with_target(target)
        .with_orientation(zenpixels_convert::gainmap::GainMapOrientation::RequireIdentity);
    let applier =
        zenpixels_convert::gainmap::GainMapApplier::for_gain_map_view(&dual, &base_config)
            .map_err(|_| at!(Error::Malformed("gain-map apply setup failed")))?;
    let dst_color = applier
        .destination_format()
        .color()
        .clone()
        .with_alpha(zenpixels::AlphaMode::Opaque);
    let dst_format = zenpixels::PixelFormat::new(zenpixels::SampleLayout::RGBAF32, dst_color)
        .map_err(|_| at!(Error::Malformed("invalid gain-map output format")))?;
    let config = base_config.with_destination_format(dst_format);
    let hdr = zenpixels_convert::gainmap::apply_gain_map_view_with(&dual, &config, None)
        .map_err(|_| at!(Error::Malformed("gain-map apply failed")))?;
    stop.check().map_err(|r| at!(Error::Cancelled(r)))?;
    let cll = measure_cll_linear(&hdr);
    let mut hdr_meta = base_hdr;
    hdr_meta.content_light_level = Some(zenpixels::ContentLightLevel::new(cll.0, cll.1));
    let hdr = hdr.with_origin(base_origin).with_hdr(hdr_meta);
    Ok((hdr, cll, gm_buf))
}

fn normalize_base_color_for_gainmap(pixels: zenpixels::PixelBuf) -> zenpixels::PixelBuf {
    use zenpixels::{ColorSpace, PixelFormat, Primaries, SignalRange, Transfer};
    let layout = pixels.format().layout();
    let alpha = pixels.format().color().alpha();
    let replacement = match pixels.format().color() {
        ColorSpace::Rgb {
            primaries,
            transfer,
            ..
        } if *primaries != Primaries::Unknown && *transfer != Transfer::Unknown => return pixels,
        ColorSpace::Rgb {
            primaries,
            transfer,
            ..
        } => {
            let p = if *primaries == Primaries::Unknown {
                Primaries::Bt709
            } else {
                *primaries
            };
            let t = if *transfer == Transfer::Unknown {
                Transfer::Srgb
            } else {
                *transfer
            };
            ColorSpace::rgb(p, t, SignalRange::Full, alpha, None)
        }
        ColorSpace::Icc { profile, .. } => {
            let derived = super::color::derived_cicp_from_icc(profile);
            let p = derived
                .and_then(|c| Primaries::from_cicp(c.color_primaries))
                .filter(|&p| p != Primaries::Unknown)
                .unwrap_or(Primaries::Bt709);
            let t = derived
                .and_then(|c| Transfer::from_cicp(c.transfer_characteristics))
                .filter(|&t| t != Transfer::Unknown)
                .unwrap_or(Transfer::Srgb);
            ColorSpace::rgb(p, t, SignalRange::Full, alpha, None)
        }
        _ => ColorSpace::rgb(
            Primaries::Bt709,
            Transfer::Srgb,
            SignalRange::Full,
            alpha,
            None,
        ),
    };
    if let Ok(spec) = PixelFormat::new(layout, replacement) {
        pixels.retag(spec)
    } else {
        pixels
    }
}

fn resolve_alternate_color(info: &GainMapInfo) -> Result<Option<zenpixels::ColorSpace>, At<Error>> {
    use zenpixels::{AlphaMode, ColorSpace, Primaries, SignalRange, Transfer};
    let alternate = if let Some(profile) = &info.alternate_icc {
        let derived = super::color::derived_cicp_from_icc(profile);
        if let Some(c) = derived
            && let Some(p) = Primaries::from_cicp(c.color_primaries)
            && p != Primaries::Unknown
        {
            let t = Transfer::from_cicp(c.transfer_characteristics)
                .filter(|&t| t != Transfer::Unknown)
                .unwrap_or(Transfer::Srgb);
            Some(ColorSpace::rgb(
                p,
                t,
                SignalRange::Full,
                AlphaMode::None,
                None,
            ))
        } else {
            ColorSpace::from_icc(
                profile.clone(),
                AlphaMode::None,
                zenpixels::RenderingIntent::RelativeColorimetric,
            )
            .ok()
        }
    } else {
        info.alternate_cicp.and_then(|cicp| {
            Some(ColorSpace::rgb(
                Primaries::from_cicp(cicp.color_primaries)?,
                Transfer::from_cicp(cicp.transfer_characteristics)?,
                SignalRange::Full,
                AlphaMode::None,
                None,
            ))
        })
    };
    if info.params.application_space() == zenpixels::GainMapColorSpace::Alternate
        && alternate.is_none()
    {
        return Err(at!(Error::Unsupported(
            "ReconstructHdr requires alternate color space metadata when application_space is Alternate",
        )));
    }
    Ok(alternate)
}

#[cfg(test)]
fn full_display_boost(params: &GainMapMetadata) -> f32 {
    params
        .base_hdr_headroom()
        .to_f64()
        .max(params.alternate_hdr_headroom().to_f64())
        .exp2() as f32
}

/// Measure (MaxCLL, MaxFALL) in nits from linear f32 RGBA pixels where
/// 1.0 = SDR white (203 nits): MaxCLL = peak of per-pixel max(R,G,B),
/// MaxFALL = frame average of the same, both scaled by 203.
fn measure_cll_linear(pixels: &zenpixels::PixelBuf) -> (u16, u16) {
    const SDR_WHITE_NITS: f32 = 203.0;
    let slice = pixels.as_view();
    let (w, h) = (slice.width() as usize, slice.height() as usize);
    let mut peak = 0.0f32;
    let mut sum = 0.0f64;
    for band in slice.bands() {
        let bytes = band.as_bytes();
        let stride = band.stride_bytes();
        for y in 0..band.height() as usize {
            let row = &bytes[y * stride..][..w * 16];
            let row_f32: &[f32] = rgb::bytemuck::cast_slice(row);
            for px in row_f32.as_chunks::<4>().0.iter() {
                let m = px[0].max(px[1]).max(px[2]).max(0.0);
                peak = peak.max(m);
                sum += f64::from(m);
            }
        }
    }
    let fall = if w * h > 0 {
        (sum / (w * h) as f64) as f32
    } else {
        0.0
    };
    let to_nits = |v: f32| ((v * SDR_WHITE_NITS).round().clamp(0.0, 65535.0)) as u16;
    (to_nits(peak), to_nits(fall))
}

pub(super) fn convert_gain_map_info(gm: &crate::image::AvifGainMap) -> Option<GainMapInfo> {
    // Parse AV1 sequence header to get gain map image dimensions.
    let av1 = zenavif_parse::AV1Metadata::parse_av1_bitstream(&gm.gain_map_data).ok()?;
    let params = GainMapMetadata::try_from(&gm.metadata).ok()?;
    let mut gm_info = GainMapInfo::new(
        params,
        av1.max_frame_width.get(),
        av1.max_frame_height.get(),
        if av1.monochrome { 1 } else { 3 },
    )
    .with_bit_depth(av1.bit_depth);

    // Convert alternate rendition color info to CICP / ICC.
    match &gm.alt_color_info {
        Some(zenavif_parse::ColorInformation::Nclx {
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range,
        }) => {
            gm_info = gm_info.with_alternate_cicp(zencodec::Cicp::new(
                u8::try_from(*color_primaries).unwrap_or(2),
                u8::try_from(*transfer_characteristics).unwrap_or(2),
                u8::try_from(*matrix_coefficients).unwrap_or(2),
                *full_range,
            ));
        }
        Some(zenavif_parse::ColorInformation::IccProfile(icc)) => {
            gm_info = gm_info.with_alternate_icc(icc.clone());
        }
        None => {}
    }

    Some(gm_info)
}

#[test]
fn tmap_rational_pairs_survive_exact_pixel_metadata() {
    let channel = zenavif_parse::GainMapChannel {
        gain_map_min_n: -2,
        gain_map_min_d: 8,
        gain_map_max_n: 6,
        gain_map_max_d: 3,
        gamma_n: 2,
        gamma_d: 2,
        base_offset_n: 2,
        base_offset_d: 128,
        alternate_offset_n: 3,
        alternate_offset_d: 192,
    };
    let source = zenavif_parse::GainMapMetadata {
        is_multichannel: true,
        use_base_colour_space: false,
        backward_direction: true,
        base_hdr_headroom_n: 8,
        base_hdr_headroom_d: 4,
        alternate_hdr_headroom_n: 0,
        alternate_hdr_headroom_d: 7,
        channels: [channel; 3],
    };
    let wire = source.to_bytes();
    let parsed = zenavif_parse::GainMapMetadata::parse_tmap_bytes(&wire).unwrap();
    assert_eq!(parsed, source);
    let exact = GainMapMetadata::try_from(&parsed).unwrap();
    let reencoded = zenavif_parse::GainMapMetadata::from(&exact).to_bytes();
    assert_eq!(
        zenavif_parse::GainMapMetadata::parse_tmap_bytes(&reencoded).unwrap(),
        source
    );
    assert_eq!(
        exact.direction(),
        Some(zenpixels::GainMapDirection::Reverse)
    );
    assert!(exact.channels().is_multichannel());
    assert_eq!(
        exact.application_space(),
        zenpixels::GainMapColorSpace::Alternate
    );
    assert_eq!(exact.base_hdr_headroom().numerator, 8);
    assert_eq!(exact.base_hdr_headroom().denominator.get(), 4);
    assert_eq!(exact.alternate_hdr_headroom().denominator.get(), 7);
    let component = exact.channels().channel(0);
    assert_eq!(
        (
            component.base_offset().numerator,
            component.base_offset().denominator.get()
        ),
        (2, 128)
    );
    assert_eq!(
        (
            component.alternate_offset().numerator,
            component.alternate_offset().denominator.get()
        ),
        (3, 192)
    );
    assert_eq!(component.base_offset().to_f64(), 1.0 / 64.0);
    assert_eq!(reencoded, wire);
}

#[test]
fn default_headroom_rounds_once_after_exact_fraction_exponentiation() {
    use core::num::NonZeroU32;
    use zencodec::gainmap::{
        GainMapChannels, GainMapColorSpace, GainMapComponent, SignedFraction, UnsignedFraction,
    };
    let comp = GainMapComponent::new(
        SignedFraction::ZERO,
        SignedFraction::new(1, NonZeroU32::new(1).unwrap()),
        UnsignedFraction::new(1, NonZeroU32::new(1).unwrap()),
        SignedFraction::ONE_64TH,
        SignedFraction::ONE_64TH,
    )
    .unwrap();
    let params = GainMapMetadata::new(
        GainMapChannels::Shared(comp),
        UnsignedFraction::new(7, NonZeroU32::new(3).unwrap()),
        UnsignedFraction::new(0, NonZeroU32::new(1).unwrap()),
        GainMapColorSpace::Base,
    )
    .unwrap();
    let wire = zenavif_parse::GainMapMetadata::from(&params);
    assert_eq!((wire.base_hdr_headroom_n, wire.base_hdr_headroom_d), (7, 3));
    let roundtripped = GainMapMetadata::try_from(
        &zenavif_parse::GainMapMetadata::parse_tmap_bytes(&wire.to_bytes()).unwrap(),
    )
    .unwrap();
    assert_eq!(full_display_boost(&roundtripped).to_bits(), 0x40a1_4518);
    assert_ne!(
        full_display_boost(&roundtripped).to_bits(),
        (roundtripped.base_hdr_headroom().to_f64() as f32)
            .exp2()
            .to_bits()
    );
}

#[test]
fn estimate_footprint_accounts_for_live_yuv_plus_raster() {
    let est = estimate_footprint(FootprintSpec {
        width: 1024,
        height: 1024,
        bit_depth: 10,
        monochrome: false,
        sub_h: false,
        sub_v: false,
        is_identity: false,
        backend: crate::DecodeBackend::Rav1dSafe,
    });
    assert_eq!(est.yuv_bytes, 6 * 1024 * 1024);
    assert_eq!(est.raster_bytes, 6 * 1024 * 1024);
    assert_eq!(est.decode_peak_bytes, 12 * 1024 * 1024);
}

#[test]
fn estimate_footprint_charges_aom_u16_planes_on_8bit_mono() {
    let rav1d = estimate_footprint(FootprintSpec {
        width: 1024,
        height: 1024,
        bit_depth: 8,
        monochrome: true,
        sub_h: false,
        sub_v: false,
        is_identity: false,
        backend: crate::DecodeBackend::Rav1dSafe,
    });
    assert_eq!(rav1d.yuv_bytes, 1024 * 1024);
    assert_eq!(rav1d.raster_bytes, 1024 * 1024);
    assert_eq!(rav1d.decode_peak_bytes, 2 * 1024 * 1024);

    #[cfg(feature = "zenav1-aom")]
    {
        let aom = estimate_footprint(FootprintSpec {
            width: 1024,
            height: 1024,
            bit_depth: 8,
            monochrome: true,
            sub_h: false,
            sub_v: false,
            is_identity: false,
            backend: crate::DecodeBackend::Zenav1Aom,
        });
        assert_eq!(aom.yuv_bytes, 2 * 1024 * 1024);
        assert_eq!(aom.raster_bytes, 1024 * 1024);
        assert_eq!(aom.decode_peak_bytes, 3 * 1024 * 1024 + 1024 * 16 * 2);

        let aom_strip = estimate_footprint(FootprintSpec {
            width: 1024,
            height: 16,
            bit_depth: 8,
            monochrome: true,
            sub_h: false,
            sub_v: false,
            is_identity: false,
            backend: crate::DecodeBackend::Zenav1Aom,
        });
        assert_eq!(aom_strip.yuv_bytes, 32 * 1024);
        assert_eq!(aom_strip.raster_bytes, 16 * 1024);
        assert_eq!(aom_strip.decode_peak_bytes, 80 * 1024);

        let aom_identity = estimate_footprint(FootprintSpec {
            width: 1024,
            height: 16,
            bit_depth: 8,
            monochrome: false,
            sub_h: false,
            sub_v: false,
            is_identity: true,
            backend: crate::DecodeBackend::Zenav1Aom,
        });
        assert_eq!(aom_identity.yuv_bytes, 96 * 1024);
        assert_eq!(aom_identity.raster_bytes, 48 * 1024);
        assert_eq!(aom_identity.decode_peak_bytes, 144 * 1024);
    }
}

#[test]
fn decode_gain_map_pixels_enforces_yuv_plus_raster_conversion_peak() {
    let path = format!(
        "{}/tests/vectors/zenavif/mono_gradient_8b_full.avif",
        env!("CARGO_MANIFEST_DIR")
    );
    let file = std::fs::read(&path).unwrap();
    let parser = zenavif_parse::AvifParser::from_bytes(&file).unwrap();
    let payload = parser.primary_data().unwrap();
    let est = estimate_gain_map_decode(&payload, crate::DecodeBackend::Rav1dSafe).unwrap();
    assert!(est.decode_peak_bytes > est.raster_bytes);
    let between = est.raster_bytes + (est.decode_peak_bytes - est.raster_bytes) / 2;
    let cfg = crate::DecoderConfig {
        parser_peak_memory_limit: Some(between),
        ..Default::default()
    };
    let err = decode_gain_map_pixels(&payload, &cfg, &enough::Unstoppable).unwrap_err();
    assert!(
        matches!(err.error(), Error::ResourceLimit(_)),
        "expected ResourceLimit, got {err}"
    );
}

#[test]
fn convert_gain_map_info_does_not_truncate_u16_nclx_codes() {
    let path = format!(
        "{}/tests/vectors/zenavif/mono_gradient_8b_full.avif",
        env!("CARGO_MANIFEST_DIR")
    );
    let file = std::fs::read(&path).unwrap();
    let parser = zenavif_parse::AvifParser::from_bytes(&file).unwrap();
    let payload = parser.primary_data().unwrap().into_owned();
    let channel = zenavif_parse::GainMapChannel {
        gain_map_min_n: 0,
        gain_map_min_d: 1,
        gain_map_max_n: 1,
        gain_map_max_d: 1,
        gamma_n: 1,
        gamma_d: 1,
        base_offset_n: 1,
        base_offset_d: 64,
        alternate_offset_n: 1,
        alternate_offset_d: 64,
    };
    let gm = crate::image::AvifGainMap {
        metadata: zenavif_parse::GainMapMetadata {
            is_multichannel: false,
            use_base_colour_space: false,
            backward_direction: false,
            base_hdr_headroom_n: 0,
            base_hdr_headroom_d: 1,
            alternate_hdr_headroom_n: 1,
            alternate_hdr_headroom_d: 1,
            channels: [channel; 3],
        },
        gain_map_data: payload,
        alt_color_info: Some(zenavif_parse::ColorInformation::Nclx {
            color_primaries: 0x0109,
            transfer_characteristics: 0x0101,
            matrix_coefficients: 0x0100,
            full_range: true,
        }),
    };
    let info = convert_gain_map_info(&gm).unwrap();
    let cicp = info.alternate_cicp.expect("alternate CICP preserved");
    assert_eq!(cicp.color_primaries, 2);
    assert_eq!(cicp.transfer_characteristics, 2);
    assert_eq!(cicp.matrix_coefficients, 2);
    assert!(cicp.full_range);
}
