//! True sans-I/O incremental AVIF decoder built on `zencodec-coroutine`.
//!
//! Walks top-level ISOBMFF box headers (8/16 bytes each), reads only `ftyp` and
//! `meta` (skipping `mdat`, `moov`, and unknown payloads during box discovery),
//! announces `MetadataUpdate::HeaderReady` before fetching `mdat` pixel
//! payloads, and then requests only the exact item / grid tile byte ranges
//! required for the decode.

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use enough::Stop;
use whereat::{At, at};
use zenavif_parse::{AV1Metadata, BoxHeader, ItemLocation, SparseAvifMeta, parse_box_header};
use zencodec::decode::{
    BatchMeta, BoxedError, DecodeDetails, DecodeRowSink, GainMapRender, IncrementalDecode, Input,
    InputRequest, MetadataUpdate, OutputInfo, Progress, StepError,
};
use zencodec::source::{AccessPattern, SourceError};
use zencodec::storage::BudgetError;
use zencodec::{CodecError, ImageInfo, ResourceLimits};
use zencodec_coroutine::{
    BoxedCoroutineDecoder, CoroutineContext, CoroutineDecoder, CoroutineError,
};
use zenpixels::{PixelBuf, PixelFormat};

use super::color::{native_source_color, spec_for_source};
use super::decode_job::AvifDecodeJob;
use super::seekable::{
    INITIAL_SEQ_HEADER_PEEK_BYTES, IdatFileRange, MAX_SEQ_HEADER_PEEK_BYTES, MdatRange,
    PlannedExtent, SparseAv1Decoder, any_item_needs_mdat_bounds, build_avif_probe,
    build_decode_details, build_decode_plan, build_probe_native_info, check_grid_tile_uniformity,
    check_input_limit, check_memory_limit, compute_streams_before_eof, decode_exif_lenient,
    finalize_strip, finalize_whole_image, location_needs_eof_bounds, needs_av1_seq_header_peek,
    parse_config_from, plan_bounded_prefix_read, plan_item_read, reject_grid_alpha,
    resolve_extent_range, stitch_tile_row, validate_sparse_backend,
};
use crate::alloc_util::{AllocPref, alloc_zeroed};
use crate::convert::descriptor_with_cicp;
use crate::error::Error;
use crate::image::{AvifDepthMap, AvifGainMap};

/// Per-read cap for uncontrolled incremental decoding (64 KiB).
const INCREMENTAL_INPUT_CAP: usize = 64 * 1024;

/// Maximum number of disjoint tile spans bundled into one `read_many_at` call.
/// Stays comfortably below `zencodec-coroutine`'s 64-span input index limit.
const MAX_BATCH_SPANS: usize = 32;

/// Sentinel for `known_total_len` atomic meaning total length has not been announced yet.
pub(super) const UNKNOWN_TOTAL_LEN: u64 = u64::MAX;

/// Sync any newly observed `input.total_len` from the driver into `total_len`
/// so known EOF bounds are enforced before allocating buffers.
pub(super) fn sync_known_total_len(known: &AtomicU64, total_len: &mut Option<u64>) {
    if total_len.is_none() {
        let v = known.load(Ordering::Acquire);
        if v != UNKNOWN_TOTAL_LEN {
            *total_len = Some(v);
        }
    }
}

/// Cached leading byte spans from a bounded AV1 sequence-header peek so the
/// full item read never re-requests those bytes.
pub(super) struct PeekPrefixCache {
    pub(super) spans: Vec<(u64, Vec<u8>)>,
}

/// Internal coroutine error bridged into `At<CodecError>` at the
/// `IncrementalDecode` boundary.
#[derive(Debug)]
pub(super) enum CoroutineCodecError {
    Native(At<Error>),
    Coroutine(CoroutineError),
}

impl fmt::Display for CoroutineCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Native(e) => e.fmt(f),
            Self::Coroutine(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for CoroutineCodecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(match self {
            Self::Native(e) => e,
            Self::Coroutine(e) => e,
        })
    }
}

impl From<CoroutineError> for CoroutineCodecError {
    fn from(err: CoroutineError) -> Self {
        Self::Coroutine(err)
    }
}

impl From<BudgetError> for CoroutineCodecError {
    fn from(err: BudgetError) -> Self {
        Self::Coroutine(err.into())
    }
}

impl From<At<Error>> for CoroutineCodecError {
    fn from(err: At<Error>) -> Self {
        Self::Native(err)
    }
}

pub(super) fn check_job_pulse(pulse: Option<&zencodec::SharedPulse>) -> Result<(), At<Error>> {
    if let Some(p) = pulse {
        p.check().map_err(|r| at!(Error::Cancelled(r)))?;
    }
    Ok(())
}

/// Read an arbitrary range `[offset .. offset + out.len()]` in chunks of at
/// most `chunk_cap` bytes so `CoroutineContext` never exceeds its input cap.
pub(super) async fn read_range_chunked(
    ctx: &mut CoroutineContext,
    offset: u64,
    out: &mut [u8],
    chunk_cap: usize,
    job_pulse: Option<&zencodec::SharedPulse>,
) -> Result<(), CoroutineCodecError> {
    let mut pos = 0usize;
    while pos < out.len() {
        check_job_pulse(job_pulse)?;
        let n = chunk_cap.min(out.len() - pos);
        let at_off = offset
            .checked_add(pos as u64)
            .ok_or_else(|| at!(Error::Malformed("input range offset overflow")))?;
        ctx.read_exact_at(at_off, &mut out[pos..pos + n]).await?;
        pos += n;
    }
    Ok(())
}

/// Read a single top-level ISOBMFF box header (8 bytes, plus 8 more only when
/// `size == 1`) without over-reading past EOF.
pub(super) async fn read_box_header_coro(
    ctx: &mut CoroutineContext,
    offset: u64,
    total_len: Option<u64>,
    job_pulse: Option<&zencodec::SharedPulse>,
) -> Result<BoxHeader, CoroutineCodecError> {
    check_job_pulse(job_pulse)?;
    let mut hdr = [0u8; 16];
    ctx.read_exact_at(offset, &mut hdr[..8]).await?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    if size32 == 1 {
        let ext_off = offset
            .checked_add(8)
            .ok_or_else(|| at!(Error::Malformed("box header offset overflow")))?;
        ctx.read_exact_at(ext_off, &mut hdr[8..16]).await?;
        parse_box_header(&hdr, offset, total_len)
            .map_err(|e| CoroutineCodecError::Native(e.map_error(Error::Parse)))
    } else {
        parse_box_header(&hdr[..8], offset, total_len)
            .map_err(|e| CoroutineCodecError::Native(e.map_error(Error::Parse)))
    }
}

/// Scan any remaining top-level box headers after `offset` to record `mdat`
/// payload bounds when any participating item uses `ExtentSource::FileRangeToEnd`.
pub(super) async fn scan_remaining_mdat_headers(
    ctx: &mut CoroutineContext,
    mut offset: u64,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    mdat_ranges: &mut Vec<MdatRange>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
) -> Result<(), CoroutineCodecError> {
    loop {
        check_job_pulse(job_pulse)?;
        sync_known_total_len(known_total, total_len);
        if let Some(total) = *total_len
            && offset >= total
        {
            break;
        }
        let header = match read_box_header_coro(ctx, offset, *total_len, job_pulse).await {
            Ok(h) => h,
            Err(CoroutineCodecError::Coroutine(CoroutineError::Source(
                SourceError::UnexpectedEof { .. },
            ))) => break,
            Err(e) => return Err(e),
        };
        sync_known_total_len(known_total, total_len);
        let payload_len = match header.payload_len(*total_len) {
            Some(l) => l,
            None => {
                let len = ctx.len().await?;
                check_input_limit(limits, len)?;
                *total_len = Some(len);
                header
                    .payload_len(*total_len)
                    .ok_or_else(|| at!(Error::UnexpectedEof("EOF-sized box extends past EOF")))?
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
    Ok(())
}

/// Execute a [`PlannedItemRead`] slice list into `buf`, optionally copying any
/// matching cached prefix spans and issuing batched `read_many_at` or chunked
/// `read_exact_at` for the remainder.
pub(super) async fn read_slices_into_buf(
    ctx: &mut CoroutineContext,
    slices: &[PlannedExtent],
    buf: &mut [u8],
    chunk_cap: usize,
    job_pulse: Option<&zencodec::SharedPulse>,
    mut peek_cache: Option<&mut Option<PeekPrefixCache>>,
) -> Result<(), CoroutineCodecError> {
    let mut file_slices: Vec<(u64, usize, usize)> = Vec::with_capacity(slices.len());
    for s in slices {
        let mut rem_off = s.file_offset;
        let mut rem_start = s.dst_start;
        let mut rem_len = s.len;
        if let Some(slot) = peek_cache.as_deref_mut()
            && let Some(cache) = slot.as_mut()
            && let Some(idx) = cache.spans.iter().position(|(off, _)| *off == rem_off)
        {
            let (_, cached) = cache.spans.remove(idx);
            let copy_n = cached.len().min(rem_len);
            buf[rem_start..rem_start + copy_n].copy_from_slice(&cached[..copy_n]);
            rem_off += copy_n as u64;
            rem_start += copy_n;
            rem_len -= copy_n;
            if cache.spans.is_empty() {
                *slot = None;
            }
        }
        if rem_len > 0 {
            file_slices.push((rem_off, rem_start, rem_len));
        }
    }

    let total_file_bytes: usize = file_slices.iter().map(|&(_, _, l)| l).sum();
    if file_slices.len() > 1
        && file_slices.len() <= MAX_BATCH_SPANS
        && total_file_bytes <= chunk_cap
    {
        check_job_pulse(job_pulse)?;
        let mut reqs: Vec<(u64, &mut [u8])> = Vec::with_capacity(file_slices.len());
        let mut rest = buf;
        let mut consumed = 0usize;
        for (off, start, len) in file_slices {
            let skip = start - consumed;
            let (_, after_skip) = rest.split_at_mut(skip);
            let (slice, tail) = after_skip.split_at_mut(len);
            rest = tail;
            consumed = start + len;
            reqs.push((off, slice));
        }
        ctx.read_many_at(&mut reqs).await?;
    } else {
        for (off, start, len) in file_slices {
            read_range_chunked(ctx, off, &mut buf[start..start + len], chunk_cap, job_pulse)
                .await?;
        }
    }
    Ok(())
}

/// Read an item's extents through `CoroutineContext`, validating known EOF and
/// memory limits BEFORE allocating, and reusing any cached `PeekPrefixCache`.
#[allow(clippy::too_many_arguments)]
async fn read_item_coro(
    ctx: &mut CoroutineContext,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    alloc_pref: AllocPref,
    chunk_cap: usize,
    job_pulse: Option<&zencodec::SharedPulse>,
    peek_cache: Option<&mut Option<PeekPrefixCache>>,
) -> Result<Vec<u8>, CoroutineCodecError> {
    sync_known_total_len(known_total, total_len);
    if location_needs_eof_bounds(loc) && total_len.is_none() {
        let len = ctx.len().await?;
        check_input_limit(limits, len)?;
        *total_len = Some(len);
    }
    let plan = plan_item_read(loc, mdat_ranges, idat_range, *total_len, limits)?;
    let mut buf = alloc_zeroed::<u8>(alloc_pref, true, plan.total_bytes)?;
    read_slices_into_buf(
        ctx,
        &plan.slices,
        &mut buf,
        chunk_cap,
        job_pulse,
        peek_cache,
    )
    .await?;
    Ok(buf)
}

/// Read all tiles for one horizontal grid row, batching them via `read_many_at`
/// when their combined payload fits inside `chunk_cap` and `MAX_BATCH_SPANS`.
#[allow(clippy::too_many_arguments)]
async fn read_tile_row_coro(
    ctx: &mut CoroutineContext,
    meta: &SparseAvifMeta,
    row: usize,
    cols: usize,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    alloc_pref: AllocPref,
    chunk_cap: usize,
    job_pulse: Option<&zencodec::SharedPulse>,
    peek_cache: &mut Option<PeekPrefixCache>,
) -> Result<Vec<Vec<u8>>, CoroutineCodecError> {
    sync_known_total_len(known_total, total_len);
    let mut single_extent_ranges: Vec<(u64, usize)> = Vec::with_capacity(cols);
    let mut can_batch = cols > 1 && cols <= MAX_BATCH_SPANS && peek_cache.is_none();
    let mut batch_bytes = 0usize;

    if can_batch {
        for col in 0..cols {
            let tile_idx = row * cols + col;
            let Some(loc) = meta.tile_extents(tile_idx) else {
                can_batch = false;
                break;
            };
            if loc.extents().len() != 1 {
                can_batch = false;
                break;
            }
            if location_needs_eof_bounds(loc) && total_len.is_none() {
                let len = ctx.len().await?;
                check_input_limit(limits, len)?;
                *total_len = Some(len);
            }
            let (off, len) =
                resolve_extent_range(&loc.extents()[0], mdat_ranges, idat_range, *total_len)?;
            let end = off
                .checked_add(len)
                .ok_or_else(|| at!(Error::Malformed("extent overflow")))?;
            check_input_limit(limits, end)?;
            let Some(len_usize) = usize::try_from(len).ok() else {
                can_batch = false;
                break;
            };
            let Some(next) = batch_bytes.checked_add(len_usize) else {
                can_batch = false;
                break;
            };
            if next > chunk_cap {
                can_batch = false;
                break;
            }
            batch_bytes = next;
            single_extent_ranges.push((off, len_usize));
        }
    }

    if can_batch {
        check_memory_limit(limits, batch_bytes as u64)?;
        check_job_pulse(job_pulse)?;
        let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(cols);
        for &(_, len) in &single_extent_ranges {
            buffers.push(alloc_zeroed::<u8>(alloc_pref, true, len)?);
        }
        {
            let mut reqs: Vec<(u64, &mut [u8])> = single_extent_ranges
                .iter()
                .zip(buffers.iter_mut())
                .filter(|&(&(_, len), _)| len > 0)
                .map(|(&(off, _), buf)| (off, buf.as_mut_slice()))
                .collect();
            if !reqs.is_empty() {
                ctx.read_many_at(&mut reqs).await?;
            }
        }
        return Ok(buffers);
    }

    let mut buffers = Vec::with_capacity(cols);
    for col in 0..cols {
        check_job_pulse(job_pulse)?;
        let tile_idx = row * cols + col;
        let loc = meta
            .tile_extents(tile_idx)
            .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
            .clone();
        let bytes = read_item_coro(
            ctx,
            &loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            limits,
            alloc_pref,
            chunk_cap,
            job_pulse,
            if row == 0 && col == 0 {
                Some(peek_cache)
            } else {
                None
            },
        )
        .await?;
        buffers.push(bytes);
    }
    Ok(buffers)
}

/// Strictly bounded AV1 Sequence Header peek (≤ `MAX_SEQ_HEADER_PEEK_BYTES`,
/// across single or multiple extents). NEVER falls back to reading the full
/// coded item before `HeaderReady`.
#[allow(clippy::too_many_arguments)]
async fn peek_av1_seq_header_bounded_coro(
    ctx: &mut CoroutineContext,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    alloc_pref: AllocPref,
    chunk_cap: usize,
    job_pulse: Option<&zencodec::SharedPulse>,
) -> Result<(Option<AV1Metadata>, Option<PeekPrefixCache>), CoroutineCodecError> {
    sync_known_total_len(known_total, total_len);
    if location_needs_eof_bounds(loc) && total_len.is_none() {
        let len = ctx.len().await?;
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
    if initial.total_bytes == 0 {
        return Ok((None, None));
    }
    let mut buf = alloc_zeroed::<u8>(alloc_pref, true, initial.total_bytes)?;
    read_slices_into_buf(ctx, &initial.slices, &mut buf, chunk_cap, job_pulse, None).await?;
    let mut cache = Some(PeekPrefixCache {
        spans: initial
            .slices
            .iter()
            .map(|s| {
                (
                    s.file_offset,
                    buf[s.dst_start..s.dst_start + s.len].to_vec(),
                )
            })
            .collect(),
    });
    if let Ok(parsed) = AV1Metadata::parse_sequence_header_prefix(&buf) {
        return Ok((Some(parsed), cache));
    }
    if initial.total_bytes < INITIAL_SEQ_HEADER_PEEK_BYTES {
        return Ok((None, cache));
    }

    // Stage 2: expand up to `MAX_SEQ_HEADER_PEEK_BYTES` (reusing stage-1 bytes).
    let extended = plan_bounded_prefix_read(
        loc,
        mdat_ranges,
        idat_range,
        *total_len,
        limits,
        MAX_SEQ_HEADER_PEEK_BYTES,
    )?;
    if extended.total_bytes <= initial.total_bytes {
        return Ok((None, cache));
    }
    let mut ext_buf = alloc_zeroed::<u8>(alloc_pref, true, extended.total_bytes)?;
    read_slices_into_buf(
        ctx,
        &extended.slices,
        &mut ext_buf,
        chunk_cap,
        job_pulse,
        Some(&mut cache),
    )
    .await?;
    let parsed = AV1Metadata::parse_sequence_header_prefix(&ext_buf).ok();
    let spans: Vec<(u64, Vec<u8>)> = extended
        .slices
        .iter()
        .map(|s| {
            (
                s.file_offset,
                ext_buf[s.dst_start..s.dst_start + s.len].to_vec(),
            )
        })
        .collect();
    Ok((parsed, Some(PeekPrefixCache { spans })))
}

/// Optional metadata & supplemental payloads loaded after pixel decode for
/// `DecodeDetails` (only when allowed by `DecodePolicy` or explicitly requested).
#[allow(clippy::too_many_arguments)]
async fn load_details_supplements_coro(
    ctx: &mut CoroutineContext,
    job: &AvifDecodeJob,
    meta: &mut SparseAvifMeta,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    alloc_pref: AllocPref,
    chunk_cap: usize,
    job_pulse: Option<&zencodec::SharedPulse>,
    existing_gain_map: Option<AvifGainMap>,
) -> Result<
    (
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<AvifGainMap>,
        Option<AvifDepthMap>,
    ),
    CoroutineCodecError,
> {
    let allow_exif = job.policy.as_ref().is_none_or(|p| p.resolve_exif(true));
    let allow_xmp = job.policy.as_ref().is_none_or(|p| p.resolve_xmp(true));

    let exif = if allow_exif && let Some(loc) = meta.exif_extents().cloned() {
        let raw = read_item_coro(
            ctx,
            &loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            &job.limits,
            alloc_pref,
            chunk_cap,
            job_pulse,
            None,
        )
        .await?;
        decode_exif_lenient(&raw)
    } else {
        None
    };

    let xmp = if allow_xmp && let Some(loc) = meta.xmp_extents().cloned() {
        Some(
            read_item_coro(
                ctx,
                &loc,
                mdat_ranges,
                idat_range,
                known_total,
                total_len,
                &job.limits,
                alloc_pref,
                chunk_cap,
                job_pulse,
                None,
            )
            .await?,
        )
    } else {
        None
    };

    let need_gain_map = job.extract_gain_map
        || matches!(
            job.gain_map_render,
            GainMapRender::Components | GainMapRender::ReconstructHdr { .. }
        );
    let gain_map = if let Some(gm) = existing_gain_map {
        Some(gm)
    } else if need_gain_map && meta.has_gain_map() {
        if meta.gain_map_metadata().is_none()
            && let Some(tmap_loc) = meta.gain_map_tmap_extents().cloned()
        {
            let tmap_bytes = read_item_coro(
                ctx,
                &tmap_loc,
                mdat_ranges,
                idat_range,
                known_total,
                total_len,
                &job.limits,
                alloc_pref,
                chunk_cap,
                job_pulse,
                None,
            )
            .await?;
            meta.parse_gain_map_metadata(&tmap_bytes)
                .map_err(|e| CoroutineCodecError::Native(e.map_error(Error::Parse)))?;
        }
        if let (Some(gm_meta), Some(gm_loc)) = (
            meta.gain_map_metadata().cloned(),
            meta.gain_map_extents().cloned(),
        ) {
            let gm_bytes = read_item_coro(
                ctx,
                &gm_loc,
                mdat_ranges,
                idat_range,
                known_total,
                total_len,
                &job.limits,
                alloc_pref,
                chunk_cap,
                job_pulse,
                None,
            )
            .await?;
            Some(AvifGainMap {
                metadata: gm_meta,
                gain_map_data: gm_bytes,
                alt_color_info: meta.gain_map_color_info().cloned(),
            })
        } else {
            None
        }
    } else {
        None
    };

    let depth_map = if job.extract_gain_map
        && let Some(depth_loc) = meta.depth_extents().cloned()
    {
        let data = read_item_coro(
            ctx,
            &depth_loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            &job.limits,
            alloc_pref,
            chunk_cap,
            job_pulse,
            None,
        )
        .await?;
        Some(AvifDepthMap { data })
    } else {
        None
    };

    Ok((exif, xmp, gain_map, depth_map))
}

async fn run_incremental(
    mut ctx: CoroutineContext,
    job: AvifDecodeJob,
    preferred: Vec<PixelFormat>,
    streams_flag: Arc<AtomicU8>,
    known_total: Arc<AtomicU64>,
) -> Result<OutputInfo, CoroutineCodecError> {
    let job_pulse = job.pulse.clone();
    check_job_pulse(job_pulse.as_ref())?;
    let stop: &dyn Stop = match &job_pulse {
        Some(p) => p,
        None => &enough::Unstoppable,
    };

    let cfg = job.effective_config();
    validate_sparse_backend(&cfg)?;
    let parse_cfg = parse_config_from(&cfg);

    // 1. Minimal top-level box header walk (skipping `mdat`, `moov`, unknown payloads).
    let mut offset = 0u64;
    let mut total_len: Option<u64> = None;
    let mut ftyp_payload: Option<Vec<u8>> = None;
    let mut meta_payload: Option<(Vec<u8>, u64, u64, u64)> = None;
    let mut mdat_ranges: Vec<MdatRange> = Vec::new();
    let mut needed_eof_for_header = false;
    let mut saw_moov = false;
    let mut box_index = 0usize;

    loop {
        check_job_pulse(job_pulse.as_ref())?;
        sync_known_total_len(&known_total, &mut total_len);
        if let Some(total) = total_len
            && offset >= total
        {
            break;
        }
        let header =
            match read_box_header_coro(&mut ctx, offset, total_len, job_pulse.as_ref()).await {
                Ok(h) => h,
                Err(CoroutineCodecError::Coroutine(CoroutineError::Source(
                    SourceError::UnexpectedEof { .. },
                ))) if box_index > 0 => break,
                Err(e) => return Err(e),
            };
        sync_known_total_len(&known_total, &mut total_len);
        if box_index == 0 && header.fourcc() != *b"ftyp" {
            return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                "'ftyp' box must occur first"
            )))
            .into());
        }
        box_index += 1;

        let payload_len = match header.payload_len(total_len) {
            Some(l) => l,
            None => {
                needed_eof_for_header = true;
                let len = ctx.len().await?;
                check_input_limit(&job.limits, len)?;
                total_len = Some(len);
                header
                    .payload_len(total_len)
                    .ok_or_else(|| at!(Error::UnexpectedEof("EOF-sized box extends past EOF")))?
            }
        };
        if header.is_eof_sized() {
            needed_eof_for_header = true;
        }
        let box_end = header
            .payload_offset()
            .checked_add(payload_len)
            .ok_or_else(|| at!(Error::Malformed("box end overflow")))?;
        check_input_limit(&job.limits, box_end)?;
        if let Some(total) = total_len
            && box_end > total
        {
            return Err(at!(Error::UnexpectedEof("box extends past EOF")).into());
        }

        if header.fourcc() == *b"ftyp" {
            let len_usize = usize::try_from(payload_len).map_err(|_| at!(Error::OutOfMemory))?;
            check_memory_limit(&job.limits, payload_len)?;
            let mut buf = alloc_zeroed::<u8>(cfg.alloc_pref, true, len_usize)?;
            read_range_chunked(
                &mut ctx,
                header.payload_offset(),
                &mut buf,
                INCREMENTAL_INPUT_CAP,
                job_pulse.as_ref(),
            )
            .await?;
            ftyp_payload = Some(buf);
        } else if header.fourcc() == *b"meta" {
            if meta_payload.is_some() {
                return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "duplicate top-level meta box"
                )))
                .into());
            }
            let len_usize = usize::try_from(payload_len).map_err(|_| at!(Error::OutOfMemory))?;
            check_memory_limit(&job.limits, payload_len)?;
            let mut buf = alloc_zeroed::<u8>(cfg.alloc_pref, true, len_usize)?;
            read_range_chunked(
                &mut ctx,
                header.payload_offset(),
                &mut buf,
                INCREMENTAL_INPUT_CAP,
                job_pulse.as_ref(),
            )
            .await?;
            meta_payload = Some((buf, header.offset(), header.payload_offset(), box_end));
        } else if header.fourcc() == *b"mdat" {
            mdat_ranges.push(MdatRange {
                payload_offset: header.payload_offset(),
                payload_len,
            });
        } else if header.fourcc() == *b"moov" {
            saw_moov = true;
        }

        offset = box_end;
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
    let (meta_bytes, meta_offset, meta_payload_offset, meta_end_offset) =
        meta_payload.ok_or_else(|| {
            at!(Error::Parse(zenavif_parse::Error::InvalidData(
                "missing meta"
            )))
        })?;

    let mut meta = SparseAvifMeta::parse(&ftyp, &meta_bytes, meta_offset, &parse_cfg, stop)
        .map_err(|e| CoroutineCodecError::Native(e.map_error(Error::Parse)))?;
    let idat_range = meta.idat_range_in_meta().map(|(s, e)| IdatFileRange {
        payload_offset: meta_payload_offset.saturating_add(s as u64),
        payload_len: (e - s) as u64,
    });
    drop(ftyp);
    drop(meta_bytes);

    if any_item_needs_mdat_bounds(&meta, true) {
        needed_eof_for_header = true;
        scan_remaining_mdat_headers(
            &mut ctx,
            offset,
            &known_total,
            &mut total_len,
            &mut mdat_ranges,
            &job.limits,
            job_pulse.as_ref(),
        )
        .await?;
    }

    // 2. Resolve grid descriptor (usually 8 bytes) if grid image.
    if meta.is_grid() {
        reject_grid_alpha(&meta)?;
        if meta.grid_config().is_none() {
            let desc_loc = meta
                .grid_descriptor_extents()
                .ok_or_else(|| at!(Error::Malformed("missing grid descriptor extents")))?
                .clone();
            let grid_bytes = read_item_coro(
                &mut ctx,
                &desc_loc,
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                cfg.alloc_pref,
                INCREMENTAL_INPUT_CAP,
                job_pulse.as_ref(),
                None,
            )
            .await?;
            meta.resolve_grid(&grid_bytes)
                .map_err(|e| CoroutineCodecError::Native(e.map_error(Error::Parse)))?;
        }
    }

    // 3. Parse tiny `tmap` metadata if ReconstructHdr with gain map.
    let reconstructing =
        matches!(job.gain_map_render, GainMapRender::ReconstructHdr { .. }) && meta.has_gain_map();
    if reconstructing
        && meta.gain_map_metadata().is_none()
        && let Some(tmap_loc) = meta.gain_map_tmap_extents().cloned()
    {
        let tmap_bytes = read_item_coro(
            &mut ctx,
            &tmap_loc,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &job.limits,
            cfg.alloc_pref,
            INCREMENTAL_INPUT_CAP,
            job_pulse.as_ref(),
            None,
        )
        .await?;
        meta.parse_gain_map_metadata(&tmap_bytes)
            .map_err(|e| CoroutineCodecError::Native(e.map_error(Error::Parse)))?;
    }

    // 4. Bounded AV1 sequence header peek (≤ 4 KiB) ONLY if `meta` lacks `ispe`, `av1C`, or `colr`.
    //    NEVER falls back to reading the full coded `mdat` payload before `HeaderReady`.
    let mut peek_cache: Option<PeekPrefixCache> = None;
    let av1_meta = if needs_av1_seq_header_peek(&meta) {
        let loc = if meta.is_grid() {
            meta.tile_extents(0)
                .ok_or_else(|| at!(Error::Malformed("grid has no tiles")))?
                .clone()
        } else {
            meta.primary_extents().clone()
        };
        let (parsed, cache) = peek_av1_seq_header_bounded_coro(
            &mut ctx,
            &loc,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &job.limits,
            cfg.alloc_pref,
            INCREMENTAL_INPUT_CAP,
            job_pulse.as_ref(),
        )
        .await?;
        peek_cache = cache;
        parsed
    } else {
        None
    };

    let probe_native = build_probe_native_info(&meta, av1_meta.as_ref(), None, None, None, None)?;
    let plan = build_decode_plan(&job, &meta, &probe_native, &preferred)?;

    sync_known_total_len(&known_total, &mut total_len);
    let streams = compute_streams_before_eof(
        &meta,
        &plan,
        &mdat_ranges,
        idat_range,
        total_len,
        needed_eof_for_header,
        meta_end_offset,
    );
    streams_flag.store(
        match streams {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Release,
    );

    // Announce header readiness BEFORE fetching any `mdat` pixel payloads!
    ctx.set_info(plan.codec_info.clone());
    ctx.set_output_pixel_format(plan.output_format.clone());
    ctx.announce(MetadataUpdate::HeaderReady).await?;

    let mut av1 = SparseAv1Decoder::new(&cfg)?;

    // 5. Whole-image path for `ReconstructHdr` or orientation bake.
    if plan.will_bake || plan.reconstruct_headroom.is_some() {
        let gain_map = if plan.reconstruct_headroom.is_some() {
            let gm_loc = meta
                .gain_map_extents()
                .ok_or_else(|| at!(Error::Malformed("missing gain map extents")))?
                .clone();
            let gm_bytes = read_item_coro(
                &mut ctx,
                &gm_loc,
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                cfg.alloc_pref,
                INCREMENTAL_INPUT_CAP,
                job_pulse.as_ref(),
                None,
            )
            .await?;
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

        let mut avif_probe = None;
        let (pixels, native_info) = if meta.is_grid() {
            let grid = meta
                .grid_config()
                .ok_or_else(|| at!(Error::Malformed("missing grid config")))?
                .clone();
            let cols = grid.columns as usize;
            let rows = grid.rows as usize;
            let mut tile_images = Vec::with_capacity(meta.grid_tile_count());
            for row in 0..rows {
                let row_bytes = read_tile_row_coro(
                    &mut ctx,
                    &meta,
                    row,
                    cols,
                    &mdat_ranges,
                    idat_range,
                    &known_total,
                    &mut total_len,
                    &job.limits,
                    cfg.alloc_pref,
                    INCREMENTAL_INPUT_CAP,
                    job_pulse.as_ref(),
                    &mut peek_cache,
                )
                .await?;
                for bytes in row_bytes {
                    check_job_pulse(job_pulse.as_ref())?;
                    let frame = av1.decode_frame(&bytes, "Failed to decode grid tile", stop)?;
                    let (tile_px, _) =
                        av1.convert_frame(&meta, frame, None, false, None, None, None, None, stop)?;
                    tile_images.push(tile_px);
                }
            }
            let stitched = crate::decoder_managed::grid::stitch_tile_images(
                tile_images,
                cols,
                grid.output_width as usize,
                grid.output_height as usize,
                cfg.alloc_pref,
            )?;
            let mut info = probe_native;
            info.gain_map = gain_map.clone();
            (stitched, info)
        } else {
            let primary_bytes = read_item_coro(
                &mut ctx,
                meta.primary_extents(),
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                cfg.alloc_pref,
                INCREMENTAL_INPUT_CAP,
                job_pulse.as_ref(),
                Some(&mut peek_cache),
            )
            .await?;
            avif_probe = build_avif_probe(&meta, &primary_bytes, saw_moov);
            let primary_frame =
                av1.decode_frame(&primary_bytes, "Failed to decode primary frame", stop)?;
            let alpha_frame = if let Some(alpha_loc) = meta.alpha_extents().cloned() {
                let alpha_bytes = read_item_coro(
                    &mut ctx,
                    &alpha_loc,
                    &mdat_ranges,
                    idat_range,
                    &known_total,
                    &mut total_len,
                    &job.limits,
                    cfg.alloc_pref,
                    INCREMENTAL_INPUT_CAP,
                    job_pulse.as_ref(),
                    None,
                )
                .await?;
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
                gain_map.clone(),
                None,
                stop,
            )?
        };

        let finalized = finalize_whole_image(
            &job,
            pixels,
            &native_info,
            &preferred,
            plan.reconstruct_headroom,
            stop,
        )?;
        let (final_buf, cll, reconstructed_gm) = (
            finalized.pixels,
            finalized.reconstructed_cll,
            finalized.reconstructed_gm,
        );
        let out_fmt = final_buf.format().clone();
        let (w, h) = (final_buf.width(), final_buf.height());
        if out_fmt != plan.output_format {
            ctx.set_output_pixel_format(out_fmt.clone());
        }
        let view = final_buf.as_view();
        for y in (0..h).step_by(64) {
            check_job_pulse(job_pulse.as_ref())?;
            let count = 64u32.min(h - y);
            let sub = view
                .sub_rows(y, count)
                .map_err(|_| at!(Error::Malformed("sub-row slice failed")))?;
            ctx.write_rows(BatchMeta::final_rows(y), &sub).await?;
        }

        let (exif, xmp, final_gm, depth_map) = load_details_supplements_coro(
            &mut ctx,
            &job,
            &mut meta,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            cfg.alloc_pref,
            INCREMENTAL_INPUT_CAP,
            job_pulse.as_ref(),
            gain_map,
        )
        .await?;
        let mut final_info = plan.codec_info;
        if let Some(exif_bytes) = exif {
            final_info = final_info.with_exif(exif_bytes);
        }
        if let Some(xmp_bytes) = xmp {
            final_info = final_info.with_xmp(xmp_bytes);
        }
        if let Some((max_cll, max_fall)) = cll {
            final_info = final_info.with_content_light_level(
                zenpixels::hdr::ContentLightLevel::new(max_cll, max_fall),
            );
        }
        let details = build_decode_details(
            &job,
            final_info,
            avif_probe,
            cll,
            reconstructed_gm,
            final_gm,
            depth_map,
        )?;
        ctx.set_details(details);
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
        let mut final_fmt = plan.output_format.clone();
        let mut first_row = true;

        for row in 0..grid_rows {
            check_job_pulse(job_pulse.as_ref())?;
            let tile_buffers = read_tile_row_coro(
                &mut ctx,
                &meta,
                row,
                cols,
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                cfg.alloc_pref,
                INCREMENTAL_INPUT_CAP,
                job_pulse.as_ref(),
                &mut peek_cache,
            )
            .await?;

            let mut row_tiles: Vec<PixelBuf> = Vec::with_capacity(cols);
            for tile_bytes in tile_buffers {
                check_job_pulse(job_pulse.as_ref())?;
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
            if first_row {
                final_fmt = strip.format().clone();
                if final_fmt != plan.output_format {
                    ctx.set_output_pixel_format(final_fmt.clone());
                }
                first_row = false;
            }
            let view = strip.as_view();
            ctx.write_rows(BatchMeta::final_rows(y_offset), &view)
                .await?;
            y_offset += strip_h;
        }

        let (exif, xmp, final_gm, depth_map) = load_details_supplements_coro(
            &mut ctx,
            &job,
            &mut meta,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            cfg.alloc_pref,
            INCREMENTAL_INPUT_CAP,
            job_pulse.as_ref(),
            None,
        )
        .await?;
        let mut final_info = plan.codec_info;
        if let Some(exif_bytes) = exif {
            final_info = final_info.with_exif(exif_bytes);
        }
        if let Some(xmp_bytes) = xmp {
            final_info = final_info.with_xmp(xmp_bytes);
        }
        let details =
            build_decode_details(&job, final_info, None, None, None, final_gm, depth_map)?;
        ctx.set_details(details);
        return Ok(OutputInfo::full_decode(out_w, out_h, final_fmt));
    }

    // 7. Streaming Preserve path: Single-frame via `StripConverter`.
    let primary_bytes = read_item_coro(
        &mut ctx,
        meta.primary_extents(),
        &mdat_ranges,
        idat_range,
        &known_total,
        &mut total_len,
        &job.limits,
        cfg.alloc_pref,
        INCREMENTAL_INPUT_CAP,
        job_pulse.as_ref(),
        Some(&mut peek_cache),
    )
    .await?;
    let avif_probe = build_avif_probe(&meta, &primary_bytes, saw_moov);
    let primary_frame = av1.decode_frame(&primary_bytes, "Failed to decode primary frame", stop)?;
    drop(primary_bytes);

    let alpha_frame = if let Some(alpha_loc) = meta.alpha_extents().cloned() {
        let alpha_bytes = read_item_coro(
            &mut ctx,
            &alpha_loc,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &job.limits,
            cfg.alloc_pref,
            INCREMENTAL_INPUT_CAP,
            job_pulse.as_ref(),
            None,
        )
        .await?;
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
    let strip_target = super::negotiate::negotiate_strip_descriptor(&native_desc, &preferred);
    let out_fmt = strip_target.clone().unwrap_or_else(|| native_desc.clone());
    if out_fmt != plan.output_format {
        ctx.set_output_pixel_format(out_fmt.clone());
    }
    let w = converter.display_width() as u32;
    let h = converter.display_height() as u32;
    let strip_h = converter.optimal_strip_height() as u32;

    let mut y_offset = 0u32;
    while y_offset < h {
        check_job_pulse(job_pulse.as_ref())?;
        let batch_h = strip_h.min(h - y_offset);
        let mut strip_buf =
            PixelBuf::new(w, batch_h, native_desc.clone()).map_err(|_| at!(Error::OutOfMemory))?;
        converter.convert_strip(y_offset as usize, batch_h as usize, &mut strip_buf)?;
        let out_strip = finalize_strip(strip_buf, strip_target.as_ref(), &source_color)?;
        let view = out_strip.as_view();
        ctx.write_rows(BatchMeta::final_rows(y_offset), &view)
            .await?;
        y_offset += batch_h;
    }

    let (exif, xmp, final_gm, depth_map) = load_details_supplements_coro(
        &mut ctx,
        &job,
        &mut meta,
        &mdat_ranges,
        idat_range,
        &known_total,
        &mut total_len,
        cfg.alloc_pref,
        INCREMENTAL_INPUT_CAP,
        job_pulse.as_ref(),
        None,
    )
    .await?;
    let mut final_info = plan.codec_info;
    if let Some(exif_bytes) = exif {
        final_info = final_info.with_exif(exif_bytes);
    }
    if let Some(xmp_bytes) = xmp {
        final_info = final_info.with_xmp(xmp_bytes);
    }
    let details = build_decode_details(
        &job, final_info, avif_probe, None, None, final_gm, depth_map,
    )?;
    ctx.set_details(details);
    Ok(OutputInfo::full_decode(w, h, out_fmt))
}

fn map_step_error(err: StepError<CoroutineCodecError>) -> StepError<At<CodecError>> {
    match err {
        StepError::Cancelled(r) => StepError::Cancelled(r),
        StepError::Control(c) => StepError::Control(c),
        StepError::Sink(s) => StepError::Sink(s),
        StepError::Finished => StepError::Finished,
        StepError::Codec(CoroutineCodecError::Native(e)) => StepError::Codec(CodecError::of(e)),
        StepError::Codec(CoroutineCodecError::Coroutine(ce)) => match ce {
            CoroutineError::Cancelled(r) => StepError::Cancelled(r),
            CoroutineError::Control(c) => StepError::Control(c),
            CoroutineError::Sink(s) => StepError::Sink(s),
            CoroutineError::Finished => StepError::Finished,
            CoroutineError::Source(SourceError::UnexpectedEof { .. }) => StepError::Codec(
                CodecError::of(at!(Error::UnexpectedEof("incremental input hit EOF"))),
            ),
            CoroutineError::RowAllocation => {
                StepError::Codec(CodecError::of(at!(Error::OutOfMemory)))
            }
            CoroutineError::Storage(b) => {
                StepError::Codec(CodecError::of(at!(Error::ResourceLimit(b.to_string()))))
            }
            other => StepError::Codec(CodecError::of(at!(Error::Io(other.to_string())))),
        },
        _ => StepError::Codec(CodecError::of(at!(Error::Io(
            "unrecognized incremental step error".into()
        )))),
    }
}

pub(super) struct AvifIncremental {
    inner: Option<BoxedCoroutineDecoder<CoroutineCodecError>>,
    job_pulse: Option<zencodec::SharedPulse>,
    max_input_bytes: Option<u64>,
    streams_flag: Arc<AtomicU8>,
    known_total: Arc<AtomicU64>,
    done: bool,
    failed: bool,
}

impl AvifIncremental {
    pub(super) fn try_new(
        job: AvifDecodeJob,
        preferred: &[PixelFormat],
    ) -> Result<Self, BoxedError> {
        validate_sparse_backend(&job.effective_config())
            .map_err(|e| Box::new(CodecError::of(e)) as BoxedError)?;
        let job_pulse = job.pulse.clone();
        let max_input_bytes = job.limits.max_input_bytes;
        let preferred_owned = preferred.to_vec();
        let streams_flag = Arc::new(AtomicU8::new(0));
        let known_total = Arc::new(AtomicU64::new(UNKNOWN_TOTAL_LEN));
        let flag_for_coro = Arc::clone(&streams_flag);
        let total_for_coro = Arc::clone(&known_total);
        let inner = CoroutineDecoder::boxed_with_options(
            INCREMENTAL_INPUT_CAP,
            AccessPattern::RandomAccess,
            move |ctx| run_incremental(ctx, job, preferred_owned, flag_for_coro, total_for_coro),
        );
        Ok(Self {
            inner: Some(inner),
            job_pulse,
            max_input_bytes,
            streams_flag,
            known_total,
            done: false,
            failed: false,
        })
    }

    fn fail(&mut self) {
        self.failed = true;
        self.inner = None;
    }
}

impl IncrementalDecode for AvifIncremental {
    type Error = At<CodecError>;

    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Progress, StepError<Self::Error>> {
        if self.done {
            return match self.inner.as_mut() {
                Some(inner) => inner.step(input, sink, pulse).map_err(map_step_error),
                None => Err(StepError::Finished),
            };
        }
        if self.failed {
            return Err(StepError::Finished);
        }
        if let Some(p) = pulse
            && let Err(reason) = p.check()
        {
            self.fail();
            return Err(StepError::Cancelled(reason));
        }
        if let Some(ref jp) = self.job_pulse
            && let Err(reason) = jp.check()
        {
            self.fail();
            return Err(StepError::Codec(CodecError::of(at!(Error::Cancelled(
                reason
            )))));
        }
        if let Some(total) = input.total_len
            && total < UNKNOWN_TOTAL_LEN
        {
            self.known_total.store(total, Ordering::Release);
        }
        if let Some(limit) = self.max_input_bytes {
            let observed = input.total_len.unwrap_or(0).max(input.end());
            if let Err(e) = ResourceLimits::none()
                .with_max_input_bytes(limit)
                .check_input_size(observed)
            {
                self.fail();
                return Err(StepError::Codec(CodecError::of(at!(Error::ResourceLimit(
                    e.to_string()
                )))));
            }
        }

        // Ignore unrequested byte offers that do not cover the start of any
        // outstanding request (preserving `total_len` EOF notifications so
        // truncated inputs still fail promptly).
        let reqs = self.inner.as_ref().map_or(&[][..], |c| c.requested());
        let effective_input = if !reqs.is_empty() && !input.bytes.is_empty() {
            let covers_any = reqs.iter().any(|r| match *r {
                InputRequest::Range(range) => {
                    input.offset <= range.offset && range.offset < input.end()
                }
                InputRequest::AtLeast { offset, .. } => {
                    input.offset <= offset && offset < input.end()
                }
                InputRequest::Len => input.total_len.is_some(),
                _ => true,
            });
            if !covers_any {
                match input.total_len {
                    Some(total) => Input::empty().with_total_len(total),
                    None => return Ok(Progress::need(0)),
                }
            } else {
                input
            }
        } else {
            input
        };

        let Some(inner) = self.inner.as_mut() else {
            return Err(StepError::Finished);
        };
        match inner.step(effective_input, sink, pulse) {
            Ok(progress) => {
                if progress.event.is_done() {
                    self.done = true;
                }
                Ok(progress)
            }
            Err(err) => {
                self.fail();
                Err(map_step_error(err))
            }
        }
    }

    fn requested(&self) -> &[InputRequest] {
        if self.failed || self.done {
            &[]
        } else {
            self.inner.as_ref().map_or(&[][..], |c| c.requested())
        }
    }

    fn info(&self) -> Option<&ImageInfo> {
        self.inner.as_ref().and_then(|c| c.info())
    }

    fn take_details(&mut self) -> Option<DecodeDetails> {
        self.inner.as_mut().and_then(|c| c.take_details())
    }

    fn output_pixel_format(&self) -> Option<PixelFormat> {
        self.inner.as_ref().and_then(|c| c.output_pixel_format())
    }

    fn access_pattern(&self) -> AccessPattern {
        self.inner
            .as_ref()
            .map_or(AccessPattern::RandomAccess, |c| c.access_pattern())
    }

    fn streams_before_eof(&self) -> Option<bool> {
        match self.streams_flag.load(Ordering::Acquire) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }
}
