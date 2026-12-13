//! # AVIF image serializer (muxer)
//!
//! ## Usage
//!
//! 1. Compress pixels using an AV1 encoder, such as [rav1e](https://lib.rs/rav1e). [libaom](https://lib.rs/libaom-sys) works too.
//!
//! 2. Call `zenavif_serialize::serialize_to_vec(av1_data, None, width, height, 8)`
//!
//! See [cavif](https://github.com/kornelski/cavif-rs) for a complete implementation.

#![forbid(unsafe_code)]

pub mod animated;
mod boxes;
pub mod constants;
mod error;
pub mod grid;
mod seq_header;
mod writer;

use crate::boxes::*;
use arrayvec::ArrayVec;
use std::io;
use whereat::at;

whereat::define_at_crate_info!();

// Re-export box types needed by the public API
pub use crate::boxes::{AmveBox, CclvBox, Av1CBox, ClapBox, ClliBox, ColrBox, ColrIccBox, IrotBox, ImirBox, MdcvBox, PaspBox};
pub use crate::error::{Result, SerializeError};

/// IPMA association flag marking a property as essential (decoders must understand it
/// or reject the file). Used on AV1 config, irot, imir, clap.
pub(crate) const ESSENTIAL_BIT: u8 = 0x80;

/// Push an ipco property and propagate the standard InvalidInput error on overflow.
pub(crate) fn push_prop(ipco: &mut IpcoBox, prop: IpcoProp) -> io::Result<u8> {
    ipco.push(prop).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
}

/// Append a single-extent metadata sidecar item (Exif, XMP) that describes the primary image
/// via a `cdsc` reference.
#[allow(clippy::too_many_arguments)]
fn add_cdsc_sidecar<'data>(
    image_items: &mut ArrayVec<InfeBox, 8>,
    iloc_items: &mut ArrayVec<IlocItem<'data>, 8>,
    irefs: &mut ArrayVec<IrefEntryBox, 6>,
    next_item_id: &mut u16,
    primary_id: u16,
    typ: FourCC,
    content_type: &'static str,
    extents: ArrayVec<IlocExtent<'data>, 2>,
) {
    let id = *next_item_id;
    *next_item_id += 1;
    image_items.push(InfeBox { id, typ, name: "", content_type });
    iloc_items.push(IlocItem { id, extents });
    irefs.push(IrefEntryBox {
        from_id: id,
        to_id: primary_id,
        typ: FourCC(*b"cdsc"),
    });
}

/// Append a gain map (av01 item) plus a `tmap` derived image that references
/// `[primary, gain_map]` via a multi-entry `dimg` iref.
#[allow(clippy::too_many_arguments)]
fn add_gain_map<'data>(
    image_items: &mut ArrayVec<InfeBox, 8>,
    ipma_entries: &mut ArrayVec<IpmaEntry, 4>,
    multi_irefs: &mut ArrayVec<IrefMultiEntryBox, 2>,
    iloc_items: &mut ArrayVec<IlocItem<'data>, 8>,
    ipco: &mut IpcoBox,
    next_item_id: &mut u16,
    color_image_id: u16,
    base_size: (u32, u32),
    gm: &'data GainMapConfig,
) -> io::Result<u16> {
    let sequence = seq_header::parse(&gm.av1_data);
    let gm_depth = gm.bit_depth;
    let gain_map_id = *next_item_id;
    *next_item_id += 1;
    let tmap_id = *next_item_id;
    *next_item_id += 1;

    image_items.push(InfeBox {
        id: gain_map_id,
        typ: FourCC(*b"av01"),
        name: "",
        content_type: "",
    });
    let gm_ispe = push_prop(ipco, IpcoProp::Ispe(IspeBox { width: gm.width, height: gm.height }))?;
    // MIAF: coded items carry a mandatory pixi (strict readers reject
    // the gain-map item without one).
    let gm_pixi = push_prop(ipco, IpcoProp::Pixi(PixiBox {
        channels: if sequence.map_or(gm.monochrome, |h| h.monochrome) { 1 } else { 3 },
        depth: sequence.map_or(gm_depth, |h| h.bit_depth),
    }))?;
    // AV1 seq_profile rules: 0 (Main) = 8/10-bit 4:2:0 or mono;
    // 1 (High) = 8/10-bit 4:4:4; 2 (Professional) = 12-bit anything,
    // or 8/10-bit 4:2:2. Deriving from depth alone mislabeled 4:4:4
    // gain maps as profile 0.
    let gm_profile = if gm_depth >= 12
        || (gm.chroma_subsampling.horizontal && !gm.chroma_subsampling.vertical)
    {
        2 // 12-bit anything, or 8/10-bit 4:2:2
    } else if !gm.chroma_subsampling.horizontal && !gm.chroma_subsampling.vertical && !gm.monochrome {
        1 // 4:4:4
    } else {
        0 // 4:2:0 or monochrome
    };
    let declared_av1c = Av1CBox {
        seq_profile: gm_profile,
        seq_level_idx_0: 31,
        seq_tier_0: false,
        high_bitdepth: gm_depth >= 10,
        twelve_bit: gm_depth >= 12,
        monochrome: gm.monochrome,
        chroma_subsampling_x: gm.chroma_subsampling.horizontal,
        chroma_subsampling_y: gm.chroma_subsampling.vertical,
        chroma_sample_position: 0,
    };
    let gm_av1c = push_prop(
        ipco,
        IpcoProp::Av1C(sequence.map_or(declared_av1c, seq_header::SeqHeader::to_av1c)),
    )?;
    let mut gm_props = from_array([gm_ispe, gm_pixi, gm_av1c | ESSENTIAL_BIT]);
    if let Some(header) = sequence {
        use constants::{ColorPrimaries, MatrixCoefficients, TransferCharacteristics};
        // Readers can use the item's matrix before consulting the AV1 header.
        // Keep identity RGB gain codes out of the YUV conversion path.
        let colr = header.agreeing_colr(ColrBox {
            color_primaries: ColorPrimaries::Unspecified,
            transfer_characteristics: TransferCharacteristics::Unspecified,
            matrix_coefficients: MatrixCoefficients::Unspecified,
            full_range_flag: header.color_range,
        });
        if colr.color_primaries as u8 == header.color_primaries
            && colr.transfer_characteristics as u8 == header.transfer_characteristics
            && colr.matrix_coefficients as u8 == header.matrix_coefficients
        {
            gm_props.push(push_prop(ipco, IpcoProp::Colr(colr))?);
        }
    }
    ipma_entries.push(IpmaEntry {
        item_id: gain_map_id,
        prop_ids: gm_props,
    });
    iloc_items.push(IlocItem {
        id: gain_map_id,
        extents: from_array([IlocExtent { data: &gm.av1_data }]),
    });

    image_items.push(InfeBox {
        id: tmap_id,
        typ: FourCC(*b"tmap"),
        name: "",
        content_type: "",
    });
    let mut tmap_props: ArrayVec<u8, 12> = ArrayVec::new();
    // The tmap derived item's mandatory ispe: the tone-mapped output has
    // the base image's dimensions (readers reject the tmap without it).
    // ipco dedup collapses this onto the primary's ispe property.
    tmap_props.push(push_prop(
        ipco,
        IpcoProp::Ispe(IspeBox { width: base_size.0, height: base_size.1 }),
    )?);
    if let Some(alt_colr) = gm.alt_colr {
        tmap_props.push(push_prop(ipco, IpcoProp::Colr(alt_colr))?);
    }
    if let Some(ref alt_icc) = gm.alt_icc {
        tmap_props.push(push_prop(
            ipco,
            IpcoProp::ColrIcc(ColrIccBox { icc_data: alt_icc.clone() }),
        )?);
    }
    if !tmap_props.is_empty() {
        ipma_entries.push(IpmaEntry {
            item_id: tmap_id,
            prop_ids: tmap_props,
        });
    }
    iloc_items.push(IlocItem {
        id: tmap_id,
        extents: from_array([IlocExtent { data: &gm.metadata }]),
    });

    // Single iref entry with reference_count=2 so the parser assigns reference_index
    // 0 to primary and 1 to gain_map, per ISO 23008-12 tmap conventions.
    let mut to_ids = ArrayVec::new();
    to_ids.push(color_image_id);
    to_ids.push(gain_map_id);
    multi_irefs.push(IrefMultiEntryBox {
        from_id: tmap_id,
        to_ids,
        typ: FourCC(*b"dimg"),
    });
    Ok(tmap_id)
}

/// Chroma subsampling configuration for AV1 encoding.
///
/// `(false, false)` = 4:4:4 (no subsampling).
/// `(true, true)` = 4:2:0 (both axes subsampled).
/// `(true, false)` = 4:2:2 (horizontal only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChromaSubsampling {
    /// Whether the horizontal (X) axis is subsampled.
    pub horizontal: bool,
    /// Whether the vertical (Y) axis is subsampled.
    pub vertical: bool,
}

impl ChromaSubsampling {
    /// 4:4:4 — no chroma subsampling.
    pub const NONE: Self = Self { horizontal: false, vertical: false };
    /// 4:2:0 — both axes subsampled.
    pub const YUV420: Self = Self { horizontal: true, vertical: true };
    /// 4:2:2 — horizontal subsampling only.
    pub const YUV422: Self = Self { horizontal: true, vertical: false };
}

impl From<(bool, bool)> for ChromaSubsampling {
    fn from((h, v): (bool, bool)) -> Self {
        Self { horizontal: h, vertical: v }
    }
}

impl From<ChromaSubsampling> for (bool, bool) {
    fn from(cs: ChromaSubsampling) -> Self {
        (cs.horizontal, cs.vertical)
    }
}

/// Config for the serialization (allows setting advanced image properties).
///
/// See [`Aviffy::new`].
pub struct Aviffy {
    strict_payload_agreement: bool,
    /// Whether any `colr` setter was called. A declaration that HAPPENS to
    /// equal `ColrBox::default()` is still a declaration and can still
    /// contradict the payload; a caller that set nothing has declared nothing
    /// and cannot. Without this the two are indistinguishable, and strict mode
    /// would refuse every studio-range payload muxed by a caller that never
    /// touched the colour knobs.
    colr_declared: bool,
    premultiplied_alpha: bool,
    colr: ColrBox,
    clli: Option<ClliBox>,
    mdcv: Option<MdcvBox>,
    irot: Option<IrotBox>,
    imir: Option<ImirBox>,
    clap: Option<ClapBox>,
    pasp: Option<PaspBox>,
    icc_profile: Option<Vec<u8>>,
    min_seq_profile: u8,
    chroma_subsampling: ChromaSubsampling,
    monochrome: bool,
    width: u32,
    height: u32,
    bit_depth: u8,
    exif: Option<Vec<u8>>,
    /// `exif` framed as a HEIF Exif item, written as one extent.
    exif_item: Option<Vec<u8>>,
    xmp: Option<Vec<u8>>,
    gain_map: Option<GainMapConfig>,
    max_output_bytes: Option<usize>,
}

/// Configuration for an ISO 21496-1 gain map embedded in the AVIF container.
///
/// The gain map enables adaptive HDR rendering: an SDR base image combined
/// with a gain map and tone-map metadata allows reconstructing an HDR rendition.
struct GainMapConfig {
    /// AV1-encoded gain map image data.
    av1_data: Vec<u8>,
    /// Width of the gain map image in pixels.
    width: u32,
    /// Height of the gain map image in pixels.
    height: u32,
    /// Bit depth of the gain map image (8, 10, or 12).
    bit_depth: u8,
    /// ISO 21496-1 binary metadata blob (the `tmap` item payload).
    metadata: Vec<u8>,
    /// CICP color information for the alternate (typically HDR) rendition.
    /// Stored as a `colr` property on the `tmap` item.
    alt_colr: Option<ColrBox>,
    /// ICC profile for the alternate rendition. Stored as a `colr` box of
    /// type `prof` on the `tmap` item.
    alt_icc: Option<Vec<u8>>,
    /// Chroma subsampling of the gain map AV1 data.
    chroma_subsampling: ChromaSubsampling,
    /// Whether the gain map is monochrome.
    monochrome: bool,
}

/// Makes an AVIF file given encoded AV1 data (create the data with [`rav1e`](https://lib.rs/rav1e))
///
/// `color_av1_data` is already-encoded AV1 image data for the color channels (YUV, RGB, etc.).
/// [You can parse this information out of AV1 payload with `avif-parse`](https://docs.rs/zenavif-parse/latest/zenavif_parse/struct.AV1Metadata.html).
///
/// The color image should have been encoded without chroma subsampling AKA YUV444 (`Cs444` in `rav1e`)
/// AV1 handles full-res color so effortlessly, you should never need chroma subsampling ever again.
///
/// Optional `alpha_av1_data` is a monochrome image (`rav1e` calls it "YUV400"/`Cs400`) representing transparency.
/// Alpha adds a lot of header bloat, so don't specify it unless it's necessary.
///
/// `width`/`height` is image size in pixels. It must of course match the size of encoded image data.
/// `depth_bits` should be 8, 10 or 12, depending on how the image was encoded.
///
/// Color and alpha must have the same dimensions and depth.
///
/// Data is written (streamed) to `into_output`.
pub fn serialize<W: io::Write>(into_output: W, color_av1_data: &[u8], alpha_av1_data: Option<&[u8]>, width: u32, height: u32, depth_bits: u8) -> Result<()> {
    Aviffy::new()
        .set_width(width)
        .set_height(height)
        .set_bit_depth(depth_bits)
        .write_slice(into_output, color_av1_data, alpha_av1_data)
}

impl Default for Aviffy {
    fn default() -> Self {
        Self::new()
    }
}

impl Aviffy {
    /// You will have to set image properties to match the AV1 bitstream.
    ///
    /// [You can get this information out of the AV1 payload with `avif-parse`](https://docs.rs/zenavif-parse/latest/zenavif_parse/struct.AV1Metadata.html).
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            strict_payload_agreement: false,
            colr_declared: false,
            premultiplied_alpha: false,
            min_seq_profile: 1,
            chroma_subsampling: ChromaSubsampling::NONE,
            monochrome: false,
            width: 0,
            height: 0,
            bit_depth: 0,
            colr: ColrBox::default(),
            clli: None,
            mdcv: None,
            irot: None,
            imir: None,
            clap: None,
            pasp: None,
            icc_profile: None,
            exif: None,
            exif_item: None,
            xmp: None,
            gain_map: None,
            max_output_bytes: None,
        }
    }

    /// Set an upper bound on the serialized file size in bytes (opt-in
    /// resource limit; zenavif-serialize#3).
    ///
    /// The muxer's output size is essentially the sum of the caller-supplied
    /// payloads plus fixed headers, so this is a guard for callers passing
    /// through data they don't fully control (e.g. a server muxing
    /// user-influenced AV1 payloads). When the projected file size exceeds
    /// the cap, the fallible entry points ([`Self::write`],
    /// [`Self::write_slice`], [`Self::try_to_vec`]) return
    /// [`io::ErrorKind::InvalidInput`] *before* any output is produced;
    /// the panicking convenience wrappers ([`Self::to_vec`]) panic, per
    /// their documented contract.
    ///
    /// Default: no limit.
    #[inline]
    pub fn set_max_output_bytes(&mut self, max_bytes: usize) -> &mut Self {
        self.max_output_bytes = Some(max_bytes);
        self
    }

    /// Alias for [`Self::set_max_output_bytes`].
    #[inline]
    pub fn with_max_output_bytes(&mut self, max_bytes: usize) -> &mut Self {
        self.set_max_output_bytes(max_bytes)
    }

    /// If set, must match the AV1 color payload, and will result in `colr` box added to AVIF.
    /// Defaults to BT.601, because that's what Safari assumes when `colr` is missing.
    /// Other browsers are smart enough to read this from the AV1 payload instead.
    #[inline]
    pub fn set_matrix_coefficients(&mut self, matrix_coefficients: constants::MatrixCoefficients) -> &mut Self {
        self.colr.matrix_coefficients = matrix_coefficients;
        self.colr_declared = true;
        self
    }

    #[doc(hidden)]
    pub fn matrix_coefficients(&mut self, matrix_coefficients: constants::MatrixCoefficients) -> &mut Self {
        self.set_matrix_coefficients(matrix_coefficients)
    }

    /// If set, must match the AV1 color payload, and will result in `colr` box added to AVIF.
    /// Defaults to sRGB.
    #[inline]
    pub fn set_transfer_characteristics(&mut self, transfer_characteristics: constants::TransferCharacteristics) -> &mut Self {
        self.colr.transfer_characteristics = transfer_characteristics;
        self.colr_declared = true;
        self
    }

    #[doc(hidden)]
    pub fn transfer_characteristics(&mut self, transfer_characteristics: constants::TransferCharacteristics) -> &mut Self {
        self.set_transfer_characteristics(transfer_characteristics)
    }

    /// If set, must match the AV1 color payload, and will result in `colr` box added to AVIF.
    /// Defaults to sRGB/Rec.709.
    #[inline]
    pub fn set_color_primaries(&mut self, color_primaries: constants::ColorPrimaries) -> &mut Self {
        self.colr.color_primaries = color_primaries;
        self.colr_declared = true;
        self
    }

    #[doc(hidden)]
    pub fn color_primaries(&mut self, color_primaries: constants::ColorPrimaries) -> &mut Self {
        self.set_color_primaries(color_primaries)
    }

    /// If set, must match the AV1 color payload, and will result in `colr` box added to AVIF.
    /// Defaults to full.
    #[inline]
    /// **Refuse a `colr` declaration that contradicts the payload, instead of
    /// silently correcting it.**
    ///
    /// By default this crate DERIVES the container's colorimetry from the AV1
    /// sequence header wherever the payload speaks (see the
    /// [sequence-header parser](https://github.com/imazen/zenavif/blob/3be52e05d7bba4ca615bee0a065985d609766be3/zenavif-serialize/src/seq_header.rs)),
    /// so a caller that declares the opposite of what it encoded gets a
    /// correct file rather than a lying one. That repairs the symptom at the
    /// muxer. It does not tell the caller they have a bug — and a caller whose
    /// encoder and whose declaration disagree has one, whichever way the muxer
    /// resolves it.
    ///
    /// With this set, such a declaration is an error at the API boundary. The
    /// check is deliberately narrow: it fires only where the caller made an
    /// explicit non-default `colr` declaration AND the payload's own sequence
    /// header states a different value for that same field. A payload that
    /// codes "unspecified" is handing the field over deliberately and is never
    /// a contradiction; neither is a payload whose sequence header cannot be
    /// read.
    ///
    /// Off by default, because turning a silently-corrected file into a hard
    /// failure is a breaking change for existing callers. An integration that
    /// owns both sides — as `zenavif` does — should turn it on.
    pub fn set_strict_payload_agreement(&mut self, strict: bool) -> &mut Self {
        self.strict_payload_agreement = strict;
        self
    }

    pub fn set_full_color_range(&mut self, full_range: bool) -> &mut Self {
        self.colr.full_range_flag = full_range;
        self.colr_declared = true;
        self
    }

    #[doc(hidden)]
    pub fn full_color_range(&mut self, full_range: bool) -> &mut Self {
        self.set_full_color_range(full_range)
    }

    /// Set Content Light Level Information for HDR (CEA-861.3).
    ///
    /// `max_content_light_level` (MaxCLL) is the maximum light level of any single pixel in cd/m².
    /// `max_pic_average_light_level` (MaxFALL) is the maximum frame-average light level in cd/m².
    ///
    /// Adds a `clli` property box to the AVIF container.
    #[inline]
    pub fn set_content_light_level(&mut self, max_content_light_level: u16, max_pic_average_light_level: u16) -> &mut Self {
        self.clli = Some(ClliBox {
            max_content_light_level,
            max_pic_average_light_level,
        });
        self
    }

    /// Set Mastering Display Colour Volume for HDR (SMPTE ST 2086).
    ///
    /// `primaries` are the display primaries in CIE 1931 xy × 50000.
    /// Order: \[green, blue, red\] per SMPTE ST 2086.
    /// `white_point` uses the same encoding (e.g. D65 = (15635, 16450)).
    ///
    /// `max_luminance` and `min_luminance` are in cd/m² × 10000
    /// (e.g. 1000 cd/m² = 10_000_000, 0.005 cd/m² = 50).
    ///
    /// Adds an `mdcv` property box to the AVIF container.
    #[inline]
    pub fn set_mastering_display(&mut self, primaries: [(u16, u16); 3], white_point: (u16, u16), max_luminance: u32, min_luminance: u32) -> &mut Self {
        self.mdcv = Some(MdcvBox {
            primaries,
            white_point,
            max_luminance,
            min_luminance,
        });
        self
    }

    /// Set image rotation (counter-clockwise).
    ///
    /// `angle` is a raw code: 0=0°, 1=90°, 2=180°, 3=270°.
    /// Adds an `irot` property box.
    #[inline]
    pub fn set_rotation(&mut self, angle: u8) -> &mut Self {
        self.irot = Some(IrotBox { angle: angle & 0x03 });
        self
    }

    /// Set image mirror axis.
    ///
    /// `axis` = 0: exchanges top and bottom.
    /// `axis` = 1: exchanges left and right.
    /// Adds an `imir` property box.
    #[inline]
    pub fn set_mirror(&mut self, axis: u8) -> &mut Self {
        self.imir = Some(ImirBox { axis: axis & 0x01 });
        self
    }

    /// Set clean aperture (crop rectangle).
    ///
    /// All values are rational numbers. Defines a centered crop region.
    /// Adds a `clap` property box.
    #[inline]
    pub fn set_clean_aperture(&mut self, clap: ClapBox) -> &mut Self {
        self.clap = Some(clap);
        self
    }

    /// Set pixel aspect ratio.
    ///
    /// `h_spacing` / `v_spacing` defines the ratio. For square pixels use (1, 1).
    /// Adds a `pasp` property box.
    #[inline]
    pub fn set_pixel_aspect_ratio(&mut self, h_spacing: u32, v_spacing: u32) -> &mut Self {
        self.pasp = Some(PaspBox { h_spacing, v_spacing });
        self
    }

    /// Set XMP metadata to be included in the AVIF file as a separate item.
    ///
    /// The data should be a valid XMP/RDF XML document.
    #[inline]
    pub fn set_xmp(&mut self, xmp: Vec<u8>) -> &mut Self {
        self.xmp = Some(xmp);
        self
    }

    /// Set ICC color profile to embed in the AVIF file.
    ///
    /// Adds a `colr` box with colour_type='prof', preserving any non-default
    /// nclx color description as a separate property on the same image item.
    #[inline]
    pub fn set_icc_profile(&mut self, icc_data: Vec<u8>) -> &mut Self {
        self.icc_profile = Some(icc_data);
        self
    }

    /// Set gain map data for ISO 21496-1 tone mapping.
    ///
    /// Creates three items in the AVIF container:
    /// - A gain map image item (`av01`) containing the AV1-encoded gain map
    /// - A `tmap` derived image item referencing both the primary image and gain map
    /// - The `tmap` item's payload containing the ISO 21496-1 metadata
    ///
    /// The `metadata` blob is the raw ISO 21496-1 binary format (version byte,
    /// minimum_version, writer_version, flags, headroom, per-channel parameters).
    ///
    /// The gain map image is typically a lower-resolution, monochrome or RGB image
    /// encoding the per-pixel gain needed to reconstruct the HDR rendition from
    /// the SDR base.
    #[inline]
    pub fn set_gain_map(&mut self, av1_data: Vec<u8>, width: u32, height: u32, bit_depth: u8, metadata: Vec<u8>) -> &mut Self {
        self.gain_map = Some(GainMapConfig {
            av1_data,
            width,
            height,
            bit_depth,
            metadata,
            alt_colr: None,
            alt_icc: None,
            chroma_subsampling: ChromaSubsampling::YUV420,
            monochrome: false,
        });
        self
    }

    /// Set the color information for the alternate (typically HDR) rendition.
    ///
    /// This CICP colr box is attached as a property of the `tmap` item,
    /// telling decoders what colour space the tone-mapped output targets.
    /// Only meaningful if [`set_gain_map`](Self::set_gain_map) has been called.
    #[inline]
    pub fn set_gain_map_alt_colr(&mut self, colr: ColrBox) -> &mut Self {
        if let Some(ref mut gm) = self.gain_map {
            gm.alt_colr = Some(colr);
        }
        self
    }

    /// Set an ICC profile for the alternate (typically HDR) rendition.
    ///
    /// Written as a `colr` box of type `prof` on the `tmap` item. May be
    /// combined with [`set_gain_map_alt_colr`](Self::set_gain_map_alt_colr)
    /// (ISOBMFF permits one `colr` of each type per item). Only meaningful
    /// if [`set_gain_map`](Self::set_gain_map) has been called.
    #[inline]
    pub fn set_gain_map_alt_icc(&mut self, icc_data: Vec<u8>) -> &mut Self {
        if let Some(ref mut gm) = self.gain_map {
            gm.alt_icc = Some(icc_data);
        }
        self
    }

    /// Set chroma subsampling for the gain map AV1 data.
    ///
    /// Defaults to 4:2:0 if not called. Only meaningful if
    /// [`set_gain_map`](Self::set_gain_map) has been called.
    #[inline]
    pub fn set_gain_map_chroma_subsampling(&mut self, subsampling: impl Into<ChromaSubsampling>) -> &mut Self {
        if let Some(ref mut gm) = self.gain_map {
            gm.chroma_subsampling = subsampling.into();
        }
        self
    }

    /// Set whether the gain map image is monochrome.
    ///
    /// Defaults to false. Only meaningful if
    /// [`set_gain_map`](Self::set_gain_map) has been called.
    #[inline]
    pub fn set_gain_map_monochrome(&mut self, monochrome: bool) -> &mut Self {
        if let Some(ref mut gm) = self.gain_map {
            gm.monochrome = monochrome;
        }
        self
    }

    /// Makes an AVIF file given encoded AV1 data (create the data with [`rav1e`](https://lib.rs/rav1e))
    ///
    /// `color_av1_data` is already-encoded AV1 image data for the color channels (YUV, RGB, etc.).
    /// The color image should have been encoded without chroma subsampling AKA YUV444 (`Cs444` in `rav1e`)
    /// AV1 handles full-res color so effortlessly, you should never need chroma subsampling ever again.
    ///
    /// Optional `alpha_av1_data` is a monochrome image (`rav1e` calls it "YUV400"/`Cs400`) representing transparency.
    /// Alpha adds a lot of header bloat, so don't specify it unless it's necessary.
    ///
    /// `width`/`height` is image size in pixels. It must of course match the size of encoded image data.
    /// `depth_bits` should be 8, 10 or 12, depending on how the image has been encoded in AV1.
    ///
    /// Color and alpha must have the same dimensions and depth.
    ///
    /// Data is written (streamed) to `into_output`.
    #[inline]
    pub fn write<W: io::Write>(&self, into_output: W, color_av1_data: &[u8], alpha_av1_data: Option<&[u8]>, width: u32, height: u32, depth_bits: u8) -> Result<()> {
        self.checked_boxes(color_av1_data, alpha_av1_data, width, height, depth_bits)?
            .write(into_output)
            .map_err(|e| at!(SerializeError::from(e)))
    }

    /// See [`Self::write`]
    #[inline]
    pub fn write_slice<W: io::Write>(&self, into_output: W, color_av1_data: &[u8], alpha_av1_data: Option<&[u8]>) -> Result<()> {
        self.checked_boxes(color_av1_data, alpha_av1_data, self.width, self.height, self.bit_depth)?
            .write(into_output)
            .map_err(|e| at!(SerializeError::from(e)))
    }

    /// [`Self::make_boxes`] plus the opt-in output-size cap
    /// ([`Self::set_max_output_bytes`]), applied before any output is
    /// produced. All serialization entry points route through this.
    /// See [`Aviffy::set_strict_payload_agreement`]. A no-op unless that is on.
    fn check_payload_agreement(&self, color_av1_data: &[u8]) -> Result<()> {
        if !self.strict_payload_agreement || !self.colr_declared {
            // Nothing declared is nothing to contradict.
            return Ok(());
        }
        let Some(h) = seq_header::parse(color_av1_data) else {
            // No readable sequence header: the payload states nothing to
            // contradict. Same fallback the derivation itself takes.
            return Ok(());
        };
        let derived = h.agreeing_colr(self.colr);
        if derived.full_range_flag != self.colr.full_range_flag {
            return Err(at!(SerializeError::InvalidInput(
                "declared colr full_range contradicts the payload's coded color_range"
            )));
        }
        if derived.color_primaries != self.colr.color_primaries {
            return Err(at!(SerializeError::InvalidInput(
                "declared colr color_primaries contradicts the payload's coded value"
            )));
        }
        if derived.transfer_characteristics != self.colr.transfer_characteristics {
            return Err(at!(SerializeError::InvalidInput(
                "declared colr transfer_characteristics contradicts the payload's coded value"
            )));
        }
        if derived.matrix_coefficients != self.colr.matrix_coefficients {
            return Err(at!(SerializeError::InvalidInput(
                "declared colr matrix_coefficients contradicts the payload's coded value"
            )));
        }
        Ok(())
    }

    fn checked_boxes<'data>(
        &'data self,
        color_av1_data: &'data [u8],
        alpha_av1_data: Option<&'data [u8]>,
        width: u32,
        height: u32,
        depth_bits: u8,
    ) -> Result<AvifFile<'data>> {
        self.check_payload_agreement(color_av1_data)?;
        let file = self.make_boxes(color_av1_data, alpha_av1_data, width, height, depth_bits)?;
        if let Some(cap) = self.max_output_bytes
            && file.file_size() > cap
        {
            return Err(at!(SerializeError::InvalidInput(
                "serialized AVIF would exceed the configured max_output_bytes cap"
            )));
        }
        Ok(file)
    }

    fn make_boxes<'data>(
        &'data self,
        color_av1_data: &'data [u8],
        alpha_av1_data: Option<&'data [u8]>,
        width: u32,
        height: u32,
        depth_bits: u8,
    ) -> Result<AvifFile<'data>> {
        if ![8, 10, 12].contains(&depth_bits) {
            return Err(at!(SerializeError::InvalidInput("depth must be 8/10/12")));
        }

        let mut image_items = ArrayVec::new();
        let mut iloc_items = ArrayVec::new();
        let mut ipma_entries = ArrayVec::new();
        let mut irefs = ArrayVec::new();
        let mut multi_irefs: ArrayVec<IrefMultiEntryBox, 2> = ArrayVec::new();
        let mut ipco = IpcoBox::new();

        let color_image_id: u16 = 1;
        let alpha_image_id: u16 = 2;
        let mut next_item_id: u16 = 3;

        image_items.push(InfeBox {
            id: color_image_id,
            typ: FourCC(*b"av01"),
            name: "",
            content_type: "",
        });
        let ispe_prop = push_prop(&mut ipco, IpcoProp::Ispe(IspeBox { width, height }))
            .map_err(|e| at!(SerializeError::from(e)))?;
        ipma_entries.push(
            self.build_color_ipma(&mut ipco, ispe_prop, color_image_id, depth_bits, color_av1_data)
                .map_err(|e| at!(SerializeError::from(e)))?,
        );

        if let Some(exif_data) = self.exif_item.as_deref() {
            add_cdsc_sidecar(
                &mut image_items, &mut iloc_items, &mut irefs,
                &mut next_item_id, color_image_id,
                FourCC(*b"Exif"), "", from_array([IlocExtent { data: exif_data }]),
            );
        }
        if let Some(xmp_data) = self.xmp.as_deref() {
            add_cdsc_sidecar(
                &mut image_items, &mut iloc_items, &mut irefs,
                &mut next_item_id, color_image_id,
                FourCC(*b"mime"), "application/rdf+xml", from_array([IlocExtent { data: xmp_data }]),
            );
        }

        if let Some(alpha_data) = alpha_av1_data {
            // Alpha depth is forced to match color depth — the spec requires this.
            self.add_alpha_track(
                &mut image_items, &mut ipma_entries, &mut irefs, &mut iloc_items,
                &mut ipco, ispe_prop, color_image_id, alpha_image_id, depth_bits, alpha_data,
            )
            .map_err(|e| at!(SerializeError::from(e)))?;
        }

        let mut tmap_item_id = None;
        if let Some(gm) = &self.gain_map {
            tmap_item_id = Some(add_gain_map(
                &mut image_items, &mut ipma_entries, &mut multi_irefs, &mut iloc_items,
                &mut ipco, &mut next_item_id, color_image_id, (width, height), gm,
            )
            .map_err(|e| at!(SerializeError::from(e)))?);
        }

        iloc_items.push(IlocItem {
            id: color_image_id,
            extents: from_array([IlocExtent { data: color_av1_data }]),
        });

        // ISO 23008-12:2024/AMD1 § 10.2.6: files carrying a tone-map derived
        // image item SHALL list the `tmap` brand; readers (libavif) ignore
        // the gain map without it.
        let mut compatible_brands: ArrayVec<FourCC, 3> =
            [FourCC(*b"mif1"), FourCC(*b"miaf")].into_iter().collect();
        if tmap_item_id.is_some() {
            compatible_brands.push(FourCC(*b"tmap"));
        }
        // Gain-map readers locate the tmap item through an `altr` entity
        // group where it precedes (is preferred to) the primary item.
        let grpl = tmap_item_id.map(|tmap_id| {
            let group_id = next_item_id; // ids share one space; keep unique
            let mut ids: ArrayVec<u32, 4> = ArrayVec::new();
            ids.push(u32::from(tmap_id));
            ids.push(u32::from(color_image_id));
            let mut altr = ArrayVec::new();
            altr.push((u32::from(group_id), ids));
            GrplBox { altr }
        });
        Ok(AvifFile {
            ftyp: FtypBox {
                major_brand: FourCC(*b"avif"),
                minor_version: 0,
                compatible_brands,
            },
            meta: MetaBox {
                hdlr: HdlrBox {},
                iinf: IinfBox { items: image_items },
                pitm: PitmBox(color_image_id),
                iloc: IlocBox {
                    absolute_offset_start: None,
                    items: iloc_items,
                },
                iprp: IprpBox {
                    ipco,
                    ipma: IpmaBox { entries: ipma_entries },
                },
                iref: IrefBox { entries: irefs, multi_entries: multi_irefs },
                grpl,
            },
            mdat: MdatBox,
        })
    }

    fn build_color_ipma(
        &self,
        ipco: &mut IpcoBox,
        ispe_prop: u8,
        color_image_id: u16,
        color_depth_bits: u8,
        color_av1_data: &[u8],
    ) -> io::Result<IpmaEntry> {
        // Av1C is redundant with the AV1 sequence header, but Chrome requires it
        // and validates that it matches — so the profile written here is READ
        // OUT of the payload's own sequence header, not taken from the caller.
        // `Aviffy`'s defaults (`min_seq_profile` 1, `chroma_subsampling` NONE)
        // describe a 4:4:4 stream, so a caller that sets only the colour knobs
        // used to mux a 4:2:0 profile-0 payload with an av1C claiming profile 1
        // / 4:4:4 — an illegal pair that our own decoder ignores (it reads the
        // sequence header) but a strict consumer rejects. See the appended
        // `av1c_*` tests and `zenmetrics/benchmarks/avif_hdr_arm_plan_2026-09-02.md` §10.4c.
        //
        // AV1 spec 5.5.2 ties chroma to profile for the two profiles that admit
        // exactly one chroma format, which is what makes this derivable from the
        // profile alone rather than merely checkable:
        //   profile 0 (Main):         4:2:0 or monochrome -> ssx = ssy = 1
        //   profile 1 (High):         4:4:4, never mono    -> ssx = ssy = 0
        //   profile 2 (Professional): 4:2:2, or any 12-bit -> ambiguous, so the
        //                                                     caller's subsampling stands
        // A payload with no readable sequence header (pre-split OBUs, fixtures)
        // falls back to the caller's settings — the pre-2026-09-02 behaviour.
        // The derivation now covers the WHOLE `av1C`, not just the profile:
        // level, tier, depth, monochrome, chroma and the sample position are
        // all coded in the sequence header too, and two statements of one fact
        // drift. See `seq_header`'s module doc.
        let parsed = seq_header::parse(color_av1_data);
        let fallback_profile = if self.monochrome { 0 } else { self.min_seq_profile };
        // 12-bit is profile 2 only, so a depth/profile contradiction can never
        // emit `twelve_bit` under profile 0 or 1.
        let seq_profile = fallback_profile.max(if color_depth_bits >= 12 { 2 } else { 0 });
        let fallback_mono = self.monochrome && seq_profile != 1;
        let av1c_color = parsed.map_or_else(
            || Av1CBox {
                seq_profile,
                seq_level_idx_0: 31,
                seq_tier_0: false,
                high_bitdepth: color_depth_bits >= 10,
                twelve_bit: color_depth_bits >= 12,
                monochrome: fallback_mono,
                chroma_subsampling_x: seq_profile != 1 || fallback_mono,
                chroma_subsampling_y: match seq_profile {
                    0 => true,
                    1 => false,
                    _ => fallback_mono || self.chroma_subsampling.vertical,
                },
                chroma_sample_position: 0,
            },
            seq_header::SeqHeader::to_av1c,
        );
        let monochrome = av1c_color.monochrome;
        // pixi restates the payload's depth for the same reason the av1C does.
        let pixi_depth = parsed.map_or(color_depth_bits, |h| h.bit_depth);
        let av1c_color_prop = push_prop(ipco, IpcoProp::Av1C(av1c_color))?;
        // MIAF: pixi channel count reflects the coded image — 1 for
        // monochrome, 3 for color.
        let pixi_color = push_prop(ipco, IpcoProp::Pixi(PixiBox {
            channels: if monochrome { 1 } else { 3 },
            depth: pixi_depth,
        }))?;

        let mut ipma = IpmaEntry {
            item_id: color_image_id,
            prop_ids: from_array([ispe_prop, av1c_color_prop | ESSENTIAL_BIT, pixi_color]),
        };

        // ICC profile takes precedence over nclx if both are set.
        if let Some(ref icc_data) = self.icc_profile {
            let p = push_prop(ipco, IpcoProp::ColrIcc(ColrIccBox { icc_data: icc_data.clone() }))?;
            ipma.prop_ids.push(p);
        }
        // WHETHER a `colr` box is emitted stays the caller's decision (an
        // all-default declaration means "no nclx box", unchanged); what goes
        // IN it must agree with the payload. See `SeqHeader::agreeing_colr`
        // for why the CICP triple is taken per field rather than per flag.
        //
        // The predicate reads the CALLER's declaration, so a caller whose
        // colorimetry happens to EQUAL `ColrBox::default()` gets no nclx box at
        // all — the same drift in a weaker form (the container under-describes
        // rather than contradicts), and not hypothetical: `zenavif`'s aom seam
        // declares `{Bt709, Srgb, Bt601, full_range}`, which IS the default
        // whenever the encode is full-range, so every full-range file it muxed
        // carried no `colr`. That seam deliberately codes
        // `matrix_coefficients = 2` in the bitstream and relies on `colr` to
        // carry BT.601 — so in exactly that case nothing carried it.
        //
        // Fixed under STRICT mode only. A caller who has asked for the
        // container to describe the payload accurately wants it described even
        // when the description matches this crate's defaults; a caller who has
        // not is left byte-for-byte where it was, which is why the bare
        // `serialize()` entry point sees no change.
        if self.strict_payload_agreement || self.colr_declared || self.colr != ColrBox::default() {
            let colr = parsed.map_or(self.colr, |h| h.agreeing_colr(self.colr));
            let p = push_prop(ipco, IpcoProp::Colr(colr))?;
            ipma.prop_ids.push(p);
        }
        if let Some(clli) = self.clli {
            ipma.prop_ids.push(push_prop(ipco, IpcoProp::Clli(clli))?);
        }
        if let Some(mdcv) = self.mdcv {
            ipma.prop_ids.push(push_prop(ipco, IpcoProp::Mdcv(mdcv))?);
        }
        if let Some(irot) = self.irot {
            ipma.prop_ids.push(push_prop(ipco, IpcoProp::Irot(irot))? | ESSENTIAL_BIT);
        }
        if let Some(imir) = self.imir {
            ipma.prop_ids.push(push_prop(ipco, IpcoProp::Imir(imir))? | ESSENTIAL_BIT);
        }
        if let Some(clap) = self.clap {
            ipma.prop_ids.push(push_prop(ipco, IpcoProp::Clap(clap))? | ESSENTIAL_BIT);
        }
        if let Some(pasp) = self.pasp {
            ipma.prop_ids.push(push_prop(ipco, IpcoProp::Pasp(pasp))?);
        }
        Ok(ipma)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_alpha_track<'data>(
        &'data self,
        image_items: &mut ArrayVec<InfeBox, 8>,
        ipma_entries: &mut ArrayVec<IpmaEntry, 4>,
        irefs: &mut ArrayVec<IrefEntryBox, 6>,
        iloc_items: &mut ArrayVec<IlocItem<'data>, 8>,
        ipco: &mut IpcoBox,
        ispe_prop: u8,
        color_image_id: u16,
        alpha_image_id: u16,
        alpha_depth_bits: u8,
        alpha_data: &'data [u8],
    ) -> io::Result<()> {
        image_items.push(InfeBox {
            id: alpha_image_id,
            typ: FourCC(*b"av01"),
            name: "",
            content_type: "",
        });
        irefs.push(IrefEntryBox {
            from_id: alpha_image_id,
            to_id: color_image_id,
            typ: FourCC(*b"auxl"),
        });
        if self.premultiplied_alpha {
            irefs.push(IrefEntryBox {
                from_id: color_image_id,
                to_id: alpha_image_id,
                typ: FourCC(*b"prem"),
            });
        }

        // The alpha item is a SEPARATE AV1 stream with its own sequence
        // header, so its `av1C` is derived from ITS payload — not from the
        // colour item's depth, which is all this had to go on before. Nothing
        // required the two to be coded at the same depth; they simply always
        // were, so a caller who split them would have muxed a lying `av1C`
        // with no error.
        let alpha_parsed = seq_header::parse(alpha_data);
        let alpha_depth = alpha_parsed.map_or(alpha_depth_bits, |h| h.bit_depth);
        let av1c_alpha_prop = push_prop(ipco, IpcoProp::Av1C(alpha_parsed.map_or(
            Av1CBox {
                seq_profile: if alpha_depth_bits >= 12 { 2 } else { 0 },
                seq_level_idx_0: 31,
                seq_tier_0: false,
                high_bitdepth: alpha_depth_bits >= 10,
                twelve_bit: alpha_depth_bits >= 12,
                monochrome: true,
                chroma_subsampling_x: true,
                chroma_subsampling_y: true,
                chroma_sample_position: 0,
            },
            seq_header::SeqHeader::to_av1c,
        )))?;
        let pixi_1 = push_prop(ipco, IpcoProp::Pixi(PixiBox { channels: 1, depth: alpha_depth }))?;
        let auxc_prop = push_prop(ipco, IpcoProp::AuxC(AuxCBox {
            urn: "urn:mpeg:mpegB:cicp:systems:auxiliary:alpha",
        }))?;

        ipma_entries.push(IpmaEntry {
            item_id: alpha_image_id,
            prop_ids: from_array([ispe_prop, av1c_alpha_prop | ESSENTIAL_BIT, auxc_prop, pixi_1]),
        });

        // Alpha-first iloc order lets a partial decode show alpha before color.
        iloc_items.push(IlocItem {
            id: alpha_image_id,
            extents: from_array([IlocExtent { data: alpha_data }]),
        });
        Ok(())
    }

    /// Panics if the input arguments were invalid (or the
    /// [`Self::set_max_output_bytes`] cap is exceeded). Use
    /// [`Self::try_to_vec`] or [`Self::write`] to handle the errors instead.
    #[must_use]
    #[track_caller]
    pub fn to_vec(&self, color_av1_data: &[u8], alpha_av1_data: Option<&[u8]>, width: u32, height: u32, depth_bits: u8) -> Vec<u8> {
        self.try_to_vec(color_av1_data, alpha_av1_data, width, height, depth_bits).unwrap()
    }

    /// Fallible variant of [`Self::to_vec`]: returns the serialized AVIF as
    /// bytes, or a located [`SerializeError`] on invalid input (e.g.
    /// `depth_bits` not 8/10/12), an exceeded
    /// [`Self::set_max_output_bytes`] cap, or allocation failure — instead
    /// of panicking (zenavif-serialize#6).
    ///
    /// Prefer this on request paths that cannot afford a panic; `to_vec`
    /// remains the panic-on-misuse convenience wrapper.
    pub fn try_to_vec(&self, color_av1_data: &[u8], alpha_av1_data: Option<&[u8]>, width: u32, height: u32, depth_bits: u8) -> Result<Vec<u8>> {
        let mut file = self.checked_boxes(color_av1_data, alpha_av1_data, width, height, depth_bits)?;
        let mut out = Vec::new();
        file.write_to_vec(&mut out).map_err(|e| at!(SerializeError::from(e)))?;
        Ok(out)
    }

    /// Set chroma subsampling. Use [`ChromaSubsampling::NONE`] for 4:4:4,
    /// [`ChromaSubsampling::YUV420`] for 4:2:0, etc.
    ///
    /// Also accepts `(bool, bool)` tuples for backward compatibility.
    ///
    /// `chroma_sample_position` is always 0. Don't use chroma subsampling with AVIF.
    #[inline]
    pub fn set_chroma_subsampling(&mut self, subsampling: impl Into<ChromaSubsampling>) -> &mut Self {
        self.chroma_subsampling = subsampling.into();
        self
    }

    /// Set whether the image is monochrome (grayscale).
    /// This is used to set the `monochrome` flag in the AV1 sequence header.
    #[inline]
    pub fn set_monochrome(&mut self, monochrome: bool) -> &mut Self {
        self.monochrome = monochrome;
        self
    }

    /// Set exif metadata to be included in the AVIF file as a separate item.
    #[inline]
    pub fn set_exif(&mut self, exif: Vec<u8>) -> &mut Self {
        self.exif_item = Some(exif_item(&exif).into_owned());
        self.exif = Some(exif);
        self
    }

    /// Fallback AV1 `seq_profile` for the `av1C` box, used only when the
    /// colour payload carries no readable `OBU_SEQUENCE_HEADER`.
    ///
    /// Since 2026-09-02 the muxed `av1C` profile is read out of the
    /// payload's own sequence header (strict consumers cross-validate the
    /// two, so restating a caller-chosen value could produce an illegal
    /// pair). When a header IS readable this setting is ignored; when none
    /// is (pre-split OBUs, fixtures) this value stands in, and a 12-bit
    /// colour depth still raises the emitted profile to 2 regardless.
    #[inline]
    pub fn set_seq_profile(&mut self, seq_profile: u8) -> &mut Self {
        self.min_seq_profile = seq_profile;
        self
    }

    #[inline]
    pub fn set_width(&mut self, width: u32) -> &mut Self {
        self.width = width;
        self
    }

    #[inline]
    pub fn set_height(&mut self, height: u32) -> &mut Self {
        self.height = height;
        self
    }

    /// 8, 10 or 12.
    #[inline]
    pub fn set_bit_depth(&mut self, bit_depth: u8) -> &mut Self {
        self.bit_depth = bit_depth;
        self
    }

    /// Set whether image's colorspace uses premultiplied alpha, i.e. RGB channels were multiplied by their alpha value,
    /// so that transparent areas are all black. Image decoders will be instructed to undo the premultiplication.
    ///
    /// Premultiplied alpha images usually compress better and tolerate heavier compression, but
    /// may not be supported correctly by less capable AVIF decoders.
    ///
    /// This just sets the configuration property. The pixel data must have already been processed before compression.
    /// If a decoder displays semitransparent colors too dark, it doesn't support premultiplied alpha.
    /// If a decoder displays semitransparent colors too bright, you didn't premultiply the colors before encoding.
    ///
    /// If you're not using premultiplied alpha, consider bleeding RGB colors into transparent areas,
    /// otherwise there may be unwanted outlines around edges of transparency.
    #[inline]
    pub fn set_premultiplied_alpha(&mut self, is_premultiplied: bool) -> &mut Self {
        self.premultiplied_alpha = is_premultiplied;
        self
    }

    #[doc(hidden)]
    pub fn premultiplied_alpha(&mut self, is_premultiplied: bool) -> &mut Self {
        self.set_premultiplied_alpha(is_premultiplied)
    }
}

#[inline(always)]
fn from_array<const L1: usize, const L2: usize, T: Copy>(array: [T; L1]) -> ArrayVec<T, L2> {
    assert!(L1 <= L2);
    let mut tmp = ArrayVec::new_const();
    let _ = tmp.try_extend_from_slice(&array);
    tmp
}

/// The 4-byte `exif_tiff_header_offset` prefix that a HEIF/MIAF Exif item must
/// carry ahead of its TIFF block. Zero means the TIFF starts right after it.
const EXIF_TIFF_OFFSET_ZERO: [u8; 4] = 0_u32.to_be_bytes();

/// Build the iloc extents for an `Exif` item.
///
/// The HEIF/MIAF Exif item format requires the payload to begin with a 4-byte
/// `exif_tiff_header_offset`. If the caller already supplied a framed item (the
/// offset prefix plus a TIFF header where it points), it's emitted unchanged.
/// Otherwise the input is treated as a raw TIFF block and the zero-offset header
/// is prepended. Either way the item is one contiguous extent: ffmpeg's AVIF
/// demuxer refuses an Exif item split across extents (zenavif#52).
fn exif_item(exif: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if looks_like_heif_exif_item(exif) {
        return std::borrow::Cow::Borrowed(exif);
    }
    std::borrow::Cow::Owned([&EXIF_TIFF_OFFSET_ZERO[..], exif].concat())
}

/// Whether `exif` already starts with a 4-byte `exif_tiff_header_offset` that
/// points at a TIFF header (i.e. it's an already-framed HEIF/MIAF Exif item).
fn looks_like_heif_exif_item(exif: &[u8]) -> bool {
    let Some(offset_bytes) = exif.get(..4) else {
        return false;
    };
    let tiff_offset = u32::from_be_bytes(offset_bytes.try_into().unwrap()) as usize;
    let Some(tiff_start) = 4_usize.checked_add(tiff_offset) else {
        return false;
    };

    exif.get(tiff_start..).is_some_and(looks_like_tiff_header)
}

/// Whether `data` begins with a little-endian (`II*\0`) or big-endian (`MM\0*`)
/// TIFF byte-order marker.
fn looks_like_tiff_header(data: &[u8]) -> bool {
    data.starts_with(b"II\x2a\0") || data.starts_with(b"MM\0\x2a")
}

/// See [`serialize`] for description. This one makes a `Vec` instead of using `io::Write`.
///
/// Panics on invalid input (e.g. bad `depth_bits`); prefer
/// [`try_serialize_to_vec`] on paths that cannot afford a panic.
#[must_use]
#[track_caller]
pub fn serialize_to_vec(color_av1_data: &[u8], alpha_av1_data: Option<&[u8]>, width: u32, height: u32, depth_bits: u8) -> Vec<u8> {
    Aviffy::new().to_vec(color_av1_data, alpha_av1_data, width, height, depth_bits)
}

/// Fallible variant of [`serialize_to_vec`]: returns a located
/// [`SerializeError`] on invalid input instead of panicking
/// (zenavif-serialize#6).
pub fn try_serialize_to_vec(color_av1_data: &[u8], alpha_av1_data: Option<&[u8]>, width: u32, height: u32, depth_bits: u8) -> Result<Vec<u8>> {
    Aviffy::new().try_to_vec(color_av1_data, alpha_av1_data, width, height, depth_bits)
}

#[test]
fn test_roundtrip_parse_mp4() {
    let test_img = b"av12356abc";
    let avif = serialize_to_vec(test_img, None, 10, 20, 8);

    let ctx = mp4parse::read_avif(&mut avif.as_slice(), mp4parse::ParseStrictness::Normal).unwrap();

    assert_eq!(&test_img[..], ctx.primary_item_coded_data().unwrap());
}

#[test]
fn test_roundtrip_parse_mp4_alpha() {
    let test_img = b"av12356abc";
    let test_a = b"alpha";
    let avif = serialize_to_vec(test_img, Some(test_a), 10, 20, 8);

    let ctx = mp4parse::read_avif(&mut avif.as_slice(), mp4parse::ParseStrictness::Normal).unwrap();

    assert_eq!(&test_img[..], ctx.primary_item_coded_data().unwrap());
    assert_eq!(&test_a[..], ctx.alpha_item_coded_data().unwrap());
}

/// zenavif-serialize#6: the fallible Vec APIs must return `Err` (not panic)
/// on invalid input, and produce byte-identical output on valid input.
#[test]
fn try_to_vec_errors_instead_of_panicking() {
    let test_img = b"av12356abc";

    // Invalid depth: Err, not panic.
    let err = Aviffy::new().try_to_vec(test_img, None, 10, 20, 9).unwrap_err();
    assert!(matches!(err.error(), SerializeError::InvalidInput(_)), "{err}");
    let err = try_serialize_to_vec(test_img, None, 10, 20, 42).unwrap_err();
    assert!(matches!(err.error(), SerializeError::InvalidInput(_)), "{err}");

    // Missing dimensions: Err, not panic.
    assert!(Aviffy::new().try_to_vec(test_img, None, 0, 0, 8).is_err());

    // Valid input: identical bytes to the panicking wrappers.
    let fallible = Aviffy::new().try_to_vec(test_img, None, 10, 20, 8).unwrap();
    let panicky = Aviffy::new().to_vec(test_img, None, 10, 20, 8);
    assert_eq!(fallible, panicky);
    assert_eq!(
        try_serialize_to_vec(test_img, None, 10, 20, 8).unwrap(),
        serialize_to_vec(test_img, None, 10, 20, 8)
    );
}

/// The panic-on-misuse contract of `to_vec` is unchanged (zenavif-serialize#6
/// is additive).
#[test]
#[should_panic]
fn to_vec_still_panics_on_bad_depth() {
    let _ = Aviffy::new().to_vec(b"av1", None, 10, 20, 9);
}

/// zenavif-serialize#3: opt-in output-size cap fires before any output.
#[test]
fn max_output_bytes_cap_is_enforced() {
    let test_img = b"av12356abc";

    // A cap far below any real AVIF: everything fails cleanly.
    let mut capped = Aviffy::new();
    capped.set_max_output_bytes(16);
    let err = capped.try_to_vec(test_img, None, 10, 20, 8).unwrap_err();
    assert!(matches!(err.error(), SerializeError::InvalidInput(_)), "{err}");

    // The streaming writer rejects it before writing a single byte.
    let mut sink = Vec::new();
    assert!(capped.write(&mut sink, test_img, None, 10, 20, 8).is_err());
    assert!(sink.is_empty(), "cap must fire before any output is produced");

    // A generous cap changes nothing.
    let mut roomy = Aviffy::new();
    roomy.with_max_output_bytes(1 << 20);
    let capped_out = roomy.try_to_vec(test_img, None, 10, 20, 8).unwrap();
    let uncapped_out = Aviffy::new().try_to_vec(test_img, None, 10, 20, 8).unwrap();
    assert_eq!(capped_out, uncapped_out);
}

#[test]
fn test_roundtrip_parse_exif() {
    let test_img = b"av12356abc";
    let test_a = b"alpha";
    let avif = Aviffy::new()
        .set_exif(test_tiff_exif())
        .to_vec(test_img, Some(test_a), 10, 20, 8);

    let ctx = mp4parse::read_avif(&mut avif.as_slice(), mp4parse::ParseStrictness::Normal).unwrap();

    assert_eq!(&test_img[..], ctx.primary_item_coded_data().unwrap());
    assert_eq!(&test_a[..], ctx.alpha_item_coded_data().unwrap());
}

#[test]
fn set_exif_stores_input_bytes_unchanged() {
    // `set_exif` must not pre-frame: framing happens at serialization time.
    let tiff_exif = test_tiff_exif();
    let mut aviffy = Aviffy::new();
    aviffy.set_exif(tiff_exif.clone());
    assert_eq!(Some(tiff_exif), aviffy.exif);
}

#[test]
fn raw_tiff_exif_is_framed_into_one_item() {
    // Raw TIFF input gets a 4-byte zero `exif_tiff_header_offset` prepended,
    // in the same buffer: one iloc extent (zenavif#52).
    let tiff_exif = test_tiff_exif();
    let item = exif_item(&tiff_exif);

    assert_eq!(&EXIF_TIFF_OFFSET_ZERO[..], &item[..4]);
    assert_eq!(tiff_exif.as_slice(), &item[4..]);
}

#[test]
fn heif_exif_item_uses_single_extent() {
    // Already-framed HEIF/MIAF Exif item is emitted unchanged.
    let expected = test_heif_exif(&test_tiff_exif());
    let item = exif_item(&expected);

    assert!(matches!(item, std::borrow::Cow::Borrowed(_)), "unchanged, not copied");
    assert_eq!(expected.as_slice(), &item[..]);
}

#[test]
fn heif_exif_item_with_nonzero_offset_uses_single_extent() {
    // A non-zero offset that still points at a TIFF header is treated as framed.
    let mut expected = 2_u32.to_be_bytes().to_vec();
    expected.extend_from_slice(&[0, 0]);
    expected.extend_from_slice(&test_tiff_exif());
    let item = exif_item(&expected);

    assert!(matches!(item, std::borrow::Cow::Borrowed(_)), "unchanged, not copied");
    assert_eq!(expected.as_slice(), &item[..]);
}

#[test]
fn writes_heif_exif_header_before_raw_tiff_exif() {
    // End-to-end: the serialized file contains the framed `[0u32][TIFF]` bytes.
    let tiff_exif = test_tiff_exif();
    let expected = test_heif_exif(&tiff_exif);
    let avif = Aviffy::new().set_exif(tiff_exif).to_vec(b"av12356abc", None, 10, 20, 8);

    assert!(avif.windows(expected.len()).any(|window| window == expected));
}

#[cfg(test)]
fn test_heif_exif(tiff_exif: &[u8]) -> Vec<u8> {
    let mut heif_exif = 0_u32.to_be_bytes().to_vec();
    heif_exif.extend_from_slice(tiff_exif);
    heif_exif
}

/// A minimal but structurally valid little-endian TIFF Exif block (`II*\0` …).
#[cfg(test)]
fn test_tiff_exif() -> Vec<u8> {
    let make = b"zenavif-serialize\0";
    let ifd0_offset = 8_u32;
    let ifd0_entry_count = 1_u16;
    let make_value_offset = 8 + 2 + 12 + 4;

    let mut exif = Vec::new();
    exif.extend_from_slice(b"II");
    exif.extend_from_slice(&42_u16.to_le_bytes());
    exif.extend_from_slice(&ifd0_offset.to_le_bytes());

    exif.extend_from_slice(&ifd0_entry_count.to_le_bytes());
    exif.extend_from_slice(&0x010f_u16.to_le_bytes());
    exif.extend_from_slice(&2_u16.to_le_bytes());
    exif.extend_from_slice(&(make.len() as u32).to_le_bytes());
    exif.extend_from_slice(&(make_value_offset as u32).to_le_bytes());
    exif.extend_from_slice(&0_u32.to_le_bytes());
    exif.extend_from_slice(make);

    exif
}

#[test]
fn test_roundtrip_parse_avif() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let test_alpha = [77, 88, 99];
    let avif = serialize_to_vec(&test_img, Some(&test_alpha), 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();

    assert_eq!(&test_img[..], parser.primary_data().unwrap().as_ref());
    assert_eq!(&test_alpha[..], parser.alpha_data().unwrap().unwrap().as_ref());
}

#[test]
fn test_roundtrip_parse_avif_colr() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let test_alpha = [77, 88, 99];
    let avif = Aviffy::new()
        .matrix_coefficients(constants::MatrixCoefficients::Bt709)
        .to_vec(&test_img, Some(&test_alpha), 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();

    assert_eq!(&test_img[..], parser.primary_data().unwrap().as_ref());
    assert_eq!(&test_alpha[..], parser.alpha_data().unwrap().unwrap().as_ref());
}

#[test]
fn premultiplied_flag() {
    let test_img = [1,2,3,4];
    let test_alpha = [55,66,77,88,99];
    let avif = Aviffy::new().premultiplied_alpha(true).to_vec(&test_img, Some(&test_alpha), 5, 5, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();

    assert!(parser.premultiplied_alpha());
    assert_eq!(&test_img[..], parser.primary_data().unwrap().as_ref());
    assert_eq!(&test_alpha[..], parser.alpha_data().unwrap().unwrap().as_ref());
}

#[test]
fn monochrome_primary_av1c_and_pixi() {
    let test_img = [9u8, 8, 7, 6];
    let avif = Aviffy::new()
        .set_monochrome(true)
        .to_vec(&test_img, None, 4, 4, 8);

    // av1C payload for mono 8-bit: marker|version = 0x81, then
    // profile(3) | level(5) = 0b000_11111, then tier(1)|hbd(1)|12b(1)|
    // mono(1)|subx(1)|suby(1)|csp(2) = 0b0_0_0_1_1_1_00 = 0x1C.
    let av1c_pos = avif
        .windows(4)
        .position(|w| w == b"av1C")
        .expect("av1C box present");
    let payload = &avif[av1c_pos + 4..av1c_pos + 8];
    assert_eq!(payload[0], 0x81, "av1C marker/version");
    assert_eq!(payload[1] >> 5, 0, "monochrome 8-bit must be seq_profile 0");
    assert_eq!((payload[2] >> 4) & 1, 1, "mono_chrome flag set");
    assert_eq!((payload[2] >> 3) & 1, 1, "chroma_subsampling_x forced to 1");
    assert_eq!((payload[2] >> 2) & 1, 1, "chroma_subsampling_y forced to 1");

    // pixi for the primary: version+flags(4) then num_channels=1, depth=8.
    let pixi_pos = avif
        .windows(4)
        .position(|w| w == b"pixi")
        .expect("pixi box present");
    assert_eq!(
        &avif[pixi_pos + 4..pixi_pos + 10],
        &[0, 0, 0, 0, 1, 8],
        "monochrome pixi must declare 1 channel"
    );

    // Still parses as a normal AVIF with the payload intact.
    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    assert_eq!(&test_img[..], parser.primary_data().unwrap().as_ref());
}

#[test]
fn color_primary_av1c_and_pixi_unchanged() {
    let test_img = [1u8, 2, 3];
    let avif = Aviffy::new().to_vec(&test_img, None, 4, 4, 8);
    let av1c_pos = avif.windows(4).position(|w| w == b"av1C").unwrap();
    let payload = &avif[av1c_pos + 4..av1c_pos + 8];
    assert_eq!((payload[2] >> 4) & 1, 0, "color image: mono_chrome clear");
    let pixi_pos = avif.windows(4).position(|w| w == b"pixi").unwrap();
    assert_eq!(&avif[pixi_pos + 4..pixi_pos + 10], &[0, 0, 0, 0, 3, 8]);
}

#[test]
fn size_required() {
    assert!(Aviffy::new().set_bit_depth(10).write_slice(&mut vec![], &[], None).is_err());
}

#[test]
fn depth_required() {
    assert!(Aviffy::new().set_width(1).set_height(1).write_slice(&mut vec![], &[], None).is_err());
}

#[test]
fn clli_roundtrip() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let avif = Aviffy::new()
        .set_content_light_level(1000, 400)
        .to_vec(&test_img, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let cll = parser.content_light_level().expect("clli box should be present");
    assert_eq!(cll.max_content_light_level, 1000);
    assert_eq!(cll.max_pic_average_light_level, 400);
}

#[test]
fn mdcv_roundtrip() {
    let test_img = [1, 2, 3, 4, 5, 6];
    // BT.2020 primaries (standard encoding: CIE xy × 50000)
    let primaries = [
        (8500, 39850),   // green
        (6550, 2300),    // blue
        (35400, 14600),  // red
    ];
    let white_point = (15635, 16450); // D65
    let max_luminance = 10_000_000; // 1000 cd/m²
    let min_luminance = 1;          // 0.0001 cd/m²

    let avif = Aviffy::new()
        .set_mastering_display(primaries, white_point, max_luminance, min_luminance)
        .to_vec(&test_img, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let mdcv = parser.mastering_display().expect("mdcv box should be present");
    assert_eq!(mdcv.primaries, primaries);
    assert_eq!(mdcv.white_point, white_point);
    assert_eq!(mdcv.max_luminance, max_luminance);
    assert_eq!(mdcv.min_luminance, min_luminance);
}

#[test]
fn hdr10_full_metadata() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let test_alpha = [77, 88, 99];
    let primaries = [
        (8500, 39850),
        (6550, 2300),
        (35400, 14600),
    ];
    let white_point = (15635, 16450);

    let avif = Aviffy::new()
        .set_transfer_characteristics(constants::TransferCharacteristics::Smpte2084)
        .set_color_primaries(constants::ColorPrimaries::Bt2020)
        .set_matrix_coefficients(constants::MatrixCoefficients::Bt2020Ncl)
        .set_content_light_level(4000, 1000)
        .set_mastering_display(primaries, white_point, 40_000_000, 50)
        .to_vec(&test_img, Some(&test_alpha), 10, 20, 10);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();

    // Verify CLLI
    let cll = parser.content_light_level().expect("clli box should be present");
    assert_eq!(cll.max_content_light_level, 4000);
    assert_eq!(cll.max_pic_average_light_level, 1000);

    // Verify MDCV
    let mdcv = parser.mastering_display().expect("mdcv box should be present");
    assert_eq!(mdcv.primaries, primaries);
    assert_eq!(mdcv.white_point, white_point);
    assert_eq!(mdcv.max_luminance, 40_000_000);
    assert_eq!(mdcv.min_luminance, 50);

    // Verify data integrity
    assert_eq!(parser.primary_data().unwrap().as_ref(), &test_img[..]);
    assert_eq!(parser.alpha_data().unwrap().unwrap().as_ref(), &test_alpha[..]);
}

#[test]
fn no_hdr_metadata_by_default() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let avif = serialize_to_vec(&test_img, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    assert!(parser.content_light_level().is_none());
    assert!(parser.mastering_display().is_none());
}

#[test]
fn rotation_roundtrip() {
    let test_img = [1, 2, 3, 4, 5, 6];
    for angle in 0..4u8 {
        let avif = Aviffy::new()
            .set_rotation(angle)
            .to_vec(&test_img, None, 10, 20, 8);

        let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
        let rot = parser.rotation().expect("irot box should be present");
        let expected_angle = match angle {
            0 => 0,
            1 => 90,
            2 => 180,
            3 => 270,
            _ => unreachable!(),
        };
        assert_eq!(rot.angle, expected_angle, "angle code {angle}");

        // Verify data still parses
        assert_eq!(parser.primary_data().unwrap().as_ref(), &test_img[..]);
    }
}

#[test]
fn mirror_roundtrip() {
    let test_img = [1, 2, 3, 4, 5, 6];
    for axis in 0..2u8 {
        let avif = Aviffy::new()
            .set_mirror(axis)
            .to_vec(&test_img, None, 10, 20, 8);

        let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
        let mir = parser.mirror().expect("imir box should be present");
        assert_eq!(mir.axis, axis);
    }
}

#[test]
fn clap_roundtrip() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let avif = Aviffy::new()
        .set_clean_aperture(ClapBox {
            width_n: 800, width_d: 1,
            height_n: 600, height_d: 1,
            horiz_off_n: 0, horiz_off_d: 1,
            vert_off_n: 0, vert_off_d: 1,
        })
        .to_vec(&test_img, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let clap = parser.clean_aperture().expect("clap box should be present");
    assert_eq!(clap.width_n, 800);
    assert_eq!(clap.width_d, 1);
    assert_eq!(clap.height_n, 600);
    assert_eq!(clap.height_d, 1);
    assert_eq!(clap.horiz_off_n, 0);
    assert_eq!(clap.horiz_off_d, 1);
    assert_eq!(clap.vert_off_n, 0);
    assert_eq!(clap.vert_off_d, 1);
}

#[test]
fn clap_with_negative_offset() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let avif = Aviffy::new()
        .set_clean_aperture(ClapBox {
            width_n: 640, width_d: 1,
            height_n: 480, height_d: 1,
            horiz_off_n: -10, horiz_off_d: 1,
            vert_off_n: -20, vert_off_d: 1,
        })
        .to_vec(&test_img, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let clap = parser.clean_aperture().expect("clap box should be present");
    assert_eq!(clap.horiz_off_n, -10);
    assert_eq!(clap.vert_off_n, -20);
}

#[test]
fn pasp_roundtrip() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let avif = Aviffy::new()
        .set_pixel_aspect_ratio(2, 1)
        .to_vec(&test_img, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let pasp = parser.pixel_aspect_ratio().expect("pasp box should be present");
    assert_eq!(pasp.h_spacing, 2);
    assert_eq!(pasp.v_spacing, 1);
}

#[test]
fn icc_profile_roundtrip() {
    let test_img = [1, 2, 3, 4, 5, 6];
    // Fake ICC profile data (real profiles are much larger, but any bytes work for roundtrip)
    let fake_icc = vec![0x00, 0x00, 0x00, 0x18, b'a', b'c', b's', b'p',
                        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let avif = Aviffy::new()
        .set_icc_profile(fake_icc.clone())
        .to_vec(&test_img, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let color_info = parser.color_info().expect("colr box should be present");
    match color_info {
        zenavif_parse::ColorInformation::IccProfile(data) => {
            assert_eq!(data.as_slice(), &fake_icc[..]);
        }
        _ => panic!("expected ICC profile color info, got {:?}", color_info),
    }
}

#[test]
fn icc_overrides_nclx() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let fake_icc = vec![1, 2, 3, 4];
    // Setting both ICC and nclx: ICC should win
    let avif = Aviffy::new()
        .set_color_primaries(constants::ColorPrimaries::Bt2020)
        .set_icc_profile(fake_icc.clone())
        .to_vec(&test_img, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    match parser.color_info() {
        Some(zenavif_parse::ColorInformation::IccProfile(data)) => {
            assert_eq!(data.as_slice(), &fake_icc[..]);
        }
        other => panic!("expected ICC profile, got {:?}", other),
    }
}

#[test]
fn xmp_roundtrip() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let xmp_data = b"<x:xmpmeta xmlns:x='adobe:ns:meta/'><test/></x:xmpmeta>".to_vec();

    let avif = Aviffy::new()
        .set_xmp(xmp_data.clone())
        .to_vec(&test_img, None, 10, 20, 8);

    // Verify the primary data is intact
    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    assert_eq!(parser.primary_data().unwrap().as_ref(), &test_img[..]);

    // Verify XMP data is somewhere in the file
    let xmp_str = b"<x:xmpmeta";
    assert!(avif.windows(xmp_str.len()).any(|w| w == xmp_str),
        "XMP data should be present in AVIF file");
}

#[test]
fn rotation_and_mirror_combined() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let avif = Aviffy::new()
        .set_rotation(1)  // 90° CCW
        .set_mirror(0)    // vertical axis
        .to_vec(&test_img, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let rot = parser.rotation().expect("irot should be present");
    let mir = parser.mirror().expect("imir should be present");
    assert_eq!(rot.angle, 90);
    assert_eq!(mir.axis, 0);
}

#[test]
fn all_properties_combined() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let test_alpha = [77, 88, 99];
    let avif = Aviffy::new()
        .set_rotation(2)
        .set_mirror(1)
        .set_clean_aperture(ClapBox {
            width_n: 8, width_d: 1,
            height_n: 18, height_d: 1,
            horiz_off_n: 0, horiz_off_d: 1,
            vert_off_n: 0, vert_off_d: 1,
        })
        .set_pixel_aspect_ratio(1, 1)
        .set_content_light_level(1000, 400)
        .set_mastering_display(
            [(8500, 39850), (6550, 2300), (35400, 14600)],
            (15635, 16450), 10_000_000, 50,
        )
        .to_vec(&test_img, Some(&test_alpha), 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    assert_eq!(parser.rotation().unwrap().angle, 180);
    assert_eq!(parser.mirror().unwrap().axis, 1);
    assert!(parser.clean_aperture().is_some());
    assert!(parser.pixel_aspect_ratio().is_some());
    assert!(parser.content_light_level().is_some());
    assert!(parser.mastering_display().is_some());

    assert_eq!(parser.primary_data().unwrap().as_ref(), &test_img[..]);
    assert_eq!(parser.alpha_data().unwrap().unwrap().as_ref(), &test_alpha[..]);
}

// Tests using avif-parse (upstream parser) to verify broad compatibility.
// avif-parse v2.0 only exposes primary_item, alpha_item, premultiplied_alpha,
// clli, and mdcv. For other features we verify it at least parses without panic.

/// Helper: parse with avif-parse, return AvifData. Panics on parse failure.
#[cfg(test)]
fn parse_with_avif_parse(avif: &[u8]) -> avif_parse::AvifData {
    avif_parse::read_avif(&mut &*avif)
        .unwrap_or_else(|e| panic!("avif-parse failed to parse: {e:?}"))
}

#[test]
fn avif_parse_basic_roundtrip() {
    let color = b"av1colordata";
    let avif = serialize_to_vec(color, None, 10, 20, 8);
    let parsed = parse_with_avif_parse(&avif);
    assert_eq!(parsed.primary_item.as_slice(), &color[..]);
    assert!(parsed.alpha_item.is_none());
}

#[test]
fn avif_parse_alpha_roundtrip() {
    let color = b"av1colordata";
    let alpha = b"alphadata";
    let avif = serialize_to_vec(color, Some(alpha), 10, 20, 8);
    let parsed = parse_with_avif_parse(&avif);
    assert_eq!(parsed.primary_item.as_slice(), &color[..]);
    assert_eq!(parsed.alpha_item.unwrap().as_slice(), &alpha[..]);
}

#[test]
fn avif_parse_premultiplied_alpha() {
    let color = [1, 2, 3, 4];
    let alpha = [55, 66, 77, 88];
    let avif = Aviffy::new().premultiplied_alpha(true)
        .to_vec(&color, Some(&alpha), 5, 5, 8);
    let parsed = parse_with_avif_parse(&avif);
    assert!(parsed.premultiplied_alpha);
    assert_eq!(parsed.primary_item.as_slice(), &color[..]);
    assert_eq!(parsed.alpha_item.unwrap().as_slice(), &alpha[..]);
}

#[test]
fn avif_parse_clli_roundtrip() {
    let img = [1, 2, 3, 4, 5, 6];
    let avif = Aviffy::new()
        .set_content_light_level(1000, 400)
        .to_vec(&img, None, 10, 20, 8);
    let parsed = parse_with_avif_parse(&avif);
    let cll = parsed.content_light_level.expect("clli should be present");
    assert_eq!(cll.max_content_light_level, 1000);
    assert_eq!(cll.max_pic_average_light_level, 400);
}

#[test]
fn avif_parse_mdcv_roundtrip() {
    let img = [1, 2, 3, 4, 5, 6];
    let primaries = [(8500, 39850), (6550, 2300), (35400, 14600)];
    let avif = Aviffy::new()
        .set_mastering_display(primaries, (15635, 16450), 10_000_000, 50)
        .to_vec(&img, None, 10, 20, 8);
    let parsed = parse_with_avif_parse(&avif);
    let mdcv = parsed.mastering_display.expect("mdcv should be present");
    assert_eq!(mdcv.primaries, primaries);
    assert_eq!(mdcv.white_point, (15635, 16450));
    assert_eq!(mdcv.max_luminance, 10_000_000);
    assert_eq!(mdcv.min_luminance, 50);
}

#[test]
fn avif_parse_hdr10_full() {
    let img = [1, 2, 3, 4, 5, 6];
    let alpha = [77, 88, 99];
    let avif = Aviffy::new()
        .set_transfer_characteristics(constants::TransferCharacteristics::Smpte2084)
        .set_color_primaries(constants::ColorPrimaries::Bt2020)
        .set_matrix_coefficients(constants::MatrixCoefficients::Bt2020Ncl)
        .set_content_light_level(4000, 1000)
        .set_mastering_display(
            [(8500, 39850), (6550, 2300), (35400, 14600)],
            (15635, 16450), 40_000_000, 50,
        )
        .to_vec(&img, Some(&alpha), 10, 20, 10);
    let parsed = parse_with_avif_parse(&avif);
    assert_eq!(parsed.primary_item.as_slice(), &img[..]);
    assert_eq!(parsed.alpha_item.unwrap().as_slice(), &alpha[..]);
    assert!(parsed.content_light_level.is_some());
    assert!(parsed.mastering_display.is_some());
}

// The following tests verify avif-parse doesn't crash on features it
// doesn't expose fields for (transforms, metadata, animation, grid).

#[test]
fn avif_parse_survives_rotation() {
    let img = [1, 2, 3, 4, 5, 6];
    for angle in 0..4u8 {
        let avif = Aviffy::new().set_rotation(angle).to_vec(&img, None, 10, 20, 8);
        let parsed = parse_with_avif_parse(&avif);
        assert_eq!(parsed.primary_item.as_slice(), &img[..]);
    }
}

#[test]
fn avif_parse_survives_mirror() {
    let img = [1, 2, 3, 4, 5, 6];
    for axis in 0..2u8 {
        let avif = Aviffy::new().set_mirror(axis).to_vec(&img, None, 10, 20, 8);
        let parsed = parse_with_avif_parse(&avif);
        assert_eq!(parsed.primary_item.as_slice(), &img[..]);
    }
}

#[test]
fn avif_parse_survives_clap() {
    let img = [1, 2, 3, 4, 5, 6];
    let avif = Aviffy::new()
        .set_clean_aperture(ClapBox {
            width_n: 800, width_d: 1,
            height_n: 600, height_d: 1,
            horiz_off_n: 0, horiz_off_d: 1,
            vert_off_n: 0, vert_off_d: 1,
        })
        .to_vec(&img, None, 10, 20, 8);
    let parsed = parse_with_avif_parse(&avif);
    assert_eq!(parsed.primary_item.as_slice(), &img[..]);
}

#[test]
fn avif_parse_survives_pasp() {
    let img = [1, 2, 3, 4, 5, 6];
    let avif = Aviffy::new().set_pixel_aspect_ratio(2, 1).to_vec(&img, None, 10, 20, 8);
    let parsed = parse_with_avif_parse(&avif);
    assert_eq!(parsed.primary_item.as_slice(), &img[..]);
}

#[test]
fn avif_parse_survives_icc_profile() {
    let img = [1, 2, 3, 4, 5, 6];
    let icc = vec![0, 0, 0, 24, b'a', b'c', b's', b'p', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let avif = Aviffy::new().set_icc_profile(icc).to_vec(&img, None, 10, 20, 8);
    let parsed = parse_with_avif_parse(&avif);
    assert_eq!(parsed.primary_item.as_slice(), &img[..]);
}

#[test]
fn avif_parse_survives_exif() {
    let img = b"av1colordata";
    let avif = Aviffy::new()
        .set_exif(b"exifdata".to_vec())
        .to_vec(img, None, 10, 20, 8);
    let parsed = parse_with_avif_parse(&avif);
    assert_eq!(parsed.primary_item.as_slice(), &img[..]);
}

#[test]
fn avif_parse_survives_xmp() {
    let img = [1, 2, 3, 4, 5, 6];
    let avif = Aviffy::new()
        .set_xmp(b"<x:xmpmeta/>".to_vec())
        .to_vec(&img, None, 10, 20, 8);
    let parsed = parse_with_avif_parse(&avif);
    assert_eq!(parsed.primary_item.as_slice(), &img[..]);
}

#[test]
fn avif_parse_survives_all_properties() {
    let img = [1, 2, 3, 4, 5, 6];
    let alpha = [77, 88, 99];
    let avif = Aviffy::new()
        .set_rotation(2)
        .set_mirror(1)
        .set_clean_aperture(ClapBox {
            width_n: 8, width_d: 1,
            height_n: 18, height_d: 1,
            horiz_off_n: 0, horiz_off_d: 1,
            vert_off_n: 0, vert_off_d: 1,
        })
        .set_pixel_aspect_ratio(1, 1)
        .set_content_light_level(1000, 400)
        .set_mastering_display(
            [(8500, 39850), (6550, 2300), (35400, 14600)],
            (15635, 16450), 10_000_000, 50,
        )
        .set_exif(b"exif".to_vec())
        .set_xmp(b"<xmp/>".to_vec())
        .to_vec(&img, Some(&alpha), 10, 20, 8);
    let parsed = parse_with_avif_parse(&avif);
    assert_eq!(parsed.primary_item.as_slice(), &img[..]);
    assert_eq!(parsed.alpha_item.unwrap().as_slice(), &alpha[..]);
    assert!(parsed.content_light_level.is_some());
    assert!(parsed.mastering_display.is_some());
}

#[test]
fn avif_parse_survives_animated() {
    use crate::animated::{AnimatedImage, AnimFrame};
    let mut anim = AnimatedImage::new();
    anim.set_timescale(1000);
    anim.set_color_config(boxes::Av1CBox {
        seq_profile: 0, seq_level_idx_0: 4, seq_tier_0: false,
        high_bitdepth: false, twelve_bit: false, monochrome: false,
        chroma_subsampling_x: true, chroma_subsampling_y: true,
        chroma_sample_position: 0,
    });
    let frames = [
        AnimFrame::new(b"frame0data", 33).with_sync(true),
        AnimFrame::new(b"frame1data", 33),
    ];
    let avif = anim.serialize(320, 240, &frames, b"seqhdr", None);
    // avif-parse may or may not support avis brand, but must not crash
    let _ = avif_parse::read_avif(&mut avif.as_slice());
}

#[test]
fn avif_parse_survives_grid() {
    use crate::grid::GridImage;
    let tiles: Vec<Vec<u8>> = (0..4).map(|i| vec![i as u8; 100]).collect();
    let tile_refs: Vec<&[u8]> = tiles.iter().map(|t| t.as_slice()).collect();

    let mut grid = GridImage::new();
    grid.set_color_config(boxes::Av1CBox {
        seq_profile: 0, seq_level_idx_0: 4, seq_tier_0: false,
        high_bitdepth: false, twelve_bit: false, monochrome: false,
        chroma_subsampling_x: true, chroma_subsampling_y: true,
        chroma_sample_position: 0,
    });
    let avif = grid.serialize(2, 2, 200, 200, 100, 100, &tile_refs, None).unwrap();
    // avif-parse may or may not support grid, but must not crash
    let _ = avif_parse::read_avif(&mut avif.as_slice());
}

// ─── Gain map / tmap tests ───────────────────────────────────────────

/// Build a minimal ISO 21496-1 metadata blob (single-channel).
///
/// Format: version(u8) + minimum_version(u16) + writer_version(u16) + flags(u8)
///   + base_hdr_headroom(u32×2) + alternate_hdr_headroom(u32×2)
///   + per-channel: gain_map_min(i32+u32) + gain_map_max(i32+u32)
///     + gamma(u32×2) + base_offset(i32+u32) + alternate_offset(i32+u32)
#[cfg(test)]
fn make_test_tmap_metadata(
    is_multichannel: bool,
    use_base_colour_space: bool,
    base_headroom_n: u32,
    base_headroom_d: u32,
    alt_headroom_n: u32,
    alt_headroom_d: u32,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.push(0); // version
    buf.extend_from_slice(&0u16.to_be_bytes()); // minimum_version
    buf.extend_from_slice(&0u16.to_be_bytes()); // writer_version
    let flags = (u8::from(is_multichannel) << 7) | (u8::from(use_base_colour_space) << 6);
    buf.push(flags);

    buf.extend_from_slice(&base_headroom_n.to_be_bytes());
    buf.extend_from_slice(&base_headroom_d.to_be_bytes());
    buf.extend_from_slice(&alt_headroom_n.to_be_bytes());
    buf.extend_from_slice(&alt_headroom_d.to_be_bytes());

    let channel_count = if is_multichannel { 3 } else { 1 };
    for _ in 0..channel_count {
        // gain_map_min = 0/1
        buf.extend_from_slice(&0i32.to_be_bytes());
        buf.extend_from_slice(&1u32.to_be_bytes());
        // gain_map_max = 1/1
        buf.extend_from_slice(&1i32.to_be_bytes());
        buf.extend_from_slice(&1u32.to_be_bytes());
        // gamma = 1/1
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(&1u32.to_be_bytes());
        // base_offset = 0/1
        buf.extend_from_slice(&0i32.to_be_bytes());
        buf.extend_from_slice(&1u32.to_be_bytes());
        // alternate_offset = 0/1
        buf.extend_from_slice(&0i32.to_be_bytes());
        buf.extend_from_slice(&1u32.to_be_bytes());
    }
    buf
}

#[test]
fn gain_map_roundtrip() {
    let primary_data = b"primary_av1_data";
    let gain_map_data = b"gain_map_av1_data";
    let metadata = make_test_tmap_metadata(false, true, 0, 1, 1, 1);

    let avif = Aviffy::new()
        .set_gain_map(gain_map_data.to_vec(), 4, 4, 8, metadata.clone())
        .to_vec(primary_data, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();

    // Primary data intact
    assert_eq!(parser.primary_data().unwrap().as_ref(), &primary_data[..]);

    // Gain map metadata should be detected
    let gm_meta = parser.gain_map_metadata().expect("gain map metadata should be present");
    assert!(!gm_meta.is_multichannel);
    assert!(gm_meta.use_base_colour_space);
    assert_eq!(gm_meta.base_hdr_headroom_n, 0);
    assert_eq!(gm_meta.base_hdr_headroom_d, 1);
    assert_eq!(gm_meta.alternate_hdr_headroom_n, 1);
    assert_eq!(gm_meta.alternate_hdr_headroom_d, 1);

    // Gain map image data should be extractable
    let gm_data = parser.gain_map_data().expect("gain map data should be present").unwrap();
    assert_eq!(gm_data.as_ref(), &gain_map_data[..]);
}

#[test]
fn gain_map_with_alpha() {
    let primary_data = b"primary_av1";
    let alpha_data = b"alpha_av1";
    let gain_map_data = b"gm_av1_data";
    let metadata = make_test_tmap_metadata(false, true, 0, 1, 1, 1);

    let avif = Aviffy::new()
        .set_gain_map(gain_map_data.to_vec(), 4, 4, 8, metadata)
        .to_vec(primary_data, Some(alpha_data), 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();

    // Primary + alpha data intact
    assert_eq!(parser.primary_data().unwrap().as_ref(), &primary_data[..]);
    assert_eq!(parser.alpha_data().unwrap().unwrap().as_ref(), &alpha_data[..]);

    // Gain map detected
    let gm_data = parser.gain_map_data().expect("gain map data present").unwrap();
    assert_eq!(gm_data.as_ref(), &gain_map_data[..]);
    assert!(parser.gain_map_metadata().is_some());
}

#[test]
fn gain_map_multichannel_metadata() {
    let primary_data = [1, 2, 3, 4, 5, 6];
    let gain_map_data = [10, 20, 30, 40];
    let metadata = make_test_tmap_metadata(true, false, 0, 1, 3, 1);

    let avif = Aviffy::new()
        .set_gain_map(gain_map_data.to_vec(), 2, 2, 8, metadata.clone())
        .to_vec(&primary_data, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let gm_meta = parser.gain_map_metadata().expect("gain map metadata present");
    assert!(gm_meta.is_multichannel);
    assert!(!gm_meta.use_base_colour_space);
    assert_eq!(gm_meta.alternate_hdr_headroom_n, 3);
}

#[test]
fn gain_map_metadata_field_exact() {
    // Known metadata blob -> embed -> extract -> verify field-by-field
    let primary_data = [1, 2, 3, 4];
    let gain_map_data = [99, 88, 77];
    let metadata = make_test_tmap_metadata(false, true, 0, 1, 6, 1);

    let avif = Aviffy::new()
        .set_gain_map(gain_map_data.to_vec(), 1, 1, 8, metadata.clone())
        .to_vec(&primary_data, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let gm_meta = parser.gain_map_metadata().expect("gain map metadata present");

    assert_eq!(gm_meta.alternate_hdr_headroom_n, 6);
    assert_eq!(gm_meta.alternate_hdr_headroom_d, 1);
    assert_eq!(gm_meta.channels[0].gain_map_min_n, 0);
    assert_eq!(gm_meta.channels[0].gain_map_min_d, 1);
    assert_eq!(gm_meta.channels[0].gain_map_max_n, 1);
    assert_eq!(gm_meta.channels[0].gain_map_max_d, 1);
    assert_eq!(gm_meta.channels[0].gamma_n, 1);
    assert_eq!(gm_meta.channels[0].gamma_d, 1);
    assert_eq!(gm_meta.channels[0].base_offset_n, 0);
    assert_eq!(gm_meta.channels[0].base_offset_d, 1);
    assert_eq!(gm_meta.channels[0].alternate_offset_n, 0);
    assert_eq!(gm_meta.channels[0].alternate_offset_d, 1);
}

#[test]
fn gain_map_alt_colr_roundtrip() {
    let primary_data = [1, 2, 3, 4, 5, 6];
    let gain_map_data = [10, 20, 30];
    let metadata = make_test_tmap_metadata(false, true, 0, 1, 1, 1);

    let alt_colr = ColrBox {
        color_primaries: constants::ColorPrimaries::Bt2020,
        transfer_characteristics: constants::TransferCharacteristics::Smpte2084,
        matrix_coefficients: constants::MatrixCoefficients::Bt2020Ncl,
        full_range_flag: false,
    };

    let avif = Aviffy::new()
        .set_gain_map(gain_map_data.to_vec(), 2, 2, 8, metadata)
        .set_gain_map_alt_colr(alt_colr)
        .to_vec(&primary_data, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();

    // Gain map data intact
    let gm_data = parser.gain_map_data().expect("gain map data present").unwrap();
    assert_eq!(gm_data.as_ref(), &gain_map_data[..]);

    // Verify alternate color info
    let alt = parser.gain_map_color_info().expect("alt color info should be present");
    match alt {
        zenavif_parse::ColorInformation::Nclx {
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range,
        } => {
            assert_eq!(*color_primaries, 9); // BT.2020
            assert_eq!(*transfer_characteristics, 16); // PQ
            assert_eq!(*matrix_coefficients, 9); // BT.2020 NCL
            assert!(!full_range);
        }
        other => panic!("expected NCLX color info, got: {:?}", other),
    }
}

#[test]
fn gain_map_alt_icc_roundtrip() {
    let primary_data = [1, 2, 3, 4, 5, 6];
    let gain_map_data = [10, 20, 30];
    let metadata = make_test_tmap_metadata(false, true, 0, 1, 1, 1);
    // Minimal ICC-looking blob (the parser returns the payload verbatim).
    let alt_icc = vec![0x00, 0x00, 0x00, 0x18, b'a', b'c', b's', b'p', 0, 1, 2, 3];

    let avif = Aviffy::new()
        .set_gain_map(gain_map_data.to_vec(), 2, 2, 8, metadata)
        .set_gain_map_alt_icc(alt_icc.clone())
        .to_vec(&primary_data, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let gm_data = parser.gain_map_data().expect("gain map data present").unwrap();
    assert_eq!(gm_data.as_ref(), &gain_map_data[..]);

    let alt = parser.gain_map_color_info().expect("alt color info should be present");
    match alt {
        zenavif_parse::ColorInformation::IccProfile(data) => {
            assert_eq!(data.as_slice(), &alt_icc[..], "tmap ICC payload verbatim");
        }
        other => panic!("expected ICC color info, got: {:?}", other),
    }
}

#[test]
fn gain_map_av1c_profile_follows_subsampling() {
    let metadata = make_test_tmap_metadata(false, true, 0, 1, 1, 1);
    // 4:4:4 (no subsampling), color, 8-bit -> seq_profile must be 1 (High).
    let avif = Aviffy::new()
        .set_gain_map(vec![10, 20, 30], 2, 2, 8, metadata)
        .set_gain_map_chroma_subsampling(ChromaSubsampling::NONE)
        .to_vec(&[1, 2, 3], None, 10, 20, 8);
    // Locate every av1C box and check one claims profile 1 with ss=00.
    let mut found = false;
    for i in 0..avif.len().saturating_sub(8) {
        if &avif[i..i + 4] == b"av1C" && avif[i + 4] == 0x81 {
            let profile = avif[i + 5] >> 5;
            let b2 = avif[i + 6];
            let (ssx, ssy) = ((b2 >> 3) & 1, (b2 >> 2) & 1);
            if profile == 1 && ssx == 0 && ssy == 0 {
                found = true;
            }
            assert!(
                !(profile == 0 && ssx == 0 && ssy == 0),
                "4:4:4 av1C must not claim profile 0"
            );
        }
    }
    assert!(found, "expected a profile-1 4:4:4 av1C for the gain map item");
}

#[test]
fn gain_map_writes_tmap_brand_and_altr_group() {
    let metadata = make_test_tmap_metadata(false, true, 0, 1, 1, 1);
    let avif = Aviffy::new()
        .set_gain_map(vec![10, 20, 30], 2, 2, 8, metadata)
        .to_vec(&[1, 2, 3], None, 10, 20, 8);
    // ftyp compatible_brands must include 'tmap' (ISO 23008-12 AMD1 §10.2.6
    // — libavif ignores the gain map without it).
    let ftyp_end = 8 + u32::from_be_bytes(avif[0..4].try_into().unwrap()) as usize - 8;
    let ftyp = &avif[..ftyp_end + 8];
    assert!(
        ftyp.windows(4).any(|w| w == b"tmap"),
        "ftyp must list the tmap brand"
    );
    // A grpl/altr group must exist with the tmap item id FIRST (preferred
    // alternative), then the primary item id.
    let gi = avif.windows(4).position(|w| w == b"grpl").expect("grpl box");
    let ai = avif[gi..].windows(4).position(|w| w == b"altr").expect("altr box") + gi;
    // altr payload: version/flags(4) group_id(4) num(4) ids(4*n)
    let num = u32::from_be_bytes(avif[ai + 12..ai + 16].try_into().unwrap());
    assert_eq!(num, 2, "altr lists tmap + primary");
    let first = u32::from_be_bytes(avif[ai + 16..ai + 20].try_into().unwrap());
    let second = u32::from_be_bytes(avif[ai + 20..ai + 24].try_into().unwrap());
    assert!(first != second);
    // Primary item id is 1 in this muxer; the tmap item must come first.
    assert_eq!(second, 1, "primary id second (tmap preferred)");
    // No gain map -> neither brand nor group.
    let plain = Aviffy::new().to_vec(&[1, 2, 3], None, 10, 20, 8);
    let plain_ftyp_len = u32::from_be_bytes(plain[0..4].try_into().unwrap()) as usize;
    assert!(
        !plain[..plain_ftyp_len].windows(4).any(|w| w == b"tmap"),
        "no tmap brand without a gain map"
    );
    assert!(!plain.windows(4).any(|w| w == b"grpl"));
}

#[test]
fn no_gain_map_by_default() {
    let test_img = [1, 2, 3, 4, 5, 6];
    let avif = serialize_to_vec(&test_img, None, 10, 20, 8);
    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    assert!(parser.gain_map_metadata().is_none(), "no gain map metadata by default");
    assert!(parser.gain_map_data().is_none(), "no gain map data by default");
}

#[test]
fn avif_parse_survives_gain_map() {
    let primary_data = b"primary_color";
    let gain_map_data = b"gain_map_pixels";
    let metadata = make_test_tmap_metadata(false, true, 0, 1, 1, 1);

    let avif = Aviffy::new()
        .set_gain_map(gain_map_data.to_vec(), 4, 4, 8, metadata)
        .to_vec(primary_data, None, 10, 20, 8);

    // avif-parse (older parser) must not crash
    let _ = avif_parse::read_avif(&mut avif.as_slice());
}

#[test]
fn gain_map_metadata_bytes_exact_roundtrip() {
    // The raw metadata bytes we embed must come back byte-for-byte via to_bytes().
    // This verifies that serialize → parse → to_bytes is lossless.
    let primary_data = [1u8, 2, 3, 4];
    let gain_map_data = [10u8, 20, 30];
    let original_meta = make_test_tmap_metadata(false, true, 0, 1, 13, 10);

    let avif = Aviffy::new()
        .set_gain_map(gain_map_data.to_vec(), 1, 1, 8, original_meta.clone())
        .to_vec(&primary_data, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let parsed = parser.gain_map_metadata().expect("gain map metadata present");
    let roundtripped = parsed.to_bytes();

    assert_eq!(original_meta, roundtripped,
        "tmap payload bytes must survive serialize → parse → to_bytes unchanged");
}

#[test]
fn gain_map_backward_direction_flag_roundtrip() {
    // Build metadata with backward_direction=true (bit 2 of flags).
    // Verify it survives serialize → parse → struct → to_bytes.
    let primary_data = [1u8, 2, 3, 4];
    let gain_map_data = [55u8, 66];

    let mut meta_bytes = make_test_tmap_metadata(false, false, 0, 1, 4, 1);
    // flags byte is at offset 5: set bit 2 (backward_direction)
    meta_bytes[5] |= 0x04;

    let avif = Aviffy::new()
        .set_gain_map(gain_map_data.to_vec(), 1, 1, 8, meta_bytes.clone())
        .to_vec(&primary_data, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let parsed = parser.gain_map_metadata().expect("gain map metadata");

    assert!(parsed.backward_direction, "backward_direction must be parsed as true");
    assert!(!parsed.use_base_colour_space);
    assert!(!parsed.is_multichannel);

    let roundtripped = parsed.to_bytes();
    assert_eq!(meta_bytes, roundtripped, "backward_direction flag must survive full roundtrip");
    assert_eq!(roundtripped[5] & 0x04, 0x04, "bit 2 must be set in roundtripped flags byte");
}

#[test]
fn gain_map_multichannel_metadata_bytes_roundtrip() {
    let primary_data = [1u8, 2, 3, 4, 5, 6];
    let gain_map_data = [10u8, 20, 30, 40];
    let original_meta = make_test_tmap_metadata(true, true, 0, 1, 3, 1);

    let avif = Aviffy::new()
        .set_gain_map(gain_map_data.to_vec(), 2, 2, 8, original_meta.clone())
        .to_vec(&primary_data, None, 10, 20, 8);

    let parser = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
    let parsed = parser.gain_map_metadata().expect("gain map metadata");
    assert!(parsed.is_multichannel);

    let roundtripped = parsed.to_bytes();
    assert_eq!(original_meta, roundtripped,
        "multichannel tmap payload bytes must survive roundtrip");
}

// ─── av1C ↔ sequence-header agreement ───────────────────────────────────
//
// The `av1C` box restates facts the AV1 sequence header already carries, and
// strict consumers (Chrome among them) cross-validate the two. A file whose
// `av1C` claims a different profile or chroma format than its own bitstream is
// illegal regardless of which side is "right", so the muxer reads the profile
// out of the payload instead of trusting a caller that may never have set it.
//
// Registered defect (2026-09-02): the zenmetrics HDR mux built an `Aviffy` and
// set only the colour/CICP knobs, so a genuinely 4:2:0 10-bit profile-0 stream
// was muxed with `av1C` claiming `seq_profile = 1` / `ssx = ssy = 0` (4:4:4) —
// `Aviffy::new()`'s `min_seq_profile` default is 1 and its `chroma_subsampling`
// default is `NONE`. Recorded in `zenmetrics/benchmarks/avif_hdr_arm_plan_2026-09-02.md` §10.4c.

/// Minimal MSB-first bit writer, test-only, for hand-building sequence headers.
#[cfg(test)]
struct TestBitWriter {
    bytes: Vec<u8>,
    bit: u8,
}

#[cfg(test)]
impl TestBitWriter {
    fn new() -> Self {
        Self { bytes: Vec::new(), bit: 0 }
    }

    fn put(&mut self, value: u32, bits: u8) {
        for i in (0..bits).rev() {
            if self.bit == 0 {
                self.bytes.push(0);
            }
            if (value >> i) & 1 == 1 {
                let last = self.bytes.len() - 1;
                self.bytes[last] |= 0x80 >> self.bit;
            }
            self.bit = (self.bit + 1) & 7;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        // trailing_one_bit + zero padding to the byte boundary (AV1 5.3.4)
        self.put(1, 1);
        while self.bit != 0 {
            self.put(0, 1);
        }
        self.bytes
    }
}

/// Build a spec-valid `OBU_SEQUENCE_HEADER` temporal unit for the given
/// profile/depth, using the `reduced_still_picture_header` shape every AVIF
/// still encoder emits. `cp`/`tc`/`mc` are signalled so the parser takes the
/// explicit-chroma branch rather than the sRGB shortcut.
#[cfg(test)]
fn test_seq_header_obu(seq_profile: u8, high_bitdepth: bool, twelve_bit: bool, monochrome: bool) -> Vec<u8> {
    test_seq_header_obu_at_level(seq_profile, high_bitdepth, twelve_bit, monochrome, 0)
}

/// [`test_seq_header_obu`] with an explicit `seq_level_idx[0]`.
#[cfg(test)]
fn test_seq_header_obu_at_level(
    seq_profile: u8,
    high_bitdepth: bool,
    twelve_bit: bool,
    monochrome: bool,
    level: u8,
) -> Vec<u8> {
    test_seq_header_obu_full(seq_profile, high_bitdepth, twelve_bit, monochrome, level, 9, 16, 9)
}

/// [`test_seq_header_obu`] with an explicit CICP triple, so the "payload
/// declines to name this field" hand-off can be exercised. `(2, 2, 2)` writes
/// `color_description_present_flag = 0`; the sRGB triple `(1, 13, 0)` takes
/// AV1 5.5.2's shortcut and codes no `color_range` bit.
#[cfg(test)]
fn test_seq_header_obu_cicp(seq_profile: u8, cp: u8, tc: u8, mc: u8) -> Vec<u8> {
    test_seq_header_obu_full(seq_profile, false, false, false, 0, cp, tc, mc)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
fn test_seq_header_obu_full(
    seq_profile: u8,
    high_bitdepth: bool,
    twelve_bit: bool,
    monochrome: bool,
    level: u8,
    cp: u8,
    tc: u8,
    mc: u8,
) -> Vec<u8> {
    let mut w = TestBitWriter::new();
    w.put(u32::from(seq_profile), 3);
    w.put(1, 1); // still_picture
    w.put(1, 1); // reduced_still_picture_header
    w.put(u32::from(level), 5); // seq_level_idx[0]
    w.put(15, 4); // frame_width_bits_minus_1  -> 16
    w.put(15, 4); // frame_height_bits_minus_1 -> 16
    w.put(63, 16); // max_frame_width_minus_1  -> 64
    w.put(63, 16); // max_frame_height_minus_1 -> 64
    w.put(0, 1); // use_128x128_superblock
    w.put(0, 1); // enable_filter_intra
    w.put(0, 1); // enable_intra_edge_filter
    w.put(0, 1); // enable_superres
    w.put(0, 1); // enable_cdef
    w.put(0, 1); // enable_restoration
    // ── color_config (AV1 5.5.2) ──
    w.put(u32::from(high_bitdepth), 1);
    if seq_profile == 2 && high_bitdepth {
        w.put(u32::from(twelve_bit), 1);
    }
    let mono = if seq_profile == 1 {
        false // profile 1 is 4:4:4 colour only; mono_chrome is not coded
    } else {
        w.put(u32::from(monochrome), 1);
        monochrome
    };
    let describe = (cp, tc, mc) != (2, 2, 2);
    w.put(u32::from(describe), 1); // color_description_present_flag
    if describe {
        w.put(u32::from(cp), 8);
        w.put(u32::from(tc), 8);
        w.put(u32::from(mc), 8);
    }
    // AV1 5.5.2: the sRGB triple fixes range full and the format 4:4:4, and
    // codes NO range bit.
    let srgb_shortcut = !mono && (cp, tc, mc) == (1, 13, 0);
    if !srgb_shortcut {
        w.put(0, 1); // color_range (limited)
    }
    if !mono && !srgb_shortcut {
        let (ssx, ssy) = match seq_profile {
            0 => (true, true),
            1 => (false, false),
            _ => {
                if twelve_bit {
                    w.put(1, 1); // subsampling_x
                    w.put(1, 1); // subsampling_y
                    (true, true)
                } else {
                    (true, false) // profile 2, non-12-bit is 4:2:2
                }
            }
        };
        if ssx && ssy {
            w.put(0, 2); // chroma_sample_position = UNKNOWN
        }
        w.put(0, 1); // separate_uv_delta_q
    }
    w.put(0, 1); // film_grain_params_present
    let payload = w.finish();

    // OBU header: forbidden=0, type=1 (sequence header), extension=0,
    // has_size_field=1, reserved=0. Then a leb128 size, then the payload.
    // forbidden 0 | type 0001 | ext 0 | has_size 1 | reserved 0
    let mut obu = vec![0b0000_1010u8];
    let mut n = payload.len();
    loop {
        let byte = (n & 0x7f) as u8;
        n >>= 7;
        obu.push(if n == 0 { byte } else { byte | 0x80 });
        if n == 0 {
            break;
        }
    }
    obu.extend_from_slice(&payload);
    obu
}

/// The `av1C` fields a strict consumer keys on, read back off a muxed file:
/// `(seq_profile, ssx, ssy, monochrome, bit_depth)`.
#[cfg(test)]
fn muxed_av1c(avif: &[u8]) -> (u8, bool, bool, bool, u8) {
    let parser = zenavif_parse::AvifParser::from_bytes(avif).expect("parse muxed AVIF");
    let c = parser.av1_config().expect("av1C present on the primary item");
    (
        c.profile,
        c.chroma_subsampling_x == 1,
        c.chroma_subsampling_y == 1,
        c.monochrome,
        c.bit_depth,
    )
}

/// **The HDR-mux defect.** A caller that sets only the colour knobs — exactly
/// `zenmetrics` `sweep/hdr.rs`'s `Aviffy::new()` shape — must still get an
/// `av1C` that agrees with the 10-bit 4:2:0 profile-0 payload it handed over.
#[test]
fn av1c_profile_and_chroma_follow_the_sequence_header_hdr_420_10bit() {
    let obu = test_seq_header_obu(0, true, false, false);
    let avif = Aviffy::new()
        .set_color_primaries(constants::ColorPrimaries::Bt2020)
        .set_transfer_characteristics(constants::TransferCharacteristics::Smpte2084)
        .set_matrix_coefficients(constants::MatrixCoefficients::Bt2020Ncl)
        .set_full_color_range(false)
        .to_vec(&obu, None, 64, 64, 10);

    let (profile, ssx, ssy, mono, depth) = muxed_av1c(&avif);
    assert_eq!(profile, 0, "av1C must restate the sequence header's seq_profile");
    assert!(ssx && ssy, "profile 0 is 4:2:0/mono only — av1C must not claim 4:4:4");
    assert!(!mono);
    assert_eq!(depth, 10, "10-bit payload");
}

/// The converse, so the fix cannot be "always write profile 0": a genuine
/// profile-1 4:4:4 payload must still mux as profile 1 with no subsampling.
#[test]
fn av1c_profile_and_chroma_follow_the_sequence_header_444_8bit() {
    let obu = test_seq_header_obu(1, false, false, false);
    let avif = Aviffy::new().to_vec(&obu, None, 64, 64, 8);

    let (profile, ssx, ssy, mono, depth) = muxed_av1c(&avif);
    assert_eq!(profile, 1, "4:4:4 payload is profile 1 (High)");
    assert!(!ssx && !ssy, "profile 1 is 4:4:4 — no subsampling");
    assert!(!mono, "profile 1 never codes monochrome");
    assert_eq!(depth, 8);
}

/// **The SDR control.** `zenavif`'s own `encoder_svt_rs::build_aviffy` states
/// profile 0 + 4:2:0 explicitly and muxes correctly today; the derivation must
/// leave that path exactly where it was.
#[test]
fn av1c_sdr_420_callsite_shape_is_unchanged() {
    let obu = test_seq_header_obu(0, false, false, false);
    let avif = Aviffy::new()
        .set_seq_profile(0)
        .set_chroma_subsampling((true, true))
        .set_monochrome(false)
        .set_full_color_range(true)
        .to_vec(&obu, None, 64, 64, 8);

    let (profile, ssx, ssy, mono, depth) = muxed_av1c(&avif);
    assert_eq!(profile, 0);
    assert!(ssx && ssy);
    assert!(!mono);
    assert_eq!(depth, 8);
}

/// A monochrome profile-0 payload keeps `mono_chrome = 1` with `ssx = ssy = 1`
/// (AV1 spec: mono forces both subsampling flags).
#[test]
fn av1c_monochrome_profile0_keeps_mono_flag() {
    let obu = test_seq_header_obu(0, false, false, true);
    let avif = Aviffy::new().set_monochrome(true).to_vec(&obu, None, 64, 64, 8);

    let (profile, ssx, ssy, mono, _) = muxed_av1c(&avif);
    assert_eq!(profile, 0);
    assert!(ssx && ssy);
    assert!(mono);
}

/// **The reader is the writer's inverse, field for field.**
///
/// `test_seq_header_obu` above is a spec-shaped sequence-header WRITER that
/// predates the reader, so round-tripping through it checks the parser against
/// an independently-written layout rather than against itself. Every profile /
/// depth / monochrome combination the writer can express is swept.
#[test]
fn seq_header_parse_inverts_the_test_writer() {
    let mut checked = 0;
    for (seq_profile, high_bitdepth, twelve_bit) in
        [(0u8, false, false), (0, true, false), (1, false, false), (1, true, false),
         (2, true, false), (2, true, true), (2, false, false)]
    {
        for monochrome in [false, true] {
            // Profile 1 does not code `mono_chrome` at all — the writer knows
            // this and the reader must derive the same `false`.
            let obu = test_seq_header_obu(seq_profile, high_bitdepth, twelve_bit, monochrome);
            let h = seq_header::parse(&obu)
                .unwrap_or_else(|| panic!("profile {seq_profile} hbd {high_bitdepth} \
                                           twelve {twelve_bit} mono {monochrome}: no parse"));
            let expect_depth = match (seq_profile, high_bitdepth, twelve_bit) {
                (2, true, true) => 12,
                (_, true, _) => 10,
                _ => 8,
            };
            let expect_mono = monochrome && seq_profile != 1;
            let (expect_ssx, expect_ssy) = if expect_mono {
                (true, true)
            } else {
                match seq_profile {
                    0 => (true, true),
                    1 => (false, false),
                    _ if expect_depth == 12 => (true, true),
                    _ => (true, false), // profile 2 below 12-bit is 4:2:2
                }
            };
            let label = format!("profile {seq_profile} depth {expect_depth} mono {expect_mono}");
            assert_eq!(h.seq_profile, seq_profile, "{label}: seq_profile");
            assert_eq!(h.bit_depth, expect_depth, "{label}: bit_depth");
            assert_eq!(h.monochrome, expect_mono, "{label}: mono_chrome");
            assert_eq!((h.subsampling_x, h.subsampling_y), (expect_ssx, expect_ssy), "{label}: chroma");
            assert_eq!(h.max_frame_width, 64, "{label}: max_frame_width");
            assert_eq!(h.max_frame_height, 64, "{label}: max_frame_height");
            assert_eq!(h.seq_level_idx_0, 0, "{label}: seq_level_idx[0]");
            // The writer signals BT.2020 / PQ / BT.2020-NCL explicitly, which
            // is what keeps it off the sRGB shortcut branch.
            assert!(h.color_description_present, "{label}: cdp");
            assert_eq!(
                (h.color_primaries, h.transfer_characteristics, h.matrix_coefficients),
                (9, 16, 9),
                "{label}: CICP triple"
            );
            assert!(!h.color_range, "{label}: writer codes studio range");
            checked += 1;
        }
    }
    assert_eq!(checked, 14, "the sweep must cover every writable combination");
}

/// **The sRGB triple codes NO range bit** (AV1 5.5.2 fixes range full and the
/// format 4:4:4 for `cp = 1, tc = 13, mc = 0`). A reader that consumed one
/// anyway would be misaligned for `separate_uv_delta_q` and
/// `film_grain_params_present`, so this is a layout check, not a value check.
#[test]
fn seq_header_parse_takes_the_srgb_shortcut_without_a_range_bit() {
    let mut w = TestBitWriter::new();
    w.put(1, 3); // seq_profile = 1 (4:4:4)
    w.put(1, 1); // still_picture
    w.put(1, 1); // reduced_still_picture_header
    w.put(0, 5); // seq_level_idx[0]
    w.put(15, 4);
    w.put(15, 4);
    w.put(63, 16);
    w.put(63, 16);
    w.put(0, 1); // use_128x128_superblock
    w.put(0, 1); // enable_filter_intra
    w.put(0, 1); // enable_intra_edge_filter
    w.put(0, 1); // enable_superres
    w.put(0, 1); // enable_cdef
    w.put(0, 1); // enable_restoration
    w.put(0, 1); // high_bitdepth
    // profile 1 codes no mono_chrome
    w.put(1, 1); // color_description_present_flag
    w.put(1, 8); // color_primaries = BT.709
    w.put(13, 8); // transfer_characteristics = sRGB
    w.put(0, 8); // matrix_coefficients = IDENTITY
    // NO color_range bit here — that is the whole point.
    w.put(0, 1); // separate_uv_delta_q
    w.put(0, 1); // film_grain_params_present
    let payload = w.finish();
    let mut obu = vec![0b0000_1010u8];
    obu.push(u8::try_from(payload.len()).unwrap());
    obu.extend_from_slice(&payload);

    let h = seq_header::parse(&obu).expect("sRGB sequence header must parse");
    assert_eq!(h.seq_profile, 1);
    assert!(h.color_range, "the sRGB triple is full range by definition");
    assert!(!h.subsampling_x && !h.subsampling_y, "and 4:4:4 by definition");
    assert_eq!((h.color_primaries, h.transfer_characteristics, h.matrix_coefficients), (1, 13, 0));
}

/// **Truncation must return `None`, never panic.** This parses bytes a caller
/// can be handed from anywhere, inside a muxer that must not abort. Every
/// prefix of a valid header is fed in, plus a byte-flip sweep.
#[test]
fn seq_header_parse_survives_truncation_and_corruption() {
    let obu = test_seq_header_obu(2, true, true, false);
    for cut in 0..obu.len() {
        // No assertion on the RESULT — a short header may still parse if the
        // fields it needs happen to fit. The property is that it returns.
        let _ = seq_header::parse(&obu[..cut]);
    }
    for byte in 0..obu.len() {
        for bit in 0..8 {
            let mut mutated = obu.clone();
            mutated[byte] ^= 1 << bit;
            let _ = seq_header::parse(&mutated);
        }
    }
    // Non-OBU bytes, the case `av1c_falls_back_to_caller_settings_without_a_
    // sequence_header` mux-tests one layer up.
    assert!(seq_header::parse(&[1, 2, 3, 4, 5, 6]).is_none());
    assert!(seq_header::parse(&[]).is_none());
    assert!(seq_header::parse(&[0xff]).is_none(), "forbidden bit set");
}

/// Every `av1C` box in a muxed file, in `ipco` order (colour first, then
/// alpha), as `(seq_profile, seq_level_idx_0, high_bitdepth, twelve_bit,
/// monochrome, ssx, ssy)`. Read raw rather than through `zenavif-parse`,
/// which surfaces only the primary item's config.
#[cfg(test)]
fn all_muxed_av1c(avif: &[u8]) -> Vec<(u8, u8, bool, bool, bool, bool, bool)> {
    let mut out = Vec::new();
    for i in 0..avif.len().saturating_sub(8) {
        if &avif[i..i + 4] == b"av1C" {
            let b = &avif[i + 4..i + 8];
            out.push((
                b[1] >> 5,
                b[1] & 0x1f,
                b[2] & 0x40 != 0,
                b[2] & 0x20 != 0,
                b[2] & 0x10 != 0,
                b[2] & 0x08 != 0,
                b[2] & 0x04 != 0,
            ));
        }
    }
    out
}

/// The muxed `colr` nclx box as `(cp, tc, mc, full_range)`.
#[cfg(test)]
fn muxed_nclx(avif: &[u8]) -> (u16, u16, u16, bool) {
    let parser = zenavif_parse::AvifParser::from_bytes(avif).expect("parse muxed AVIF");
    match parser.color_info().expect("colr box present") {
        zenavif_parse::ColorInformation::Nclx {
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range,
        } => (*color_primaries, *transfer_characteristics, *matrix_coefficients, *full_range),
        other => panic!("expected an nclx colr box, got {other:?}"),
    }
}

/// **`seq_level_idx` was thrown away.** All three `av1C` sites hardcoded 31
/// ("unspecified") over payloads that state a level — `zenav1-aom` ports
/// libaom's `set_bitstream_level_tier` to compute exactly this field, and the
/// container discarded it.
#[test]
fn av1c_level_follows_the_sequence_header_instead_of_a_hardcoded_31() {
    for level in [0u8, 4, 8, 13, 31] {
        let obu = test_seq_header_obu_at_level(0, false, false, false, level);
        let avif = Aviffy::new().to_vec(&obu, None, 64, 64, 8);
        let boxes = all_muxed_av1c(&avif);
        assert_eq!(boxes.len(), 1, "one colour item, no alpha");
        assert_eq!(
            boxes[0].1, level,
            "av1C must restate the payload's seq_level_idx[0], not a constant"
        );
    }
}

/// **The alpha item is a separate stream and its `av1C` must come from ITS
/// payload.** Before this it was built from the COLOUR item's depth argument,
/// so an 8-bit alpha under a 12-bit colour item muxed an `av1C` claiming
/// `twelve_bit` over an 8-bit sequence header, with no error. Nothing in the
/// AVIF spec ties the two depths together; they simply always matched in the
/// callers that existed.
#[test]
fn alpha_av1c_follows_the_alpha_payload_not_the_colour_depth() {
    let colour = test_seq_header_obu(2, true, true, false); // 12-bit 4:2:0-ish
    let alpha = test_seq_header_obu(0, false, false, true); // 8-bit monochrome
    let avif = Aviffy::new().to_vec(&colour, Some(&alpha), 64, 64, 12);

    let boxes = all_muxed_av1c(&avif);
    assert_eq!(boxes.len(), 2, "colour + alpha");
    let (c_profile, _, c_high, c_twelve, ..) = boxes[0];
    assert_eq!((c_profile, c_high, c_twelve), (2, true, true), "colour item is 12-bit profile 2");
    let (a_profile, _, a_high, a_twelve, a_mono, ..) = boxes[1];
    assert_eq!(
        (a_profile, a_high, a_twelve),
        (0, false, false),
        "the alpha av1C must describe the 8-bit alpha payload, not the 12-bit colour item"
    );
    assert!(a_mono, "an AVIF alpha auxiliary item is monochrome");
}

/// **Range is always coded in the payload, so the container never has to
/// guess it.** A caller declaring the opposite of what it encoded used to
/// produce a file whose `colr` contradicted its own bitstream — invisible to
/// a decoder that reads the sequence header (ours does) and wrong for one
/// that trusts the container.
#[test]
fn colr_full_range_follows_the_sequence_header() {
    // `test_seq_header_obu` codes studio range; declare full and watch the
    // payload win.
    let obu = test_seq_header_obu(0, false, false, false);
    let avif = Aviffy::new()
        .set_color_primaries(constants::ColorPrimaries::Bt2020)
        .set_full_color_range(true)
        .to_vec(&obu, None, 64, 64, 8);
    let (.., full_range) = muxed_nclx(&avif);
    assert!(
        !full_range,
        "the payload codes studio range; the container must not claim full"
    );
}

/// **The hand-off point, and the reason the CICP triple is taken per field.**
/// `zenav1-aom`'s identity/GBR path signals `(2, 2, 0)`: an explicit
/// `MC_IDENTITY`, because it decides whether the planes are GBR or YCbCr, over
/// UNSPECIFIED primaries and transfer that `colr` exists to carry. A rule
/// keyed on `color_description_present_flag` would take all three and throw
/// the caller's BT.709 / sRGB away.
#[test]
fn colr_keeps_caller_colorimetry_where_the_payload_says_unspecified() {
    let obu = test_seq_header_obu_cicp(1, 2, 2, 0); // profile 1, (cp, tc, mc) = unspec/unspec/identity
    let avif = Aviffy::new()
        .set_color_primaries(constants::ColorPrimaries::Bt709)
        .set_transfer_characteristics(constants::TransferCharacteristics::Srgb)
        .set_matrix_coefficients(constants::MatrixCoefficients::Rgb)
        .to_vec(&obu, None, 64, 64, 8);
    let (cp, tc, mc, _) = muxed_nclx(&avif);
    assert_eq!(cp, 1, "the payload said unspecified; the caller's BT.709 stands");
    assert_eq!(tc, 13, "and its sRGB transfer");
    assert_eq!(mc, 0, "while the payload's explicit MC_IDENTITY is restated");
}

/// The converse of the above, so the per-field rule is not just "always keep
/// the caller's": where the payload NAMES a primary/transfer, it wins.
#[test]
fn colr_takes_colorimetry_the_payload_does_name() {
    // `test_seq_header_obu` signals BT.2020 / PQ / BT.2020-NCL.
    let obu = test_seq_header_obu(0, true, false, false);
    // Declared DisplayP3 / BT.709-transfer / BT.709-matrix: wrong on all three
    // counts, and non-default so a `colr` box is emitted at all (see the note
    // on the emission predicate in `build_color_ipma`).
    let avif = Aviffy::new()
        .set_color_primaries(constants::ColorPrimaries::DisplayP3)
        .set_transfer_characteristics(constants::TransferCharacteristics::Bt709)
        .set_matrix_coefficients(constants::MatrixCoefficients::Bt709)
        .to_vec(&obu, None, 64, 64, 10);
    let (cp, tc, mc, _) = muxed_nclx(&avif);
    assert_eq!(
        (cp, tc, mc),
        (9, 16, 9),
        "the payload names all three; a container that kept the caller's sRGB would mis-describe an HDR stream"
    );
}

/// **Strict mode turns a repaired lie into a reported one.**
///
/// The derivation means a caller that declares the opposite of what it encoded
/// gets a CORRECT file — which fixes the file and tells the caller nothing.
/// With `set_strict_payload_agreement`, the same declaration is an error at the
/// API boundary.
#[test]
fn strict_mode_refuses_a_colr_that_contradicts_the_payload() {
    // The writer codes studio range and BT.2020 / PQ / BT.2020-NCL.
    let obu = test_seq_header_obu(0, true, false, false);

    // Permissive (the default): the payload wins and the file is correct.
    let lenient = Aviffy::new()
        .set_color_primaries(constants::ColorPrimaries::Bt2020)
        .set_full_color_range(true) // contradicts the payload's studio range
        .to_vec(&obu, None, 64, 64, 10);
    let (.., full_range) = muxed_nclx(&lenient);
    assert!(!full_range, "permissive mode repairs the declaration");

    // Strict: the same declaration is refused, by name.
    let err = Aviffy::new()
        .set_strict_payload_agreement(true)
        .set_color_primaries(constants::ColorPrimaries::Bt2020)
        .set_full_color_range(true)
        .try_to_vec(&obu, None, 64, 64, 10)
        .expect_err("strict mode must refuse a contradicting range declaration");
    assert!(
        format!("{err}").contains("full_range"),
        "the refusal must name the field, got: {err}"
    );

    // And the matrix, which is the field that decides how planes are read.
    // Everything else declared to MATCH the payload, so the matrix is the only
    // contradiction and the field-ordered checks cannot fire on something else.
    let err = Aviffy::new()
        .set_strict_payload_agreement(true)
        .set_color_primaries(constants::ColorPrimaries::Bt2020)
        .set_transfer_characteristics(constants::TransferCharacteristics::Smpte2084)
        .set_matrix_coefficients(constants::MatrixCoefficients::Rgb) // payload says BT.2020-NCL
        .set_full_color_range(false)
        .try_to_vec(&obu, None, 64, 64, 10)
        .expect_err("strict mode must refuse a contradicting matrix declaration");
    assert!(
        format!("{err}").contains("matrix_coefficients"),
        "the refusal must name the field, got: {err}"
    );
}

/// **Strict mode emits a `colr` box even when the declaration equals this
/// crate's defaults** — the under-description half of the same drift.
///
/// The emission predicate reads the CALLER's declaration, so a caller whose
/// colorimetry happens to equal `ColrBox::default()` used to get no nclx box at
/// all. That is not hypothetical: `zenavif`'s aom seam declares
/// `{Bt709, Srgb, Bt601, full_range}`, which IS the default whenever the encode
/// is full-range — so **every full-range file it muxed carried no `colr`**,
/// while its bitstream deliberately codes `matrix_coefficients = 2` and relies
/// on `colr` to carry BT.601. Nothing carried it.
#[test]
fn strict_mode_emits_colr_even_when_the_declaration_is_the_default() {
    // A payload coding unspecified CICP and FULL range — the shape the aom
    // seam's identity-free full-range path produces.
    let obu = test_seq_header_obu_cicp(1, 1, 13, 0); // the sRGB triple: range full, 4:4:4

    // Declared exactly the crate defaults for the three CICP fields.
    let permissive = Aviffy::new()
        .set_color_primaries(constants::ColorPrimaries::Bt709)
        .set_transfer_characteristics(constants::TransferCharacteristics::Srgb)
        .set_matrix_coefficients(constants::MatrixCoefficients::Bt601)
        .set_full_color_range(true)
        .to_vec(&obu, None, 64, 64, 8);
    let strict = Aviffy::new()
        .set_strict_payload_agreement(true)
        .to_vec(&obu, None, 64, 64, 8);

    // The permissive arm declared explicitly, so it emits too — the regression
    // this guards is the NO-declaration case under strict.
    assert!(
        permissive.windows(4).any(|w| w == b"colr"),
        "an explicit declaration is emitted whether or not it equals the default"
    );
    assert!(
        strict.windows(4).any(|w| w == b"colr"),
        "strict mode must describe the payload even with nothing declared"
    );
    let (cp, tc, mc, full) = muxed_nclx(&strict);
    assert_eq!(
        (cp, tc, mc, full),
        (1, 13, 0, true),
        "and the box it emits must restate the payload, not the crate defaults"
    );
}

/// **Strict mode must not fire on the cases that are not contradictions**, or
/// it would be unusable: a payload that codes "unspecified" is handing the
/// field to the container deliberately, and a payload with no readable
/// sequence header states nothing at all.
#[test]
fn strict_mode_allows_unspecified_and_unreadable_payloads() {
    // (2, 2, 0): explicit MC_IDENTITY over unspecified primaries/transfer —
    // `zenav1-aom`'s identity path. The caller's BT.709 / sRGB is NOT a
    // contradiction, and the matrix AGREES.
    let identity = test_seq_header_obu_cicp(1, 2, 2, 0);
    Aviffy::new()
        .set_strict_payload_agreement(true)
        .set_color_primaries(constants::ColorPrimaries::Bt709)
        .set_transfer_characteristics(constants::TransferCharacteristics::Srgb)
        .set_matrix_coefficients(constants::MatrixCoefficients::Rgb)
        // `test_seq_header_obu_cicp` codes studio range (it is not the sRGB
        // triple, so the range bit IS present and is 0) — declare to match, so
        // this test isolates the unspecified hand-off rather than range.
        .set_full_color_range(false)
        .try_to_vec(&identity, None, 64, 64, 8)
        .expect("unspecified fields are a hand-off, not a contradiction");

    // No readable sequence header: nothing to contradict.
    Aviffy::new()
        .set_strict_payload_agreement(true)
        .set_color_primaries(constants::ColorPrimaries::Bt2020)
        .try_to_vec(&[1, 2, 3, 4, 5, 6], None, 10, 20, 8)
        .expect("an unreadable payload states nothing to contradict");

    // And an all-default declaration is never checked, whatever the payload.
    let obu = test_seq_header_obu(0, true, false, false);
    Aviffy::new()
        .set_strict_payload_agreement(true)
        .try_to_vec(&obu, None, 64, 64, 10)
        .expect("a caller that declared no colorimetry cannot contradict");
}

/// A payload with no readable sequence header (a caller muxing pre-split OBUs,
/// or a fixture) must keep the pre-derivation behaviour rather than fail.
#[test]
fn av1c_falls_back_to_caller_settings_without_a_sequence_header() {
    let avif = Aviffy::new()
        .set_seq_profile(0)
        .set_chroma_subsampling((true, true))
        .to_vec(&[1, 2, 3, 4, 5, 6], None, 10, 20, 8);
    let (profile, ssx, ssy, ..) = muxed_av1c(&avif);
    assert_eq!(profile, 0);
    assert!(ssx && ssy);
}

/// Every `iloc` item's extent count, read from a serialized file.
#[cfg(test)]
fn iloc_extent_counts(file: &[u8]) -> Vec<u16> {
    let at = file.windows(4).position(|w| w == b"iloc").expect("iloc box") + 4;
    let version = file[at];
    let sizes = file[at + 4];
    let (offset_size, length_size) = (usize::from(sizes >> 4), usize::from(sizes & 15));
    let sizes2 = file[at + 5];
    let (base_offset_size, index_size) = (usize::from(sizes2 >> 4), usize::from(sizes2 & 15));
    let mut p = at + 6;
    let rd16 = |p: &mut usize| {
        let v = u16::from_be_bytes([file[*p], file[*p + 1]]);
        *p += 2;
        v
    };
    let item_count = if version < 2 { u32::from(rd16(&mut p)) } else { unreachable!("v2") };
    let mut counts = Vec::new();
    for _ in 0..item_count {
        p += 2; // item_ID
        if version >= 1 {
            p += 2; // construction_method
        }
        p += 2 + base_offset_size; // data_reference_index, base_offset
        let extents = rd16(&mut p);
        counts.push(extents);
        let index = if version >= 1 { index_size } else { 0 };
        p += usize::from(extents) * (index + offset_size + length_size);
    }
    counts
}

#[test]
fn raw_tiff_exif_is_one_iloc_extent() {
    // ffmpeg refuses an Exif item split across extents (zenavif#52).
    let avif = Aviffy::new().set_exif(test_tiff_exif()).to_vec(b"av12356abc", None, 10, 20, 8);
    let counts = iloc_extent_counts(&avif);
    assert!(counts.len() >= 2, "image and Exif items: {counts:?}");
    assert!(counts.iter().all(|&n| n == 1), "every item is one extent: {counts:?}");
}
