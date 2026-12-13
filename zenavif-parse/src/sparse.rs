//! Additive sparse / sans-I/O ISOBMFF box header scanner and `meta` index.
//!
//! Enables random-access and range-requesting AVIF decoders to walk top-level
//! box headers (8 or 16 bytes each), skip `mdat` payloads, parse only `ftyp` +
//! `meta`, and resolve byte ranges (or inline `idat` bytes) for individual items
//! and grid tiles without buffering the entire file.

#![forbid(unsafe_code)]

use crate::boxes::{BoxType, FourCC};
use crate::{
    AV1Config, AV1LayeredImageIndexing, AmbientViewingEnvironment, AvifInternalMeta, AvifParser,
    BMFFBox, BoxRead, CleanAperture, ColorInformation, ConstructionMethod, ContentColourVolume,
    ContentLightLevel, DecodeConfig, Error, ExtentRange, GainMapMetadata, GridConfig, ImageMirror,
    ImageRotation, ImageSpatialExtents, ItemExtents, ItemProperty, LayerSelector,
    MasteringDisplayColourVolume, OffsetReader, OperatingPointSelector, ParseOptions,
    PixelAspectRatio, RawBoxHeader, ResourceTracker, Result, Stop, TryVec, check_parser_state,
    is_depth_auxiliary_urn, item_color_properties, parse_grid_descriptor, parse_tone_map_image,
    read_avif_meta_sparse, read_ftyp, ToU64 as _,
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
    extents: std::vec::Vec<ExtentSource>,
}

impl ItemLocation {
    /// Slice of extents in order.
    #[inline]
    pub fn extents(&self) -> &[ExtentSource] {
        &self.extents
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
        for ext in &self.extents {
            let len = match ext {
                ExtentSource::FileRange { len, .. } | ExtentSource::IdatRange { len, .. } => *len,
                ExtentSource::FileRangeToEnd { .. } => return None,
            };
            total = total.checked_add(len)?;
        }
        Some(total)
    }
}

/// Crate-internal extracted `meta` structure shared between [`AvifParser::build`]
/// and [`SparseAvifMeta::parse`] so container metadata logic is never duplicated.
pub(crate) struct ExtractedMeta {
    pub(crate) primary: ItemExtents,
    pub(crate) alpha: Option<ItemExtents>,
    pub(crate) alpha_aux_present: bool,
    pub(crate) premultiplied_alpha: bool,
    pub(crate) is_grid: bool,
    pub(crate) tile_ids: TryVec<u32>,
    pub(crate) tiles: TryVec<ItemExtents>,
    pub(crate) alpha_tiles: TryVec<ItemExtents>,
    pub(crate) explicit_grid_prop: Option<GridConfig>,
    pub(crate) first_tile_spatial_extents: Option<ImageSpatialExtents>,
    pub(crate) first_tile_av1_config: Option<AV1Config>,
    pub(crate) spatial_extents: Option<ImageSpatialExtents>,
    pub(crate) av1_config: Option<AV1Config>,
    pub(crate) color_info: Option<ColorInformation>,
    pub(crate) nclx_color_info: Option<ColorInformation>,
    pub(crate) rotation: Option<ImageRotation>,
    pub(crate) mirror: Option<ImageMirror>,
    pub(crate) clean_aperture: Option<CleanAperture>,
    pub(crate) pixel_aspect_ratio: Option<PixelAspectRatio>,
    pub(crate) content_light_level: Option<ContentLightLevel>,
    pub(crate) mastering_display: Option<MasteringDisplayColourVolume>,
    pub(crate) content_colour_volume: Option<ContentColourVolume>,
    pub(crate) ambient_viewing: Option<AmbientViewingEnvironment>,
    pub(crate) operating_point: Option<OperatingPointSelector>,
    pub(crate) layer_selector: Option<LayerSelector>,
    pub(crate) layered_image_indexing: Option<AV1LayeredImageIndexing>,
    pub(crate) exif_item: Option<ItemExtents>,
    pub(crate) xmp_item: Option<ItemExtents>,
    pub(crate) tmap_item: Option<ItemExtents>,
    pub(crate) gain_map: Option<ItemExtents>,
    pub(crate) gain_map_color_info: Option<ColorInformation>,
    pub(crate) depth_item: Option<ItemExtents>,
    pub(crate) depth_width: u32,
    pub(crate) depth_height: u32,
    pub(crate) depth_av1_config: Option<AV1Config>,
    pub(crate) depth_color_info: Option<ColorInformation>,
}

/// Extract all item extents and properties from an already-parsed `meta` box
/// without touching any `mdat` bytes.
pub(crate) fn extract_meta_items(
    meta: &AvifInternalMeta,
    tracker: &ResourceTracker<'_>,
) -> Result<ExtractedMeta> {
    let primary = AvifParser::get_item_extents(meta, meta.primary_item_id)?;

    // Alpha item linked to primary via `auxl`.
    let alpha_item_id = meta
        .item_references
        .iter()
        .filter(|iref| {
            iref.to_item_id == meta.primary_item_id
                && iref.from_item_id != meta.primary_item_id
                && iref.item_type == b"auxl"
        })
        .map(|iref| iref.from_item_id)
        .find(|&item_id| {
            meta.properties.iter().any(|prop| {
                prop.item_id == item_id
                    && match &prop.property {
                        ItemProperty::AuxiliaryType(urn) => {
                            urn.type_subtype().0
                                == b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha"
                        }
                        _ => false,
                    }
            })
        });

    let alpha = alpha_item_id
        .map(|id| AvifParser::get_item_extents(meta, id))
        .transpose()?;

    let premultiplied_alpha = alpha_item_id.is_some_and(|alpha_id| {
        meta.item_references.iter().any(|iref| {
            iref.from_item_id == meta.primary_item_id
                && iref.to_item_id == alpha_id
                && iref.item_type == b"prem"
        })
    });

    // Depth auxiliary item linked to primary via `auxl`.
    let depth_item_id = meta
        .item_references
        .iter()
        .filter(|iref| {
            iref.to_item_id == meta.primary_item_id
                && iref.from_item_id != meta.primary_item_id
                && iref.item_type == b"auxl"
        })
        .map(|iref| iref.from_item_id)
        .find(|&item_id| {
            if alpha_item_id == Some(item_id) {
                return false;
            }
            meta.properties.iter().any(|prop| {
                prop.item_id == item_id
                    && match &prop.property {
                        ItemProperty::AuxiliaryType(urn) => {
                            is_depth_auxiliary_urn(urn.type_subtype().0)
                        }
                        _ => false,
                    }
            })
        });

    let (depth_item, depth_width, depth_height, depth_av1_config, depth_color_info) =
        if let Some(depth_id) = depth_item_id {
            let extents = AvifParser::get_item_extents(meta, depth_id)?;
            let dims = meta.properties.iter().find_map(|p| {
                if p.item_id == depth_id {
                    match &p.property {
                        ItemProperty::ImageSpatialExtents(e) => Some((e.width, e.height)),
                        _ => None,
                    }
                } else {
                    None
                }
            });
            let (w, h) = dims.unwrap_or((0, 0));
            let av1c = meta.properties.iter().find_map(|p| {
                if p.item_id == depth_id {
                    match &p.property {
                        ItemProperty::AV1Config(c) => Some(c.clone()),
                        _ => None,
                    }
                } else {
                    None
                }
            });
            let colr = meta.properties.iter().find_map(|p| {
                if p.item_id == depth_id {
                    match &p.property {
                        ItemProperty::ColorInformation(c) => Some(c.clone()),
                        _ => None,
                    }
                } else {
                    None
                }
            });
            (Some(extents), w, h, av1c, colr)
        } else {
            (None, 0, 0, None, None)
        };

    // EXIF / XMP items linked via `cdsc` to primary.
    let mut exif_item = None;
    let mut xmp_item = None;
    for iref in meta.item_references.iter() {
        if iref.to_item_id != meta.primary_item_id || iref.item_type != b"cdsc" {
            continue;
        }
        let desc_item_id = iref.from_item_id;
        let Some(info) = meta.item_infos.iter().find(|i| i.item_id == desc_item_id) else {
            continue;
        };
        if info.item_type == b"Exif" && exif_item.is_none() {
            exif_item = Some(AvifParser::get_item_extents(meta, desc_item_id)?);
        } else if info.is_xmp && xmp_item.is_none() {
            xmp_item = Some(AvifParser::get_item_extents(meta, desc_item_id)?);
        }
    }

    // Grid item discovery.
    let is_grid = meta
        .item_infos
        .iter()
        .find(|x| x.item_id == meta.primary_item_id)
        .is_some_and(|info| info.item_type == b"grid");

    let mut tile_ids = TryVec::new();
    let mut tiles = TryVec::new();
    let mut alpha_tiles = TryVec::new();
    let mut explicit_grid_prop = None;
    let mut first_tile_spatial_extents = None;
    let mut first_tile_av1_config = None;

    if is_grid {
        let mut tiles_with_index: TryVec<(u32, u16)> = TryVec::new();
        for iref in meta.item_references.iter() {
            if iref.from_item_id == meta.primary_item_id && iref.item_type == b"dimg" {
                tiles_with_index
                    .push((iref.to_item_id, iref.reference_index))
                    .map_err(|e| at!(Error::from(e)))?;
            }
        }
        tracker.validate_grid_tiles(tiles_with_index.len() as u32)?;
        tiles_with_index.sort_by_key(|&(_, idx)| idx);

        for (tile_id, _) in tiles_with_index.iter() {
            tiles
                .push(AvifParser::get_item_extents(meta, *tile_id)?)
                .map_err(|e| at!(Error::from(e)))?;
            tile_ids.push(*tile_id).map_err(|e| at!(Error::from(e)))?;
        }

        // Discover alpha tile extents (either alpha grid item's `dimg` children,
        // or per-tile `auxl` alpha items).
        if let Some(alpha_id) = alpha_item_id
            && meta
                .item_infos
                .iter()
                .find(|i| i.item_id == alpha_id)
                .is_some_and(|i| i.item_type == b"grid")
        {
            let mut alpha_with_idx: TryVec<(u32, u16)> = TryVec::new();
            for iref in meta.item_references.iter() {
                if iref.from_item_id == alpha_id && iref.item_type == b"dimg" {
                    alpha_with_idx
                        .push((iref.to_item_id, iref.reference_index))
                        .map_err(|e| at!(Error::from(e)))?;
                }
            }
            tracker.validate_grid_tiles(alpha_with_idx.len() as u32)?;
            alpha_with_idx.sort_by_key(|&(_, idx)| idx);
            for (a_tile_id, _) in alpha_with_idx.iter() {
                alpha_tiles
                    .push(AvifParser::get_item_extents(meta, *a_tile_id)?)
                    .map_err(|e| at!(Error::from(e)))?;
            }
        } else if !tile_ids.is_empty() {
            // Check per-tile `auxl` alpha items; record if every tile has one.
            let mut per_tile: TryVec<ItemExtents> = TryVec::new();
            let mut all_present = true;
            for &tile_id in tile_ids.iter() {
                let tile_alpha_id = meta
                    .item_references
                    .iter()
                    .filter(|iref| {
                        iref.to_item_id == tile_id
                            && iref.from_item_id != tile_id
                            && iref.item_type == b"auxl"
                    })
                    .map(|iref| iref.from_item_id)
                    .find(|&item_id| {
                        meta.properties.iter().any(|prop| {
                            prop.item_id == item_id
                                && matches!(
                                    &prop.property,
                                    ItemProperty::AuxiliaryType(urn)
                                        if urn.type_subtype().0
                                            == b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha"
                                )
                        })
                    });
                if let Some(aid) = tile_alpha_id {
                    per_tile
                        .push(AvifParser::get_item_extents(meta, aid)?)
                        .map_err(|e| at!(Error::from(e)))?;
                } else {
                    all_present = false;
                    break;
                }
            }
            if all_present && !per_tile.is_empty() {
                alpha_tiles = per_tile;
            }
        }

        for prop in &meta.properties {
            if prop.item_id == meta.primary_item_id
                && let ItemProperty::ImageGrid(grid) = &prop.property
            {
                explicit_grid_prop = Some(grid.clone());
                break;
            }
        }

        if let Some(&first_tile_id) = tile_ids.first() {
            for prop in &meta.properties {
                if prop.item_id == first_tile_id {
                    match &prop.property {
                        ItemProperty::ImageSpatialExtents(e)
                            if first_tile_spatial_extents.is_none() =>
                        {
                            first_tile_spatial_extents = Some(*e);
                        }
                        ItemProperty::AV1Config(c) if first_tile_av1_config.is_none() => {
                            first_tile_av1_config = Some(c.clone());
                        }
                        _ => {}
                    }
                }
            }
        }

        // AVIF 1.2: transformative properties SHALL NOT be on grid tile items.
        for &tile_id in tile_ids.iter() {
            for prop in meta.properties.iter() {
                if prop.item_id == tile_id {
                    match &prop.property {
                        ItemProperty::Rotation(_)
                        | ItemProperty::Mirror(_)
                        | ItemProperty::CleanAperture(_) => {
                            log::warn!(
                                "grid tile {} has a transformative property (irot/imir/clap), violating AVIF spec",
                                tile_id
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    } else {
        // Non-grid primary: enforce total_megapixels_limit on primary ispe.
        let primary_dims = meta.properties.iter().find_map(|p| {
            if p.item_id == meta.primary_item_id {
                match &p.property {
                    ItemProperty::ImageSpatialExtents(e) => Some((e.width, e.height)),
                    _ => None,
                }
            } else {
                None
            }
        });
        if let Some((w, h)) = primary_dims {
            tracker.validate_total_megapixels(w, h)?;
        }
    }

    // Detect gain map (`tmap` derived image item) without reading `tmap` payload yet.
    let (tmap_item, gain_map, gain_map_color_info) = {
        let tmap_info = meta
            .item_infos
            .iter()
            .find(|info| info.item_type == b"tmap");

        if let Some(tmap_info) = tmap_info {
            let tmap_id = tmap_info.item_id;
            let mut inputs: TryVec<(u32, u16)> = TryVec::new();
            for iref in meta.item_references.iter() {
                if iref.from_item_id == tmap_id && iref.item_type == b"dimg" {
                    inputs
                        .push((iref.to_item_id, iref.reference_index))
                        .map_err(|e| at!(Error::from(e)))?;
                }
            }
            inputs.sort_by_key(|&(_, idx)| idx);

            if inputs.len() >= 2 && inputs[0].0 == meta.primary_item_id {
                let gmap_item_id = inputs[1].0;
                let tmap_extents = AvifParser::get_item_extents(meta, tmap_id)?;
                let gmap_extents = AvifParser::get_item_extents(meta, gmap_item_id)?;
                let alt_color = meta.properties.iter().find_map(|p| {
                    if p.item_id == tmap_id {
                        match &p.property {
                            ItemProperty::ColorInformation(c) => Some(c.clone()),
                            _ => None,
                        }
                    } else {
                        None
                    }
                });
                (Some(tmap_extents), Some(gmap_extents), alt_color)
            } else {
                (None, None, None)
            }
        } else {
            (None, None, None)
        }
    };

    macro_rules! find_prop {
        ($variant:ident) => {
            meta.properties.iter().find_map(|p| {
                if p.item_id == meta.primary_item_id {
                    match &p.property {
                        ItemProperty::$variant(c) => Some(c.clone()),
                        _ => None,
                    }
                } else {
                    None
                }
            })
        };
    }

    let spatial_extents = find_prop!(ImageSpatialExtents);
    let av1_config = find_prop!(AV1Config);
    let (color_info, nclx_color_info) = item_color_properties(meta, meta.primary_item_id);
    let rotation = find_prop!(Rotation);
    let mirror = find_prop!(Mirror);
    let clean_aperture = find_prop!(CleanAperture);
    let pixel_aspect_ratio = find_prop!(PixelAspectRatio);
    let content_light_level = find_prop!(ContentLightLevel);
    let mastering_display = find_prop!(MasteringDisplayColourVolume);
    let content_colour_volume = find_prop!(ContentColourVolume);
    let ambient_viewing = find_prop!(AmbientViewingEnvironment);
    let operating_point = find_prop!(OperatingPointSelector);
    let layer_selector = find_prop!(LayerSelector);
    let layered_image_indexing = find_prop!(AV1LayeredImageIndexing);

    let alpha_aux_present = meta.properties.iter().any(|prop| {
        matches!(
            &prop.property,
            ItemProperty::AuxiliaryType(urn)
                if urn.type_subtype().0 == b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha"
        )
    });

    Ok(ExtractedMeta {
        primary,
        alpha,
        alpha_aux_present,
        premultiplied_alpha,
        is_grid,
        tile_ids,
        tiles,
        alpha_tiles,
        explicit_grid_prop,
        first_tile_spatial_extents,
        first_tile_av1_config,
        spatial_extents,
        av1_config,
        color_info,
        nclx_color_info,
        rotation,
        mirror,
        clean_aperture,
        pixel_aspect_ratio,
        content_light_level,
        mastering_display,
        content_colour_volume,
        ambient_viewing,
        operating_point,
        layer_selector,
        layered_image_indexing,
        exif_item,
        xmp_item,
        tmap_item,
        gain_map,
        gain_map_color_info,
        depth_item,
        depth_width,
        depth_height,
        depth_av1_config,
        depth_color_info,
    })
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

fn item_extents_to_location(item: &ItemExtents, idat_len: Option<u64>) -> Result<ItemLocation> {
    match item.construction_method {
        ConstructionMethod::File => {
            let mut extents = std::vec::Vec::new();
            extents
                .try_reserve(item.extents.len())
                .map_err(|_| at!(Error::OutOfMemory))?;
            for ext in &item.extents {
                match ext {
                    ExtentRange::WithLength(range) => {
                        let len = range
                            .end
                            .checked_sub(range.start)
                            .ok_or_else(|| at!(Error::InvalidData("extent range start > end")))?;
                        extents.push(ExtentSource::FileRange {
                            offset: range.start,
                            len,
                        });
                    }
                    ExtentRange::ToEnd(rf) => {
                        extents.push(ExtentSource::FileRangeToEnd { offset: rf.start });
                    }
                }
            }
            Ok(ItemLocation { extents })
        }
        ConstructionMethod::Idat => {
            let idat_total = idat_len.ok_or_else(|| {
                at!(Error::InvalidData(
                    "idat box missing but construction_method is Idat"
                ))
            })?;
            let mut extents = std::vec::Vec::new();
            extents
                .try_reserve(item.extents.len())
                .map_err(|_| at!(Error::OutOfMemory))?;
            for ext in &item.extents {
                match ext {
                    ExtentRange::WithLength(range) => {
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
                    ExtentRange::ToEnd(rf) => {
                        let len = idat_total
                            .checked_sub(rf.start)
                            .ok_or_else(|| at!(Error::InvalidData("idat extent out of bounds")))?;
                        extents.push(ExtentSource::IdatRange {
                            offset: rf.start,
                            len,
                        });
                    }
                }
            }
            Ok(ItemLocation { extents })
        }
        ConstructionMethod::Item => Err(at!(Error::Unsupported(
            "construction_method 'item' not supported"
        ))),
    }
}

/// Resolve a tiny metadata item (such as `tmap` or a `grid` descriptor) that
/// lives in `idat` directly from the borrowed `idat_slice`, capped at `max_bytes`.
fn resolve_small_idat_metadata<'a>(
    loc: &ItemLocation,
    idat_slice: Option<&'a [u8]>,
    max_bytes: usize,
) -> Result<Option<std::borrow::Cow<'a, [u8]>>> {
    if !loc.has_idat_extents() {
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
    grid_config: Option<GridConfig>,
    explicit_grid_prop: Option<GridConfig>,
    first_tile_spatial_extents: Option<ImageSpatialExtents>,
    first_tile_av1_config: Option<AV1Config>,
    tiles: std::vec::Vec<ItemLocation>,
    alpha_tiles: std::vec::Vec<ItemLocation>,
    max_grid_tiles: Option<u32>,
    total_megapixels_limit: Option<u32>,
    spatial_extents: Option<ImageSpatialExtents>,
    av1_config: Option<AV1Config>,
    color_info: Option<ColorInformation>,
    nclx_color_info: Option<ColorInformation>,
    rotation: Option<ImageRotation>,
    mirror: Option<ImageMirror>,
    clean_aperture: Option<CleanAperture>,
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
        let extracted = extract_meta_items(&meta, &tracker)?;

        let primary = item_extents_to_location(&extracted.primary, idat_len)?;
        let alpha = extracted
            .alpha
            .as_ref()
            .map(|e| item_extents_to_location(e, idat_len))
            .transpose()?;
        let exif_item = extracted
            .exif_item
            .as_ref()
            .map(|e| item_extents_to_location(e, idat_len))
            .transpose()?;
        let xmp_item = extracted
            .xmp_item
            .as_ref()
            .map(|e| item_extents_to_location(e, idat_len))
            .transpose()?;
        let tmap_item = extracted
            .tmap_item
            .as_ref()
            .map(|e| item_extents_to_location(e, idat_len))
            .transpose()?;
        let gain_map = extracted
            .gain_map
            .as_ref()
            .map(|e| item_extents_to_location(e, idat_len))
            .transpose()?;
        let depth_item = extracted
            .depth_item
            .as_ref()
            .map(|e| item_extents_to_location(e, idat_len))
            .transpose()?;

        let mut tiles = std::vec::Vec::new();
        tiles
            .try_reserve(extracted.tiles.len())
            .map_err(|_| at!(Error::OutOfMemory))?;
        for tile in extracted.tiles.iter() {
            tiles.push(item_extents_to_location(tile, idat_len)?);
        }

        let mut alpha_tiles = std::vec::Vec::new();
        alpha_tiles
            .try_reserve(extracted.alpha_tiles.len())
            .map_err(|_| at!(Error::OutOfMemory))?;
        for tile in extracted.alpha_tiles.iter() {
            alpha_tiles.push(item_extents_to_location(tile, idat_len)?);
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
            grid_config: None,
            explicit_grid_prop: extracted.explicit_grid_prop,
            first_tile_spatial_extents: extracted.first_tile_spatial_extents,
            first_tile_av1_config: extracted.first_tile_av1_config,
            tiles,
            alpha_tiles,
            max_grid_tiles: config.max_grid_tiles,
            total_megapixels_limit: config.total_megapixels_limit,
            spatial_extents: extracted.spatial_extents,
            av1_config: extracted.av1_config,
            color_info: extracted.color_info,
            nclx_color_info: extracted.nclx_color_info,
            rotation: extracted.rotation,
            mirror: extracted.mirror,
            clean_aperture: extracted.clean_aperture,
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
        }

        Ok(sparse)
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
            Some(parse_grid_descriptor(grid_bytes)?)
        };

        let grid = if let Some(ref explicit) = self.explicit_grid_prop {
            explicit.clone()
        } else if let Some(desc) = descriptor {
            desc
        } else if let (Some(grid_dims), Some(tile_dims)) =
            (self.spatial_extents, self.first_tile_spatial_extents)
            && tile_dims.width != 0
            && tile_dims.height != 0
            && grid_dims.width.is_multiple_of(tile_dims.width)
            && grid_dims.height.is_multiple_of(tile_dims.height)
        {
            let columns = grid_dims.width / tile_dims.width;
            let rows = grid_dims.height / tile_dims.height;
            if columns <= 255 && rows <= 255 {
                GridConfig {
                    rows: rows as u8,
                    columns: columns as u8,
                    output_width: grid_dims.width,
                    output_height: grid_dims.height,
                }
            } else {
                return Err(at!(Error::InvalidData("grid dimensions exceed 255")));
            }
        } else {
            return Err(at!(Error::InvalidData(
                "grid layout cannot be determined: no ImageGrid property, no \
                 readable grid descriptor, and ispe division is not exact",
            )));
        };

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
}
