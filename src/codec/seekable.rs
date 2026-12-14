//! Shared sparse AVIF decoding primitives and random-access pull decoding
//! ([`DecodeJob::push_decoder_from_source`](zencodec::decode::DecodeJob::push_decoder_from_source)).
//!
//! Reads only top-level ISOBMFF box headers (8/16 bytes), `ftyp`, `meta`, and
//! the exact item / tile byte ranges needed for the decode — skipping `mdat`
//! payloads during box discovery and never reading unrequested metadata,
//! animation tracks, or auxiliary items.

#![forbid(unsafe_code)]

use enough::Stop;
use rav1d_safe::{
    ColorPrimaries as Rav1dColorPrimaries, ColorRange as Rav1dColorRange, Decoder as Rav1dDecoder,
    Frame, MatrixCoefficients as Rav1dMatrixCoefficients, PixelLayout, Planes, Settings,
    TransferCharacteristics as Rav1dTransferCharacteristics,
};
use rgb::{Rgb, Rgba};
use whereat::{At, at};
use zenavif_parse::{
    AV1Metadata, BoxHeader, ExtentSource, ItemLocation, SparseAvifMeta, parse_box_header,
    parse_exif_payload,
};
use zencodec::decode::{
    BatchMeta, BoxedError, DecodeDetails, DecodeRowSink, GainMapRender, OutputInfo, RowMetadata,
    SinkError, StripDimensions,
};
use zencodec::source::DynReadAt;
use zencodec::{CodecError, ImageInfo, Orientation, ResourceLimits};
use zenpixels::{PixelBuf, PixelFormat, PixelView};

use super::color::{
    attach_source_color_context, derived_cicp_from_icc, hdr_for_source, icc_allows_native_gray,
    native_source_color, set_cicp_on_pixels, spec_for_source,
};
use super::decode_job::AvifDecodeJob;
use super::gain_map::{
    convert_gain_map_info, decode_gain_map_pixels, prepare_gain_map_config, reconstruct_hdr_pixels,
};
use super::info::{apply_decode_policy, convert_native_info};
use super::negotiate::{
    apply_strip_reduction, negotiate_format, negotiate_strip_descriptor, wants_gray_output,
};
use super::orientation::{
    apply_reported_orientation, bake_orientation, intrinsic_orientation,
    reported_dims_and_orientation, will_auto_orient,
};
use crate::alloc_util::{AllocPref, alloc_filled, alloc_zeroed, vec_with_capacity};
use crate::cicp_resolve::{self, ResolvedMatrix};
use crate::convert::{
    add_alpha8, add_alpha16, descriptor_with_cicp, downscale_to_8bit, scale_pixels_to_u16,
    state_widened_depth,
};
use crate::error::{Error, Result, error_from_rav1d};
use crate::image::{
    AvifDepthMap, AvifGainMap, ChromaSampling, ColorPrimaries, ColorRange,
    ImageInfo as NativeImageInfo, MatrixCoefficients, TransferCharacteristics,
};
use crate::pixel::{PixelBufExt as _, from_pixels, native_spec};
use crate::strip_convert::StripConverter;
use crate::yuv_convert::{self, ChromaSubsampling, YuvMatrix, YuvRange};

/// Initial byte peek for AV1 Sequence Header discovery (covers the common case
/// where `OBU_SEQUENCE_HEADER` immediately follows an optional temporal delimiter).
pub(super) const INITIAL_SEQ_HEADER_PEEK_BYTES: usize = 64;

/// Maximum total bytes peeked across initial extent(s) for AV1 Sequence Header
/// discovery before `HeaderReady` / `InterpretationFacts::Final`.
///
/// Never reads a full coded `mdat` payload during pre-adoption discovery.
pub(super) const MAX_SEQ_HEADER_PEEK_BYTES: usize = 4096;

/// Payload bounds of a top-level `mdat` box, recorded without reading its bytes.
#[derive(Debug, Clone, Copy)]
pub(super) struct MdatRange {
    pub(super) payload_offset: u64,
    pub(super) payload_len: u64,
}

/// Absolute file bounds of the `meta` box's `idat` payload, recorded without
/// retaining a copy of `meta` or `idat` bytes.
#[derive(Debug, Clone, Copy)]
pub(super) struct IdatFileRange {
    pub(super) payload_offset: u64,
    pub(super) payload_len: u64,
}

/// One validated file slice to copy into `dst[dst_start..dst_start + len]`.
#[derive(Debug, Clone, Copy)]
pub(super) struct PlannedExtent {
    pub(super) file_offset: u64,
    pub(super) dst_start: usize,
    pub(super) len: usize,
}

/// Validated byte-read plan produced BEFORE allocating any target buffer.
pub(super) struct PlannedItemRead {
    pub(super) total_bytes: usize,
    pub(super) slices: Vec<PlannedExtent>,
}

/// Verify that the job's selected [`crate::DecodeBackend`] is supported by the
/// sparse / sans-I/O / controlled / seekable decode paths.
///
/// Refuses unsupported optional backends loudly BEFORE any I/O, interpretation
/// adoption, or sink effects rather than silently switching to `Rav1dSafe`.
pub(super) fn validate_sparse_backend(cfg: &crate::DecoderConfig) -> Result<()> {
    match cfg.decode_backend {
        crate::DecodeBackend::Rav1dSafe => Ok(()),
        #[cfg(feature = "zenav1-aom")]
        crate::DecodeBackend::Zenav1Aom => Err(at!(Error::Unsupported(
            "DecodeBackend::Zenav1Aom is not supported on sparse incremental, controlled, \
             or seekable decode paths; select DecodeBackend::Rav1dSafe or use buffered Decode"
        ))),
        #[cfg(feature = "unsafe-asm")]
        crate::DecodeBackend::Rav1dFfi => Err(at!(Error::Unsupported(
            "DecodeBackend::Rav1dFfi is only supported on raw OBU decode, not container \
             incremental, controlled, or seekable paths"
        ))),
    }
}

/// Build a `zenavif_parse::DecodeConfig` honoring all parser resource limits
/// from [`crate::DecoderConfig`].
pub(super) fn parse_config_from(cfg: &crate::DecoderConfig) -> zenavif_parse::DecodeConfig {
    let mut pc = zenavif_parse::DecodeConfig::default();
    if let Some(mem) = cfg.parser_peak_memory_limit {
        pc = pc.with_peak_memory_limit(mem);
    }
    if let Some(mp) = cfg.parser_total_megapixels_limit {
        pc = pc.with_total_megapixels_limit(mp);
    }
    if let Some(frames) = cfg.parser_max_animation_frames {
        pc = pc.with_max_animation_frames(frames);
    }
    pc
}

/// Check an observed input byte offset or total length against `ResourceLimits::max_input_bytes`.
pub(super) fn check_input_limit(limits: &ResourceLimits, size: u64) -> Result<()> {
    limits
        .check_input_size(size)
        .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))
}

/// Check an allocation size against `ResourceLimits::max_memory_bytes` before allocating.
pub(super) fn check_memory_limit(limits: &ResourceLimits, bytes: u64) -> Result<()> {
    limits
        .check_memory(bytes)
        .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))
}

/// Resolve any [`ExtentSource`] into an absolute `(offset, len)` file byte range,
/// validating overflow, half-open `mdat` containment (matching `AvifParser`),
/// `idat` containment, and known EOF bounds BEFORE any buffer allocation.
pub(super) fn resolve_extent_range(
    ext: &ExtentSource,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: Option<u64>,
) -> Result<(u64, u64)> {
    match ext {
        ExtentSource::FileRange { offset, len } => {
            let end = offset.checked_add(*len).ok_or_else(|| {
                at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "extent overflow"
                )))
            })?;
            if let Some(total) = total_len
                && end > total
            {
                return Err(at!(Error::UnexpectedEof("extent extends past EOF")));
            }
            Ok((*offset, *len))
        }
        ExtentSource::FileRangeToEnd { offset } => {
            // Half-open `mdat` containment (`start <= offset < end`), matching
            // `AvifParser::extent_byte_range` so an offset at an `mdat`'s exact
            // end does not return an empty range instead of falling through.
            for mdat in mdat_ranges {
                let end = mdat
                    .payload_offset
                    .checked_add(mdat.payload_len)
                    .ok_or_else(|| {
                        at!(Error::Parse(zenavif_parse::Error::InvalidData(
                            "mdat end overflow"
                        )))
                    })?;
                if *offset >= mdat.payload_offset && *offset < end {
                    if let Some(total) = total_len
                        && end > total
                    {
                        return Err(at!(Error::UnexpectedEof("mdat extent extends past EOF")));
                    }
                    return Ok((*offset, end - *offset));
                }
            }
            let total = total_len
                .ok_or_else(|| at!(Error::UnexpectedEof("unknown length for EOF-sized extent")))?;
            if *offset > total {
                return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "extent offset past EOF"
                ))));
            }
            Ok((*offset, total - *offset))
        }
        ExtentSource::IdatRange { offset, len } => {
            let idat = idat_range.ok_or_else(|| {
                at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "idat extent without recorded idat box"
                )))
            })?;
            let rel_end = offset.checked_add(*len).ok_or_else(|| {
                at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "idat extent overflow"
                )))
            })?;
            if rel_end > idat.payload_len {
                return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "idat extent out of bounds"
                ))));
            }
            let file_off = idat.payload_offset.checked_add(*offset).ok_or_else(|| {
                at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "idat file offset overflow"
                )))
            })?;
            let file_end = file_off.checked_add(*len).ok_or_else(|| {
                at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "idat file end overflow"
                )))
            })?;
            if let Some(total) = total_len
                && file_end > total
            {
                return Err(at!(Error::UnexpectedEof("idat extent extends past EOF")));
            }
            Ok((file_off, *len))
        }
        _ => Err(at!(Error::Unsupported(
            "unrecognized extent source variant"
        ))),
    }
}

/// Validate and plan all file slices for `loc` BEFORE allocating any buffer.
pub(super) fn plan_item_read(
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: Option<u64>,
    limits: &ResourceLimits,
) -> Result<PlannedItemRead> {
    let mut total_bytes = 0usize;
    let mut slices = Vec::with_capacity(loc.extents().len());
    for ext in loc.extents() {
        let (off, len) = resolve_extent_range(ext, mdat_ranges, idat_range, total_len)?;
        let end = off
            .checked_add(len)
            .ok_or_else(|| at!(Error::Malformed("extent overflow")))?;
        check_input_limit(limits, end)?;
        let len_usize = usize::try_from(len).map_err(|_| at!(Error::OutOfMemory))?;
        let next_total = total_bytes
            .checked_add(len_usize)
            .ok_or_else(|| at!(Error::OutOfMemory))?;
        check_memory_limit(limits, next_total as u64)?;
        if len_usize > 0 {
            slices.push(PlannedExtent {
                file_offset: off,
                dst_start: total_bytes,
                len: len_usize,
            });
        }
        total_bytes = next_total;
    }
    Ok(PlannedItemRead {
        total_bytes,
        slices,
    })
}

/// Plan a strictly bounded prefix read of at most `max_bytes` across the
/// leading extent(s) of `loc` (single-extent, multi-extent, `FileRange`,
/// `FileRangeToEnd`, or `IdatRange`), NEVER reading a full coded payload.
pub(super) fn plan_bounded_prefix_read(
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: Option<u64>,
    limits: &ResourceLimits,
    max_bytes: usize,
) -> Result<PlannedItemRead> {
    let mut total_bytes = 0usize;
    let mut slices = Vec::new();
    for ext in loc.extents() {
        if total_bytes >= max_bytes {
            break;
        }
        let (off, len) = resolve_extent_range(ext, mdat_ranges, idat_range, total_len)?;
        let remaining = (max_bytes - total_bytes) as u64;
        let take = len.min(remaining);
        if take == 0 {
            continue;
        }
        let end = off
            .checked_add(take)
            .ok_or_else(|| at!(Error::Malformed("extent overflow")))?;
        check_input_limit(limits, end)?;
        let take_usize = take as usize;
        let next_total = total_bytes + take_usize;
        check_memory_limit(limits, next_total as u64)?;
        slices.push(PlannedExtent {
            file_offset: off,
            dst_start: total_bytes,
            len: take_usize,
        });
        total_bytes = next_total;
    }
    Ok(PlannedItemRead {
        total_bytes,
        slices,
    })
}

/// Whether `location` contains any [`ExtentSource::FileRangeToEnd`] extent.
pub(super) fn location_needs_eof_bounds(loc: &ItemLocation) -> bool {
    loc.extents()
        .iter()
        .any(|e| matches!(e, ExtentSource::FileRangeToEnd { .. }))
}

/// Whether any item that may be read during this decode uses
/// [`ExtentSource::FileRangeToEnd`], requiring remaining top-level `mdat` box
/// headers to be scanned so `FileRangeToEnd` resolves to its enclosing `mdat`
/// rather than swallowing subsequent boxes.
pub(super) fn any_item_needs_mdat_bounds(meta: &SparseAvifMeta, include_optional: bool) -> bool {
    let core = location_needs_eof_bounds(meta.primary_extents())
        || meta.alpha_extents().is_some_and(location_needs_eof_bounds)
        || meta
            .gain_map_tmap_extents()
            .is_some_and(location_needs_eof_bounds)
        || meta
            .gain_map_extents()
            .is_some_and(location_needs_eof_bounds)
        || (0..meta.grid_tile_count())
            .any(|i| meta.tile_extents(i).is_some_and(location_needs_eof_bounds));
    if core {
        return true;
    }
    if include_optional {
        return meta.exif_extents().is_some_and(location_needs_eof_bounds)
            || meta.xmp_extents().is_some_and(location_needs_eof_bounds)
            || meta.depth_extents().is_some_and(location_needs_eof_bounds);
    }
    false
}

/// Compute the maximum end byte offset across a location's explicit extents,
/// returning `None` if any extent is `FileRangeToEnd` without a resolved bound.
fn max_end_offset_of(
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: Option<u64>,
) -> Option<u64> {
    let mut max_end = 0u64;
    for ext in loc.extents() {
        let (off, len) = resolve_extent_range(ext, mdat_ranges, idat_range, total_len).ok()?;
        let end = off.checked_add(len)?;
        max_end = max_end.max(end);
    }
    Some(max_end)
}

/// Derive a truthful `IncrementalDecode::streams_before_eof()` answer from the
/// actual required byte ranges and whether EOF was already needed during header
/// discovery.
///
/// - `Some(false)` when header discovery already required EOF (e.g. an EOF-sized
///   box before `meta` or a `FileRangeToEnd` scan), OR when `total_len` is known
///   and emitting the first final row requires reading through `total_len`.
/// - `Some(true)` when emitting the first final row requires strictly fewer bytes
///   than a later known byte in the file (e.g. multi-row `meta`-first grid whose
///   row 0 ends before rows 1..N, OR a still whose required coded items end
///   strictly before known trailing items/boxes or `total_len`).
/// - `None` when EOF was not needed, `total_len` is unknown, and no known item
///   lies past the required coded range (cannot tell whether trailing boxes exist).
#[allow(clippy::too_many_arguments)]
pub(super) fn compute_streams_before_eof(
    meta: &SparseAvifMeta,
    plan: &DecodePlan,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: Option<u64>,
    needed_eof_for_header: bool,
    meta_end_offset: u64,
) -> Option<bool> {
    if needed_eof_for_header {
        return Some(false);
    }

    // 1. Multi-row Preserve grid: streams row 0 before requesting rows 1..N.
    if meta.is_grid()
        && !plan.will_bake
        && plan.reconstruct_headroom.is_none()
        && let Some(grid) = meta.grid_config()
        && grid.rows > 1
    {
        let cols = grid.columns as usize;
        let mut row0_max_end = meta_end_offset;
        let mut row0_known = true;
        for col in 0..cols {
            let Some(loc) = meta.tile_extents(col) else {
                row0_known = false;
                break;
            };
            match max_end_offset_of(loc, mdat_ranges, idat_range, total_len) {
                Some(end) => row0_max_end = row0_max_end.max(end),
                None => {
                    row0_known = false;
                    break;
                }
            }
        }
        if row0_known {
            let mut later_max_end = 0u64;
            for i in cols..meta.grid_tile_count() {
                if let Some(loc) = meta.tile_extents(i)
                    && let Some(end) = max_end_offset_of(loc, mdat_ranges, idat_range, total_len)
                {
                    later_max_end = later_max_end.max(end);
                }
            }
            if later_max_end > row0_max_end {
                return Some(true);
            }
            if let Some(total) = total_len {
                return Some(row0_max_end < total);
            }
        }
    }

    // 2. General case: compute max byte end required before emitting the first final row.
    let mut required_end = meta_end_offset;
    if meta.is_grid() {
        for i in 0..meta.grid_tile_count() {
            let loc = meta.tile_extents(i)?;
            let end = max_end_offset_of(loc, mdat_ranges, idat_range, total_len)?;
            required_end = required_end.max(end);
        }
    } else {
        let end = max_end_offset_of(meta.primary_extents(), mdat_ranges, idat_range, total_len)?;
        required_end = required_end.max(end);
        if let Some(alpha) = meta.alpha_extents() {
            let a_end = max_end_offset_of(alpha, mdat_ranges, idat_range, total_len)?;
            required_end = required_end.max(a_end);
        }
    }
    if plan.reconstruct_headroom.is_some()
        && let Some(gm) = meta.gain_map_extents()
    {
        let gm_end = max_end_offset_of(gm, mdat_ranges, idat_range, total_len)?;
        required_end = required_end.max(gm_end);
    }

    if let Some(total) = total_len {
        return Some(required_end < total);
    }

    // Without `total_len`, check if any known non-required item in `meta` (or
    // recorded `mdat`) proves bytes exist strictly past `required_end`.
    let mut known_further_end = 0u64;
    for opt in [
        meta.exif_extents(),
        meta.xmp_extents(),
        meta.depth_extents(),
        meta.gain_map_tmap_extents(),
        meta.gain_map_extents(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(end) = max_end_offset_of(opt, mdat_ranges, idat_range, total_len) {
            known_further_end = known_further_end.max(end);
        }
    }
    for mdat in mdat_ranges {
        if let Some(end) = mdat.payload_offset.checked_add(mdat.payload_len) {
            known_further_end = known_further_end.max(end);
        }
    }
    if known_further_end > required_end {
        Some(true)
    } else {
        None
    }
}

/// Reject grid AVIFs carrying alpha auxiliary items — matches
/// `ManagedAvifDecoder::reject_grid_alpha` so all decode paths agree.
pub(super) fn reject_grid_alpha(meta: &SparseAvifMeta) -> Result<()> {
    if meta.has_alpha() || meta.has_alpha_aux_items() {
        return Err(at!(Error::Unsupported(
            "grid AVIF with alpha auxiliary items: alpha-grid stitching is \
             not implemented, and decoding only the color grid would \
             silently drop transparency"
        )));
    }
    Ok(())
}

/// Whether `meta` needs a tiny AV1 sequence-header peek (≤64 bytes) to know
/// exact output dimensions, bit depth, monochrome flag, or CICP color space
/// before reading/decoding pixel payloads.
///
/// Standard AVIFs carrying `ispe` + `av1C` + `colr` (nclx or ICC) return `false`
/// and require ZERO `mdat` pixel reads before header readiness / interpretation!
pub(super) fn needs_av1_seq_header_peek(meta: &SparseAvifMeta) -> bool {
    let has_dims = if meta.is_grid() {
        meta.grid_config()
            .is_some_and(|g| g.output_width > 0 && g.output_height > 0)
            || meta.spatial_extents().is_some()
    } else {
        meta.spatial_extents().is_some()
    };
    let has_av1c =
        meta.av1_config().is_some() || (meta.is_grid() && meta.tile_av1_config().is_some());
    // When `colr` (either nclx or ICC) is present in `meta`, active color comes
    // from `meta` without consulting AV1 SPS primaries/transfer.
    let has_colr = meta.nclx_color_info().is_some() || meta.color_info().is_some();
    !(has_dims && has_av1c && has_colr)
}

/// Build native [`NativeImageInfo`] from `SparseAvifMeta` plus optional parsed
/// AV1 sequence header, EXIF, XMP, gain map, and depth map.
pub(super) fn build_probe_native_info(
    meta: &SparseAvifMeta,
    av1_meta: Option<&AV1Metadata>,
    exif: Option<Vec<u8>>,
    xmp: Option<Vec<u8>>,
    gain_map: Option<AvifGainMap>,
    depth_map: Option<AvifDepthMap>,
) -> Result<NativeImageInfo> {
    let (width, height) = if let Some(grid) = meta.grid_config()
        && grid.output_width > 0
        && grid.output_height > 0
    {
        (grid.output_width, grid.output_height)
    } else if let Some(ispe) = meta.spatial_extents() {
        (ispe.width, ispe.height)
    } else if let Some(m) = av1_meta {
        (m.max_frame_width.get(), m.max_frame_height.get())
    } else {
        return Err(at!(Error::Malformed(
            "AVIF image dimensions missing from container and bitstream"
        )));
    };

    let av1c = meta
        .av1_config()
        .or_else(|| meta.is_grid().then(|| meta.tile_av1_config()).flatten());

    let bit_depth = av1c
        .map(|c| c.bit_depth)
        .or_else(|| av1_meta.map(|m| m.bit_depth))
        .unwrap_or(8);

    let chroma_sampling = if let Some(c) = av1c {
        if c.monochrome {
            ChromaSampling::Monochrome
        } else if c.chroma_subsampling_x != 0 && c.chroma_subsampling_y != 0 {
            ChromaSampling::Cs420
        } else if c.chroma_subsampling_x != 0 {
            ChromaSampling::Cs422
        } else {
            ChromaSampling::Cs444
        }
    } else if let Some(m) = av1_meta {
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

    let fallback_primaries = av1_meta
        .map(|m| ColorPrimaries(m.color_primaries))
        .unwrap_or(ColorPrimaries::BT709);
    let fallback_transfer = av1_meta
        .map(|m| TransferCharacteristics(m.transfer_characteristics))
        .unwrap_or(TransferCharacteristics::SRGB);

    let (color_primaries, transfer_characteristics, icc_profile) =
        color_fields_from_meta(meta, fallback_primaries, fallback_transfer);

    let (matrix_coefficients, color_range) = if let Some(m) = av1_meta {
        (
            MatrixCoefficients(m.matrix_coefficients),
            if m.full_range {
                ColorRange::Full
            } else {
                ColorRange::Limited
            },
        )
    } else {
        match meta.nclx_color_info() {
            Some(zenavif_parse::ColorInformation::Nclx {
                matrix_coefficients,
                full_range,
                ..
            }) => (
                MatrixCoefficients(*matrix_coefficients as u8),
                if *full_range {
                    ColorRange::Full
                } else {
                    ColorRange::Limited
                },
            ),
            _ => (MatrixCoefficients::BT601, ColorRange::Full),
        }
    };

    Ok(NativeImageInfo {
        width,
        height,
        bit_depth,
        has_alpha: meta.has_alpha(),
        premultiplied_alpha: meta.premultiplied_alpha(),
        monochrome: chroma_sampling == ChromaSampling::Monochrome,
        color_primaries,
        transfer_characteristics,
        matrix_coefficients,
        color_range,
        chroma_sampling,
        icc_profile,
        rotation: meta.rotation().copied(),
        mirror: meta.mirror().copied(),
        clean_aperture: meta.clean_aperture().copied(),
        pixel_aspect_ratio: meta.pixel_aspect_ratio().copied(),
        content_light_level: meta.content_light_level().copied(),
        mastering_display: meta.mastering_display().copied(),
        exif,
        xmp,
        gain_map,
        depth_map,
    })
}

fn color_fields_from_meta(
    meta: &SparseAvifMeta,
    fallback_primaries: ColorPrimaries,
    fallback_transfer: TransferCharacteristics,
) -> (ColorPrimaries, TransferCharacteristics, Option<Vec<u8>>) {
    let (primaries, transfer) = match meta.nclx_color_info() {
        Some(zenavif_parse::ColorInformation::Nclx {
            color_primaries,
            transfer_characteristics,
            ..
        }) => (
            ColorPrimaries(*color_primaries as u8),
            TransferCharacteristics(*transfer_characteristics as u8),
        ),
        _ => (fallback_primaries, fallback_transfer),
    };
    let icc = match meta.color_info() {
        Some(zenavif_parse::ColorInformation::IccProfile(icc)) => Some(icc.clone()),
        _ => None,
    };
    (primaries, transfer, icc)
}

/// Resolved negotiation and output format plan computed from header metadata
/// before any AV1 pixel frames are decoded.
pub(super) struct DecodePlan {
    pub(super) codec_info: ImageInfo,
    pub(super) output_width: u32,
    pub(super) output_height: u32,
    pub(super) orientation_applied: Orientation,
    pub(super) native_gray: bool,
    pub(super) will_bake: bool,
    pub(super) reconstruct_headroom: Option<Option<f32>>,
    pub(super) strip_target: Option<PixelFormat>,
    pub(super) output_format: PixelFormat,
}

/// Predict the exact output [`PixelFormat`] for `GainMapRender::ReconstructHdr`
/// using only header + `tmap` metadata (before decoding any pixels).
fn predict_reconstruct_hdr_format(
    native_info: &NativeImageInfo,
    tmap_meta: &zenavif_parse::GainMapMetadata,
    alt_color_info: Option<&zenavif_parse::ColorInformation>,
) -> Result<PixelFormat> {
    use zenpixels::{AlphaMode, ColorSpace, Primaries, SignalRange, Transfer};
    if native_info.has_alpha {
        return Err(at!(Error::Unsupported(
            "ReconstructHdr with an alpha channel is unsupported; use GainMapRender::Components",
        )));
    }
    if native_info.bit_depth > 8 {
        return Err(at!(Error::Unsupported(
            "ReconstructHdr requires an 8-bit base (10/12-bit not yet supported); use GainMapRender::Components",
        )));
    }
    let source_color = native_source_color(native_info);
    if source_color.has_hdr_transfer() {
        return Err(at!(Error::Unsupported(
            "ReconstructHdr of a PQ or HLG base is unsupported; use GainMapRender::Components",
        )));
    }

    let params = zencodec::gainmap::GainMapMetadata::try_from(tmap_meta).map_err(|_| {
        at!(Error::Malformed(
            "gain map present but its ISO 21496-1 metadata failed to parse"
        ))
    })?;

    let base_primaries = if let Some(ref icc) = source_color.icc_profile {
        derived_cicp_from_icc(icc)
            .and_then(|c| Primaries::from_cicp(c.color_primaries))
            .filter(|&p| p != Primaries::Unknown)
            .unwrap_or(Primaries::Bt709)
    } else {
        source_color
            .cicp
            .and_then(|c| Primaries::from_cicp(c.color_primaries))
            .filter(|&p| p != Primaries::Unknown)
            .unwrap_or(Primaries::Bt709)
    };

    let dst_primaries = match params.application_space() {
        zenpixels::GainMapColorSpace::Base => base_primaries,
        zenpixels::GainMapColorSpace::Alternate => {
            let alt = match alt_color_info {
                Some(zenavif_parse::ColorInformation::IccProfile(profile)) => {
                    derived_cicp_from_icc(profile)
                        .and_then(|c| Primaries::from_cicp(c.color_primaries))
                        .filter(|&p| p != Primaries::Unknown)
                }
                Some(zenavif_parse::ColorInformation::Nclx {
                    color_primaries, ..
                }) => Primaries::from_cicp(*color_primaries as u8),
                None => None,
            };
            alt.ok_or_else(|| {
                at!(Error::Unsupported(
                    "ReconstructHdr requires alternate color space metadata when application_space is Alternate",
                ))
            })?
        }
        _ => base_primaries,
    };

    PixelFormat::new(
        zenpixels::SampleLayout::RGBAF32,
        ColorSpace::rgb(
            dst_primaries,
            Transfer::Linear,
            SignalRange::Full,
            AlphaMode::Opaque,
            Some(zenpixels::DiffuseWhite::BT2408),
        ),
    )
    .map_err(|_| at!(Error::Malformed("invalid gain-map output format")))
}

/// Build a [`DecodePlan`] matching `AvifDecoder`, `AvifStreamingDecoder`, and
/// `push_decoder` identically.
pub(super) fn build_decode_plan(
    job: &AvifDecodeJob,
    meta: &SparseAvifMeta,
    native_info: &NativeImageInfo,
    preferred: &[PixelFormat],
) -> Result<DecodePlan> {
    job.check_decode_limits(native_info)?;

    let cfg = job.effective_config();
    if cfg.frame_size_limit > 0 {
        let total = native_info.width.saturating_mul(native_info.height);
        if total > cfg.frame_size_limit {
            return Err(at!(Error::ImageTooLarge {
                width: native_info.width,
                height: native_info.height,
            }));
        }
    }

    let mono_source = native_info.monochrome && !native_info.has_alpha;
    let reconstruct_headroom = match job.gain_map_render {
        GainMapRender::ReconstructHdr { target_headroom } if meta.has_gain_map() => {
            Some(target_headroom)
        }
        GainMapRender::BaseOnly | GainMapRender::Components => None,
        GainMapRender::ReconstructHdr { .. } => None,
        _ => {
            return Err(at!(Error::InvalidParameters(
                "unrecognized GainMapRender mode".into()
            )));
        }
    };

    let native_gray = mono_source
        && reconstruct_headroom.is_none()
        && !meta.is_grid()
        && icc_allows_native_gray(native_info)
        && wants_gray_output(preferred);

    let will_bake = will_auto_orient(job.orientation);
    let (output_width, output_height, _) =
        reported_dims_and_orientation(native_info, job.orientation);
    let orientation_applied = if will_bake {
        intrinsic_orientation(native_info)
    } else {
        Orientation::Identity
    };

    let mut codec_info = apply_reported_orientation(
        convert_native_info(native_info),
        native_info,
        job.orientation,
    );
    if meta.has_gain_map() || meta.has_depth_map() {
        let mut supplements = codec_info.supplements.clone();
        supplements.gain_map = supplements.gain_map || meta.has_gain_map();
        supplements.depth_map = supplements.depth_map || meta.has_depth_map();
        codec_info = codec_info.with_supplements(supplements);
    }
    if meta.has_gain_map()
        && matches!(
            codec_info.gain_map,
            zencodec::gainmap::GainMapPresence::Absent
        )
    {
        // Gain map AV1 dimensions are not probed before pixel decode, so report
        // `Unknown` rather than reading the gain map bitstream ahead of time.
        codec_info = codec_info.with_gain_map(zencodec::gainmap::GainMapPresence::Unknown);
    }
    if let Some(ref policy) = job.policy {
        apply_decode_policy(&mut codec_info, policy);
    }

    let source_color = native_source_color(native_info);
    let effective_16 = native_info.bit_depth > 8 && !cfg.prefer_8bit;
    let base_desc = if native_gray {
        if effective_16 {
            PixelFormat::GRAY16_SRGB
        } else {
            PixelFormat::GRAY8_SRGB
        }
    } else if effective_16 {
        if native_info.has_alpha {
            PixelFormat::RGBA16_SRGB
        } else {
            PixelFormat::RGB16_SRGB
        }
    } else if native_info.has_alpha {
        PixelFormat::RGBA8_SRGB
    } else {
        PixelFormat::RGB8_SRGB
    };
    let cicp_stamped = descriptor_with_cicp(&base_desc, native_info);
    let native_strip_format = spec_for_source(cicp_stamped, &source_color);

    let (strip_target, output_format) = if reconstruct_headroom.is_some() {
        let tmap_meta = meta.gain_map_metadata().ok_or_else(|| {
            at!(Error::Malformed(
                "gain map present but its ISO 21496-1 metadata was not loaded"
            ))
        })?;
        let hdr_fmt =
            predict_reconstruct_hdr_format(native_info, tmap_meta, meta.gain_map_color_info())?;
        (None, hdr_fmt)
    } else {
        let target = negotiate_strip_descriptor(&native_strip_format, preferred);
        let out = target
            .clone()
            .unwrap_or_else(|| native_strip_format.clone());
        (target, out)
    };

    Ok(DecodePlan {
        codec_info,
        output_width,
        output_height,
        orientation_applied,
        native_gray,
        will_bake,
        reconstruct_headroom,
        strip_target,
        output_format,
    })
}

/// Safe `rav1d-safe` single-frame decoder and frame→pixel converter used by
/// the sparse/sans-I/O/controlled/seekable decode paths.
pub(super) struct SparseAv1Decoder {
    decoder: Rav1dDecoder,
    reusable: bool,
    prefer_8bit: bool,
    alloc_pref: AllocPref,
}

struct InvalidateOnUnwind<'a>(Option<&'a mut bool>);

impl Drop for InvalidateOnUnwind<'_> {
    fn drop(&mut self) {
        if let Some(reusable) = self.0.take() {
            *reusable = false;
        }
    }
}

impl SparseAv1Decoder {
    pub(super) fn new(config: &crate::DecoderConfig) -> Result<Self> {
        let mut settings = Settings::default();
        settings.threads = config.threads;
        settings.apply_grain = config.apply_grain;
        settings.frame_size_limit = config.frame_size_limit;
        let decoder = Rav1dDecoder::with_settings(settings).map_err(|e| {
            e.map_error(|re| error_from_rav1d(re, "Failed to create decoder"))
                .at()
        })?;
        Ok(Self {
            decoder,
            reusable: true,
            prefer_8bit: config.prefer_8bit,
            alloc_pref: config.alloc_pref,
        })
    }

    pub(super) fn decode_frame(
        &mut self,
        data: &[u8],
        context: &'static str,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Frame> {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        if !self.reusable {
            return Err(at!(Error::InvalidState(
                "rav1d decoder panicked; create a new AVIF decoder".into()
            )));
        }
        crate::cancel::with_relayed_stop(stop, |token| {
            let mut invalidate = InvalidateOnUnwind(Some(&mut self.reusable));
            let relayed = token.is_some();
            if relayed {
                self.decoder.set_stop(token);
            }
            let out = decode_frame_inner(&mut self.decoder, data, context);
            if relayed {
                self.decoder.set_stop(None);
            }
            invalidate.0 = None;
            out
        })
    }

    /// Build [`NativeImageInfo`] from a decoded primary [`Frame`] and container
    /// metadata — bit-exact mirror of `ManagedAvifDecoder::build_image_info`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_frame_info(
        &self,
        meta: &SparseAvifMeta,
        primary: &Frame,
        has_alpha: bool,
        exif: Option<Vec<u8>>,
        xmp: Option<Vec<u8>>,
        gain_map: Option<AvifGainMap>,
        depth_map: Option<AvifDepthMap>,
    ) -> NativeImageInfo {
        let av1_color = primary.color_info();
        let matrix_coefficients = convert_matrix(av1_color.matrix_coefficients);
        let color_range = convert_color_range(av1_color.color_range);
        let (color_primaries, transfer_characteristics, icc_profile) = color_fields_from_meta(
            meta,
            convert_color_primaries(av1_color.primaries),
            convert_transfer(av1_color.transfer_characteristics),
        );
        let layout = primary.pixel_layout();
        NativeImageInfo {
            width: primary.width(),
            height: primary.height(),
            bit_depth: primary.bit_depth(),
            has_alpha,
            premultiplied_alpha: meta.premultiplied_alpha(),
            monochrome: matches!(layout, PixelLayout::I400),
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            color_range,
            chroma_sampling: convert_chroma_sampling(layout),
            icc_profile,
            rotation: meta.rotation().copied(),
            mirror: meta.mirror().copied(),
            clean_aperture: meta.clean_aperture().copied(),
            pixel_aspect_ratio: meta.pixel_aspect_ratio().copied(),
            content_light_level: meta.content_light_level().copied(),
            mastering_display: meta.mastering_display().copied(),
            exif,
            xmp,
            gain_map,
            depth_map,
        }
    }

    /// Convert decoded primary (+ optional alpha) frame to a [`PixelBuf`] —
    /// bit-exact mirror of `ManagedAvifDecoder::convert_to_image`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn convert_frame(
        &self,
        meta: &SparseAvifMeta,
        primary: Frame,
        alpha: Option<Frame>,
        native_gray: bool,
        exif: Option<Vec<u8>>,
        xmp: Option<Vec<u8>>,
        gain_map: Option<AvifGainMap>,
        depth_map: Option<AvifDepthMap>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(PixelBuf, NativeImageInfo)> {
        let info = self.build_frame_info(
            meta,
            &primary,
            alpha.is_some(),
            exif,
            xmp,
            gain_map,
            depth_map,
        );
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        let resolved = resolved_matrix_for(meta, &info)?;
        let bit_depth = info.bit_depth;
        let mut pixels = match bit_depth {
            8 => convert_8bit(
                primary,
                alpha,
                &info,
                resolved,
                native_gray,
                self.alloc_pref,
                stop,
            )?,
            10 | 12 => convert_16bit(
                primary,
                alpha,
                &info,
                resolved,
                native_gray,
                self.alloc_pref,
                stop,
            )?,
            _ => {
                return Err(at!(Error::Unsupported(
                    "unsupported bit depth (AV1 spec only defines 8/10/12)"
                )));
            }
        };
        if self.prefer_8bit && bit_depth > 8 {
            pixels = downscale_to_8bit(pixels);
        }
        let desc = descriptor_with_cicp(pixels.format(), &info);
        Ok((pixels.retag(desc), info))
    }

    /// Build a [`StripConverter`] from decoded primary (+ optional alpha) frame —
    /// bit-exact mirror of `ManagedAvifDecoder::decode_to_strip_converter`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn frame_to_strip_converter(
        &self,
        meta: &SparseAvifMeta,
        primary: Frame,
        alpha: Option<Frame>,
        native_gray: bool,
        exif: Option<Vec<u8>>,
        xmp: Option<Vec<u8>>,
        gain_map: Option<AvifGainMap>,
        depth_map: Option<AvifDepthMap>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(StripConverter, NativeImageInfo)> {
        let info = self.build_frame_info(
            meta,
            &primary,
            alpha.is_some(),
            exif,
            xmp,
            gain_map,
            depth_map,
        );
        let bit_depth = primary.bit_depth();
        let chroma_sampling = info.chroma_sampling;
        let buffer_width = primary.width() as usize;
        let buffer_height = primary.height() as usize;
        let display_width = info.width as usize;
        let display_height = info.height as usize;

        if let Some(ref alpha_frame) = alpha {
            check_alpha_dims(alpha_frame, display_width, display_height)?;
        }

        let resolved = resolved_matrix_for(meta, &info)?;
        let can_strip = bit_depth == 8
            && !matches!(chroma_sampling, ChromaSampling::Monochrome)
            && buffer_width == display_width
            && buffer_height == display_height
            && resolved.to_our().is_some();

        let mut strip = None;
        let mut fallback = Some((primary, alpha));
        if can_strip {
            let (primary_frame, alpha_frame) = fallback.take().expect("frames present");
            let alpha_range = alpha_frame
                .as_ref()
                .map(|f| convert_color_range(f.color_info().color_range))
                .unwrap_or(ColorRange::Full);
            let descriptor = descriptor_with_cicp(
                &if alpha_frame.is_some() {
                    PixelFormat::RGBA8_SRGB
                } else {
                    PixelFormat::RGB8_SRGB
                },
                &info,
            );
            match StripConverter::try_new(
                primary_frame,
                alpha_frame,
                chroma_sampling,
                to_our_yuv_range(info.color_range),
                resolved.to_our().expect("can_strip guarantees matrix"),
                alpha_range,
                meta.premultiplied_alpha(),
                display_width,
                display_height,
                buffer_width,
                buffer_height,
                descriptor,
            ) {
                Ok(conv) => strip = Some(conv),
                Err(frames) => fallback = Some(frames),
            }
        }
        let converter = match (strip, fallback) {
            (Some(conv), _) => conv,
            (None, Some((primary_frame, alpha_frame))) => {
                let (pixels, _) = self.convert_frame(
                    meta,
                    primary_frame,
                    alpha_frame,
                    native_gray,
                    info.exif.clone(),
                    info.xmp.clone(),
                    info.gain_map.clone(),
                    info.depth_map.clone(),
                    stop,
                )?;
                let desc = descriptor_with_cicp(pixels.format(), &info);
                StripConverter::new_from_pixels(pixels.retag(desc))
            }
            (None, None) => unreachable!(),
        };
        Ok((converter, info))
    }
}

fn decode_frame_inner(
    decoder: &mut Rav1dDecoder,
    data: &[u8],
    context: &'static str,
) -> Result<Frame> {
    let frame = match decoder.decode(data) {
        Ok(Some(frame)) => frame,
        Ok(None) => {
            let frames = decoder.flush().map_err(|e| {
                e.map_error(|re| error_from_rav1d(re, "Failed to flush decoder"))
                    .at()
            })?;
            frames.into_iter().last().ok_or_else(|| {
                at!(Error::Decode {
                    code: -1,
                    msg: context,
                })
            })?
        }
        Err(e) => {
            return Err(e.map_error(|re| error_from_rav1d(re, context)).at());
        }
    };
    let _ = decoder.flush();
    Ok(frame)
}

fn resolved_matrix_for(meta: &SparseAvifMeta, info: &NativeImageInfo) -> Result<ResolvedMatrix> {
    let hint = match meta.nclx_color_info() {
        Some(zenavif_parse::ColorInformation::Nclx {
            matrix_coefficients,
            ..
        }) if cicp_resolve::is_resolvable_hint(*matrix_coefficients as u8) => {
            Some(*matrix_coefficients as u8)
        }
        _ => Some(cicp_resolve::AVIF_DEFAULT_MC),
    };
    cicp_resolve::resolve(info.matrix_coefficients.0, info.color_primaries.0, hint)
}

fn convert_color_primaries(pri: Rav1dColorPrimaries) -> ColorPrimaries {
    match pri {
        Rav1dColorPrimaries::BT709 => ColorPrimaries::BT709,
        Rav1dColorPrimaries::BT2020 => ColorPrimaries::BT2020,
        Rav1dColorPrimaries::BT601 => ColorPrimaries::BT601,
        Rav1dColorPrimaries::SMPTE240 => ColorPrimaries::SMPTE240,
        _ => ColorPrimaries::UNKNOWN,
    }
}

fn convert_transfer(trc: Rav1dTransferCharacteristics) -> TransferCharacteristics {
    match trc {
        Rav1dTransferCharacteristics::BT709 => TransferCharacteristics::BT709,
        Rav1dTransferCharacteristics::SMPTE2084 => TransferCharacteristics::SMPTE2084,
        Rav1dTransferCharacteristics::HLG => TransferCharacteristics::HLG,
        Rav1dTransferCharacteristics::SRGB => TransferCharacteristics::SRGB,
        _ => TransferCharacteristics::UNKNOWN,
    }
}

fn convert_matrix(mtrx: Rav1dMatrixCoefficients) -> MatrixCoefficients {
    match mtrx {
        Rav1dMatrixCoefficients::Identity => MatrixCoefficients::IDENTITY,
        Rav1dMatrixCoefficients::BT709 => MatrixCoefficients::BT709,
        Rav1dMatrixCoefficients::BT2020NCL => MatrixCoefficients::BT2020_NCL,
        Rav1dMatrixCoefficients::BT601 => MatrixCoefficients::BT601,
        _ => MatrixCoefficients::UNKNOWN,
    }
}

fn convert_color_range(range: Rav1dColorRange) -> ColorRange {
    match range {
        Rav1dColorRange::Limited => ColorRange::Limited,
        Rav1dColorRange::Full => ColorRange::Full,
    }
}

fn to_our_yuv_range(cr: ColorRange) -> YuvRange {
    match cr {
        ColorRange::Limited => YuvRange::Limited,
        ColorRange::Full => YuvRange::Full,
    }
}

fn convert_chroma_sampling(layout: PixelLayout) -> ChromaSampling {
    match layout {
        PixelLayout::I400 => ChromaSampling::Monochrome,
        PixelLayout::I420 => ChromaSampling::Cs420,
        PixelLayout::I422 => ChromaSampling::Cs422,
        PixelLayout::I444 => ChromaSampling::Cs444,
    }
}

fn check_alpha_dims(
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

fn crop_image(
    image: PixelBuf,
    width: usize,
    height: usize,
    alloc_pref: AllocPref,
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
    let mut data = alloc_zeroed::<u8>(alloc_pref, true, alloc_size)?;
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

fn convert_8bit(
    primary: Frame,
    alpha: Option<Frame>,
    info: &NativeImageInfo,
    resolved: ResolvedMatrix,
    native_gray: bool,
    alloc_pref: AllocPref,
    stop: &(impl Stop + ?Sized),
) -> Result<PixelBuf> {
    let Planes::Depth8(planes) = primary.planes() else {
        return Err(at!(Error::Decode {
            code: -1,
            msg: "frame reports 8-bit depth but decoder produced 16-bit planes",
        }));
    };
    let y_view = planes.y();
    let buffer_width = y_view.width();
    let buffer_height = y_view.height();
    let display_width = info.width as usize;
    let display_height = info.height as usize;
    let needs_crop = buffer_width != display_width || buffer_height != display_height;
    let has_alpha = alpha.is_some();
    let yuv_range = to_our_yuv_range(info.color_range);
    let pixel_count = buffer_width
        .checked_mul(buffer_height)
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let (bw, bh) = (buffer_width as u32, buffer_height as u32);

    let mut image = match (info.chroma_sampling, resolved) {
        (ChromaSampling::Monochrome, _) if native_gray && !has_alpha => {
            let mut out = alloc_zeroed::<rgb::Gray<u8>>(alloc_pref, true, pixel_count)?;
            yuv_convert::yuv400_to_rgbx_strip::<u8, rgb::Gray<u8>>(
                y_view.as_slice(),
                y_view.stride(),
                buffer_width,
                0,
                buffer_height,
                yuv_range,
                8,
                &mut out,
            );
            from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
        }
        (ChromaSampling::Monochrome, _) if has_alpha => {
            let mut out = alloc_filled(
                alloc_pref,
                true,
                Rgba {
                    r: 0u8,
                    g: 0,
                    b: 0,
                    a: 255,
                },
                pixel_count,
            )?;
            yuv_convert::yuv400_to_rgbx_strip::<u8, Rgba<u8>>(
                y_view.as_slice(),
                y_view.stride(),
                buffer_width,
                0,
                buffer_height,
                yuv_range,
                8,
                &mut out,
            );
            from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
        }
        (ChromaSampling::Monochrome, _) => {
            let mut out = alloc_zeroed::<Rgb<u8>>(alloc_pref, true, pixel_count)?;
            yuv_convert::yuv400_to_rgbx_strip::<u8, Rgb<u8>>(
                y_view.as_slice(),
                y_view.stride(),
                buffer_width,
                0,
                buffer_height,
                yuv_range,
                8,
                &mut out,
            );
            from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
        }
        (ChromaSampling::Cs444, ResolvedMatrix::Identity) => {
            let b_view = planes
                .u()
                .ok_or_else(|| at!(Error::Malformed("Identity content missing plane 1 (B)")))?;
            let r_view = planes
                .v()
                .ok_or_else(|| at!(Error::Malformed("Identity content missing plane 2 (R)")))?;
            let limited = matches!(yuv_range, YuvRange::Limited);
            let map = |v: u8| -> u8 {
                if limited {
                    let c = u32::from(v.saturating_sub(16)).min(219);
                    ((c * 255 + 109) / 219) as u8
                } else {
                    v
                }
            };
            let rows = y_view
                .rows()
                .zip(b_view.rows())
                .zip(r_view.rows())
                .take(buffer_height);
            if has_alpha {
                let mut out: Vec<Rgba<u8>> = vec_with_capacity(alloc_pref, true, pixel_count)?;
                for ((g_row, b_row), r_row) in rows {
                    for x in 0..buffer_width {
                        out.push(Rgba {
                            r: map(r_row[x]),
                            g: map(g_row[x]),
                            b: map(b_row[x]),
                            a: 255,
                        });
                    }
                }
                from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
            } else {
                let mut out: Vec<Rgb<u8>> = vec_with_capacity(alloc_pref, true, pixel_count)?;
                for ((g_row, b_row), r_row) in rows {
                    for x in 0..buffer_width {
                        out.push(Rgb {
                            r: map(r_row[x]),
                            g: map(g_row[x]),
                            b: map(b_row[x]),
                        });
                    }
                }
                from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
            }
        }
        (_, ResolvedMatrix::Identity) => {
            return Err(at!(Error::Unsupported(
                "matrix_coefficients=0 (identity/GBR) requires 4:4:4 chroma; \
                 subsampled identity has no defined reconstruction"
            )));
        }
        (sampling, _) => {
            let u_view = planes
                .u()
                .ok_or_else(|| at!(Error::Malformed("decoded frame missing U plane")))?;
            let v_view = planes
                .v()
                .ok_or_else(|| at!(Error::Malformed("decoded frame missing V plane")))?;
            let matrix: YuvMatrix = resolved
                .to_our()
                .expect("identity guarded before planar conversion");
            if has_alpha {
                let mut out = alloc_filled(
                    alloc_pref,
                    true,
                    Rgba {
                        r: 0u8,
                        g: 0,
                        b: 0,
                        a: 255,
                    },
                    pixel_count,
                )?;
                match sampling {
                    ChromaSampling::Cs420 => yuv_convert::yuv420_to_rgba8_strip(
                        y_view.as_slice(),
                        y_view.stride(),
                        u_view.as_slice(),
                        u_view.stride(),
                        v_view.as_slice(),
                        v_view.stride(),
                        buffer_width,
                        buffer_height,
                        0,
                        buffer_height,
                        yuv_range,
                        matrix,
                        &mut out,
                    ),
                    ChromaSampling::Cs422 => yuv_convert::yuv422_to_rgba8_strip(
                        y_view.as_slice(),
                        y_view.stride(),
                        u_view.as_slice(),
                        u_view.stride(),
                        v_view.as_slice(),
                        v_view.stride(),
                        buffer_width,
                        0,
                        buffer_height,
                        yuv_range,
                        matrix,
                        &mut out,
                    ),
                    ChromaSampling::Cs444 => yuv_convert::yuv444_to_rgba8_strip(
                        y_view.as_slice(),
                        y_view.stride(),
                        u_view.as_slice(),
                        u_view.stride(),
                        v_view.as_slice(),
                        v_view.stride(),
                        buffer_width,
                        0,
                        buffer_height,
                        yuv_range,
                        matrix,
                        &mut out,
                    ),
                    ChromaSampling::Monochrome => unreachable!(),
                }
                from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
            } else {
                let result = match sampling {
                    ChromaSampling::Cs420 => yuv_convert::yuv420_to_rgb8(
                        y_view.as_slice(),
                        y_view.stride(),
                        u_view.as_slice(),
                        u_view.stride(),
                        v_view.as_slice(),
                        v_view.stride(),
                        buffer_width,
                        buffer_height,
                        yuv_range,
                        matrix,
                    ),
                    ChromaSampling::Cs422 => yuv_convert::yuv422_to_rgb8(
                        y_view.as_slice(),
                        y_view.stride(),
                        u_view.as_slice(),
                        u_view.stride(),
                        v_view.as_slice(),
                        v_view.stride(),
                        buffer_width,
                        buffer_height,
                        yuv_range,
                        matrix,
                    ),
                    ChromaSampling::Cs444 => yuv_convert::yuv444_to_rgb8(
                        y_view.as_slice(),
                        y_view.stride(),
                        u_view.as_slice(),
                        u_view.stride(),
                        v_view.as_slice(),
                        v_view.stride(),
                        buffer_width,
                        buffer_height,
                        yuv_range,
                        matrix,
                    ),
                    ChromaSampling::Monochrome => unreachable!(),
                };
                PixelBuf::from_imgvec(
                    result,
                    native_spec(zenpixels::SampleLayout::RGB8).color().clone(),
                )
                .map_err(|_| at!(Error::OutOfMemory))?
            }
        }
    };

    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

    if needs_crop {
        image = crop_image(image, display_width, display_height, alloc_pref)?;
    }

    if let Some(alpha_frame) = alpha {
        check_alpha_dims(&alpha_frame, display_width, display_height)?;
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

fn convert_16bit(
    primary: Frame,
    alpha: Option<Frame>,
    info: &NativeImageInfo,
    resolved: ResolvedMatrix,
    native_gray: bool,
    alloc_pref: AllocPref,
    stop: &(impl Stop + ?Sized),
) -> Result<PixelBuf> {
    let Planes::Depth16(planes) = primary.planes() else {
        return Err(at!(Error::Decode {
            code: -1,
            msg: "Expected 16-bit planes",
        }));
    };
    let y_view = planes.y();
    let buffer_width = y_view.width();
    let buffer_height = y_view.height();
    let display_width = info.width as usize;
    let display_height = info.height as usize;
    let needs_crop = buffer_width != display_width || buffer_height != display_height;
    let has_alpha = alpha.is_some();
    let yuv_range = to_our_yuv_range(info.color_range);
    let bit_depth = info.bit_depth;
    let pixel_count = buffer_width
        .checked_mul(buffer_height)
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let (bw, bh) = (buffer_width as u32, buffer_height as u32);

    let mut image = match (info.chroma_sampling, resolved) {
        (ChromaSampling::Monochrome, _) if native_gray && !has_alpha => {
            let mut out = alloc_zeroed::<rgb::Gray<u16>>(alloc_pref, true, pixel_count)?;
            yuv_convert::yuv400_to_rgbx_strip::<u16, rgb::Gray<u16>>(
                y_view.as_slice(),
                y_view.stride(),
                buffer_width,
                0,
                buffer_height,
                yuv_range,
                bit_depth,
                &mut out,
            );
            from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
        }
        (ChromaSampling::Monochrome, _) if has_alpha => {
            let mut out = alloc_zeroed::<Rgba<u16>>(alloc_pref, true, pixel_count)?;
            yuv_convert::yuv400_to_rgbx_strip::<u16, Rgba<u16>>(
                y_view.as_slice(),
                y_view.stride(),
                buffer_width,
                0,
                buffer_height,
                yuv_range,
                bit_depth,
                &mut out,
            );
            from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
        }
        (ChromaSampling::Monochrome, _) => {
            let mut out = alloc_zeroed::<Rgb<u16>>(alloc_pref, true, pixel_count)?;
            yuv_convert::yuv400_to_rgbx_strip::<u16, Rgb<u16>>(
                y_view.as_slice(),
                y_view.stride(),
                buffer_width,
                0,
                buffer_height,
                yuv_range,
                bit_depth,
                &mut out,
            );
            from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
        }
        (ChromaSampling::Cs444, ResolvedMatrix::Identity) => {
            let b_view = planes
                .u()
                .ok_or_else(|| at!(Error::Malformed("Identity content missing plane 1 (B)")))?;
            let r_view = planes
                .v()
                .ok_or_else(|| at!(Error::Malformed("Identity content missing plane 2 (R)")))?;
            let limited = matches!(yuv_range, YuvRange::Limited);
            let max = (1u32 << bit_depth) - 1;
            let smin = 16u32 << (bit_depth - 8);
            let span = 219u32 << (bit_depth - 8);
            let map = |v: u16| -> u16 {
                if limited {
                    let c = u32::from(v).saturating_sub(smin).min(span);
                    ((c * max + span / 2) / span) as u16
                } else {
                    v
                }
            };
            let rows = y_view
                .rows()
                .zip(b_view.rows())
                .zip(r_view.rows())
                .take(buffer_height);
            if has_alpha {
                let mut out: Vec<Rgba<u16>> = vec_with_capacity(alloc_pref, true, pixel_count)?;
                for ((g_row, b_row), r_row) in rows {
                    for x in 0..buffer_width {
                        out.push(Rgba {
                            r: map(r_row[x]),
                            g: map(g_row[x]),
                            b: map(b_row[x]),
                            a: max as u16,
                        });
                    }
                }
                from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
            } else {
                let mut out: Vec<Rgb<u16>> = vec_with_capacity(alloc_pref, true, pixel_count)?;
                for ((g_row, b_row), r_row) in rows {
                    for x in 0..buffer_width {
                        out.push(Rgb {
                            r: map(r_row[x]),
                            g: map(g_row[x]),
                            b: map(b_row[x]),
                        });
                    }
                }
                from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
            }
        }
        (_, ResolvedMatrix::Identity) => {
            return Err(at!(Error::Unsupported(
                "matrix_coefficients=0 (identity/GBR) requires 4:4:4 chroma; \
                 subsampled identity has no defined reconstruction"
            )));
        }
        (sampling, _) => {
            let u_view = planes
                .u()
                .ok_or_else(|| at!(Error::Malformed("decoded frame missing U plane")))?;
            let v_view = planes
                .v()
                .ok_or_else(|| at!(Error::Malformed("decoded frame missing V plane")))?;
            let matrix = resolved
                .to_our()
                .expect("identity guarded before planar conversion");
            let our_sampling = match sampling {
                ChromaSampling::Cs420 => ChromaSubsampling::Cs420,
                ChromaSampling::Cs422 => ChromaSubsampling::Cs422,
                ChromaSampling::Cs444 => ChromaSubsampling::Cs444,
                ChromaSampling::Monochrome => unreachable!(),
            };
            if has_alpha {
                let mut out = alloc_zeroed::<Rgba<u16>>(alloc_pref, true, pixel_count)?;
                yuv_convert::yuv16_to_rgbx_strip::<Rgba<u16>>(
                    our_sampling,
                    y_view.as_slice(),
                    y_view.stride(),
                    u_view.as_slice(),
                    u_view.stride(),
                    v_view.as_slice(),
                    v_view.stride(),
                    buffer_width,
                    buffer_height,
                    0,
                    buffer_height,
                    yuv_range,
                    matrix,
                    bit_depth,
                    &mut out,
                );
                from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
            } else {
                let mut out = alloc_zeroed::<Rgb<u16>>(alloc_pref, true, pixel_count)?;
                yuv_convert::yuv16_to_rgbx_strip::<Rgb<u16>>(
                    our_sampling,
                    y_view.as_slice(),
                    y_view.stride(),
                    u_view.as_slice(),
                    u_view.stride(),
                    v_view.as_slice(),
                    v_view.stride(),
                    buffer_width,
                    buffer_height,
                    0,
                    buffer_height,
                    yuv_range,
                    matrix,
                    bit_depth,
                    &mut out,
                );
                from_pixels(out, bw, bh).map_err(|_| at!(Error::OutOfMemory))?
            }
        }
    };

    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

    scale_pixels_to_u16(&mut image, bit_depth);
    if needs_crop {
        image = crop_image(image, display_width, display_height, alloc_pref)?;
    }

    if let Some(alpha_frame) = alpha {
        check_alpha_dims(&alpha_frame, display_width, display_height)?;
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
            bit_depth,
            info.premultiplied_alpha,
        )?;
        if info.premultiplied_alpha {
            return Ok(image);
        }
    }

    if bit_depth < 16 {
        state_widened_depth(&mut image, bit_depth, bit_depth);
    }

    Ok(image)
}

/// Verify every decoded grid tile has uniform dimensions and pixel format.
pub(super) fn check_grid_tile_uniformity(
    expected: &mut Option<(u32, u32, PixelFormat)>,
    tile: &PixelBuf,
) -> Result<()> {
    match expected {
        None => {
            *expected = Some((tile.width(), tile.height(), tile.format().clone()));
            Ok(())
        }
        Some((w, h, fmt)) => {
            if tile.width() != *w || tile.height() != *h {
                return Err(at!(Error::Malformed(
                    "grid tiles decoded to non-uniform dimensions"
                )));
            }
            if tile.format() != fmt {
                return Err(at!(Error::Malformed(
                    "grid tiles decoded to non-uniform pixel formats"
                )));
            }
            Ok(())
        }
    }
}

/// Stitch one horizontal row of decoded grid tiles into a strip buffer.
pub(super) fn stitch_tile_row(
    tiles: &[PixelBuf],
    output_width: u32,
    strip_h: u32,
    strip_desc: &PixelFormat,
) -> Result<PixelBuf> {
    let Some(first) = tiles.first() else {
        return Err(at!(Error::Malformed("grid row has no tiles")));
    };
    let first_fmt = first.format();
    if first_fmt.layout() != strip_desc.layout() {
        return Err(at!(Error::Malformed(
            "grid tile pixel layout does not match strip format"
        )));
    }
    for tile in tiles {
        if tile.format() != first_fmt {
            return Err(at!(Error::Malformed(
                "grid tiles decoded to non-uniform pixel formats"
            )));
        }
    }
    let bpp = strip_desc.layout().bytes_per_pixel();
    let mut strip = PixelBuf::new(output_width, strip_h, strip_desc.clone())
        .map_err(|_| at!(Error::OutOfMemory))?;
    {
        let mut sm = strip.as_view_mut();
        for py in 0..strip_h {
            let dst_row = sm.row_mut(py);
            let mut x_offset = 0usize;
            for tile in tiles {
                let tile_w = tile.width() as usize;
                let actual_w = tile_w.min((output_width as usize).saturating_sub(x_offset));
                if actual_w != 0 && py < tile.height() {
                    let tile_slice = tile.as_view();
                    let src = tile_slice.row(py);
                    let copy_bytes = actual_w * bpp;
                    let dst_start = x_offset * bpp;
                    dst_row[dst_start..dst_start + copy_bytes].copy_from_slice(&src[..copy_bytes]);
                }
                x_offset += tile_w;
            }
        }
    }
    Ok(strip)
}

/// Apply optional negotiated strip reduction, re-attaching source origin & HDR.
pub(super) fn finalize_strip(
    strip: PixelBuf,
    strip_target: Option<&PixelFormat>,
    source_color: &zencodec::decode::SourceColor,
) -> Result<PixelBuf> {
    let origin = source_color.color_origin();
    let hdr = hdr_for_source(source_color);
    let tagged = strip.with_origin(origin.clone()).with_hdr(hdr.clone());
    if let Some(target) = strip_target {
        let converted = apply_strip_reduction(tagged, target.clone()).ok_or_else(|| {
            at!(Error::Decode {
                code: -1,
                msg: "negotiated strip conversion failed after its plan was probed",
            })
        })?;
        Ok(converted.with_origin(origin).with_hdr(hdr))
    } else {
        Ok(tagged)
    }
}

/// Build [`crate::detect::AvifProbe`] from `SparseAvifMeta` and an already-read
/// AV1 OBU item (primary item or tile 0), matching `crate::detect::probe` with
/// zero additional I/O.
pub(super) fn build_avif_probe(
    meta: &SparseAvifMeta,
    primary_obu: &[u8],
    has_animation: bool,
) -> Option<crate::detect::AvifProbe> {
    use crate::detect::{
        AvifProbe, ChromaSampling as DetectChroma, Confidence, QualityEstimate, Recommendation,
    };

    let av1 = AV1Metadata::parse_av1_bitstream(primary_obu).ok()?;
    let has_alpha = meta.has_alpha();
    let has_icc_profile = matches!(
        meta.color_info(),
        Some(zenavif_parse::ColorInformation::IccProfile(_))
    );
    let (color_primaries, transfer_characteristics, matrix_coefficients, full_range) =
        match meta.nclx_color_info() {
            Some(zenavif_parse::ColorInformation::Nclx {
                color_primaries: cp,
                transfer_characteristics: tc,
                matrix_coefficients: mc,
                full_range: fr,
            }) => (Some(*cp as u8), Some(*tc as u8), Some(*mc as u8), Some(*fr)),
            _ => (None, None, None, None),
        };

    let width = av1.max_frame_width.get();
    let height = av1.max_frame_height.get();
    let bit_depth = av1.bit_depth;
    let profile = av1.seq_profile;
    let monochrome = av1.monochrome;
    let cs = av1.chroma_subsampling;
    let chroma_sampling = if monochrome {
        DetectChroma::Monochrome
    } else if cs.horizontal && cs.vertical {
        DetectChroma::Yuv420
    } else if cs.horizontal {
        DetectChroma::Yuv422
    } else {
        DetectChroma::Yuv444
    };

    let lossless = av1.lossless;
    let quality = av1.base_q_idx.map(|qp| {
        let estimated_quality = if qp == 0 {
            100.0
        } else {
            let q = qp as f32;
            let base = 100.0 - (q * 100.0 / 255.0);
            (base * (1.0 + 0.3 * (1.0 - base / 100.0))).clamp(1.0, 100.0)
        };
        QualityEstimate {
            quantizer: qp,
            estimated_quality,
            confidence: Confidence::FromFrameHeader,
        }
    });

    let mut recommendations = Vec::new();
    if lossless != Some(true)
        && let Some(ref q) = quality
    {
        if q.estimated_quality > 85.0 {
            recommendations.push(Recommendation::ReduceQuality);
        }
        if q.estimated_quality < 30.0 {
            recommendations.push(Recommendation::AvoidReencoding);
        }
    }
    if chroma_sampling == DetectChroma::Yuv444 && !monochrome && lossless != Some(true) {
        recommendations.push(Recommendation::UseChromaSubsampling);
    }
    if bit_depth > 8 {
        let is_hdr = transfer_characteristics
            .map(|tc| tc == 16 || tc == 18)
            .unwrap_or(false);
        if !is_hdr {
            recommendations.push(Recommendation::ReduceBitDepth);
        }
    }

    Some(AvifProbe {
        width,
        height,
        bit_depth,
        profile,
        monochrome,
        chroma_sampling,
        has_alpha,
        has_animation,
        lossless,
        quality,
        color_primaries,
        transfer_characteristics,
        matrix_coefficients,
        full_range,
        has_icc_profile,
        recommendations,
    })
}

/// Build [`DecodeDetails`] (including optional source-encoding probe, measured
/// reconstructed HDR light levels, gain-map, and depth-map extensions)
/// matching `AvifDecoder::decode_inner`.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_decode_details(
    job: &AvifDecodeJob,
    mut final_info: ImageInfo,
    avif_probe: Option<crate::detect::AvifProbe>,
    reconstructed_cll: Option<(u16, u16)>,
    reconstructed_gm: Option<PixelBuf>,
    gain_map: Option<AvifGainMap>,
    depth_map: Option<AvifDepthMap>,
) -> Result<DecodeDetails> {
    if let Some(ref probe) = avif_probe {
        final_info = final_info.with_source_encoding_details(probe.clone());
    }
    let mastering = final_info.source_color.mastering_display;
    let base_width = final_info.width;
    let base_height = final_info.height;
    let base_has_alpha = final_info.has_alpha;
    let base_bit_depth = final_info.source_color.bit_depth.unwrap_or(8);
    let mut details = DecodeDetails::new(final_info);
    if let Some(probe) = avif_probe {
        details.source_encoding = Some(Box::new(probe));
    }
    if let Some((max_cll, max_fall)) = reconstructed_cll {
        let cll = zenpixels::hdr::ContentLightLevel::new(max_cll, max_fall);
        details.extensions.insert(cll);
        details
            .extensions
            .insert(zenpixels::HdrMetadata::new(Some(cll), mastering));
    }
    let stop: &dyn enough::Stop = match &job.pulse {
        Some(p) => p,
        None => &enough::Unstoppable,
    };
    let surface_components = match job.gain_map_render {
        GainMapRender::BaseOnly => job.extract_gain_map,
        GainMapRender::Components | GainMapRender::ReconstructHdr { .. } => true,
        _ => {
            return Err(at!(Error::InvalidParameters(
                "unrecognized GainMapRender mode".into()
            )));
        }
    };
    if surface_components
        && let Some(gm) = gain_map
        && let Some(metadata) = convert_gain_map_info(&gm)
    {
        let gm_pixels = if let Some(gm_buf) = reconstructed_gm {
            gm_buf
        } else {
            let cfg = job.effective_config();
            let base_pixels = u64::from(base_width).saturating_mul(u64::from(base_height));
            let base_bpp: u64 = if reconstructed_cll.is_some() {
                16
            } else if base_bit_depth > 8 {
                if base_has_alpha { 8 } else { 6 }
            } else if base_has_alpha {
                4
            } else {
                3
            };
            let base_mem = base_pixels.saturating_mul(base_bpp);
            let gm_cfg =
                prepare_gain_map_config(&gm, base_pixels, base_mem, 0, false, &job.limits, &cfg)?;
            decode_gain_map_pixels(&gm.gain_map_data, &gm_cfg, stop)?
        };
        let gain = zencodec::decode::DecodedGainMap::try_new(gm_pixels, metadata.clone())
            .map_err(|_| at!(Error::Malformed("invalid gain-map pixels")))?;
        details.extensions.insert(gain);
        let source = zencodec::gainmap::GainMapSource::new(
            gm.gain_map_data,
            zencodec::ImageFormat::Avif,
            metadata,
        );
        details.extensions.insert(source);
    }
    if job.extract_gain_map
        && let Some(dm) = depth_map
    {
        details.extensions.insert(dm);
    }
    Ok(details)
}

/// Finalized whole-image buffer plus optional HDR light-level and decoded gain-map outputs.
pub(super) struct FinalizedImage {
    pub pixels: PixelBuf,
    pub reconstructed_cll: Option<(u16, u16)>,
    pub reconstructed_gm: Option<PixelBuf>,
}

/// Complete whole-image decode + HDR reconstruction / negotiation + orientation
/// bake from already-decoded primary (+ optional alpha) or grid tile pixels.
#[allow(clippy::too_many_arguments)]
pub(super) fn finalize_whole_image(
    job: &AvifDecodeJob,
    pixels: PixelBuf,
    native_info: &NativeImageInfo,
    preferred: &[PixelFormat],
    reconstruct_headroom: Option<Option<f32>>,
    stop: &dyn Stop,
) -> Result<FinalizedImage> {
    let pixels = set_cicp_on_pixels(pixels, native_info);
    let pixels = attach_source_color_context(pixels, native_info);
    let mono_source = native_info.monochrome && !native_info.has_alpha;
    let mut reconstructed_cll = None;
    let mut reconstructed_gm = None;
    let pixels = if let Some(target_headroom) = reconstruct_headroom {
        let cfg = job.effective_config();
        let will_bake_orientation = super::orientation::will_auto_orient(job.orientation)
            && !super::orientation::intrinsic_orientation(native_info).is_identity();
        let (hdr, cll, gm_buf) = reconstruct_hdr_pixels(
            pixels,
            native_info,
            target_headroom,
            &cfg,
            &job.limits,
            will_bake_orientation,
            stop,
        )?;
        reconstructed_cll = Some(cll);
        reconstructed_gm = Some(gm_buf);
        hdr
    } else {
        negotiate_format(pixels, preferred, mono_source)
    };
    let (baked, _orientation, _w, _h) = bake_orientation(pixels, native_info, job.orientation)?;
    Ok(FinalizedImage {
        pixels: baked,
        reconstructed_cll,
        reconstructed_gm,
    })
}

/// Parse EXIF payload safely, dropping malformed EXIF identically to `ManagedAvifDecoder::exif_for`.
pub(super) fn decode_exif_lenient(raw: &[u8]) -> Option<Vec<u8>> {
    parse_exif_payload(raw).ok().map(|s| s.to_vec())
}

// ============================================================================
// Part D: Random-access pull via `DecodeJob::push_decoder_from_source`
// ============================================================================

fn map_source_err(e: BoxedError) -> At<Error> {
    if let Some(se) = e.downcast_ref::<zencodec::source::SourceError>()
        && matches!(se, zencodec::source::SourceError::UnexpectedEof { .. })
    {
        return at!(Error::UnexpectedEof("random-access source hit EOF"));
    }
    at!(Error::Io(e.to_string()))
}

fn read_box_header_from_source(
    source: &mut dyn DynReadAt,
    offset: u64,
    total_len: Option<u64>,
) -> Result<BoxHeader> {
    let mut hdr = [0u8; 16];
    source
        .read_exact_at(offset, &mut hdr[..8])
        .map_err(map_source_err)?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    if size32 == 1 {
        source
            .read_exact_at(
                offset
                    .checked_add(8)
                    .ok_or_else(|| at!(Error::Malformed("offset overflow")))?,
                &mut hdr[8..16],
            )
            .map_err(map_source_err)?;
        parse_box_header(&hdr, offset, total_len).map_err(|e| e.map_error(Error::Parse))
    } else {
        parse_box_header(&hdr[..8], offset, total_len).map_err(|e| e.map_error(Error::Parse))
    }
}

fn read_planned_from_source(
    source: &mut dyn DynReadAt,
    plan: &PlannedItemRead,
    alloc_pref: AllocPref,
) -> Result<Vec<u8>> {
    let mut buf = alloc_zeroed::<u8>(alloc_pref, true, plan.total_bytes)?;
    if plan.slices.len() == 1 {
        let s = plan.slices[0];
        if s.len > 0 {
            source
                .read_exact_at(s.file_offset, &mut buf[s.dst_start..s.dst_start + s.len])
                .map_err(map_source_err)?;
        }
    } else if !plan.slices.is_empty() {
        let mut reqs: Vec<(u64, &mut [u8])> = Vec::with_capacity(plan.slices.len());
        let mut rest = buf.as_mut_slice();
        let mut consumed = 0usize;
        for s in &plan.slices {
            let skip = s.dst_start - consumed;
            let (_, after_skip) = rest.split_at_mut(skip);
            let (slice, tail) = after_skip.split_at_mut(s.len);
            rest = tail;
            consumed = s.dst_start + s.len;
            if !slice.is_empty() {
                reqs.push((s.file_offset, slice));
            }
        }
        if !reqs.is_empty() {
            source.read_many_at(&mut reqs).map_err(map_source_err)?;
        }
    }
    Ok(buf)
}

#[allow(clippy::too_many_arguments)]
fn read_item_from_source(
    source: &mut dyn DynReadAt,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    alloc_pref: AllocPref,
) -> Result<Vec<u8>> {
    // Resolve total_len lazily only when an EOF-sized extent actually needs it.
    if location_needs_eof_bounds(loc) && total_len.is_none() {
        let len = source.len().map_err(map_source_err)?;
        check_input_limit(limits, len)?;
        *total_len = Some(len);
    }
    let plan = plan_item_read(loc, mdat_ranges, idat_range, *total_len, limits)?;
    read_planned_from_source(source, &plan, alloc_pref)
}

#[allow(clippy::too_many_arguments)]
fn read_seq_header_peek_from_source(
    source: &mut dyn DynReadAt,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    alloc_pref: AllocPref,
) -> Result<Option<AV1Metadata>> {
    if location_needs_eof_bounds(loc) && total_len.is_none() {
        let len = source.len().map_err(map_source_err)?;
        check_input_limit(limits, len)?;
        *total_len = Some(len);
    }
    let initial = plan_bounded_prefix_read(
        loc,
        mdat_ranges,
        idat_range,
        *total_len,
        limits,
        INITIAL_SEQ_HEADER_PEEK_BYTES,
    )?;
    let prefix = read_planned_from_source(source, &initial, alloc_pref)?;
    if let Ok(meta) = AV1Metadata::parse_sequence_header_prefix(&prefix) {
        return Ok(Some(meta));
    }
    if initial.total_bytes < INITIAL_SEQ_HEADER_PEEK_BYTES {
        return Ok(None);
    }
    let full_plan = plan_bounded_prefix_read(
        loc,
        mdat_ranges,
        idat_range,
        *total_len,
        limits,
        MAX_SEQ_HEADER_PEEK_BYTES,
    )?;
    if full_plan.total_bytes <= initial.total_bytes {
        return Ok(None);
    }
    let extended = read_planned_from_source(source, &full_plan, alloc_pref)?;
    Ok(AV1Metadata::parse_sequence_header_prefix(&extended).ok())
}

fn write_view_to_sink(
    sink: &mut dyn DecodeRowSink,
    y: u32,
    view: &PixelView<'_>,
) -> Result<(), SinkError> {
    let w = view.width();
    let total_h = view.height();
    let max_h = sink.max_buffer_rows().get();
    let format = view.format();
    let meta = RowMetadata::from_view(view);
    let bpp = format.layout().bytes_per_pixel();
    let row_bytes = w as usize * bpp;
    let mut offset = 0u32;
    while offset < total_h {
        let count = max_h.min(total_h - offset);
        let mut dst = sink.provide_buffer_with_metadata(
            BatchMeta::final_rows(y + offset),
            StripDimensions::new(w, count),
            format,
            &meta,
        )?;
        for r in 0..count {
            dst.row_mut(r)[..row_bytes].copy_from_slice(&view.row(offset + r)[..row_bytes]);
        }
        offset += count;
    }
    Ok(())
}

/// Entry point for [`AvifDecodeJob::push_decoder_from_source`].
pub(super) fn push_decoder_from_source(
    job: AvifDecodeJob,
    source: &mut dyn DynReadAt,
    sink: &mut dyn DecodeRowSink,
    preferred: &[PixelFormat],
) -> std::result::Result<OutputInfo, BoxedError> {
    push_decoder_from_source_inner(job, source, sink, preferred)
        .map_err(|e| Box::new(CodecError::of(e)) as BoxedError)
}

fn push_decoder_from_source_inner(
    job: AvifDecodeJob,
    source: &mut dyn DynReadAt,
    sink: &mut dyn DecodeRowSink,
    preferred: &[PixelFormat],
) -> Result<OutputInfo> {
    let stop: &dyn Stop = match &job.pulse {
        Some(p) => p,
        None => &enough::Unstoppable,
    };
    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

    let cfg = job.effective_config();
    validate_sparse_backend(&cfg)?;
    let parse_cfg = parse_config_from(&cfg);

    let mut total_len = source.len_hint();
    // When the caller sets an explicit `max_input_bytes` cap and the source
    // does not supply a length hint, query `len()` up front so a decodable
    // prefix cannot bypass the full-input size limit.
    if job.limits.max_input_bytes.is_some() && total_len.is_none() {
        total_len = Some(source.len().map_err(map_source_err)?);
    }
    if let Some(len) = total_len {
        check_input_limit(&job.limits, len)?;
    }

    // 1. Walk top-level box headers only (8/16B each), skipping `mdat` & unknown boxes.
    let mut offset = 0u64;
    let mut ftyp_payload: Option<Vec<u8>> = None;
    let mut meta_payload: Option<(Vec<u8>, u64, u64)> = None;
    let mut mdat_ranges: Vec<MdatRange> = Vec::new();
    let mut box_index = 0usize;

    loop {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        if let Some(total) = total_len
            && offset >= total
        {
            break;
        }
        let header = match read_box_header_from_source(source, offset, total_len) {
            Ok(h) => h,
            Err(e) if matches!(e.error(), Error::UnexpectedEof(_)) && box_index > 0 => break,
            Err(e) => return Err(e),
        };
        if box_index == 0 && header.fourcc() != *b"ftyp" {
            return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                "'ftyp' box must occur first"
            ))));
        }
        box_index += 1;

        let payload_len = match header.payload_len(total_len) {
            Some(l) => l,
            None => {
                // `size == 0` (EOF-sized) box: ask source for total length.
                let len = source.len().map_err(map_source_err)?;
                check_input_limit(&job.limits, len)?;
                total_len = Some(len);
                header
                    .payload_len(total_len)
                    .ok_or_else(|| at!(Error::UnexpectedEof("EOF-sized box extends past EOF")))?
            }
        };
        let box_end = header
            .payload_offset()
            .checked_add(payload_len)
            .ok_or_else(|| at!(Error::Malformed("box end overflow")))?;
        check_input_limit(&job.limits, box_end)?;
        if let Some(total) = total_len
            && box_end > total
        {
            return Err(at!(Error::UnexpectedEof("box extends past EOF")));
        }

        if header.fourcc() == *b"ftyp" {
            let len_usize = usize::try_from(payload_len).map_err(|_| at!(Error::OutOfMemory))?;
            check_memory_limit(&job.limits, payload_len)?;
            let mut buf = alloc_zeroed::<u8>(cfg.alloc_pref, true, len_usize)?;
            if len_usize > 0 {
                source
                    .read_exact_at(header.payload_offset(), &mut buf)
                    .map_err(map_source_err)?;
            }
            ftyp_payload = Some(buf);
        } else if header.fourcc() == *b"meta" {
            if meta_payload.is_some() {
                return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "duplicate top-level meta box"
                ))));
            }
            let len_usize = usize::try_from(payload_len).map_err(|_| at!(Error::OutOfMemory))?;
            check_memory_limit(&job.limits, payload_len)?;
            let mut buf = alloc_zeroed::<u8>(cfg.alloc_pref, true, len_usize)?;
            if len_usize > 0 {
                source
                    .read_exact_at(header.payload_offset(), &mut buf)
                    .map_err(map_source_err)?;
            }
            meta_payload = Some((buf, header.offset(), header.payload_offset()));
        } else if header.fourcc() == *b"mdat" {
            mdat_ranges.push(MdatRange {
                payload_offset: header.payload_offset(),
                payload_len,
            });
        }

        offset = box_end;
        // Stop scanning as soon as `ftyp` and `meta` are both found!
        if ftyp_payload.is_some() && meta_payload.is_some() {
            break;
        }
        if header.is_eof_sized() {
            break;
        }
    }

    let ftyp = ftyp_payload.ok_or_else(|| {
        at!(Error::Parse(zenavif_parse::Error::InvalidData(
            "'ftyp' box must occur first"
        )))
    })?;
    let (meta_bytes, meta_offset, meta_payload_offset) = meta_payload.ok_or_else(|| {
        at!(Error::Parse(zenavif_parse::Error::InvalidData(
            "missing meta"
        )))
    })?;

    let mut meta = SparseAvifMeta::parse(&ftyp, &meta_bytes, meta_offset, &parse_cfg, stop)
        .map_err(|e| e.map_error(Error::Parse))?;
    let idat_range = meta.idat_range_in_meta().map(|(s, e)| IdatFileRange {
        payload_offset: meta_payload_offset.saturating_add(s as u64),
        payload_len: (e - s) as u64,
    });
    drop(ftyp);
    drop(meta_bytes);

    // If any participating item uses `FileRangeToEnd`, scan remaining top-level
    // box headers to learn `mdat` bounds (still skipping payloads!).
    if any_item_needs_mdat_bounds(&meta, false) {
        loop {
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
            if let Some(total) = total_len
                && offset >= total
            {
                break;
            }
            let header = match read_box_header_from_source(source, offset, total_len) {
                Ok(h) => h,
                Err(e) if matches!(e.error(), Error::UnexpectedEof(_)) => break,
                Err(e) => return Err(e),
            };
            let payload_len = match header.payload_len(total_len) {
                Some(l) => l,
                None => {
                    let len = source.len().map_err(map_source_err)?;
                    check_input_limit(&job.limits, len)?;
                    total_len = Some(len);
                    header.payload_len(total_len).ok_or_else(|| {
                        at!(Error::UnexpectedEof("EOF-sized box extends past EOF"))
                    })?
                }
            };
            let box_end = header
                .payload_offset()
                .checked_add(payload_len)
                .ok_or_else(|| at!(Error::Malformed("box end overflow")))?;
            if header.fourcc() == *b"mdat" {
                mdat_ranges.push(MdatRange {
                    payload_offset: header.payload_offset(),
                    payload_len,
                });
            }
            offset = box_end;
            if header.is_eof_sized() {
                break;
            }
        }
    }

    // 2. Resolve grid descriptor (usually 8 bytes) if this is a grid image.
    if meta.is_grid() {
        reject_grid_alpha(&meta)?;
        if meta.grid_config().is_none() {
            let desc_loc = meta
                .grid_descriptor_extents()
                .ok_or_else(|| at!(Error::Malformed("missing grid descriptor extents")))?
                .clone();
            let grid_bytes = read_item_from_source(
                source,
                &desc_loc,
                &mdat_ranges,
                idat_range,
                &mut total_len,
                &job.limits,
                cfg.alloc_pref,
            )?;
            meta.resolve_grid(&grid_bytes)
                .map_err(|e| e.map_error(Error::Parse))?;
        }
    }

    // 3. If ReconstructHdr with gain map, read `tmap` (tiny) now.
    let reconstructing =
        matches!(job.gain_map_render, GainMapRender::ReconstructHdr { .. }) && meta.has_gain_map();
    if reconstructing
        && meta.gain_map_metadata().is_none()
        && let Some(tmap_loc) = meta.gain_map_tmap_extents().cloned()
    {
        let tmap_bytes = read_item_from_source(
            source,
            &tmap_loc,
            &mdat_ranges,
            idat_range,
            &mut total_len,
            &job.limits,
            cfg.alloc_pref,
        )?;
        meta.parse_gain_map_metadata(&tmap_bytes)
            .map_err(|e| e.map_error(Error::Parse))?;
    }

    // 4. Peek bounded AV1 sequence header ONLY if `meta` lacked `ispe`, `av1C`, or `colr`.
    let av1_meta = if needs_av1_seq_header_peek(&meta) {
        let loc = if meta.is_grid() {
            meta.tile_extents(0)
                .ok_or_else(|| at!(Error::Malformed("grid has no tiles")))?
                .clone()
        } else {
            meta.primary_extents().clone()
        };
        read_seq_header_peek_from_source(
            source,
            &loc,
            &mdat_ranges,
            idat_range,
            &mut total_len,
            &job.limits,
            cfg.alloc_pref,
        )?
    } else {
        None
    };

    let probe_native = build_probe_native_info(&meta, av1_meta.as_ref(), None, None, None, None)?;
    let plan = build_decode_plan(&job, &meta, &probe_native, preferred)?;
    let mut av1 = SparseAv1Decoder::new(&cfg)?;

    // 5. Whole-image path for `ReconstructHdr` or orientation bake.
    if plan.will_bake || plan.reconstruct_headroom.is_some() {
        let gain_map = if plan.reconstruct_headroom.is_some() {
            let gm_loc = meta
                .gain_map_extents()
                .ok_or_else(|| at!(Error::Malformed("missing gain map extents")))?
                .clone();
            let gm_bytes = read_item_from_source(
                source,
                &gm_loc,
                &mdat_ranges,
                idat_range,
                &mut total_len,
                &job.limits,
                cfg.alloc_pref,
            )?;
            let gm_meta = meta
                .gain_map_metadata()
                .ok_or_else(|| at!(Error::Malformed("missing gain map metadata")))?
                .clone();
            Some(AvifGainMap {
                metadata: gm_meta,
                gain_map_data: gm_bytes,
                alt_color_info: meta.gain_map_color_info().cloned(),
            })
        } else {
            None
        };

        let (pixels, native_info) = if meta.is_grid() {
            let grid = meta
                .grid_config()
                .ok_or_else(|| at!(Error::Malformed("missing grid config")))?
                .clone();
            let cols = grid.columns as usize;
            let mut tile_images = Vec::with_capacity(meta.grid_tile_count());
            for i in 0..meta.grid_tile_count() {
                stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                let loc = meta
                    .tile_extents(i)
                    .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
                    .clone();
                let bytes = read_item_from_source(
                    source,
                    &loc,
                    &mdat_ranges,
                    idat_range,
                    &mut total_len,
                    &job.limits,
                    cfg.alloc_pref,
                )?;
                let frame = av1.decode_frame(&bytes, "Failed to decode grid tile", stop)?;
                let (tile_px, _) =
                    av1.convert_frame(&meta, frame, None, false, None, None, None, None, stop)?;
                tile_images.push(tile_px);
            }
            let stitched = crate::decoder_managed::grid::stitch_tile_images(
                tile_images,
                cols,
                grid.output_width as usize,
                grid.output_height as usize,
                cfg.alloc_pref,
            )?;
            let mut info = probe_native;
            info.gain_map = gain_map;
            (stitched, info)
        } else {
            let primary_bytes = read_item_from_source(
                source,
                meta.primary_extents(),
                &mdat_ranges,
                idat_range,
                &mut total_len,
                &job.limits,
                cfg.alloc_pref,
            )?;
            let primary_frame =
                av1.decode_frame(&primary_bytes, "Failed to decode primary frame", stop)?;
            let alpha_frame = if let Some(alpha_loc) = meta.alpha_extents().cloned() {
                let alpha_bytes = read_item_from_source(
                    source,
                    &alpha_loc,
                    &mdat_ranges,
                    idat_range,
                    &mut total_len,
                    &job.limits,
                    cfg.alloc_pref,
                )?;
                Some(av1.decode_frame(&alpha_bytes, "Failed to decode alpha frame", stop)?)
            } else {
                None
            };
            av1.convert_frame(
                &meta,
                primary_frame,
                alpha_frame,
                plan.native_gray,
                None,
                None,
                gain_map,
                None,
                stop,
            )?
        };

        let final_buf = finalize_whole_image(
            &job,
            pixels,
            &native_info,
            preferred,
            plan.reconstruct_headroom,
            stop,
        )?
        .pixels;
        let out_fmt = final_buf.format().clone();
        let (w, h) = (final_buf.width(), final_buf.height());
        sink.begin(w, h, out_fmt.clone())
            .map_err(|e| at!(Error::Io(e.to_string())))?;
        let view = final_buf.as_view();
        write_view_to_sink(sink, 0, &view).map_err(|e| at!(Error::Io(e.to_string())))?;
        sink.finish().map_err(|e| at!(Error::Io(e.to_string())))?;
        return Ok(OutputInfo::full_decode(w, h, out_fmt)
            .with_orientation_applied(plan.orientation_applied));
    }

    // 6. Streaming Preserve path: Grid tile-row by tile-row.
    if meta.is_grid() {
        let grid = meta
            .grid_config()
            .ok_or_else(|| at!(Error::Malformed("missing grid config")))?
            .clone();
        let grid_rows = grid.rows as usize;
        let cols = grid.columns as usize;
        let out_w = grid.output_width;
        let out_h = grid.output_height;
        let source_color = native_source_color(&probe_native);
        let mut expected_tile: Option<(u32, u32, PixelFormat)> = None;
        let mut y_offset = 0u32;
        let mut began = false;
        let mut final_fmt = plan.output_format.clone();

        for row in 0..grid_rows {
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
            let mut row_tiles: Vec<PixelBuf> = Vec::with_capacity(cols);
            for col in 0..cols {
                let tile_idx = row * cols + col;
                let loc = meta
                    .tile_extents(tile_idx)
                    .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
                    .clone();
                let tile_bytes = read_item_from_source(
                    source,
                    &loc,
                    &mdat_ranges,
                    idat_range,
                    &mut total_len,
                    &job.limits,
                    cfg.alloc_pref,
                )?;
                let frame = av1.decode_frame(&tile_bytes, "Failed to decode grid tile", stop)?;
                let (tile_px, _) =
                    av1.convert_frame(&meta, frame, None, false, None, None, None, None, stop)?;
                check_grid_tile_uniformity(&mut expected_tile, &tile_px)?;
                row_tiles.push(tile_px);
            }

            let tile_h = row_tiles[0].height();
            let strip_h = tile_h.min(out_h.saturating_sub(y_offset));
            if strip_h == 0 {
                break;
            }
            let cicp_desc = descriptor_with_cicp(row_tiles[0].format(), &probe_native);
            let native_desc = spec_for_source(cicp_desc, &source_color);
            let strip = stitch_tile_row(&row_tiles, out_w, strip_h, &native_desc)?;
            let strip = finalize_strip(strip, plan.strip_target.as_ref(), &source_color)?;
            if !began {
                final_fmt = strip.format().clone();
                sink.begin(out_w, out_h, final_fmt.clone())
                    .map_err(|e| at!(Error::Io(e.to_string())))?;
                began = true;
            }
            let view = strip.as_view();
            write_view_to_sink(sink, y_offset, &view).map_err(|e| at!(Error::Io(e.to_string())))?;
            y_offset += strip_h;
        }
        if began {
            sink.finish().map_err(|e| at!(Error::Io(e.to_string())))?;
        }
        return Ok(OutputInfo::full_decode(out_w, out_h, final_fmt));
    }

    // 7. Streaming Preserve path: Single-frame via `StripConverter`.
    let primary_bytes = read_item_from_source(
        source,
        meta.primary_extents(),
        &mdat_ranges,
        idat_range,
        &mut total_len,
        &job.limits,
        cfg.alloc_pref,
    )?;
    let primary_frame = av1.decode_frame(&primary_bytes, "Failed to decode primary frame", stop)?;
    let alpha_frame = if let Some(alpha_loc) = meta.alpha_extents().cloned() {
        let alpha_bytes = read_item_from_source(
            source,
            &alpha_loc,
            &mdat_ranges,
            idat_range,
            &mut total_len,
            &job.limits,
            cfg.alloc_pref,
        )?;
        Some(av1.decode_frame(&alpha_bytes, "Failed to decode alpha frame", stop)?)
    } else {
        None
    };

    let (mut converter, frame_info) = av1.frame_to_strip_converter(
        &meta,
        primary_frame,
        alpha_frame,
        plan.native_gray,
        None,
        None,
        None,
        None,
        stop,
    )?;
    let source_color = native_source_color(&frame_info);
    let native_desc = spec_for_source(converter.descriptor(), &source_color);
    let strip_target = negotiate_strip_descriptor(&native_desc, preferred);
    let out_fmt = strip_target.clone().unwrap_or_else(|| native_desc.clone());
    let w = converter.display_width() as u32;
    let h = converter.display_height() as u32;
    let strip_h = converter.optimal_strip_height() as u32;

    sink.begin(w, h, out_fmt.clone())
        .map_err(|e| at!(Error::Io(e.to_string())))?;

    let mut y_offset = 0u32;
    while y_offset < h {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        let batch_h = strip_h.min(h - y_offset);
        let mut strip_buf =
            PixelBuf::new(w, batch_h, native_desc.clone()).map_err(|_| at!(Error::OutOfMemory))?;
        converter.convert_strip(y_offset as usize, batch_h as usize, &mut strip_buf)?;
        let out_strip = finalize_strip(strip_buf, strip_target.as_ref(), &source_color)?;
        let view = out_strip.as_view();
        write_view_to_sink(sink, y_offset, &view).map_err(|e| at!(Error::Io(e.to_string())))?;
        y_offset += batch_h;
    }

    sink.finish().map_err(|e| at!(Error::Io(e.to_string())))?;
    Ok(OutputInfo::full_decode(w, h, out_fmt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stitch_tile_row_rejects_mismatched_tile_formats() {
        let tile16 = PixelBuf::new(4, 4, PixelFormat::RGB16_SRGB).unwrap();
        let tile8 = PixelBuf::new(4, 4, PixelFormat::RGB8_SRGB).unwrap();
        let err = stitch_tile_row(&[tile16, tile8], 8, 4, &PixelFormat::RGB16_SRGB)
            .expect_err("mixed 16-bit and 8-bit tiles must error instead of panicking");
        assert!(
            matches!(err.error(), Error::Malformed(_)),
            "expected Malformed error, got {err}"
        );
    }

    #[test]
    fn check_grid_tile_uniformity_rejects_mismatched_formats() {
        let tile16 = PixelBuf::new(4, 4, PixelFormat::RGB16_SRGB).unwrap();
        let tile8 = PixelBuf::new(4, 4, PixelFormat::RGB8_SRGB).unwrap();
        let mut expected = None;
        check_grid_tile_uniformity(&mut expected, &tile16).unwrap();
        let err = check_grid_tile_uniformity(&mut expected, &tile8)
            .expect_err("mixed tile formats must be rejected");
        assert!(
            matches!(err.error(), Error::Malformed(_)),
            "expected Malformed error, got {err}"
        );
    }
}
