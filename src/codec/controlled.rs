//! Controlled incremental AVIF decode (`DecodeJob::dyn_controlled_decoder`).
//!
//! Walks top-level ISOBMFF box headers, parses `ftyp` + `meta` (dropping them
//! immediately after parsing, with zero unbudgeted `idat` payload copies),
//! resolves any tiny grid/gain-map descriptor or bounded ≤4 KiB AV1 sequence
//! header prefix, and suspends at `InterpretationFacts(..., Final)` **before**
//! reading `mdat` pixel payloads, decoding AV1 frames, or touching the sink.
//!
//! Container, `idat`, and item byte buffers are admitted through the caller's
//! [`StorageBudget`] so declining, cancelling, or erroring releases every
//! admitted byte and object immediately.

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use enough::Stop;
use whereat::{At, at};
use zenavif_parse::{AV1Metadata, ColorInformation, ItemLocation, SparseAvifMeta};
use zencodec::decode::{
    BatchMeta, BoundaryAction, BoundaryId, BoxedError, ControlError, ControlledIncrementalDecode,
    ControlledProgress, DecodeDetails, DecodeRowSink, DynControlledDecoder, GainMapRender,
    IncrementalDecode, Input, InputRequest, InterpretationFacts, InterpretationState,
    InterpretationUnavailable, MetadataUpdate, OutputInfo, Progress, StepError, erase_controlled,
};
use zencodec::source::{AccessPattern, SourceError};
use zencodec::storage::{BudgetError, OwnedStorage, StorageBudget};
use zencodec::{CodecError, ImageInfo, ResourceLimits};
use zencodec_coroutine::{BoxFuture, CoroutineContext, CoroutineDecoder, CoroutineError};
use zenpixels::{PixelBuf, PixelFormat};

use super::color::{native_source_color, spec_for_source};
use super::decode_job::AvifDecodeJob;
use super::incremental::{
    CoroutineCodecError, UNKNOWN_TOTAL_LEN, check_job_pulse, read_box_header_coro,
    read_range_chunked, scan_remaining_mdat_headers, sync_known_total_len,
};
use super::seekable::{
    INITIAL_SEQ_HEADER_PEEK_BYTES, IdatFileRange, MAX_SEQ_HEADER_PEEK_BYTES, MdatRange,
    PlannedExtent, SparseAv1Decoder, any_item_needs_mdat_bounds, build_avif_probe,
    build_decode_details, build_decode_plan, build_probe_native_info, check_grid_tile_uniformity,
    check_input_limit, check_memory_limit, compute_streams_before_eof, decode_exif_lenient,
    finalize_strip, finalize_whole_image, location_needs_eof_bounds, needs_av1_seq_header_peek,
    parse_config_from, plan_bounded_prefix_read, plan_item_read, reject_grid_alpha,
    stitch_tile_row, validate_sparse_backend,
};
use crate::convert::descriptor_with_cicp;
use crate::error::Error;
use crate::image::{AvifDepthMap, AvifGainMap};

/// Per-read cap for controlled decoding (4 KiB, matching `zenpng`).
const CONTROLLED_INPUT_CAP: usize = 4096;

/// Maximum disjoint spans bundled into one `read_many_at` call.
const MAX_BATCH_SPANS: usize = 32;

/// Admitted leading byte spans from a bounded AV1 sequence-header peek.
struct AdmittedPeekCache {
    spans: Vec<(u64, OwnedStorage<u8>)>,
}

#[derive(Debug)]
enum ControlledError {
    Native(At<CodecError>),
    Coroutine(CoroutineError),
}

impl fmt::Display for ControlledError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Native(e) => e.fmt(f),
            Self::Coroutine(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ControlledError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(match self {
            Self::Native(e) => e,
            Self::Coroutine(e) => e,
        })
    }
}

impl From<CoroutineError> for ControlledError {
    fn from(err: CoroutineError) -> Self {
        Self::Coroutine(err)
    }
}

impl From<BudgetError> for ControlledError {
    fn from(err: BudgetError) -> Self {
        Self::Coroutine(err.into())
    }
}

impl From<At<Error>> for ControlledError {
    fn from(err: At<Error>) -> Self {
        Self::Native(CodecError::of(err))
    }
}

impl From<At<CodecError>> for ControlledError {
    fn from(err: At<CodecError>) -> Self {
        Self::Native(err)
    }
}

impl From<CoroutineCodecError> for ControlledError {
    fn from(err: CoroutineCodecError) -> Self {
        match err {
            CoroutineCodecError::Native(e) => Self::Native(CodecError::of(e)),
            CoroutineCodecError::Coroutine(e) => Self::Coroutine(e),
        }
    }
}

/// Entry point for [`AvifDecodeJob::dyn_controlled_decoder`].
pub(super) fn start(
    job: AvifDecodeJob,
    preferred: &[PixelFormat],
    storage: StorageBudget,
) -> Result<Box<DynControlledDecoder>, BoxedError> {
    if job.start_frame_index != 0 {
        return Err(Box::new(ControlError::NotControlled));
    }
    validate_sparse_backend(&job.effective_config())
        .map_err(|e| Box::new(CodecError::of(e)) as BoxedError)?;

    let job_pulse = job.pulse.clone();
    let max_input_bytes = job.limits.max_input_bytes;
    let preferred_owned = preferred.to_vec();
    let source_storage = storage.clone();
    let streams_flag = Arc::new(AtomicU8::new(0));
    let known_total = Arc::new(AtomicU64::new(UNKNOWN_TOTAL_LEN));
    let flag_for_coro = Arc::clone(&streams_flag);
    let total_for_coro = Arc::clone(&known_total);

    let inner = CoroutineDecoder::controlled_with_storage(
        CONTROLLED_INPUT_CAP,
        AccessPattern::RandomAccess,
        storage,
        move |ctx| -> BoxFuture<ControlledError> {
            Box::pin(run_controlled(
                ctx,
                job,
                preferred_owned,
                source_storage,
                flag_for_coro,
                total_for_coro,
            ))
        },
    )?;

    Ok(erase_controlled(AvifControlled {
        inner: Some(inner),
        job_pulse,
        max_input_bytes,
        streams_flag,
        known_total,
        done: false,
        failed: false,
    }))
}

async fn read_slices_into_admitted(
    ctx: &mut CoroutineContext,
    slices: &[PlannedExtent],
    buf: &mut [u8],
    job_pulse: Option<&zencodec::SharedPulse>,
    mut peek_cache: Option<&mut Option<AdmittedPeekCache>>,
) -> Result<(), ControlledError> {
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
            let src = cached.as_slice();
            let copy_n = src.len().min(rem_len);
            buf[rem_start..rem_start + copy_n].copy_from_slice(&src[..copy_n]);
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
        && total_file_bytes <= CONTROLLED_INPUT_CAP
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
            read_range_chunked(
                ctx,
                off,
                &mut buf[start..start + len],
                CONTROLLED_INPUT_CAP,
                job_pulse,
            )
            .await?;
        }
    }
    Ok(())
}

/// Read an item's extents into an [`OwnedStorage<u8>`] buffer admitted through
/// `source_storage` BEFORE allocating, enforcing known EOF & memory limits and
/// reusing any cached [`AdmittedPeekCache`].
#[allow(clippy::too_many_arguments)]
async fn read_item_admitted(
    ctx: &mut CoroutineContext,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    source_storage: &StorageBudget,
    job_pulse: Option<&zencodec::SharedPulse>,
    peek_cache: Option<&mut Option<AdmittedPeekCache>>,
) -> Result<OwnedStorage<u8>, ControlledError> {
    sync_known_total_len(known_total, total_len);
    if location_needs_eof_bounds(loc) && total_len.is_none() {
        let len = ctx.len().await?;
        check_input_limit(limits, len)?;
        *total_len = Some(len);
    }
    let plan = plan_item_read(loc, mdat_ranges, idat_range, *total_len, limits)?;
    let mut buf = source_storage.bytes(plan.total_bytes)?;
    read_slices_into_admitted(ctx, &plan.slices, buf.as_mut_slice(), job_pulse, peek_cache).await?;
    Ok(buf)
}

fn cache_from_admitted(
    slices: &[PlannedExtent],
    buf: OwnedStorage<u8>,
    source_storage: &StorageBudget,
) -> Option<AdmittedPeekCache> {
    if slices.len() == 1 {
        let off = slices[0].file_offset;
        Some(AdmittedPeekCache {
            spans: vec![(off, buf)],
        })
    } else {
        // Multi-extent peek: retain individual admitted slices or drop `buf`
        // if object credit is tight (re-reading ≤ 4 KiB after adoption is cheap).
        let mut spans = Vec::with_capacity(slices.len());
        let mut all_admitted = true;
        for s in slices {
            match source_storage.bytes(s.len) {
                Ok(mut part) => {
                    part.as_mut_slice()
                        .copy_from_slice(&buf.as_slice()[s.dst_start..s.dst_start + s.len]);
                    spans.push((s.file_offset, part));
                }
                Err(_) => {
                    all_admitted = false;
                    break;
                }
            }
        }
        drop(buf);
        if all_admitted && !spans.is_empty() {
            Some(AdmittedPeekCache { spans })
        } else {
            None
        }
    }
}

/// Strictly bounded two-stage AV1 Sequence Header peek (64 B, then up to
/// `MAX_SEQ_HEADER_PEEK_BYTES` = 4 KiB across single or multiple extents),
/// admitted through `source_storage`.
///
/// NEVER falls back to reading the full coded `mdat` payload before adoption!
#[allow(clippy::too_many_arguments)]
async fn peek_av1_seq_header_bounded_admitted(
    ctx: &mut CoroutineContext,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    source_storage: &StorageBudget,
    job_pulse: Option<&zencodec::SharedPulse>,
) -> Result<(Option<AV1Metadata>, Option<AdmittedPeekCache>), ControlledError> {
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
    let mut buf = source_storage.bytes(initial.total_bytes)?;
    read_slices_into_admitted(ctx, &initial.slices, buf.as_mut_slice(), job_pulse, None).await?;
    let parsed_initial = AV1Metadata::parse_sequence_header_prefix(buf.as_slice()).ok();
    let mut cache = cache_from_admitted(&initial.slices, buf, source_storage);
    if parsed_initial.is_some() || initial.total_bytes < INITIAL_SEQ_HEADER_PEEK_BYTES {
        return Ok((parsed_initial, cache));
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
    let mut ext_buf = source_storage.bytes(extended.total_bytes)?;
    read_slices_into_admitted(
        ctx,
        &extended.slices,
        ext_buf.as_mut_slice(),
        job_pulse,
        Some(&mut cache),
    )
    .await?;
    let parsed = AV1Metadata::parse_sequence_header_prefix(ext_buf.as_slice()).ok();
    let ext_cache = cache_from_admitted(&extended.slices, ext_buf, source_storage);
    Ok((parsed, ext_cache))
}

#[allow(clippy::too_many_arguments)]
async fn load_controlled_supplements(
    ctx: &mut CoroutineContext,
    job: &AvifDecodeJob,
    meta: &mut SparseAvifMeta,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    source_storage: &StorageBudget,
    job_pulse: Option<&zencodec::SharedPulse>,
    existing_gain_map: Option<AvifGainMap>,
) -> Result<
    (
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<AvifGainMap>,
        Option<AvifDepthMap>,
    ),
    ControlledError,
> {
    let allow_exif = job.policy.as_ref().is_none_or(|p| p.resolve_exif(true));
    let allow_xmp = job.policy.as_ref().is_none_or(|p| p.resolve_xmp(true));

    let exif = if allow_exif && let Some(loc) = meta.exif_extents().cloned() {
        let raw = read_item_admitted(
            ctx,
            &loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            &job.limits,
            source_storage,
            job_pulse,
            None,
        )
        .await?;
        let parsed = decode_exif_lenient(raw.as_slice());
        drop(raw);
        parsed
    } else {
        None
    };

    let xmp = if allow_xmp && let Some(loc) = meta.xmp_extents().cloned() {
        let raw = read_item_admitted(
            ctx,
            &loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            &job.limits,
            source_storage,
            job_pulse,
            None,
        )
        .await?;
        let bytes = raw.as_slice().to_vec();
        drop(raw);
        Some(bytes)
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
            let tmap_bytes = read_item_admitted(
                ctx,
                &tmap_loc,
                mdat_ranges,
                idat_range,
                known_total,
                total_len,
                &job.limits,
                source_storage,
                job_pulse,
                None,
            )
            .await?;
            meta.parse_gain_map_metadata(tmap_bytes.as_slice())
                .map_err(|e| ControlledError::Native(CodecError::of(e.map_error(Error::Parse))))?;
            drop(tmap_bytes);
        }
        if let (Some(gm_meta), Some(gm_loc)) = (
            meta.gain_map_metadata().cloned(),
            meta.gain_map_extents().cloned(),
        ) {
            let gm_buf = read_item_admitted(
                ctx,
                &gm_loc,
                mdat_ranges,
                idat_range,
                known_total,
                total_len,
                &job.limits,
                source_storage,
                job_pulse,
                None,
            )
            .await?;
            let gm_bytes = gm_buf.as_slice().to_vec();
            drop(gm_buf);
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
        let depth_buf = read_item_admitted(
            ctx,
            &depth_loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            &job.limits,
            source_storage,
            job_pulse,
            None,
        )
        .await?;
        let data = depth_buf.as_slice().to_vec();
        drop(depth_buf);
        Some(AvifDepthMap { data })
    } else {
        None
    };

    Ok((exif, xmp, gain_map, depth_map))
}

async fn run_controlled(
    mut ctx: CoroutineContext,
    job: AvifDecodeJob,
    preferred: Vec<PixelFormat>,
    source_storage: StorageBudget,
    streams_flag: Arc<AtomicU8>,
    known_total: Arc<AtomicU64>,
) -> Result<OutputInfo, ControlledError> {
    let job_pulse = job.pulse.clone();
    check_job_pulse(job_pulse.as_ref())?;
    let stop: &dyn Stop = match &job_pulse {
        Some(p) => p,
        None => &enough::Unstoppable,
    };

    let cfg = job.effective_config();
    validate_sparse_backend(&cfg)?;
    let parse_cfg = parse_config_from(&cfg);

    // 1. Walk top-level box headers only; admit `ftyp` + `meta` via `source_storage`.
    let mut offset = 0u64;
    let mut total_len: Option<u64> = None;
    let mut ftyp_payload: Option<OwnedStorage<u8>> = None;
    let mut meta_payload: Option<(OwnedStorage<u8>, u64, u64, u64)> = None;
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
                Err(e) => return Err(e.into()),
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
            let len_usize = usize::try_from(payload_len).map_err(|_| BudgetError::SizeOverflow)?;
            check_memory_limit(&job.limits, payload_len)?;
            let mut buf = source_storage.bytes(len_usize)?;
            read_range_chunked(
                &mut ctx,
                header.payload_offset(),
                buf.as_mut_slice(),
                CONTROLLED_INPUT_CAP,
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
            let len_usize = usize::try_from(payload_len).map_err(|_| BudgetError::SizeOverflow)?;
            check_memory_limit(&job.limits, payload_len)?;
            let mut buf = source_storage.bytes(len_usize)?;
            read_range_chunked(
                &mut ctx,
                header.payload_offset(),
                buf.as_mut_slice(),
                CONTROLLED_INPUT_CAP,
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

    let mut meta = SparseAvifMeta::parse(
        ftyp.as_slice(),
        meta_bytes.as_slice(),
        meta_offset,
        &parse_cfg,
        stop,
    )
    .map_err(|e| ControlledError::Native(CodecError::of(e.map_error(Error::Parse))))?;
    let idat_range = meta.idat_range_in_meta().map(|(s, e)| IdatFileRange {
        payload_offset: meta_payload_offset.saturating_add(s as u64),
        payload_len: (e - s) as u64,
    });
    // Release container buffers immediately: zero coded `idat` or container
    // bytes stay held across the interpretation boundary!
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
            let grid_bytes = read_item_admitted(
                &mut ctx,
                &desc_loc,
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                &source_storage,
                job_pulse.as_ref(),
                None,
            )
            .await?;
            meta.resolve_grid(grid_bytes.as_slice())
                .map_err(|e| ControlledError::Native(CodecError::of(e.map_error(Error::Parse))))?;
            drop(grid_bytes);
        }
    }

    // 3. Parse tiny `tmap` metadata if ReconstructHdr with gain map.
    let reconstructing =
        matches!(job.gain_map_render, GainMapRender::ReconstructHdr { .. }) && meta.has_gain_map();
    if reconstructing
        && meta.gain_map_metadata().is_none()
        && let Some(tmap_loc) = meta.gain_map_tmap_extents().cloned()
    {
        let tmap_bytes = read_item_admitted(
            &mut ctx,
            &tmap_loc,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &job.limits,
            &source_storage,
            job_pulse.as_ref(),
            None,
        )
        .await?;
        meta.parse_gain_map_metadata(tmap_bytes.as_slice())
            .map_err(|e| ControlledError::Native(CodecError::of(e.map_error(Error::Parse))))?;
        drop(tmap_bytes);
    }

    // 4. If `meta` lacks `colr`, `av1C`, or `ispe`, emit a Provisional boundary
    //    (when dims are known) and peek AT MOST `MAX_SEQ_HEADER_PEEK_BYTES` (4 KiB).
    //    NEVER reads the full coded `mdat` payload before adoption!
    let mut header_announced = false;
    let mut peek_cache: Option<AdmittedPeekCache> = None;
    let mut unavailable: Option<InterpretationUnavailable> = None;
    let av1_meta = if needs_av1_seq_header_peek(&meta) {
        if let Ok(provisional_native) = build_probe_native_info(&meta, None, None, None, None, None)
        {
            job.check_decode_limits(&provisional_native)?;
            let mut provisional_info = super::orientation::apply_reported_orientation(
                super::info::convert_native_info(&provisional_native),
                &provisional_native,
                job.orientation,
            );
            if let Some(ref policy) = job.policy {
                super::info::apply_decode_policy(&mut provisional_info, policy);
            }
            let (pw, ph) = (provisional_info.width, provisional_info.height);
            ctx.set_info(provisional_info);
            ctx.announce(MetadataUpdate::HeaderReady).await?;
            header_announced = true;
            ctx.interpretation(InterpretationFacts::new(
                pw,
                ph,
                None,
                InterpretationState::Provisional,
            ))
            .await?;
        }
        let loc = if meta.is_grid() {
            meta.tile_extents(0)
                .ok_or_else(|| at!(Error::Malformed("grid has no tiles")))?
                .clone()
        } else {
            meta.primary_extents().clone()
        };
        let (parsed, cache) = peek_av1_seq_header_bounded_admitted(
            &mut ctx,
            &loc,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &job.limits,
            &source_storage,
            job_pulse.as_ref(),
        )
        .await?;
        peek_cache = cache;
        if parsed.is_none() {
            unavailable = Some(InterpretationUnavailable::IncompleteColorMetadata);
        }
        parsed
    } else {
        None
    };

    let probe_native = build_probe_native_info(&meta, av1_meta.as_ref(), None, None, None, None)?;
    let plan = build_decode_plan(&job, &meta, &probe_native, &preferred)?;

    let output_bytes = u64::from(plan.output_width)
        .checked_mul(u64::from(plan.output_height))
        .and_then(|n| n.checked_mul(plan.output_format.layout().bytes_per_pixel() as u64))
        .ok_or(BudgetError::SizeOverflow)?;
    job.limits
        .check_output_size(output_bytes)
        .map_err(|e| at!(Error::ResourceLimit(e.to_string())))?;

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

    // Check color policy for controlled interpretation qualification.
    let has_icc = matches!(meta.color_info(), Some(ColorInformation::IccProfile(_)));
    if has_icc
        && job
            .policy
            .as_ref()
            .is_some_and(|p| p.allow_icc == Some(false))
    {
        unavailable = Some(InterpretationUnavailable::ForbiddenColorMetadata);
    }

    // 5. Publish final header facts and suspend BEFORE reading `mdat` pixel
    //    payloads, decoding AV1 frames, or touching the row sink!
    let adopted_info = plan.codec_info.clone();
    let adopted_format = plan.output_format.clone();
    ctx.set_info(adopted_info.clone());
    ctx.set_output_pixel_format(adopted_format.clone());
    if !header_announced {
        ctx.announce(MetadataUpdate::HeaderReady).await?;
    }

    let mut facts = InterpretationFacts::new(
        plan.output_width,
        plan.output_height,
        Some(adopted_format.clone()),
        InterpretationState::Final,
    );
    if let Some(reason) = unavailable {
        facts = facts.with_unavailable(reason);
    }
    ctx.interpretation(facts).await?;

    // --- Adoption granted! Now fetch pixel items, decode, and emit rows. ---
    check_job_pulse(job_pulse.as_ref())?;
    let mut av1 = SparseAv1Decoder::new(&cfg)?;

    // 6. Whole-image path (`ReconstructHdr` or orientation bake).
    if plan.will_bake || plan.reconstruct_headroom.is_some() {
        let gain_map = if plan.reconstruct_headroom.is_some() {
            let gm_loc = meta
                .gain_map_extents()
                .ok_or_else(|| at!(Error::Malformed("missing gain map extents")))?
                .clone();
            let gm_buf = read_item_admitted(
                &mut ctx,
                &gm_loc,
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                &source_storage,
                job_pulse.as_ref(),
                None,
            )
            .await?;
            let gm_bytes = gm_buf.as_slice().to_vec();
            drop(gm_buf);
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
            let mut tile_images = Vec::with_capacity(meta.grid_tile_count());
            for i in 0..meta.grid_tile_count() {
                check_job_pulse(job_pulse.as_ref())?;
                let loc = meta
                    .tile_extents(i)
                    .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
                    .clone();
                let tile_buf = read_item_admitted(
                    &mut ctx,
                    &loc,
                    &mdat_ranges,
                    idat_range,
                    &known_total,
                    &mut total_len,
                    &job.limits,
                    &source_storage,
                    job_pulse.as_ref(),
                    if i == 0 { Some(&mut peek_cache) } else { None },
                )
                .await?;
                let frame =
                    av1.decode_frame(tile_buf.as_slice(), "Failed to decode grid tile", stop)?;
                drop(tile_buf);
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
            info.gain_map = gain_map.clone();
            (stitched, info)
        } else {
            let primary_buf = read_item_admitted(
                &mut ctx,
                meta.primary_extents(),
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                &source_storage,
                job_pulse.as_ref(),
                Some(&mut peek_cache),
            )
            .await?;
            avif_probe = build_avif_probe(&meta, primary_buf.as_slice(), saw_moov);
            let primary_frame = av1.decode_frame(
                primary_buf.as_slice(),
                "Failed to decode primary frame",
                stop,
            )?;
            drop(primary_buf);
            let alpha_frame = if let Some(alpha_loc) = meta.alpha_extents().cloned() {
                let alpha_buf = read_item_admitted(
                    &mut ctx,
                    &alpha_loc,
                    &mdat_ranges,
                    idat_range,
                    &known_total,
                    &mut total_len,
                    &job.limits,
                    &source_storage,
                    job_pulse.as_ref(),
                    None,
                )
                .await?;
                let frame =
                    av1.decode_frame(alpha_buf.as_slice(), "Failed to decode alpha frame", stop)?;
                drop(alpha_buf);
                Some(frame)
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
        if final_buf.format() != &adopted_format
            || final_buf.width() != plan.output_width
            || final_buf.height() != plan.output_height
        {
            return Err(at!(Error::Malformed(
                "controlled AVIF output geometry or pixel format changed after adoption"
            ))
            .into());
        }
        let view = final_buf.as_view();
        for y in (0..plan.output_height).step_by(64) {
            check_job_pulse(job_pulse.as_ref())?;
            let count = 64u32.min(plan.output_height - y);
            let sub = view
                .sub_rows(y, count)
                .map_err(|_| at!(Error::Malformed("sub-row slice failed")))?;
            ctx.write_rows(BatchMeta::final_rows(y), &sub).await?;
        }

        let (exif, xmp, final_gm, depth_map) = load_controlled_supplements(
            &mut ctx,
            &job,
            &mut meta,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &source_storage,
            job_pulse.as_ref(),
            gain_map,
        )
        .await?;
        // Keep `adopted_info.source_color` intact so `CoroutineDecoder::finish`
        // validates unchanged adopted interpretation; `build_decode_details`
        // preserves measured `cll` (`ContentLightLevel` + `HdrMetadata`) in
        // `details.extensions` and attaches `avif_probe` to `source_encoding`.
        let mut final_info = adopted_info;
        if let Some(exif_bytes) = exif {
            final_info = final_info.with_exif(exif_bytes);
        }
        if let Some(xmp_bytes) = xmp {
            final_info = final_info.with_xmp(xmp_bytes);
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
        return Ok(
            OutputInfo::full_decode(plan.output_width, plan.output_height, adopted_format)
                .with_orientation_applied(plan.orientation_applied),
        );
    }

    // 7. Streaming Preserve path: Grid tile-row by tile-row.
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

        for row in 0..grid_rows {
            check_job_pulse(job_pulse.as_ref())?;
            let mut row_tiles: Vec<PixelBuf> = Vec::with_capacity(cols);
            for col in 0..cols {
                check_job_pulse(job_pulse.as_ref())?;
                let tile_idx = row * cols + col;
                let loc = meta
                    .tile_extents(tile_idx)
                    .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
                    .clone();
                let tile_buf = read_item_admitted(
                    &mut ctx,
                    &loc,
                    &mdat_ranges,
                    idat_range,
                    &known_total,
                    &mut total_len,
                    &job.limits,
                    &source_storage,
                    job_pulse.as_ref(),
                    if row == 0 && col == 0 {
                        Some(&mut peek_cache)
                    } else {
                        None
                    },
                )
                .await?;
                let frame =
                    av1.decode_frame(tile_buf.as_slice(), "Failed to decode grid tile", stop)?;
                drop(tile_buf);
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
            if strip.format() != &adopted_format {
                return Err(at!(Error::Malformed(
                    "controlled AVIF grid strip format changed after adoption"
                ))
                .into());
            }
            let view = strip.as_view();
            ctx.write_rows(BatchMeta::final_rows(y_offset), &view)
                .await?;
            y_offset += strip_h;
        }

        let (exif, xmp, final_gm, depth_map) = load_controlled_supplements(
            &mut ctx,
            &job,
            &mut meta,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &source_storage,
            job_pulse.as_ref(),
            None,
        )
        .await?;
        let mut final_info = adopted_info;
        if let Some(exif_bytes) = exif {
            final_info = final_info.with_exif(exif_bytes);
        }
        if let Some(xmp_bytes) = xmp {
            final_info = final_info.with_xmp(xmp_bytes);
        }
        let details =
            build_decode_details(&job, final_info, None, None, None, final_gm, depth_map)?;
        ctx.set_details(details);
        return Ok(OutputInfo::full_decode(out_w, out_h, adopted_format));
    }

    // 8. Streaming Preserve path: Single-frame via `StripConverter`.
    let primary_buf = read_item_admitted(
        &mut ctx,
        meta.primary_extents(),
        &mdat_ranges,
        idat_range,
        &known_total,
        &mut total_len,
        &job.limits,
        &source_storage,
        job_pulse.as_ref(),
        Some(&mut peek_cache),
    )
    .await?;
    let avif_probe = build_avif_probe(&meta, primary_buf.as_slice(), saw_moov);
    let primary_frame = av1.decode_frame(
        primary_buf.as_slice(),
        "Failed to decode primary frame",
        stop,
    )?;
    drop(primary_buf);

    let alpha_frame = if let Some(alpha_loc) = meta.alpha_extents().cloned() {
        let alpha_buf = read_item_admitted(
            &mut ctx,
            &alpha_loc,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &job.limits,
            &source_storage,
            job_pulse.as_ref(),
            None,
        )
        .await?;
        let frame = av1.decode_frame(alpha_buf.as_slice(), "Failed to decode alpha frame", stop)?;
        drop(alpha_buf);
        Some(frame)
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
    let actual_fmt = strip_target.clone().unwrap_or_else(|| native_desc.clone());
    let w = converter.display_width() as u32;
    let h = converter.display_height() as u32;
    if actual_fmt != adopted_format || w != plan.output_width || h != plan.output_height {
        return Err(at!(Error::Malformed(
            "controlled AVIF output geometry or pixel format changed after adoption"
        ))
        .into());
    }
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

    let (exif, xmp, final_gm, depth_map) = load_controlled_supplements(
        &mut ctx,
        &job,
        &mut meta,
        &mdat_ranges,
        idat_range,
        &known_total,
        &mut total_len,
        &source_storage,
        job_pulse.as_ref(),
        None,
    )
    .await?;
    let mut final_info = adopted_info;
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
    Ok(OutputInfo::full_decode(w, h, adopted_format))
}

struct AvifControlled {
    inner: Option<CoroutineDecoder<BoxFuture<ControlledError>, ControlledError>>,
    job_pulse: Option<zencodec::SharedPulse>,
    max_input_bytes: Option<u64>,
    streams_flag: Arc<AtomicU8>,
    known_total: Arc<AtomicU64>,
    done: bool,
    failed: bool,
}

impl AvifControlled {
    /// Mark the session failed and drop the suspended coroutine immediately so
    /// any admitted `AdmittedBuf`s return their bytes to `StorageBudget`.
    fn fail(&mut self) {
        self.failed = true;
        self.inner = None;
    }
}

impl IncrementalDecode for AvifControlled {
    type Error = ControlledError;

    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Progress, StepError<Self::Error>> {
        // Controlled decoders refuse legacy `step` via `CoroutineDecoder`.
        let res = match self.inner.as_mut() {
            Some(inner) => inner.step(input, sink, pulse),
            None => Err(StepError::Finished),
        };
        self.fail();
        res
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

impl ControlledIncrementalDecode for AvifControlled {
    fn step_controlled(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<ControlledProgress, StepError<Self::Error>> {
        if self.done {
            return match self.inner.as_mut() {
                Some(inner) => inner.step_controlled(input, sink, pulse),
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
            return Err(StepError::Codec(ControlledError::Native(CodecError::of(
                at!(Error::Cancelled(reason)),
            ))));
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
                return Err(StepError::Codec(ControlledError::Native(CodecError::of(
                    at!(Error::ResourceLimit(e.to_string())),
                ))));
            }
        }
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
                    None => return Ok(Progress::need(0).into()),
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
        match inner.step_controlled(effective_input, sink, pulse) {
            Ok(progress) => {
                if let ControlledProgress::Decode(ref p) = progress
                    && p.event.is_done()
                {
                    self.done = true;
                }
                Ok(progress)
            }
            Err(err) => {
                self.fail();
                Err(err)
            }
        }
    }

    fn resume(
        &mut self,
        id: BoundaryId,
        action: BoundaryAction,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), StepError<Self::Error>> {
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
            return Err(StepError::Codec(ControlledError::Native(CodecError::of(
                at!(Error::Cancelled(reason)),
            ))));
        }
        let Some(inner) = self.inner.as_mut() else {
            return Err(StepError::Finished);
        };
        match inner.resume(id, action, pulse) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.fail();
                Err(err)
            }
        }
    }
}
