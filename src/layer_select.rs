//! AV1 progressive / multi-operating-point item selection (`a1op`, `lsel`, `a1lx`).

#![forbid(unsafe_code)]

use crate::error::{Error, Result};
use std::borrow::Cow;
use whereat::at;
use zenavif_parse::{
    AV1LayeredImageIndexing, AvifParser, LayerSelector, OperatingPointSelector, OverlayLayerRef,
    SparseAvifMeta, SparseOverlayLayer,
};

/// Resolved operating-point and spatial-layer selection for an AV1 coded item.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LayerSelection {
    /// AV1 `operating_point` index (`0..=31`, from `a1op`, default `0`).
    pub(crate) op_index: u8,
    /// Target AV1 `spatial_id` (`0..=3`, from `lsel`), or `None` when `lsel`
    /// is absent or `0xFFFF` (select highest spatial layer in operating point).
    pub(crate) target_layer: Option<u8>,
    /// Optional `a1lx` layered byte-length index for the item.
    pub(crate) a1lx: Option<AV1LayeredImageIndexing>,
}

/// Bitstream data and spatial metadata resolved for a [`LayerSelection`].
pub(crate) struct ResolvedLayerData<'a> {
    pub(crate) bytes: Cow<'a, [u8]>,
    pub(crate) visible_spatial_ids: VisibleSpatialIds,
    #[cfg_attr(
        not(any(feature = "zenav1-aom", feature = "unsafe-asm")),
        allow(dead_code)
    )]
    pub(crate) has_a1lx_bound: bool,
    #[cfg_attr(
        not(any(feature = "zenav1-aom", feature = "unsafe-asm")),
        allow(dead_code)
    )]
    pub(crate) target_is_independent_keyframe: bool,
}

const MAX_VISIBLE_SPATIAL_IDS: usize = 64;

/// Fixed-capacity stack buffer of visible frame `spatial_id`s in decode order.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VisibleSpatialIds {
    ids: [u8; MAX_VISIBLE_SPATIAL_IDS],
    len: u8,
}

impl Default for VisibleSpatialIds {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl VisibleSpatialIds {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            ids: [0; MAX_VISIBLE_SPATIAL_IDS],
            len: 0,
        }
    }

    #[inline]
    fn push(&mut self, sid: u8) -> Result<()> {
        let idx = usize::from(self.len);
        if idx >= MAX_VISIBLE_SPATIAL_IDS {
            return Err(at!(Error::Malformed(
                "layered AV1 item exceeds maximum visible frames per temporal unit",
            )));
        }
        self.ids[idx] = sid;
        self.len += 1;
        Ok(())
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.ids[..usize::from(self.len)]
    }
}

/// Fixed-capacity stack buffer of cumulative `a1lx` byte prefix candidates (<= 3).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PrefixCandidates {
    offsets: [u64; 3],
    len: u8,
}

impl PrefixCandidates {
    #[inline]
    fn push(&mut self, offset: u64) {
        let idx = usize::from(self.len);
        if idx < self.offsets.len() {
            self.offsets[idx] = offset;
            self.len += 1;
        }
    }
}

impl std::ops::Deref for PrefixCandidates {
    type Target = [u64];

    #[inline]
    fn deref(&self) -> &[u64] {
        &self.offsets[..usize::from(self.len)]
    }
}

impl<'a> IntoIterator for &'a PrefixCandidates {
    type Item = &'a u64;
    type IntoIter = std::slice::Iter<'a, u64>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.offsets[..usize::from(self.len)].iter()
    }
}

#[derive(Clone, Copy, Debug)]
struct ObuSpan {
    start: usize,
    end: usize,
    obu_type: u8,
    has_ext: bool,
    temporal_id: u8,
    spatial_id: u8,
    payload_start: usize,
}

fn parse_obu_span(data: &[u8], pos: usize) -> Option<ObuSpan> {
    let b0 = *data.get(pos)?;
    let has_ext = (b0 & 0x04) != 0;
    let has_size = (b0 & 0x02) != 0;
    let obu_type = (b0 >> 3) & 0x0F;
    let mut cur = pos + 1;
    let (temporal_id, spatial_id) = if has_ext {
        let ext = *data.get(cur)?;
        cur += 1;
        ((ext >> 5) & 0x07, (ext >> 3) & 0x03)
    } else {
        (0, 0)
    };
    if !has_size {
        return Some(ObuSpan {
            start: pos,
            end: data.len(),
            obu_type,
            has_ext,
            temporal_id,
            spatial_id,
            payload_start: cur,
        });
    }
    let mut size: u64 = 0;
    for i in 0..8u32 {
        let byte = *data.get(cur)?;
        cur += 1;
        size |= u64::from(byte & 0x7F) << (i * 7);
        if (byte & 0x80) == 0 {
            let size_usize = usize::try_from(size).ok()?;
            let end = cur.checked_add(size_usize)?;
            if end > data.len() {
                return None;
            }
            return Some(ObuSpan {
                start: pos,
                end,
                obu_type,
                has_ext,
                temporal_id,
                spatial_id,
                payload_start: cur,
            });
        }
    }
    None
}

struct BitCursor<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.bit_pos / 8)?;
        let shift = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some(u32::from((byte >> shift) & 1))
    }

    fn read_bits(&mut self, n: u8) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.read_bit()?;
        }
        Some(v)
    }

    fn skip_bits(&mut self, n: usize) -> Option<()> {
        let next = self.bit_pos.checked_add(n)?;
        if next > self.data.len().saturating_mul(8) {
            return None;
        }
        self.bit_pos = next;
        Some(())
    }

    fn skip_uvlc(&mut self) -> Option<()> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return None;
            }
        }
        self.skip_bits(leading_zeros)
    }
}

/// Extract `(operating_point_idc, reduced_still_picture_header)` from a Sequence Header OBU payload.
fn parse_seq_hdr_op_info(payload: &[u8], op_index: u8) -> Option<(u16, bool)> {
    let mut b = BitCursor::new(payload);
    let _seq_profile = b.read_bits(3)?;
    let _still_picture = b.read_bit()?;
    let reduced = b.read_bit()? != 0;
    if reduced {
        return Some((0, true));
    }
    let timing_info_present = b.read_bit()? != 0;
    let mut decoder_model_info_present = false;
    let mut buffer_delay_length_minus_1 = 0usize;
    if timing_info_present {
        b.skip_bits(32 + 32)?;
        let equal_picture_interval = b.read_bit()? != 0;
        if equal_picture_interval {
            b.skip_uvlc()?;
        }
        decoder_model_info_present = b.read_bit()? != 0;
        if decoder_model_info_present {
            buffer_delay_length_minus_1 = b.read_bits(5)? as usize;
            b.skip_bits(32 + 5 + 5)?;
        }
    }
    let initial_display_delay_present = b.read_bit()? != 0;
    let op_cnt = 1 + b.read_bits(5)? as usize;
    let mut first_idc = 0u16;
    let mut selected_idc = None;
    for i in 0..op_cnt {
        let idc = b.read_bits(12)? as u16;
        if i == 0 {
            first_idc = idc;
        }
        if i == usize::from(op_index) {
            selected_idc = Some(idc);
        }
        let seq_level_idx = b.read_bits(5)?;
        if seq_level_idx > 7 {
            let _seq_tier = b.read_bit()?;
        }
        if decoder_model_info_present && b.read_bit()? != 0 {
            b.skip_bits(2 * (buffer_delay_length_minus_1 + 1) + 1)?;
        }
        if initial_display_delay_present && b.read_bit()? != 0 {
            b.skip_bits(4)?;
        }
    }
    Some((selected_idc.unwrap_or(first_idc), false))
}

#[inline]
fn obu_in_operating_point(obu: ObuSpan, op_idc: u16) -> bool {
    if obu.obu_type == 1 || obu.obu_type == 2 || !obu.has_ext || op_idc == 0 {
        return true;
    }
    let in_temporal = ((op_idc >> obu.temporal_id) & 1) != 0;
    let in_spatial = ((op_idc >> (obu.spatial_id + 8)) & 1) != 0;
    in_temporal && in_spatial
}

#[inline]
fn is_frame_obu_visible(payload: &[u8], reduced_still_picture_header: bool) -> bool {
    if reduced_still_picture_header {
        return true;
    }
    let Some(&b0) = payload.first() else {
        return false;
    };
    let show_existing_frame = (b0 & 0x80) != 0;
    let show_frame = (b0 & 0x10) != 0;
    show_existing_frame || show_frame
}

#[inline]
fn is_independent_keyframe_header(payload: &[u8], reduced_still_picture_header: bool) -> bool {
    if reduced_still_picture_header {
        return true;
    }
    let Some(&b0) = payload.first() else {
        return false;
    };
    let show_existing_frame = (b0 & 0x80) != 0;
    let frame_type = (b0 >> 5) & 0x03;
    !show_existing_frame && frame_type == 0
}

struct ScannedObus {
    /// Distinct `spatial_id`s across ALL coded frame/tile OBUs in appearance
    /// order, BEFORE `operating_point_idc` filtering (AVIF v1.2.0 `a1lx` order).
    all_spatial_ids: [u8; 4],
    all_spatial_len: u8,
    /// Bitmask of `spatial_id`s (`0..=3`) present in the selected operating point.
    op_spatial_mask: u8,
    visible_spatial_ids: VisibleSpatialIds,
    op_idc: u16,
    needs_pruning: bool,
    kept_bytes: usize,
    #[cfg_attr(
        not(any(feature = "zenav1-aom", feature = "unsafe-asm")),
        allow(dead_code)
    )]
    kept_target_only_bytes: usize,
    target_is_independent_keyframe: bool,
}

impl ScannedObus {
    #[inline]
    fn all_spatial_slice(&self) -> &[u8] {
        &self.all_spatial_ids[..usize::from(self.all_spatial_len)]
    }

    #[inline]
    fn all_spatial_ordinal(&self, target: u8) -> Option<usize> {
        self.all_spatial_slice()
            .iter()
            .position(|&sid| sid == target)
    }
}

fn scan_obus(
    data: &[u8],
    op_index: u8,
    target_for_prune_check: Option<u8>,
    collect_visible: bool,
) -> Result<ScannedObus> {
    let mut all_spatial_ids = [0u8; 4];
    let mut all_spatial_len = 0u8;
    let mut all_spatial_mask = 0u8;
    let mut op_spatial_mask = 0u8;
    let mut visible_spatial_ids = VisibleSpatialIds::new();
    let mut op_idc = 0u16;
    let mut reduced_still = false;
    let mut needs_pruning = false;
    let mut kept_bytes = 0usize;
    let mut kept_target_only_bytes = 0usize;
    let mut target_frame_count = 0usize;
    let mut target_all_keyframes = true;

    let mut pos = 0usize;
    while pos < data.len() {
        let Some(obu) = parse_obu_span(data, pos) else {
            break;
        };
        if obu.obu_type == 1
            && let Some((idc, red)) =
                parse_seq_hdr_op_info(&data[obu.payload_start..obu.end], op_index)
        {
            op_idc = idc;
            reduced_still = red;
        }
        let in_op = obu_in_operating_point(obu, op_idc);
        if matches!(obu.obu_type, 3 | 4 | 6 | 7) {
            let bit = 1u8 << obu.spatial_id;
            if (all_spatial_mask & bit) == 0 {
                all_spatial_mask |= bit;
                all_spatial_ids[usize::from(all_spatial_len)] = obu.spatial_id;
                all_spatial_len += 1;
            }
            if in_op {
                op_spatial_mask |= bit;
                if collect_visible
                    && matches!(obu.obu_type, 3 | 6)
                    && is_frame_obu_visible(&data[obu.payload_start..obu.end], reduced_still)
                {
                    visible_spatial_ids.push(obu.spatial_id)?;
                }
                if let Some(target) = target_for_prune_check
                    && obu.spatial_id == target
                    && matches!(obu.obu_type, 3 | 6)
                {
                    target_frame_count += 1;
                    if !is_independent_keyframe_header(
                        &data[obu.payload_start..obu.end],
                        reduced_still,
                    ) {
                        target_all_keyframes = false;
                    }
                }
            }
        }
        let span_len = obu.end - obu.start;
        let is_header = matches!(obu.obu_type, 1 | 2);
        let keep =
            is_header || (in_op && target_for_prune_check.is_none_or(|t| obu.spatial_id <= t));
        if keep {
            kept_bytes = kept_bytes.saturating_add(span_len);
        } else {
            needs_pruning = true;
        }
        if is_header || (in_op && target_for_prune_check == Some(obu.spatial_id)) {
            kept_target_only_bytes = kept_target_only_bytes.saturating_add(span_len);
        }
        pos = obu.end;
    }

    Ok(ScannedObus {
        all_spatial_ids,
        all_spatial_len,
        op_spatial_mask,
        visible_spatial_ids,
        op_idc,
        needs_pruning,
        kept_bytes,
        kept_target_only_bytes,
        target_is_independent_keyframe: target_for_prune_check.is_some()
            && target_frame_count == 1
            && target_all_keyframes,
    })
}

#[derive(Clone, Copy)]
enum PruneMode {
    #[cfg(any(feature = "zenav1-aom", feature = "unsafe-asm"))]
    OperatingPointOnly,
    UpTo(u8),
    #[cfg(any(feature = "zenav1-aom", feature = "unsafe-asm"))]
    Exact(u8),
}

fn prune_obus_budgeted(
    sliced: &[u8],
    op_index: u8,
    initial_op_idc: u16,
    kept_bytes: usize,
    mode: PruneMode,
    alloc_pref: crate::alloc_util::AllocPref,
    max_memory_bytes: Option<u64>,
) -> Result<Vec<u8>> {
    if let Some(limit) = max_memory_bytes
        && (kept_bytes as u64) > limit
    {
        return Err(at!(Error::ResourceLimit(format!(
            "layer OBU pruning requires {kept_bytes} bytes, exceeding max_memory_bytes {limit}"
        ))));
    }
    let mut filtered = crate::alloc_util::vec_with_capacity::<u8>(alloc_pref, true, kept_bytes)?;
    let mut op_idc = initial_op_idc;
    let mut pos = 0usize;
    while pos < sliced.len() {
        let Some(obu) = parse_obu_span(sliced, pos) else {
            break;
        };
        if obu.obu_type == 1
            && let Some((idc, _)) =
                parse_seq_hdr_op_info(&sliced[obu.payload_start..obu.end], op_index)
        {
            op_idc = idc;
        }
        let in_op = obu_in_operating_point(obu, op_idc);
        let spatial_ok = match mode {
            #[cfg(any(feature = "zenav1-aom", feature = "unsafe-asm"))]
            PruneMode::OperatingPointOnly => true,
            PruneMode::UpTo(t) => obu.spatial_id <= t,
            #[cfg(any(feature = "zenav1-aom", feature = "unsafe-asm"))]
            PruneMode::Exact(t) => obu.spatial_id == t,
        };
        let keep = matches!(obu.obu_type, 1 | 2) || (in_op && spatial_ok);
        if keep {
            filtered.extend_from_slice(&sliced[obu.start..obu.end]);
        }
        pos = obu.end;
    }
    Ok(filtered)
}

impl LayerSelection {
    /// Resolve layer/operating-point selection from container item properties.
    pub(crate) fn from_props(
        a1op: Option<&OperatingPointSelector>,
        lsel: Option<&LayerSelector>,
        a1lx: Option<&AV1LayeredImageIndexing>,
    ) -> Result<Self> {
        let op_index = a1op.map_or(0, |a| a.op_index);
        if op_index > 31 {
            return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                "a1op op_index must be 0..=31",
            ))));
        }

        let target_layer = match lsel {
            None => None,
            Some(l) if l.layer_id == 0xFFFF => None,
            Some(l) if l.layer_id <= 3 => Some(l.layer_id as u8),
            Some(_) => {
                return Err(at!(Error::Unsupported(
                    "lsel layer_id outside 0..=3 and 0xFFFF is not supported",
                )));
            }
        };

        Ok(Self {
            op_index,
            target_layer,
            a1lx: a1lx.copied(),
        })
    }

    pub(crate) fn from_parser_primary(parser: &AvifParser<'_>) -> Result<Self> {
        Self::from_props(
            parser.operating_point(),
            parser.layer_selector(),
            parser.layered_image_indexing(),
        )
    }

    pub(crate) fn from_parser_tile(parser: &AvifParser<'_>, tile_idx: usize) -> Result<Self> {
        Self::from_props(
            parser
                .tile_operating_point(tile_idx)
                .or_else(|| parser.operating_point()),
            parser
                .tile_layer_selector(tile_idx)
                .or_else(|| parser.layer_selector()),
            parser
                .tile_layered_image_indexing(tile_idx)
                .or_else(|| parser.layered_image_indexing()),
        )
    }

    pub(crate) fn from_parser_overlay_layer(layer: &OverlayLayerRef<'_, '_>) -> Result<Self> {
        Self::from_props(
            layer.operating_point(),
            layer.layer_selector(),
            layer.layered_image_indexing(),
        )
    }

    pub(crate) fn from_parser_overlay_tile(
        layer: &OverlayLayerRef<'_, '_>,
        tile_idx: usize,
    ) -> Result<Self> {
        Self::from_props(
            layer
                .tile_operating_point(tile_idx)
                .or_else(|| layer.operating_point()),
            layer
                .tile_layer_selector(tile_idx)
                .or_else(|| layer.layer_selector()),
            layer
                .tile_layered_image_indexing(tile_idx)
                .or_else(|| layer.layered_image_indexing()),
        )
    }

    pub(crate) fn from_sparse_primary(meta: &SparseAvifMeta) -> Result<Self> {
        Self::from_props(
            meta.operating_point(),
            meta.layer_selector(),
            meta.layered_image_indexing(),
        )
    }

    pub(crate) fn from_sparse_tile(meta: &SparseAvifMeta, tile_idx: usize) -> Result<Self> {
        Self::from_props(
            meta.tile_operating_point(tile_idx)
                .or_else(|| meta.operating_point()),
            meta.tile_layer_selector(tile_idx)
                .or_else(|| meta.layer_selector()),
            meta.tile_layered_image_indexing(tile_idx)
                .or_else(|| meta.layered_image_indexing()),
        )
    }

    pub(crate) fn from_sparse_overlay_layer(layer: &SparseOverlayLayer) -> Result<Self> {
        Self::from_props(
            layer.operating_point(),
            layer.layer_selector(),
            layer.layered_image_indexing(),
        )
    }

    pub(crate) fn from_sparse_overlay_tile(
        layer: &SparseOverlayLayer,
        tile_idx: usize,
    ) -> Result<Self> {
        Self::from_props(
            layer
                .tile_operating_point(tile_idx)
                .or_else(|| layer.operating_point()),
            layer
                .tile_layer_selector(tile_idx)
                .or_else(|| layer.layer_selector()),
            layer
                .tile_layered_image_indexing(tile_idx)
                .or_else(|| layer.layered_image_indexing()),
        )
    }

    #[inline]
    pub(crate) const fn is_default(self) -> bool {
        self.op_index == 0 && self.target_layer.is_none()
    }

    /// Candidate cumulative `a1lx` byte prefix bounds (in ascending layer order)
    /// for sparse/coroutine reads before the bitstream's spatial IDs are known.
    ///
    /// Because `a1lx` indexes present spatial layers in order (which need not
    /// be consecutive `0, 1, 2`), `target` may sit at any ordinal slot
    /// `0..=min(target, 2)`. Callers read the smallest candidate first and stop
    /// as soon as [`Self::prefix_satisfies_target`] confirms the target
    /// `spatial_id` is already contained in that prefix.
    pub(crate) fn a1lx_prefix_candidates(&self) -> Result<PrefixCandidates> {
        let mut out = PrefixCandidates::default();
        let (Some(target), Some(idx)) = (self.target_layer, self.a1lx) else {
            return Ok(out);
        };
        let max_slots = (usize::from(target) + 1).min(3);
        let mut sum = 0u64;
        for &sz in &idx.layer_sizes[..max_slots] {
            if sz == 0 {
                break;
            }
            sum = sum.checked_add(u64::from(sz)).ok_or_else(|| {
                at!(Error::Parse(zenavif_parse::Error::InvalidData(
                    "a1lx layer_size sum overflow",
                )))
            })?;
            out.push(sum);
        }
        Ok(out)
    }

    /// Returns `true` if `prefix` (an `a1lx` layer-boundary prefix) already
    /// contains a coded frame with `spatial_id >= target_layer`, meaning no
    /// further layers need to be read from the container.
    pub(crate) fn prefix_satisfies_target(&self, prefix: &[u8]) -> bool {
        let Some(target) = self.target_layer else {
            return true;
        };
        let Ok(scanned) = scan_obus(prefix, self.op_index, None, false) else {
            return false;
        };
        scanned.all_spatial_slice().iter().any(|&sid| sid >= target)
    }

    /// Resolve the bitstream slice (applying `a1lx` byte budgets over present
    /// layers and pruning excluded / above-target OBUs when needed) and compute
    /// the expected `spatial_id` of each visible frame output by the decoder.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn resolve_data_for_layer<'a>(
        &self,
        data: &'a [u8],
    ) -> Result<ResolvedLayerData<'a>> {
        self.resolve_data_for_layer_with(data, crate::alloc_util::AllocPref::CodecDefault, None)
    }

    /// Budgeted, fallible variant of [`Self::resolve_data_for_layer`].
    pub(crate) fn resolve_data_for_layer_with<'a>(
        &self,
        data: &'a [u8],
        alloc_pref: crate::alloc_util::AllocPref,
        max_memory_bytes: Option<u64>,
    ) -> Result<ResolvedLayerData<'a>> {
        let Some(target) = self.target_layer else {
            // Default / lsel=None/0xFFFF decodes never filter layers or index
            // `visible_spatial_ids`, so bypass OBU scanning completely.
            return Ok(ResolvedLayerData {
                bytes: Cow::Borrowed(data),
                visible_spatial_ids: VisibleSpatialIds::new(),
                has_a1lx_bound: true,
                target_is_independent_keyframe: false,
            });
        };

        let scanned = scan_obus(data, self.op_index, Some(target), true)?;
        if (scanned.op_spatial_mask & (1u8 << target)) == 0 {
            return Err(at!(Error::Decode {
                code: -1,
                msg: "lsel target spatial layer not present in bitstream",
            }));
        }
        let Some(ord) = scanned.all_spatial_ordinal(target) else {
            return Err(at!(Error::Decode {
                code: -1,
                msg: "lsel target spatial layer not present in bitstream",
            }));
        };
        let total_layers = usize::from(scanned.all_spatial_len);

        let (sliced, has_a1lx_bound) = if let Some(idx) = self.a1lx {
            if ord < 3 {
                let mut sum = 0u64;
                let mut complete_prefix = true;
                for &sz in &idx.layer_sizes[..=ord] {
                    if sz == 0 {
                        complete_prefix = false;
                        break;
                    }
                    sum = sum.checked_add(u64::from(sz)).ok_or_else(|| {
                        at!(Error::Parse(zenavif_parse::Error::InvalidData(
                            "a1lx layer_size sum overflow",
                        )))
                    })?;
                }
                if complete_prefix {
                    let n = usize::try_from(sum).map_err(|_| {
                        at!(Error::Parse(zenavif_parse::Error::InvalidData(
                            "a1lx prefix length exceeds platform usize",
                        )))
                    })?;
                    if n > data.len() {
                        return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                            "a1lx prefix length exceeds item byte length",
                        ))));
                    }
                    (&data[..n], true)
                } else if idx.layer_sizes[ord] == 0 && ord + 1 == total_layers {
                    // `target` is the final present layer in `data` and its
                    // `a1lx` entry is 0 (extends to EOF / end of item).
                    (data, true)
                } else {
                    (data, false)
                }
            } else if idx.layer_sizes.iter().all(|&sz| sz > 0) && ord + 1 == total_layers {
                (data, true)
            } else {
                (data, false)
            }
        } else {
            (data, false)
        };

        // Re-scan if `a1lx` truncated `data`, and prune any OBUs excluded by
        // `op_idc` (`!in_op`) or above `target`.
        let final_scan = if sliced.len() == data.len() {
            scanned
        } else {
            scan_obus(sliced, self.op_index, Some(target), true)?
        };
        if !final_scan.needs_pruning {
            return Ok(ResolvedLayerData {
                bytes: Cow::Borrowed(sliced),
                visible_spatial_ids: final_scan.visible_spatial_ids,
                has_a1lx_bound,
                target_is_independent_keyframe: final_scan.target_is_independent_keyframe,
            });
        }

        let filtered = prune_obus_budgeted(
            sliced,
            self.op_index,
            final_scan.op_idc,
            final_scan.kept_bytes,
            PruneMode::UpTo(target),
            alloc_pref,
            max_memory_bytes,
        )?;
        let pruned_scan = scan_obus(&filtered, self.op_index, Some(target), true)?;
        Ok(ResolvedLayerData {
            bytes: Cow::Owned(filtered),
            visible_spatial_ids: pruned_scan.visible_spatial_ids,
            has_a1lx_bound,
            target_is_independent_keyframe: pruned_scan.target_is_independent_keyframe,
        })
    }

    /// Resolve a bitstream for a single-frame AV1 decoder (`Zenav1Aom` / `Rav1dFfi`):
    /// prunes OBUs excluded by `operating_point[op_index]`, and when `lsel`
    /// selects a higher independently-decodable `KEY_FRAME` layer, strips lower
    /// non-selected layers so only the selected layer's OBU sequence remains.
    #[cfg(any(feature = "zenav1-aom", feature = "unsafe-asm"))]
    pub(crate) fn resolve_for_single_frame_decoder<'a>(
        &self,
        data: &'a [u8],
        alloc_pref: crate::alloc_util::AllocPref,
        max_memory_bytes: Option<u64>,
    ) -> Result<ResolvedLayerData<'a>> {
        if self.target_layer.is_none() {
            let scanned = scan_obus(data, self.op_index, None, true)?;
            if !scanned.needs_pruning {
                return Ok(ResolvedLayerData {
                    bytes: Cow::Borrowed(data),
                    visible_spatial_ids: scanned.visible_spatial_ids,
                    has_a1lx_bound: true,
                    target_is_independent_keyframe: false,
                });
            }
            let filtered = prune_obus_budgeted(
                data,
                self.op_index,
                scanned.op_idc,
                scanned.kept_bytes,
                PruneMode::OperatingPointOnly,
                alloc_pref,
                max_memory_bytes,
            )?;
            let pruned_scan = scan_obus(&filtered, self.op_index, None, true)?;
            return Ok(ResolvedLayerData {
                bytes: Cow::Owned(filtered),
                visible_spatial_ids: pruned_scan.visible_spatial_ids,
                has_a1lx_bound: true,
                target_is_independent_keyframe: false,
            });
        }

        let resolved = self.resolve_data_for_layer_with(data, alloc_pref, max_memory_bytes)?;
        if let Some(target) = self.target_layer
            && resolved.target_is_independent_keyframe
        {
            let rescan = scan_obus(resolved.bytes.as_ref(), self.op_index, Some(target), true)?;
            if rescan.kept_target_only_bytes < resolved.bytes.len() {
                let filtered = prune_obus_budgeted(
                    resolved.bytes.as_ref(),
                    self.op_index,
                    rescan.op_idc,
                    rescan.kept_target_only_bytes,
                    PruneMode::Exact(target),
                    alloc_pref,
                    max_memory_bytes,
                )?;
                let pruned_scan = scan_obus(&filtered, self.op_index, Some(target), true)?;
                return Ok(ResolvedLayerData {
                    bytes: Cow::Owned(filtered),
                    visible_spatial_ids: pruned_scan.visible_spatial_ids,
                    has_a1lx_bound: resolved.has_a1lx_bound,
                    target_is_independent_keyframe: pruned_scan.target_is_independent_keyframe,
                });
            }
        }
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_2op_seq_obu() -> Vec<u8> {
        // Sequence Header with 2 operating points:
        //   op 0: idc=0x0000 (all layers)
        //   op 1: idc=0x0601 (temporal 0, spatial 1 & 2 ONLY — excludes spatial 0)
        vec![
            0x0A, 0x10, 0x00, 0x10, 0x00, 0x03, 0x00, 0x81, 0xDE, 0x56, 0x54, 0xDA, 0xF9, 0x10,
            0x10, 0xD0, 0x68, 0x40,
        ]
    }

    fn make_frame_obu(spatial_id: u8, payload_byte_len: usize) -> Vec<u8> {
        // Frame OBU (type=6) with obu_extension_flag=1, obu_has_size_field=1.
        // Payload starts with 0x10 (show_existing_frame=0, frame_type=0, show_frame=1).
        let mut out = Vec::with_capacity(2 + 2 + payload_byte_len);
        out.push(0x36); // obu_type=6 (0b0011_0000) | ext (0x04) | size (0x02)
        out.push((spatial_id & 0x03) << 3);
        let mut sz = payload_byte_len;
        loop {
            let mut b = (sz & 0x7F) as u8;
            sz >>= 7;
            if sz != 0 {
                b |= 0x80;
            }
            out.push(b);
            if sz == 0 {
                break;
            }
        }
        out.push(0x10);
        out.resize(out.len() + payload_byte_len.saturating_sub(1), 0xAA);
        out
    }

    #[test]
    fn a1lx_ordinal_counts_excluded_spatial_layer_before_a1op_filtering() {
        // Layer 0 (spatial_id = 0): TD + SeqHdr + Frame(sid=0)
        let mut layer0 = vec![0x12, 0x00];
        layer0.extend_from_slice(&make_2op_seq_obu());
        layer0.extend_from_slice(&make_frame_obu(0, 8));

        // Layer 1 (spatial_id = 1): Frame(sid=1)
        let layer1 = make_frame_obu(1, 12);
        // Layer 2 (spatial_id = 2): Frame(sid=2)
        let layer2 = make_frame_obu(2, 16);

        let mut payload = Vec::new();
        payload.extend_from_slice(&layer0);
        payload.extend_from_slice(&layer1);
        payload.extend_from_slice(&layer2);

        let a1lx = AV1LayeredImageIndexing {
            layer_sizes: [layer0.len() as u32, layer1.len() as u32, 0],
        };

        // `a1op = 1` excludes spatial_id 0, `lsel = 1` requests spatial_id 1.
        // The `a1lx` ordinal for spatial_id 1 MUST be 1 (layer0 + layer1), NOT 0!
        // And pruning removes the excluded `spatial_id = 0` frame OBU.
        let excluded_frame0_len = make_frame_obu(0, 8).len();
        let sel1 = LayerSelection {
            op_index: 1,
            target_layer: Some(1),
            a1lx: Some(a1lx),
        };
        let resolved1 = sel1.resolve_data_for_layer(&payload).unwrap();
        assert_eq!(
            resolved1.bytes.len(),
            layer0.len() + layer1.len() - excluded_frame0_len
        );
        assert_eq!(resolved1.visible_spatial_ids.as_slice(), &[1]);
        assert!(resolved1.has_a1lx_bound);

        // Requesting spatial_id 2 (final layer, a1lx[2] == 0) keeps TD + SeqHdr + layer1 + layer2
        // (with excluded `spatial_id = 0` frame pruned).
        let sel2 = LayerSelection {
            op_index: 1,
            target_layer: Some(2),
            a1lx: Some(a1lx),
        };
        let resolved2 = sel2.resolve_data_for_layer(&payload).unwrap();
        assert_eq!(resolved2.bytes.len(), payload.len() - excluded_frame0_len);
        assert_eq!(resolved2.visible_spatial_ids.as_slice(), &[1, 2]);
        assert!(resolved2.has_a1lx_bound);

        // Requesting excluded spatial_id 0 must error cleanly.
        let sel0 = LayerSelection {
            op_index: 1,
            target_layer: Some(0),
            a1lx: Some(a1lx),
        };
        assert!(sel0.resolve_data_for_layer(&payload).is_err());
    }

    #[test]
    fn obu_scanner_handles_thousands_of_padding_obus_in_constant_space() {
        let mut payload = vec![0x12, 0x00];
        payload.extend_from_slice(&make_2op_seq_obu());
        payload.extend_from_slice(&make_frame_obu(0, 6));
        for _ in 0..10_000 {
            // OBU_PADDING (type = 15) with size = 0: [0x7A, 0x00]
            payload.extend_from_slice(&[0x7A, 0x00]);
        }
        payload.extend_from_slice(&make_frame_obu(1, 6));

        // Default selection skips OBU scanning completely and borrows directly.
        let def = LayerSelection::default();
        let res_def = def.resolve_data_for_layer(&payload).unwrap();
        assert!(matches!(res_def.bytes, Cow::Borrowed(_)));
        assert_eq!(res_def.bytes.len(), payload.len());
        assert!(res_def.visible_spatial_ids.as_slice().is_empty());

        // Layered selection without a1lx streams all 10,000 padding OBUs in O(1) space.
        let sel = LayerSelection {
            op_index: 0,
            target_layer: Some(0),
            a1lx: None,
        };
        let res = sel.resolve_data_for_layer(&payload).unwrap();
        assert_eq!(res.visible_spatial_ids.as_slice(), &[0]);
        assert!(!res.has_a1lx_bound);
    }

    #[test]
    fn prune_budget_reserves_only_kept_bytes_and_enforces_max_memory() {
        let mut payload = vec![0x12, 0x00];
        payload.extend_from_slice(&make_2op_seq_obu());
        let frame0 = make_frame_obu(0, 8);
        payload.extend_from_slice(&frame0);
        let kept_expected = payload.len();
        // Large excluded higher layer (8 KiB).
        payload.extend_from_slice(&make_frame_obu(1, 8192));

        let sel = LayerSelection {
            op_index: 0,
            target_layer: Some(0),
            a1lx: None,
        };
        // Limit is above kept_expected (~32B) but far below payload.len() (~8.2KB).
        let res = sel
            .resolve_data_for_layer_with(
                &payload,
                crate::alloc_util::AllocPref::Fallible,
                Some(128),
            )
            .expect("pruning budget must check kept bytes, not full payload len");
        let Cow::Owned(owned) = res.bytes else {
            panic!("expected Owned pruned buffer");
        };
        assert_eq!(owned.len(), kept_expected);
        assert_eq!(
            owned.capacity(),
            kept_expected,
            "pruned buffer must reserve only kept_bytes, not payload.len()"
        );

        let err = sel
            .resolve_data_for_layer_with(&payload, crate::alloc_util::AllocPref::Fallible, Some(8))
            .err()
            .expect("pruning must reject when kept_bytes exceeds max_memory_bytes");
        assert!(matches!(err.error(), Error::ResourceLimit(_)));
    }

    #[cfg(any(feature = "zenav1-aom", feature = "unsafe-asm"))]
    #[test]
    fn single_frame_decoder_prunes_lower_layer_with_no_higher_obu() {
        // Case A: op_idc=0 allows all layers, lsel=1 selects independently decodable
        // KEY_FRAME at spatial_id=1 with NO higher OBU above spatial_id=1.
        let mut payload = vec![0x12, 0x00];
        payload.extend_from_slice(&make_2op_seq_obu());
        let frame0 = make_frame_obu(0, 8);
        let frame1 = make_frame_obu(1, 12);
        payload.extend_from_slice(&frame0);
        payload.extend_from_slice(&frame1);

        let sel = LayerSelection {
            op_index: 0,
            target_layer: Some(1),
            a1lx: Some(AV1LayeredImageIndexing {
                layer_sizes: [frame0.len() as u32 + 20, frame1.len() as u32, 0],
            }),
        };
        let resolved = sel
            .resolve_for_single_frame_decoder(
                &payload,
                crate::alloc_util::AllocPref::Fallible,
                None,
            )
            .unwrap();
        assert_eq!(resolved.visible_spatial_ids.as_slice(), &[1]);
        assert_eq!(
            resolved.bytes.len(),
            2 + make_2op_seq_obu().len() + frame1.len()
        );
    }
}
