//! Additive sparse / sans-I/O ISOBMFF box header scanner and `meta` index.
//!
//! Enables random-access and range-requesting AVIF decoders to walk top-level
//! box headers (8 or 16 bytes each), skip `mdat` payloads, parse only `ftyp` +
//! `meta`, and resolve byte ranges (or inline `idat` bytes) for individual items
//! and grid tiles without buffering the entire file.

#![forbid(unsafe_code)]

use crate::boxes::{BoxType, FourCC};
use crate::meta_graph::{
    ExtentBounds, ExtentRange, ItemExtents, ItemLayering, ResolvedExtent,
    extract_meta_items_with_bounds, parse_iovl_descriptor, parse_tone_map_image,
    resolve_grid_layout,
};
use crate::{
    AV1Config, AV1LayeredImageIndexing, AmbientViewingEnvironment, BMFFBox, BoxRead,
    CleanAperture, ColorInformation, ContentColourVolume, ContentLightLevel, DecodeConfig, Error,
    GainMapMetadata, GridConfig, ImageMirror, ImageOverlay, ImageRotation, ImageSpatialExtents,
    ItemTransform, LayerSelector, MasteringDisplayColourVolume, OffsetReader,
    OperatingPointSelector, ParseOptions, PixelAspectRatio, RawBoxHeader, ResourceTracker, Result,
    Stop, ToU64 as _, check_parser_state, read_avif_meta_sparse, read_ftyp,
    to_public_transforms,
};
use std::io::Read;
use whereat::at;

/// Top-level ISOBMFF box header parsed from 8 or 16 leading bytes.
///
/// Construct via [`parse_box_header`], which validates size and offset
/// arithmetic invariants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BoxHeader {
    fourcc: FourCC,
    offset: u64,
    size: u64,
    header_size: u8,
    is_eof_sized: bool,
}

impl BoxHeader {
    /// Four-character box type code (e.g. `ftyp`, `meta`, `mdat`, `moov`).
    #[inline]
    pub const fn fourcc(&self) -> FourCC {
        self.fourcc
    }

    /// Absolute byte offset of the start of this box in the container stream.
    #[inline]
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// Total box size in bytes, including its header.
    ///
    /// When [`Self::is_eof_sized`] is `true` and `total_len` was `None` when
    /// parsing, this is `0`; use [`Self::payload_len`] or [`Self::end_offset`]
    /// once `total_len` is known.
    #[inline]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Header length in bytes (`8` for standard or EOF-sized boxes, `16` for
    /// 64-bit extended-size boxes).
    #[inline]
    pub const fn header_size(&self) -> u8 {
        self.header_size
    }

    /// `true` when the wire 32-bit size field was `0` (box extends to EOF).
    #[inline]
    pub const fn is_eof_sized(&self) -> bool {
        self.is_eof_sized
    }

    /// Byte offset where the box payload begins (`offset + header_size`),
    /// computed with checked arithmetic (infallible for validated headers).
    #[inline]
    pub const fn payload_offset(&self) -> u64 {
        match self.offset.checked_add(self.header_size as u64) {
            Some(off) => off,
            None => u64::MAX,
        }
    }

    /// Checked byte offset where the box payload begins (`offset + header_size`).
    #[inline]
    pub const fn checked_payload_offset(&self) -> Option<u64> {
        self.offset.checked_add(self.header_size as u64)
    }

    /// Payload length in bytes.
    ///
    /// For EOF-sized boxes whose `size` was not resolved at header-parse time,
    /// resolves the payload length from `total_len`. Returns `None` if the
    /// length cannot be determined or `total_len < payload_offset()`.
    #[inline]
    pub const fn payload_len(&self, total_len: Option<u64>) -> Option<u64> {
        let hdr = self.header_size as u64;
        if !self.is_eof_sized || self.size >= hdr {
            self.size.checked_sub(hdr)
        } else {
            match (total_len, self.checked_payload_offset()) {
                (Some(total), Some(payload_off)) => total.checked_sub(payload_off),
                _ => None,
            }
        }
    }

    /// Byte offset immediately following this box (`offset + size`), or `None`
    /// for an unresolved EOF-sized box.
    #[inline]
    pub const fn end_offset(&self) -> Option<u64> {
        if !self.is_eof_sized || self.size >= self.header_size as u64 {
            self.offset.checked_add(self.size)
        } else {
            None
        }
    }
}

/// Parse an ISOBMFF box header starting at `offset` from `bytes`.
///
/// Handles:
/// - 8-byte standard size (`size32 >= 8`)
/// - 16-byte extended 64-bit size (`size32 == 1`, requires `bytes.len() >= 16`)
/// - EOF-sized boxes (`size32 == 0`, extends to `total_len` when known)
///
/// Rejects `size < header_size`, checked arithmetic overflow, and boxes whose
/// declared end extends past a known `total_len`.
pub fn parse_box_header(bytes: &[u8], offset: u64, total_len: Option<u64>) -> Result<BoxHeader> {
    if bytes.len() < 8 {
        return Err(at!(Error::UnexpectedEOF));
    }
    let size32 = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let fourcc = FourCC::from([bytes[4], bytes[5], bytes[6], bytes[7]]);

    match size32 {
        0 => {
            let payload_off = offset
                .checked_add(8)
                .ok_or_else(|| at!(Error::InvalidData("box header offset overflow")))?;
            let size = match total_len {
                Some(total) => {
                    if total < payload_off {
                        return Err(at!(Error::UnexpectedEOF));
                    }
                    total - offset
                }
                None => 0,
            };
            Ok(BoxHeader {
                fourcc,
                offset,
                size,
                header_size: 8,
                is_eof_sized: true,
            })
        }
        1 => {
            if bytes.len() < 16 {
                return Err(at!(Error::UnexpectedEOF));
            }
            let size64 = u64::from_be_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                bytes[15],
            ]);
            if size64 < 16 {
                return Err(at!(Error::InvalidData("malformed wide box size")));
            }
            let end = offset
                .checked_add(size64)
                .ok_or_else(|| at!(Error::InvalidData("box end offset overflow")))?;
            if let Some(total) = total_len
                && end > total
            {
                return Err(at!(Error::UnexpectedEOF));
            }
            Ok(BoxHeader {
                fourcc,
                offset,
                size: size64,
                header_size: 16,
                is_eof_sized: false,
            })
        }
        _ => {
            if size32 < 8 {
                return Err(at!(Error::InvalidData("malformed box size")));
            }
            let size = u64::from(size32);
            let end = offset
                .checked_add(size)
                .ok_or_else(|| at!(Error::InvalidData("box end offset overflow")))?;
            if let Some(total) = total_len
                && end > total
            {
                return Err(at!(Error::UnexpectedEOF));
            }
            Ok(BoxHeader {
                fourcc,
                offset,
                size,
                header_size: 8,
                is_eof_sized: false,
            })
        }
    }
}

/// Strip the 4-byte AVIF EXIF offset prefix from a raw `Exif` item payload,
/// returning the TIFF header slice onwards.
pub fn parse_exif_payload(raw: &[u8]) -> Result<&[u8]> {
    let prefix = raw
        .get(..4)
        .ok_or_else(|| at!(Error::InvalidData("EXIF item too short")))?;
    let offset = usize::try_from(u32::from_be_bytes([
        prefix[0], prefix[1], prefix[2], prefix[3],
    ]))
    .map_err(|e| at!(Error::from(e)))?;
    let start = 4usize
        .checked_add(offset)
        .filter(|&n| n < raw.len())
        .ok_or_else(|| at!(Error::InvalidData("EXIF offset exceeds item size")))?;
    Ok(&raw[start..])
}

/// Source of one extent belonging to an ISOBMFF item.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExtentSource {
    /// Byte range inside the container file (`construction_method == 0` with
    /// explicit length).
    FileRange {
        /// Absolute byte offset from the start of the container file.
        offset: u64,
        /// Byte length of this extent.
        len: u64,
    },
    /// Byte range extending from `offset` to the end of its enclosing `mdat`
    /// box (or EOF), from `iloc` `extent_length == 0`.
    FileRangeToEnd {
        /// Absolute byte offset from the start of the container file.
        offset: u64,
    },
    /// Byte range sliced via `iloc` `construction_method == 2` from an
    /// open-ended (`extent_length == 0`) file extent starting at `anchor_offset`,
    /// bounded by the end of the `mdat` box enclosing `anchor_offset` (or EOF).
    FileRangeToEndSlice {
        /// Start offset of the referenced open-ended extent (used to locate
        /// its enclosing `mdat` box).
        anchor_offset: u64,
        /// Absolute byte offset where this slice begins (`>= anchor_offset`).
        offset: u64,
        /// Requested byte length (`Some(n)` for fixed-length slices, `None`
        /// for open-ended slices).
        max_len: Option<u64>,
    },
    /// Byte range inside the `meta` box's `idat` payload
    /// (`construction_method == 1`), stored without copying coded bytes during
    /// metadata parsing so callers can admit the read through their own budget.
    IdatRange {
        /// Byte offset relative to the start of the `idat` box payload.
        offset: u64,
        /// Byte length of this extent within `idat`.
        len: u64,
    },
}

/// Ordered list of extents for one ISOBMFF item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemLocation {
    extents: std::sync::Arc<[ExtentSource]>,
    to_end_bounds: std::sync::Arc<[(u64, u64)]>,
}

impl ItemLocation {
    /// Slice of extents in order.
    #[inline]
    pub fn extents(&self) -> &[ExtentSource] {
        &self.extents
    }

    /// Minimum required end file offsets `(anchor_offset, required_end)` for
    /// open-ended `ToEnd` slices (including any narrowed or skipped intermediate
    /// method-2 slices).
    #[doc(hidden)]
    #[inline]
    pub fn to_end_anchor_bounds(&self) -> &[(u64, u64)] {
        &self.to_end_bounds
    }

    /// Validate all `to_end_anchor_bounds` against resolved `(payload_start, payload_end)`
    /// `mdat` ranges and optional total file length.
    pub fn validate_to_end_bounds(
        &self,
        mdat_ranges: &[(u64, u64)],
        total_len: Option<u64>,
    ) -> Result<()> {
        if self.to_end_bounds.is_empty() {
            return Ok(());
        }
        let mut sorted_buf: crate::TryVec<(u64, u64)>;
        let ranges: &[(u64, u64)] = if mdat_ranges.windows(2).all(|w| w[0].0 <= w[1].0) {
            mdat_ranges
        } else {
            sorted_buf =
                crate::TryVec::with_capacity(mdat_ranges.len()).map_err(|e| at!(Error::from(e)))?;
            for &r in mdat_ranges {
                sorted_buf.push(r).map_err(|e| at!(Error::from(e)))?;
            }
            sorted_buf.sort_unstable_by_key(|&(start, end)| (start, end));
            &sorted_buf
        };
        for &(anchor, req_end) in self.to_end_bounds.iter() {
            if let Some(end) = crate::meta_graph::enclosing_mdat_end_in_pairs(ranges, anchor) {
                if let Some(total) = total_len
                    && end > total
                {
                    return Err(at!(Error::UnexpectedEOF));
                }
                if req_end > end {
                    return Err(at!(Error::InvalidData(
                        "iloc item_offset extent exceeds referenced item bounds",
                    )));
                }
            } else {
                let total = total_len.ok_or_else(|| at!(Error::UnexpectedEOF))?;
                if req_end > total {
                    return Err(at!(Error::InvalidData(
                        "iloc item_offset extent exceeds referenced item bounds",
                    )));
                }
            }
        }
        Ok(())
    }

    /// `true` if the item has no extents.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.extents.is_empty()
    }

    /// `true` if any extent references the `meta` box's `idat` payload.
    #[inline]
    pub fn has_idat_extents(&self) -> bool {
        self.extents
            .iter()
            .any(|e| matches!(e, ExtentSource::IdatRange { .. }))
    }

    /// Sum of all known extent lengths, or `None` if any extent is
    /// [`ExtentSource::FileRangeToEnd`] or the sum overflows `u64`.
    pub fn total_known_len(&self) -> Option<u64> {
        let mut total = 0u64;
        for ext in self.extents.iter() {
            let len = match ext {
                ExtentSource::FileRange { len, .. } | ExtentSource::IdatRange { len, .. } => *len,
                ExtentSource::FileRangeToEnd { .. } | ExtentSource::FileRangeToEndSlice { .. } => {
                    return None;
                }
            };
            total = total.checked_add(len)?;
        }
        Some(total)
    }
}

fn find_idat_range_in_meta(meta_payload: &[u8]) -> Option<(usize, usize)> {
    // `meta` is a FullBox: 4 bytes version+flags followed by child boxes.
    let total = meta_payload.len() as u64;
    let mut pos = 4u64;
    while pos < total {
        let rem = meta_payload.get(pos as usize..)?;
        let hdr = parse_box_header(rem, pos, Some(total)).ok()?;
        let end = hdr.end_offset()?;
        if hdr.fourcc() == *b"idat" {
            let start = usize::try_from(hdr.payload_offset()).ok()?;
            let end_usize = usize::try_from(end).ok()?;
            return Some((start, end_usize));
        }
        pos = end;
    }
    None
}

#[derive(Default)]
struct LocationCache {
    by_item: std::collections::BTreeMap<(usize, usize, usize, usize), ItemLocation>,
}

fn item_extents_to_location(
    cache: &mut LocationCache,
    item: &ItemExtents,
    idat_len: Option<u64>,
) -> Result<ItemLocation> {
    let key = (
        std::sync::Arc::as_ptr(&item.extents) as *const ResolvedExtent as usize,
        item.extents.len(),
        std::sync::Arc::as_ptr(&item.to_end_bounds) as *const (u64, u64) as usize,
        item.to_end_bounds.len(),
    );
    if let Some(cached) = cache.by_item.get(&key) {
        return Ok(cached.clone());
    }
    let mut extents = std::vec::Vec::new();
    extents
        .try_reserve(item.extents.len())
        .map_err(|_| at!(Error::OutOfMemory))?;
    for ext in item.extents.iter() {
        match ext {
            ResolvedExtent::File(ExtentRange::WithLength(range)) => {
                let len = range
                    .end
                    .checked_sub(range.start)
                    .ok_or_else(|| at!(Error::InvalidData("extent range start > end")))?;
                extents.push(ExtentSource::FileRange {
                    offset: range.start,
                    len,
                });
            }
            ResolvedExtent::File(ExtentRange::ToEnd(rf)) => {
                extents.push(ExtentSource::FileRangeToEnd { offset: rf.start });
            }
            ResolvedExtent::File(ExtentRange::ToEndBounded {
                source_start,
                offset,
                max_len,
                ..
            }) => {
                extents.push(ExtentSource::FileRangeToEndSlice {
                    anchor_offset: *source_start,
                    offset: *offset,
                    max_len: *max_len,
                });
            }
            ResolvedExtent::Idat(ExtentRange::WithLength(range)) => {
                let idat_total = idat_len.ok_or_else(|| {
                    at!(Error::InvalidData(
                        "idat box missing for idat extent"
                    ))
                })?;
                let len = range
                    .end
                    .checked_sub(range.start)
                    .ok_or_else(|| at!(Error::InvalidData("idat extent start > end")))?;
                if range.end > idat_total {
                    return Err(at!(Error::InvalidData("idat extent out of bounds")));
                }
                extents.push(ExtentSource::IdatRange {
                    offset: range.start,
                    len,
                });
            }
            ResolvedExtent::Idat(ExtentRange::ToEnd(rf)) => {
                let idat_total = idat_len.ok_or_else(|| {
                    at!(Error::InvalidData(
                        "idat box missing for idat extent"
                    ))
                })?;
                let len = idat_total
                    .checked_sub(rf.start)
                    .ok_or_else(|| at!(Error::InvalidData("idat extent out of bounds")))?;
                extents.push(ExtentSource::IdatRange {
                    offset: rf.start,
                    len,
                });
            }
            ResolvedExtent::Idat(ExtentRange::ToEndBounded {
                offset,
                max_len,
                required_end,
                ..
            }) => {
                let idat_total = idat_len.ok_or_else(|| {
                    at!(Error::InvalidData(
                        "idat box missing for idat extent"
                    ))
                })?;
                if *required_end > idat_total {
                    return Err(at!(Error::InvalidData("idat extent out of bounds")));
                }
                let avail = idat_total
                    .checked_sub(*offset)
                    .ok_or_else(|| at!(Error::InvalidData("idat extent out of bounds")))?;
                let len = match max_len {
                    Some(req) => {
                        if *req > avail {
                            return Err(at!(Error::InvalidData("idat extent out of bounds")));
                        }
                        *req
                    }
                    None => avail,
                };
                extents.push(ExtentSource::IdatRange {
                    offset: *offset,
                    len,
                });
            }
        }
    }
    let loc = ItemLocation {
        extents: extents.into(),
        to_end_bounds: item.to_end_bounds.clone(),
    };
    cache.by_item.insert(key, loc.clone());
    Ok(loc)
}

/// Resolve a tiny metadata item (such as `tmap`, `iovl`, or a `grid` descriptor)
/// that lives entirely in `idat` directly from the borrowed `idat_slice`, capped
/// at `max_bytes`.
fn resolve_small_idat_metadata<'a>(
    loc: &ItemLocation,
    idat_slice: Option<&'a [u8]>,
    max_bytes: usize,
) -> Result<Option<std::borrow::Cow<'a, [u8]>>> {
    if loc.extents().is_empty()
        || !loc
            .extents()
            .iter()
            .all(|e| matches!(e, ExtentSource::IdatRange { .. }))
    {
        return Ok(None);
    }
    let idat = idat_slice.ok_or_else(|| {
        at!(Error::InvalidData(
            "idat box missing but construction_method is Idat"
        ))
    })?;
    let total = loc
        .total_known_len()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| at!(Error::InvalidData("idat metadata extent length overflow")))?;
    if total > max_bytes {
        return Ok(None);
    }
    if let [ExtentSource::IdatRange { offset, len }] = loc.extents() {
        let start = usize::try_from(*offset).map_err(|_| at!(Error::InvalidData("idat offset")))?;
        let end = start
            .checked_add(usize::try_from(*len).map_err(|_| at!(Error::InvalidData("idat len")))?)
            .ok_or_else(|| at!(Error::InvalidData("idat range overflow")))?;
        let slice = idat
            .get(start..end)
            .ok_or_else(|| at!(Error::InvalidData("idat extent out of bounds")))?;
        return Ok(Some(std::borrow::Cow::Borrowed(slice)));
    }
    let mut out = std::vec::Vec::new();
    out.try_reserve(total).map_err(|_| at!(Error::OutOfMemory))?;
    for ext in loc.extents() {
        if let ExtentSource::IdatRange { offset, len } = ext {
            let start =
                usize::try_from(*offset).map_err(|_| at!(Error::InvalidData("idat offset")))?;
            let end = start
                .checked_add(
                    usize::try_from(*len).map_err(|_| at!(Error::InvalidData("idat len")))?,
                )
                .ok_or_else(|| at!(Error::InvalidData("idat range overflow")))?;
            let slice = idat
                .get(start..end)
                .ok_or_else(|| at!(Error::InvalidData("idat extent out of bounds")))?;
            out.extend_from_slice(slice);
        }
    }
    Ok(Some(std::borrow::Cow::Owned(out)))
}

/// Sparse metadata for one composited layer inside an `iovl` overlay item.
#[derive(Debug, Clone)]
pub struct SparseOverlayLayer {
    primary: ItemLocation,
    alpha: Option<ItemLocation>,
    premultiplied_alpha: bool,
    is_grid: bool,
    grid_config: Option<GridConfig>,
    explicit_grid_prop: Option<GridConfig>,
    first_tile_spatial_extents: Option<ImageSpatialExtents>,
    first_tile_av1_config: Option<AV1Config>,
    tiles: std::vec::Vec<ItemLocation>,
    alpha_tiles: std::vec::Vec<ItemLocation>,
    tile_layerings: std::vec::Vec<ItemLayering>,
    max_grid_tiles: Option<u32>,
    total_megapixels_limit: Option<u32>,
    spatial_extents: Option<ImageSpatialExtents>,
    av1_config: Option<AV1Config>,
    color_info: Option<ColorInformation>,
    nclx_color_info: Option<ColorInformation>,
    rotation: Option<ImageRotation>,
    mirror: Option<ImageMirror>,
    clean_aperture: Option<CleanAperture>,
    pre_transforms: std::vec::Vec<ItemTransform>,
    layering: ItemLayering,
}

impl SparseOverlayLayer {
    /// Resolve a `grid` overlay layer's layout from its descriptor bytes.
    pub fn resolve_grid(&mut self, grid_bytes: &[u8]) -> Result<GridConfig> {
        if !self.is_grid {
            return Err(at!(Error::InvalidData("overlay layer is not a grid")));
        }
        let descriptor = if grid_bytes.is_empty() {
            None
        } else {
            Some(crate::meta_graph::parse_grid_descriptor(grid_bytes)?)
        };
        let grid = resolve_grid_layout(
            self.explicit_grid_prop.as_ref(),
            descriptor,
            self.spatial_extents,
            self.first_tile_spatial_extents,
        )?;
        let expected_tiles = u32::from(grid.rows)
            .checked_mul(u32::from(grid.columns))
            .ok_or_else(|| at!(Error::InvalidData("grid tile count overflow")))?;
        if expected_tiles == 0 {
            return Err(at!(Error::InvalidData("grid rows or columns is zero")));
        }
        let mut cfg = DecodeConfig::unlimited();
        cfg.max_grid_tiles = self.max_grid_tiles;
        cfg.total_megapixels_limit = self.total_megapixels_limit;
        let tracker = ResourceTracker::new(&cfg);
        tracker.validate_grid_tiles(expected_tiles)?;
        tracker.validate_total_megapixels(grid.output_width, grid.output_height)?;
        if expected_tiles as usize != self.tiles.len() {
            return Err(at!(Error::InvalidData(
                "overlay grid tile count does not match rows * columns",
            )));
        }
        self.grid_config = Some(grid.clone());
        Ok(grid)
    }

    /// Primary coded extents of this layer (or grid descriptor if [`Self::is_grid`]).
    #[inline]
    pub fn primary_extents(&self) -> &ItemLocation {
        &self.primary
    }

    /// Auxiliary alpha extents of this layer, if single-item alpha is present.
    #[inline]
    pub fn alpha_extents(&self) -> Option<&ItemLocation> {
        self.alpha.as_ref()
    }

    /// Whether the layer uses premultiplied alpha.
    #[inline]
    pub fn premultiplied_alpha(&self) -> bool {
        self.premultiplied_alpha
    }

    /// `true` if this layer is itself a `grid` derived item.
    #[inline]
    pub fn is_grid(&self) -> bool {
        self.is_grid
    }

    /// Extents of this grid layer's descriptor when [`Self::is_grid`] is `true`.
    #[inline]
    pub fn grid_descriptor_extents(&self) -> Option<&ItemLocation> {
        self.is_grid.then_some(&self.primary)
    }

    /// Resolved grid configuration once determined.
    #[inline]
    pub fn grid_config(&self) -> Option<&GridConfig> {
        self.grid_config.as_ref()
    }

    /// Number of tiles when this layer is a grid (`0` otherwise).
    #[inline]
    pub fn grid_tile_count(&self) -> usize {
        self.tiles.len()
    }

    /// Extents of tile `index` when this layer is a grid.
    #[inline]
    pub fn tile_extents(&self, index: usize) -> Option<&ItemLocation> {
        self.tiles.get(index)
    }

    /// Extents of alpha tile `index` when this layer is a grid.
    #[inline]
    pub fn alpha_tile_extents(&self, index: usize) -> Option<&ItemLocation> {
        self.alpha_tiles.get(index)
    }

    /// First grid tile's `av1C` config.
    #[inline]
    pub fn tile_av1_config(&self) -> Option<&AV1Config> {
        self.first_tile_av1_config.as_ref()
    }

    /// First grid tile's `ispe` spatial extents.
    #[inline]
    pub fn tile_spatial_extents(&self) -> Option<&ImageSpatialExtents> {
        self.first_tile_spatial_extents.as_ref()
    }

    /// Declared `ispe` spatial extents of this layer.
    #[inline]
    pub fn spatial_extents(&self) -> Option<&ImageSpatialExtents> {
        self.spatial_extents.as_ref()
    }

    /// `av1C` codec config of this layer.
    #[inline]
    pub fn av1_config(&self) -> Option<&AV1Config> {
        self.av1_config.as_ref()
    }

    /// Preferred color property (ICC > nclx).
    #[inline]
    pub fn color_info(&self) -> Option<&ColorInformation> {
        self.color_info.as_ref()
    }

    /// `nclx` color property.
    #[inline]
    pub fn nclx_color_info(&self) -> Option<&ColorInformation> {
        self.nclx_color_info.as_ref()
    }

    /// Outer `irot` rotation.
    #[inline]
    pub fn rotation(&self) -> Option<&ImageRotation> {
        self.rotation.as_ref()
    }

    /// Outer `imir` mirror.
    #[inline]
    pub fn mirror(&self) -> Option<&ImageMirror> {
        self.mirror.as_ref()
    }

    /// Outer `clap` clean aperture.
    #[inline]
    pub fn clean_aperture(&self) -> Option<&CleanAperture> {
        self.clean_aperture.as_ref()
    }

    /// Earlier `iden` transforms preceding the outer transform.
    #[inline]
    pub fn pre_transforms(&self) -> &[ItemTransform] {
        &self.pre_transforms
    }

    /// Layer `a1op`.
    #[inline]
    pub fn operating_point(&self) -> Option<&OperatingPointSelector> {
        self.layering.operating_point.as_ref()
    }

    /// Layer `lsel`.
    #[inline]
    pub fn layer_selector(&self) -> Option<&LayerSelector> {
        self.layering.layer_selector.as_ref()
    }

    /// Layer `a1lx`.
    #[inline]
    pub fn layered_image_indexing(&self) -> Option<&AV1LayeredImageIndexing> {
        self.layering.layered_image_indexing.as_ref()
    }

    /// Per-tile `a1op` when this layer is a grid.
    #[inline]
    pub fn tile_operating_point(&self, index: usize) -> Option<&OperatingPointSelector> {
        self.tile_layerings.get(index)?.operating_point.as_ref()
    }

    /// Per-tile `lsel` when this layer is a grid.
    #[inline]
    pub fn tile_layer_selector(&self, index: usize) -> Option<&LayerSelector> {
        self.tile_layerings.get(index)?.layer_selector.as_ref()
    }

    /// Per-tile `a1lx` when this layer is a grid.
    #[inline]
    pub fn tile_layered_image_indexing(&self, index: usize) -> Option<&AV1LayeredImageIndexing> {
        self.tile_layerings
            .get(index)?
            .layered_image_indexing
            .as_ref()
    }
}

/// Sparse AVIF container index parsed solely from `ftyp` + `meta` without
/// reading `mdat`.
///
/// Use [`parse_box_header`] to walk top-level boxes, skip `mdat`, fetch only
/// `ftyp` and `meta`, construct a `SparseAvifMeta`, and then read only the
/// specific item / tile byte ranges needed for decoding.
#[derive(Debug, Clone)]
pub struct SparseAvifMeta {
    meta_file_offset: u64,
    idat_range_in_meta: Option<(usize, usize)>,
    major_brand: [u8; 4],
    compatible_brands: std::vec::Vec<[u8; 4]>,
    primary: ItemLocation,
    alpha: Option<ItemLocation>,
    alpha_aux_present: bool,
    premultiplied_alpha: bool,
    is_grid: bool,
    is_overlay: bool,
    grid_config: Option<GridConfig>,
    overlay_config: Option<ImageOverlay>,
    overlay_layers: std::vec::Vec<SparseOverlayLayer>,
    explicit_grid_prop: Option<GridConfig>,
    first_tile_spatial_extents: Option<ImageSpatialExtents>,
    first_tile_av1_config: Option<AV1Config>,
    tiles: std::vec::Vec<ItemLocation>,
    alpha_tiles: std::vec::Vec<ItemLocation>,
    tile_layerings: std::vec::Vec<ItemLayering>,
    max_grid_tiles: Option<u32>,
    total_megapixels_limit: Option<u32>,
    spatial_extents: Option<ImageSpatialExtents>,
    av1_config: Option<AV1Config>,
    color_info: Option<ColorInformation>,
    nclx_color_info: Option<ColorInformation>,
    rotation: Option<ImageRotation>,
    mirror: Option<ImageMirror>,
    clean_aperture: Option<CleanAperture>,
    pre_transforms: std::vec::Vec<ItemTransform>,
    pixel_aspect_ratio: Option<PixelAspectRatio>,
    content_light_level: Option<ContentLightLevel>,
    mastering_display: Option<MasteringDisplayColourVolume>,
    content_colour_volume: Option<ContentColourVolume>,
    ambient_viewing: Option<AmbientViewingEnvironment>,
    operating_point: Option<OperatingPointSelector>,
    layer_selector: Option<LayerSelector>,
    layered_image_indexing: Option<AV1LayeredImageIndexing>,
    exif_item: Option<ItemLocation>,
    xmp_item: Option<ItemLocation>,
    tmap_item: Option<ItemLocation>,
    gain_map_metadata: Option<GainMapMetadata>,
    gain_map: Option<ItemLocation>,
    gain_map_color_info: Option<ColorInformation>,
    depth_item: Option<ItemLocation>,
    depth_width: u32,
    depth_height: u32,
    depth_av1_config: Option<AV1Config>,
    depth_color_info: Option<ColorInformation>,
}

impl SparseAvifMeta {
    /// Parse `ftyp` and `meta` box payloads (excluding their 8/16-byte headers)
    /// into a sparse item/property index.
    ///
    /// Validates `ftyp` (`avif` or `avis`), `DecodeConfig` limits, and essential
    /// properties using the exact same internals as [`AvifParser`].
    pub fn parse(
        ftyp_payload: &[u8],
        meta_payload: &[u8],
        meta_file_offset: u64,
        config: &DecodeConfig,
        stop: &dyn Stop,
    ) -> Result<Self> {
        stop.check().map_err(|e| at!(Error::from(e)))?;

        // Enforce peak_memory_limit on the header payloads before parsing.
        if let Some(limit) = config.peak_memory_limit {
            let header_bytes = (ftyp_payload.len() as u64).saturating_add(meta_payload.len() as u64);
            if header_bytes > limit {
                return Err(at!(Error::ResourceLimitExceeded(
                    "peak memory limit exceeded"
                )));
            }
        }

        // Parse and validate `ftyp`.
        let (major_brand, compatible_brands) = {
            let mut cursor = std::io::Cursor::new(ftyp_payload);
            let mut reader = OffsetReader::new(&mut cursor);
            let payload_len = ftyp_payload.len().to_u64();
            let mut b = BMFFBox {
                head: RawBoxHeader {
                    name: BoxType::FileTypeBox,
                    size: RawBoxHeader::MIN_SIZE.saturating_add(payload_len),
                    offset: RawBoxHeader::MIN_SIZE,
                    uuid: None,
                },
                content: <_ as Read>::take(&mut reader as &mut dyn BoxRead, payload_len),
            };
            let ftyp = read_ftyp(&mut b)?;
            check_parser_state(&b.head, &b.content)?;
            if ftyp.major_brand != b"avif" && ftyp.major_brand != b"avis" {
                return Err(at!(Error::InvalidData("ftyp must be 'avif' or 'avis'")));
            }
            let major = ftyp.major_brand.value;
            let compat = ftyp.compatible_brands.iter().map(|c| c.value).collect();
            (major, compat)
        };

        stop.check().map_err(|e| at!(Error::from(e)))?;

        // Parse `meta` using the shared parser without copying `idat` payload bytes.
        let parse_opts = ParseOptions {
            lenient: config.lenient,
        };
        let meta = {
            let mut cursor = std::io::Cursor::new(meta_payload);
            let mut reader = OffsetReader::new(&mut cursor);
            let payload_len = meta_payload.len().to_u64();
            let mut b = BMFFBox {
                head: RawBoxHeader {
                    name: BoxType::MetadataBox,
                    size: RawBoxHeader::MIN_SIZE.saturating_add(payload_len),
                    offset: RawBoxHeader::MIN_SIZE,
                    uuid: None,
                },
                content: <_ as Read>::take(&mut reader as &mut dyn BoxRead, payload_len),
            };
            let m = read_avif_meta_sparse(&mut b, &parse_opts)?;
            check_parser_state(&b.head, &b.content)?;
            m
        };

        stop.check().map_err(|e| at!(Error::from(e)))?;

        let idat_range_in_meta = find_idat_range_in_meta(meta_payload);
        let idat_slice = idat_range_in_meta.and_then(|(s, e)| meta_payload.get(s..e));
        let idat_len = idat_slice.map(|s| s.len() as u64);

        let tracker = ResourceTracker::new(config);
        let extracted = extract_meta_items_with_bounds(
            &meta,
            &tracker,
            ExtentBounds {
                mdat_ranges: None,
                idat_len,
            },
        )?;

        let mut loc_cache = LocationCache::default();
        let primary = item_extents_to_location(&mut loc_cache, &extracted.primary, idat_len)?;
        let alpha = extracted
            .alpha
            .as_ref()
            .map(|e| item_extents_to_location(&mut loc_cache, e, idat_len))
            .transpose()?;
        let exif_item = extracted
            .exif_item
            .as_ref()
            .map(|e| item_extents_to_location(&mut loc_cache, e, idat_len))
            .transpose()?;
        let xmp_item = extracted
            .xmp_item
            .as_ref()
            .map(|e| item_extents_to_location(&mut loc_cache, e, idat_len))
            .transpose()?;
        let tmap_item = extracted
            .tmap_item
            .as_ref()
            .map(|e| item_extents_to_location(&mut loc_cache, e, idat_len))
            .transpose()?;
        let gain_map = extracted
            .gain_map
            .as_ref()
            .map(|e| item_extents_to_location(&mut loc_cache, e, idat_len))
            .transpose()?;
        let depth_item = extracted
            .depth_item
            .as_ref()
            .map(|e| item_extents_to_location(&mut loc_cache, e, idat_len))
            .transpose()?;

        let mut tiles = std::vec::Vec::new();
        tiles
            .try_reserve(extracted.tiles.len())
            .map_err(|_| at!(Error::OutOfMemory))?;
        for tile in extracted.tiles.iter() {
            tiles.push(item_extents_to_location(&mut loc_cache, tile, idat_len)?);
        }

        let mut alpha_tiles = std::vec::Vec::new();
        alpha_tiles
            .try_reserve(extracted.alpha_tiles.len())
            .map_err(|_| at!(Error::OutOfMemory))?;
        for tile in extracted.alpha_tiles.iter() {
            alpha_tiles.push(item_extents_to_location(&mut loc_cache, tile, idat_len)?);
        }

        let mut tile_layerings = std::vec::Vec::new();
        tile_layerings
            .try_reserve(extracted.tile_layerings.len())
            .map_err(|_| at!(Error::OutOfMemory))?;
        tile_layerings.extend(extracted.tile_layerings.iter().copied());

        let mut overlay_layers = std::vec::Vec::new();
        overlay_layers
            .try_reserve(extracted.overlay_layers.len())
            .map_err(|_| at!(Error::OutOfMemory))?;
        for layer in &extracted.overlay_layers {
            let l_primary = item_extents_to_location(&mut loc_cache, &layer.primary, idat_len)?;
            let l_alpha = layer
                .alpha
                .as_ref()
                .map(|e| item_extents_to_location(&mut loc_cache, e, idat_len))
                .transpose()?;
            let mut l_tiles = std::vec::Vec::new();
            l_tiles
                .try_reserve(layer.tiles.len())
                .map_err(|_| at!(Error::OutOfMemory))?;
            for tile in layer.tiles.iter() {
                l_tiles.push(item_extents_to_location(&mut loc_cache, tile, idat_len)?);
            }
            let mut l_alpha_tiles = std::vec::Vec::new();
            l_alpha_tiles
                .try_reserve(layer.alpha_tiles.len())
                .map_err(|_| at!(Error::OutOfMemory))?;
            for tile in layer.alpha_tiles.iter() {
                l_alpha_tiles.push(item_extents_to_location(&mut loc_cache, tile, idat_len)?);
            }
            let mut l_tile_layerings = std::vec::Vec::new();
            l_tile_layerings
                .try_reserve(layer.tile_layerings.len())
                .map_err(|_| at!(Error::OutOfMemory))?;
            l_tile_layerings.extend(layer.tile_layerings.iter().copied());

            let mut sparse_layer = SparseOverlayLayer {
                primary: l_primary,
                alpha: l_alpha,
                premultiplied_alpha: layer.premultiplied_alpha,
                is_grid: layer.is_grid,
                grid_config: None,
                explicit_grid_prop: layer.explicit_grid_prop.clone(),
                first_tile_spatial_extents: layer.first_tile_spatial_extents,
                first_tile_av1_config: layer.first_tile_av1_config.clone(),
                tiles: l_tiles,
                alpha_tiles: l_alpha_tiles,
                tile_layerings: l_tile_layerings,
                max_grid_tiles: config.max_grid_tiles,
                total_megapixels_limit: config.total_megapixels_limit,
                spatial_extents: layer.spatial_extents,
                av1_config: layer.av1_config.clone(),
                color_info: layer.color_info.clone(),
                nclx_color_info: layer.nclx_color_info.clone(),
                rotation: layer.rotation,
                mirror: layer.mirror,
                clean_aperture: layer.clean_aperture,
                pre_transforms: to_public_transforms(&layer.pre_transforms),
                layering: layer.layering,
            };
            if sparse_layer.is_grid {
                if let Some(bytes) = resolve_small_idat_metadata(&sparse_layer.primary, idat_slice, 256)? {
                    sparse_layer.resolve_grid(&bytes)?;
                } else if sparse_layer.explicit_grid_prop.is_some() {
                    sparse_layer.resolve_grid(&[])?;
                }
            }
            overlay_layers.push(sparse_layer);
        }

        // If `tmap` is a small inline `idat` item (<= 4 KiB), parse it straight
        // from the borrowed `meta_payload` slice with zero retained copy.
        let gain_map_metadata = match tmap_item.as_ref() {
            Some(loc) => match resolve_small_idat_metadata(loc, idat_slice, 4096)? {
                Some(bytes) => Some(parse_tone_map_image(&bytes)?),
                None => None,
            },
            None => None,
        };

        let mut sparse = Self {
            meta_file_offset,
            idat_range_in_meta,
            major_brand,
            compatible_brands,
            primary,
            alpha,
            alpha_aux_present: extracted.alpha_aux_present,
            premultiplied_alpha: extracted.premultiplied_alpha,
            is_grid: extracted.is_grid,
            is_overlay: extracted.is_overlay,
            grid_config: None,
            overlay_config: None,
            overlay_layers,
            explicit_grid_prop: extracted.explicit_grid_prop,
            first_tile_spatial_extents: extracted.first_tile_spatial_extents,
            first_tile_av1_config: extracted.first_tile_av1_config,
            tiles,
            alpha_tiles,
            tile_layerings,
            max_grid_tiles: config.max_grid_tiles,
            total_megapixels_limit: config.total_megapixels_limit,
            spatial_extents: extracted.spatial_extents,
            av1_config: extracted.av1_config,
            color_info: extracted.color_info,
            nclx_color_info: extracted.nclx_color_info,
            rotation: extracted.rotation,
            mirror: extracted.mirror,
            clean_aperture: extracted.clean_aperture,
            pre_transforms: to_public_transforms(&extracted.pre_transforms),
            pixel_aspect_ratio: extracted.pixel_aspect_ratio,
            content_light_level: extracted.content_light_level,
            mastering_display: extracted.mastering_display,
            content_colour_volume: extracted.content_colour_volume,
            ambient_viewing: extracted.ambient_viewing,
            operating_point: extracted.operating_point,
            layer_selector: extracted.layer_selector,
            layered_image_indexing: extracted.layered_image_indexing,
            exif_item,
            xmp_item,
            tmap_item,
            gain_map_metadata,
            gain_map,
            gain_map_color_info: extracted.gain_map_color_info,
            depth_item,
            depth_width: extracted.depth_width,
            depth_height: extracted.depth_height,
            depth_av1_config: extracted.depth_av1_config,
            depth_color_info: extracted.depth_color_info,
        };

        // If this is a grid and the layout is already available from an explicit
        // `ImageGrid` property or a small inline `idat` grid descriptor, resolve now.
        if sparse.is_grid {
            if let Some(bytes) = resolve_small_idat_metadata(&sparse.primary, idat_slice, 256)? {
                sparse.resolve_grid(&bytes)?;
            } else if sparse.explicit_grid_prop.is_some() {
                sparse.resolve_grid(&[])?;
            }
        } else if sparse.is_overlay
            && let Some(bytes) = resolve_small_idat_metadata(&sparse.primary, idat_slice, 65536)?
        {
            sparse.resolve_overlay(&bytes)?;
        }

        Ok(sparse)
    }

    /// Resolve an `iovl` overlay item's descriptor payload (obtained from
    /// [`Self::overlay_descriptor_extents`]).
    pub fn resolve_overlay(&mut self, iovl_bytes: &[u8]) -> Result<ImageOverlay> {
        if !self.is_overlay {
            return Err(at!(Error::InvalidData("primary item is not an iovl overlay")));
        }
        let parsed = parse_iovl_descriptor(iovl_bytes, self.overlay_layers.len())?;
        let mut cfg = DecodeConfig::unlimited();
        cfg.max_grid_tiles = self.max_grid_tiles;
        cfg.total_megapixels_limit = self.total_megapixels_limit;
        let tracker = ResourceTracker::new(&cfg);
        tracker.validate_total_megapixels(parsed.output_width, parsed.output_height)?;

        if self.spatial_extents.is_none() {
            self.spatial_extents = Some(ImageSpatialExtents {
                width: parsed.output_width,
                height: parsed.output_height,
            });
        }
        let overlay = ImageOverlay {
            canvas_fill_value: parsed.canvas_fill_value,
            output_width: parsed.output_width,
            output_height: parsed.output_height,
            layer_offsets: parsed.layer_offsets.into_iter().collect(),
        };
        self.overlay_config = Some(overlay.clone());
        Ok(overlay)
    }

    /// Resolve a `grid` item's layout from its descriptor payload bytes (usually
    /// 8 or 12 bytes, obtained from [`Self::grid_descriptor_extents`]).
    ///
    /// Precedence matches [`AvifParser`]: explicit `ImageGrid` property, then
    /// `grid_bytes`, then exact `ispe` division fallback. Validates
    /// `rows * columns` against `max_grid_tiles` and tile count, and output
    /// dimensions against `total_megapixels_limit`.
    pub fn resolve_grid(&mut self, grid_bytes: &[u8]) -> Result<GridConfig> {
        if !self.is_grid {
            return Err(at!(Error::InvalidData("primary item is not a grid")));
        }
        let descriptor = if grid_bytes.is_empty() {
            None
        } else {
            Some(crate::meta_graph::parse_grid_descriptor(grid_bytes)?)
        };

        let grid = resolve_grid_layout(
            self.explicit_grid_prop.as_ref(),
            descriptor,
            self.spatial_extents,
            self.first_tile_spatial_extents,
        )?;

        let expected_tiles = u32::from(grid.rows)
            .checked_mul(u32::from(grid.columns))
            .ok_or_else(|| at!(Error::InvalidData("grid tile count overflow")))?;
        if expected_tiles == 0 {
            return Err(at!(Error::InvalidData("grid rows or columns is zero")));
        }

        let mut cfg = DecodeConfig::unlimited();
        cfg.max_grid_tiles = self.max_grid_tiles;
        cfg.total_megapixels_limit = self.total_megapixels_limit;
        let tracker = ResourceTracker::new(&cfg);
        tracker.validate_grid_tiles(expected_tiles)?;
        tracker.validate_total_megapixels(grid.output_width, grid.output_height)?;

        if expected_tiles as usize != self.tiles.len() {
            return Err(at!(Error::InvalidData(
                "grid tile count does not match rows * columns",
            )));
        }

        self.grid_config = Some(grid.clone());
        Ok(grid)
    }

    /// Parse and store ISO 21496-1 `tmap` gain-map metadata from the payload
    /// located at [`Self::gain_map_tmap_extents`].
    pub fn parse_gain_map_metadata(&mut self, tmap_bytes: &[u8]) -> Result<GainMapMetadata> {
        let parsed = parse_tone_map_image(tmap_bytes)?;
        self.gain_map_metadata = Some(parsed.clone());
        Ok(parsed)
    }

    // ------------------------------------------------------------------------
    // Item extent queries
    // ------------------------------------------------------------------------

    /// Absolute file offset of the `meta` box header.
    #[inline]
    pub fn meta_file_offset(&self) -> u64 {
        self.meta_file_offset
    }

    /// Byte range `(start, end)` of the `idat` box payload within the
    /// `meta_payload` slice passed to [`Self::parse`], if an `idat` box was
    /// present.
    ///
    /// Combine with the `meta` box's [`BoxHeader::payload_offset`] to obtain
    /// the absolute file offset of the `idat` payload without retaining a copy
    /// of `meta_payload` or `idat`.
    #[inline]
    pub fn idat_range_in_meta(&self) -> Option<(usize, usize)> {
        self.idat_range_in_meta
    }

    /// Major brand from the `ftyp` box (e.g. `b"avif"` or `b"avis"`).
    #[inline]
    pub fn major_brand(&self) -> &[u8; 4] {
        &self.major_brand
    }

    /// Compatible brands from the `ftyp` box.
    #[inline]
    pub fn compatible_brands(&self) -> &[[u8; 4]] {
        &self.compatible_brands
    }

    /// Extents of the primary item (coded AV1 bitstream for single-image AVIF,
    /// or `ImageGrid` descriptor for grid AVIF).
    #[inline]
    pub fn primary_extents(&self) -> &ItemLocation {
        &self.primary
    }

    /// Extents of the alpha auxiliary item, if present.
    #[inline]
    pub fn alpha_extents(&self) -> Option<&ItemLocation> {
        self.alpha.as_ref()
    }

    /// `true` if a primary-linked alpha auxiliary item exists.
    #[inline]
    pub fn has_alpha(&self) -> bool {
        self.alpha.is_some()
    }

    /// `true` if ANY item in `meta` carries an alpha `auxC` property (including
    /// per-tile or alpha-grid items).
    #[inline]
    pub fn has_alpha_aux_items(&self) -> bool {
        self.alpha_aux_present
    }

    /// Extents of the `grid` descriptor item when [`Self::is_grid`] is `true`.
    #[inline]
    pub fn grid_descriptor_extents(&self) -> Option<&ItemLocation> {
        self.is_grid.then_some(&self.primary)
    }

    /// Extents of the EXIF metadata item (`cdsc` -> `Exif`), if present.
    #[inline]
    pub fn exif_extents(&self) -> Option<&ItemLocation> {
        self.exif_item.as_ref()
    }

    /// Extents of the XMP metadata item (`cdsc` -> `mime` RDF/XML), if present.
    #[inline]
    pub fn xmp_extents(&self) -> Option<&ItemLocation> {
        self.xmp_item.as_ref()
    }

    /// Extents of the `tmap` (ToneMapImage) metadata item, if a gain map exists.
    #[inline]
    pub fn gain_map_tmap_extents(&self) -> Option<&ItemLocation> {
        self.tmap_item.as_ref()
    }

    /// Extents of the gain-map AV1 image item, if a gain map exists.
    #[inline]
    pub fn gain_map_extents(&self) -> Option<&ItemLocation> {
        self.gain_map.as_ref()
    }

    /// Parsed ISO 21496-1 gain-map metadata, once available (from inline `idat`
    /// or [`Self::parse_gain_map_metadata`]).
    #[inline]
    pub fn gain_map_metadata(&self) -> Option<&GainMapMetadata> {
        self.gain_map_metadata.as_ref()
    }

    /// Color information for the gain map's alternate rendition (`tmap` `colr`).
    #[inline]
    pub fn gain_map_color_info(&self) -> Option<&ColorInformation> {
        self.gain_map_color_info.as_ref()
    }

    /// `true` if a `tmap` gain map linked to the primary item exists.
    #[inline]
    pub fn has_gain_map(&self) -> bool {
        self.gain_map.is_some()
    }

    /// Extents of the depth auxiliary AV1 item, if present.
    #[inline]
    pub fn depth_extents(&self) -> Option<&ItemLocation> {
        self.depth_item.as_ref()
    }

    /// `true` if a depth auxiliary item exists.
    #[inline]
    pub fn has_depth_map(&self) -> bool {
        self.depth_item.is_some()
    }

    /// Declared `(width, height)` of the depth auxiliary item (`(0, 0)` if absent).
    #[inline]
    pub fn depth_dimensions(&self) -> (u32, u32) {
        (self.depth_width, self.depth_height)
    }

    /// `av1C` codec config of the depth auxiliary item, if present.
    #[inline]
    pub fn depth_av1_config(&self) -> Option<&AV1Config> {
        self.depth_av1_config.as_ref()
    }

    /// `colr` property of the depth auxiliary item, if present.
    #[inline]
    pub fn depth_color_info(&self) -> Option<&ColorInformation> {
        self.depth_color_info.as_ref()
    }

    // ------------------------------------------------------------------------
    // Grid queries
    // ------------------------------------------------------------------------

    /// `true` if the primary item is a derived `grid` image.
    #[inline]
    pub fn is_grid(&self) -> bool {
        self.is_grid
    }

    /// Resolved grid configuration, if this is a grid image and layout has been
    /// determined (via `ImageGrid` property, inline `idat`, or [`Self::resolve_grid`]).
    #[inline]
    pub fn grid_config(&self) -> Option<&GridConfig> {
        self.grid_config.as_ref()
    }

    /// Number of color tiles referenced by the primary `grid` item (`0` if not a grid).
    #[inline]
    pub fn grid_tile_count(&self) -> usize {
        self.tiles.len()
    }

    /// Extents of color grid tile `index` (row-major).
    #[inline]
    pub fn tile_extents(&self, index: usize) -> Option<&ItemLocation> {
        self.tiles.get(index)
    }

    /// Extents of alpha grid tile `index` (row-major), when the container has an
    /// alpha grid or per-tile alpha items.
    #[inline]
    pub fn alpha_tile_extents(&self, index: usize) -> Option<&ItemLocation> {
        self.alpha_tiles.get(index)
    }

    // ------------------------------------------------------------------------
    // Container property queries
    // ------------------------------------------------------------------------

    /// Primary item's `ispe` spatial extents, if declared.
    #[inline]
    pub fn spatial_extents(&self) -> Option<&ImageSpatialExtents> {
        self.spatial_extents.as_ref()
    }

    /// Primary item's `av1C` codec configuration, if present.
    #[inline]
    pub fn av1_config(&self) -> Option<&AV1Config> {
        self.av1_config.as_ref()
    }

    /// First grid tile's `av1C` codec configuration (for grid images, where
    /// `av1C` is attached to tile items rather than the derived `grid` item).
    #[inline]
    pub fn tile_av1_config(&self) -> Option<&AV1Config> {
        self.first_tile_av1_config.as_ref()
    }

    /// First grid tile's `ispe` spatial extents, if declared.
    #[inline]
    pub fn tile_spatial_extents(&self) -> Option<&ImageSpatialExtents> {
        self.first_tile_spatial_extents.as_ref()
    }

    /// Preferred color property for the primary item (ICC when both ICC and nclx
    /// are present).
    #[inline]
    pub fn color_info(&self) -> Option<&ColorInformation> {
        self.color_info.as_ref()
    }

    /// Primary item's `nclx` color property, independently of ICC.
    #[inline]
    pub fn nclx_color_info(&self) -> Option<&ColorInformation> {
        self.nclx_color_info.as_ref()
    }

    /// Primary item's `irot` rotation property, if present.
    #[inline]
    pub fn rotation(&self) -> Option<&ImageRotation> {
        self.rotation.as_ref()
    }

    /// Primary item's `imir` mirror property, if present.
    #[inline]
    pub fn mirror(&self) -> Option<&ImageMirror> {
        self.mirror.as_ref()
    }

    /// Primary item's `clap` clean aperture property, if present.
    #[inline]
    pub fn clean_aperture(&self) -> Option<&CleanAperture> {
        self.clean_aperture.as_ref()
    }

    /// Primary item's `pasp` pixel aspect ratio property, if present.
    #[inline]
    pub fn pixel_aspect_ratio(&self) -> Option<&PixelAspectRatio> {
        self.pixel_aspect_ratio.as_ref()
    }

    /// Primary item's `clli` content light level property, if present.
    #[inline]
    pub fn content_light_level(&self) -> Option<&ContentLightLevel> {
        self.content_light_level.as_ref()
    }

    /// Primary item's `mdcv` mastering display colour volume property, if present.
    #[inline]
    pub fn mastering_display(&self) -> Option<&MasteringDisplayColourVolume> {
        self.mastering_display.as_ref()
    }

    /// Primary item's `cclv` content colour volume property, if present.
    #[inline]
    pub fn content_colour_volume(&self) -> Option<&ContentColourVolume> {
        self.content_colour_volume.as_ref()
    }

    /// Primary item's `amve` ambient viewing environment property, if present.
    #[inline]
    pub fn ambient_viewing(&self) -> Option<&AmbientViewingEnvironment> {
        self.ambient_viewing.as_ref()
    }

    /// Primary item's `a1op` operating point selector property, if present.
    #[inline]
    pub fn operating_point(&self) -> Option<&OperatingPointSelector> {
        self.operating_point.as_ref()
    }

    /// Primary item's `lsel` layer selector property, if present.
    #[inline]
    pub fn layer_selector(&self) -> Option<&LayerSelector> {
        self.layer_selector.as_ref()
    }

    /// Primary item's `a1lx` layered image indexing property, if present.
    #[inline]
    pub fn layered_image_indexing(&self) -> Option<&AV1LayeredImageIndexing> {
        self.layered_image_indexing.as_ref()
    }

    /// Operating point selector (`a1op`) for grid tile `index`, if present.
    #[inline]
    pub fn tile_operating_point(&self, index: usize) -> Option<&OperatingPointSelector> {
        self.tile_layerings.get(index)?.operating_point.as_ref()
    }

    /// Layer selector (`lsel`) for grid tile `index`, if present.
    #[inline]
    pub fn tile_layer_selector(&self, index: usize) -> Option<&LayerSelector> {
        self.tile_layerings.get(index)?.layer_selector.as_ref()
    }

    /// AV1 layered image indexing (`a1lx`) for grid tile `index`, if present.
    #[inline]
    pub fn tile_layered_image_indexing(&self, index: usize) -> Option<&AV1LayeredImageIndexing> {
        self.tile_layerings
            .get(index)?
            .layered_image_indexing
            .as_ref()
    }

    /// Earlier `iden` transform steps preceding [`Self::clean_aperture`] /
    /// [`Self::rotation`] / [`Self::mirror`].
    #[inline]
    pub fn pre_transforms(&self) -> &[ItemTransform] {
        &self.pre_transforms
    }

    /// `true` if the primary item is (or unwraps to) an `iovl` overlay item.
    #[inline]
    pub fn is_overlay(&self) -> bool {
        self.is_overlay
    }

    /// Extents of the `iovl` descriptor payload when [`Self::is_overlay`] is `true`.
    #[inline]
    pub fn overlay_descriptor_extents(&self) -> Option<&ItemLocation> {
        self.is_overlay.then_some(&self.primary)
    }

    /// Resolved `iovl` overlay configuration, once resolved (via inline `idat`
    /// or [`Self::resolve_overlay`]).
    #[inline]
    pub fn overlay_config(&self) -> Option<&ImageOverlay> {
        self.overlay_config.as_ref()
    }

    /// Number of composited input layers in an `iovl` overlay (`0` otherwise).
    #[inline]
    pub fn overlay_layer_count(&self) -> usize {
        self.overlay_layers.len()
    }

    /// Access `iovl` layer `index` metadata and item locations.
    #[inline]
    pub fn overlay_layer(&self, index: usize) -> Option<&SparseOverlayLayer> {
        self.overlay_layers.get(index)
    }

    /// Mutable access to `iovl` layer `index` (for [`SparseOverlayLayer::resolve_grid`]).
    #[inline]
    pub fn overlay_layer_mut(&mut self, index: usize) -> Option<&mut SparseOverlayLayer> {
        self.overlay_layers.get_mut(index)
    }

    /// Whether the primary item is premultiplied by its alpha item (`prem`).
    #[inline]
    pub fn premultiplied_alpha(&self) -> bool {
        self.premultiplied_alpha
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Unstoppable;

    #[test]
    fn box_header_normal_extended_eof_and_errors() {
        // 8-byte standard box
        let mut buf = [0u8; 16];
        buf[0..4].copy_from_slice(&32u32.to_be_bytes());
        buf[4..8].copy_from_slice(b"ftyp");
        let h = parse_box_header(&buf[..8], 0, Some(100)).unwrap();
        assert_eq!(h.fourcc(), *b"ftyp");
        assert_eq!(h.offset(), 0);
        assert_eq!(h.size(), 32);
        assert_eq!(h.header_size(), 8);
        assert!(!h.is_eof_sized());
        assert_eq!(h.payload_offset(), 8);
        assert_eq!(h.checked_payload_offset(), Some(8));
        assert_eq!(h.payload_len(None), Some(24));
        assert_eq!(h.end_offset(), Some(32));

        // 16-byte extended size (size == 1)
        buf[0..4].copy_from_slice(&1u32.to_be_bytes());
        buf[4..8].copy_from_slice(b"mdat");
        buf[8..16].copy_from_slice(&4096u64.to_be_bytes());
        assert!(parse_box_header(&buf[..8], 32, None).is_err());
        let h = parse_box_header(&buf, 32, Some(5000)).unwrap();
        assert_eq!(h.fourcc(), *b"mdat");
        assert_eq!(h.offset(), 32);
        assert_eq!(h.size(), 4096);
        assert_eq!(h.header_size(), 16);
        assert!(!h.is_eof_sized());
        assert_eq!(h.payload_offset(), 48);
        assert_eq!(h.payload_len(None), Some(4080));
        assert_eq!(h.end_offset(), Some(4128));

        // size == 0 (EOF-sized) without total_len
        buf[0..4].copy_from_slice(&0u32.to_be_bytes());
        buf[4..8].copy_from_slice(b"mdat");
        let h = parse_box_header(&buf[..8], 100, None).unwrap();
        assert!(h.is_eof_sized());
        assert_eq!(h.size(), 0);
        assert_eq!(h.payload_offset(), 108);
        assert_eq!(h.payload_len(None), None);
        assert_eq!(h.payload_len(Some(250)), Some(142));
        assert_eq!(h.end_offset(), None);

        // size == 0 with total_len
        let h = parse_box_header(&buf[..8], 100, Some(250)).unwrap();
        assert!(h.is_eof_sized());
        assert_eq!(h.size(), 150);
        assert_eq!(h.payload_len(None), Some(142));
        assert_eq!(h.end_offset(), Some(250));

        // Reject size < header_size
        buf[0..4].copy_from_slice(&7u32.to_be_bytes());
        assert!(parse_box_header(&buf[..8], 0, None).is_err());
        buf[0..4].copy_from_slice(&1u32.to_be_bytes());
        buf[8..16].copy_from_slice(&15u64.to_be_bytes());
        assert!(parse_box_header(&buf, 0, None).is_err());

        // Reject overflow
        buf[0..4].copy_from_slice(&32u32.to_be_bytes());
        assert!(parse_box_header(&buf[..8], u64::MAX - 8, None).is_err());

        // Reject truncation past total_len
        buf[0..4].copy_from_slice(&64u32.to_be_bytes());
        assert!(parse_box_header(&buf[..8], 0, Some(50)).is_err());

        // Short header
        assert!(parse_box_header(&buf[..4], 0, None).is_err());
    }

    fn scan_boxes(data: &[u8]) -> std::vec::Vec<BoxHeader> {
        let mut out = std::vec::Vec::new();
        let mut off = 0u64;
        let total = data.len() as u64;
        while off < total {
            let slice = &data[off as usize..];
            let hdr_slice = &slice[..slice.len().min(16)];
            let h = parse_box_header(hdr_slice, off, Some(total)).unwrap();
            let next = h.end_offset().unwrap();
            out.push(h);
            off = next;
        }
        out
    }

    fn read_location(data: &[u8], loc: &ItemLocation, idat_file_offset: Option<u64>) -> std::vec::Vec<u8> {
        let mut out = std::vec::Vec::new();
        for ext in loc.extents() {
            match ext {
                ExtentSource::FileRange { offset, len } => {
                    let s = *offset as usize;
                    out.extend_from_slice(&data[s..s + *len as usize]);
                }
                ExtentSource::FileRangeToEnd { offset } => {
                    out.extend_from_slice(&data[*offset as usize..]);
                }
                ExtentSource::FileRangeToEndSlice {
                    offset, max_len, ..
                } => {
                    let s = *offset as usize;
                    match max_len {
                        Some(len) => out.extend_from_slice(&data[s..s + *len as usize]),
                        None => out.extend_from_slice(&data[s..]),
                    }
                }
                ExtentSource::IdatRange { offset, len } => {
                    let base = idat_file_offset.expect("idat_file_offset required for IdatRange");
                    let s = (base + *offset) as usize;
                    out.extend_from_slice(&data[s..s + *len as usize]);
                }
            }
        }
        out
    }

    #[test]
    fn sparse_matches_avif_parser_on_single_gainmap_and_grid() {
        for rel in [
            "tests/hdr-clli-mdcv.avif",
            "tests/kodim-extents.avif",
            "tests/gainmap/seine_sdr_gainmap_srgb.avif",
            "tests/gainmap/color_grid_gainmap_different_grid.avif",
            "tests/colors-animated-8bpc-alpha-exif-xmp.avif",
            "tests/colors-animated-8bpc-depth-exif-xmp.avif",
        ] {
            let path = format!("{}/{rel}", env!("CARGO_MANIFEST_DIR"));
            let data = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
            let full = crate::AvifParser::from_bytes(&data).unwrap();
            let boxes = scan_boxes(&data);
            let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
            let meta_box = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
            let ftyp_payload = &data[ftyp.payload_offset() as usize..ftyp.end_offset().unwrap() as usize];
            let meta_payload = &data[meta_box.payload_offset() as usize..meta_box.end_offset().unwrap() as usize];

            let mut sparse = SparseAvifMeta::parse(
                ftyp_payload,
                meta_payload,
                meta_box.offset(),
                &DecodeConfig::default(),
                &Unstoppable,
            )
            .unwrap();
            let idat_file_off = sparse
                .idat_range_in_meta()
                .map(|(s, _)| meta_box.payload_offset() + s as u64);

            assert_eq!(sparse.meta_file_offset(), meta_box.offset());
            assert_eq!(sparse.major_brand(), full.major_brand());
            assert_eq!(sparse.spatial_extents(), full.spatial_extents());
            assert_eq!(sparse.av1_config(), full.av1_config());
            assert_eq!(sparse.color_info(), full.color_info());
            assert_eq!(sparse.nclx_color_info(), full.nclx_color_info());
            assert_eq!(sparse.rotation(), full.rotation());
            assert_eq!(sparse.mirror(), full.mirror());
            assert_eq!(sparse.clean_aperture(), full.clean_aperture());
            assert_eq!(sparse.pixel_aspect_ratio(), full.pixel_aspect_ratio());
            assert_eq!(sparse.content_light_level(), full.content_light_level());
            assert_eq!(sparse.mastering_display(), full.mastering_display());
            assert_eq!(sparse.premultiplied_alpha(), full.premultiplied_alpha());
            assert_eq!(sparse.has_alpha_aux_items(), full.has_alpha_aux_items());
            assert_eq!(sparse.has_depth_map(), full.has_depth_map());

            if sparse.is_grid() {
                let grid_loc = sparse.grid_descriptor_extents().unwrap().clone();
                let grid_bytes = read_location(&data, &grid_loc, idat_file_off);
                let grid_cfg = sparse.resolve_grid(&grid_bytes).unwrap();
                assert_eq!(Some(&grid_cfg), full.grid_config());
                assert_eq!(sparse.grid_tile_count(), full.grid_tile_count());
                for i in 0..sparse.grid_tile_count() {
                    let sparse_tile =
                        read_location(&data, sparse.tile_extents(i).unwrap(), idat_file_off);
                    let full_tile = full.tile_data(i).unwrap();
                    assert_eq!(sparse_tile.as_slice(), full_tile.as_ref(), "{rel} tile {i}");
                }
            } else {
                let sparse_primary =
                    read_location(&data, sparse.primary_extents(), idat_file_off);
                let full_primary = full.primary_data().unwrap();
                assert_eq!(sparse_primary.as_slice(), full_primary.as_ref(), "{rel} primary");
            }

            if let Some(alpha_loc) = sparse.alpha_extents() {
                let sparse_alpha = read_location(&data, alpha_loc, idat_file_off);
                let full_alpha = full.alpha_data().unwrap().unwrap();
                assert_eq!(sparse_alpha.as_slice(), full_alpha.as_ref(), "{rel} alpha");
            }

            if let Some(exif_loc) = sparse.exif_extents() {
                let raw = read_location(&data, exif_loc, idat_file_off);
                let sparse_exif = parse_exif_payload(&raw).unwrap();
                let full_exif = full.exif().unwrap().unwrap();
                assert_eq!(sparse_exif, full_exif.as_ref(), "{rel} exif");
            }

            if let Some(xmp_loc) = sparse.xmp_extents() {
                let sparse_xmp = read_location(&data, xmp_loc, idat_file_off);
                let full_xmp = full.xmp().unwrap().unwrap();
                assert_eq!(sparse_xmp.as_slice(), full_xmp.as_ref(), "{rel} xmp");
            }

            if let Some(tmap_loc) = sparse.gain_map_tmap_extents().cloned() {
                let tmap_bytes = read_location(&data, &tmap_loc, idat_file_off);
                let parsed = sparse.parse_gain_map_metadata(&tmap_bytes).unwrap();
                assert_eq!(Some(&parsed), full.gain_map_metadata(), "{rel} tmap");
                let gmap = read_location(&data, sparse.gain_map_extents().unwrap(), idat_file_off);
                assert_eq!(gmap.as_slice(), full.gain_map_data().unwrap().unwrap().as_ref());
            }
        }
    }

    #[test]
    fn sparse_respects_limits_and_rejects_bad_ftyp() {
        let path = format!("{}/tests/hdr-clli-mdcv.avif", env!("CARGO_MANIFEST_DIR"));
        let data = std::fs::read(&path).unwrap();
        let boxes = scan_boxes(&data);
        let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
        let meta_box = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
        let ftyp_payload = &data[ftyp.payload_offset() as usize..ftyp.end_offset().unwrap() as usize];
        let meta_payload = &data[meta_box.payload_offset() as usize..meta_box.end_offset().unwrap() as usize];

        // Peak memory limit
        let cfg = DecodeConfig::default().with_peak_memory_limit(16);
        assert!(SparseAvifMeta::parse(ftyp_payload, meta_payload, meta_box.offset(), &cfg, &Unstoppable).is_err());

        // Bad ftyp brand
        let bad_ftyp = b"isom\x00\x00\x00\x00isom";
        assert!(SparseAvifMeta::parse(bad_ftyp, meta_payload, meta_box.offset(), &DecodeConfig::default(), &Unstoppable).is_err());

        // Cancellation via Stop
        struct AlreadyStopped;
        impl Stop for AlreadyStopped {
            fn check(&self) -> core::result::Result<(), enough::StopReason> {
                Err(enough::StopReason::Cancelled)
            }
        }
        assert!(SparseAvifMeta::parse(ftyp_payload, meta_payload, meta_box.offset(), &DecodeConfig::default(), &AlreadyStopped).is_err());
    }

    /// Shift `iloc` file offsets (`construction_method == 0`) inside a `meta` box payload
    /// by signed `delta` so moving `mdat` before `meta` produces a valid `mdat`-first AVIF.
    fn shift_iloc_offsets_in_meta_payload(meta_payload: &mut [u8], delta: i64) {
        // `meta` is a FullBox: 4 bytes version+flags, followed by child boxes.
        let mut pos = 4usize;
        while pos + 8 <= meta_payload.len() {
            let size = u32::from_be_bytes(meta_payload[pos..pos + 4].try_into().unwrap()) as usize;
            let fourcc = &meta_payload[pos + 4..pos + 8];
            if fourcc == b"iloc" {
                let b = &mut meta_payload[pos + 8..pos + size];
                let version = b[0];
                let offset_size = (b[4] >> 4) as usize;
                let length_size = (b[4] & 0x0f) as usize;
                let base_offset_size = (b[5] >> 4) as usize;
                let index_size = if version == 1 || version == 2 {
                    (b[5] & 0x0f) as usize
                } else {
                    0
                };
                let (item_count, mut p) = if version < 2 {
                    (u16::from_be_bytes([b[6], b[7]]) as usize, 8usize)
                } else {
                    (u32::from_be_bytes([b[6], b[7], b[8], b[9]]) as usize, 10usize)
                };
                for _ in 0..item_count {
                    p += if version < 2 { 2 } else { 4 }; // item_ID
                    let cm = if version == 1 || version == 2 {
                        let v = u16::from_be_bytes([b[p], b[p + 1]]) & 0x0f;
                        p += 2;
                        v
                    } else {
                        0
                    };
                    p += 2; // data_reference_index
                    let base_pos = p;
                    p += base_offset_size;
                    let extent_count = u16::from_be_bytes([b[p], b[p + 1]]) as usize;
                    p += 2;
                    if cm == 0 && base_offset_size > 0 {
                        let old = read_be_uint(&b[base_pos..base_pos + base_offset_size]);
                        let new = (old as i64 + delta) as u64;
                        write_be_uint(&mut b[base_pos..base_pos + base_offset_size], new);
                        for _ in 0..extent_count {
                            p += index_size + offset_size + length_size;
                        }
                    } else {
                        for _ in 0..extent_count {
                            p += index_size;
                            if cm == 0 && offset_size > 0 {
                                let old = read_be_uint(&b[p..p + offset_size]);
                                let new = (old as i64 + delta) as u64;
                                write_be_uint(&mut b[p..p + offset_size], new);
                            }
                            p += offset_size + length_size;
                        }
                    }
                }
                return;
            }
            pos += size;
        }
        panic!("iloc box not found in meta");
    }

    fn read_be_uint(slice: &[u8]) -> u64 {
        slice.iter().fold(0u64, |acc, &byte| (acc << 8) | u64::from(byte))
    }

    fn write_be_uint(slice: &mut [u8], mut val: u64) {
        for byte in slice.iter_mut().rev() {
            *byte = (val & 0xff) as u8;
            val >>= 8;
        }
    }

    #[test]
    fn sparse_mdat_first_layout_matches_avif_parser() {
        let path = format!("{}/tests/hdr-clli-mdcv.avif", env!("CARGO_MANIFEST_DIR"));
        let orig = std::fs::read(&path).unwrap();
        let boxes = scan_boxes(&orig);
        let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
        let meta_box = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
        let mdat = boxes.iter().find(|b| b.fourcc() == *b"mdat").unwrap();
        assert!(meta_box.offset() < mdat.offset());

        // Rearrange as [ftyp][mdat][meta], shifting iloc offsets by -(meta.size).
        let meta_size = meta_box.size() as i64;
        let mut new_meta_box = orig[meta_box.offset() as usize..meta_box.end_offset().unwrap() as usize].to_vec();
        shift_iloc_offsets_in_meta_payload(&mut new_meta_box[meta_box.header_size() as usize..], -meta_size);

        let mut rearranged = std::vec::Vec::new();
        rearranged.extend_from_slice(&orig[ftyp.offset() as usize..ftyp.end_offset().unwrap() as usize]);
        rearranged.extend_from_slice(&orig[mdat.offset() as usize..mdat.end_offset().unwrap() as usize]);
        let new_meta_offset = rearranged.len() as u64;
        rearranged.extend_from_slice(&new_meta_box);

        let full = crate::AvifParser::from_bytes(&rearranged).unwrap();
        let new_boxes = scan_boxes(&rearranged);
        assert_eq!(new_boxes[0].fourcc(), *b"ftyp");
        assert_eq!(new_boxes[1].fourcc(), *b"mdat");
        assert_eq!(new_boxes[2].fourcc(), *b"meta");

        let sparse = SparseAvifMeta::parse(
            &rearranged[new_boxes[0].payload_offset() as usize..new_boxes[0].end_offset().unwrap() as usize],
            &rearranged[new_boxes[2].payload_offset() as usize..new_boxes[2].end_offset().unwrap() as usize],
            new_meta_offset,
            &DecodeConfig::default(),
            &Unstoppable,
        )
        .unwrap();

        assert_eq!(sparse.meta_file_offset(), new_meta_offset);
        assert_eq!(read_location(&rearranged, sparse.primary_extents(), None), full.primary_data().unwrap().as_ref());
    }

    #[test]
    fn sparse_idat_inline_and_grid_limits() {
        // Test 1: build an `idat`-inline AVIF from `hdr-clli-mdcv.avif` by embedding
        // its primary payload in `meta/idat` with `iloc` construction_method = 1.
        let path = format!("{}/tests/hdr-clli-mdcv.avif", env!("CARGO_MANIFEST_DIR"));
        let orig = std::fs::read(&path).unwrap();
        let orig_full = crate::AvifParser::from_bytes(&orig).unwrap();
        let primary_bytes = orig_full.primary_data().unwrap().into_owned();
        let boxes = scan_boxes(&orig);
        let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
        let meta_box = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
        let meta_payload = &orig[meta_box.payload_offset() as usize..meta_box.end_offset().unwrap() as usize];

        // Rebuild meta children replacing `iloc` with v1 construction_method=1 and adding `idat`.
        let mut new_meta_payload = std::vec::Vec::new();
        new_meta_payload.extend_from_slice(&meta_payload[..4]); // FullBox header
        let mut pos = 4usize;
        while pos + 8 <= meta_payload.len() {
            let size = u32::from_be_bytes(meta_payload[pos..pos + 4].try_into().unwrap()) as usize;
            let fourcc = &meta_payload[pos + 4..pos + 8];
            if fourcc == b"iloc" {
                // iloc v1: offset_size=4, length_size=4, base_offset_size=0, index_size=0, 1 item (id=1, cm=1)
                let mut iloc = std::vec::Vec::new();
                iloc.extend_from_slice(&[1, 0, 0, 0]); // version=1, flags=0
                iloc.extend_from_slice(&[0x44, 0x00]); // offset=4, length=4, base=0, index=0
                iloc.extend_from_slice(&1u16.to_be_bytes()); // item_count = 1
                iloc.extend_from_slice(&1u16.to_be_bytes()); // item_ID = 1
                iloc.extend_from_slice(&1u16.to_be_bytes()); // construction_method = 1 (idat)
                iloc.extend_from_slice(&0u16.to_be_bytes()); // data_reference_index = 0
                iloc.extend_from_slice(&1u16.to_be_bytes()); // extent_count = 1
                iloc.extend_from_slice(&0u32.to_be_bytes()); // extent_offset = 0
                iloc.extend_from_slice(&(primary_bytes.len() as u32).to_be_bytes());
                let box_len = (8 + iloc.len()) as u32;
                new_meta_payload.extend_from_slice(&box_len.to_be_bytes());
                new_meta_payload.extend_from_slice(b"iloc");
                new_meta_payload.extend_from_slice(&iloc);
            } else {
                new_meta_payload.extend_from_slice(&meta_payload[pos..pos + size]);
            }
            pos += size;
        }
        // Append `idat` child box.
        let idat_len = (8 + primary_bytes.len()) as u32;
        new_meta_payload.extend_from_slice(&idat_len.to_be_bytes());
        new_meta_payload.extend_from_slice(b"idat");
        new_meta_payload.extend_from_slice(&primary_bytes);

        let mut idat_avif = std::vec::Vec::new();
        idat_avif.extend_from_slice(&orig[ftyp.offset() as usize..ftyp.end_offset().unwrap() as usize]);
        let meta_offset = idat_avif.len() as u64;
        let new_meta_total = (8 + new_meta_payload.len()) as u32;
        idat_avif.extend_from_slice(&new_meta_total.to_be_bytes());
        idat_avif.extend_from_slice(b"meta");
        idat_avif.extend_from_slice(&new_meta_payload);

        let full = crate::AvifParser::from_bytes(&idat_avif).unwrap();
        let sparse = SparseAvifMeta::parse(
            &orig[ftyp.payload_offset() as usize..ftyp.end_offset().unwrap() as usize],
            &new_meta_payload,
            meta_offset,
            &DecodeConfig::default(),
            &Unstoppable,
        )
        .unwrap();
        assert!(sparse.primary_extents().has_idat_extents());
        let (idat_start, idat_end) = sparse.idat_range_in_meta().expect("idat range");
        assert_eq!(&new_meta_payload[idat_start..idat_end], primary_bytes.as_slice());
        assert_eq!(
            sparse.primary_extents().extents(),
            &[ExtentSource::IdatRange {
                offset: 0,
                len: primary_bytes.len() as u64
            }]
        );
        let idat_file_off = meta_offset + 8 + idat_start as u64;
        assert_eq!(
            read_location(&idat_avif, sparse.primary_extents(), Some(idat_file_off)),
            full.primary_data().unwrap().as_ref()
        );

        // Test 2: resolve_grid error & limit checks on a real grid fixture.
        let grid_path = format!(
            "{}/tests/gainmap/color_grid_gainmap_different_grid.avif",
            env!("CARGO_MANIFEST_DIR")
        );
        let grid_data = std::fs::read(&grid_path).unwrap();
        let gboxes = scan_boxes(&grid_data);
        let gftyp = gboxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
        let gmeta = gboxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
        let gftyp_p = &grid_data[gftyp.payload_offset() as usize..gftyp.end_offset().unwrap() as usize];
        let gmeta_p = &grid_data[gmeta.payload_offset() as usize..gmeta.end_offset().unwrap() as usize];

        // Exceeds max_grid_tiles=1 eagerly at SparseAvifMeta::parse time
        assert!(
            SparseAvifMeta::parse(
                gftyp_p,
                gmeta_p,
                gmeta.offset(),
                &DecodeConfig::default().with_max_grid_tiles(1),
                &Unstoppable,
            )
            .is_err()
        );

        let mut gsparse = SparseAvifMeta::parse(
            gftyp_p,
            gmeta_p,
            gmeta.offset(),
            &DecodeConfig::default().with_total_megapixels_limit(1),
            &Unstoppable,
        )
        .unwrap();
        let tile_count = gsparse.grid_tile_count();
        assert!(tile_count >= 2);
        // Truncated descriptor
        assert!(gsparse.resolve_grid(&[0, 0, 1]).is_err());
        // Mismatched row*col vs tile count
        assert!(gsparse.resolve_grid(&[0, 0, 0, 0, 0, 64, 0, 64]).is_err());
        // Valid tile count (1 x tile_count) but huge 32-bit output dims exceeding 1 MP limit
        let mut huge_desc = std::vec![0, 1, 0, (tile_count - 1) as u8];
        huge_desc.extend_from_slice(&4096u32.to_be_bytes());
        huge_desc.extend_from_slice(&4096u32.to_be_bytes());
        assert!(gsparse.resolve_grid(&huge_desc).is_err());
    }

    #[test]
    fn sparse_grid_shares_multi_extent_tile_locations_via_arc() {
        // Build a synthetic meta box with 1 grid item (id=1) referencing 256 placements
        // of ONE shared 1,000-extent tile item (id=2). Sparse parsing must share a single
        // Arc<[ExtentSource]> across all 256 placements instead of cloning 256 Vecs.
        let mut meta_children = std::vec::Vec::new();
        let push_box = |dst: &mut std::vec::Vec<u8>, fourcc: &[u8; 4], body: &[u8]| {
            let len = (8 + body.len()) as u32;
            dst.extend_from_slice(&len.to_be_bytes());
            dst.extend_from_slice(fourcc);
            dst.extend_from_slice(body);
        };
        let push_fullbox = |dst: &mut std::vec::Vec<u8>, fourcc: &[u8; 4], ver: u8, body: &[u8]| {
            let mut full = std::vec![ver, 0, 0, 0];
            full.extend_from_slice(body);
            push_box(dst, fourcc, &full);
        };

        push_fullbox(&mut meta_children, b"hdlr", 0, &[0, 0, 0, 0, b'p', b'i', b'c', b't', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        push_fullbox(&mut meta_children, b"pitm", 0, &1u16.to_be_bytes());

        // iinf: 2 items (1=grid, 2=av01)
        let mut infe1 = std::vec::Vec::new();
        infe1.extend_from_slice(&1u16.to_be_bytes());
        infe1.extend_from_slice(&0u16.to_be_bytes());
        infe1.extend_from_slice(b"grid");
        infe1.push(0);
        let mut infe2 = std::vec::Vec::new();
        infe2.extend_from_slice(&2u16.to_be_bytes());
        infe2.extend_from_slice(&0u16.to_be_bytes());
        infe2.extend_from_slice(b"av01");
        infe2.push(0);
        let mut iinf_body = std::vec::Vec::new();
        iinf_body.extend_from_slice(&2u16.to_be_bytes());
        push_fullbox(&mut iinf_body, b"infe", 2, &infe1);
        push_fullbox(&mut iinf_body, b"infe", 2, &infe2);
        push_fullbox(&mut meta_children, b"iinf", 0, &iinf_body);

        // iref: dimg from 1 -> 2 repeated 256 times
        let mut dimg_body = std::vec::Vec::new();
        dimg_body.extend_from_slice(&1u16.to_be_bytes());
        dimg_body.extend_from_slice(&256u16.to_be_bytes());
        for _ in 0..256 {
            dimg_body.extend_from_slice(&2u16.to_be_bytes());
        }
        let mut iref_body = std::vec::Vec::new();
        push_box(&mut iref_body, b"dimg", &dimg_body);
        push_fullbox(&mut meta_children, b"iref", 0, &iref_body);

        // iloc v1: item 1 (cm=1 idat 0..8), item 2 (cm=0, 1000 extents)
        let mut iloc_body = std::vec::Vec::new();
        iloc_body.extend_from_slice(&[0x44, 0x00]);
        iloc_body.extend_from_slice(&2u16.to_be_bytes());
        // item 1
        iloc_body.extend_from_slice(&1u16.to_be_bytes());
        iloc_body.extend_from_slice(&1u16.to_be_bytes());
        iloc_body.extend_from_slice(&0u16.to_be_bytes());
        iloc_body.extend_from_slice(&1u16.to_be_bytes());
        iloc_body.extend_from_slice(&0u32.to_be_bytes());
        iloc_body.extend_from_slice(&8u32.to_be_bytes());
        // item 2
        iloc_body.extend_from_slice(&2u16.to_be_bytes());
        iloc_body.extend_from_slice(&0u16.to_be_bytes());
        iloc_body.extend_from_slice(&0u16.to_be_bytes());
        iloc_body.extend_from_slice(&1000u16.to_be_bytes());
        for i in 0..1000u32 {
            iloc_body.extend_from_slice(&(1000 + i * 4).to_be_bytes());
            iloc_body.extend_from_slice(&4u32.to_be_bytes());
        }
        push_fullbox(&mut meta_children, b"iloc", 1, &iloc_body);

        // iprp minimal
        let mut ipco_body = std::vec::Vec::new();
        let mut ispe_body = std::vec::Vec::new();
        ispe_body.extend_from_slice(&64u32.to_be_bytes());
        ispe_body.extend_from_slice(&64u32.to_be_bytes());
        push_fullbox(&mut ipco_body, b"ispe", 0, &ispe_body);
        let mut ipma_body = std::vec::Vec::new();
        ipma_body.extend_from_slice(&1u32.to_be_bytes());
        ipma_body.extend_from_slice(&1u16.to_be_bytes());
        ipma_body.push(1);
        ipma_body.push(1);
        let mut iprp_body = std::vec::Vec::new();
        push_box(&mut iprp_body, b"ipco", &ipco_body);
        push_fullbox(&mut iprp_body, b"ipma", 0, &ipma_body);
        push_box(&mut meta_children, b"iprp", &iprp_body);

        // idat: 16x16 grid -> 64x64 (version=0, flags=0, rows-1=15, cols-1=15, w=64, h=64)
        push_box(&mut meta_children, b"idat", &[0, 0, 15, 15, 0, 64, 0, 64]);

        let mut meta_payload = std::vec![0, 0, 0, 0];
        meta_payload.extend_from_slice(&meta_children);

        let ftyp_payload = b"avif\x00\x00\x00\x00avifmif1miaf";
        let sparse = SparseAvifMeta::parse(
            ftyp_payload,
            &meta_payload,
            32,
            &DecodeConfig::default(),
            &Unstoppable,
        )
        .unwrap();
        assert_eq!(sparse.grid_tile_count(), 256);
        let t0 = sparse.tile_extents(0).unwrap();
        assert_eq!(t0.extents().len(), 1000);
        for idx in 1..256 {
            let ti = sparse.tile_extents(idx).unwrap();
            assert!(
                std::ptr::eq(t0.extents().as_ptr(), ti.extents().as_ptr()),
                "tile {idx} must share the exact same Arc<[ExtentSource]> allocation as tile 0"
            );
        }
    }
}
