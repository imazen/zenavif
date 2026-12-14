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
    pub(crate) visible_spatial_ids: Vec<u8>,
    #[cfg_attr(
        not(any(feature = "zenav1-aom", feature = "unsafe-asm")),
        allow(dead_code)
    )]
    pub(crate) has_a1lx_bound: bool,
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

struct ScannedObus {
    obus: Vec<ObuSpan>,
    present_spatial_ids: Vec<u8>,
    visible_spatial_ids: Vec<u8>,
    op_idc: u16,
}

fn scan_obus(data: &[u8], op_index: u8) -> ScannedObus {
    let mut obus = Vec::new();
    let mut present_spatial_ids = Vec::with_capacity(4);
    let mut visible_spatial_ids = Vec::new();
    let mut op_idc = 0u16;
    let mut reduced_still = false;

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
        if obu_in_operating_point(obu, op_idc) {
            if matches!(obu.obu_type, 3 | 6) {
                if !present_spatial_ids.contains(&obu.spatial_id) {
                    present_spatial_ids.push(obu.spatial_id);
                }
                if is_frame_obu_visible(&data[obu.payload_start..obu.end], reduced_still) {
                    visible_spatial_ids.push(obu.spatial_id);
                }
            } else if matches!(obu.obu_type, 4 | 7)
                && !present_spatial_ids.contains(&obu.spatial_id)
            {
                present_spatial_ids.push(obu.spatial_id);
            }
        }
        obus.push(obu);
        pos = obu.end;
    }

    ScannedObus {
        obus,
        present_spatial_ids,
        visible_spatial_ids,
        op_idc,
    }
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
    pub(crate) fn a1lx_prefix_candidates(&self) -> Result<Vec<u64>> {
        let mut out = Vec::new();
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
        let scanned = scan_obus(prefix, self.op_index);
        scanned.present_spatial_ids.iter().any(|&sid| sid >= target)
    }

    /// Resolve the bitstream slice (applying `a1lx` byte budgets over present
    /// layers and pruning OBUs above `target_layer` when needed) and compute
    /// the expected `spatial_id` of each visible frame output by the decoder.
    pub(crate) fn resolve_data_for_layer<'a>(
        &self,
        data: &'a [u8],
    ) -> Result<ResolvedLayerData<'a>> {
        let Some(target) = self.target_layer else {
            let scanned = scan_obus(data, self.op_index);
            return Ok(ResolvedLayerData {
                bytes: Cow::Borrowed(data),
                visible_spatial_ids: scanned.visible_spatial_ids,
                has_a1lx_bound: true,
            });
        };

        let scanned = scan_obus(data, self.op_index);
        let Some(ord) = scanned
            .present_spatial_ids
            .iter()
            .position(|&sid| sid == target)
        else {
            return Err(at!(Error::Decode {
                code: -1,
                msg: "lsel target spatial layer not present in bitstream",
            }));
        };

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
                } else if idx.layer_sizes[ord] == 0 && ord + 1 == scanned.present_spatial_ids.len()
                {
                    // `target` is the final present layer in `data` and its
                    // `a1lx` entry is 0 (extends to EOF / end of item).
                    (data, true)
                } else {
                    (data, false)
                }
            } else if idx.layer_sizes.iter().all(|&sz| sz > 0)
                && ord + 1 == scanned.present_spatial_ids.len()
            {
                (data, true)
            } else {
                (data, false)
            }
        } else {
            (data, false)
        };

        // Re-scan if `a1lx` truncated `data`, and filter out any OBUs with
        // `spatial_id > target` (when `a1lx` was absent or terminated early).
        let final_scan = if sliced.len() == data.len() {
            scanned
        } else {
            scan_obus(sliced, self.op_index)
        };
        let needs_obu_prune = final_scan.obus.iter().any(|obu| {
            obu_in_operating_point(*obu, final_scan.op_idc)
                && obu.spatial_id > target
                && !matches!(obu.obu_type, 1 | 2)
        });
        if !needs_obu_prune {
            return Ok(ResolvedLayerData {
                bytes: Cow::Borrowed(sliced),
                visible_spatial_ids: final_scan.visible_spatial_ids,
                has_a1lx_bound,
            });
        }

        let mut filtered = Vec::with_capacity(sliced.len());
        for obu in &final_scan.obus {
            let keep = matches!(obu.obu_type, 1 | 2)
                || (obu_in_operating_point(*obu, final_scan.op_idc) && obu.spatial_id <= target);
            if keep {
                filtered.extend_from_slice(&sliced[obu.start..obu.end]);
            }
        }
        let pruned_scan = scan_obus(&filtered, self.op_index);
        Ok(ResolvedLayerData {
            bytes: Cow::Owned(filtered),
            visible_spatial_ids: pruned_scan.visible_spatial_ids,
            has_a1lx_bound,
        })
    }
}
