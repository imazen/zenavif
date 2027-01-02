//! Shared `meta` box parser and item-graph resolver (`pitm`, `iinf`, `iloc`,
//! `iref`, `iprp`/`ipco`/`ipma`, `idat`, `grpl`, item properties, `tmap`, `grid`).
//!
//! Consumed identically by [`AvifParser`](crate::AvifParser),
//! [`SparseAvifMeta`](crate::SparseAvifMeta), and the optional `eager` API so
//! container validation, essential-property scoping, and item-graph traversal
//! live in one place.

#![forbid(unsafe_code)]

use std::convert::TryFrom;
use std::io::Read;
use std::ops::{Range, RangeFrom};

use arrayvec::ArrayVec;
use bitreader::BitReader;
use byteorder::ReadBytesExt;
use fallible_collections::{TryClone, TryReserveError};
use log::{debug, warn};
use whereat::at;

use crate::boxes::{BoxType, FourCC};
use crate::{
    AV1Config, AV1LayeredImageIndexing, AmbientViewingEnvironment, BMFFBox, CleanAperture,
    ColorInformation, ContentColourVolume, ContentLightLevel, Error, GainMapChannel,
    GainMapMetadata, GridConfig, ImageMirror, ImageRotation, ImageSpatialExtents, LayerSelector,
    MasteringDisplayColourVolume, OperatingPointSelector, ParseOptions, PixelAspectRatio,
    ResourceTracker, Result, ToUsize as _, TryString, TryVec, be_i32, be_u16, be_u32,
    check_parser_state, read_fullbox_extra, read_fullbox_version_no_flags, skip,
    skip_box_content, skip_box_remain,
};

// ============================================================================
// Core item-graph & extent types
// ============================================================================

/// Handler reference box (`hdlr`).
#[derive(Debug)]
pub(crate) struct HandlerBox {
    pub(crate) handler_type: FourCC,
}

/// Resolved extent storage location (after flattening `iloc` construction
/// method `2` item references).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResolvedExtent {
    File(ExtentRange),
    Idat(ExtentRange),
}

/// Where an item's data lives: flattened list of `File` / `Idat` extent ranges.
#[derive(Clone, Debug, Default)]
pub(crate) struct ItemExtents {
    pub(crate) extents: std::sync::Arc<[ResolvedExtent]>,
    /// Minimum required file end offset per open-ended `ToEnd` anchor offset
    /// `(source_start, required_end)` preserved across nested method-2 slices.
    pub(crate) to_end_bounds: std::sync::Arc<[(u64, u64)]>,
}

/// Parsed `meta` box contents prior to item-graph extraction.
pub(crate) struct AvifInternalMeta {
    pub(crate) item_references: TryVec<SingleItemTypeReferenceBox>,
    pub(crate) properties: TryVec<AssociatedProperty>,
    pub(crate) primary_item_id: u32,
    pub(crate) iloc_items: TryVec<ItemLocationBoxItem>,
    pub(crate) item_infos: TryVec<ItemInfoEntry>,
    pub(crate) idat: Option<TryVec<u8>>,
    #[allow(dead_code)] // Parsed for future altr group support
    pub(crate) entity_groups: TryVec<EntityGroup>,
}

/// Used for `infe` boxes within `iinf` boxes (ISO 14496-12 § 8.11.6).
#[derive(Debug)]
pub(crate) struct ItemInfoEntry {
    pub(crate) item_id: u32,
    pub(crate) item_type: FourCC,
    pub(crate) is_xmp: bool,
}

/// Used for `iref` sub-boxes (ISO 14496-12 § 8.11.12).
#[derive(Debug)]
pub(crate) struct SingleItemTypeReferenceBox {
    pub(crate) item_type: FourCC,
    pub(crate) from_item_id: u32,
    pub(crate) to_item_id: u32,
    /// 0-based index within references of the same type from the same item
    /// (e.g. `dimgIdx` for grid tiles or `tmap` inputs).
    pub(crate) reference_index: u16,
}

/// Potential sizes (in bytes) of variable-sized fields of the `iloc` box.
#[derive(Debug)]
enum IlocFieldSize {
    Zero,
    Four,
    Eight,
}

impl IlocFieldSize {
    const fn to_bits(&self) -> u8 {
        match self {
            Self::Zero => 0,
            Self::Four => 32,
            Self::Eight => 64,
        }
    }
}

impl TryFrom<u8> for IlocFieldSize {
    type Error = whereat::At<Error>;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Zero),
            4 => Ok(Self::Four),
            8 => Ok(Self::Eight),
            _ => Err(at!(Error::InvalidData("value must be in the set {0, 4, 8}"))),
        }
    }
}

#[derive(PartialEq)]
enum IlocVersion {
    Zero,
    One,
    Two,
}

impl TryFrom<u8> for IlocVersion {
    type Error = whereat::At<Error>;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Zero),
            1 => Ok(Self::One),
            2 => Ok(Self::Two),
            _ => Err(at!(Error::Unsupported("unsupported version in 'iloc' box"))),
        }
    }
}

/// Used for `iloc` boxes (ISO 14496-12 § 8.11.3).
/// `base_offset` is already folded into `extents`; `data_reference_index != 0`
/// is rejected.
#[derive(Debug)]
pub(crate) struct ItemLocationBoxItem {
    pub(crate) item_id: u32,
    pub(crate) construction_method: ConstructionMethod,
    pub(crate) extents: TryVec<ItemLocationBoxExtent>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ConstructionMethod {
    File,
    Idat,
    Item,
}

#[derive(Clone, Debug)]
pub(crate) struct ItemLocationBoxExtent {
    pub(crate) extent_index: Option<u64>,
    pub(crate) extent_range: ExtentRange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExtentRange {
    WithLength(Range<u64>),
    ToEnd(RangeFrom<u64>),
    /// Slice of an open-ended (`extent_length == 0`) file extent starting at
    /// `source_start`, whose end is clamped by the `mdat` box enclosing
    /// `source_start` (or EOF if outside any `mdat`).
    ToEndBounded {
        source_start: u64,
        offset: u64,
        max_len: Option<u64>,
        /// Minimum file offset that the enclosing `mdat` (or EOF) starting at
        /// `source_start` must reach, accounting for intermediate method-2
        /// slices that required bytes past `offset + max_len`.
        required_end: u64,
    },
}

impl ExtentRange {
    pub(crate) const fn start(&self) -> u64 {
        match self {
            Self::WithLength(r) => r.start,
            Self::ToEnd(r) => r.start,
            Self::ToEndBounded { offset, .. } => *offset,
        }
    }
}

/// An entity group from a `GroupsListBox` (`grpl`), ISO 14496-12:2024 § 8.15.3.
#[allow(dead_code)] // Parsed for future altr group support
pub(crate) struct EntityGroup {
    pub(crate) group_type: FourCC,
    pub(crate) group_id: u32,
    pub(crate) entity_ids: TryVec<u32>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum ItemProperty {
    Channels(ArrayVec<u8, 16>),
    AuxiliaryType(AuxiliaryTypeProperty),
    ImageSpatialExtents(ImageSpatialExtents),
    ImageGrid(GridConfig),
    AV1Config(AV1Config),
    ColorInformation(ColorInformation),
    Rotation(ImageRotation),
    Mirror(ImageMirror),
    CleanAperture(CleanAperture),
    PixelAspectRatio(PixelAspectRatio),
    ContentLightLevel(ContentLightLevel),
    MasteringDisplayColourVolume(MasteringDisplayColourVolume),
    ContentColourVolume(ContentColourVolume),
    AmbientViewingEnvironment(AmbientViewingEnvironment),
    OperatingPointSelector(OperatingPointSelector),
    LayerSelector(LayerSelector),
    AV1LayeredImageIndexing(AV1LayeredImageIndexing),
    Unsupported,
}

impl TryClone for ItemProperty {
    fn try_clone(&self) -> std::result::Result<Self, TryReserveError> {
        Ok(match self {
            Self::Channels(val) => Self::Channels(val.clone()),
            Self::AuxiliaryType(val) => Self::AuxiliaryType(val.try_clone()?),
            Self::ImageSpatialExtents(val) => Self::ImageSpatialExtents(*val),
            Self::ImageGrid(val) => Self::ImageGrid(val.clone()),
            Self::AV1Config(val) => Self::AV1Config(val.clone()),
            Self::ColorInformation(val) => Self::ColorInformation(val.clone()),
            Self::Rotation(val) => Self::Rotation(*val),
            Self::Mirror(val) => Self::Mirror(*val),
            Self::CleanAperture(val) => Self::CleanAperture(*val),
            Self::PixelAspectRatio(val) => Self::PixelAspectRatio(*val),
            Self::ContentLightLevel(val) => Self::ContentLightLevel(*val),
            Self::MasteringDisplayColourVolume(val) => Self::MasteringDisplayColourVolume(*val),
            Self::ContentColourVolume(val) => Self::ContentColourVolume(*val),
            Self::AmbientViewingEnvironment(val) => Self::AmbientViewingEnvironment(*val),
            Self::OperatingPointSelector(val) => Self::OperatingPointSelector(*val),
            Self::LayerSelector(val) => Self::LayerSelector(*val),
            Self::AV1LayeredImageIndexing(val) => Self::AV1LayeredImageIndexing(*val),
            Self::Unsupported => Self::Unsupported,
        })
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct AuxiliaryTypeProperty {
    aux_data: TryString,
}

impl AuxiliaryTypeProperty {
    #[must_use]
    pub(crate) fn type_subtype(&self) -> (&[u8], &[u8]) {
        let split = self
            .aux_data
            .iter()
            .position(|&b| b == b'\0')
            .and_then(|pos| self.aux_data.split_at_checked(pos));
        if let Some((aux_type, rest)) = split {
            (aux_type, rest.get(1..).unwrap_or(rest))
        } else {
            (&self.aux_data, &[])
        }
    }
}

impl TryClone for AuxiliaryTypeProperty {
    fn try_clone(&self) -> std::result::Result<Self, TryReserveError> {
        Ok(Self {
            aux_data: self.aux_data.try_clone()?,
        })
    }
}

struct Association {
    item_id: u32,
    essential: bool,
    property_index: u16,
}

pub(crate) struct AssociatedProperty {
    pub(crate) item_id: u32,
    pub(crate) property: ItemProperty,
    /// The `ipma` `essential` flag on this association.
    pub(crate) essential: bool,
}

/// A parsed property with its box FourCC, for essential-flag validation.
struct IndexedProperty {
    fourcc: FourCC,
    property: ItemProperty,
}

// ============================================================================
// Extracted item-graph output (consumed by AvifParser, SparseAvifMeta, read_avif)
// ============================================================================

/// Spatial transform step attached to an item (`clap -> irot -> imir`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct InternalItemTransform {
    pub(crate) clean_aperture: Option<CleanAperture>,
    pub(crate) rotation: Option<ImageRotation>,
    pub(crate) mirror: Option<ImageMirror>,
}

impl InternalItemTransform {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.clean_aperture.is_none() && self.rotation.is_none() && self.mirror.is_none()
    }
}

/// Per-item AV1 layered / operating-point selection properties (`a1op`, `lsel`, `a1lx`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct ItemLayering {
    pub(crate) operating_point: Option<OperatingPointSelector>,
    pub(crate) layer_selector: Option<LayerSelector>,
    pub(crate) layered_image_indexing: Option<AV1LayeredImageIndexing>,
}

/// Parsed `ImageOverlay` (`iovl`) derived-item descriptor payload (ISO 23008-12 § 6.6.2.4).
#[derive(Debug)]
pub(crate) struct InternalImageOverlay {
    pub(crate) canvas_fill_value: [u16; 4],
    pub(crate) output_width: u32,
    pub(crate) output_height: u32,
    pub(crate) layer_offsets: TryVec<(i32, i32)>,
}

/// One composited input layer of an `iovl` derived item.
pub(crate) struct ExtractedOverlayLayer {
    pub(crate) primary: ItemExtents,
    pub(crate) alpha: Option<ItemExtents>,
    pub(crate) premultiplied_alpha: bool,
    pub(crate) is_grid: bool,
    pub(crate) tiles: TryVec<ItemExtents>,
    pub(crate) alpha_tiles: TryVec<ItemExtents>,
    pub(crate) tile_layerings: TryVec<ItemLayering>,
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
    pub(crate) pre_transforms: TryVec<InternalItemTransform>,
    pub(crate) layering: ItemLayering,
}

/// Crate-internal extracted `meta` structure shared between [`AvifParser::build`],
/// [`SparseAvifMeta::parse`], and the eager reader so container metadata logic
/// is never duplicated.
pub(crate) struct ExtractedMeta {
    pub(crate) primary: ItemExtents,
    pub(crate) alpha: Option<ItemExtents>,
    pub(crate) alpha_aux_present: bool,
    pub(crate) premultiplied_alpha: bool,
    pub(crate) is_grid: bool,
    pub(crate) is_overlay: bool,
    pub(crate) tiles: TryVec<ItemExtents>,
    pub(crate) alpha_tiles: TryVec<ItemExtents>,
    pub(crate) tile_layerings: TryVec<ItemLayering>,
    pub(crate) overlay_layers: TryVec<ExtractedOverlayLayer>,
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
    pub(crate) pre_transforms: TryVec<InternalItemTransform>,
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

// ============================================================================
// Shared meta-box and item-graph helpers
// ============================================================================

const MAX_ILOC_DEPTH: usize = 16;
const MAX_RESOLVED_EXTENTS: usize = 4096;
const MAX_ILOC_WORK_BUDGET: usize = 65_536;
const MAX_ITEM_GRAPH_DEPTH: usize = 16;
const MAX_ITEM_GRAPH_NODES: usize = 4096;

#[derive(Clone, Copy, Default)]
pub(crate) struct ExtentBounds<'a> {
    /// `(payload_start, payload_end)` pairs for top-level `mdat` boxes, when known.
    pub(crate) mdat_ranges: Option<&'a [(u64, u64)]>,
    /// Length of the `meta` box's `idat` payload, when known.
    pub(crate) idat_len: Option<u64>,
}

pub(crate) fn enclosing_mdat_end_in_pairs(ranges: &[(u64, u64)], offset: u64) -> Option<u64> {
    let idx = ranges.partition_point(|&(start, _)| start <= offset);
    let (start, end) = *ranges.get(idx.checked_sub(1)?)?;
    (offset >= start && offset < end).then_some(end)
}

impl ExtentBounds<'_> {
    fn enclosing_mdat_end(&self, offset: u64) -> Option<u64> {
        let ranges = self.mdat_ranges?;
        enclosing_mdat_end_in_pairs(ranges, offset)
    }
}

struct MetaIndex<'a> {
    /// Sorted by `(item_id, iloc_items_index)` for O(log N) lookup preserving first match.
    iloc_index: TryVec<(u32, usize)>,
    /// Sorted by `(from_item_id, reference_index)` for O(log N) `iloc` iref lookup.
    iloc_refs_index: TryVec<(u32, u16, u32)>,
    /// Sorted by `(from_item_id, reference_index)` for O(log N) `dimg` iref lookup.
    dimg_refs_index: TryVec<(u32, u16, u32)>,
    _marker: core::marker::PhantomData<&'a AvifInternalMeta>,
}

impl<'a> MetaIndex<'a> {
    fn new(meta: &'a AvifInternalMeta) -> Result<Self> {
        let mut iloc_index =
            TryVec::with_capacity(meta.iloc_items.len()).map_err(|e| at!(Error::from(e)))?;
        for (idx, item) in meta.iloc_items.iter().enumerate() {
            iloc_index
                .push((item.item_id, idx))
                .map_err(|e| at!(Error::from(e)))?;
        }
        iloc_index.sort_unstable();

        let mut iloc_refs_index = TryVec::new();
        let mut dimg_refs_index = TryVec::new();
        for iref in meta.item_references.iter() {
            if iref.item_type == b"iloc" {
                iloc_refs_index
                    .push((iref.from_item_id, iref.reference_index, iref.to_item_id))
                    .map_err(|e| at!(Error::from(e)))?;
            } else if iref.item_type == b"dimg" {
                dimg_refs_index
                    .push((iref.from_item_id, iref.reference_index, iref.to_item_id))
                    .map_err(|e| at!(Error::from(e)))?;
            }
        }
        fn cmp_iref_entry(a: &(u32, u16, u32), b: &(u32, u16, u32)) -> core::cmp::Ordering {
            (a.0, a.1).cmp(&(b.0, b.1))
        }
        iloc_refs_index.sort_by(cmp_iref_entry);
        dimg_refs_index.sort_by(cmp_iref_entry);

        Ok(Self {
            iloc_index,
            iloc_refs_index,
            dimg_refs_index,
            _marker: core::marker::PhantomData,
        })
    }

    #[inline]
    fn find_iloc_item(
        &self,
        meta: &'a AvifInternalMeta,
        item_id: u32,
    ) -> Option<&'a ItemLocationBoxItem> {
        let pos = self.iloc_index.partition_point(|&(id, _)| id < item_id);
        self.iloc_index
            .get(pos)
            .filter(|&&(id, _)| id == item_id)
            .map(|&(_, idx)| &meta.iloc_items[idx])
    }

    #[inline]
    fn iloc_refs_for(&self, item_id: u32) -> &[(u32, u16, u32)] {
        let start = self
            .iloc_refs_index
            .partition_point(|&(from_id, _, _)| from_id < item_id);
        let len = self.iloc_refs_index[start..]
            .partition_point(|&(from_id, _, _)| from_id == item_id);
        &self.iloc_refs_index[start..start + len]
    }

    #[inline]
    fn dimg_refs_for(&self, item_id: u32) -> &[(u32, u16, u32)] {
        let start = self
            .dimg_refs_index
            .partition_point(|&(from_id, _, _)| from_id < item_id);
        let len = self.dimg_refs_index[start..]
            .partition_point(|&(from_id, _, _)| from_id == item_id);
        &self.dimg_refs_index[start..start + len]
    }
}

struct IlocResolveState<'a> {
    index: MetaIndex<'a>,
    cache: std::collections::BTreeMap<u32, Option<ItemExtents>>,
    dag_nodes: usize,
    remaining_work: usize,
    bounds: ExtentBounds<'a>,
}

impl<'a> IlocResolveState<'a> {
    fn new(meta: &'a AvifInternalMeta, bounds: ExtentBounds<'a>) -> Result<Self> {
        Ok(Self {
            index: MetaIndex::new(meta)?,
            cache: std::collections::BTreeMap::new(),
            dag_nodes: 0,
            remaining_work: MAX_ILOC_WORK_BUDGET,
            bounds,
        })
    }

    #[inline]
    fn charge_work(&mut self) -> Result<()> {
        self.charge_work_n(1)
    }

    #[inline]
    fn charge_work_n(&mut self, units: usize) -> Result<()> {
        if units > self.remaining_work {
            self.remaining_work = 0;
            return Err(at!(Error::InvalidData(
                "iloc construction_method=2 resolved work budget exceeded",
            )));
        }
        self.remaining_work -= units;
        Ok(())
    }
}

/// Accumulator for open-ended `ToEnd` anchor bounds `(anchor, required_end)`.
///
/// Reuses the parent's `Arc<[(u64, u64)]>` in O(1) when inherited unchanged
/// (stored sorted by `anchor` with unique anchors) and promotes to a `BTreeMap`
/// only when merging multiple sources or adding/tightening a bound, avoiding
/// O(N^2) linear-scan deduplication.
enum ToEndBoundsAcc {
    Empty,
    Shared(std::sync::Arc<[(u64, u64)]>),
    Map(std::collections::BTreeMap<u64, u64>),
}

fn insert_bound_in_map(
    map: &mut std::collections::BTreeMap<u64, u64>,
    anchor: u64,
    req_end: u64,
) -> Result<()> {
    use std::collections::btree_map::Entry;
    let len = map.len();
    match map.entry(anchor) {
        Entry::Occupied(mut e) => {
            *e.get_mut() = (*e.get()).max(req_end);
            Ok(())
        }
        Entry::Vacant(e) => {
            if len >= MAX_RESOLVED_EXTENTS {
                return Err(at!(Error::InvalidData(
                    "iloc item_offset resolved extent count exceeds limit",
                )));
            }
            e.insert(req_end);
            Ok(())
        }
    }
}

impl ToEndBoundsAcc {
    fn inherit_from(
        &mut self,
        src: &std::sync::Arc<[(u64, u64)]>,
        state: &mut IlocResolveState<'_>,
    ) -> Result<()> {
        if src.is_empty() {
            return Ok(());
        }
        // Charge proportional to inherited anchors BEFORE touching or copying them.
        state.charge_work_n(src.len())?;
        match self {
            Self::Empty => {
                *self = Self::Shared(std::sync::Arc::clone(src));
                return Ok(());
            }
            Self::Shared(existing) => {
                if std::sync::Arc::ptr_eq(existing, src) {
                    return Ok(());
                }
                state.charge_work_n(existing.len())?;
                let map: std::collections::BTreeMap<u64, u64> = existing.iter().copied().collect();
                *self = Self::Map(map);
            }
            Self::Map(_) => {}
        }
        let Self::Map(map) = self else {
            unreachable!();
        };
        for &(anchor, req_end) in src.iter() {
            insert_bound_in_map(map, anchor, req_end)?;
        }
        Ok(())
    }

    fn record(
        &mut self,
        anchor: u64,
        req_end: u64,
        state: &mut IlocResolveState<'_>,
    ) -> Result<()> {
        state.charge_work()?;
        match self {
            Self::Empty => {
                let mut map = std::collections::BTreeMap::new();
                map.insert(anchor, req_end);
                *self = Self::Map(map);
                Ok(())
            }
            Self::Shared(existing) => {
                if let Ok(idx) = existing.binary_search_by_key(&anchor, |&(a, _)| a)
                    && existing[idx].1 >= req_end
                {
                    return Ok(());
                }
                state.charge_work_n(existing.len())?;
                let mut map: std::collections::BTreeMap<u64, u64> =
                    existing.iter().copied().collect();
                insert_bound_in_map(&mut map, anchor, req_end)?;
                *self = Self::Map(map);
                Ok(())
            }
            Self::Map(map) => insert_bound_in_map(map, anchor, req_end),
        }
    }

    fn into_arc(self) -> Result<std::sync::Arc<[(u64, u64)]>> {
        match self {
            Self::Empty => Ok(std::sync::Arc::default()),
            Self::Shared(arc) => Ok(arc),
            Self::Map(map) => {
                let mut vec =
                    TryVec::with_capacity(map.len()).map_err(|e| at!(Error::from(e)))?;
                for pair in map {
                    vec.push(pair).map_err(|e| at!(Error::from(e)))?;
                }
                Ok(vec.as_slice().into())
            }
        }
    }
}

fn check_to_end_bounds_against_state(
    bounds_vec: &[(u64, u64)],
    bounds: ExtentBounds<'_>,
) -> Result<()> {
    for &(anchor, req_end) in bounds_vec {
        if let Some(end) = bounds.enclosing_mdat_end(anchor)
            && req_end > end
        {
            return Err(at!(Error::InvalidData(
                "iloc item_offset extent exceeds referenced item bounds",
            )));
        }
    }
    Ok(())
}

fn slice_resolved_extents(
    source: &ItemExtents,
    slice: &ExtentRange,
    out: &mut TryVec<ResolvedExtent>,
    out_bounds: &mut ToEndBoundsAcc,
    state: &mut IlocResolveState<'_>,
) -> Result<()> {
    out_bounds.inherit_from(&source.to_end_bounds, state)?;

    let req_start = slice.start();
    let req_len = match slice {
        ExtentRange::WithLength(r) => Some(
            r.end
                .checked_sub(r.start)
                .ok_or_else(|| at!(Error::InvalidData("iloc extent range start > end")))?,
        ),
        ExtentRange::ToEnd(_) => None,
        ExtentRange::ToEndBounded { max_len, .. } => *max_len,
    };

    let mut skip = req_start;
    let mut remaining = req_len;

    for src_ext in source.extents.iter() {
        state.charge_work()?;
        let (is_idat, range) = match src_ext {
            ResolvedExtent::File(r) => (false, r),
            ResolvedExtent::Idat(r) => (true, r),
        };
        let push_ext =
            |ext: ExtentRange, out: &mut TryVec<ResolvedExtent>, state: &mut IlocResolveState<'_>| -> Result<()> {
                state.charge_work()?;
                if out.len() >= MAX_RESOLVED_EXTENTS {
                    return Err(at!(Error::InvalidData(
                        "iloc item_offset resolved extent count exceeds limit",
                    )));
                }
                let wrapped = if is_idat {
                    ResolvedExtent::Idat(ext)
                } else {
                    ResolvedExtent::File(ext)
                };
                out.push(wrapped).map_err(|e| at!(Error::from(e)))
            };

        let known_end = match range {
            ExtentRange::WithLength(r) => Some(r.end),
            ExtentRange::ToEnd(rf) => {
                if is_idat {
                    state.bounds.idat_len.filter(|&len| rf.start <= len)
                } else {
                    state.bounds.enclosing_mdat_end(rf.start)
                }
            }
            ExtentRange::ToEndBounded {
                source_start,
                offset,
                max_len,
                required_end,
            } => {
                if is_idat {
                    if let Some(len) = state.bounds.idat_len
                        && *required_end > len
                    {
                        return Err(at!(Error::InvalidData(
                            "iloc item_offset extent exceeds referenced item bounds",
                        )));
                    }
                    state
                        .bounds
                        .idat_len
                        .filter(|&len| *offset <= len)
                        .map(|len| match max_len {
                            Some(m) => offset.saturating_add(*m).min(len),
                            None => len,
                        })
                } else {
                    if let Some(end) = state.bounds.enclosing_mdat_end(*source_start)
                        && *required_end > end
                    {
                        return Err(at!(Error::InvalidData(
                            "iloc item_offset extent exceeds referenced item bounds",
                        )));
                    }
                    state
                        .bounds
                        .enclosing_mdat_end(*source_start)
                        .filter(|&end| *offset <= end)
                        .map(|end| match max_len {
                            Some(m) => offset.saturating_add(*m).min(end),
                            None => end,
                        })
                }
            }
        };

        if let Some(seg_end) = known_end {
            let seg_start = range.start();
            let seg_len = seg_end
                .checked_sub(seg_start)
                .ok_or_else(|| at!(Error::InvalidData("iloc extent range start > end")))?;
            if skip >= seg_len {
                skip -= seg_len;
                continue;
            }
            let avail = seg_len - skip;
            let take_start = seg_start
                .checked_add(skip)
                .ok_or_else(|| at!(Error::InvalidData("iloc offset overflow")))?;
            skip = 0;

            match remaining {
                Some(rem) => {
                    let take = rem.min(avail);
                    if take > 0 {
                        let take_end = take_start
                            .checked_add(take)
                            .ok_or_else(|| at!(Error::InvalidData("iloc end overflow")))?;
                        push_ext(ExtentRange::WithLength(take_start..take_end), out, state)?;
                    }
                    remaining = Some(rem - take);
                    if remaining == Some(0) {
                        break;
                    }
                }
                None => {
                    if avail > 0 {
                        push_ext(ExtentRange::WithLength(take_start..seg_end), out, state)?;
                    }
                }
            }
            continue;
        }

        match range {
            ExtentRange::WithLength(_) => unreachable!("WithLength always has known_end"),
            ExtentRange::ToEnd(rf) => {
                let take_start = rf
                    .start
                    .checked_add(skip)
                    .ok_or_else(|| at!(Error::InvalidData("iloc offset overflow")))?;
                skip = 0;
                match remaining {
                    Some(rem) => {
                        let req_end = take_start
                            .checked_add(rem)
                            .ok_or_else(|| at!(Error::InvalidData("iloc end overflow")))?;
                        if !is_idat {
                            out_bounds.record(rf.start, req_end, state)?;
                        }
                        if rem > 0 {
                            let ext = if is_idat {
                                ExtentRange::WithLength(take_start..req_end)
                            } else {
                                ExtentRange::ToEndBounded {
                                    source_start: rf.start,
                                    offset: take_start,
                                    max_len: Some(rem),
                                    required_end: req_end,
                                }
                            };
                            push_ext(ext, out, state)?;
                        }
                        remaining = Some(0);
                        break;
                    }
                    None => {
                        if !is_idat {
                            out_bounds.record(rf.start, take_start, state)?;
                        }
                        let ext = if is_idat {
                            ExtentRange::ToEnd(take_start..)
                        } else {
                            ExtentRange::ToEndBounded {
                                source_start: rf.start,
                                offset: take_start,
                                max_len: None,
                                required_end: take_start,
                            }
                        };
                        push_ext(ext, out, state)?;
                        break;
                    }
                }
            }
            ExtentRange::ToEndBounded {
                source_start,
                offset,
                max_len: None,
                required_end,
            } => {
                let take_start = offset
                    .checked_add(skip)
                    .ok_or_else(|| at!(Error::InvalidData("iloc offset overflow")))?;
                skip = 0;
                match remaining {
                    Some(rem) => {
                        let end = take_start
                            .checked_add(rem)
                            .ok_or_else(|| at!(Error::InvalidData("iloc end overflow")))?;
                        let new_req_end = (*required_end).max(end);
                        out_bounds.record(*source_start, new_req_end, state)?;
                        if rem > 0 {
                            push_ext(
                                ExtentRange::ToEndBounded {
                                    source_start: *source_start,
                                    offset: take_start,
                                    max_len: Some(rem),
                                    required_end: new_req_end,
                                },
                                out,
                                state,
                            )?;
                        }
                        remaining = Some(0);
                        break;
                    }
                    None => {
                        let new_req_end = (*required_end).max(take_start);
                        out_bounds.record(*source_start, new_req_end, state)?;
                        push_ext(
                            ExtentRange::ToEndBounded {
                                source_start: *source_start,
                                offset: take_start,
                                max_len: None,
                                required_end: new_req_end,
                            },
                            out,
                            state,
                        )?;
                        break;
                    }
                }
            }
            ExtentRange::ToEndBounded {
                source_start,
                offset,
                max_len: Some(src_len),
                required_end,
            } => {
                let src_end = offset
                    .checked_add(*src_len)
                    .ok_or_else(|| at!(Error::InvalidData("iloc end overflow")))?;
                let parent_req_end = (*required_end).max(src_end);
                out_bounds.record(*source_start, parent_req_end, state)?;
                if skip >= *src_len {
                    skip -= *src_len;
                    continue;
                }
                let avail = *src_len - skip;
                let take_start = offset
                    .checked_add(skip)
                    .ok_or_else(|| at!(Error::InvalidData("iloc offset overflow")))?;
                skip = 0;
                match remaining {
                    Some(rem) => {
                        let take = rem.min(avail);
                        if take > 0 {
                            push_ext(
                                ExtentRange::ToEndBounded {
                                    source_start: *source_start,
                                    offset: take_start,
                                    max_len: Some(take),
                                    required_end: parent_req_end,
                                },
                                out,
                                state,
                            )?;
                        }
                        remaining = Some(rem - take);
                        if remaining == Some(0) {
                            break;
                        }
                    }
                    None => {
                        if avail > 0 {
                            push_ext(
                                ExtentRange::ToEndBounded {
                                    source_start: *source_start,
                                    offset: take_start,
                                    max_len: Some(avail),
                                    required_end: parent_req_end,
                                },
                                out,
                                state,
                            )?;
                        }
                    }
                }
            }
        }
    }

    if skip > 0 || matches!(remaining, Some(rem) if rem > 0) {
        return Err(at!(Error::InvalidData(
            "iloc item_offset extent exceeds referenced item bounds",
        )));
    }
    Ok(())
}

fn try_get_item_extents_depth(
    meta: &AvifInternalMeta,
    item_id: u32,
    visiting: &mut ArrayVec<u32, MAX_ILOC_DEPTH>,
    state: &mut IlocResolveState<'_>,
) -> Result<Option<ItemExtents>> {
    if visiting.contains(&item_id) {
        return Err(at!(Error::InvalidData(
            "iloc construction_method=2 reference cycle",
        )));
    }
    if let Some(cached) = state.cache.get(&item_id) {
        let out = cached.clone();
        state.charge_work()?;
        return Ok(out);
    }
    let Some(item) = state.index.find_iloc_item(meta, item_id) else {
        state.charge_work()?;
        if state.cache.len() < MAX_ITEM_GRAPH_NODES {
            state.cache.insert(item_id, None);
        }
        return Ok(None);
    };
    let in_dag = !visiting.is_empty() || item.construction_method == ConstructionMethod::Item;
    if in_dag {
        if state.dag_nodes >= MAX_ITEM_GRAPH_NODES {
            return Err(at!(Error::InvalidData(
                "iloc construction_method=2 node count exceeds limit",
            )));
        }
        state.dag_nodes += 1;
    }
    visiting
        .try_push(item_id)
        .map_err(|_| at!(Error::InvalidData("iloc construction_method=2 depth exceeds limit")))?;

    let result = (|| -> Result<ItemExtents> {
        let mut extents = TryVec::new();
        let mut to_end_bounds = ToEndBoundsAcc::Empty;
        match item.construction_method {
            ConstructionMethod::File => {
                for ext in &item.extents {
                    state.charge_work()?;
                    if extents.len() >= MAX_RESOLVED_EXTENTS {
                        return Err(at!(Error::InvalidData(
                            "iloc item_offset resolved extent count exceeds limit",
                        )));
                    }
                    extents
                        .push(ResolvedExtent::File(ext.extent_range.clone()))
                        .map_err(|e| at!(Error::from(e)))?;
                }
            }
            ConstructionMethod::Idat => {
                for ext in &item.extents {
                    state.charge_work()?;
                    if extents.len() >= MAX_RESOLVED_EXTENTS {
                        return Err(at!(Error::InvalidData(
                            "iloc item_offset resolved extent count exceeds limit",
                        )));
                    }
                    extents
                        .push(ResolvedExtent::Idat(ext.extent_range.clone()))
                        .map_err(|e| at!(Error::from(e)))?;
                }
            }
            ConstructionMethod::Item => {
                for ext in &item.extents {
                    let one_based = ext.extent_index.unwrap_or(1);
                    if one_based == 0 {
                        return Err(at!(Error::InvalidData(
                            "iloc extent_index must be 1-based",
                        )));
                    }
                    let ref_pos = usize::try_from(one_based - 1).map_err(|_| {
                        at!(Error::InvalidData("iloc extent_index out of range"))
                    })?;
                    let &(_, _, target_id) =
                        state.index.iloc_refs_for(item_id).get(ref_pos).ok_or_else(|| {
                            at!(Error::InvalidData(
                                "iloc extent_index references missing iref 'iloc' target",
                            ))
                        })?;
                    let target = try_get_item_extents_depth(meta, target_id, visiting, state)?
                        .ok_or_else(|| {
                            at!(Error::InvalidData(
                                "iloc construction_method=2 target item not found in iloc",
                            ))
                        })?;
                    slice_resolved_extents(
                        &target,
                        &ext.extent_range,
                        &mut extents,
                        &mut to_end_bounds,
                        state,
                    )?;
                }
            }
        }
        let bounds_arc = to_end_bounds.into_arc()?;
        check_to_end_bounds_against_state(&bounds_arc, state.bounds)?;
        let arc: std::sync::Arc<[ResolvedExtent]> = extents.as_slice().into();
        Ok(ItemExtents {
            extents: arc,
            to_end_bounds: bounds_arc,
        })
    })();

    let _ = visiting.pop();
    match result {
        Ok(resolved) => {
            if in_dag || state.cache.len() < MAX_ITEM_GRAPH_NODES {
                state.cache.insert(item_id, Some(resolved.clone()));
            }
            Ok(Some(resolved))
        }
        Err(e) => Err(e),
    }
}

fn try_get_item_extents_with_state(
    meta: &AvifInternalMeta,
    item_id: u32,
    state: &mut IlocResolveState<'_>,
) -> Result<Option<ItemExtents>> {
    let mut visiting = ArrayVec::new();
    try_get_item_extents_depth(meta, item_id, &mut visiting, state)
}

fn get_item_extents_with_state(
    meta: &AvifInternalMeta,
    item_id: u32,
    state: &mut IlocResolveState<'_>,
) -> Result<ItemExtents> {
    try_get_item_extents_with_state(meta, item_id, state)?
        .ok_or_else(|| at!(Error::InvalidData("item not found in iloc")))
}

/// Try to get flattened item extents (`File` / `Idat`) from parsed `iloc` items,
/// recursively resolving `construction_method == 2` (`item_offset`).
/// Returns `Ok(None)` when `item_id` has no `iloc` entry.
#[cfg(test)]
pub(crate) fn try_get_item_extents_with_bounds(
    meta: &AvifInternalMeta,
    item_id: u32,
    bounds: ExtentBounds<'_>,
) -> Result<Option<ItemExtents>> {
    let mut state = IlocResolveState::new(meta, bounds)?;
    try_get_item_extents_with_state(meta, item_id, &mut state)
}

/// Try to get flattened item extents (`File` / `Idat`) from parsed `iloc` items,
/// recursively resolving `construction_method == 2` (`item_offset`).
/// Returns `Ok(None)` when `item_id` has no `iloc` entry.
pub(crate) fn try_get_item_extents(
    meta: &AvifInternalMeta,
    item_id: u32,
) -> Result<Option<ItemExtents>> {
    let mut state = IlocResolveState::new(meta, ExtentBounds::default())?;
    try_get_item_extents_with_state(meta, item_id, &mut state)
}

/// Get flattened item extents from parsed `iloc` items.
pub(crate) fn get_item_extents(meta: &AvifInternalMeta, item_id: u32) -> Result<ItemExtents> {
    try_get_item_extents(meta, item_id)?
        .ok_or_else(|| at!(Error::InvalidData("item not found in iloc")))
}

/// Check if an auxiliary type URN identifies a depth auxiliary image.
///
/// Recognizes two standard URNs:
/// - `urn:mpeg:mpegB:cicp:systems:auxiliary:depth` (MPEG-B Part 23 / ISO 23091-2)
/// - `urn:mpeg:hevc:2015:auxid:2` (HEVC-style, auxid 2 = depth)
pub(crate) fn is_depth_auxiliary_urn(urn: &[u8]) -> bool {
    urn == b"urn:mpeg:mpegB:cicp:systems:auxiliary:depth" || urn == b"urn:mpeg:hevc:2015:auxid:2"
}

// ICC describes the RGB color space. nclx must remain available separately
// for unspecified AV1 color fields and YUV matrix resolution. Different colr
// representations must not displace each other when their box order changes.
pub(crate) fn retain_color_property(
    preferred: &mut Option<ColorInformation>,
    nclx: &mut Option<ColorInformation>,
    value: ColorInformation,
) {
    match &value {
        ColorInformation::Nclx { .. } => {
            if nclx.is_none() {
                *nclx = Some(value.clone());
            }
            if preferred.is_none() {
                *preferred = Some(value);
            }
        }
        ColorInformation::IccProfile(_) => {
            if !matches!(preferred, Some(ColorInformation::IccProfile(_))) {
                *preferred = Some(value);
            }
        }
    }
}

/// Resolve a `grid` item's layout with the canonical precedence:
/// explicit `ImageGrid` property > `grid` item descriptor > exact `ispe`
/// division fallback.
pub(crate) fn resolve_grid_layout(
    explicit_grid_prop: Option<&GridConfig>,
    descriptor: Option<GridConfig>,
    grid_ispe: Option<ImageSpatialExtents>,
    first_tile_ispe: Option<ImageSpatialExtents>,
) -> Result<GridConfig> {
    if let Some(grid) = explicit_grid_prop {
        return Ok(grid.clone());
    }
    if let Some(grid) = descriptor {
        return Ok(grid);
    }
    if let (Some(grid), Some(tile)) = (grid_ispe, first_tile_ispe)
        && tile.width != 0
        && tile.height != 0
        && grid.width.is_multiple_of(tile.width)
        && grid.height.is_multiple_of(tile.height)
    {
        let columns = grid.width / tile.width;
        let rows = grid.height / tile.height;
        if columns <= 255 && rows <= 255 {
            return Ok(GridConfig {
                rows: rows as u8,
                columns: columns as u8,
                output_width: grid.width,
                output_height: grid.height,
            });
        }
    }
    Err(at!(Error::InvalidData(
        "grid layout cannot be determined: no ImageGrid property, no \
         readable grid descriptor, and ispe division is not exact",
    )))
}

fn find_item_type(meta: &AvifInternalMeta, item_id: u32) -> Option<FourCC> {
    meta.item_infos
        .iter()
        .find(|i| i.item_id == item_id)
        .map(|i| i.item_type)
}

fn unwrap_iden_chain(
    meta: &AvifInternalMeta,
    start_id: u32,
) -> Result<ArrayVec<u32, MAX_ITEM_GRAPH_DEPTH>> {
    let mut chain = ArrayVec::new();
    let mut cur = start_id;
    loop {
        chain
            .try_push(cur)
            .map_err(|_| at!(Error::InvalidData("iden reference depth exceeds limit")))?;
        let item_type = find_item_type(meta, cur)
            .ok_or_else(|| at!(Error::InvalidData("derived item target missing from iinf")))?;
        if item_type != b"iden" {
            break;
        }
        let mut next: Option<u32> = None;
        for iref in meta.item_references.iter() {
            if iref.from_item_id == cur && iref.item_type == b"dimg" {
                if next.is_some() {
                    return Err(at!(Error::InvalidData(
                        "iden item must have exactly one dimg reference",
                    )));
                }
                next = Some(iref.to_item_id);
            }
        }
        let next_id = next.ok_or_else(|| {
            at!(Error::InvalidData(
                "iden item must have a dimg reference to its source item",
            ))
        })?;
        if chain.contains(&next_id) {
            return Err(at!(Error::InvalidData("iden reference cycle")));
        }
        cur = next_id;
    }
    Ok(chain)
}

fn find_item_layering(meta: &AvifInternalMeta, item_id: u32) -> ItemLayering {
    let mut layering = ItemLayering::default();
    for p in meta.properties.iter() {
        if p.item_id != item_id {
            continue;
        }
        match &p.property {
            ItemProperty::OperatingPointSelector(v) if layering.operating_point.is_none() => {
                layering.operating_point = Some(*v);
            }
            ItemProperty::LayerSelector(v) if layering.layer_selector.is_none() => {
                layering.layer_selector = Some(*v);
            }
            ItemProperty::AV1LayeredImageIndexing(v)
                if layering.layered_image_indexing.is_none() =>
            {
                layering.layered_image_indexing = Some(*v);
            }
            _ => {}
        }
    }
    layering
}

fn item_spatial_transform(meta: &AvifInternalMeta, item_id: u32) -> InternalItemTransform {
    let mut tx = InternalItemTransform::default();
    for p in meta.properties.iter() {
        if p.item_id != item_id {
            continue;
        }
        match &p.property {
            ItemProperty::CleanAperture(v) if tx.clean_aperture.is_none() => {
                tx.clean_aperture = Some(*v);
            }
            ItemProperty::Rotation(v) if tx.rotation.is_none() => {
                tx.rotation = Some(*v);
            }
            ItemProperty::Mirror(v) if tx.mirror.is_none() => {
                tx.mirror = Some(*v);
            }
            _ => {}
        }
    }
    tx
}

struct ResolvedChainTransforms {
    clean_aperture: Option<CleanAperture>,
    rotation: Option<ImageRotation>,
    mirror: Option<ImageMirror>,
    pre_transforms: TryVec<InternalItemTransform>,
}

fn collect_chain_transforms(
    meta: &AvifInternalMeta,
    chain_outer_to_inner: &[u32],
) -> Result<ResolvedChainTransforms> {
    let mut steps = TryVec::new();
    for &id in chain_outer_to_inner.iter().rev() {
        let tx = item_spatial_transform(meta, id);
        if !tx.is_empty() {
            steps.push(tx).map_err(|e| at!(Error::from(e)))?;
        }
    }
    if let Some(outer) = steps.pop() {
        Ok(ResolvedChainTransforms {
            clean_aperture: outer.clean_aperture,
            rotation: outer.rotation,
            mirror: outer.mirror,
            pre_transforms: steps,
        })
    } else {
        Ok(ResolvedChainTransforms {
            clean_aperture: None,
            rotation: None,
            mirror: None,
            pre_transforms: steps,
        })
    }
}

fn chain_color_properties(
    meta: &AvifInternalMeta,
    chain_outer_to_inner: &[u32],
) -> (Option<ColorInformation>, Option<ColorInformation>) {
    let mut preferred = None;
    let mut nclx = None;
    for &id in chain_outer_to_inner {
        for property in meta.properties.iter().filter(|p| p.item_id == id) {
            if let ItemProperty::ColorInformation(color) = &property.property {
                retain_color_property(&mut preferred, &mut nclx, color.clone());
            }
        }
    }
    (preferred, nclx)
}

fn find_chain_auxl<F: Fn(&[u8]) -> bool>(
    meta: &AvifInternalMeta,
    chain_outer_to_inner: &[u32],
    pred: F,
) -> Option<u32> {
    for &target_id in chain_outer_to_inner {
        let found = meta
            .item_references
            .iter()
            .filter(|iref| {
                iref.to_item_id == target_id
                    && iref.from_item_id != target_id
                    && iref.item_type == b"auxl"
            })
            .map(|iref| iref.from_item_id)
            .find(|&item_id| {
                meta.properties.iter().any(|prop| {
                    prop.item_id == item_id
                        && matches!(&prop.property, ItemProperty::AuxiliaryType(urn) if pred(urn.type_subtype().0))
                })
            });
        if found.is_some() {
            return found;
        }
    }
    None
}

struct ExtractedSourceUnit {
    primary: ItemExtents,
    alpha: Option<ItemExtents>,
    alpha_item_id: Option<u32>,
    premultiplied_alpha: bool,
    is_grid: bool,
    tiles: TryVec<ItemExtents>,
    alpha_tiles: TryVec<ItemExtents>,
    tile_layerings: TryVec<ItemLayering>,
    explicit_grid_prop: Option<GridConfig>,
    first_tile_spatial_extents: Option<ImageSpatialExtents>,
    first_tile_av1_config: Option<AV1Config>,
    spatial_extents: Option<ImageSpatialExtents>,
    av1_config: Option<AV1Config>,
    color_info: Option<ColorInformation>,
    nclx_color_info: Option<ColorInformation>,
    rotation: Option<ImageRotation>,
    mirror: Option<ImageMirror>,
    clean_aperture: Option<CleanAperture>,
    pre_transforms: TryVec<InternalItemTransform>,
    layering: ItemLayering,
}

fn extract_source_unit<'a>(
    meta: &'a AvifInternalMeta,
    chain_outer_to_inner: &[u32],
    tracker: &ResourceTracker<'_>,
    index: &MetaIndex<'a>,
    state: &mut IlocResolveState<'a>,
) -> Result<ExtractedSourceUnit> {
    let target_id = *chain_outer_to_inner
        .last()
        .ok_or_else(|| at!(Error::InvalidData("empty item chain")))?;
    let target_type = find_item_type(meta, target_id)
        .ok_or_else(|| at!(Error::InvalidData("item not found in iinf box")))?;
    let is_grid = target_type == b"grid";

    let explicit_grid_prop = if is_grid {
        chain_outer_to_inner.iter().find_map(|&id| {
            meta.properties.iter().find_map(|prop| {
                if prop.item_id == id
                    && let ItemProperty::ImageGrid(grid) = &prop.property
                {
                    Some(grid.clone())
                } else {
                    None
                }
            })
        })
    } else {
        None
    };

    let primary = if is_grid && explicit_grid_prop.is_some() {
        try_get_item_extents_with_state(meta, target_id, state)?.unwrap_or_default()
    } else {
        get_item_extents_with_state(meta, target_id, state)?
    };

    let alpha_item_id = find_chain_auxl(meta, chain_outer_to_inner, |urn| {
        urn == b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha"
    });
    let (alpha, alpha_target_id) = if let Some(aid) = alpha_item_id {
        let a_chain = unwrap_iden_chain(meta, aid)?;
        let a_target = *a_chain.last().unwrap_or(&aid);
        (
            Some(get_item_extents_with_state(meta, a_target, state)?),
            Some(a_target),
        )
    } else {
        (None, None)
    };

    let premultiplied_alpha = alpha_item_id.is_some_and(|alpha_id| {
        chain_outer_to_inner.iter().any(|&src_id| {
            meta.item_references.iter().any(|iref| {
                iref.from_item_id == src_id
                    && iref.to_item_id == alpha_id
                    && iref.item_type == b"prem"
            })
        })
    });

    let mut tile_ids = TryVec::new();
    let mut tiles = TryVec::new();
    let mut alpha_tiles = TryVec::new();
    let mut tile_layerings = TryVec::new();
    let mut first_tile_spatial_extents = None;
    let mut first_tile_av1_config = None;

    if is_grid {
        let tiles_with_index = index.dimg_refs_for(target_id);
        tracker.validate_grid_tiles(tiles_with_index.len() as u32)?;

        for &(_, _, tile_id) in tiles_with_index {
            tiles
                .push(get_item_extents_with_state(meta, tile_id, state)?)
                .map_err(|e| at!(Error::from(e)))?;
            tile_ids.push(tile_id).map_err(|e| at!(Error::from(e)))?;
            tile_layerings
                .push(find_item_layering(meta, tile_id))
                .map_err(|e| at!(Error::from(e)))?;
        }

        if let Some(a_target) = alpha_target_id
            && find_item_type(meta, a_target).is_some_and(|t| t == b"grid")
        {
            let alpha_with_idx = index.dimg_refs_for(a_target);
            tracker.validate_grid_tiles(alpha_with_idx.len() as u32)?;
            for &(_, _, a_tile_id) in alpha_with_idx {
                alpha_tiles
                    .push(get_item_extents_with_state(meta, a_tile_id, state)?)
                    .map_err(|e| at!(Error::from(e)))?;
            }
        } else if !tile_ids.is_empty() {
            let mut per_tile: TryVec<ItemExtents> = TryVec::new();
            let mut all_present = true;
            for &tile_id in tile_ids.iter() {
                let tile_alpha_id = find_chain_auxl(meta, &[tile_id], |urn| {
                    urn == b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha"
                });
                if let Some(aid) = tile_alpha_id {
                    per_tile
                        .push(get_item_extents_with_state(meta, aid, state)?)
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

        for &tile_id in tile_ids.iter() {
            for prop in meta.properties.iter() {
                if prop.item_id == tile_id {
                    match &prop.property {
                        ItemProperty::Rotation(_)
                        | ItemProperty::Mirror(_)
                        | ItemProperty::CleanAperture(_) => {
                            warn!(
                                "grid tile {} has a transformative property (irot/imir/clap), violating AVIF spec",
                                tile_id
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let find_target_then_chain = |pred: &dyn Fn(&ItemProperty) -> bool| -> Option<&ItemProperty> {
        chain_outer_to_inner.iter().rev().find_map(|&id| {
            meta.properties
                .iter()
                .find(|p| p.item_id == id && pred(&p.property))
                .map(|p| &p.property)
        })
    };

    let spatial_extents = find_target_then_chain(&|p| matches!(p, ItemProperty::ImageSpatialExtents(_)))
        .and_then(|p| match p {
            ItemProperty::ImageSpatialExtents(e) => Some(*e),
            _ => None,
        });
    if !is_grid && let Some(e) = spatial_extents {
        tracker.validate_total_megapixels(e.width, e.height)?;
    }

    let av1_config = chain_outer_to_inner
        .iter()
        .find_map(|&id| {
            meta.properties.iter().find_map(|p| {
                if p.item_id == id
                    && let ItemProperty::AV1Config(c) = &p.property
                {
                    Some(c.clone())
                } else {
                    None
                }
            })
        })
        .or_else(|| first_tile_av1_config.clone());
    let (color_info, nclx_color_info) = chain_color_properties(meta, chain_outer_to_inner);
    let ResolvedChainTransforms {
        clean_aperture,
        rotation,
        mirror,
        pre_transforms,
    } = collect_chain_transforms(meta, chain_outer_to_inner)?;

    let mut layering = ItemLayering::default();
    for &id in chain_outer_to_inner {
        let l = find_item_layering(meta, id);
        if layering.operating_point.is_none() {
            layering.operating_point = l.operating_point;
        }
        if layering.layer_selector.is_none() {
            layering.layer_selector = l.layer_selector;
        }
        if layering.layered_image_indexing.is_none() {
            layering.layered_image_indexing = l.layered_image_indexing;
        }
    }

    Ok(ExtractedSourceUnit {
        primary,
        alpha,
        alpha_item_id,
        premultiplied_alpha,
        is_grid,
        tiles,
        alpha_tiles,
        tile_layerings,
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
        pre_transforms,
        layering,
    })
}

/// Extract all item extents and properties from an already-parsed `meta` box
/// without touching any `mdat` bytes.
#[cfg(test)]
pub(crate) fn extract_meta_items(
    meta: &AvifInternalMeta,
    tracker: &ResourceTracker<'_>,
) -> Result<ExtractedMeta> {
    extract_meta_items_with_bounds(meta, tracker, ExtentBounds::default())
}

/// Extract all item extents and properties from an already-parsed `meta` box
/// with optional known `mdat` / `idat` payload bounds for clamping open-ended extents.
pub(crate) fn extract_meta_items_with_bounds(
    meta: &AvifInternalMeta,
    tracker: &ResourceTracker<'_>,
    bounds: ExtentBounds<'_>,
) -> Result<ExtractedMeta> {
    let index = MetaIndex::new(meta)?;
    let mut state = IlocResolveState::new(meta, bounds)?;
    let primary_chain = unwrap_iden_chain(meta, meta.primary_item_id)?;
    let target_id = *primary_chain
        .last()
        .ok_or_else(|| at!(Error::InvalidData("empty primary chain")))?;
    let target_type = find_item_type(meta, target_id)
        .ok_or_else(|| at!(Error::InvalidData("primary_item_id not present in iinf box")))?;

    let is_overlay = target_type == b"iovl";

    let (
        primary,
        alpha,
        alpha_item_id,
        premultiplied_alpha,
        is_grid,
        tiles,
        alpha_tiles,
        tile_layerings,
        overlay_layers,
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
        pre_transforms,
        layering,
    ) = if is_overlay {
        let primary = get_item_extents_with_state(meta, target_id, &mut state)?;
        let alpha_item_id = find_chain_auxl(meta, &primary_chain, |urn| {
            urn == b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha"
        });
        let alpha = if let Some(aid) = alpha_item_id {
            let a_chain = unwrap_iden_chain(meta, aid)?;
            Some(get_item_extents_with_state(
                meta,
                *a_chain.last().unwrap_or(&aid),
                &mut state,
            )?)
        } else {
            None
        };
        let premultiplied_alpha = alpha_item_id.is_some_and(|alpha_id| {
            primary_chain.iter().any(|&src_id| {
                meta.item_references.iter().any(|iref| {
                    iref.from_item_id == src_id
                        && iref.to_item_id == alpha_id
                        && iref.item_type == b"prem"
                })
            })
        });

        let layers_with_index = index.dimg_refs_for(target_id);
        if layers_with_index.is_empty() {
            return Err(at!(Error::InvalidData(
                "iovl item must have at least one dimg layer reference",
            )));
        }
        tracker.validate_grid_tiles(layers_with_index.len() as u32)?;

        let mut overlay_layers = TryVec::new();
        for &(_, _, layer_id) in layers_with_index {
            let layer_chain = unwrap_iden_chain(meta, layer_id)?;
            let layer_target = *layer_chain.last().unwrap_or(&layer_id);
            let layer_type = find_item_type(meta, layer_target).ok_or_else(|| {
                at!(Error::InvalidData("iovl layer item not found in iinf"))
            })?;
            if layer_type != b"av01" && layer_type != b"grid" {
                return Err(at!(Error::Unsupported(
                    "iovl layer must be an av01, grid, or iden item",
                )));
            }
            let unit = extract_source_unit(meta, &layer_chain, tracker, &index, &mut state)?;
            overlay_layers
                .push(ExtractedOverlayLayer {
                    primary: unit.primary,
                    alpha: unit.alpha,
                    premultiplied_alpha: unit.premultiplied_alpha,
                    is_grid: unit.is_grid,
                    tiles: unit.tiles,
                    alpha_tiles: unit.alpha_tiles,
                    tile_layerings: unit.tile_layerings,
                    explicit_grid_prop: unit.explicit_grid_prop,
                    first_tile_spatial_extents: unit.first_tile_spatial_extents,
                    first_tile_av1_config: unit.first_tile_av1_config,
                    spatial_extents: unit.spatial_extents,
                    av1_config: unit.av1_config,
                    color_info: unit.color_info,
                    nclx_color_info: unit.nclx_color_info,
                    rotation: unit.rotation,
                    mirror: unit.mirror,
                    clean_aperture: unit.clean_aperture,
                    pre_transforms: unit.pre_transforms,
                    layering: unit.layering,
                })
                .map_err(|e| at!(Error::from(e)))?;
        }

        let spatial_extents = primary_chain.iter().rev().find_map(|&id| {
            meta.properties.iter().find_map(|p| {
                if p.item_id == id
                    && let ItemProperty::ImageSpatialExtents(e) = &p.property
                {
                    Some(*e)
                } else {
                    None
                }
            })
        });
        if let Some(e) = spatial_extents {
            tracker.validate_total_megapixels(e.width, e.height)?;
        }
        let (mut color_info, mut nclx_color_info) = chain_color_properties(meta, &primary_chain);
        if color_info.is_none() || nclx_color_info.is_none() {
            for layer in overlay_layers.iter() {
                if let Some(ref c) = layer.color_info {
                    retain_color_property(&mut color_info, &mut nclx_color_info, c.clone());
                }
                if let Some(ref c) = layer.nclx_color_info {
                    retain_color_property(&mut color_info, &mut nclx_color_info, c.clone());
                }
                if color_info.is_some() && nclx_color_info.is_some() {
                    break;
                }
            }
        }
        let av1_config = overlay_layers.iter().find_map(|l| {
            l.av1_config
                .clone()
                .or_else(|| l.first_tile_av1_config.clone())
        });
        let ResolvedChainTransforms {
            clean_aperture,
            rotation,
            mirror,
            pre_transforms,
        } = collect_chain_transforms(meta, &primary_chain)?;

        (
            primary,
            alpha,
            alpha_item_id,
            premultiplied_alpha,
            false,
            TryVec::new(),
            TryVec::new(),
            TryVec::new(),
            overlay_layers,
            None,
            None,
            None,
            spatial_extents,
            av1_config,
            color_info,
            nclx_color_info,
            rotation,
            mirror,
            clean_aperture,
            pre_transforms,
            find_item_layering(meta, meta.primary_item_id),
        )
    } else if target_type == b"av01" || target_type == b"grid" {
        let unit = extract_source_unit(meta, &primary_chain, tracker, &index, &mut state)?;
        (
            unit.primary,
            unit.alpha,
            unit.alpha_item_id,
            unit.premultiplied_alpha,
            unit.is_grid,
            unit.tiles,
            unit.alpha_tiles,
            unit.tile_layerings,
            TryVec::new(),
            unit.explicit_grid_prop,
            unit.first_tile_spatial_extents,
            unit.first_tile_av1_config,
            unit.spatial_extents,
            unit.av1_config,
            unit.color_info,
            unit.nclx_color_info,
            unit.rotation,
            unit.mirror,
            unit.clean_aperture,
            unit.pre_transforms,
            unit.layering,
        )
    } else {
        return Err(at!(Error::Unsupported(
            "primary item type is not av01, grid, iden, or iovl",
        )));
    };

    // Depth auxiliary item linked to primary (or unwrapped source) via `auxl`.
    let depth_item_id = find_chain_auxl(meta, &primary_chain, is_depth_auxiliary_urn);
    let (depth_item, depth_width, depth_height, depth_av1_config, depth_color_info) =
        if let Some(depth_id) = depth_item_id {
            if alpha_item_id == Some(depth_id) {
                (None, 0, 0, None, None)
            } else {
                let extents = get_item_extents_with_state(meta, depth_id, &mut state)?;
                let dims = meta.properties.iter().find_map(|p| {
                    if p.item_id == depth_id
                        && let ItemProperty::ImageSpatialExtents(e) = &p.property
                    {
                        Some((e.width, e.height))
                    } else {
                        None
                    }
                });
                let (w, h) = dims.unwrap_or((0, 0));
                let av1c = meta.properties.iter().find_map(|p| {
                    if p.item_id == depth_id
                        && let ItemProperty::AV1Config(c) = &p.property
                    {
                        Some(c.clone())
                    } else {
                        None
                    }
                });
                let colr = meta.properties.iter().find_map(|p| {
                    if p.item_id == depth_id
                        && let ItemProperty::ColorInformation(c) = &p.property
                    {
                        Some(c.clone())
                    } else {
                        None
                    }
                });
                (Some(extents), w, h, av1c, colr)
            }
        } else {
            (None, 0, 0, None, None)
        };

    // EXIF / XMP items linked via `cdsc` to primary or any item in primary chain.
    let mut exif_item = None;
    let mut xmp_item = None;
    for iref in meta.item_references.iter() {
        if iref.item_type != b"cdsc" || !primary_chain.contains(&iref.to_item_id) {
            continue;
        }
        let desc_item_id = iref.from_item_id;
        let Some(info) = meta.item_infos.iter().find(|i| i.item_id == desc_item_id) else {
            continue;
        };
        if info.item_type == b"Exif" && exif_item.is_none() {
            exif_item = try_get_item_extents_with_state(meta, desc_item_id, &mut state)?;
        } else if info.is_xmp && xmp_item.is_none() {
            xmp_item = try_get_item_extents_with_state(meta, desc_item_id, &mut state)?;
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
            let inputs = index.dimg_refs_for(tmap_id);

            if inputs.len() >= 2 && primary_chain.contains(&inputs[0].2) {
                let gmap_item_id = inputs[1].2;
                let tmap_extents = get_item_extents_with_state(meta, tmap_id, &mut state)?;
                let gmap_extents = get_item_extents_with_state(meta, gmap_item_id, &mut state)?;
                let alt_color = meta.properties.iter().find_map(|p| {
                    if p.item_id == tmap_id
                        && let ItemProperty::ColorInformation(c) = &p.property
                    {
                        Some(c.clone())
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

    let chain_prop = |pred: &dyn Fn(&ItemProperty) -> bool| -> Option<&ItemProperty> {
        primary_chain.iter().find_map(|&id| {
            meta.properties
                .iter()
                .find(|p| p.item_id == id && pred(&p.property))
                .map(|p| &p.property)
        })
    };

    let pixel_aspect_ratio = chain_prop(&|p| matches!(p, ItemProperty::PixelAspectRatio(_)))
        .and_then(|p| match p {
            ItemProperty::PixelAspectRatio(v) => Some(*v),
            _ => None,
        });
    let content_light_level = chain_prop(&|p| matches!(p, ItemProperty::ContentLightLevel(_)))
        .and_then(|p| match p {
            ItemProperty::ContentLightLevel(v) => Some(*v),
            _ => None,
        });
    let mastering_display =
        chain_prop(&|p| matches!(p, ItemProperty::MasteringDisplayColourVolume(_))).and_then(|p| {
            match p {
                ItemProperty::MasteringDisplayColourVolume(v) => Some(*v),
                _ => None,
            }
        });
    let content_colour_volume =
        chain_prop(&|p| matches!(p, ItemProperty::ContentColourVolume(_))).and_then(|p| match p {
            ItemProperty::ContentColourVolume(v) => Some(*v),
            _ => None,
        });
    let ambient_viewing =
        chain_prop(&|p| matches!(p, ItemProperty::AmbientViewingEnvironment(_))).and_then(|p| {
            match p {
                ItemProperty::AmbientViewingEnvironment(v) => Some(*v),
                _ => None,
            }
        });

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
        is_overlay,
        tiles,
        alpha_tiles,
        tile_layerings,
        overlay_layers,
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
        pre_transforms,
        pixel_aspect_ratio,
        content_light_level,
        mastering_display,
        content_colour_volume,
        ambient_viewing,
        operating_point: layering.operating_point,
        layer_selector: layering.layer_selector,
        layered_image_indexing: layering.layered_image_indexing,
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

// ============================================================================
// `meta` box container & item-graph box parsers
// ============================================================================

/// Parse a top-level `meta` box (requires `pitm` and copies `idat`).
pub(crate) fn read_avif_meta(
    src: &mut BMFFBox<'_, '_>,
    options: &ParseOptions,
) -> Result<AvifInternalMeta> {
    read_avif_meta_scoped_inner(src, options, true, true, None)
}

/// Parse a top-level `meta` box without copying `idat` payload bytes.
pub(crate) fn read_avif_meta_sparse(
    src: &mut BMFFBox<'_, '_>,
    options: &ParseOptions,
) -> Result<AvifInternalMeta> {
    read_avif_meta_scoped_inner(src, options, true, false, None)
}

/// Track-local `meta` need not identify a primary image; its descriptive items
/// belong to the track. Keep primary-image validation for the top-level `meta`.
#[cfg(test)]
pub(crate) fn read_avif_meta_scoped(
    src: &mut BMFFBox<'_, '_>,
    options: &ParseOptions,
    require_primary: bool,
) -> Result<AvifInternalMeta> {
    read_avif_meta_scoped_inner(src, options, require_primary, true, None)
}

/// Track-local `meta` parser that reserves retained `idat` bytes on `tracker`
/// before allocating the `idat` buffer.
pub(crate) fn read_avif_meta_scoped_tracked(
    src: &mut BMFFBox<'_, '_>,
    options: &ParseOptions,
    require_primary: bool,
    tracker: Option<&mut ResourceTracker<'_>>,
) -> Result<AvifInternalMeta> {
    read_avif_meta_scoped_inner(src, options, require_primary, true, tracker)
}

fn read_avif_meta_scoped_inner(
    src: &mut BMFFBox<'_, '_>,
    options: &ParseOptions,
    require_primary: bool,
    copy_idat: bool,
    mut tracker: Option<&mut ResourceTracker<'_>>,
) -> Result<AvifInternalMeta> {
    let version = read_fullbox_version_no_flags(src, options)?;

    if version != 0 {
        return Err(at!(Error::Unsupported("unsupported meta version")));
    }

    let mut primary_item_id = None;
    let mut item_infos = None;
    let mut iloc_items = None;
    let mut item_references = TryVec::new();
    let mut properties = TryVec::new();
    let mut idat = None;
    let mut saw_idat = false;
    let mut entity_groups = TryVec::new();

    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        match b.head.name {
            BoxType::ItemInfoBox => {
                if item_infos.is_some() {
                    return Err(at!(Error::InvalidData(
                        "There should be zero or one iinf boxes per ISO 14496-12:2015 § 8.11.6.1"
                    )));
                }
                item_infos = Some(read_iinf(&mut b, options)?);
            }
            BoxType::ItemLocationBox => {
                if iloc_items.is_some() {
                    return Err(at!(Error::InvalidData(
                        "There should be zero or one iloc boxes per ISO 14496-12:2015 § 8.11.3.1"
                    )));
                }
                iloc_items = Some(read_iloc(&mut b, options)?);
            }
            BoxType::PrimaryItemBox => {
                if primary_item_id.is_some() {
                    return Err(at!(Error::InvalidData(
                        "There should be zero or one iloc boxes per ISO 14496-12:2015 § 8.11.4.1"
                    )));
                }
                primary_item_id = Some(read_pitm(&mut b, options)?);
            }
            BoxType::ImageReferenceBox => {
                item_references
                    .append(&mut read_iref(&mut b, options)?)
                    .map_err(|e| at!(Error::from(e)))?;
            }
            BoxType::ImagePropertiesBox => {
                properties = read_iprp(&mut b, options)?;
            }
            BoxType::ItemDataBox => {
                if saw_idat {
                    return Err(at!(Error::InvalidData(
                        "There should be zero or one idat boxes"
                    )));
                }
                saw_idat = true;
                if copy_idat {
                    let idat_size = b.bytes_left();
                    let buf = if let Some(t) = tracker.as_deref_mut() {
                        t.reserve(idat_size)?;
                        let v = b
                            .read_into_try_vec_with_prealloc(idat_size)
                            .map_err(|e| at!(Error::from(e)))?;
                        let actual = v.len() as u64;
                        if actual < idat_size {
                            t.release(idat_size - actual);
                        }
                        v
                    } else {
                        b.read_into_try_vec().map_err(|e| at!(Error::from(e)))?
                    };
                    idat = Some(buf);
                } else {
                    skip_box_content(&mut b)?;
                }
            }
            BoxType::GroupsListBox => {
                entity_groups
                    .append(&mut read_grpl(&mut b)?)
                    .map_err(|e| at!(Error::from(e)))?;
            }
            BoxType::HandlerBox => {
                let hdlr = read_hdlr(&mut b)?;
                if hdlr.handler_type != b"pict" {
                    warn!("hdlr handler_type: {}", hdlr.handler_type);
                    return Err(at!(Error::InvalidData(
                        "meta handler_type must be 'pict' for AVIF"
                    )));
                }
            }
            _ => skip_box_content(&mut b)?,
        }

        check_parser_state(&b.head, &b.content)?;
    }

    let primary_item_id = if require_primary {
        primary_item_id.ok_or_else(|| {
            at!(Error::InvalidData(
                "Required pitm box not present in meta box"
            ))
        })?
    } else {
        primary_item_id.unwrap_or(0)
    };

    let item_infos = item_infos.ok_or_else(|| at!(Error::InvalidData("iinf missing")))?;

    if require_primary {
        let item_info = item_infos
            .iter()
            .find(|x| x.item_id == primary_item_id)
            .ok_or_else(|| at!(Error::InvalidData("primary_item_id not present in iinf box")))?;
        // A top-level primary item must be a coded image (`av01`) or supported
        // derived item (`grid`, `iden`, `iovl`).
        if item_info.item_type != b"av01"
            && item_info.item_type != b"grid"
            && item_info.item_type != b"iden"
            && item_info.item_type != b"iovl"
        {
            warn!("primary_item_id type: {}", item_info.item_type);
            return Err(at!(Error::InvalidData(
                "primary_item_id type is not av01, grid, iden, or iovl"
            )));
        }

        check_essential_property_scope(primary_item_id, &properties, &item_references)?;
    }

    Ok(AvifInternalMeta {
        properties,
        item_references,
        primary_item_id,
        iloc_items: iloc_items.ok_or_else(|| at!(Error::InvalidData("iloc missing")))?,
        item_infos,
        idat,
        entity_groups,
    })
}

/// Reject when an *unsupported essential* property hangs off an item the
/// decode actually consumes (imazen/zenavif#56): the primary item and any
/// reachable `dimg` / `iloc` / `auxl` dependencies (covers `iden`, `iovl`,
/// `grid` tiles, and auxiliary alpha/depth items).
fn check_essential_property_scope(
    primary_item_id: u32,
    properties: &[AssociatedProperty],
    item_references: &[SingleItemTypeReferenceBox],
) -> Result<()> {
    if !properties
        .iter()
        .any(|p| p.essential && p.property == ItemProperty::Unsupported)
    {
        return Ok(());
    }
    let mut visited = TryVec::new();
    let mut queue = TryVec::new();
    visited
        .push(primary_item_id)
        .map_err(|e| at!(Error::from(e)))?;
    queue
        .push(primary_item_id)
        .map_err(|e| at!(Error::from(e)))?;

    let mut head = 0usize;
    while head < queue.len() {
        let cur = queue[head];
        head += 1;
        for iref in item_references {
            let next = if (iref.item_type == b"dimg" || iref.item_type == b"iloc")
                && iref.from_item_id == cur
            {
                Some(iref.to_item_id)
            } else if iref.item_type == b"auxl" && iref.to_item_id == cur {
                Some(iref.from_item_id)
            } else {
                None
            };
            if let Some(next_id) = next
                && !visited.contains(&next_id)
            {
                if visited.len() >= MAX_ITEM_GRAPH_NODES {
                    return Err(at!(Error::InvalidData(
                        "item reference graph exceeds node limit",
                    )));
                }
                visited.push(next_id).map_err(|e| at!(Error::from(e)))?;
                queue.push(next_id).map_err(|e| at!(Error::from(e)))?;
            }
        }
    }

    for p in properties {
        if p.essential && p.property == ItemProperty::Unsupported && visited.contains(&p.item_id)
        {
            return Err(at!(Error::Unsupported(
                "unsupported property marked as essential",
            )));
        }
    }
    Ok(())
}

/// Parse a Handler Reference Box (`hdlr`), ISO 14496-12:2015 § 8.4.3.
pub(crate) fn read_hdlr(src: &mut BMFFBox<'_, '_>) -> Result<HandlerBox> {
    let (_version, _flags) = read_fullbox_extra(src)?;
    skip(src, 4)?;
    let handler_type = be_u32(src)?;
    skip_box_remain(src)?;
    Ok(HandlerBox {
        handler_type: FourCC::from(handler_type),
    })
}

/// Parse a Primary Item Box (`pitm`), ISO 14496-12:2015 § 8.11.4.
fn read_pitm(src: &mut BMFFBox<'_, '_>, options: &ParseOptions) -> Result<u32> {
    let version = read_fullbox_version_no_flags(src, options)?;

    let item_id = match version {
        0 => be_u16(src)?.into(),
        1 => be_u32(src)?,
        _ => return Err(at!(Error::Unsupported("unsupported pitm version"))),
    };

    Ok(item_id)
}

/// Parse an Item Information Box (`iinf`), ISO 14496-12:2015 § 8.11.6.
fn read_iinf(src: &mut BMFFBox<'_, '_>, options: &ParseOptions) -> Result<TryVec<ItemInfoEntry>> {
    let version = read_fullbox_version_no_flags(src, options)?;

    match version {
        0 | 1 => (),
        _ => return Err(at!(Error::Unsupported("unsupported iinf version"))),
    }

    let entry_count = if version == 0 {
        be_u16(src)?.to_usize()
    } else {
        be_u32(src)?.to_usize()
    };
    let mut item_infos =
        TryVec::with_capacity(entry_count.min(4096)).map_err(|e| at!(Error::from(e)))?;

    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        if b.head.name != BoxType::ItemInfoEntry {
            return Err(at!(Error::InvalidData(
                "iinf box should contain only infe boxes"
            )));
        }

        item_infos
            .push(read_infe(&mut b)?)
            .map_err(|e| at!(Error::from(e)))?;

        check_parser_state(&b.head, &b.content)?;
    }

    Ok(item_infos)
}

/// Parse an Item Info Entry (`infe`), ISO 14496-12:2015 § 8.11.6.2.
fn read_infe(src: &mut BMFFBox<'_, '_>) -> Result<ItemInfoEntry> {
    let (version, _) = read_fullbox_extra(src)?;

    let item_id = match version {
        2 => be_u16(src)?.into(),
        3 => be_u32(src)?,
        _ => return Err(at!(Error::Unsupported("unsupported version in 'infe' box"))),
    };

    let item_protection_index = be_u16(src)?;

    if item_protection_index != 0 {
        return Err(at!(Error::Unsupported(
            "protected items (infe.item_protection_index != 0) are not supported"
        )));
    }

    let item_type = FourCC::from(be_u32(src)?);
    debug!("infe item_id {item_id} item_type: {item_type}");

    let mut is_xmp = false;
    if item_type == b"mime" {
        let fields = src.read_into_try_vec().map_err(|e| at!(Error::from(e)))?;
        let name_end = fields
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| at!(Error::InvalidData("unterminated MIME item name")))?;
        let content = &fields[name_end + 1..];
        let end = content
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| at!(Error::InvalidData("unterminated MIME content type")))?;
        is_xmp = &content[..end] == b"application/rdf+xml";
    } else {
        skip_box_remain(src)?;
    }

    Ok(ItemInfoEntry {
        item_id,
        item_type,
        is_xmp,
    })
}

fn read_iref(
    src: &mut BMFFBox<'_, '_>,
    options: &ParseOptions,
) -> Result<TryVec<SingleItemTypeReferenceBox>> {
    let mut item_references = TryVec::new();
    let version = read_fullbox_version_no_flags(src, options)?;
    if version > 1 {
        return Err(at!(Error::Unsupported("iref version")));
    }

    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        let from_item_id = if version == 0 {
            be_u16(&mut b)?.into()
        } else {
            be_u32(&mut b)?
        };
        let reference_count = be_u16(&mut b)?;
        let bytes_per_ref: u64 = if version == 0 { 2 } else { 4 };
        if (reference_count as u64) * bytes_per_ref > b.bytes_left() {
            return Err(at!(Error::InvalidData(
                "iref reference_count exceeds remaining box bytes",
            )));
        }
        for reference_index in 0..reference_count {
            let to_item_id = if version == 0 {
                be_u16(&mut b)?.into()
            } else {
                be_u32(&mut b)?
            };
            if from_item_id == to_item_id {
                return Err(at!(Error::InvalidData(
                    "from_item_id and to_item_id must be different"
                )));
            }
            item_references
                .push(SingleItemTypeReferenceBox {
                    item_type: b.head.name.into(),
                    from_item_id,
                    to_item_id,
                    reference_index,
                })
                .map_err(|e| at!(Error::from(e)))?;
        }
        check_parser_state(&b.head, &b.content)?;
    }
    Ok(item_references)
}

/// Parse an Item Location Box (`iloc`), ISO 14496-12:2015 § 8.11.3.
fn read_iloc(
    src: &mut BMFFBox<'_, '_>,
    options: &ParseOptions,
) -> Result<TryVec<ItemLocationBoxItem>> {
    let version: IlocVersion = read_fullbox_version_no_flags(src, options)?.try_into()?;

    let iloc = src.read_into_try_vec().map_err(|e| at!(Error::from(e)))?;
    let mut iloc = BitReader::new(&iloc);

    let offset_size: IlocFieldSize = iloc
        .read_u8(4)
        .map_err(|e| at!(Error::from(e)))?
        .try_into()?;
    let length_size: IlocFieldSize = iloc
        .read_u8(4)
        .map_err(|e| at!(Error::from(e)))?
        .try_into()?;
    let base_offset_size: IlocFieldSize = iloc
        .read_u8(4)
        .map_err(|e| at!(Error::from(e)))?
        .try_into()?;

    let index_size: Option<IlocFieldSize> = match version {
        IlocVersion::One | IlocVersion::Two => Some(
            iloc.read_u8(4)
                .map_err(|e| at!(Error::from(e)))?
                .try_into()?,
        ),
        IlocVersion::Zero => {
            let _reserved = iloc.read_u8(4).map_err(|e| at!(Error::from(e)))?;
            None
        }
    };

    let item_count = match version {
        IlocVersion::Zero | IlocVersion::One => iloc.read_u32(16).map_err(|e| at!(Error::from(e)))?,
        IlocVersion::Two => iloc.read_u32(32).map_err(|e| at!(Error::from(e)))?,
    };

    let extent_bits = index_size.as_ref().map_or(0u64, |s| u64::from(s.to_bits()))
        + u64::from(offset_size.to_bits())
        + u64::from(length_size.to_bits());
    let extent_budget = if extent_bits == 0 {
        iloc.remaining() / 8
    } else {
        u64::MAX
    };
    let mut total_extents = 0u64;

    let mut items = TryVec::with_capacity(item_count.to_usize().min(4096))
        .map_err(|e| at!(Error::from(e)))?;

    for _ in 0..item_count {
        let item_id = match version {
            IlocVersion::Zero | IlocVersion::One => {
                iloc.read_u32(16).map_err(|e| at!(Error::from(e)))?
            }
            IlocVersion::Two => iloc.read_u32(32).map_err(|e| at!(Error::from(e)))?,
        };

        let construction_method = match version {
            IlocVersion::Zero => ConstructionMethod::File,
            IlocVersion::One | IlocVersion::Two => {
                let _reserved = iloc.read_u16(12).map_err(|e| at!(Error::from(e)))?;
                match iloc.read_u16(4).map_err(|e| at!(Error::from(e)))? {
                    0 => ConstructionMethod::File,
                    1 => ConstructionMethod::Idat,
                    2 => ConstructionMethod::Item,
                    _ => {
                        return Err(at!(Error::InvalidData(
                            "construction_method is taken from the set 0, 1 or 2 per ISO 14496-12:2015 § 8.11.3.3"
                        )));
                    }
                }
            }
        };

        let data_reference_index = iloc.read_u16(16).map_err(|e| at!(Error::from(e)))?;

        if data_reference_index != 0 {
            return Err(at!(Error::Unsupported(
                "external file references (iloc.data_reference_index != 0) are not supported"
            )));
        }

        let base_offset = iloc
            .read_u64(base_offset_size.to_bits())
            .map_err(|e| at!(Error::from(e)))?;
        let extent_count = iloc.read_u16(16).map_err(|e| at!(Error::from(e)))?;

        if extent_count < 1 {
            return Err(at!(Error::InvalidData(
                "extent_count must have a value 1 or greater per ISO 14496-12:2015 § 8.11.3.3"
            )));
        }

        total_extents = total_extents
            .checked_add(u64::from(extent_count))
            .ok_or_else(|| at!(Error::InvalidData("iloc extent count overflow")))?;
        if total_extents > extent_budget {
            return Err(at!(Error::InvalidData(
                "iloc extent_count is not credible for the box size",
            )));
        }

        let mut extents = TryVec::with_capacity(extent_count.to_usize().min(1024))
            .map_err(|e| at!(Error::from(e)))?;

        for _ in 0..extent_count {
            let extent_index = match &index_size {
                None | Some(IlocFieldSize::Zero) => None,
                Some(index_size) => Some(
                    iloc.read_u64(index_size.to_bits())
                        .map_err(|e| at!(Error::from(e)))?,
                ),
            };

            let extent_offset = iloc
                .read_u64(offset_size.to_bits())
                .map_err(|e| at!(Error::from(e)))?;
            let extent_length = iloc
                .read_u64(length_size.to_bits())
                .map_err(|e| at!(Error::from(e)))?;

            let start = base_offset
                .checked_add(extent_offset)
                .ok_or_else(|| at!(Error::InvalidData("offset calculation overflow")))?;
            let extent_range = if extent_length == 0 {
                ExtentRange::ToEnd(RangeFrom { start })
            } else {
                let end = start
                    .checked_add(extent_length)
                    .ok_or_else(|| at!(Error::InvalidData("end calculation overflow")))?;
                ExtentRange::WithLength(Range { start, end })
            };

            extents
                .push(ItemLocationBoxExtent {
                    extent_index,
                    extent_range,
                })
                .map_err(|e| at!(Error::from(e)))?;
        }

        items
            .push(ItemLocationBoxItem {
                item_id,
                construction_method,
                extents,
            })
            .map_err(|e| at!(Error::from(e)))?;
    }

    if iloc.remaining() == 0 {
        Ok(items)
    } else {
        Err(at!(Error::InvalidData("invalid iloc size")))
    }
}

/// Parse a `GroupsListBox` (`grpl`), ISO 14496-12:2024 § 8.15.3.
fn read_grpl(src: &mut BMFFBox<'_, '_>) -> Result<TryVec<EntityGroup>> {
    let mut groups = TryVec::new();
    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        let group_type = FourCC::from(u32::from(b.head.name));
        let _version = b.read_u8().map_err(|e| at!(Error::from(e)))?;
        let mut flags_buf = [0u8; 3];
        b.read_exact(&mut flags_buf)
            .map_err(|e| at!(Error::from(e)))?;

        let group_id = be_u32(&mut b)?;
        let num_entities = be_u32(&mut b)?;
        if (num_entities as u64) * 4 > b.bytes_left() {
            return Err(at!(Error::InvalidData(
                "grpl num_entities exceeds remaining box bytes",
            )));
        }

        let mut entity_ids = TryVec::new();
        for _ in 0..num_entities {
            entity_ids
                .push(be_u32(&mut b)?)
                .map_err(|e| at!(Error::from(e)))?;
        }

        groups
            .push(EntityGroup {
                group_type,
                group_id,
                entity_ids,
            })
            .map_err(|e| at!(Error::from(e)))?;

        skip_box_remain(&mut b)?;
        check_parser_state(&b.head, &b.content)?;
    }
    Ok(groups)
}

// ============================================================================
// `iprp` / `ipco` / `ipma` & property boxes
// ============================================================================

/// Properties that MUST be marked essential when associated with an item.
/// See AVIF § 2.3.2.1.1 (a1op), HEIF § 6.5.11.1 (lsel), MIAF § 7.3.9 (clap, irot, imir).
const MUST_BE_ESSENTIAL: &[&[u8; 4]] = &[b"a1op", b"lsel", b"clap", b"irot", b"imir"];

/// Properties that MUST NOT be marked essential when associated with an item.
/// See AVIF § 2.3.2.3.2 (a1lx).
const MUST_NOT_BE_ESSENTIAL: &[&[u8; 4]] = &[b"a1lx"];

fn read_iprp(src: &mut BMFFBox<'_, '_>, options: &ParseOptions) -> Result<TryVec<AssociatedProperty>> {
    let mut iter = src.box_iter();
    let mut properties = TryVec::new();
    let mut associations = TryVec::new();

    while let Some(mut b) = iter.next_box()? {
        match b.head.name {
            BoxType::ItemPropertyContainerBox => {
                properties = read_ipco(&mut b, options)?;
            }
            BoxType::ItemPropertyAssociationBox => {
                associations = read_ipma(&mut b)?;
            }
            _ => skip_box_remain(&mut b)?,
        }
    }

    let mut associated = TryVec::new();
    for a in associations {
        let index = match a.property_index {
            0 => {
                if a.essential {
                    return Err(at!(Error::InvalidData(
                        "ipma property_index 0 must not be marked essential",
                    )));
                }
                continue;
            }
            x => x as usize - 1,
        };

        let Some(entry) = properties.get(index) else {
            continue;
        };

        let is_supported = entry.property != ItemProperty::Unsupported;
        let fourcc_bytes = &entry.fourcc.value;

        if is_supported {
            if a.essential && MUST_NOT_BE_ESSENTIAL.contains(&fourcc_bytes) {
                warn!(
                    "item {} has {} marked essential (spec forbids it)",
                    a.item_id, entry.fourcc
                );
                if !options.lenient {
                    return Err(at!(Error::InvalidData(
                        "property must not be marked essential",
                    )));
                }
            }
            // Warned rather than rejected because `clap_irot_imir_non_essential.avif`
            // marks these non-essential; see `tests/parser_leniency_scope.rs`.
            if !a.essential && MUST_BE_ESSENTIAL.contains(&fourcc_bytes) {
                warn!(
                    "item {} has {} not marked essential (spec requires it)",
                    a.item_id, entry.fourcc
                );
            }

            associated
                .push(AssociatedProperty {
                    item_id: a.item_id,
                    property: entry
                        .property
                        .try_clone()
                        .map_err(|e| at!(Error::from(e)))?,
                    essential: a.essential,
                })
                .map_err(|e| at!(Error::from(e)))?;
        } else if a.essential {
            warn!(
                "item {} has unsupported property {} marked essential; item will be unusable",
                a.item_id, entry.fourcc
            );
            if !options.lenient {
                associated
                    .push(AssociatedProperty {
                        item_id: a.item_id,
                        property: ItemProperty::Unsupported,
                        essential: true,
                    })
                    .map_err(|e| at!(Error::from(e)))?;
            }
        }
    }
    Ok(associated)
}

fn read_ipma(src: &mut BMFFBox<'_, '_>) -> Result<TryVec<Association>> {
    let (version, flags) = read_fullbox_extra(src)?;

    let mut associations = TryVec::new();

    let entry_count = be_u32(src)?;
    let min_bytes_per_entry: u64 = if version == 0 { 3 } else { 5 };
    if (entry_count as u64) * min_bytes_per_entry > src.bytes_left() {
        return Err(at!(Error::InvalidData(
            "ipma entry_count exceeds remaining box bytes",
        )));
    }
    for _ in 0..entry_count {
        let item_id = if version == 0 {
            be_u16(src)?.into()
        } else {
            be_u32(src)?
        };
        let association_count = src.read_u8().map_err(|e| at!(Error::from(e)))?;
        for _ in 0..association_count {
            let num_association_bytes = if flags & 1 == 1 { 2 } else { 1 };
            let association = &mut [0; 2][..num_association_bytes];
            src.read_exact(association)
                .map_err(|e| at!(Error::from(e)))?;
            let mut association = BitReader::new(association);
            let essential = association.read_bool().map_err(|e| at!(Error::from(e)))?;
            let property_index = association
                .read_u16(
                    association
                        .remaining()
                        .try_into()
                        .map_err(|e| at!(Error::from(e)))?,
                )
                .map_err(|e| at!(Error::from(e)))?;
            associations
                .push(Association {
                    item_id,
                    essential,
                    property_index,
                })
                .map_err(|e| at!(Error::from(e)))?;
        }
    }
    Ok(associations)
}

fn read_ipco(
    src: &mut BMFFBox<'_, '_>,
    options: &ParseOptions,
) -> Result<TryVec<IndexedProperty>> {
    let mut properties = TryVec::new();

    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        let fourcc: FourCC = b.head.name.into();
        let prop = match b.head.name {
            BoxType::PixelInformationBox => ItemProperty::Channels(read_pixi(&mut b, options)?),
            BoxType::AuxiliaryTypeProperty => {
                ItemProperty::AuxiliaryType(read_auxc(&mut b, options)?)
            }
            BoxType::ImageSpatialExtentsBox => {
                ItemProperty::ImageSpatialExtents(read_ispe(&mut b, options)?)
            }
            BoxType::ImageGridBox => ItemProperty::ImageGrid(read_grid(&mut b, options)?),
            BoxType::AV1CodecConfigurationBox => ItemProperty::AV1Config(read_av1c(&mut b)?),
            BoxType::ColorInformationBox => match read_colr(&mut b) {
                Ok(colr) => ItemProperty::ColorInformation(colr),
                Err(_) => ItemProperty::Unsupported,
            },
            BoxType::ImageRotationBox => ItemProperty::Rotation(read_irot(&mut b)?),
            BoxType::ImageMirrorBox => ItemProperty::Mirror(read_imir(&mut b)?),
            BoxType::CleanApertureBox => ItemProperty::CleanAperture(read_clap(&mut b)?),
            BoxType::PixelAspectRatioBox => ItemProperty::PixelAspectRatio(read_pasp(&mut b)?),
            BoxType::ContentLightLevelBox => ItemProperty::ContentLightLevel(read_clli(&mut b)?),
            BoxType::MasteringDisplayColourVolumeBox => {
                ItemProperty::MasteringDisplayColourVolume(read_mdcv(&mut b)?)
            }
            BoxType::ContentColourVolumeBox => ItemProperty::ContentColourVolume(read_cclv(&mut b)?),
            BoxType::AmbientViewingEnvironmentBox => {
                ItemProperty::AmbientViewingEnvironment(read_amve(&mut b)?)
            }
            BoxType::OperatingPointSelectorBox => {
                ItemProperty::OperatingPointSelector(read_a1op(&mut b)?)
            }
            BoxType::LayerSelectorBox => ItemProperty::LayerSelector(read_lsel(&mut b)?),
            BoxType::AV1LayeredImageIndexingBox => {
                ItemProperty::AV1LayeredImageIndexing(read_a1lx(&mut b)?)
            }
            _ => {
                skip_box_remain(&mut b)?;
                ItemProperty::Unsupported
            }
        };
        properties
            .push(IndexedProperty {
                fourcc,
                property: prop,
            })
            .map_err(|e| at!(Error::from(e)))?;
    }
    Ok(properties)
}

/// Bit 0 marks the *extended* `pixi` form, which appends a payload after the
/// per-channel bit depths.
const PIXI_FLAG_EXTENDED: u32 = 1;

fn read_pixi(src: &mut BMFFBox<'_, '_>, options: &ParseOptions) -> Result<ArrayVec<u8, 16>> {
    let (version, flags) = read_fullbox_extra(src)?;
    let extended = flags == PIXI_FLAG_EXTENDED;
    if flags != 0 && !extended && !options.lenient {
        return Err(at!(Error::Unsupported("expected flags to be 0")));
    }
    if version != 0 {
        return Err(at!(Error::Unsupported("pixi version")));
    }

    let num_channels = usize::from(src.read_u8().map_err(|e| at!(Error::from(e)))?);
    let mut channels = ArrayVec::new();
    let clamped = num_channels.min(channels.capacity());
    channels.extend((0..clamped).map(|_| 0));
    src.read_exact(&mut channels)
        .map_err(|_| at!(Error::InvalidData("invalid num_channels")))?;

    if (extended || options.lenient) && src.bytes_left() > 0 {
        skip(src, src.bytes_left())?;
    }

    check_parser_state(&src.head, &src.content)?;
    Ok(channels)
}

fn read_auxc(
    src: &mut BMFFBox<'_, '_>,
    options: &ParseOptions,
) -> Result<AuxiliaryTypeProperty> {
    let version = read_fullbox_version_no_flags(src, options)?;
    if version != 0 {
        return Err(at!(Error::Unsupported("auxC version")));
    }

    let aux_data = src.read_into_try_vec().map_err(|e| at!(Error::from(e)))?;

    Ok(AuxiliaryTypeProperty { aux_data })
}

/// Parse an AV1 Codec Configuration property box (`av1C`), AV1-ISOBMFF § 2.3.
pub(crate) fn read_av1c(src: &mut BMFFBox<'_, '_>) -> Result<AV1Config> {
    let byte0 = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let marker = byte0 >> 7;
    let version = byte0 & 0x7F;

    if marker != 1 {
        return Err(at!(Error::InvalidData("av1C marker must be 1")));
    }
    if version != 1 {
        return Err(at!(Error::Unsupported("av1C version must be 1")));
    }

    let byte1 = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let profile = byte1 >> 5;
    let level = byte1 & 0x1F;

    let byte2 = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let tier = byte2 >> 7;
    let high_bitdepth = (byte2 >> 6) & 1;
    let twelve_bit = (byte2 >> 5) & 1;
    let monochrome = (byte2 >> 4) & 1 != 0;
    let chroma_subsampling_x = (byte2 >> 3) & 1;
    let chroma_subsampling_y = (byte2 >> 2) & 1;
    let chroma_sample_position = byte2 & 0x03;

    let byte3 = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let _ = byte3;

    let bit_depth = if high_bitdepth != 0 {
        if twelve_bit != 0 { 12 } else { 10 }
    } else {
        8
    };

    skip_box_remain(src)?;

    Ok(AV1Config {
        profile,
        level,
        tier,
        bit_depth,
        monochrome,
        chroma_subsampling_x,
        chroma_subsampling_y,
        chroma_sample_position,
    })
}

/// Parse a Colour Information property box (`colr`), ISOBMFF § 12.1.5.
pub(crate) fn read_colr(src: &mut BMFFBox<'_, '_>) -> Result<ColorInformation> {
    let colour_type = be_u32(src)?;

    match &colour_type.to_be_bytes() {
        b"nclx" => {
            let color_primaries = be_u16(src)?;
            let transfer_characteristics = be_u16(src)?;
            let matrix_coefficients = be_u16(src)?;
            let full_range_byte = src.read_u8().map_err(|e| at!(Error::from(e)))?;
            let full_range = (full_range_byte >> 7) != 0;
            skip_box_remain(src)?;
            Ok(ColorInformation::Nclx {
                color_primaries,
                transfer_characteristics,
                matrix_coefficients,
                full_range,
            })
        }
        b"rICC" | b"prof" => {
            let icc_data = src.read_into_try_vec().map_err(|e| at!(Error::from(e)))?;
            Ok(ColorInformation::IccProfile(icc_data.to_vec()))
        }
        _ => {
            skip_box_remain(src)?;
            Err(at!(Error::Unsupported("unsupported colr colour_type")))
        }
    }
}

/// Parse an Image Rotation property box (`irot`), ISOBMFF § 12.1.4.
pub(crate) fn read_irot(src: &mut BMFFBox<'_, '_>) -> Result<ImageRotation> {
    let byte = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let angle_code = byte & 0x03;
    let angle = match angle_code {
        0 => 0,
        1 => 90,
        2 => 180,
        _ => 270,
    };
    skip_box_remain(src)?;
    Ok(ImageRotation { angle })
}

/// Parse an Image Mirror property box (`imir`), ISOBMFF § 12.1.4.
pub(crate) fn read_imir(src: &mut BMFFBox<'_, '_>) -> Result<ImageMirror> {
    let byte = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let axis = byte & 0x01;
    skip_box_remain(src)?;
    Ok(ImageMirror { axis })
}

/// Parse a Clean Aperture property box (`clap`), ISOBMFF § 12.1.4.
pub(crate) fn read_clap(src: &mut BMFFBox<'_, '_>) -> Result<CleanAperture> {
    let width_n = be_u32(src)?;
    let width_d = be_u32(src)?;
    let height_n = be_u32(src)?;
    let height_d = be_u32(src)?;
    let horiz_off_n = be_i32(src)?;
    let horiz_off_d = be_u32(src)?;
    let vert_off_n = be_i32(src)?;
    let vert_off_d = be_u32(src)?;
    if width_d == 0 || height_d == 0 || horiz_off_d == 0 || vert_off_d == 0 {
        return Err(at!(Error::InvalidData("clap denominator cannot be zero")));
    }
    skip_box_remain(src)?;
    Ok(CleanAperture {
        width_n,
        width_d,
        height_n,
        height_d,
        horiz_off_n,
        horiz_off_d,
        vert_off_n,
        vert_off_d,
    })
}

/// Parse a Pixel Aspect Ratio property box (`pasp`), ISOBMFF § 12.1.4.
pub(crate) fn read_pasp(src: &mut BMFFBox<'_, '_>) -> Result<PixelAspectRatio> {
    let h_spacing = be_u32(src)?;
    let v_spacing = be_u32(src)?;
    skip_box_remain(src)?;
    Ok(PixelAspectRatio {
        h_spacing,
        v_spacing,
    })
}

/// Parse a Content Light Level Info property box (`clli`), ISOBMFF § 12.1.5 / ITU-T H.274.
pub(crate) fn read_clli(src: &mut BMFFBox<'_, '_>) -> Result<ContentLightLevel> {
    let max_content_light_level = be_u16(src)?;
    let max_pic_average_light_level = be_u16(src)?;
    skip_box_remain(src)?;
    Ok(ContentLightLevel {
        max_content_light_level,
        max_pic_average_light_level,
    })
}

/// Parse a Mastering Display Colour Volume property box (`mdcv`), ISOBMFF § 12.1.5 / SMPTE ST 2086.
pub(crate) fn read_mdcv(src: &mut BMFFBox<'_, '_>) -> Result<MasteringDisplayColourVolume> {
    let primaries = [
        (be_u16(src)?, be_u16(src)?),
        (be_u16(src)?, be_u16(src)?),
        (be_u16(src)?, be_u16(src)?),
    ];
    let white_point = (be_u16(src)?, be_u16(src)?);
    let max_luminance = be_u32(src)?;
    let min_luminance = be_u32(src)?;
    skip_box_remain(src)?;
    Ok(MasteringDisplayColourVolume {
        primaries,
        white_point,
        max_luminance,
        min_luminance,
    })
}

/// Parse a Content Colour Volume property box (`cclv`), ISOBMFF § 12.1.5 / H.265 D.2.40.
pub(crate) fn read_cclv(src: &mut BMFFBox<'_, '_>) -> Result<ContentColourVolume> {
    let flags = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let primaries_present = flags & 0x20 != 0;
    let min_lum_present = flags & 0x10 != 0;
    let max_lum_present = flags & 0x08 != 0;
    let avg_lum_present = flags & 0x04 != 0;

    let primaries = if primaries_present {
        Some([
            (be_i32(src)?, be_i32(src)?),
            (be_i32(src)?, be_i32(src)?),
            (be_i32(src)?, be_i32(src)?),
        ])
    } else {
        None
    };

    let min_luminance = if min_lum_present {
        Some(be_u32(src)?)
    } else {
        None
    };
    let max_luminance = if max_lum_present {
        Some(be_u32(src)?)
    } else {
        None
    };
    let avg_luminance = if avg_lum_present {
        Some(be_u32(src)?)
    } else {
        None
    };

    skip_box_remain(src)?;
    Ok(ContentColourVolume {
        primaries,
        min_luminance,
        max_luminance,
        avg_luminance,
    })
}

/// Parse an Ambient Viewing Environment property box (`amve`), ISOBMFF § 12.1.5 / H.265 D.2.39.
pub(crate) fn read_amve(src: &mut BMFFBox<'_, '_>) -> Result<AmbientViewingEnvironment> {
    let ambient_illuminance = be_u32(src)?;
    let ambient_light_x = be_u16(src)?;
    let ambient_light_y = be_u16(src)?;
    skip_box_remain(src)?;
    Ok(AmbientViewingEnvironment {
        ambient_illuminance,
        ambient_light_x,
        ambient_light_y,
    })
}

/// Parse an Operating Point Selector property box (`a1op`), AVIF § 4.3.4.
fn read_a1op(src: &mut BMFFBox<'_, '_>) -> Result<OperatingPointSelector> {
    let op_index = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    if op_index > 31 {
        return Err(at!(Error::InvalidData("a1op op_index must be 0..31")));
    }
    skip_box_remain(src)?;
    Ok(OperatingPointSelector { op_index })
}

/// Parse a Layer Selector property box (`lsel`), HEIF (ISO 23008-12).
fn read_lsel(src: &mut BMFFBox<'_, '_>) -> Result<LayerSelector> {
    let layer_id = be_u16(src)?;
    skip_box_remain(src)?;
    Ok(LayerSelector { layer_id })
}

/// Parse an AV1 Layered Image Indexing property box (`a1lx`), AVIF § 4.3.6.
fn read_a1lx(src: &mut BMFFBox<'_, '_>) -> Result<AV1LayeredImageIndexing> {
    let flags = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let large_size = flags & 0x01 != 0;
    let layer_sizes = if large_size {
        [be_u32(src)?, be_u32(src)?, be_u32(src)?]
    } else {
        [
            u32::from(be_u16(src)?),
            u32::from(be_u16(src)?),
            u32::from(be_u16(src)?),
        ]
    };
    skip_box_remain(src)?;
    Ok(AV1LayeredImageIndexing { layer_sizes })
}

/// Parse an Image Spatial Extents property box (`ispe`), ISO/IEC 23008-12:2017 § 6.5.3.
fn read_ispe(src: &mut BMFFBox<'_, '_>, options: &ParseOptions) -> Result<ImageSpatialExtents> {
    let _version = read_fullbox_version_no_flags(src, options)?;

    let width = be_u32(src)?;
    let height = be_u32(src)?;

    if width == 0 || height == 0 {
        return Err(at!(Error::InvalidData("ispe dimensions cannot be zero")));
    }

    Ok(ImageSpatialExtents { width, height })
}

/// Parse an ImageGrid property box (`grid` in `ipco`), ISO/IEC 23008-12:2017 § 6.6.2.3.
fn read_grid(src: &mut BMFFBox<'_, '_>, options: &ParseOptions) -> Result<GridConfig> {
    let version = read_fullbox_version_no_flags(src, options)?;
    if version > 0 {
        return Err(at!(Error::Unsupported("grid version > 0")));
    }

    let flags_byte = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let rows = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let columns = src.read_u8().map_err(|e| at!(Error::from(e)))?;

    let (output_width, output_height) = if flags_byte & 1 == 0 {
        (u32::from(be_u16(src)?), u32::from(be_u16(src)?))
    } else {
        (be_u32(src)?, be_u32(src)?)
    };

    Ok(GridConfig {
        rows,
        columns,
        output_width,
        output_height,
    })
}

// ============================================================================
// Derived-item payload parsers (`grid` descriptor, `tmap` ISO 21496-1)
// ============================================================================

/// Parse the `ImageGrid` derived-item descriptor (the payload of a `grid`
/// item): `version(8) flags(8) rows_minus_one(8) columns_minus_one(8)` then
/// 16- or 32-bit output dimensions (`flags & 1` selects the field width).
pub(crate) fn parse_grid_descriptor(data: &[u8]) -> Result<GridConfig> {
    if data.len() < 4 {
        return Err(at!(Error::InvalidData("grid descriptor too short")));
    }
    let (version, flags) = (data[0], data[1]);
    if version != 0 {
        return Err(at!(Error::Unsupported("grid version > 0")));
    }
    let rows = u32::from(data[2]) + 1;
    let columns = u32::from(data[3]) + 1;
    let need = if flags & 1 == 0 { 8 } else { 12 };
    if data.len() < need {
        return Err(at!(Error::InvalidData("grid descriptor truncated")));
    }
    let (output_width, output_height) = if flags & 1 == 0 {
        (
            u32::from(u16::from_be_bytes([data[4], data[5]])),
            u32::from(u16::from_be_bytes([data[6], data[7]])),
        )
    } else {
        (
            u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
            u32::from_be_bytes([data[8], data[9], data[10], data[11]]),
        )
    };
    if rows > 255 || columns > 255 {
        return Err(at!(Error::InvalidData("grid dimensions exceed 255")));
    }
    Ok(GridConfig {
        rows: rows as u8,
        columns: columns as u8,
        output_width,
        output_height,
    })
}

/// Parse the `ImageOverlay` (`iovl`) derived-item descriptor payload
/// (ISO/IEC 23008-12 § 6.6.2.4).
pub(crate) fn parse_iovl_descriptor(
    data: &[u8],
    expected_layers: usize,
) -> Result<InternalImageOverlay> {
    if data.len() < 10 {
        return Err(at!(Error::InvalidData("iovl descriptor too short")));
    }
    let version = data[0];
    if version != 0 {
        return Err(at!(Error::Unsupported("iovl version > 0")));
    }
    let flags = data[1];
    let canvas_fill_value = [
        u16::from_be_bytes([data[2], data[3]]),
        u16::from_be_bytes([data[4], data[5]]),
        u16::from_be_bytes([data[6], data[7]]),
        u16::from_be_bytes([data[8], data[9]]),
    ];
    let field_len = if flags & 1 == 0 { 2usize } else { 4usize };
    let pairs = expected_layers
        .checked_add(1)
        .ok_or_else(|| at!(Error::InvalidData("iovl layer count overflow")))?;
    let need = 10usize
        .checked_add(
            pairs
                .checked_mul(field_len * 2)
                .ok_or_else(|| at!(Error::InvalidData("iovl descriptor size overflow")))?,
        )
        .ok_or_else(|| at!(Error::InvalidData("iovl descriptor size overflow")))?;
    if data.len() < need {
        return Err(at!(Error::InvalidData("iovl descriptor truncated")));
    }

    let read_u = |pos: usize| -> u32 {
        if field_len == 2 {
            u32::from(u16::from_be_bytes([data[pos], data[pos + 1]]))
        } else {
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
        }
    };
    let read_i = |pos: usize| -> i32 {
        if field_len == 2 {
            i32::from(i16::from_be_bytes([data[pos], data[pos + 1]]))
        } else {
            i32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
        }
    };

    let output_width = read_u(10);
    let output_height = read_u(10 + field_len);
    if output_width == 0 || output_height == 0 {
        return Err(at!(Error::InvalidData(
            "iovl output dimensions must be non-zero",
        )));
    }

    let mut pos = 10 + field_len * 2;
    let mut layer_offsets = TryVec::with_capacity(expected_layers.min(4096))
        .map_err(|e| at!(Error::from(e)))?;
    for _ in 0..expected_layers {
        let h_off = read_i(pos);
        let v_off = read_i(pos + field_len);
        layer_offsets
            .push((h_off, v_off))
            .map_err(|e| at!(Error::from(e)))?;
        pos += field_len * 2;
    }

    Ok(InternalImageOverlay {
        canvas_fill_value,
        output_width,
        output_height,
        layer_offsets,
    })
}

/// Bit 7 — multichannel gain map (`zencodec::gainmap::FLAG_MULTI_CHANNEL`).
const TMAP_FLAG_MULTI_CHANNEL: u8 = 0x80;
/// Bit 6 — gain map uses base image colour space (`zencodec::gainmap::FLAG_USE_BASE_COLOUR_SPACE`).
const TMAP_FLAG_USE_BASE_COLOUR_SPACE: u8 = 0x40;
/// Bit 3 — common-denominator compact encoding (`zencodec::gainmap::FLAG_COMMON_DENOMINATOR`).
const TMAP_FLAG_COMMON_DENOMINATOR: u8 = 0x08;
/// Bit 2 — backward direction: base is HDR, alternate is SDR (`zencodec::gainmap::FLAG_BACKWARD_DIRECTION`).
const TMAP_FLAG_BACKWARD_DIRECTION: u8 = 0x04;

/// Parse a `ToneMapImage` (`tmap`) item payload into gain map metadata (ISO 21496-1:2025).
pub(crate) fn parse_tone_map_image(data: &[u8]) -> Result<GainMapMetadata> {
    let mut cursor = std::io::Cursor::new(data);

    let version = cursor.read_u8().map_err(|e| at!(Error::from(e)))?;
    if version != 0 {
        return Err(at!(Error::Unsupported("tmap version")));
    }

    let minimum_version = be_u16(&mut cursor)?;
    if minimum_version > 0 {
        return Err(at!(Error::Unsupported("tmap minimum version")));
    }

    let writer_version = be_u16(&mut cursor)?;
    if writer_version < minimum_version {
        return Err(at!(Error::InvalidData(
            "tmap writer_version < minimum_version"
        )));
    }

    let flags = cursor.read_u8().map_err(|e| at!(Error::from(e)))?;
    let is_multichannel = (flags & TMAP_FLAG_MULTI_CHANNEL) != 0;
    let use_base_colour_space = (flags & TMAP_FLAG_USE_BASE_COLOUR_SPACE) != 0;
    let backward_direction = (flags & TMAP_FLAG_BACKWARD_DIRECTION) != 0;
    let common_denominator = (flags & TMAP_FLAG_COMMON_DENOMINATOR) != 0;

    let channel_count = if is_multichannel { 3 } else { 1 };
    let mut channels = [GainMapChannel {
        gain_map_min_n: 0,
        gain_map_min_d: 0,
        gain_map_max_n: 0,
        gain_map_max_d: 0,
        gamma_n: 0,
        gamma_d: 0,
        base_offset_n: 0,
        base_offset_d: 0,
        alternate_offset_n: 0,
        alternate_offset_d: 0,
    }; 3];

    let base_hdr_headroom_n;
    let base_hdr_headroom_d;
    let alternate_hdr_headroom_n;
    let alternate_hdr_headroom_d;

    if common_denominator {
        let common_d = be_u32(&mut cursor)?;
        if common_d == 0 {
            return Err(at!(Error::InvalidData("tmap common_denominator is zero")));
        }
        base_hdr_headroom_n = be_u32(&mut cursor)?;
        base_hdr_headroom_d = common_d;
        alternate_hdr_headroom_n = be_u32(&mut cursor)?;
        alternate_hdr_headroom_d = common_d;

        for ch in channels.iter_mut().take(channel_count) {
            ch.gain_map_min_n = be_i32(&mut cursor)?;
            ch.gain_map_min_d = common_d;
            ch.gain_map_max_n = be_i32(&mut cursor)?;
            ch.gain_map_max_d = common_d;
            ch.gamma_n = be_u32(&mut cursor)?;
            ch.gamma_d = common_d;
            ch.base_offset_n = be_i32(&mut cursor)?;
            ch.base_offset_d = common_d;
            ch.alternate_offset_n = be_i32(&mut cursor)?;
            ch.alternate_offset_d = common_d;
        }
    } else {
        base_hdr_headroom_n = be_u32(&mut cursor)?;
        base_hdr_headroom_d = be_u32(&mut cursor)?;
        alternate_hdr_headroom_n = be_u32(&mut cursor)?;
        alternate_hdr_headroom_d = be_u32(&mut cursor)?;

        for ch in channels.iter_mut().take(channel_count) {
            ch.gain_map_min_n = be_i32(&mut cursor)?;
            ch.gain_map_min_d = be_u32(&mut cursor)?;
            ch.gain_map_max_n = be_i32(&mut cursor)?;
            ch.gain_map_max_d = be_u32(&mut cursor)?;
            ch.gamma_n = be_u32(&mut cursor)?;
            ch.gamma_d = be_u32(&mut cursor)?;
            ch.base_offset_n = be_i32(&mut cursor)?;
            ch.base_offset_d = be_u32(&mut cursor)?;
            ch.alternate_offset_n = be_i32(&mut cursor)?;
            ch.alternate_offset_d = be_u32(&mut cursor)?;
        }
    }

    if !is_multichannel {
        channels[1] = channels[0];
        channels[2] = channels[0];
    }

    let _ = writer_version;

    Ok(GainMapMetadata {
        is_multichannel,
        use_base_colour_space,
        backward_direction,
        base_hdr_headroom_n,
        base_hdr_headroom_d,
        alternate_hdr_headroom_n,
        alternate_hdr_headroom_d,
        channels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_empty_meta() -> AvifInternalMeta {
        AvifInternalMeta {
            item_references: TryVec::new(),
            properties: TryVec::new(),
            primary_item_id: 1,
            iloc_items: TryVec::new(),
            item_infos: TryVec::new(),
            idat: None,
            entity_groups: TryVec::new(),
        }
    }

    #[test]
    fn iloc_method2_dag_memoization_avoids_exponential_blowup() {
        // 15-level DAG (depth <= MAX_ILOC_DEPTH = 16) where each node references
        // the previous node 4 times via `extent_index = 1` taking [0..16].
        // Without memoization this triggers 4^14 = 268M recursive visits; with
        // memoization it resolves linearly in O(V + E).
        let mut meta = make_empty_meta();

        let mut base_extents = TryVec::new();
        base_extents
            .push(ItemLocationBoxExtent {
                extent_index: None,
                extent_range: ExtentRange::WithLength(0..64),
            })
            .unwrap();
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 1,
                construction_method: ConstructionMethod::File,
                extents: base_extents,
            })
            .unwrap();

        for id in 2..=15u32 {
            meta.item_references
                .push(SingleItemTypeReferenceBox {
                    item_type: FourCC { value: *b"iloc" },
                    from_item_id: id,
                    to_item_id: id - 1,
                    reference_index: 0,
                })
                .unwrap();
            let mut exts = TryVec::new();
            for _ in 0..4 {
                exts.push(ItemLocationBoxExtent {
                    extent_index: Some(1),
                    extent_range: ExtentRange::WithLength(0..16),
                })
                .unwrap();
            }
            meta.iloc_items
                .push(ItemLocationBoxItem {
                    item_id: id,
                    construction_method: ConstructionMethod::Item,
                    extents: exts,
                })
                .unwrap();
        }

        let resolved = get_item_extents(&meta, 15).expect("DAG iloc resolves cleanly");
        assert_eq!(resolved.extents.len(), 4);
        for ext in resolved.extents.iter() {
            assert_eq!(*ext, ResolvedExtent::File(ExtentRange::WithLength(0..16)));
        }
    }

    #[test]
    fn iloc_method2_dag_caps_exponential_extent_amplification() {
        // Each level duplicates the entire previous item twice (`2^14 = 16384`
        // extents > MAX_RESOLVED_EXTENTS = 4096), bounded without blowup.
        let mut meta = make_empty_meta();

        let mut base_extents = TryVec::new();
        base_extents
            .push(ItemLocationBoxExtent {
                extent_index: None,
                extent_range: ExtentRange::WithLength(0..4),
            })
            .unwrap();
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 1,
                construction_method: ConstructionMethod::File,
                extents: base_extents,
            })
            .unwrap();

        for id in 2..=15u32 {
            meta.item_references
                .push(SingleItemTypeReferenceBox {
                    item_type: FourCC { value: *b"iloc" },
                    from_item_id: id,
                    to_item_id: id - 1,
                    reference_index: 0,
                })
                .unwrap();
            let span = 4u64 << (id - 2);
            let mut exts = TryVec::new();
            for _ in 0..2 {
                exts.push(ItemLocationBoxExtent {
                    extent_index: Some(1),
                    extent_range: ExtentRange::WithLength(0..span),
                })
                .unwrap();
            }
            meta.iloc_items
                .push(ItemLocationBoxItem {
                    item_id: id,
                    construction_method: ConstructionMethod::Item,
                    extents: exts,
                })
                .unwrap();
        }

        let err = get_item_extents(&meta, 15).unwrap_err();
        assert!(
            matches!(err.error(), Error::InvalidData(_)),
            "expected InvalidData extent cap, got {err}"
        );
    }

    #[test]
    fn iloc_method2_shared_budget_across_grid_tiles_rejects_amplification() {
        // 64 grid tiles each slicing the tail of a shared 1200-extent base item.
        // Per-tile work (~1202) would fit in MAX_ILOC_WORK_BUDGET (65,536) if reset
        // per tile, but the shared budget across the grid (64 * 1200 = 76,800) must trip.
        let mut meta = make_empty_meta();

        let mut base_extents = TryVec::new();
        for i in 0..1200u64 {
            base_extents
                .push(ItemLocationBoxExtent {
                    extent_index: None,
                    extent_range: ExtentRange::WithLength(i * 4..i * 4 + 4),
                })
                .unwrap();
        }
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 1,
                construction_method: ConstructionMethod::File,
                extents: base_extents,
            })
            .unwrap();
        meta.item_infos
            .push(ItemInfoEntry {
                item_id: 1,
                item_type: FourCC { value: *b"av01" },
                is_xmp: false,
            })
            .unwrap();

        // Primary item 2 is a `grid` referencing 64 tiles (item IDs 10..74).
        meta.primary_item_id = 2;
        meta.item_infos
            .push(ItemInfoEntry {
                item_id: 2,
                item_type: FourCC { value: *b"grid" },
                is_xmp: false,
            })
            .unwrap();
        meta.properties
            .push(AssociatedProperty {
                item_id: 2,
                property: ItemProperty::ImageGrid(GridConfig {
                    rows: 8,
                    columns: 8,
                    output_width: 64,
                    output_height: 64,
                }),
                essential: false,
            })
            .unwrap();

        for t in 0..64u32 {
            let tile_id = 10 + t;
            meta.item_infos
                .push(ItemInfoEntry {
                    item_id: tile_id,
                    item_type: FourCC { value: *b"av01" },
                    is_xmp: false,
                })
                .unwrap();
            meta.item_references
                .push(SingleItemTypeReferenceBox {
                    item_type: FourCC { value: *b"dimg" },
                    from_item_id: 2,
                    to_item_id: tile_id,
                    reference_index: t as u16,
                })
                .unwrap();
            meta.item_references
                .push(SingleItemTypeReferenceBox {
                    item_type: FourCC { value: *b"iloc" },
                    from_item_id: tile_id,
                    to_item_id: 1,
                    reference_index: 0,
                })
                .unwrap();
            let mut exts = TryVec::new();
            exts.push(ItemLocationBoxExtent {
                extent_index: Some(1),
                extent_range: ExtentRange::WithLength(1199 * 4..1200 * 4),
            })
            .unwrap();
            meta.iloc_items
                .push(ItemLocationBoxItem {
                    item_id: tile_id,
                    construction_method: ConstructionMethod::Item,
                    extents: exts,
                })
                .unwrap();
        }

        let cfg = crate::DecodeConfig::default();
        let tracker = ResourceTracker::new(&cfg);
        let err = extract_meta_items(&meta, &tracker)
            .err()
            .expect("shared grid budget must reject >65536 skipped extents across tiles");
        assert!(
            matches!(err.error(), Error::InvalidData(_)),
            "expected InvalidData shared budget cap, got {err}"
        );
    }

    #[test]
    fn iloc_method2_open_ended_file_extent_clamps_to_enclosing_mdat_end() {
        let mut meta = make_empty_meta();

        // Item 1: open-ended file extent starting at offset 120 inside mdat [100..200).
        let mut base_extents = TryVec::new();
        base_extents
            .push(ItemLocationBoxExtent {
                extent_index: None,
                extent_range: ExtentRange::ToEnd(120..),
            })
            .unwrap();
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 1,
                construction_method: ConstructionMethod::File,
                extents: base_extents,
            })
            .unwrap();

        // Item 2: method-2 open-ended slice at offset 10 of Item 1.
        meta.item_references
            .push(SingleItemTypeReferenceBox {
                item_type: FourCC { value: *b"iloc" },
                from_item_id: 2,
                to_item_id: 1,
                reference_index: 0,
            })
            .unwrap();
        let mut exts2 = TryVec::new();
        exts2
            .push(ItemLocationBoxExtent {
                extent_index: Some(1),
                extent_range: ExtentRange::ToEnd(10..),
            })
            .unwrap();
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 2,
                construction_method: ConstructionMethod::Item,
                extents: exts2,
            })
            .unwrap();

        // Item 3: method-2 bounded slice requesting 200 bytes (would escape mdat end 200!).
        meta.item_references
            .push(SingleItemTypeReferenceBox {
                item_type: FourCC { value: *b"iloc" },
                from_item_id: 3,
                to_item_id: 1,
                reference_index: 0,
            })
            .unwrap();
        let mut exts3 = TryVec::new();
        exts3
            .push(ItemLocationBoxExtent {
                extent_index: Some(1),
                extent_range: ExtentRange::WithLength(0..200),
            })
            .unwrap();
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 3,
                construction_method: ConstructionMethod::Item,
                extents: exts3,
            })
            .unwrap();

        let bounds = ExtentBounds {
            mdat_ranges: Some(&[(100, 200), (208, 400)]),
            idat_len: None,
        };
        let resolved2 = try_get_item_extents_with_bounds(&meta, 2, bounds)
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved2.extents.as_ref(),
            &[ResolvedExtent::File(ExtentRange::WithLength(130..200))]
        );

        let err3 = try_get_item_extents_with_bounds(&meta, 3, bounds).unwrap_err();
        assert!(
            matches!(err3.error(), Error::InvalidData(_)),
            "expected InvalidData when method-2 slice exceeds enclosing mdat end, got {err3}"
        );

        // Without mdat_ranges (sparse parse before scanning mdats), open-ended anchor is preserved.
        let sparse3 = try_get_item_extents(&meta, 3).unwrap().unwrap();
        assert_eq!(
            sparse3.extents.as_ref(),
            &[ResolvedExtent::File(ExtentRange::ToEndBounded {
                source_start: 120,
                offset: 120,
                max_len: Some(200),
                required_end: 320,
            })]
        );

        // Item 4: nested method-2 slice narrowing Item 3 to 0..20 (would fit inside
        // mdat [100..200) if Item 3's required_end=320 were erased!).
        meta.item_references
            .push(SingleItemTypeReferenceBox {
                item_type: FourCC { value: *b"iloc" },
                from_item_id: 4,
                to_item_id: 3,
                reference_index: 0,
            })
            .unwrap();
        let mut exts4 = TryVec::new();
        exts4
            .push(ItemLocationBoxExtent {
                extent_index: Some(1),
                extent_range: ExtentRange::WithLength(0..20),
            })
            .unwrap();
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 4,
                construction_method: ConstructionMethod::Item,
                extents: exts4,
            })
            .unwrap();

        let err4_full = try_get_item_extents_with_bounds(&meta, 4, bounds).unwrap_err();
        assert!(matches!(err4_full.error(), Error::InvalidData(_)));

        let sparse4 = try_get_item_extents(&meta, 4).unwrap().unwrap();
        assert_eq!(sparse4.to_end_bounds.as_ref(), &[(120, 320)]);
        assert!(
            check_to_end_bounds_against_state(&sparse4.to_end_bounds, bounds).is_err(),
            "sparse resolution must preserve intermediate required_end=320 > mdat_end=200"
        );
    }

    #[test]
    fn iloc_indexed_lookup_resolves_many_uncached_items_without_quadratic_scan() {
        // 3,000 items in reverse order + 3,000 irefs resolved across a single
        // IlocResolveState (pre-indexed O(log N) lookup, O(N log N) total).
        let mut meta = make_empty_meta();
        let n = 3_000u32;

        let mut base_exts = TryVec::new();
        base_exts
            .push(ItemLocationBoxExtent {
                extent_index: None,
                extent_range: ExtentRange::WithLength(0..64),
            })
            .unwrap();
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 1,
                construction_method: ConstructionMethod::File,
                extents: base_exts,
            })
            .unwrap();

        for i in (2..=n).rev() {
            meta.item_references
                .push(SingleItemTypeReferenceBox {
                    item_type: FourCC { value: *b"iloc" },
                    from_item_id: i,
                    to_item_id: 1,
                    reference_index: 0,
                })
                .unwrap();
            let mut exts = TryVec::new();
            exts.push(ItemLocationBoxExtent {
                extent_index: Some(1),
                extent_range: ExtentRange::WithLength(0..16),
            })
            .unwrap();
            meta.iloc_items
                .push(ItemLocationBoxItem {
                    item_id: i,
                    construction_method: ConstructionMethod::Item,
                    extents: exts,
                })
                .unwrap();
        }

        let mut state = IlocResolveState::new(&meta, ExtentBounds::default()).unwrap();
        for i in 2..=n {
            let ext = get_item_extents_with_state(&meta, i, &mut state).unwrap();
            assert_eq!(ext.extents.len(), 1);
        }
        assert!(state.remaining_work > 0);
    }

    #[test]
    fn iloc_nested_to_end_bounds_reuse_arc_and_enforce_work_budget() {
        // 1. Single-extent child slice inherits sorted `to_end_bounds` via Arc::clone without copying.
        let mut meta = make_empty_meta();
        let anchor_count = 400u32;
        let mut combine_exts = TryVec::new();
        for k in 0..anchor_count {
            let file_id = 100 + k;
            let mut fexts = TryVec::new();
            fexts
                .push(ItemLocationBoxExtent {
                    extent_index: None,
                    extent_range: ExtentRange::ToEnd(u64::from(1000 + k * 64)..),
                })
                .unwrap();
            meta.iloc_items
                .push(ItemLocationBoxItem {
                    item_id: file_id,
                    construction_method: ConstructionMethod::File,
                    extents: fexts,
                })
                .unwrap();
            meta.item_references
                .push(SingleItemTypeReferenceBox {
                    item_type: FourCC { value: *b"iloc" },
                    from_item_id: 1,
                    to_item_id: file_id,
                    reference_index: k as u16,
                })
                .unwrap();
            combine_exts
                .push(ItemLocationBoxExtent {
                    extent_index: Some(u64::from(k) + 1),
                    extent_range: ExtentRange::WithLength(0..16),
                })
                .unwrap();
        }
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 1,
                construction_method: ConstructionMethod::Item,
                extents: combine_exts,
            })
            .unwrap();

        // Item 2 slices 0..8 of Item 1 (bounds satisfied by Item 1's (anchor, anchor+16)).
        meta.item_references
            .push(SingleItemTypeReferenceBox {
                item_type: FourCC { value: *b"iloc" },
                from_item_id: 2,
                to_item_id: 1,
                reference_index: 0,
            })
            .unwrap();
        let mut exts2 = TryVec::new();
        exts2
            .push(ItemLocationBoxExtent {
                extent_index: Some(1),
                extent_range: ExtentRange::WithLength(0..8),
            })
            .unwrap();
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 2,
                construction_method: ConstructionMethod::Item,
                extents: exts2,
            })
            .unwrap();

        let mut state = IlocResolveState::new(&meta, ExtentBounds::default()).unwrap();
        let ext1 = get_item_extents_with_state(&meta, 1, &mut state).unwrap();
        let ext2 = get_item_extents_with_state(&meta, 2, &mut state).unwrap();
        assert_eq!(ext1.to_end_bounds.len(), anchor_count as usize);
        assert!(
            std::sync::Arc::ptr_eq(&ext1.to_end_bounds, &ext2.to_end_bounds),
            "single-source slice with satisfied bounds must reuse parent's Arc"
        );

        // 2. Repeated small slices hammering `to_end_bounds` must charge work
        // proportional to inherited anchors BEFORE touching/copying and trip MAX_ILOC_WORK_BUDGET.
        for slice_id in 2000..2200u32 {
            meta.item_references
                .push(SingleItemTypeReferenceBox {
                    item_type: FourCC { value: *b"iloc" },
                    from_item_id: slice_id,
                    to_item_id: 1,
                    reference_index: 0,
                })
                .unwrap();
            let mut exts = TryVec::new();
            exts.push(ItemLocationBoxExtent {
                extent_index: Some(1),
                extent_range: ExtentRange::WithLength(0..1),
            })
            .unwrap();
            meta.iloc_items
                .push(ItemLocationBoxItem {
                    item_id: slice_id,
                    construction_method: ConstructionMethod::Item,
                    extents: exts,
                })
                .unwrap();
        }
        let mut state_hammer = IlocResolveState::new(&meta, ExtentBounds::default()).unwrap();
        let mut rejected = false;
        for slice_id in 2000..2200u32 {
            if let Err(e) = get_item_extents_with_state(&meta, slice_id, &mut state_hammer) {
                assert!(matches!(e.error(), Error::InvalidData(_)));
                rejected = true;
                break;
            }
        }
        assert!(
            rejected,
            "repeated small slices inheriting 400 to_end_bounds each must exhaust MAX_ILOC_WORK_BUDGET"
        );
    }

    #[test]
    fn many_mdat_boxes_enclosing_lookup_uses_binary_search_accurately() {
        let mut ranges = Vec::with_capacity(20_000);
        for i in 0..20_000u64 {
            let start = i * 100 + 8;
            let end = start + 64;
            ranges.push((start, end));
        }
        let bounds = ExtentBounds {
            mdat_ranges: Some(&ranges),
            idat_len: None,
        };
        assert_eq!(bounds.enclosing_mdat_end(0), None);
        assert_eq!(bounds.enclosing_mdat_end(8), Some(72));
        assert_eq!(bounds.enclosing_mdat_end(71), Some(72));
        // Half-open upper bound: exact end falls outside.
        assert_eq!(bounds.enclosing_mdat_end(72), None);
        assert_eq!(
            bounds.enclosing_mdat_end(19_999 * 100 + 40),
            Some(19_999 * 100 + 72)
        );
        assert_eq!(bounds.enclosing_mdat_end(19_999 * 100 + 72), None);
    }

    #[test]
    fn mixed_overlay_preserves_genuine_av1_config_without_synthesis() {
        let mut meta = make_empty_meta();
        meta.primary_item_id = 1;
        meta.item_infos
            .push(ItemInfoEntry {
                item_id: 1,
                item_type: FourCC { value: *b"iovl" },
                is_xmp: false,
            })
            .unwrap();
        meta.item_infos
            .push(ItemInfoEntry {
                item_id: 2,
                item_type: FourCC { value: *b"av01" },
                is_xmp: false,
            })
            .unwrap();
        meta.item_infos
            .push(ItemInfoEntry {
                item_id: 3,
                item_type: FourCC { value: *b"av01" },
                is_xmp: false,
            })
            .unwrap();
        meta.item_references
            .push(SingleItemTypeReferenceBox {
                item_type: FourCC { value: *b"dimg" },
                from_item_id: 1,
                to_item_id: 2,
                reference_index: 0,
            })
            .unwrap();
        meta.item_references
            .push(SingleItemTypeReferenceBox {
                item_type: FourCC { value: *b"dimg" },
                from_item_id: 1,
                to_item_id: 3,
                reference_index: 1,
            })
            .unwrap();

        let layer0_cfg = AV1Config {
            profile: 0,
            level: 0,
            tier: 0,
            bit_depth: 8,
            monochrome: false,
            chroma_subsampling_x: 1,
            chroma_subsampling_y: 1,
            chroma_sample_position: 0,
        };
        let layer1_cfg = AV1Config {
            profile: 2,
            level: 0,
            tier: 0,
            bit_depth: 12,
            monochrome: false,
            chroma_subsampling_x: 1,
            chroma_subsampling_y: 1,
            chroma_sample_position: 0,
        };
        meta.properties
            .push(AssociatedProperty {
                item_id: 2,
                essential: true,
                property: ItemProperty::AV1Config(layer0_cfg.clone()),
            })
            .unwrap();
        meta.properties
            .push(AssociatedProperty {
                item_id: 3,
                essential: true,
                property: ItemProperty::AV1Config(layer1_cfg.clone()),
            })
            .unwrap();

        let mut iovl_ext = TryVec::new();
        iovl_ext
            .push(ItemLocationBoxExtent {
                extent_index: None,
                extent_range: ExtentRange::WithLength(0..8),
            })
            .unwrap();
        meta.iloc_items
            .push(ItemLocationBoxItem {
                item_id: 1,
                construction_method: ConstructionMethod::Idat,
                extents: iovl_ext,
            })
            .unwrap();
        for id in [2u32, 3] {
            let mut ext = TryVec::new();
            ext.push(ItemLocationBoxExtent {
                extent_index: None,
                extent_range: ExtentRange::WithLength(0..16),
            })
            .unwrap();
            meta.iloc_items
                .push(ItemLocationBoxItem {
                    item_id: id,
                    construction_method: ConstructionMethod::File,
                    extents: ext,
                })
                .unwrap();
        }

        let extracted =
            extract_meta_items(&meta, &ResourceTracker::new(&crate::DecodeConfig::unlimited()))
                .unwrap();
        assert_eq!(extracted.av1_config.as_ref(), Some(&layer0_cfg));
        assert_eq!(extracted.overlay_layers[0].av1_config.as_ref(), Some(&layer0_cfg));
        assert_eq!(extracted.overlay_layers[1].av1_config.as_ref(), Some(&layer1_cfg));
    }
}
