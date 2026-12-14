//! AV1 progressive / multi-operating-point item selection (`a1op`, `lsel`, `a1lx`).

#![forbid(unsafe_code)]

use crate::error::{Error, Result};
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
    /// Target spatial layer index (`0..=3`, from `lsel`), or `None` when `lsel`
    /// is absent or `0xFFFF` (select highest spatial layer in operating point).
    pub(crate) target_layer: Option<u8>,
    /// Cumulative prefix byte limit derived from `a1lx` + `lsel` (`None` when
    /// all bytes of the item are needed).
    pub(crate) prefix_byte_limit: Option<u64>,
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

        let prefix_byte_limit = if let (Some(target), Some(idx)) = (target_layer, a1lx) {
            let t = target as usize;
            if t < 3 {
                // AVIF § 4.3.6: `layer_sizes` stores byte lengths of all layers
                // except the final layer, terminated by 0. If any entry up to
                // `t` is 0, layer `t` reaches EOF / item end.
                let mut sum = 0u64;
                let mut valid = true;
                for &sz in &idx.layer_sizes[..=t] {
                    if sz == 0 {
                        valid = false;
                        break;
                    }
                    sum = sum.checked_add(u64::from(sz)).ok_or_else(|| {
                        at!(Error::Parse(zenavif_parse::Error::InvalidData(
                            "a1lx layer_size sum overflow",
                        )))
                    })?;
                }
                if valid { Some(sum) } else { None }
            } else {
                None
            }
        } else {
            None
        };

        Ok(Self {
            op_index,
            target_layer,
            prefix_byte_limit,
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

    /// Truncate `data` to the `a1lx`-indexed prefix when `prefix_byte_limit` is set.
    pub(crate) fn slice_for_layer<'a>(&self, data: &'a [u8]) -> Result<&'a [u8]> {
        let Some(limit) = self.prefix_byte_limit else {
            return Ok(data);
        };
        let n = usize::try_from(limit).map_err(|_| {
            at!(Error::Parse(zenavif_parse::Error::InvalidData(
                "a1lx prefix length exceeds platform usize",
            )))
        })?;
        if n > data.len() {
            return Err(at!(Error::Parse(zenavif_parse::Error::InvalidData(
                "a1lx prefix length exceeds item byte length",
            ))));
        }
        Ok(&data[..n])
    }
}
