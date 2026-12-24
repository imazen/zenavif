//! Unified sans-I/O coroutine decode engine parameterized by [`DecodeBufStrategy`].
//!
//! Serves both [`super::incremental::AvifIncremental`] (`UnboundedBuf`, 64 KiB
//! reads, optional tile-row `read_many_at` batching) and
//! [`super::controlled::AvifControlled`] (`AdmittedBuf`, 4 KiB reads,
//! `StorageBudget`-admitted container/item/peek buffers, `Provisional`/`Final`
//! interpretation boundaries, and strict post-adoption format/geometry invariants).

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use enough::Stop;
use whereat::{At, at};
use zenavif_parse::{
    AV1Metadata, BoxHeader, ColorInformation, ItemLocation, SparseAvifMeta, parse_box_header,
};
use zencodec::decode::{
    BatchMeta, GainMapRender, Input, InputRequest, InterpretationFacts, InterpretationState,
    InterpretationUnavailable, MetadataUpdate, OutputInfo, StepError,
};
use zencodec::source::SourceError;
use zencodec::storage::{BudgetError, OwnedStorage, StorageBudget};
use zencodec::{CodecError, ResourceLimits};
use zencodec_coroutine::{CoroutineContext, CoroutineError};
use zenpixels::{PixelBuf, PixelFormat};

use super::color::{native_source_color, spec_for_source};
use super::decode_job::AvifDecodeJob;
use super::seekable::{
    INITIAL_SEQ_HEADER_PEEK_BYTES, IdatFileRange, MAX_SEQ_HEADER_PEEK_BYTES, MdatRange,
    PlannedExtent, any_item_needs_mdat_bounds, build_avif_probe, build_decode_details,
    build_decode_plan, build_probe_native_info, check_grid_tile_count, check_input_limit,
    check_location_to_end_bounds, check_memory_limit, compute_streams_before_eof,
    convert_sparse_frame, decode_exif_lenient, finalize_strip, finalize_strip_budgeted,
    finalize_whole_image, location_needs_eof_bounds, needs_av1_seq_header_peek, parse_config_from,
    plan_bounded_prefix_read, plan_item_read_with_limit, push_mdat_range, reject_grid_alpha,
    resolve_extent_range, sparse_frame_to_strip_converter,
};
use crate::alloc_util::{AllocPref, alloc_zeroed};
use crate::convert::descriptor_with_cicp;
use crate::decoder_managed::frame_backend::{Av1FrameBackend, DecodedAv1Frame};
use crate::decoder_managed::frame_convert::FrameConvertOpts;
use crate::decoder_managed::grid::GridRowStripStitcher;
use crate::error::Error;
use crate::image::{AvifDepthMap, AvifGainMap};

/// Sentinel for `known_total_len` atomic meaning total length has not been announced yet.
pub(super) const UNKNOWN_TOTAL_LEN: u64 = u64::MAX;

/// Maximum disjoint spans bundled into one `read_many_at` call.
const MAX_BATCH_SPANS: usize = 32;

/// Buffer allocation & admission strategy parameterizing [`run_coro_decode`].
pub(super) trait DecodeBufStrategy: Send + Sync + Sized {
    const INPUT_CAP: usize;
    const CONTROLLED: bool;
    type Bytes: Send + Sync;
    type Error: std::error::Error
        + From<CoroutineError>
        + From<BudgetError>
        + From<At<Error>>
        + Send
        + Sync
        + 'static;

    fn alloc(&self, len: usize) -> Result<Self::Bytes, Self::Error>;
    fn alloc_box_payload(&self, payload_len: u64) -> Result<Self::Bytes, Self::Error>;
    fn try_alloc_cache_slice(&self, bytes: &[u8]) -> Option<Self::Bytes>;
    fn as_slice(buf: &Self::Bytes) -> &[u8];
    fn as_mut_slice(buf: &mut Self::Bytes) -> &mut [u8];
    fn into_vec(buf: Self::Bytes) -> Vec<u8>;
    fn can_batch_tile_row(&self) -> bool;
    fn storage_budget(&self) -> Option<&StorageBudget>;
    fn is_unexpected_eof(err: &Self::Error) -> bool;
}

/// Uncontrolled incremental strategy (64 KiB reads, `AllocPref`-backed `Vec<u8>`).
pub(super) struct UnboundedBuf {
    pub(super) alloc_pref: AllocPref,
}

impl DecodeBufStrategy for UnboundedBuf {
    const INPUT_CAP: usize = 64 * 1024;
    const CONTROLLED: bool = false;
    type Bytes = Vec<u8>;
    type Error = CoroutineCodecError;

    fn alloc(&self, len: usize) -> Result<Self::Bytes, Self::Error> {
        alloc_zeroed::<u8>(self.alloc_pref, true, len).map_err(Into::into)
    }

    fn alloc_box_payload(&self, payload_len: u64) -> Result<Self::Bytes, Self::Error> {
        let len = usize::try_from(payload_len).map_err(|_| at!(Error::OutOfMemory))?;
        self.alloc(len)
    }

    fn try_alloc_cache_slice(&self, bytes: &[u8]) -> Option<Self::Bytes> {
        Some(bytes.to_vec())
    }

    fn as_slice(buf: &Self::Bytes) -> &[u8] {
        buf.as_slice()
    }

    fn as_mut_slice(buf: &mut Self::Bytes) -> &mut [u8] {
        buf.as_mut_slice()
    }

    fn into_vec(buf: Self::Bytes) -> Vec<u8> {
        buf
    }

    fn can_batch_tile_row(&self) -> bool {
        true
    }

    fn storage_budget(&self) -> Option<&StorageBudget> {
        None
    }

    fn is_unexpected_eof(err: &Self::Error) -> bool {
        matches!(
            err,
            CoroutineCodecError::Coroutine(CoroutineError::Source(
                SourceError::UnexpectedEof { .. }
            ))
        )
    }
}

/// Controlled strategy (4 KiB reads, `StorageBudget`-admitted `OwnedStorage<u8>`).
pub(super) struct AdmittedBuf {
    pub(super) storage: StorageBudget,
}

impl DecodeBufStrategy for AdmittedBuf {
    const INPUT_CAP: usize = 4096;
    const CONTROLLED: bool = true;
    type Bytes = OwnedStorage<u8>;
    type Error = ControlledError;

    fn alloc(&self, len: usize) -> Result<Self::Bytes, Self::Error> {
        self.storage.bytes(len).map_err(Into::into)
    }

    fn alloc_box_payload(&self, payload_len: u64) -> Result<Self::Bytes, Self::Error> {
        let len = usize::try_from(payload_len).map_err(|_| BudgetError::SizeOverflow)?;
        self.alloc(len)
    }

    fn try_alloc_cache_slice(&self, bytes: &[u8]) -> Option<Self::Bytes> {
        self.storage.bytes(bytes.len()).ok().map(|mut part| {
            part.as_mut_slice().copy_from_slice(bytes);
            part
        })
    }

    fn as_slice(buf: &Self::Bytes) -> &[u8] {
        buf.as_slice()
    }

    fn as_mut_slice(buf: &mut Self::Bytes) -> &mut [u8] {
        buf.as_mut_slice()
    }

    fn into_vec(buf: Self::Bytes) -> Vec<u8> {
        buf.as_slice().to_vec()
    }

    fn can_batch_tile_row(&self) -> bool {
        false
    }

    fn storage_budget(&self) -> Option<&StorageBudget> {
        Some(&self.storage)
    }

    fn is_unexpected_eof(err: &Self::Error) -> bool {
        matches!(
            err,
            ControlledError::Coroutine(CoroutineError::Source(SourceError::UnexpectedEof { .. }))
        )
    }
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

/// Controlled coroutine error carrying `At<CodecError>` directly.
#[derive(Debug)]
pub(super) enum ControlledError {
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

/// Shared session state and pre-step / filter / lifecycle plumbing for both
/// [`super::incremental::AvifIncremental`] and [`super::controlled::AvifControlled`].
pub(super) struct CoroSession<D> {
    pub(super) inner: Option<D>,
    pub(super) job_pulse: Option<zencodec::SharedPulse>,
    pub(super) max_input_bytes: Option<u64>,
    pub(super) streams_flag: Arc<AtomicU8>,
    pub(super) known_total: Arc<AtomicU64>,
    pub(super) done: bool,
    pub(super) failed: bool,
}

impl<D> CoroSession<D> {
    /// Mark the session failed and drop the suspended coroutine immediately so
    /// any admitted buffers return their bytes to `StorageBudget` right away.
    pub(super) fn fail(&mut self) {
        self.failed = true;
        self.inner = None;
    }

    pub(super) fn check_pulses<E>(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
        wrap_native: impl FnOnce(At<Error>) -> E,
    ) -> Result<(), StepError<E>> {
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
            return Err(StepError::Codec(wrap_native(at!(Error::Cancelled(reason)))));
        }
        Ok(())
    }

    pub(super) fn check_input_preconditions<E>(
        &mut self,
        input: &Input<'_>,
        pulse: Option<&dyn zencodec::Pulse>,
        wrap_native: fn(At<Error>) -> E,
    ) -> Result<(), StepError<E>> {
        self.check_pulses(pulse, wrap_native)?;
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
                return Err(StepError::Codec(wrap_native(at!(Error::ResourceLimit(
                    e.to_string()
                )))));
            }
        }
        Ok(())
    }

    /// Ignore unrequested byte offers that do not cover the start of any
    /// outstanding request (preserving `total_len` EOF notifications so
    /// truncated inputs still fail promptly). Returns `None` when the caller
    /// should yield `Progress::need(0)`.
    pub(super) fn filter_input<'a>(reqs: &[InputRequest], input: Input<'a>) -> Option<Input<'a>> {
        if !reqs.is_empty() && !input.bytes.is_empty() {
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
                return input.total_len.map(|t| Input::empty().with_total_len(t));
            }
        }
        Some(input)
    }

    pub(super) fn streams_before_eof(&self) -> Option<bool> {
        match self.streams_flag.load(Ordering::Acquire) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }
}

/// Cached leading byte spans from a bounded AV1 sequence-header peek so the
/// full item read never re-requests those bytes.
struct PeekPrefixCache<B> {
    spans: Vec<(u64, B)>,
}

fn sync_known_total_len(known: &AtomicU64, total_len: &mut Option<u64>) {
    if total_len.is_none() {
        let v = known.load(Ordering::Acquire);
        if v != UNKNOWN_TOTAL_LEN {
            *total_len = Some(v);
        }
    }
}

fn decode_item_with_selection<S: DecodeBufStrategy>(
    av1: &mut Av1FrameBackend,
    strategy: &S,
    buf: S::Bytes,
    sel: crate::layer_select::LayerSelection,
    context: &'static str,
    pulse: Option<&zencodec::SharedPulse>,
    stop: &(impl Stop + ?Sized),
) -> Result<DecodedAv1Frame, S::Error> {
    av1.check_selection_supported(sel)?;
    if !av1.is_single_frame() && sel.is_default() {
        return av1
            .decode_resolved_frame_with_pulse(S::as_slice(&buf), sel, &[], context, pulse, stop)
            .map_err(Into::into);
    }
    let (alloc_pref, max_memory_bytes) = av1.alloc_pref_and_budget();
    let resolved = sel
        .resolve_for_backend_with_storage(
            av1.is_single_frame(),
            S::as_slice(&buf),
            alloc_pref,
            max_memory_bytes,
            strategy.storage_budget(),
        )
        .map_err(|e| match e {
            crate::layer_select::LayerResolveError::Native(err) => S::Error::from(err),
            crate::layer_select::LayerResolveError::Budget(err) => S::Error::from(err),
        })?;
    let visible = resolved.visible_spatial_ids;
    match resolved.bytes {
        crate::layer_select::LayerBytes::Borrowed(slice) => av1
            .decode_resolved_frame_with_pulse(slice, sel, visible.as_slice(), context, pulse, stop)
            .map_err(Into::into),
        crate::layer_select::LayerBytes::Owned(vec) => {
            drop(buf);
            av1.decode_resolved_frame_with_pulse(
                &vec,
                sel,
                visible.as_slice(),
                context,
                pulse,
                stop,
            )
            .map_err(Into::into)
        }
        crate::layer_select::LayerBytes::Admitted(admitted) => {
            drop(buf);
            av1.decode_resolved_frame_with_pulse(
                admitted.as_slice(),
                sel,
                visible.as_slice(),
                context,
                pulse,
                stop,
            )
            .map_err(Into::into)
        }
    }
}

fn check_job_pulse(pulse: Option<&zencodec::SharedPulse>) -> Result<(), At<Error>> {
    if let Some(p) = pulse {
        p.check().map_err(|r| at!(Error::Cancelled(r)))?;
    }
    Ok(())
}

async fn read_range_chunked<E>(
    ctx: &mut CoroutineContext,
    offset: u64,
    out: &mut [u8],
    chunk_cap: usize,
    job_pulse: Option<&zencodec::SharedPulse>,
) -> Result<(), E>
where
    E: From<CoroutineError> + From<At<Error>>,
{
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

async fn read_box_header_coro<E>(
    ctx: &mut CoroutineContext,
    offset: u64,
    total_len: Option<u64>,
    job_pulse: Option<&zencodec::SharedPulse>,
) -> Result<BoxHeader, E>
where
    E: From<CoroutineError> + From<At<Error>>,
{
    check_job_pulse(job_pulse)?;
    let mut hdr = [0u8; 16];
    ctx.read_exact_at(offset, &mut hdr[..8]).await?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    if size32 == 1 {
        let ext_off = offset
            .checked_add(8)
            .ok_or_else(|| at!(Error::Malformed("box header offset overflow")))?;
        ctx.read_exact_at(ext_off, &mut hdr[8..16]).await?;
        parse_box_header(&hdr, offset, total_len).map_err(|e| E::from(e.map_error(Error::Parse)))
    } else {
        parse_box_header(&hdr[..8], offset, total_len)
            .map_err(|e| E::from(e.map_error(Error::Parse)))
    }
}

async fn scan_remaining_mdat_headers<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    mut offset: u64,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    mdat_ranges: &mut Vec<MdatRange>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
) -> Result<(), S::Error> {
    loop {
        check_job_pulse(job_pulse)?;
        sync_known_total_len(known_total, total_len);
        if let Some(total) = *total_len
            && offset >= total
        {
            break;
        }
        let header =
            match read_box_header_coro::<S::Error>(ctx, offset, *total_len, job_pulse).await {
                Ok(h) => h,
                Err(e) if S::is_unexpected_eof(&e) => break,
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
            push_mdat_range(
                mdat_ranges,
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
    Ok(())
}

async fn read_slices_into_buf<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    slices: &[PlannedExtent],
    buf: &mut [u8],
    job_pulse: Option<&zencodec::SharedPulse>,
    mut peek_cache: Option<&mut Option<PeekPrefixCache<S::Bytes>>>,
) -> Result<(), S::Error> {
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
            let src = S::as_slice(&cached);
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
        && total_file_bytes <= S::INPUT_CAP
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
            read_range_chunked::<S::Error>(
                ctx,
                off,
                &mut buf[start..start + len],
                S::INPUT_CAP,
                job_pulse,
            )
            .await?;
        }
    }
    Ok(())
}

/// Allocate `bytes` through `strategy`, evicting any held sequence-header prefix
/// cache if the first reservation fails under a tight `StorageBudget`.
fn alloc_with_cache_eviction<S: DecodeBufStrategy>(
    strategy: &S,
    bytes: usize,
    peek_cache: Option<&mut Option<PeekPrefixCache<S::Bytes>>>,
) -> Result<S::Bytes, S::Error> {
    match strategy.alloc(bytes) {
        Ok(buf) => Ok(buf),
        Err(first_err) => {
            if let Some(slot) = peek_cache
                && slot.take().is_some()
            {
                strategy.alloc(bytes)
            } else {
                Err(first_err)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn read_item_coro_inner<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
    mut peek_cache: Option<&mut Option<PeekPrefixCache<S::Bytes>>>,
    match_spans: bool,
    max_bytes: Option<u64>,
) -> Result<S::Bytes, S::Error> {
    sync_known_total_len(known_total, total_len);
    if location_needs_eof_bounds(loc) && total_len.is_none() {
        let len = ctx.len().await?;
        check_input_limit(limits, len)?;
        *total_len = Some(len);
    }
    let plan =
        plan_item_read_with_limit(loc, mdat_ranges, idat_range, *total_len, limits, max_bytes)?;
    let mut buf = alloc_with_cache_eviction(strategy, plan.total_bytes, peek_cache.as_deref_mut())?;
    read_slices_into_buf::<S>(
        ctx,
        &plan.slices,
        S::as_mut_slice(&mut buf),
        job_pulse,
        if match_spans {
            peek_cache.as_deref_mut()
        } else {
            None
        },
    )
    .await?;
    if match_spans && let Some(slot) = peek_cache {
        *slot = None;
    }
    Ok(buf)
}

#[allow(clippy::too_many_arguments)]
async fn read_item_coro<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
    peek_cache: Option<&mut Option<PeekPrefixCache<S::Bytes>>>,
) -> Result<S::Bytes, S::Error> {
    read_item_coro_inner(
        ctx,
        strategy,
        loc,
        mdat_ranges,
        idat_range,
        known_total,
        total_len,
        limits,
        job_pulse,
        peek_cache,
        true,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn read_item_coro_for_layer<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
    mut peek_cache: Option<&mut Option<PeekPrefixCache<S::Bytes>>>,
    sel: &crate::layer_select::LayerSelection,
) -> Result<S::Bytes, S::Error> {
    let candidates = sel.a1lx_prefix_candidates()?;
    for &limit in &candidates {
        let buf = read_item_coro_limited(
            ctx,
            strategy,
            loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            limits,
            job_pulse,
            peek_cache.as_deref_mut(),
            Some(limit),
        )
        .await?;
        if sel.prefix_satisfies_target(S::as_slice(&buf)) {
            return Ok(buf);
        }
    }
    read_item_coro(
        ctx,
        strategy,
        loc,
        mdat_ranges,
        idat_range,
        known_total,
        total_len,
        limits,
        job_pulse,
        peek_cache,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn read_item_coro_limited<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
    peek_cache: Option<&mut Option<PeekPrefixCache<S::Bytes>>>,
    max_bytes: Option<u64>,
) -> Result<S::Bytes, S::Error> {
    read_item_coro_inner(
        ctx,
        strategy,
        loc,
        mdat_ranges,
        idat_range,
        known_total,
        total_len,
        limits,
        job_pulse,
        peek_cache,
        true,
        max_bytes,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn read_item_coro_evict_only<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
    peek_cache: &mut Option<PeekPrefixCache<S::Bytes>>,
) -> Result<S::Bytes, S::Error> {
    read_item_coro_inner(
        ctx,
        strategy,
        loc,
        mdat_ranges,
        idat_range,
        known_total,
        total_len,
        limits,
        job_pulse,
        Some(peek_cache),
        false,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn read_tile_row_batched<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    meta: &SparseAvifMeta,
    row: usize,
    cols: usize,
    col_range: std::ops::Range<usize>,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
    peek_cache: &mut Option<PeekPrefixCache<S::Bytes>>,
) -> Result<Vec<S::Bytes>, S::Error> {
    sync_known_total_len(known_total, total_len);
    let col_count = col_range.len();
    let mut single_extent_ranges: Vec<(u64, usize)> = Vec::with_capacity(col_count);
    let mut can_batch = col_count > 1 && col_count <= MAX_BATCH_SPANS && peek_cache.is_none();
    let mut batch_bytes = 0usize;

    if can_batch {
        for col in col_range.clone() {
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
            let tile_sel = crate::layer_select::LayerSelection::from_sparse_tile(meta, tile_idx)?;
            let candidates = tile_sel.a1lx_prefix_candidates()?;
            check_location_to_end_bounds(loc, mdat_ranges, *total_len)?;
            let (off, raw_len) =
                resolve_extent_range(&loc.extents()[0], mdat_ranges, idat_range, *total_len)?;
            let len = match candidates.first().copied() {
                Some(lim) if lim <= raw_len => lim,
                _ => raw_len,
            };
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
            if next > S::INPUT_CAP {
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
        let mut buffers: Vec<S::Bytes> = Vec::with_capacity(col_count);
        for &(_, len) in &single_extent_ranges {
            buffers.push(strategy.alloc(len)?);
        }
        {
            let mut reqs: Vec<(u64, &mut [u8])> = single_extent_ranges
                .iter()
                .zip(buffers.iter_mut())
                .filter(|&(&(_, len), _)| len > 0)
                .map(|(&(off, _), buf)| (off, S::as_mut_slice(buf)))
                .collect();
            if !reqs.is_empty() {
                ctx.read_many_at(&mut reqs).await?;
            }
        }
        for (col_off, col) in col_range.enumerate() {
            let tile_idx = row * cols + col;
            let tile_sel = crate::layer_select::LayerSelection::from_sparse_tile(meta, tile_idx)?;
            if tile_sel.target_layer.is_some()
                && !tile_sel.prefix_satisfies_target(S::as_slice(&buffers[col_off]))
            {
                let loc = meta
                    .tile_extents(tile_idx)
                    .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
                    .clone();
                buffers[col_off] = read_item_coro_for_layer(
                    ctx,
                    strategy,
                    &loc,
                    mdat_ranges,
                    idat_range,
                    known_total,
                    total_len,
                    limits,
                    job_pulse,
                    if row == 0 && col == 0 {
                        Some(peek_cache)
                    } else {
                        None
                    },
                    &tile_sel,
                )
                .await?;
            }
        }
        return Ok(buffers);
    }

    let mut buffers = Vec::with_capacity(col_count);
    for col in col_range {
        check_job_pulse(job_pulse)?;
        let tile_idx = row * cols + col;
        let tile_sel = crate::layer_select::LayerSelection::from_sparse_tile(meta, tile_idx)?;
        let loc = meta
            .tile_extents(tile_idx)
            .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
            .clone();
        let bytes = read_item_coro_for_layer(
            ctx,
            strategy,
            &loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            limits,
            job_pulse,
            if row == 0 && col == 0 {
                Some(peek_cache)
            } else {
                None
            },
            &tile_sel,
        )
        .await?;
        buffers.push(bytes);
    }
    Ok(buffers)
}

#[allow(clippy::too_many_arguments)]
async fn decode_grid_tile_row_into_strip_stitcher<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    av1: &mut Av1FrameBackend,
    meta: &SparseAvifMeta,
    row: usize,
    cols: usize,
    col_range: std::ops::Range<usize>,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
    peek_cache: &mut Option<PeekPrefixCache<S::Bytes>>,
    tile_opts: FrameConvertOpts,
    expected_tile: &mut Option<(u32, u32, PixelFormat)>,
    row_stitcher: &mut GridRowStripStitcher,
    probe_native: &crate::image::ImageInfo,
    source_color: &zencodec::decode::SourceColor,
    stop: &(impl Stop + ?Sized),
) -> Result<(), S::Error> {
    if strategy.can_batch_tile_row() {
        let tile_buffers = read_tile_row_batched(
            ctx,
            strategy,
            meta,
            row,
            cols,
            col_range.clone(),
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            limits,
            job_pulse,
            peek_cache,
        )
        .await?;
        let tile_pulse = if av1.is_single_frame() {
            None
        } else {
            job_pulse
        };
        for (col_off, tile_buf) in tile_buffers.into_iter().enumerate() {
            check_job_pulse(job_pulse)?;
            let col = col_range.start + col_off;
            let tile_idx = row * cols + col;
            let tile_sel = crate::layer_select::LayerSelection::from_sparse_tile(meta, tile_idx)?;
            let frame = decode_item_with_selection(
                av1,
                strategy,
                tile_buf,
                tile_sel,
                "Failed to decode grid tile",
                tile_pulse,
                stop,
            )?;
            let (tw, th, tbd, tmono) = frame.dims_depth_mono();
            row_stitcher.precheck_decoded_tile(tw, th, tbd, tmono, tile_opts.prefer_8bit)?;
            let (tile_px, _) = convert_sparse_frame(meta, frame, None, tile_opts, None, stop)?;
            row_stitcher.push_tile_at(col, tile_px, expected_tile, |fmt| {
                spec_for_source(descriptor_with_cicp(fmt, probe_native), source_color)
            })?;
        }
    } else {
        let tile_pulse = if av1.is_single_frame() {
            None
        } else {
            job_pulse
        };
        for col in col_range {
            check_job_pulse(job_pulse)?;
            let tile_idx = row * cols + col;
            let tile_sel = crate::layer_select::LayerSelection::from_sparse_tile(meta, tile_idx)?;
            let loc = meta
                .tile_extents(tile_idx)
                .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
                .clone();
            let tile_buf = read_item_coro_for_layer(
                ctx,
                strategy,
                &loc,
                mdat_ranges,
                idat_range,
                known_total,
                total_len,
                limits,
                job_pulse,
                if row == 0 && col == 0 {
                    Some(peek_cache)
                } else {
                    None
                },
                &tile_sel,
            )
            .await?;
            let frame = decode_item_with_selection(
                av1,
                strategy,
                tile_buf,
                tile_sel,
                "Failed to decode grid tile",
                tile_pulse,
                stop,
            )?;
            let (tw, th, tbd, tmono) = frame.dims_depth_mono();
            row_stitcher.precheck_decoded_tile(tw, th, tbd, tmono, tile_opts.prefer_8bit)?;
            let (tile_px, _) = convert_sparse_frame(meta, frame, None, tile_opts, None, stop)?;
            row_stitcher.push_tile_at(col, tile_px, expected_tile, |fmt| {
                spec_for_source(descriptor_with_cicp(fmt, probe_native), source_color)
            })?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn decode_grid_tile_row_into_stitcher<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    av1: &mut Av1FrameBackend,
    meta: &SparseAvifMeta,
    row: usize,
    cols: usize,
    col_range: std::ops::Range<usize>,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
    peek_cache: &mut Option<PeekPrefixCache<S::Bytes>>,
    tile_opts: FrameConvertOpts,
    stitcher: &mut crate::decoder_managed::grid::GridOverlayStitcher,
    stop: &(impl Stop + ?Sized),
) -> Result<(), S::Error> {
    if strategy.can_batch_tile_row() {
        let tile_buffers = read_tile_row_batched(
            ctx,
            strategy,
            meta,
            row,
            cols,
            col_range.clone(),
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            limits,
            job_pulse,
            peek_cache,
        )
        .await?;
        let tile_pulse = if av1.is_single_frame() {
            None
        } else {
            job_pulse
        };
        for (col_off, tile_buf) in tile_buffers.into_iter().enumerate() {
            check_job_pulse(job_pulse)?;
            let col = col_range.start + col_off;
            let tile_idx = row * cols + col;
            let tile_sel = crate::layer_select::LayerSelection::from_sparse_tile(meta, tile_idx)?;
            let frame = decode_item_with_selection(
                av1,
                strategy,
                tile_buf,
                tile_sel,
                "Failed to decode grid tile",
                tile_pulse,
                stop,
            )?;
            let (tw, th, tbd, tmono) = frame.dims_depth_mono();
            stitcher.precheck_decoded_tile_with_mono(tw, th, tbd, tmono, tile_opts.prefer_8bit)?;
            let (tile_px, tile_info) =
                convert_sparse_frame(meta, frame, None, tile_opts, None, stop)?;
            stitcher.push_tile_at(row, col, tile_px, tile_info.chroma_sampling)?;
        }
    } else {
        let tile_pulse = if av1.is_single_frame() {
            None
        } else {
            job_pulse
        };
        for col in col_range {
            check_job_pulse(job_pulse)?;
            let tile_idx = row * cols + col;
            let tile_sel = crate::layer_select::LayerSelection::from_sparse_tile(meta, tile_idx)?;
            let loc = meta
                .tile_extents(tile_idx)
                .ok_or_else(|| at!(Error::Malformed("tile index out of bounds")))?
                .clone();
            let tile_buf = read_item_coro_for_layer(
                ctx,
                strategy,
                &loc,
                mdat_ranges,
                idat_range,
                known_total,
                total_len,
                limits,
                job_pulse,
                if row == 0 && col == 0 {
                    Some(peek_cache)
                } else {
                    None
                },
                &tile_sel,
            )
            .await?;
            let frame = decode_item_with_selection(
                av1,
                strategy,
                tile_buf,
                tile_sel,
                "Failed to decode grid tile",
                tile_pulse,
                stop,
            )?;
            let (tw, th, tbd, tmono) = frame.dims_depth_mono();
            stitcher.precheck_decoded_tile_with_mono(tw, th, tbd, tmono, tile_opts.prefer_8bit)?;
            let (tile_px, tile_info) =
                convert_sparse_frame(meta, frame, None, tile_opts, None, stop)?;
            stitcher.push_tile_at(row, col, tile_px, tile_info.chroma_sampling)?;
        }
    }
    Ok(())
}

fn cache_from_strategy<S: DecodeBufStrategy>(
    slices: &[PlannedExtent],
    buf: S::Bytes,
    strategy: &S,
) -> Option<PeekPrefixCache<S::Bytes>> {
    if slices.len() == 1 {
        let off = slices[0].file_offset;
        Some(PeekPrefixCache {
            spans: vec![(off, buf)],
        })
    } else {
        // Multi-extent peek: retain individual slices or drop `buf` if
        // budget credit is tight (re-reading ≤ 4 KiB after adoption is cheap).
        let mut spans = Vec::with_capacity(slices.len());
        let mut all_admitted = true;
        for s in slices {
            match strategy
                .try_alloc_cache_slice(&S::as_slice(&buf)[s.dst_start..s.dst_start + s.len])
            {
                Some(part) => spans.push((s.file_offset, part)),
                None => {
                    all_admitted = false;
                    break;
                }
            }
        }
        drop(buf);
        if all_admitted && !spans.is_empty() {
            Some(PeekPrefixCache { spans })
        } else {
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn peek_av1_seq_header_bounded_coro<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    loc: &ItemLocation,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
) -> Result<(Option<AV1Metadata>, Option<PeekPrefixCache<S::Bytes>>), S::Error> {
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
    let mut buf = strategy.alloc(initial.total_bytes)?;
    read_slices_into_buf::<S>(
        ctx,
        &initial.slices,
        S::as_mut_slice(&mut buf),
        job_pulse,
        None,
    )
    .await?;
    let parsed_initial = AV1Metadata::parse_sequence_header_prefix(S::as_slice(&buf)).ok();
    let mut cache = cache_from_strategy(&initial.slices, buf, strategy);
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
        return Ok((parsed_initial, cache));
    }
    let mut ext_buf = alloc_with_cache_eviction(strategy, extended.total_bytes, Some(&mut cache))?;
    read_slices_into_buf::<S>(
        ctx,
        &extended.slices,
        S::as_mut_slice(&mut ext_buf),
        job_pulse,
        Some(&mut cache),
    )
    .await?;
    let parsed = AV1Metadata::parse_sequence_header_prefix(S::as_slice(&ext_buf)).ok();
    let ext_cache = cache_from_strategy(&extended.slices, ext_buf, strategy);
    Ok((parsed, ext_cache))
}

#[allow(clippy::too_many_arguments)]
async fn load_details_supplements_coro<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    job: &AvifDecodeJob,
    meta: &mut SparseAvifMeta,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    job_pulse: Option<&zencodec::SharedPulse>,
    existing_gain_map: Option<AvifGainMap>,
) -> Result<
    (
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<AvifGainMap>,
        Option<AvifDepthMap>,
    ),
    S::Error,
> {
    let allow_exif = job.policy.as_ref().is_none_or(|p| p.resolve_exif(true));
    let allow_xmp = job.policy.as_ref().is_none_or(|p| p.resolve_xmp(true));

    let exif = if allow_exif && let Some(loc) = meta.exif_extents().cloned() {
        let raw = read_item_coro(
            ctx,
            strategy,
            &loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            &job.limits,
            job_pulse,
            None,
        )
        .await?;
        let parsed = decode_exif_lenient(S::as_slice(&raw));
        drop(raw);
        parsed
    } else {
        None
    };

    let xmp = if allow_xmp && let Some(loc) = meta.xmp_extents().cloned() {
        let raw = read_item_coro(
            ctx,
            strategy,
            &loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            &job.limits,
            job_pulse,
            None,
        )
        .await?;
        Some(S::into_vec(raw))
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
                strategy,
                &tmap_loc,
                mdat_ranges,
                idat_range,
                known_total,
                total_len,
                &job.limits,
                job_pulse,
                None,
            )
            .await?;
            meta.parse_gain_map_metadata(S::as_slice(&tmap_bytes))
                .map_err(|e| S::Error::from(e.map_error(Error::Parse)))?;
            drop(tmap_bytes);
        }
        if let (Some(gm_meta), Some(gm_loc)) = (
            meta.gain_map_metadata().cloned(),
            meta.gain_map_extents().cloned(),
        ) {
            let gm_buf = read_item_coro(
                ctx,
                strategy,
                &gm_loc,
                mdat_ranges,
                idat_range,
                known_total,
                total_len,
                &job.limits,
                job_pulse,
                None,
            )
            .await?;
            Some(AvifGainMap {
                metadata: gm_meta,
                gain_map_data: S::into_vec(gm_buf),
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
            strategy,
            &depth_loc,
            mdat_ranges,
            idat_range,
            known_total,
            total_len,
            &job.limits,
            job_pulse,
            None,
        )
        .await?;
        Some(AvifDepthMap {
            data: S::into_vec(data),
        })
    } else {
        None
    };

    Ok((exif, xmp, gain_map, depth_map))
}

pub(super) async fn run_coro_decode<S: DecodeBufStrategy>(
    mut ctx: CoroutineContext,
    job: AvifDecodeJob,
    preferred: Vec<PixelFormat>,
    strategy: S,
    streams_flag: Arc<AtomicU8>,
    known_total: Arc<AtomicU64>,
) -> Result<OutputInfo, S::Error> {
    let job_pulse = job.pulse.clone();
    check_job_pulse(job_pulse.as_ref())?;
    let stop: &dyn Stop = match &job_pulse {
        Some(p) => p,
        None => &enough::Unstoppable,
    };

    let cfg = job.effective_config();
    super::seekable::validate_sparse_backend(&cfg)?;
    let parse_cfg = parse_config_from(&cfg);

    // 1. Minimal top-level box header walk (skipping `mdat`, `moov`, unknown payloads).
    let mut offset = 0u64;
    let mut total_len: Option<u64> = None;
    let mut ftyp_payload: Option<S::Bytes> = None;
    let mut meta_payload: Option<(S::Bytes, u64, u64, u64)> = None;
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
            match read_box_header_coro::<S::Error>(&mut ctx, offset, total_len, job_pulse.as_ref())
                .await
            {
                Ok(h) => h,
                Err(e) if box_index > 0 && S::is_unexpected_eof(&e) => break,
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
            check_memory_limit(&job.limits, payload_len)?;
            let mut buf = strategy.alloc_box_payload(payload_len)?;
            read_range_chunked::<S::Error>(
                &mut ctx,
                header.payload_offset(),
                S::as_mut_slice(&mut buf),
                S::INPUT_CAP,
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
            check_memory_limit(&job.limits, payload_len)?;
            let mut buf = strategy.alloc_box_payload(payload_len)?;
            read_range_chunked::<S::Error>(
                &mut ctx,
                header.payload_offset(),
                S::as_mut_slice(&mut buf),
                S::INPUT_CAP,
                job_pulse.as_ref(),
            )
            .await?;
            meta_payload = Some((buf, header.offset(), header.payload_offset(), box_end));
        } else if header.fourcc() == *b"mdat" {
            push_mdat_range(
                &mut mdat_ranges,
                MdatRange {
                    payload_offset: header.payload_offset(),
                    payload_len,
                },
            );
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
        S::as_slice(&ftyp),
        S::as_slice(&meta_bytes),
        meta_offset,
        &parse_cfg,
        stop,
    )
    .map_err(|e| S::Error::from(e.map_error(Error::Parse)))?;
    let idat_range = meta.idat_range_in_meta().map(|(s, e)| IdatFileRange {
        payload_offset: meta_payload_offset.saturating_add(s as u64),
        payload_len: (e - s) as u64,
    });
    // Release container buffers immediately: zero coded `idat` or container
    // bytes stay held across the header/interpretation boundary!
    drop(ftyp);
    drop(meta_bytes);

    if any_item_needs_mdat_bounds(&meta, true) {
        needed_eof_for_header = true;
        scan_remaining_mdat_headers::<S>(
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

    // 2. Resolve grid or overlay descriptor if needed.
    if meta.is_overlay() {
        if meta.has_alpha() {
            return Err(at!(Error::Unsupported(
                "iovl overlay item with auxiliary alpha on the iovl itself is not supported",
            ))
            .into());
        }
        if meta.overlay_config().is_none() {
            let desc_loc = meta
                .overlay_descriptor_extents()
                .ok_or_else(|| at!(Error::Malformed("missing iovl descriptor extents")))?
                .clone();
            let iovl_bytes = read_item_coro(
                &mut ctx,
                &strategy,
                &desc_loc,
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                job_pulse.as_ref(),
                None,
            )
            .await?;
            meta.resolve_overlay(S::as_slice(&iovl_bytes))
                .map_err(|e| S::Error::from(e.map_error(Error::Parse)))?;
            drop(iovl_bytes);
        }
        for i in 0..meta.overlay_layer_count() {
            let needs_grid = meta
                .overlay_layer(i)
                .is_some_and(|l| l.is_grid() && l.grid_config().is_none());
            if needs_grid {
                let desc_loc = meta
                    .overlay_layer(i)
                    .and_then(|l| l.grid_descriptor_extents())
                    .ok_or_else(|| at!(Error::Malformed("missing overlay grid descriptor")))?
                    .clone();
                let grid_bytes = read_item_coro(
                    &mut ctx,
                    &strategy,
                    &desc_loc,
                    &mdat_ranges,
                    idat_range,
                    &known_total,
                    &mut total_len,
                    &job.limits,
                    job_pulse.as_ref(),
                    None,
                )
                .await?;
                meta.overlay_layer_mut(i)
                    .ok_or_else(|| at!(Error::Malformed("overlay layer index out of bounds")))?
                    .resolve_grid(S::as_slice(&grid_bytes))
                    .map_err(|e| S::Error::from(e.map_error(Error::Parse)))?;
                drop(grid_bytes);
            }
        }
    } else if meta.is_grid() {
        reject_grid_alpha(&meta)?;
        if meta.grid_config().is_none() {
            let desc_loc = meta
                .grid_descriptor_extents()
                .ok_or_else(|| at!(Error::Malformed("missing grid descriptor extents")))?
                .clone();
            let grid_bytes = read_item_coro(
                &mut ctx,
                &strategy,
                &desc_loc,
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                job_pulse.as_ref(),
                None,
            )
            .await?;
            meta.resolve_grid(S::as_slice(&grid_bytes))
                .map_err(|e| S::Error::from(e.map_error(Error::Parse)))?;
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
        let tmap_bytes = read_item_coro(
            &mut ctx,
            &strategy,
            &tmap_loc,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &job.limits,
            job_pulse.as_ref(),
            None,
        )
        .await?;
        meta.parse_gain_map_metadata(S::as_slice(&tmap_bytes))
            .map_err(|e| S::Error::from(e.map_error(Error::Parse)))?;
        drop(tmap_bytes);
    }

    // 4. Bounded AV1 sequence header peek (≤ 4 KiB) ONLY if `meta` lacks `ispe`, `av1C`, or `colr`.
    //    NEVER falls back to reading the full coded `mdat` payload before `HeaderReady`/adoption!
    let mut header_announced = false;
    let mut peek_cache: Option<PeekPrefixCache<S::Bytes>> = None;
    let mut unavailable: Option<InterpretationUnavailable> = None;
    let av1_meta = if needs_av1_seq_header_peek(&meta) {
        if S::CONTROLLED
            && let Ok(provisional_native) = build_probe_native_info(
                &meta,
                None,
                cfg.apply_clean_aperture,
                None,
                None,
                None,
                None,
            )
        {
            let prov_grid_rows = if meta.is_grid()
                && !super::orientation::will_auto_orient(job.orientation)
                && !meta.is_overlay()
                && meta.pre_transforms().is_empty()
                && !(matches!(job.gain_map_render, GainMapRender::ReconstructHdr { .. })
                    && meta.has_gain_map())
            {
                meta.grid_config().map(|g| g.rows)
            } else {
                None
            };
            job.check_streaming_decode_limits(
                &provisional_native,
                cfg.prefer_8bit && (prov_grid_rows.is_some() || meta.is_overlay()),
                prov_grid_rows,
            )?;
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
        let (parsed, cache) = peek_av1_seq_header_bounded_coro(
            &mut ctx,
            &strategy,
            &loc,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &job.limits,
            job_pulse.as_ref(),
        )
        .await?;
        peek_cache = cache;
        if S::CONTROLLED && parsed.is_none() {
            unavailable = Some(InterpretationUnavailable::IncompleteColorMetadata);
        }
        parsed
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
    super::info::apply_decode_policy_to_native(&mut probe_native, job.policy.as_ref());
    let plan = build_decode_plan(&job, &meta, &probe_native, &preferred, stop)?;

    if S::CONTROLLED {
        let output_bytes = u64::from(plan.output_width)
            .checked_mul(u64::from(plan.output_height))
            .and_then(|n| n.checked_mul(plan.output_format.layout().bytes_per_pixel() as u64))
            .ok_or(BudgetError::SizeOverflow)?;
        job.limits
            .check_output_size(output_bytes)
            .map_err(|e| at!(Error::ResourceLimit(e.to_string())))?;
    }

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

    let adopted_info = plan.codec_info.clone();
    let adopted_format = plan.output_format.clone();
    if S::CONTROLLED {
        let has_icc = matches!(meta.color_info(), Some(ColorInformation::IccProfile(_)));
        if has_icc
            && job
                .policy
                .as_ref()
                .is_some_and(|p| p.allow_icc == Some(false))
        {
            unavailable = Some(InterpretationUnavailable::ForbiddenColorMetadata);
        }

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
    } else {
        // Announce header readiness BEFORE fetching any `mdat` pixel payloads!
        ctx.set_info(plan.codec_info.clone());
        ctx.set_output_pixel_format(plan.output_format.clone());
        ctx.announce(MetadataUpdate::HeaderReady).await?;
    }

    // --- Header ready / adoption granted! Now fetch pixel items, decode, and emit rows. ---
    check_job_pulse(job_pulse.as_ref())?;
    let mut av1 = Av1FrameBackend::new_for_managed(&cfg)?;
    let tile_opts = FrameConvertOpts {
        prefer_8bit: cfg.prefer_8bit,
        native_gray: false,
        apply_clean_aperture: false,
        alloc_pref: cfg.alloc_pref,
    };

    // 5. Whole-image path (`ReconstructHdr`, orientation bake, `iovl`, or `iden` pre-transforms).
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
            let gm_buf = read_item_coro_evict_only(
                &mut ctx,
                &strategy,
                &gm_loc,
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                job_pulse.as_ref(),
                &mut peek_cache,
            )
            .await?;
            let gm_bytes = S::into_vec(gm_buf);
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

        // Once controlled decode adopts an interpretation format (`adopted_format`),
        // hold finalized output to that adopted format instead of rejecting post-composite
        // surprises such as monochrome layers covering a colored canvas fill.
        let effective_preferred: &[PixelFormat] =
            if S::CONTROLLED && plan.reconstruct_headroom.is_none() {
                core::slice::from_ref(&adopted_format)
            } else {
                &preferred
            };

        let mut avif_probe = None;
        let (pixels, native_info) = if meta.is_overlay() {
            decode_overlay_coro(
                &mut ctx,
                &strategy,
                &meta,
                &probe_native,
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                job_pulse.as_ref(),
                &cfg,
                &mut av1,
                gain_map.clone(),
                super::orientation::will_auto_orient(job.orientation),
                plan.reconstruct_headroom.is_some(),
                effective_preferred,
                stop,
            )
            .await?
        } else if meta.is_grid() {
            let grid = meta
                .grid_config()
                .ok_or_else(|| at!(Error::Malformed("missing grid config")))?
                .clone();
            let cols = grid.columns as usize;
            let rows = grid.rows as usize;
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
                } else if let Some(tile0_loc) = meta.tile_extents(0).cloned() {
                    let (parsed, cache) = peek_av1_seq_header_bounded_coro(
                        &mut ctx,
                        &strategy,
                        &tile0_loc,
                        &mdat_ranges,
                        idat_range,
                        &known_total,
                        &mut total_len,
                        &job.limits,
                        job_pulse.as_ref(),
                    )
                    .await?;
                    if peek_cache.is_none() {
                        peek_cache = cache;
                    }
                    parsed
                        .map(|m| (m.max_frame_width.get(), m.max_frame_height.get()))
                        .unwrap_or((0, 0))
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
            for row in row_range {
                decode_grid_tile_row_into_stitcher(
                    &mut ctx,
                    &strategy,
                    &mut av1,
                    &meta,
                    row,
                    cols,
                    col_range.clone(),
                    &mdat_ranges,
                    idat_range,
                    &known_total,
                    &mut total_len,
                    &job.limits,
                    job_pulse.as_ref(),
                    &mut peek_cache,
                    tile_opts,
                    &mut stitcher,
                    stop,
                )
                .await?;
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
            info.gain_map = gain_map.clone();
            (stitched, info)
        } else {
            let sel = crate::layer_select::LayerSelection::from_sparse_primary(&meta)?;
            let primary_buf = read_item_coro_for_layer(
                &mut ctx,
                &strategy,
                meta.primary_extents(),
                &mdat_ranges,
                idat_range,
                &known_total,
                &mut total_len,
                &job.limits,
                job_pulse.as_ref(),
                Some(&mut peek_cache),
                &sel,
            )
            .await?;
            avif_probe = build_avif_probe(&meta, S::as_slice(&primary_buf), saw_moov);
            let primary_frame = decode_item_with_selection(
                &mut av1,
                &strategy,
                primary_buf,
                sel,
                "Failed to decode primary frame",
                job_pulse.as_ref(),
                stop,
            )?;
            let alpha_pulse = if av1.is_single_frame() {
                None
            } else {
                job_pulse.as_ref()
            };
            let alpha_frame = if let Some(alpha_loc) = meta.alpha_extents().cloned() {
                let alpha_buf = read_item_coro(
                    &mut ctx,
                    &strategy,
                    &alpha_loc,
                    &mdat_ranges,
                    idat_range,
                    &known_total,
                    &mut total_len,
                    &job.limits,
                    job_pulse.as_ref(),
                    None,
                )
                .await?;
                let frame = av1.decode_frame_with_pulse(
                    S::as_slice(&alpha_buf),
                    "Failed to decode alpha frame",
                    alpha_pulse,
                    stop,
                )?;
                drop(alpha_buf);
                Some(frame)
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
                gain_map.clone(),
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

        let finalized = finalize_whole_image(
            &job,
            pixels,
            &native_info,
            effective_preferred,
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
        if S::CONTROLLED {
            if out_fmt != adopted_format || w != plan.output_width || h != plan.output_height {
                return Err(at!(Error::Malformed(
                    "controlled AVIF output geometry or pixel format changed after adoption"
                ))
                .into());
            }
        } else if out_fmt != plan.output_format {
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
            &strategy,
            &job,
            &mut meta,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            job_pulse.as_ref(),
            gain_map,
        )
        .await?;
        let mut final_info = adopted_info;
        if let Some(exif_bytes) = exif {
            final_info = final_info.with_exif(exif_bytes);
        }
        if let Some(xmp_bytes) = xmp {
            final_info = final_info.with_xmp(xmp_bytes);
        }
        if !S::CONTROLLED
            && let Some((max_cll, max_fall)) = cll
        {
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
        let mut final_fmt = adopted_format.clone();
        let mut first_row = true;

        let known_tile_dims = if job.crop_hint.is_some() || crop_plan.clap_crop.is_some() {
            if let Some(ispe) = meta
                .tile_spatial_extents()
                .filter(|s| s.width > 0 && s.height > 0)
            {
                Some((ispe.width, ispe.height))
            } else if let Some(ref m) = av1_meta {
                Some((m.max_frame_width.get(), m.max_frame_height.get()))
            } else if let Some(tile0_loc) = meta.tile_extents(0).cloned() {
                let (parsed, cache) = peek_av1_seq_header_bounded_coro(
                    &mut ctx,
                    &strategy,
                    &tile0_loc,
                    &mdat_ranges,
                    idat_range,
                    &known_total,
                    &mut total_len,
                    &job.limits,
                    job_pulse.as_ref(),
                )
                .await?;
                if peek_cache.is_none() {
                    peek_cache = cache;
                }
                parsed.map(|m| (m.max_frame_width.get(), m.max_frame_height.get()))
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
            check_job_pulse(job_pulse.as_ref())?;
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
                decode_grid_tile_row_into_strip_stitcher(
                    &mut ctx,
                    &strategy,
                    &mut av1,
                    &meta,
                    row,
                    cols,
                    col_range,
                    &mdat_ranges,
                    idat_range,
                    &known_total,
                    &mut total_len,
                    &job.limits,
                    job_pulse.as_ref(),
                    &mut peek_cache,
                    tile_opts,
                    &mut expected_tile,
                    &mut row_stitcher,
                    &probe_native,
                    &source_color,
                    stop,
                )
                .await?;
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
            if S::CONTROLLED {
                if strip.format() != &adopted_format {
                    return Err(at!(Error::Malformed(
                        "controlled AVIF grid strip format changed after adoption"
                    ))
                    .into());
                }
            } else if first_row {
                final_fmt = strip.format().clone();
                if final_fmt != plan.output_format {
                    ctx.set_output_pixel_format(final_fmt.clone());
                }
                first_row = false;
            }
            let view = strip.as_view();
            ctx.write_rows(BatchMeta::final_rows(emitted_y), &view)
                .await?;
            emitted_y += strip_h;
        }

        let (exif, xmp, final_gm, depth_map) = load_details_supplements_coro(
            &mut ctx,
            &strategy,
            &job,
            &mut meta,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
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
        return Ok(OutputInfo::full_decode(out_w, out_h, final_fmt));
    }

    // 7. Streaming Preserve path: Single-frame via `StripConverter`.
    let sel = crate::layer_select::LayerSelection::from_sparse_primary(&meta)?;
    let primary_buf = read_item_coro_for_layer(
        &mut ctx,
        &strategy,
        meta.primary_extents(),
        &mdat_ranges,
        idat_range,
        &known_total,
        &mut total_len,
        &job.limits,
        job_pulse.as_ref(),
        Some(&mut peek_cache),
        &sel,
    )
    .await?;
    let avif_probe = build_avif_probe(&meta, S::as_slice(&primary_buf), saw_moov);
    let primary_frame = decode_item_with_selection(
        &mut av1,
        &strategy,
        primary_buf,
        sel,
        "Failed to decode primary frame",
        job_pulse.as_ref(),
        stop,
    )?;

    let alpha_pulse = if av1.is_single_frame() {
        None
    } else {
        job_pulse.as_ref()
    };
    let alpha_frame = if let Some(alpha_loc) = meta.alpha_extents().cloned() {
        let alpha_buf = read_item_coro(
            &mut ctx,
            &strategy,
            &alpha_loc,
            &mdat_ranges,
            idat_range,
            &known_total,
            &mut total_len,
            &job.limits,
            job_pulse.as_ref(),
            None,
        )
        .await?;
        let frame = av1.decode_frame_with_pulse(
            S::as_slice(&alpha_buf),
            "Failed to decode alpha frame",
            alpha_pulse,
            stop,
        )?;
        drop(alpha_buf);
        Some(frame)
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
    super::info::apply_decode_policy_to_native(&mut frame_info, job.policy.as_ref());
    let source_color = native_source_color(&frame_info);
    let native_desc = spec_for_source(converter.descriptor(), &source_color);
    let strip_target = super::negotiate::negotiate_strip_descriptor(&native_desc, &preferred);
    let out_fmt = strip_target.clone().unwrap_or_else(|| native_desc.clone());
    let w = converter.display_width() as u32;
    let h = converter.display_height() as u32;
    if S::CONTROLLED {
        if out_fmt != adopted_format || w != plan.output_width || h != plan.output_height {
            return Err(at!(Error::Malformed(
                "controlled AVIF output geometry or pixel format changed after adoption"
            ))
            .into());
        }
    } else if out_fmt != plan.output_format {
        ctx.set_output_pixel_format(out_fmt.clone());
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

    let (exif, xmp, final_gm, depth_map) = load_details_supplements_coro(
        &mut ctx,
        &strategy,
        &job,
        &mut meta,
        &mdat_ranges,
        idat_range,
        &known_total,
        &mut total_len,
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
    Ok(OutputInfo::full_decode(w, h, out_fmt))
}

#[allow(clippy::too_many_arguments)]
async fn decode_overlay_coro<S: DecodeBufStrategy>(
    ctx: &mut CoroutineContext,
    strategy: &S,
    meta: &SparseAvifMeta,
    probe_native: &crate::image::ImageInfo,
    mdat_ranges: &[MdatRange],
    idat_range: Option<IdatFileRange>,
    known_total: &AtomicU64,
    total_len: &mut Option<u64>,
    limits: &ResourceLimits,
    job_pulse: Option<&zencodec::SharedPulse>,
    cfg: &crate::config::DecoderConfig,
    av1: &mut Av1FrameBackend,
    gain_map: Option<AvifGainMap>,
    bake_outer_orient: bool,
    reconstruct_hdr: bool,
    preferred: &[PixelFormat],
    stop: &(impl Stop + ?Sized),
) -> Result<(PixelBuf, crate::image::ImageInfo), S::Error> {
    use crate::decoder_managed::frame_convert::{ContainerProps, FrameSupplements};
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
        check_job_pulse(job_pulse)?;
        let layer = meta
            .overlay_layer(i)
            .ok_or_else(|| at!(Error::Malformed("overlay layer index out of bounds")))?;

        // Validate container metadata/caps before off-canvas culling.
        if let Some(grid) = layer.grid_config() {
            if layer.alpha_extents().is_some() || layer.alpha_tile_extents(0).is_some() {
                return Err(at!(Error::Unsupported(
                    "grid overlay layer with alpha auxiliary items is not supported",
                ))
                .into());
            }
            let tile_count = check_grid_tile_count(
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
            let tile_count = check_grid_tile_count(rows, cols, layer.grid_tile_count())?;
            let mut stitcher = crate::decoder_managed::grid::GridOverlayStitcher::new(
                rows,
                cols,
                grid.output_width as usize,
                grid.output_height as usize,
                cfg.alloc_pref,
                limits.max_memory_bytes,
                canvas.byte_len(),
            );
            for t in 0..tile_count {
                check_job_pulse(job_pulse)?;
                let tile_sel =
                    crate::layer_select::LayerSelection::from_sparse_overlay_tile(layer, t)?;
                let loc = layer
                    .tile_extents(t)
                    .ok_or_else(|| at!(Error::Malformed("overlay tile index out of bounds")))?
                    .clone();
                let tile_buf = read_item_coro_for_layer(
                    ctx,
                    strategy,
                    &loc,
                    mdat_ranges,
                    idat_range,
                    known_total,
                    total_len,
                    limits,
                    job_pulse,
                    None,
                    &tile_sel,
                )
                .await?;
                let item_pulse = if av1.is_single_frame() {
                    None
                } else {
                    job_pulse
                };
                let frame = decode_item_with_selection(
                    av1,
                    strategy,
                    tile_buf,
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
            let primary_buf = read_item_coro_for_layer(
                ctx,
                strategy,
                layer.primary_extents(),
                mdat_ranges,
                idat_range,
                known_total,
                total_len,
                limits,
                job_pulse,
                None,
                &sel,
            )
            .await?;
            let item_pulse = if av1.is_single_frame() {
                None
            } else {
                job_pulse
            };
            let p_frame = decode_item_with_selection(
                av1,
                strategy,
                primary_buf,
                sel,
                "Failed to decode overlay layer",
                item_pulse,
                stop,
            )?;
            let a_frame = if let Some(a_loc) = layer.alpha_extents().cloned() {
                let a_buf = read_item_coro(
                    ctx,
                    strategy,
                    &a_loc,
                    mdat_ranges,
                    idat_range,
                    known_total,
                    total_len,
                    limits,
                    job_pulse,
                    None,
                )
                .await?;
                let frame = av1.decode_frame_with_pulse(
                    S::as_slice(&a_buf),
                    "Failed to decode overlay layer alpha",
                    item_pulse,
                    stop,
                )?;
                drop(a_buf);
                Some(frame)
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
