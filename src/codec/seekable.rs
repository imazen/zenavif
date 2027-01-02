//! Shared sparse AVIF decoding primitives and random-access pull decoding
//! ([`DecodeJob::push_decoder_from_source`](zencodec::decode::DecodeJob::push_decoder_from_source)).
//!
//! Reads only top-level ISOBMFF box headers (8/16 bytes), `ftyp`, `meta`, and
//! the exact item / tile byte ranges needed for the decode — skipping `mdat`
//! payloads during box discovery and never reading unrequested metadata,
//! animation tracks, or auxiliary items.

#![forbid(unsafe_code)]

use enough::Stop;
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
use super::info::{apply_decode_policy, apply_decode_policy_to_native, convert_native_info};
use super::negotiate::{
    apply_strip_reduction, negotiate_format, negotiate_strip_descriptor, wants_gray_output,
};
use super::orientation::{
    apply_reported_orientation, bake_orientation, intrinsic_orientation,
    reported_dims_and_orientation, will_auto_orient,
};
use crate::alloc_util::{AllocPref, alloc_zeroed};
use crate::convert::descriptor_with_cicp;
use crate::decoder_managed::cicp_map::color_fields_from_container;
use crate::decoder_managed::frame_backend::{Av1FrameBackend, DecodedAv1Frame};
use crate::decoder_managed::frame_convert::{ContainerProps, FrameConvertOpts, FrameSupplements};
pub(super) use crate::decoder_managed::grid::{GridRowStripStitcher, check_grid_tile_count};
use crate::error::{Error, Result};
use crate::image::{
    AvifDepthMap, AvifGainMap, ChromaSampling, ColorPrimaries, ColorRange,
    ImageInfo as NativeImageInfo, MatrixCoefficients, TransferCharacteristics,
};
use crate::strip_convert::StripConverter;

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
        crate::DecodeBackend::Zenav1Aom => Ok(()),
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

/// Push an `MdatRange` while preserving ascending `(payload_offset, payload_len)`
/// order for `O(log M)` `partition_point` lookups without instantiating
/// `core::slice::sort::unstable` for `MdatRange`.
pub(super) fn push_mdat_range(mdat_ranges: &mut Vec<MdatRange>, range: MdatRange) {
    mdat_ranges.push(range);
    let mut i = mdat_ranges.len() - 1;
    while i > 0
        && (
            mdat_ranges[i - 1].payload_offset,
            mdat_ranges[i - 1].payload_len,
        ) > (mdat_ranges[i].payload_offset, mdat_ranges[i].payload_len)
    {
        mdat_ranges.swap(i - 1, i);
        i -= 1;
    }
}

fn enclosing_mdat_end(mdat_ranges: &[MdatRange], offset: u64) -> Result<Option<u64>> {
    let idx = mdat_ranges.partition_point(|m| m.payload_offset <= offset);
    let Some(mdat) = idx.checked_sub(1).and_then(|i| mdat_ranges.get(i)) else {
        return Ok(None);
    };
    let end = mdat
        .payload_offset
        .checked_add(mdat.payload_len)
        .ok_or_else(|| {
            at!(Error::Parse(zenavif_parse::Error::InvalidData(
                "mdat end overflow"
            )))
        })?;
    Ok((offset >= mdat.payload_offset && offset < end).then_some(end))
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
            if let Some(end) = enclosing_mdat_end(mdat_ranges, *offset)? {
                if let Some(total) = total_len
                    && end > total
                {
                    return Err(at!(Error::UnexpectedEof("mdat extent extends past EOF")));
                }
                return Ok((*offset, end - *offset));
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
        ExtentSource::FileRangeToEndSlice {
            anchor_offset,
            offset,
            max_len,
        } => {
            if let Some(end) = enclosing_mdat_end(mdat_ranges, *anchor_offset)? {
                if *offset < *anchor_offset || *offset >= end {
                    return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                        "iloc item_offset extent exceeds referenced item bounds"
                    ))));
                }
                if let Some(total) = total_len
                    && end > total
                {
                    return Err(at!(Error::UnexpectedEof("mdat extent extends past EOF")));
                }
                let avail = end - *offset;
                let len = match max_len {
                    Some(req) => {
                        if *req > avail {
                            return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                                "iloc item_offset extent exceeds referenced item bounds"
                            ))));
                        }
                        *req
                    }
                    None => avail,
                };
                return Ok((*offset, len));
            }
            let total = total_len
                .ok_or_else(|| at!(Error::UnexpectedEof("unknown length for EOF-sized extent")))?;
            if *offset > total {
                return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "extent offset past EOF"
                ))));
            }
            let avail = total - *offset;
            let len = match max_len {
                Some(req) => {
                    if *req > avail {
                        return Err(at!(Error::UnexpectedEof("extent extends past EOF")));
                    }
                    *req
                }
                None => avail,
            };
            Ok((*offset, len))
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

/// Validate and plan all file slices (optionally capped at `max_bytes` for
/// `a1lx` progressive layer reads) BEFORE allocating any buffer.
pub(super) fn plan_item_read_with_limit(
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: Option<u64>,
    limits: &ResourceLimits,
    max_bytes: Option<u64>,
) -> Result<PlannedItemRead> {
    match max_bytes {
        Some(limit) => {
            let max_usize = usize::try_from(limit).unwrap_or(usize::MAX);
            plan_bounded_prefix_read(loc, mdat_ranges, idat_range, total_len, limits, max_usize)
        }
        None => plan_item_read(loc, mdat_ranges, idat_range, total_len, limits),
    }
}

pub(super) fn check_location_to_end_bounds(
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    total_len: Option<u64>,
) -> Result<()> {
    for &(anchor, req_end) in loc.to_end_anchor_bounds() {
        if let Some(end) = enclosing_mdat_end(mdat_ranges, anchor)? {
            if let Some(total) = total_len
                && end > total
            {
                return Err(at!(Error::UnexpectedEof("mdat extent extends past EOF")));
            }
            if req_end > end {
                return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "iloc item_offset extent exceeds referenced item bounds"
                ))));
            }
        } else {
            let total = total_len
                .ok_or_else(|| at!(Error::UnexpectedEof("unknown length for EOF-sized extent")))?;
            if req_end > total {
                return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "iloc item_offset extent exceeds referenced item bounds"
                ))));
            }
        }
    }
    Ok(())
}

/// Validate and plan all file slices for `loc` BEFORE allocating any buffer.
pub(super) fn plan_item_read(
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: Option<u64>,
    limits: &ResourceLimits,
) -> Result<PlannedItemRead> {
    check_location_to_end_bounds(loc, mdat_ranges, total_len)?;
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
    check_location_to_end_bounds(loc, mdat_ranges, total_len)?;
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

/// Whether `location` contains any [`ExtentSource::FileRangeToEnd`] extent
/// or inherited `ToEnd` anchor bounds.
pub(super) fn location_needs_eof_bounds(loc: &ItemLocation) -> bool {
    !loc.to_end_anchor_bounds().is_empty()
        || loc.extents().iter().any(|e| {
            matches!(
                e,
                ExtentSource::FileRangeToEnd { .. } | ExtentSource::FileRangeToEndSlice { .. }
            )
        })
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
            .any(|i| meta.tile_extents(i).is_some_and(location_needs_eof_bounds))
        || (0..meta.overlay_layer_count()).any(|i| {
            meta.overlay_layer(i).is_some_and(|layer| {
                location_needs_eof_bounds(layer.primary_extents())
                    || layer.alpha_extents().is_some_and(location_needs_eof_bounds)
                    || (0..layer.grid_tile_count())
                        .any(|t| layer.tile_extents(t).is_some_and(location_needs_eof_bounds))
            })
        });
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
        && !meta.is_overlay()
        && meta.pre_transforms().is_empty()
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
    if meta.is_overlay() {
        for i in 0..meta.overlay_layer_count() {
            let layer = meta.overlay_layer(i)?;
            if layer.is_grid() {
                for t in 0..layer.grid_tile_count() {
                    let loc = layer.tile_extents(t)?;
                    let end = max_end_offset_of(loc, mdat_ranges, idat_range, total_len)?;
                    required_end = required_end.max(end);
                }
            } else {
                let end =
                    max_end_offset_of(layer.primary_extents(), mdat_ranges, idat_range, total_len)?;
                required_end = required_end.max(end);
                if let Some(alpha) = layer.alpha_extents() {
                    let a_end = max_end_offset_of(alpha, mdat_ranges, idat_range, total_len)?;
                    required_end = required_end.max(a_end);
                }
            }
        }
    } else if meta.is_grid() {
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
    let has_dims = if meta.is_overlay() {
        meta.overlay_config()
            .is_some_and(|o| o.output_width > 0 && o.output_height > 0)
            || meta.spatial_extents().is_some()
    } else if meta.is_grid() {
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
    apply_clean_aperture: bool,
    exif: Option<Vec<u8>>,
    xmp: Option<Vec<u8>>,
    gain_map: Option<AvifGainMap>,
    depth_map: Option<AvifDepthMap>,
) -> Result<NativeImageInfo> {
    let (width, height) = if let Some(ovl) = meta.overlay_config() {
        (ovl.output_width, ovl.output_height)
    } else if let Some(grid) = meta.grid_config()
        && grid.output_width > 0
        && grid.output_height > 0
    {
        (grid.output_width, grid.output_height)
    } else if !meta.is_grid()
        && (meta.operating_point().is_some()
            || meta.layer_selector().is_some_and(|l| l.layer_id != 0xFFFF))
        && let Some(ispe) = meta.spatial_extents()
    {
        (ispe.width, ispe.height)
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

    let (ovl_depth, ovl_chroma) = if meta.is_overlay() {
        crate::overlay::overlay_composite_depth_and_chroma(
            av1c,
            (0..meta.overlay_layer_count()).map(|i| {
                meta.overlay_layer(i)
                    .and_then(|l| l.av1_config().or_else(|| l.tile_av1_config()))
                    .map(std::borrow::Cow::Borrowed)
            }),
        )
    } else {
        (None, None)
    };

    let bit_depth = ovl_depth
        .or_else(|| av1c.map(|c| c.bit_depth))
        .or_else(|| av1_meta.map(|m| m.bit_depth))
        .unwrap_or(8);

    let chroma_sampling = if let Some(ovl_cs) = ovl_chroma {
        ovl_cs
    } else if let Some(c) = av1c {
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

    let (color_primaries, transfer_characteristics, icc_profile) = color_fields_from_container(
        meta.nclx_color_info(),
        meta.color_info(),
        fallback_primaries,
        fallback_transfer,
    );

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
                MatrixCoefficients(
                    u8::try_from(*matrix_coefficients).unwrap_or(MatrixCoefficients::UNKNOWN.0),
                ),
                if *full_range {
                    ColorRange::Full
                } else {
                    ColorRange::Limited
                },
            ),
            _ => (MatrixCoefficients::BT601, ColorRange::Full),
        }
    };

    let tx_chroma = if meta.is_overlay() {
        ChromaSampling::Cs444
    } else {
        chroma_sampling
    };
    let (width, height) = crate::overlay::apply_transforms_to_dims(
        width,
        height,
        meta.pre_transforms(),
        tx_chroma,
        apply_clean_aperture,
    )?;
    let (width, height, _) = crate::clap::CleanApertureCrop::resolve_dims(
        width,
        height,
        meta.clean_aperture().copied(),
        tx_chroma,
        apply_clean_aperture,
    )?;

    let has_alpha = if let Some(ovl) = meta.overlay_config() {
        meta.has_alpha()
            || ovl.canvas_fill_value[3] < u16::MAX
            || (0..meta.overlay_layer_count()).any(|i| {
                meta.overlay_layer(i).is_some_and(|l| {
                    l.alpha_extents().is_some() || l.alpha_tile_extents(0).is_some()
                })
            })
    } else {
        meta.has_alpha()
    };

    Ok(NativeImageInfo {
        width,
        height,
        bit_depth,
        has_alpha,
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
                    color_primaries,
                    transfer_characteristics,
                    ..
                }) => u8::try_from(*transfer_characteristics)
                    .ok()
                    .and_then(Transfer::from_cicp)
                    .and_then(|_| {
                        u8::try_from(*color_primaries)
                            .ok()
                            .and_then(Primaries::from_cicp)
                    }),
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
    stop: &(impl Stop + ?Sized),
) -> Result<DecodePlan> {
    let cfg = job.effective_config();
    let will_bake = will_auto_orient(job.orientation);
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
    let grid_rows = if meta.is_grid()
        && !will_bake
        && !meta.is_overlay()
        && meta.pre_transforms().is_empty()
        && reconstruct_headroom.is_none()
    {
        meta.grid_config().map(|g| g.rows)
    } else {
        None
    };
    job.check_streaming_decode_limits(
        native_info,
        cfg.prefer_8bit && (grid_rows.is_some() || meta.is_overlay()),
        grid_rows,
    )?;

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

    let native_gray = mono_source
        && reconstruct_headroom.is_none()
        && !meta.is_grid()
        && !meta.is_overlay()
        && icc_allows_native_gray(native_info)
        && wants_gray_output(preferred);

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
        let is_whole_image_non_overlay =
            !meta.is_overlay() && (will_bake || !meta.pre_transforms().is_empty());
        let whole_image_target =
            if !native_gray && mono_source && (is_whole_image_non_overlay || meta.is_overlay()) {
                super::negotiate::negotiate_whole_image_descriptor(
                    &native_strip_format,
                    &source_color,
                    preferred,
                    icc_allows_native_gray(native_info),
                )
            } else {
                None
            };
        let target = if !native_gray
            && mono_source
            && (is_whole_image_non_overlay
                || (meta.is_overlay()
                    && whole_image_target
                        .as_ref()
                        .is_some_and(|d| d.layout() == zenpixels::SampleLayout::GRAY8)
                    && crate::overlay::overlay_opaque_mono_covers_canvas(
                        meta,
                        cfg.apply_clean_aperture,
                        stop,
                    )?)) {
            whole_image_target
        } else {
            negotiate_strip_descriptor(&native_strip_format, preferred)
        };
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

/// Convert a decoded sparse-path AV1 frame via the shared [`Av1FrameBackend`] pipeline.
pub(super) fn convert_sparse_frame(
    meta: &SparseAvifMeta,
    primary: DecodedAv1Frame,
    alpha: Option<DecodedAv1Frame>,
    opts: FrameConvertOpts,
    gain_map: Option<AvifGainMap>,
    stop: &(impl Stop + ?Sized),
) -> Result<(PixelBuf, NativeImageInfo)> {
    Av1FrameBackend::convert_to_image(
        primary,
        alpha,
        ContainerProps::from_sparse(meta),
        FrameSupplements {
            gain_map,
            ..FrameSupplements::default()
        },
        opts,
        stop,
    )
}

/// Build a [`StripConverter`] from decoded sparse-path AV1 frames via the shared pipeline.
pub(super) fn sparse_frame_to_strip_converter(
    meta: &SparseAvifMeta,
    primary: DecodedAv1Frame,
    alpha: Option<DecodedAv1Frame>,
    opts: FrameConvertOpts,
    stop: &(impl Stop + ?Sized),
) -> Result<(StripConverter, NativeImageInfo)> {
    Av1FrameBackend::frame_to_strip_converter(
        primary,
        alpha,
        ContainerProps::from_sparse(meta),
        FrameSupplements::default(),
        opts,
        stop,
    )
}

/// Apply optional negotiated strip reduction, enforcing `max_memory_bytes`
/// if converting allocates a second strip buffer, and re-attach source origin & HDR.
pub(super) fn finalize_strip_budgeted(
    strip: PixelBuf,
    strip_target: Option<&PixelFormat>,
    source_color: &zencodec::decode::SourceColor,
    limits: &ResourceLimits,
) -> Result<PixelBuf> {
    if let Some(target) = strip_target
        && *target != *strip.format()
    {
        let cur_bytes = u64::from(strip.width())
            .saturating_mul(u64::from(strip.height()))
            .saturating_mul(strip.format().layout().bytes_per_pixel() as u64);
        let dst_bytes = u64::from(strip.width())
            .saturating_mul(u64::from(strip.height()))
            .saturating_mul(target.layout().bytes_per_pixel() as u64);
        check_memory_limit(limits, cur_bytes.saturating_add(dst_bytes))?;
    }
    finalize_strip(strip, strip_target, source_color)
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
            }) => (
                u8::try_from(*cp).ok(),
                u8::try_from(*tc).ok(),
                u8::try_from(*mc).ok(),
                Some(*fr),
            ),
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

pub(super) fn check_negotiate_memory_limit(
    limits: &ResourceLimits,
    pixels: &PixelBuf,
    preferred: &[PixelFormat],
    source_is_gray: bool,
) -> Result<()> {
    let is_neutral = (source_is_gray && pixels.format().layout() == zenpixels::SampleLayout::RGB16)
        .then(|| super::negotiate::can_collapse_neutral_rgb(pixels));
    let (peak_bytes, _) = super::negotiate::negotiate_peak_bytes_with_neutral(
        pixels.format(),
        pixels.width(),
        pixels.height(),
        preferred,
        source_is_gray,
        is_neutral,
    );
    check_memory_limit(limits, peak_bytes)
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
        check_negotiate_memory_limit(&job.limits, &pixels, preferred, mono_source)?;
        negotiate_format(pixels, preferred, mono_source)
    };
    if super::orientation::will_auto_orient(job.orientation)
        && !super::orientation::intrinsic_orientation(native_info).is_identity()
    {
        let cur_bytes = u64::from(pixels.width())
            .saturating_mul(u64::from(pixels.height()))
            .saturating_mul(pixels.format().layout().bytes_per_pixel() as u64);
        check_memory_limit(&job.limits, cur_bytes.saturating_mul(2))?;
    }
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
    crate::error::map_io_error(e)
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
    read_item_from_source_limited(
        source,
        loc,
        mdat_ranges,
        idat_range,
        total_len,
        limits,
        alloc_pref,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn read_item_for_layer(
    source: &mut dyn DynReadAt,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    alloc_pref: AllocPref,
    sel: &crate::layer_select::LayerSelection,
) -> Result<Vec<u8>> {
    let candidates = sel.a1lx_prefix_candidates()?;
    for &limit in &candidates {
        let buf = read_item_from_source_limited(
            source,
            loc,
            mdat_ranges,
            idat_range,
            total_len,
            limits,
            alloc_pref,
            Some(limit),
        )?;
        if sel.prefix_satisfies_target(&buf) {
            return Ok(buf);
        }
    }
    read_item_from_source(
        source,
        loc,
        mdat_ranges,
        idat_range,
        total_len,
        limits,
        alloc_pref,
    )
}

#[allow(clippy::too_many_arguments)]
fn read_item_from_source_limited(
    source: &mut dyn DynReadAt,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    alloc_pref: AllocPref,
    max_bytes: Option<u64>,
) -> Result<Vec<u8>> {
    // Resolve total_len lazily only when an EOF-sized extent actually needs it.
    if location_needs_eof_bounds(loc) && total_len.is_none() {
        let len = source.len().map_err(map_source_err)?;
        check_input_limit(limits, len)?;
        *total_len = Some(len);
    }
    let plan =
        plan_item_read_with_limit(loc, mdat_ranges, idat_range, *total_len, limits, max_bytes)?;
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
            push_mdat_range(
                &mut mdat_ranges,
                MdatRange {
                    payload_offset: header.payload_offset(),
                    payload_len,
                },
            );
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
                push_mdat_range(
                    &mut mdat_ranges,
                    MdatRange {
                        payload_offset: header.payload_offset(),
                        payload_len,
                    },
                );
            }
            offset = box_end;
            if header.is_eof_sized() {
                break;
            }
        }
    }

    // 2. Resolve grid or overlay descriptor if needed.
    if meta.is_overlay() {
        if meta.has_alpha() {
            return Err(at!(Error::Unsupported(
                "iovl overlay item with auxiliary alpha on the iovl itself is not supported",
            )));
        }
        if meta.overlay_config().is_none() {
            let desc_loc = meta
                .overlay_descriptor_extents()
                .ok_or_else(|| at!(Error::Malformed("missing iovl descriptor extents")))?
                .clone();
            let iovl_bytes = read_item_from_source(
                source,
                &desc_loc,
                &mdat_ranges,
                idat_range,
                &mut total_len,
                &job.limits,
                cfg.alloc_pref,
            )?;
            meta.resolve_overlay(&iovl_bytes)
                .map_err(|e| e.map_error(Error::Parse))?;
        }
        for i in 0..meta.overlay_layer_count() {
            let needs_grid_resolve = meta
                .overlay_layer(i)
                .is_some_and(|l| l.is_grid() && l.grid_config().is_none());
            if needs_grid_resolve {
                let desc_loc = meta
                    .overlay_layer(i)
                    .and_then(|l| l.grid_descriptor_extents())
                    .ok_or_else(|| at!(Error::Malformed("missing overlay grid descriptor")))?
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
                meta.overlay_layer_mut(i)
                    .ok_or_else(|| at!(Error::Malformed("overlay layer index out of bounds")))?
                    .resolve_grid(&grid_bytes)
                    .map_err(|e| e.map_error(Error::Parse))?;
            }
        }
    } else if meta.is_grid() {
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
        let loc = if meta.is_overlay() {
            let layer0 = meta
                .overlay_layer(0)
                .ok_or_else(|| at!(Error::Malformed("iovl overlay has no layers")))?;
            if layer0.is_grid() {
                layer0
                    .tile_extents(0)
                    .ok_or_else(|| at!(Error::Malformed("overlay grid has no tiles")))?
                    .clone()
            } else {
                layer0.primary_extents().clone()
            }
        } else if meta.is_grid() {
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

    let mut probe_native = build_probe_native_info(
        &meta,
        av1_meta.as_ref(),
        cfg.apply_clean_aperture,
        None,
        None,
        None,
        None,
    )?;
    apply_decode_policy_to_native(&mut probe_native, job.policy.as_ref());
    let plan = build_decode_plan(&job, &meta, &probe_native, preferred, stop)?;
    let mut av1 = Av1FrameBackend::new_for_managed(&cfg)?;
    let tile_opts = FrameConvertOpts {
        prefer_8bit: cfg.prefer_8bit,
        native_gray: false,
        apply_clean_aperture: false,
        alloc_pref: cfg.alloc_pref,
    };

    // 5. Whole-image path for `ReconstructHdr`, orientation bake, `iovl`, or `iden` pre-transforms.
    if plan.will_bake
        || plan.reconstruct_headroom.is_some()
        || meta.is_overlay()
        || !meta.pre_transforms().is_empty()
    {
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

        let (pixels, native_info) = if meta.is_overlay() {
            decode_overlay_from_source(
                source,
                &meta,
                &probe_native,
                &mdat_ranges,
                idat_range,
                &mut total_len,
                &job.limits,
                &cfg,
                &mut av1,
                gain_map,
                super::orientation::will_auto_orient(job.orientation),
                plan.reconstruct_headroom.is_some(),
                preferred,
                job.pulse.as_ref(),
                stop,
            )?
        } else if meta.is_grid() {
            let grid = meta
                .grid_config()
                .ok_or_else(|| at!(Error::Malformed("missing grid config")))?
                .clone();
            let rows = grid.rows as usize;
            let cols = grid.columns as usize;
            check_grid_tile_count(rows, cols, meta.grid_tile_count())?;
            let crop_plan = super::grid_crop::GridCropPlan::new_with_transforms(
                grid.output_width,
                grid.output_height,
                meta.pre_transforms(),
                meta.clean_aperture().copied(),
                probe_native.chroma_sampling,
                cfg.apply_clean_aperture,
                job.crop_hint,
            )?;
            let tile_subset = if job.crop_hint.is_some() || crop_plan.has_any_crop {
                let (tile_w, tile_h) = if let Some(ispe) = meta
                    .tile_spatial_extents()
                    .filter(|s| s.width > 0 && s.height > 0)
                {
                    (ispe.width, ispe.height)
                } else if let Some(ref m) = av1_meta {
                    (m.max_frame_width.get(), m.max_frame_height.get())
                } else if let Some(tile0_loc) = meta.tile_extents(0)
                    && let Some(m) = read_seq_header_peek_from_source(
                        source,
                        tile0_loc,
                        &mdat_ranges,
                        idat_range,
                        &mut total_len,
                        &job.limits,
                        cfg.alloc_pref,
                    )?
                {
                    (m.max_frame_width.get(), m.max_frame_height.get())
                } else {
                    (0, 0)
                };
                if tile_w > 0 && tile_h > 0 {
                    Some(crop_plan.tile_subset(rows, cols, tile_w, tile_h)?)
                } else {
                    None
                }
            } else {
                None
            };

            let mut stitcher = crate::decoder_managed::grid::GridOverlayStitcher::new(
                rows,
                cols,
                grid.output_width as usize,
                grid.output_height as usize,
                cfg.alloc_pref,
                job.limits.max_memory_bytes,
                0,
            )
            .with_native_gray(tile_opts.native_gray);
            if let Some(sub) = tile_subset {
                stitcher = stitcher.with_required_tile_dims(sub.tile_w, sub.tile_h);
            }
            let (row_range, col_range) = match tile_subset {
                Some(sub) => (sub.row_start..sub.row_end, sub.col_start..sub.col_end),
                None => (0..rows, 0..cols),
            };
            let tile_pulse = if av1.is_single_frame() {
                None
            } else {
                job.pulse.as_ref()
            };
            for row in row_range {
                for col in col_range.clone() {
                    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                    let tile_idx = row * cols + col;
                    let sel =
                        crate::layer_select::LayerSelection::from_sparse_tile(&meta, tile_idx)?;
                    let loc = meta
                        .tile_extents(tile_idx)
                        .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
                        .clone();
                    let bytes = read_item_for_layer(
                        source,
                        &loc,
                        &mdat_ranges,
                        idat_range,
                        &mut total_len,
                        &job.limits,
                        cfg.alloc_pref,
                        &sel,
                    )?;
                    let frame = av1.decode_frame_with_selection_pulse(
                        &bytes,
                        sel,
                        "Failed to decode grid tile",
                        tile_pulse,
                        stop,
                    )?;
                    let (tw, th, tbd, tmono) = frame.dims_depth_mono();
                    stitcher.precheck_decoded_tile_with_mono(
                        tw,
                        th,
                        tbd,
                        tmono,
                        tile_opts.prefer_8bit,
                    )?;
                    let (tile_px, tile_info) =
                        convert_sparse_frame(&meta, frame, None, tile_opts, None, stop)?;
                    stitcher.push_tile_at(row, col, tile_px, tile_info.chroma_sampling)?;
                }
            }
            let mut stitched = if tile_subset.is_some() {
                let fallback = super::grid_crop::grid_native_descriptor(
                    &probe_native,
                    cfg.prefer_8bit,
                    &native_source_color(&probe_native),
                );
                stitcher.finish_sparse(&fallback)?
            } else {
                stitcher.finish()?.0
            };
            if !meta.pre_transforms().is_empty() || crop_plan.clap_crop.is_some() {
                crate::overlay::check_iovl_transform_budget(
                    stitched.width(),
                    stitched.height(),
                    stitched.format().layout().bytes_per_pixel() as u64,
                    Some(probe_native.chroma_sampling),
                    meta.pre_transforms(),
                    crop_plan
                        .clap_crop
                        .and_then(|_| meta.clean_aperture().copied()),
                    None,
                    None,
                    cfg.apply_clean_aperture,
                    0,
                    job.limits.max_memory_bytes,
                )?;
            }
            if !meta.pre_transforms().is_empty() {
                stitched = crate::overlay::apply_pre_transforms(
                    stitched,
                    meta.pre_transforms(),
                    Some(probe_native.chroma_sampling),
                    cfg.apply_clean_aperture,
                    cfg.alloc_pref,
                    stop,
                )?;
            }
            if let Some(crop) = crop_plan.clap_crop {
                stitched = crop.apply(stitched, cfg.alloc_pref, stop)?;
            }
            let mut info = probe_native;
            info.width = stitched.width();
            info.height = stitched.height();
            info.gain_map = gain_map;
            (stitched, info)
        } else {
            let sel = crate::layer_select::LayerSelection::from_sparse_primary(&meta)?;
            let primary_bytes = read_item_for_layer(
                source,
                meta.primary_extents(),
                &mdat_ranges,
                idat_range,
                &mut total_len,
                &job.limits,
                cfg.alloc_pref,
                &sel,
            )?;
            let primary_frame = av1.decode_frame_with_selection_pulse(
                &primary_bytes,
                sel,
                "Failed to decode primary frame",
                job.pulse.as_ref(),
                stop,
            )?;
            let alpha_pulse = if av1.is_single_frame() {
                None
            } else {
                job.pulse.as_ref()
            };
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
                Some(av1.decode_frame_with_pulse(
                    &alpha_bytes,
                    "Failed to decode alpha frame",
                    alpha_pulse,
                    stop,
                )?)
            } else {
                None
            };
            let has_pre = !meta.pre_transforms().is_empty();
            let (mut pixels, mut info) = convert_sparse_frame(
                &meta,
                primary_frame,
                alpha_frame,
                FrameConvertOpts {
                    prefer_8bit: cfg.prefer_8bit,
                    native_gray: plan.native_gray,
                    apply_clean_aperture: cfg.apply_clean_aperture && !has_pre,
                    alloc_pref: cfg.alloc_pref,
                },
                gain_map,
                stop,
            )?;
            if has_pre {
                pixels = crate::overlay::apply_pre_transforms(
                    pixels,
                    meta.pre_transforms(),
                    Some(info.chroma_sampling),
                    cfg.apply_clean_aperture,
                    cfg.alloc_pref,
                    stop,
                )?;
                if cfg.apply_clean_aperture
                    && let Some(clap) = meta.clean_aperture().copied()
                {
                    let crop = crate::clap::CleanApertureCrop::resolve(
                        pixels.width(),
                        pixels.height(),
                        clap,
                        Some(info.chroma_sampling),
                    )?;
                    pixels = crop.apply(pixels, cfg.alloc_pref, stop)?;
                }
                info.width = pixels.width();
                info.height = pixels.height();
            }
            (pixels, info)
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
            .map_err(|e| crate::error::map_io_error(e))?;
        let view = final_buf.as_view();
        write_view_to_sink(sink, 0, &view).map_err(|e| crate::error::map_io_error(e))?;
        sink.finish().map_err(|e| crate::error::map_io_error(e))?;
        return Ok(OutputInfo::full_decode(w, h, out_fmt)
            .with_orientation_applied(plan.orientation_applied));
    }

    // 6. Streaming Preserve path: Grid tile-row by tile-row (with optional `crop_hint` culling).
    if meta.is_grid() {
        let grid = meta
            .grid_config()
            .ok_or_else(|| at!(Error::Malformed("missing grid config")))?
            .clone();
        let grid_rows = grid.rows as usize;
        let cols = grid.columns as usize;
        check_grid_tile_count(grid_rows, cols, meta.grid_tile_count())?;
        let coded_w = grid.output_width;
        let coded_h = grid.output_height;
        let crop_plan = super::grid_crop::GridCropPlan::new(
            coded_w,
            coded_h,
            meta.clean_aperture().copied(),
            probe_native.chroma_sampling,
            cfg.apply_clean_aperture,
            job.crop_hint,
        )?;
        let (out_w, out_h) = (crop_plan.stored_w, crop_plan.stored_h);
        let win_x = crop_plan.clap_crop.map_or(0, |c| c.x);
        let crop_y0 = crop_plan.clap_crop.map_or(0, |c| c.y);
        let crop_y1 = crop_plan.clap_crop.map_or(coded_h, |c| c.y + c.height);
        let source_color = native_source_color(&probe_native);
        let mut expected_tile: Option<(u32, u32, PixelFormat)> = None;
        let mut coded_y_offset = 0u32;
        let mut emitted_y = 0u32;
        let mut began = false;
        let mut final_fmt = plan.output_format.clone();

        let known_tile_dims = if job.crop_hint.is_some() || crop_plan.clap_crop.is_some() {
            if let Some(ispe) = meta
                .tile_spatial_extents()
                .filter(|s| s.width > 0 && s.height > 0)
            {
                Some((ispe.width, ispe.height))
            } else if let Some(ref m) = av1_meta {
                Some((m.max_frame_width.get(), m.max_frame_height.get()))
            } else if let Some(tile0_loc) = meta.tile_extents(0) {
                read_seq_header_peek_from_source(
                    source,
                    tile0_loc,
                    &mdat_ranges,
                    idat_range,
                    &mut total_len,
                    &job.limits,
                    cfg.alloc_pref,
                )?
                .map(|m| (m.max_frame_width.get(), m.max_frame_height.get()))
            } else {
                None
            }
        } else {
            None
        };
        let subset = known_tile_dims
            .map(|(tw, th)| crop_plan.tile_subset(grid_rows, cols, tw, th))
            .transpose()?;

        for row in 0..grid_rows {
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
            let strip = if let Some(sub) = subset
                && (row < sub.row_start || row >= sub.row_end)
            {
                let row_h = sub.tile_h.min(coded_h.saturating_sub(coded_y_offset));
                if row_h == 0 {
                    break;
                }
                let row_y0 = coded_y_offset;
                let row_y1 = row_y0 + row_h;
                coded_y_offset = row_y1;
                let ov_y0 = row_y0.max(crop_y0);
                let ov_y1 = row_y1.min(crop_y1);
                if ov_y0 >= ov_y1 {
                    continue;
                }
                let strip_h = ov_y1 - ov_y0;
                super::grid_crop::build_zero_grid_row_strip(
                    expected_tile.clone(),
                    &probe_native,
                    cfg.prefer_8bit,
                    out_w,
                    strip_h,
                    plan.strip_target.as_ref(),
                    &source_color,
                    &job.limits,
                )?
            } else {
                let col_range = match subset {
                    Some(sub) => sub.col_start..sub.col_end,
                    None => 0..cols,
                };
                let mut row_stitcher = GridRowStripStitcher::new(
                    grid_rows,
                    cols,
                    coded_w,
                    coded_h,
                    coded_y_offset,
                    crop_y0,
                    crop_y1,
                    win_x,
                    out_w,
                    job.limits.max_memory_bytes,
                )
                .with_native_gray(tile_opts.native_gray);
                if let Some(sub) = subset {
                    row_stitcher = row_stitcher.with_required_tile_dims(sub.tile_w, sub.tile_h);
                }
                let tile_pulse = if av1.is_single_frame() {
                    None
                } else {
                    job.pulse.as_ref()
                };
                for col in col_range {
                    stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                    let tile_idx = row * cols + col;
                    let sel =
                        crate::layer_select::LayerSelection::from_sparse_tile(&meta, tile_idx)?;
                    let loc = meta
                        .tile_extents(tile_idx)
                        .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
                        .clone();
                    let tile_bytes = read_item_for_layer(
                        source,
                        &loc,
                        &mdat_ranges,
                        idat_range,
                        &mut total_len,
                        &job.limits,
                        cfg.alloc_pref,
                        &sel,
                    )?;
                    let frame = av1.decode_frame_with_selection_pulse(
                        &tile_bytes,
                        sel,
                        "Failed to decode grid tile",
                        tile_pulse,
                        stop,
                    )?;
                    let (tw, th, tbd, tmono) = frame.dims_depth_mono();
                    row_stitcher.precheck_decoded_tile(
                        tw,
                        th,
                        tbd,
                        tmono,
                        tile_opts.prefer_8bit,
                    )?;
                    let (tile_px, _) =
                        convert_sparse_frame(&meta, frame, None, tile_opts, None, stop)?;
                    row_stitcher.push_tile_at(col, tile_px, &mut expected_tile, |fmt| {
                        spec_for_source(descriptor_with_cicp(fmt, &probe_native), &source_color)
                    })?;
                }
                let row_empty = row_stitcher.row_empty();
                let (next_y, maybe_strip) = row_stitcher.take_strip();
                coded_y_offset = next_y;
                if row_empty {
                    break;
                }
                let Some(strip) = maybe_strip else {
                    continue;
                };
                finalize_strip_budgeted(
                    strip,
                    plan.strip_target.as_ref(),
                    &source_color,
                    &job.limits,
                )?
            };

            let strip_h = strip.height();
            if !began {
                final_fmt = strip.format().clone();
                sink.begin(out_w, out_h, final_fmt.clone())
                    .map_err(|e| crate::error::map_io_error(e))?;
                began = true;
            }
            let view = strip.as_view();
            write_view_to_sink(sink, emitted_y, &view)
                .map_err(|e| crate::error::map_io_error(e))?;
            emitted_y += strip_h;
        }
        if began {
            sink.finish().map_err(|e| crate::error::map_io_error(e))?;
        }
        return Ok(OutputInfo::full_decode(out_w, out_h, final_fmt));
    }

    // 7. Streaming Preserve path: Single-frame via `StripConverter`.
    let sel = crate::layer_select::LayerSelection::from_sparse_primary(&meta)?;
    let primary_bytes = read_item_for_layer(
        source,
        meta.primary_extents(),
        &mdat_ranges,
        idat_range,
        &mut total_len,
        &job.limits,
        cfg.alloc_pref,
        &sel,
    )?;
    let primary_frame = av1.decode_frame_with_selection_pulse(
        &primary_bytes,
        sel,
        "Failed to decode primary frame",
        job.pulse.as_ref(),
        stop,
    )?;
    let alpha_pulse = if av1.is_single_frame() {
        None
    } else {
        job.pulse.as_ref()
    };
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
        Some(av1.decode_frame_with_pulse(
            &alpha_bytes,
            "Failed to decode alpha frame",
            alpha_pulse,
            stop,
        )?)
    } else {
        None
    };

    let (mut converter, mut frame_info) = sparse_frame_to_strip_converter(
        &meta,
        primary_frame,
        alpha_frame,
        FrameConvertOpts {
            prefer_8bit: cfg.prefer_8bit,
            native_gray: plan.native_gray,
            apply_clean_aperture: cfg.apply_clean_aperture,
            alloc_pref: cfg.alloc_pref,
        },
        stop,
    )?;
    apply_decode_policy_to_native(&mut frame_info, job.policy.as_ref());
    let source_color = native_source_color(&frame_info);
    let native_desc = spec_for_source(converter.descriptor(), &source_color);
    let strip_target = negotiate_strip_descriptor(&native_desc, preferred);
    let out_fmt = strip_target.clone().unwrap_or_else(|| native_desc.clone());
    let w = converter.display_width() as u32;
    let h = converter.display_height() as u32;
    let strip_h = converter.optimal_strip_height() as u32;

    sink.begin(w, h, out_fmt.clone())
        .map_err(|e| crate::error::map_io_error(e))?;

    let mut y_offset = 0u32;
    while y_offset < h {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        let batch_h = strip_h.min(h - y_offset);
        let mut strip_buf =
            PixelBuf::new(w, batch_h, native_desc.clone()).map_err(|_| at!(Error::OutOfMemory))?;
        converter.convert_strip(y_offset as usize, batch_h as usize, &mut strip_buf)?;
        let out_strip = finalize_strip(strip_buf, strip_target.as_ref(), &source_color)?;
        let view = out_strip.as_view();
        write_view_to_sink(sink, y_offset, &view).map_err(|e| crate::error::map_io_error(e))?;
        y_offset += batch_h;
    }

    sink.finish().map_err(|e| crate::error::map_io_error(e))?;
    Ok(OutputInfo::full_decode(w, h, out_fmt))
}

#[allow(clippy::too_many_arguments)]
fn decode_overlay_from_source(
    source: &mut dyn DynReadAt,
    meta: &SparseAvifMeta,
    probe_native: &NativeImageInfo,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    cfg: &crate::config::DecoderConfig,
    av1: &mut Av1FrameBackend,
    gain_map: Option<AvifGainMap>,
    bake_outer_orient: bool,
    reconstruct_hdr: bool,
    preferred: &[PixelFormat],
    job_pulse: Option<&zencodec::SharedPulse>,
    stop: &(impl Stop + ?Sized),
) -> Result<(PixelBuf, NativeImageInfo)> {
    use crate::pixel::PixelBufExt as _;

    let overlay = meta
        .overlay_config()
        .ok_or_else(|| at!(Error::Malformed("missing iovl overlay config")))?;
    let layer_count = meta.overlay_layer_count();
    let mut initial_has_alpha = false;
    let mut initial_output_16 = probe_native.bit_depth > 8;
    for i in 0..layer_count {
        let layer = meta
            .overlay_layer(i)
            .ok_or_else(|| at!(Error::Malformed("overlay layer index out of bounds")))?;
        if layer.alpha_extents().is_some() {
            initial_has_alpha = true;
        }
        if layer
            .av1_config()
            .or_else(|| layer.tile_av1_config())
            .is_some_and(|c| c.bit_depth > 8)
        {
            initial_output_16 = true;
        }
    }

    let hint = descriptor_with_cicp(&PixelFormat::RGB8_SRGB, probe_native);
    let mut canvas = crate::overlay::IovlCanvas::new(
        overlay.clone(),
        layer_count,
        Some(&hint),
        initial_has_alpha,
        initial_output_16,
        cfg.prefer_8bit,
        cfg.alloc_pref,
        limits.max_memory_bytes,
    )?;
    let mono_source =
        probe_native.monochrome && !canvas.canvas_fmt().layout().order().has_alpha_slot();
    crate::overlay::check_iovl_finalize_budget(
        overlay.output_width,
        overlay.output_height,
        canvas.canvas_fmt(),
        meta.pre_transforms(),
        meta.clean_aperture().copied(),
        meta.rotation(),
        meta.mirror(),
        cfg.apply_clean_aperture,
        bake_outer_orient,
        reconstruct_hdr,
        mono_source,
        preferred,
        None,
        limits.max_memory_bytes,
    )?;

    let props_fallback = ContainerProps::from_sparse(meta);
    let base_opts = FrameConvertOpts {
        prefer_8bit: cfg.prefer_8bit,
        native_gray: false,
        apply_clean_aperture: false,
        alloc_pref: cfg.alloc_pref,
    };

    for i in 0..layer_count {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        let layer = meta
            .overlay_layer(i)
            .ok_or_else(|| at!(Error::Malformed("overlay layer index out of bounds")))?;

        // Always validate container metadata/caps before off-canvas culling.
        if let Some(grid) = layer.grid_config() {
            if layer.alpha_extents().is_some() || layer.alpha_tile_extents(0).is_some() {
                return Err(at!(Error::Unsupported(
                    "grid overlay layer with alpha auxiliary items is not supported",
                )));
            }
            let tile_count = crate::decoder_managed::grid::check_grid_tile_count(
                grid.rows as usize,
                grid.columns as usize,
                layer.grid_tile_count(),
            )?;
            for t in 0..tile_count {
                let _ = crate::layer_select::LayerSelection::from_sparse_overlay_tile(layer, t)?;
            }
        } else {
            let _ = crate::layer_select::LayerSelection::from_sparse_overlay_layer(layer)?;
        }

        let raw_dims = layer
            .grid_config()
            .filter(|g| g.output_width > 0 && g.output_height > 0)
            .map(|g| (g.output_width, g.output_height))
            .or_else(|| layer.spatial_extents().map(|s| (s.width, s.height)));
        if let Some((rw, rh)) = raw_dims.filter(|&(w, h)| w > 0 && h > 0) {
            limits.check_dimensions(rw, rh).map_err(|_| {
                at!(Error::ImageTooLarge {
                    width: rw,
                    height: rh,
                })
            })?;
        }
        if crate::overlay::check_iovl_layer_preflight(
            overlay,
            i,
            raw_dims,
            layer
                .grid_config()
                .map(|g| (u32::from(g.rows), u32::from(g.columns))),
            layer.av1_config().or_else(|| layer.tile_av1_config()),
            layer.pre_transforms(),
            layer.clean_aperture().copied(),
            layer.rotation(),
            layer.mirror(),
            cfg.apply_clean_aperture,
            layer.alpha_extents().is_some(),
            probe_native.bit_depth,
            cfg.prefer_8bit,
            canvas.byte_len(),
            limits.max_memory_bytes,
        )? {
            continue;
        }

        let layer_props = ContainerProps::from_sparse_overlay_layer(layer, props_fallback);

        let (layer_px, layer_chroma) = if let Some(grid) = layer.grid_config().cloned() {
            let rows = grid.rows as usize;
            let cols = grid.columns as usize;
            let tile_count = crate::decoder_managed::grid::check_grid_tile_count(
                rows,
                cols,
                layer.grid_tile_count(),
            )?;
            let mut stitcher = crate::decoder_managed::grid::GridOverlayStitcher::new(
                rows,
                cols,
                grid.output_width as usize,
                grid.output_height as usize,
                cfg.alloc_pref,
                limits.max_memory_bytes,
                canvas.byte_len(),
            );
            let item_pulse = if av1.is_single_frame() {
                None
            } else {
                job_pulse
            };
            for t in 0..tile_count {
                stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                let tile_sel =
                    crate::layer_select::LayerSelection::from_sparse_overlay_tile(layer, t)?;
                let loc = layer
                    .tile_extents(t)
                    .ok_or_else(|| at!(Error::Malformed("overlay tile index out of bounds")))?;
                let bytes = read_item_for_layer(
                    source,
                    loc,
                    mdat_ranges,
                    idat_range,
                    total_len,
                    limits,
                    cfg.alloc_pref,
                    &tile_sel,
                )?;
                let frame = av1.decode_frame_with_selection_pulse(
                    &bytes,
                    tile_sel,
                    "Failed to decode overlay grid tile",
                    item_pulse,
                    stop,
                )?;
                let (tile_w, tile_h, tile_bd, _) = frame.dims_depth_mono();
                stitcher.precheck_decoded_tile(tile_w, tile_h, tile_bd, cfg.prefer_8bit)?;
                let (tile_px, tile_info) = Av1FrameBackend::convert_to_image(
                    frame,
                    None,
                    layer_props,
                    FrameSupplements::default(),
                    base_opts,
                    stop,
                )?;
                stitcher.push_tile(tile_px, tile_info.chroma_sampling)?;
            }
            stitcher.finish()?
        } else {
            let sel = crate::layer_select::LayerSelection::from_sparse_overlay_layer(layer)?;
            let primary_bytes = read_item_for_layer(
                source,
                layer.primary_extents(),
                mdat_ranges,
                idat_range,
                total_len,
                limits,
                cfg.alloc_pref,
                &sel,
            )?;
            let item_pulse = if av1.is_single_frame() {
                None
            } else {
                job_pulse
            };
            let p_frame = av1.decode_frame_with_selection_pulse(
                &primary_bytes,
                sel,
                "Failed to decode overlay layer",
                item_pulse,
                stop,
            )?;
            let a_frame = if let Some(a_loc) = layer.alpha_extents() {
                let a_bytes = read_item_from_source(
                    source,
                    a_loc,
                    mdat_ranges,
                    idat_range,
                    total_len,
                    limits,
                    cfg.alloc_pref,
                )?;
                Some(av1.decode_frame_with_pulse(
                    &a_bytes,
                    "Failed to decode overlay layer alpha",
                    item_pulse,
                    stop,
                )?)
            } else {
                None
            };
            let (p_w, p_h, p_bd, _) = p_frame.dims_depth_mono();
            crate::overlay::check_iovl_decoded_frame_budget(
                p_w,
                p_h,
                p_bd,
                a_frame.is_some(),
                cfg.prefer_8bit,
                canvas.byte_len(),
                limits.max_memory_bytes,
            )?;
            let (px, l_info) = Av1FrameBackend::convert_to_image(
                p_frame,
                a_frame,
                layer_props,
                FrameSupplements::default(),
                base_opts,
                stop,
            )?;
            (px, l_info.chroma_sampling)
        };

        let uncropped_layer_bytes = u64::from(layer_px.width())
            .saturating_mul(u64::from(layer_px.height()))
            .saturating_mul(layer_px.format().layout().bytes_per_pixel() as u64);
        check_memory_limit(
            limits,
            canvas.byte_len().saturating_add(uncropped_layer_bytes),
        )?;
        crate::overlay::check_iovl_transform_budget(
            layer_px.width(),
            layer_px.height(),
            layer_px.format().layout().bytes_per_pixel() as u64,
            Some(layer_chroma),
            layer.pre_transforms(),
            layer.clean_aperture().copied(),
            layer.rotation(),
            layer.mirror(),
            cfg.apply_clean_aperture,
            canvas.byte_len(),
            limits.max_memory_bytes,
        )?;

        let layer_px = crate::overlay::apply_pre_transforms(
            layer_px,
            layer.pre_transforms(),
            Some(layer_chroma),
            cfg.apply_clean_aperture,
            cfg.alloc_pref,
            stop,
        )?;
        let layer_px = crate::overlay::apply_outer_transform(
            layer_px,
            layer.clean_aperture().copied(),
            layer.rotation().copied(),
            layer.mirror().copied(),
            Some(layer_chroma),
            cfg.apply_clean_aperture,
            cfg.alloc_pref,
            stop,
        )?;
        let actual_layer_bytes = u64::from(layer_px.width())
            .saturating_mul(u64::from(layer_px.height()))
            .saturating_mul(layer_px.format().layout().bytes_per_pixel() as u64);
        check_memory_limit(limits, canvas.byte_len().saturating_add(actual_layer_bytes))?;
        canvas.composite_layer(i, &layer_px, limits.max_memory_bytes, stop)?;
    }

    let mut pixels = canvas.into_pixel_buf()?;
    let mono_source = probe_native.monochrome && !pixels.format().layout().order().has_alpha_slot();
    crate::overlay::check_iovl_finalize_budget(
        pixels.width(),
        pixels.height(),
        pixels.format(),
        meta.pre_transforms(),
        meta.clean_aperture().copied(),
        meta.rotation(),
        meta.mirror(),
        cfg.apply_clean_aperture,
        bake_outer_orient,
        reconstruct_hdr,
        mono_source,
        preferred,
        Some(&pixels),
        limits.max_memory_bytes,
    )?;
    if !meta.pre_transforms().is_empty() {
        pixels = crate::overlay::apply_pre_transforms(
            pixels,
            meta.pre_transforms(),
            None,
            cfg.apply_clean_aperture,
            cfg.alloc_pref,
            stop,
        )?;
    }
    if cfg.apply_clean_aperture
        && let Some(clap) = meta.clean_aperture().copied()
    {
        let crop =
            crate::clap::CleanApertureCrop::resolve(pixels.width(), pixels.height(), clap, None)?;
        pixels = crop.apply(pixels, cfg.alloc_pref, stop)?;
    }

    let mut info = probe_native.clone();
    info.width = pixels.width();
    info.height = pixels.height();
    info.has_alpha = pixels.format().layout().order().has_alpha_slot();
    info.gain_map = gain_map;
    let desc = descriptor_with_cicp(pixels.format(), &info);
    Ok((pixels.retag(desc), info))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_mdat_ranges_binary_search_extent_bounds() {
        let mut mdats = Vec::with_capacity(20_000);
        for i in 0..20_000u64 {
            push_mdat_range(
                &mut mdats,
                MdatRange {
                    payload_offset: i * 100 + 8,
                    payload_len: 64,
                },
            );
        }
        let target_anchor = 19_999 * 100 + 8;
        let resolved = resolve_extent_range(
            &ExtentSource::FileRangeToEnd {
                offset: target_anchor + 10,
            },
            &mdats,
            None,
            Some(2_100_000),
        )
        .unwrap();
        assert_eq!(resolved, (target_anchor + 10, 54));

        let err = resolve_extent_range(
            &ExtentSource::FileRangeToEndSlice {
                anchor_offset: target_anchor,
                offset: target_anchor + 10,
                max_len: Some(55),
            },
            &mdats,
            None,
            Some(2_100_000),
        )
        .unwrap_err();
        assert!(matches!(err.error(), Error::Parse(_)));
    }

    #[test]
    fn predict_reconstruct_hdr_format_does_not_truncate_u16_alt_cicp() {
        let native_info = NativeImageInfo {
            width: 16,
            height: 16,
            bit_depth: 8,
            color_primaries: ColorPrimaries::BT709,
            transfer_characteristics: TransferCharacteristics::SRGB,
            ..Default::default()
        };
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
        let tmap_meta = zenavif_parse::GainMapMetadata {
            is_multichannel: false,
            use_base_colour_space: false,
            backward_direction: false,
            base_hdr_headroom_n: 0,
            base_hdr_headroom_d: 1,
            alternate_hdr_headroom_n: 1,
            alternate_hdr_headroom_d: 1,
            channels: [channel; 3],
        };
        let primaries_overflow = zenavif_parse::ColorInformation::Nclx {
            color_primaries: 0x0109,
            transfer_characteristics: 16,
            matrix_coefficients: 9,
            full_range: false,
        };
        let err =
            predict_reconstruct_hdr_format(&native_info, &tmap_meta, Some(&primaries_overflow))
                .unwrap_err();
        assert!(
            matches!(err.error(), Error::Unsupported(_)),
            "expected Unsupported for out-of-range u16 alternate primaries, got {err}"
        );

        let transfer_overflow = zenavif_parse::ColorInformation::Nclx {
            color_primaries: 9,
            transfer_characteristics: 0x0110,
            matrix_coefficients: 9,
            full_range: false,
        };
        let err =
            predict_reconstruct_hdr_format(&native_info, &tmap_meta, Some(&transfer_overflow))
                .unwrap_err();
        assert!(
            matches!(err.error(), Error::Unsupported(_)),
            "expected Unsupported for out-of-range u16 alternate transfer, got {err}"
        );
    }
}
