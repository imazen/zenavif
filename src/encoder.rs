//! AVIF encoding via ravif
//!
//! Provides [`EncoderConfig`] for configuring encoding and
//! [`encode_rgb8`] / [`encode_rgba8`] / [`encode_rgb16`] / [`encode_rgba16`]
//! for encoding images.

use crate::Result;
use crate::error::Error;
use almost_enough::Stop;
use imgref::{ImgRef, ImgVec};
use rgb::{RGB8, RGBA8, Rgb, Rgba};
use rgb::{RGB16, RGBA16};
#[cfg(feature = "encode-ravif")]
use whereat::ResultAtExt;
use whereat::at;

/// Classify a `ravif` (zenravif) encode failure into the right zenavif
/// [`Error`], instead of collapsing every case into the opaque `Encode`
/// bucket the pre-reshape code used uniformly.
///
/// `ravif::Error` is `#[non_exhaustive]`; an unrecognized future variant —
/// and `EncodingError` today, which flattens rav1e's own `InvalidConfig`
/// (a config fault) vs `EncoderStatus` (a runtime-state fault) into one
/// string, losing which — falls back to the opaque `Encode` bucket
/// (`Internal(Dependency)`; see `Error::category`).
#[cfg(feature = "encode-ravif")]
pub(crate) fn error_from_ravif(e: ravif::Error) -> Error {
    match e {
        ravif::Error::TooFewPixels => {
            Error::InvalidBuffer("provided buffer is smaller than width * height".into())
        }
        ravif::Error::TooManyPixels { width, height, .. } => Error::ImageTooLarge {
            width: width as u32,
            height: height as u32,
        },
        ravif::Error::Unsupported(msg) => Error::InvalidParameters(msg.to_string()),
        ravif::Error::Cancelled => Error::Cancelled(enough::StopReason::Cancelled),
        other => Error::Encode(other.to_string()),
    }
}

/// Add the adapter's diagnostic without formatting away the upstream trace.
#[track_caller]
pub(crate) fn map_encode_error(
    err: whereat::At<impl std::fmt::Display>,
    context: &'static str,
) -> whereat::At<Error> {
    err.map_error(|e| Error::Encode(format!("{context}: {e}")))
        .at()
        .at_crate(crate::at_crate_info())
}

/// Pre-encoded gain map data for embedding in an AVIF file.
///
/// Contains a pre-encoded AV1 bitstream of the gain map image plus the
/// ISO 21496-1 binary metadata. Used for UltraHDR / SDR+HDR tone mapping.
///
/// The gain map is typically a lower-resolution, monochrome or RGB image
/// encoding the per-pixel gain needed to reconstruct the HDR rendition from
/// the SDR base image.
#[derive(Debug, Clone)]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(feature = "routing-replay", serde(deny_unknown_fields))]
pub struct GainMapConfig {
    /// Pre-encoded AV1 bitstream of the gain map image.
    pub av1_data: Vec<u8>,
    /// Width of the gain map image in pixels.
    pub width: u32,
    /// Height of the gain map image in pixels.
    pub height: u32,
    /// Bit depth of the gain map AV1 data (typically 8 or 10).
    pub bit_depth: u8,
    /// ISO 21496-1 binary metadata blob.
    pub metadata: Vec<u8>,
}

/// Encoded AVIF image output
#[derive(Debug, Clone)]
pub struct EncodedImage {
    /// The complete AVIF file bytes
    pub avif_file: Vec<u8>,
    /// Bytes used for the color AV1 payload
    pub color_byte_size: usize,
    /// Bytes used for the alpha AV1 payload
    pub alpha_byte_size: usize,
}

/// Bit depth for the coded AV1 stream.
///
/// `#[non_exhaustive]`: AV1 codes 8, 10 and 12 bits and this enum also carries
/// *policy* variants like [`EncodeBitDepth::Auto`], so its variant set is not
/// closed. Marked in the same 0.2.0 break that added
/// [`EncodeBitDepth::Twelve`], so every future depth or policy is additive
/// from here — retrofitting `#[non_exhaustive]` later would itself be a break.
/// Downstream exhaustive matches need a `_` arm.
///
/// Not every backend codes every depth. [`Av1Backend::Zenravif`] codes 8,
/// 10 and 12; [`Av1Backend::Zenav1Svt`]
/// codes 8 and 10 (the port has no 12-bit encode, matching C SVT-AV1 v4.2.0's
/// own check); [`Av1Backend::Zenav1Aom`] codes 8, 10 and 12 on its 4:2:0 colour
/// path. A depth a backend cannot code is refused by name at
/// [`EncoderConfig::validate`] and again at encode time — never silently
/// served at a different depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum EncodeBitDepth {
    /// 8 bits per channel
    Eight,
    /// 10 bits per channel
    Ten,
    /// 12 bits per channel (AV1 profile 2).
    ///
    /// Only [`Av1Backend::Zenav1Aom`] codes it today, on RGB → 4:2:0 stills;
    /// see the enum docs. Added in 0.2.0.
    Twelve,
    /// Match input depth: 8-bit input → 8-bit AV1, 16-bit input → 10-bit AV1.
    ///
    /// Never resolves to 12 — 12-bit is an explicit request, because the
    /// 16-bit entry points carry no signal distinguishing "10-bit content
    /// promoted to u16" from "12-bit content promoted to u16".
    #[default]
    Auto,
}

/// Internal color model for encoding
/// `#[non_exhaustive]` (0.2.0): AV1 signals a whole H.273 matrix space and
/// this enum names two of its meanings, so the set can grow. Downstream
/// exhaustive matches need a `_` arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum EncodeColorModel {
    /// YCbCr color model (smaller files, standard)
    #[default]
    YCbCr,
    /// RGB color model (lossless-friendly)
    Rgb,
}

/// Alpha channel handling mode
/// `#[non_exhaustive]` (0.2.0): these are alpha *policies*, not a closed
/// spec domain, so the set can grow. Downstream exhaustive matches need a
/// `_` arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum EncodeAlphaMode {
    /// Unassociated alpha, clean color values under transparent pixels
    #[default]
    UnassociatedClean,
    /// Unassociated alpha, preserve original color values (may compress worse)
    UnassociatedDirty,
    /// Premultiplied alpha
    Premultiplied,
}

/// Pixel value range for AV1 encoding.
///
/// Full range uses the entire value range (0–255 for 8-bit, 0–1023 for 10-bit).
/// Limited/narrow range uses the broadcast range (16–235 luma, 16–240 chroma
/// for 8-bit; 64–940 for 10-bit). Use limited range for broadcast/studio
/// content that is already in narrow range.
///
/// Deliberately **not** `#[non_exhaustive]`, unlike its sibling config enums:
/// this one mirrors H.273's `video_full_range_flag`, which is a single bit, so
/// the domain is genuinely closed and forcing a `_` arm on every consumer
/// would buy nothing.
/// Coded sample range for the AV1 bitstream and AVIF `colr` box.
///
/// The pixel entry points (`encode_rgb8`, `encode_rgba8`, `encode_rgb16`,
/// `encode_rgba16`, `encode_gray8`, `encode_gray16`) always interpret their
/// typed input buffers as full-range samples (`0..=255` or `0..=65535`).
/// This setting selects the **coded output range** written to the AV1 stream
/// and container signaling (`color_range`):
/// - [`Self::Full`]: full-range coded samples (`0..=255` / `0..=1023` / `0..=4095`).
/// - [`Self::Limited`]: converts full-range inputs into ITU-R studio swing
///   (`16..=235` luma, `16..=240` chroma at 8-bit, scaled by `1 << (depth - 8)`
///   at 10/12-bit) and signals `color_range = 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum EncodePixelRange {
    /// Full coded range (0–255 / 0–1023 / 0–4095). Default.
    #[default]
    Full,
    /// Limited/studio coded range (16–235 luma, 16–240 chroma at 8-bit;
    /// 64–940 / 64–960 at 10-bit). Converts full-range inputs to studio levels
    /// and signals `color_range = 0`.
    Limited,
}

/// Chroma subsampling for the encoded color image.
///
/// The biggest rate knob after quality itself: 4:2:0 stores chroma at
/// quarter resolution, cutting file size ~25–35 % on photographic
/// content. Keep the 4:4:4 default for text, screen content, line art,
/// or anything with sharp chroma edges.
///
/// 4:2:0 cannot be combined with [`EncodeColorModel::Rgb`] (the
/// identity matrix has no meaningful "chroma" to subsample);
/// [`EncoderConfig::validate`] rejects the pair and the encoder errors
/// at encode time.
/// `#[non_exhaustive]` (0.2.0): AV1 has 4:4:4, 4:2:2, 4:2:0 and 4:0:0 and
/// Grayscale uses a separate input path. Downstream exhaustive matches need
/// a `_` arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum EncodeChromaSubsampling {
    /// Full-resolution chroma (4:4:4). Default, and recommended for AVIF.
    #[default]
    Yuv444,
    /// Quarter-resolution chroma (4:2:0). Smaller files on photographic
    /// content; not recommended for text or sharp synthetic edges.
    Yuv420,
    /// Half-width, full-height chroma (4:2:2), available on the AOM still path.
    Yuv422,
}

/// Mastering display metadata for HDR encoding (SMPTE ST 2086).
///
/// Fields are in the **`mdcv` box units** — they are written verbatim into the
/// MP4 `mdcv` box and read back the same way, so they must already be ST-2086
/// scaled (do NOT use 0.16/24.8/18.14 fixed-point — that earlier doc was wrong
/// and produced ~1.31×/39× errors against compliant readers):
/// - chromaticity x/y: CIE 1931 in **0.00002 units** (multiply CIE xy by 50000)
/// - luminance: in **0.0001 cd/m² units** (multiply cd/m² by 10000)
#[derive(Debug, Clone, Copy)]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(feature = "routing-replay", serde(deny_unknown_fields))]
pub struct MasteringDisplayConfig {
    /// Display primary chromaticities `[(x, y); 3]`, in 0.00002 units
    /// (xy×50000), **in `mdcv` wire order: GREEN, BLUE, RED** (the
    /// SMPTE ST 2086 / HEVC SEI slot order; written verbatim into the box
    /// and read back the same by `MasteringDisplayColourVolume`).
    pub primaries: [(u16, u16); 3],
    /// White point chromaticity `(x, y)`, in 0.00002 units (xy×50000).
    pub white_point: (u16, u16),
    /// Maximum display luminance, in 0.0001 cd/m² units (cd/m²×10000).
    pub max_luminance: u32,
    /// Minimum display luminance, in 0.0001 cd/m² units (cd/m²×10000).
    pub min_luminance: u32,
}

/// Configuration for AVIF encoding
///
/// Uses a builder pattern matching [`crate::DecoderConfig`].
///
/// # Example
///
/// ```
/// use zenavif::EncoderConfig;
///
/// let config = EncoderConfig::new()
///     .quality(80.0)
///     .speed(6);
/// ```
/// AV1 encoder backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
/// `#[non_exhaustive]`: this enum gains a variant every time a backend is
/// added — `Zenav1Svt` is the most recent — so downstream exhaustive matches need
/// a `_` arm. Marking it now means the NEXT backend is additive instead of
/// another break; the CHANGELOG already queued this break for the `Zenav1Svt`
/// addition, so taking it in the same release costs nothing extra.
#[non_exhaustive]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum Av1Backend {
    /// zenravif over zenrav1e (rav1e fork). The long-standing backend:
    /// 8/10/12-bit RGB/RGBA stills and animation, the `encode-imazen` tuning
    /// controls, and the superblock maps the two-pass loops drive. An
    /// automatic [`EncoderConfig`] falls back to it for requests SVT (and
    /// AOM) cannot code; select it explicitly for its controls or byte
    /// stability. `Av1Backend::default()` stays `Zenravif` for compatibility;
    /// an [`EncoderConfig`] without [`EncoderConfig::backend`] is automatic.
    #[default]
    Zenravif,
    /// zenav1-svt — the retired first draft of the pure-Rust SVT-AV1 port
    /// integration.
    ///
    /// No build can use this: the `encode-svtav1` feature was never
    /// shipped (at draft time the port was early — its streams did not
    /// yet pass decode conformance — and the draft path returned raw AV1
    /// OBUs instead of an AVIF file). [`EncoderConfig::validate`] rejects
    /// it. The variant is retained only for enum compatibility; the
    /// working integration is [`Av1Backend::Zenav1Svt`].
    #[deprecated(
        note = "the encode-svtav1 feature was never shipped and no build can encode with this \
                backend; EncoderConfig::validate() rejects it — use Av1Backend::Zenav1Svt"
    )]
    #[doc(hidden)]
    Svtav1,
    /// zenav1-svt (pure safe-Rust SVT-AV1 port), built with `encode-svt-only`
    /// or `encode`: the one SVT backend, and the one an automatic
    /// [`EncoderConfig`] prefers. (`Svtav1` and `SvtRs` are hidden deprecated
    /// spellings.)
    ///
    /// Encodes 8/10-bit 4:2:0 and 4:4:4 stills (full or limited pixel range),
    /// Cs400 alpha or grayscale at every public speed, and source-lossless
    /// 8- or 10-bit RGB/RGBA (GBR identity at 4:4:4). Odd dimensions and
    /// partial superblocks are supported; the container retains the true size.
    /// RGB/RGBA animation uses independently coded sync samples in 4:2:0 or
    /// 4:4:4 (including lossless RGB identity) at both supported depths. Tune
    /// it with [`EncoderConfig::with_svt_tuning`]. It codes no 12-bit color:
    /// select [`Av1Backend::Zenravif`] or [`Av1Backend::Zenav1Aom`] for that.
    /// The selected SVT port determines the 10-bit 4:4:4 still presets.
    /// [`EncoderConfig::validate`] rejects configs outside this scope.
    Zenav1Svt,
    /// zenav1-aom (pure Rust libaom port) — EXPERIMENTAL, behind the
    /// `zenav1-aom-encode` cargo feature (default off).
    ///
    /// **KEY-frame / still scope only.** The backing entry point,
    /// `aom_encode::key_frame::encode_key_frame`, encodes exactly one AV1
    /// KEY frame and returns one temporal unit — there is no inter
    /// prediction and no multi-frame state in it — so
    /// [`encode_animation_rgb8`] and the other animation entry points
    /// refuse this backend by name. Within stills this seam wires
    /// **RGB/RGBA → 4:4:4 or 4:2:0 at 8, 10 or 12 bits, in either pixel
    /// range** (from [`encode_rgb8`], [`encode_rgb16`], [`encode_rgba8`] and
    /// [`encode_rgba16`]; [`EncodeBitDepth::Twelve`] is AV1 profile 2), the
    /// **GBR identity model** at 4:4:4 — which is what makes a
    /// mathematically lossless encode possible — **alpha** as the auxiliary
    /// Cs400 item AVIF specifies, and **grayscale → monochrome (Cs400) at 8,
    /// 10 or 12 bits**. 4:2:2 is refused with a message naming
    /// what is unimplemented (see `src/encoder_aom.rs`), and identity outside
    /// 4:4:4 is refused because AV1 5.5.2 does not define it.
    ///
    /// That list is asserted rather than maintained by hand:
    /// `tests/aom_roundtrip_loss.rs` requires the support query, the routing
    /// query and the encode path to agree on it in both directions.
    ///
    /// Unlike [`Av1Backend::Zenravif`] (where zenravif muxes), this backend
    /// gets raw AV1 OBUs back and muxes the AVIF container in-crate with
    /// `zenavif-serialize` — the same shape as [`Av1Backend::Zenav1Svt`],
    /// and the reason the retired [`Av1Backend::Svtav1`] draft (which
    /// returned raw OBUs) is rejected.
    ///
    /// Note the colour-range asymmetry with the zenav1-svt backend: the
    /// zenav1-aom sequence header pins `color_range = 0`
    /// (`AOM_CR_STUDIO_RANGE`, real aomenc's default), so this backend
    /// converts to **limited** range and signals `full_color_range = false`
    /// in `colr`; zenav1-svt pins full range. Requesting
    /// [`EncodePixelRange::Full`] is refused rather than mis-signalled.
    ///
    /// At the pinned rev the encoder is 186/186 cells byte-identical to real
    /// aomenc across mono/4:2:0/4:2:2/4:4:4, bit depths 8/10/12,
    /// 16×16–512×512, 20 crops including 1×1, all four CDEF ×
    /// loop-restoration combinations, `--cpu-used` 0..=9 and multi-tile, and
    /// its streams decode to the same pixels under both real libaom and the
    /// in-repo decoder. [`EncoderConfig::validate`] rejects the variant when
    /// the feature is off, and rejects configs outside the supported scope
    /// when on.
    Zenav1Aom,
}

impl Av1Backend {
    /// Deprecated spelling of [`Av1Backend::Zenav1Svt`].
    ///
    /// The backend crate was renamed `svtav1-rs` -> `zenav1-svt`, so this
    /// variant name no longer matches anything that exists. Kept as an
    /// associated constant so existing consumers keep compiling in both
    /// expression and pattern position (the enum derives `PartialEq` /
    /// `Eq`, so the constant is structural-match and is usable in a
    /// `match` arm).
    #[deprecated(
        since = "0.1.8",
        note = "renamed to `Av1Backend::Zenav1Svt` to match the zenav1-svt crate; \
                the alias's removal is DEFERRED past 0.2.0 — a live consumer \
                was still building against the old spelling"
    )]
    #[allow(non_upper_case_globals)]
    #[doc(hidden)]
    pub const SvtRs: Self = Self::Zenav1Svt;
}

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub(crate) backend: Av1Backend,
    /// Whether the caller chose `backend` with [`EncoderConfig::backend`].
    /// Unset, each encode resolves it from the input (see that method).
    pub(crate) backend_explicit: bool,
    #[cfg(feature = "encode-svt-only")]
    pub(crate) svt_route_policy: Option<svtav1::avif::EncodingPolicy>,
    #[cfg(feature = "encode-svt-only")]
    pub(crate) svt_route_preset: Option<svtav1::avif::NativePreset>,
    #[cfg(feature = "encode-svt-only")]
    pub(crate) svt_route_enhancements: svtav1::avif::ZenEnhancements,
    #[cfg(feature = "encode-svt-only")]
    pub(crate) svt_film_grain: svtav1::pipeline::FilmGrainConfig,
    #[cfg(feature = "encode-svt-only")]
    pub(crate) svt_fast_decode: svtav1::avif::FastDecode,
    pub(crate) quality: f32,
    pub(crate) speed: u8,
    #[cfg(feature = "zenav1-aom-encode")]
    pub(crate) aom_disable_restoration: Option<bool>,
    #[cfg(feature = "zenav1-aom-encode")]
    pub(crate) aom_tuning: crate::AomStillTuning,
    #[cfg(feature = "zenav1-aom-encode")]
    pub(crate) aom_disable_cdef: bool,
    #[cfg(feature = "zenav1-aom-encode")]
    pub(crate) aom_film_grain: Option<Box<crate::AomFilmGrainTable>>,
    pub(crate) alpha_quality: Option<f32>,
    pub(crate) bit_depth: EncodeBitDepth,
    pub(crate) color_model: EncodeColorModel,
    pub(crate) chroma_subsampling: EncodeChromaSubsampling,
    pub(crate) alpha_color_mode: EncodeAlphaMode,
    pub(crate) threads: Option<usize>,
    pub(crate) square_pixels: bool,
    pub(crate) exif: Option<Vec<u8>>,
    /// XMP metadata to embed
    pub(crate) xmp: Option<Vec<u8>>,
    /// ICC color profile to embed
    pub(crate) icc_profile: Option<Vec<u8>>,
    /// Image rotation (counter-clockwise degrees: 0, 90, 180, 270)
    pub(crate) rotation: Option<u8>,
    /// Image mirror axis (0 exchanges top/bottom, 1 exchanges left/right)
    pub(crate) mirror: Option<u8>,
    /// Content light level (max_cll, max_fall)
    pub(crate) content_light_level: Option<(u16, u16)>,
    /// Mastering display metadata
    pub(crate) mastering_display: Option<MasteringDisplayConfig>,
    /// CICP color primaries code point (ITU-T H.273)
    pub(crate) color_primaries: Option<u8>,
    /// CICP transfer characteristics code point (ITU-T H.273)
    pub(crate) transfer_characteristics: Option<u8>,
    /// CICP matrix coefficients code point (ITU-T H.273)
    pub(crate) matrix_coefficients: Option<u8>,
    /// Pixel range: full (0–255/0–1023) or limited/narrow (16–235/64–940)
    pub(crate) pixel_range: Option<EncodePixelRange>,
    /// Pre-encoded gain map for UltraHDR / ISO 21496-1
    pub(crate) gain_map: Option<GainMapConfig>,
    /// CICP colr for the gain map's alternate rendition (`tmap` item colr):
    /// (primaries, transfer, matrix, full_range)
    pub(crate) gain_map_alt_colr: Option<(u8, u8, u8, bool)>,
    /// ICC profile for the gain map's alternate rendition (`tmap` item
    /// `colr` of type `prof`)
    pub(crate) gain_map_alt_icc: Option<std::vec::Vec<u8>>,
    /// Enable AV1 quantization matrices (imazen/rav1e fork)
    #[cfg(feature = "encode-imazen")]
    pub(crate) enable_qm: bool,
    /// Enable variance adaptive quantization (imazen/rav1e fork)
    #[cfg(feature = "encode-imazen")]
    pub(crate) enable_vaq: bool,
    /// VAQ strength 0.0–4.0 (imazen/rav1e fork)
    #[cfg(feature = "encode-imazen")]
    pub(crate) vaq_strength: f64,
    /// Use Tune::StillImage instead of Tune::Psychovisual (imazen/rav1e fork)
    #[cfg(feature = "encode-imazen")]
    pub(crate) tune_still_image: bool,
    /// Mathematically lossless encoding (quantizer=0). Zenravif consumes it
    /// under `encode-imazen`; Zenav1Svt maps it to QP 0 coded-lossless.
    pub(crate) lossless: bool,
    /// Segmentation boost (1.0 = off, >1.0 widens per-segment QP deltas)
    #[cfg(feature = "encode-imazen")]
    pub(crate) seg_boost: Option<f64>,
    /// Override CDEF on/off (None = use speed preset default)
    #[cfg(feature = "encode-imazen")]
    pub(crate) override_cdef: Option<bool>,
    /// Override RDO transform-decision search
    #[cfg(feature = "encode-imazen")]
    pub(crate) override_rdo_tx_decision: Option<bool>,
    /// Override SGR complexity (true = Full / 16 sets, false = Reduced / 8 sets)
    #[cfg(feature = "encode-imazen")]
    pub(crate) override_sgr_full: Option<bool>,
    /// Override LRU on skip (loop restoration on no-coeff blocks)
    #[cfg(feature = "encode-imazen")]
    pub(crate) override_lru_on_skip: Option<bool>,
    /// Override segmentation Complex (k-means) vs Simple
    #[cfg(feature = "encode-imazen")]
    pub(crate) override_segmentation_complex: Option<bool>,
    /// Override bottom-up partition search vs top-down
    #[cfg(feature = "encode-imazen")]
    pub(crate) override_encode_bottomup: Option<bool>,
    /// Override partition block-size range (min, max) in pixels
    #[cfg(feature = "encode-imazen")]
    #[allow(dead_code)] // release-gated zenravif expert passthrough mirror (dep-bump wiring)
    pub(crate) override_partition_range: Option<(u8, u8)>,
    /// Override prediction modes (true = ComplexAll, false = Simple)
    #[cfg(feature = "encode-imazen")]
    #[allow(dead_code)] // release-gated zenravif expert passthrough mirror (dep-bump wiring)
    pub(crate) override_complex_prediction_modes: Option<bool>,
    /// Override loop restoration filter on/off
    #[cfg(feature = "encode-imazen")]
    #[allow(dead_code)] // release-gated zenravif expert passthrough mirror (dep-bump wiring)
    pub(crate) override_lrf: Option<bool>,
    /// Override fast vs full deblock filter search
    #[cfg(feature = "encode-imazen")]
    #[allow(dead_code)] // release-gated zenravif expert passthrough mirror (dep-bump wiring)
    pub(crate) override_fast_deblock: Option<bool>,
    /// Override trellis quantization (Viterbi DP)
    #[cfg(feature = "encode-imazen")]
    pub(crate) trellis: Option<bool>,
    /// Palette-mode preference for the Zenravif primary still image.
    #[cfg(feature = "encode-imazen")]
    pub(crate) palette_preference: Option<crate::palette_gate::PalettePreference>,
    /// Per-image fast-tier search budgets (tx + partition heads,
    /// FAST_TIER_PARITY P2). `None` = the speed table's globals.
    /// Stored for tooling until the Zenravif tx/prune overrides are wired.
    #[cfg(feature = "encode-imazen")]
    pub(crate) fast_tier_budgets: Option<crate::fast_heads::FastTierBudgets>,
    /// Per-64×64-superblock AC quantizer scale map for the color encode
    /// (the diffmap-guided second passes set this internally — see
    /// [`crate::two_pass`] and [`crate::two_pass_zensim`]). Forwarded
    /// through zenravif's expert `sb_q_scale` passthrough; release-gated
    /// there behind `zenravif::FRAME_HINTS_LIVE`.
    #[cfg(any(feature = "two-pass-butteraugli", feature = "two-pass-zensim"))]
    pub(crate) sb_q_scale: Option<Box<[f32]>>,
    /// Still-image knobs for the [`Av1Backend::Zenav1Svt`] backend
    /// (`expert::SvtParams`). The [`Default`] is exactly what the
    /// svt-rs seam configures with no params set, so the field is inert
    /// unless a caller opts in via `EncoderConfig::with_svt_params`
    /// (`__expert` only). Ignored by every other backend (and by the sweep
    /// fingerprint on those backends, so an inert spelling cannot mint a
    /// duplicate cell).
    #[cfg(any(feature = "encode-svt-only", feature = "__expert"))]
    pub(crate) svt: crate::svt_params::SvtParams,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            backend: if cfg!(feature = "encode-svt-only") {
                Av1Backend::Zenav1Svt
            } else {
                Av1Backend::Zenravif
            },
            backend_explicit: false,
            #[cfg(feature = "encode-svt-only")]
            svt_route_policy: None,
            #[cfg(feature = "encode-svt-only")]
            svt_route_preset: None,
            #[cfg(feature = "encode-svt-only")]
            svt_route_enhancements: Default::default(),
            #[cfg(feature = "encode-svt-only")]
            svt_film_grain: Default::default(),
            #[cfg(feature = "encode-svt-only")]
            svt_fast_decode: svtav1::avif::FastDecode::Normal,
            quality: 75.0,
            speed: 4,
            #[cfg(feature = "zenav1-aom-encode")]
            aom_disable_restoration: None,
            #[cfg(feature = "zenav1-aom-encode")]
            aom_tuning: crate::AomStillTuning::default(),
            #[cfg(feature = "zenav1-aom-encode")]
            aom_disable_cdef: false,
            #[cfg(feature = "zenav1-aom-encode")]
            aom_film_grain: None,
            alpha_quality: None,
            bit_depth: EncodeBitDepth::default(),
            color_model: EncodeColorModel::default(),
            chroma_subsampling: EncodeChromaSubsampling::default(),
            alpha_color_mode: EncodeAlphaMode::default(),
            threads: None,
            exif: None,
            xmp: None,
            icc_profile: None,
            rotation: None,
            mirror: None,
            content_light_level: None,
            mastering_display: None,
            color_primaries: None,
            transfer_characteristics: None,
            matrix_coefficients: None,
            pixel_range: None,
            square_pixels: false,
            gain_map: None,
            gain_map_alt_colr: None,
            gain_map_alt_icc: None,
            #[cfg(feature = "encode-imazen")]
            enable_qm: true,
            #[cfg(feature = "encode-imazen")]
            enable_vaq: false,
            #[cfg(feature = "encode-imazen")]
            vaq_strength: 1.0,
            #[cfg(feature = "encode-imazen")]
            tune_still_image: false,
            lossless: false,
            #[cfg(feature = "encode-imazen")]
            seg_boost: None,
            #[cfg(feature = "encode-imazen")]
            override_cdef: None,
            #[cfg(feature = "encode-imazen")]
            override_rdo_tx_decision: None,
            #[cfg(feature = "encode-imazen")]
            override_sgr_full: None,
            #[cfg(feature = "encode-imazen")]
            override_lru_on_skip: None,
            #[cfg(feature = "encode-imazen")]
            override_segmentation_complex: None,
            #[cfg(feature = "encode-imazen")]
            override_encode_bottomup: None,
            #[cfg(feature = "encode-imazen")]
            override_partition_range: None,
            #[cfg(feature = "encode-imazen")]
            override_complex_prediction_modes: None,
            #[cfg(feature = "encode-imazen")]
            override_lrf: None,
            #[cfg(feature = "encode-imazen")]
            override_fast_deblock: None,
            #[cfg(feature = "encode-imazen")]
            trellis: None,
            #[cfg(feature = "encode-imazen")]
            palette_preference: None,
            #[cfg(feature = "encode-imazen")]
            fast_tier_budgets: None,
            #[cfg(any(feature = "two-pass-butteraugli", feature = "two-pass-zensim"))]
            sb_q_scale: None,
            #[cfg(any(feature = "encode-svt-only", feature = "__expert"))]
            svt: crate::svt_params::SvtParams::default(),
        }
    }
}

impl EncoderConfig {
    /// Set optional AOM controls for the primary item of a still image.
    #[cfg(feature = "zenav1-aom-encode")]
    pub fn with_aom_tuning(mut self, tuning: crate::AomStillTuning) -> Self {
        self.aom_tuning = tuning;
        self
    }

    /// Attach a supplied AV1 film-grain table to the AOM primary item.
    /// The table describes decoder-side synthesis.
    #[cfg(feature = "zenav1-aom-encode")]
    pub fn with_aom_film_grain(mut self, table: Option<crate::AomFilmGrainTable>) -> Self {
        self.aom_film_grain = table.filter(|table| table.apply_grain).map(Box::new);
        self
    }

    /// Return the requested AOM still controls.
    #[cfg(feature = "zenav1-aom-encode")]
    pub fn aom_tuning(&self) -> crate::AomStillTuning {
        self.aom_tuning
    }

    /// Configure C film-grain modeling or a supplied table on the primary SVT
    /// color stream. Auxiliary alpha stays ungrained. Automatic routes require
    /// SVT when these controls are set; monochrome refuses enabled grain.
    #[cfg(feature = "encode-svt-only")]
    pub fn with_svt_film_grain(mut self, grain: crate::backend_router::SvtFilmGrainConfig) -> Self {
        self.svt_film_grain = grain;
        self
    }

    /// Tune the [`Av1Backend::Zenav1Svt`] encoder: rate-distortion
    /// target, sharpness, variance boost, quantization matrices, screen
    /// content and AC bias. See [`crate::SvtTuning`].
    ///
    /// Replaces any earlier tuning. A non-default tuning is SVT-specific:
    /// selecting another backend with it set is refused rather than silently
    /// dropped.
    #[cfg(feature = "encode-svt-only")]
    #[must_use]
    pub fn with_svt_tuning(mut self, tuning: crate::svt_params::SvtTuning) -> Self {
        tuning.apply_to(&mut self.svt);
        self
    }

    /// The SVT tuning this config encodes with.
    #[cfg(feature = "encode-svt-only")]
    #[must_use]
    pub fn svt_tuning(&self) -> crate::svt_params::SvtTuning {
        crate::svt_params::SvtTuning::from_params(&self.svt)
    }

    /// Create a new encoder configuration with default settings
    ///
    /// Defaults: quality 75, speed 4, auto bit depth, YCbCr color model
    pub fn new() -> Self {
        Self::default()
    }

    /// Select the AV1 encoder backend explicitly.
    ///
    /// **Without this call the backend is automatic:** each encode prefers
    /// [`Av1Backend::Zenav1Svt`] and, before any work starts, falls back to
    /// [`Av1Backend::Zenav1Aom`] (with `zenav1-aom-encode`, stills only) and
    /// then [`Av1Backend::Zenravif`] when the request needs something SVT
    /// cannot code yet: 12-bit color, lossless without the RGB identity
    /// model at 4:4:4, 4:4:4 animation,
    /// zenravif-only controls and similar. SVT-only controls
    /// ([`Self::with_svt_tuning`], film grain) keep an automatic request on
    /// SVT. Target-quality, two-pass and auto-tune encodes, which are
    /// calibrated on zenravif, resolve an automatic request to zenravif.
    ///
    /// **With this call the backend is a contract:** a request it cannot code
    /// is an error, never served by another backend.
    /// `Av1Backend::Zenav1Aom` needs the `zenav1-aom-encode` cargo feature.
    /// The deprecated `Svtav1` variant is rejected by
    /// [`validate`](Self::validate).
    pub fn backend(mut self, backend: Av1Backend) -> Self {
        self.backend = backend;
        self.backend_explicit = true;
        self
    }

    /// Whether this config selects its backend automatically per encode
    /// (no [`Self::backend`] call). See [`Self::backend`].
    #[must_use]
    pub fn backend_is_automatic(&self) -> bool {
        !self.backend_explicit
    }

    /// The explicitly selected backend, or `None` when automatic.
    #[must_use]
    pub fn explicit_backend(&self) -> Option<Av1Backend> {
        self.backend_explicit.then_some(self.backend)
    }

    /// Set encoding quality (1.0 = worst, 100.0 = best/lossless)
    pub fn quality(mut self, quality: f32) -> Self {
        self.quality = quality;
        self
    }

    /// Read the currently configured quality.
    pub fn quality_value(&self) -> f32 {
        self.quality
    }

    /// Set the per-64×64-superblock AC quantizer scale map for the color
    /// encode (`1.0` = neutral, frame superblock raster order, exactly
    /// `ceil(width/64) * ceil(height/64)` entries).
    ///
    /// Each superblock's quantizer is scaled by its entry and re-quantized
    /// to the next AV1 quantizer index at or above the result, so entries
    /// below 1.0 spend more bits there and entries above 1.0 spend fewer.
    /// The encoder clamps each entry to `[0.25, 4.0]`.
    ///
    /// Three behaviours worth knowing before relying on this, all of them
    /// the encoder's and none of them reported back through this API:
    ///
    /// * A map whose length does not match the superblock grid is
    ///   **silently ignored**, not partially applied — so a wrong grid
    ///   looks exactly like the map having no effect.
    /// * An all-`1.0` map is **inert**: it does not switch on delta-q
    ///   coding, so it is byte-identical to passing no map.
    /// * Any non-neutral entry switches delta-q coding on for the whole
    ///   frame — which also **disables segmentation**. That is not a small
    ///   perturbation: measured over 54 cells
    ///   (`benchmarks/zensim_hint_probe_2026-08-06`), merely activating the
    ///   channel with every superblock's delta quantizing to zero moves the
    ///   zensim score by a median **+1.10** (p90 |Δ| 4.49) and bytes by
    ///   +2.9% median / +21% max, at an unchanged quantizer. A very sparse
    ///   map is not a very small one.
    /// * **Per-superblock deltas are coded at a RESOLUTION of 1/2/4/8
    ///   quantizer indices**, chosen from the frame's base quantizer
    ///   (zenrav1e `variance_boost_delta_q_res_log2`: res 1 below 80, 2 to
    ///   119, 4 to 159, 8 above). A scale whose implied move is smaller
    ///   than that resolution **quantizes to zero** — the map still
    ///   activates delta-q, but nothing moves, so the encode is identical
    ///   for every such map and reads exactly like the content being
    ///   ignored. A 1.5% scale is below the resolution at ~76% of
    ///   quantizer indices. Size the scale against the resolution, and
    ///   confirm bytes actually changed before believing any null from
    ///   this channel.
    ///
    /// [`crate::two_pass_zensim::sb_q_scale_from_diffmap`] builds a
    /// correctly shaped map from a zensim diffmap.
    ///
    /// Animation submits the configured map on each color frame. The backend
    /// applies it to non-lossless intra frames; alpha remains independent.
    /// A different map per animation frame is not exposed by this builder.
    ///
    /// **RELEASE-GATED downstream**: forwarded through zenravif's expert
    /// `sb_q_scale` passthrough, which is inert while
    /// [`crate::FRAME_HINTS_LIVE`]` == false` (registry `zenrav1e` 0.1.4
    /// has no `FrameHints`; the input lands on zenrav1e master past
    /// 0.1.4). While the gate is off, supplied maps are accepted but not
    /// applied — encodes stay byte-identical — so closed-loop callers
    /// MUST check [`crate::FRAME_HINTS_LIVE`] or probe engagement
    /// (encode with two different maps, assert the bitstreams differ)
    /// and fail honestly instead of silently steering nothing.
    #[doc(hidden)]
    #[cfg(any(feature = "two-pass-butteraugli", feature = "two-pass-zensim"))]
    #[must_use]
    pub fn with_sb_q_scale(mut self, map: Option<Box<[f32]>>) -> Self {
        self.sb_q_scale = map;
        self
    }

    /// Read the currently configured speed (1..=10).
    pub fn speed_value(&self) -> u8 {
        self.speed
    }

    /// Set encoding speed (1 = slowest/best, 10 = fastest/worst)
    ///
    /// Lossless encodes currently clamp the running preset into the
    /// [6, 8] band: on the zenrav1e release the dep chain resolves
    /// today, speeds 1-4 measurably produce *larger* lossless files at
    /// 4.6-11x the encode time and speed 10 larger still (imazen/
    /// zenavif#8; the clamp is removed when the fixed zenrav1e — where
    /// slower is monotonically smaller — is released and adopted).
    /// Lossy encodes always run the configured speed.
    pub fn speed(mut self, speed: u8) -> Self {
        self.speed = speed;
        #[cfg(feature = "encode-svt-only")]
        {
            self.svt_route_preset = None;
        }
        self
    }

    /// Set separate quality for the alpha channel
    ///
    /// If not set, the alpha channel is encoded at the same quality as
    /// color. (zenavif forwards this explicitly; zenravif's own default
    /// would pin alpha to the quality-80 equivalent instead.)
    pub fn alpha_quality(mut self, quality: f32) -> Self {
        self.alpha_quality = Some(quality);
        self
    }

    /// Set the output bit depth
    pub fn bit_depth(mut self, depth: EncodeBitDepth) -> Self {
        self.bit_depth = depth;
        self
    }

    /// The coded depth in bits this config resolves to.
    ///
    /// The single resolver every path shares -- `validate`, all three encode
    /// seams and [`EncoderConfig::resolve_plan`] -- so an introspected plan
    /// cannot drift from what the encoder does. It does NOT check that the
    /// chosen backend can code the depth; the per-backend gates
    /// (`encoder_aom::aom_depth_error`,
    /// `encoder_svt_rs::svt_rs_depth_error`) are what refuse it.
    pub(crate) fn coded_bit_depth_bits(&self, input_is_16bit: bool) -> u8 {
        match self.bit_depth {
            EncodeBitDepth::Eight => 8,
            EncodeBitDepth::Ten => 10,
            EncodeBitDepth::Twelve => 12,
            EncodeBitDepth::Auto => {
                if input_is_16bit {
                    10
                } else {
                    8
                }
            }
        }
    }

    /// Set the internal color model
    ///
    /// YCbCr (default) produces smaller files. RGB may be better for lossless.
    pub fn color_model(mut self, model: EncodeColorModel) -> Self {
        self.color_model = model;
        self
    }

    /// Set chroma subsampling for the encoded color image.
    ///
    /// Default is [`EncodeChromaSubsampling::Yuv444`] (full-resolution
    /// chroma). 4:2:0 trades chroma resolution for ~25–35 % smaller
    /// files on photographic content. Incompatible with
    /// [`EncodeColorModel::Rgb`].
    pub fn chroma_subsampling(mut self, subsampling: EncodeChromaSubsampling) -> Self {
        self.chroma_subsampling = subsampling;
        self
    }

    /// Set the alpha channel handling mode
    pub fn alpha_color_mode(mut self, mode: EncodeAlphaMode) -> Self {
        self.alpha_color_mode = mode;
        self
    }

    /// Set the number of threads
    ///
    /// `None` uses the rayon default. `Some(1)` for single-threaded.
    pub fn threads(mut self, threads: Option<usize>) -> Self {
        self.threads = threads;
        self
    }

    /// Embed EXIF metadata in the output
    pub fn exif(mut self, exif_data: Vec<u8>) -> Self {
        self.exif = Some(exif_data);
        self
    }

    /// Embed XMP metadata in the output
    pub fn xmp(mut self, xmp_data: Vec<u8>) -> Self {
        self.xmp = Some(xmp_data);
        self
    }

    /// Embed an ICC color profile in the output
    pub fn icc_profile(mut self, profile: Vec<u8>) -> Self {
        self.icc_profile = Some(profile);
        self
    }

    /// Set image rotation (counter-clockwise degrees: 0, 90, 180, 270)
    pub fn rotation(mut self, angle: u8) -> Self {
        self.rotation = Some(angle);
        self
    }

    /// Set image mirror axis (0 exchanges top/bottom, 1 exchanges left/right)
    pub fn mirror(mut self, axis: u8) -> Self {
        self.mirror = Some(axis);
        self
    }

    /// Set content light level metadata (HDR)
    ///
    /// * `max_cll` - Maximum content light level (cd/m²)
    /// * `max_fall` - Maximum frame-average light level (cd/m²)
    pub fn content_light_level(mut self, max_cll: u16, max_fall: u16) -> Self {
        self.content_light_level = Some((max_cll, max_fall));
        self
    }

    /// Set mastering display metadata (HDR, SMPTE ST 2086)
    pub fn mastering_display(mut self, md: MasteringDisplayConfig) -> Self {
        self.mastering_display = Some(md);
        self
    }

    /// Set CICP color primaries code point (ITU-T H.273).
    ///
    /// Common values: 1 = BT.709/sRGB, 9 = BT.2020, 12 = Display P3.
    pub fn color_primaries(mut self, cp: u8) -> Self {
        self.color_primaries = Some(cp);
        self
    }

    /// Set CICP transfer characteristics code point (ITU-T H.273).
    ///
    /// Common values: 1 = BT.709, 13 = sRGB, 16 = PQ (HDR10), 18 = HLG.
    pub fn transfer_characteristics(mut self, tc: u8) -> Self {
        self.transfer_characteristics = Some(tc);
        self
    }

    /// Set CICP matrix coefficients code point (ITU-T H.273).
    ///
    /// Common values: 0 = Identity/RGB, 1 = BT.709, 6 = BT.601, 9 = BT.2020.
    ///
    /// **Backend note:** no available backend consults this field. The
    /// zenravif backend derives the matrix it actually signals from
    /// [`color_model`](Self::color_model) (YCbCr → BT.601, RGB →
    /// Identity); the experimental `Zenav1Svt` backend pins BT.601 (its
    /// only supported model is 4:2:0 YCbCr); the field's only reader
    /// was the deprecated svtav1 path. It is retained for config
    /// coherence — the zencodec layer mirrors the source CICP triple
    /// onto the config — and for future backends. Use
    /// [`resolve_plan`](Self::resolve_plan) to see the matrix an
    /// encode will really carry
    /// ([`EncodePlan::matrix_coefficients_cicp`](crate::EncodePlan::matrix_coefficients_cicp)).
    pub fn matrix_coefficients(mut self, mc: u8) -> Self {
        self.matrix_coefficients = Some(mc);
        self
    }

    /// Set the coded AV1 pixel range (`color_range` signaling and sample swing).
    ///
    /// Typed pixel entry points (`encode_rgb8`, `encode_rgba8`, `encode_rgb16`,
    /// `encode_rgba16`, `encode_gray8`, `encode_gray16`) always take full-range
    /// input samples (`0..=255` or `0..=65535`). Selecting
    /// [`EncodePixelRange::Limited`] converts full-range YCbCr/luma samples
    /// into ITU-R studio swing (16–235 luma / 16–240 chroma at 8-bit, scaled
    /// by `1 << (depth - 8)` at 10/12-bit) and sets `color_range = 0` in both
    /// the AV1 sequence header and the AVIF `colr` box. RGB identity encoding
    /// requires [`EncodePixelRange::Full`].
    pub fn pixel_range(mut self, range: EncodePixelRange) -> Self {
        self.pixel_range = Some(range);
        self
    }

    /// Embed a pre-encoded gain map for UltraHDR / ISO 21496-1.
    ///
    /// The gain map enables SDR/HDR tone mapping: the primary image is the SDR
    /// base, and the gain map allows reconstruction of the HDR rendition.
    ///
    /// * `av1_data` - Pre-encoded AV1 bitstream of the gain map image.
    /// * `width` - Width of the gain map image in pixels.
    /// * `height` - Height of the gain map image in pixels.
    /// * `bit_depth` - Bit depth of the gain map AV1 data (typically 8 or 10).
    /// * `metadata` - ISO 21496-1 binary metadata blob.
    pub fn with_gain_map(
        mut self,
        av1_data: Vec<u8>,
        width: u32,
        height: u32,
        bit_depth: u8,
        metadata: Vec<u8>,
    ) -> Self {
        self.gain_map = Some(GainMapConfig {
            av1_data,
            width,
            height,
            bit_depth,
            metadata,
        });
        self
    }

    /// Set the CICP color description of the gain map's **alternate
    /// rendition** — written as a `colr` (nclx) property on the `tmap`
    /// item, telling readers what color space the fully-boosted rendition
    /// targets (e.g. BT.2020 + PQ for an SDR base carrying an HDR map).
    ///
    /// Code points are raw ITU-T H.273 values. Only meaningful together
    /// with [`EncoderConfig::with_gain_map`]. Values outside the muxer's
    /// supported set fail at encode time with an honest error rather than
    /// being silently dropped.
    pub fn with_gain_map_alt_color(
        mut self,
        color_primaries: u8,
        transfer_characteristics: u8,
        matrix_coefficients: u8,
        full_range: bool,
    ) -> Self {
        self.gain_map_alt_colr = Some((
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range,
        ));
        self
    }

    /// Set an ICC profile as the color description of the gain map's
    /// **alternate rendition** — written as a `colr` box of type `prof` on
    /// the `tmap` item. May be combined with
    /// [`EncoderConfig::with_gain_map_alt_color`] (ISOBMFF permits one
    /// `colr` of each type per item); libavif interop vectors exist with an
    /// ICC-form tmap colr. Only meaningful together with
    /// [`EncoderConfig::with_gain_map`].
    pub fn with_gain_map_alt_icc(mut self, icc_profile: Vec<u8>) -> Self {
        self.gain_map_alt_icc = Some(icc_profile);
        self
    }

    /// Enable/disable AV1 quantization matrices (imazen/rav1e fork).
    ///
    /// QM applies frequency-dependent quantization weights for ~10% BD-rate improvement.
    /// Default: enabled.
    #[cfg(feature = "encode-imazen")]
    pub fn with_qm(mut self, enable: bool) -> Self {
        self.enable_qm = enable;
        self
    }

    /// Enable/disable variance adaptive quantization (imazen/rav1e fork).
    ///
    /// Allocates more bits to smooth regions, fewer to textured regions.
    /// Default: enabled, strength 0.5.
    #[cfg(feature = "encode-imazen")]
    pub fn with_vaq(mut self, enable: bool, strength: f64) -> Self {
        self.enable_vaq = enable;
        self.vaq_strength = strength;
        self
    }

    /// Enable/disable **zenravif's** still-image tuning (imazen/rav1e fork).
    ///
    /// Uses perceptual distortion metric with reduced CDEF/deblock for detail
    /// preservation. A zenravif control: an automatic request that sets it
    /// resolves to [`Av1Backend::Zenravif`]. SVT's still-image recipe is
    /// [`crate::SvtTuning::still_image`].
    #[cfg(feature = "encode-imazen")]
    pub fn with_still_image_tuning(mut self, enable: bool) -> Self {
        self.tune_still_image = enable;
        self
    }

    /// Enable/disable mathematically lossless encoding. Default: disabled.
    ///
    /// Honoured exactly or refused, never coded lossy: zenav1-svt and
    /// zenav1-aom code lossless from RGB identity planes
    /// (`.color_model(EncodeColorModel::Rgb)`, 4:4:4); zenravif needs the
    /// `encode-imazen` feature and refuses lossless without it.
    ///
    /// Note: the zenrav1e release the dep chain currently resolves does
    /// not reach qindex 0 (zenrav1e#9 — output is near-lossless, |delta|
    /// ≤ 2 scatter), and its slow lossless speeds produce larger files;
    /// lossless encodes therefore clamp their speed preset into the
    /// [6, 8] band until the fixed zenrav1e releases (imazen/zenavif#8;
    /// see [`EncoderConfig::speed`]).
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    pub fn with_lossless(mut self, lossless: bool) -> Self {
        self.lossless = lossless;
        self
    }

    /// Convenience preset: **zenravif's** still-image settings (imazen/rav1e
    /// fork).
    ///
    /// Enables QM, VAQ (strength 0.5), and still-image tuning; an automatic
    /// request resolves to [`Av1Backend::Zenravif`]. For SVT use
    /// [`Self::with_svt_tuning`]`(`[`crate::SvtTuning::still_image`]`())`.
    #[cfg(feature = "encode-imazen")]
    pub fn still_image_preset(self) -> Self {
        self.with_qm(true)
            .with_vaq(true, 0.5)
            .with_still_image_tuning(true)
    }

    /// Set segmentation boost power. `1.0` = off, `>1.0` widens per-segment
    /// QP deltas. None = leave at zenravif default (1.0).
    #[cfg(feature = "encode-imazen")]
    pub fn with_seg_boost(mut self, boost: Option<f64>) -> Self {
        self.seg_boost = boost;
        self
    }

    /// Override CDEF on/off (None = use speed preset default).
    #[cfg(feature = "encode-imazen")]
    pub fn with_cdef(mut self, enable: Option<bool>) -> Self {
        self.override_cdef = enable;
        self
    }

    /// Override RDO transform-decision search at speed ≥ 6.
    ///
    /// `None` (default) follows the speed preset: speed 6+ disables RDO TX
    /// decision entirely (intra blocks use DCT-DCT only). `Some(true)` forces
    /// a full per-block TX-type search; `Some(false)` keeps it disabled.
    ///
    /// **When to flip on:** quality-priority still-image encodes where the
    /// 2-3× encode time cost is acceptable. Measured trade on a 63-image
    /// stills corpus (CID22, speed 6, with QM on):
    ///
    /// | Config | Mean BD-Rate vs upstream | Encode time vs QM-only |
    /// |---|---|---|
    /// | `with_qm(true)` (default) | −10.1 % | 1.0× |
    /// | `with_qm(true).with_rdo_tx_decision(Some(true))` | −10.3 % | ~3.0× |
    ///
    /// The marginal BD-rate gain over QM-only is small (~0.2 %), but on
    /// individual images it ranges up to −31 %. Recommended only for one-shot
    /// archival encodes, not bulk web pipelines.
    #[cfg(feature = "encode-imazen")]
    pub fn with_rdo_tx_decision(mut self, enable: Option<bool>) -> Self {
        self.override_rdo_tx_decision = enable;
        self
    }

    /// Override SGR self-guided restoration to Full (16 parameter sets) vs
    /// Reduced (8 sets at speed ≥5). None = use speed preset.
    #[cfg(feature = "encode-imazen")]
    pub fn with_sgr_full(mut self, enable: Option<bool>) -> Self {
        self.override_sgr_full = enable;
        self
    }

    /// Override searching loop restoration on skip blocks. None = preset.
    #[cfg(feature = "encode-imazen")]
    pub fn with_lru_on_skip(mut self, enable: Option<bool>) -> Self {
        self.override_lru_on_skip = enable;
        self
    }

    /// Override segmentation Complex (k-means) vs Simple. None = preset.
    #[cfg(feature = "encode-imazen")]
    pub fn with_segmentation_complex(mut self, enable: Option<bool>) -> Self {
        self.override_segmentation_complex = enable;
        self
    }

    /// Override bottom-up partition search (vs top-down at speed ≥4).
    /// None = preset.
    #[cfg(feature = "encode-imazen")]
    pub fn with_encode_bottomup(mut self, enable: Option<bool>) -> Self {
        self.override_encode_bottomup = enable;
        self
    }

    /// Apply expert-only [`crate::expert::InternalParams`].
    ///
    /// **Unstable surface** — may change in any patch release; see
    /// [`crate::expert`] module docs for the contract. Each `Some(_)`
    /// field overrides a speed-preset default; each `None` leaves the
    /// preset's value untouched. Calling this multiple times overwrites
    /// previously-set fields wholesale (the struct is the unit of
    /// configuration, not the individual fields).
    /// Apply the expert-only `expert::SvtParams` still-image knobs
    /// for the [`Av1Backend::Zenav1Svt`] backend.
    ///
    /// **Unstable surface** — see `crate::expert`. The struct is the unit
    /// of configuration: calling this replaces every field wholesale. The
    /// [`Default`] value is what the seam configures anyway, so passing it
    /// is a no-op.
    ///
    /// Other backends ignore these knobs entirely; the sweep planner's
    /// fingerprint ignores them too on those backends, so an inert spelling
    /// cannot mint a duplicate cell.
    #[cfg(feature = "__expert")]
    #[must_use]
    pub fn with_svt_params(mut self, params: crate::expert::SvtParams) -> Self {
        self.svt = params;
        self
    }

    /// The still-image knobs the [`Av1Backend::Zenav1Svt`] encode will run,
    /// after `SvtParams::clamped`.
    #[cfg(feature = "__expert")]
    #[must_use]
    pub fn svt_params(&self) -> crate::expert::SvtParams {
        self.svt_params_resolved()
    }

    /// The clamped still-image knobs the svt-rs seam actually applies.
    ///
    /// Always compiled: `apply_svt_params` in `src/encoder_svt_rs.rs` runs on
    /// the plain `zenav1-svt` path, where `__expert` (and therefore the
    /// public `svt_params()` above) is off.
    #[cfg(any(feature = "encode-svt-only", feature = "__expert"))]
    pub(crate) fn svt_params_resolved(&self) -> crate::svt_params::SvtParams {
        self.svt.clamped()
    }

    #[cfg(feature = "__expert")]
    pub fn with_internal_params(mut self, params: crate::expert::InternalParams) -> Self {
        self.override_partition_range = params.partition_range;
        self.override_complex_prediction_modes = params.complex_prediction_modes;
        self.override_lrf = params.lrf;
        self.override_fast_deblock = params.fast_deblock;
        self
    }

    /// Override trellis quantization (Viterbi DP coefficient optimization).
    /// None = leave at zenravif default (off).
    #[cfg(feature = "encode-imazen")]
    pub fn with_trellis(mut self, enable: Option<bool>) -> Self {
        self.trellis = enable;
        self
    }

    /// Chooses Zenravif's AV1 palette search for the primary still image.
    /// `None` uses the encoder preset. The auxiliary alpha image retains
    /// its separate preset.
    #[cfg(feature = "encode-imazen")]
    pub fn with_palette_preference(
        mut self,
        pref: Option<crate::palette_gate::PalettePreference>,
    ) -> Self {
        self.palette_preference = pref;
        self
    }

    /// The stored palette-mode preference (see [`Self::with_palette_preference`]).
    #[doc(hidden)]
    #[cfg(feature = "encode-imazen")]
    pub fn palette_preference_value(&self) -> Option<crate::palette_gate::PalettePreference> {
        self.palette_preference
    }

    /// Per-image fast-tier search budgets (tx + partition heads). `None` =
    /// keep the speed table's global configuration. Set automatically by
    /// [`Self::auto_tune`] via the [`crate::fast_heads`] descriptor rules,
    /// or manually.
    ///
    /// Non-default budgets apply to the primary lossy Zenravif still.
    #[doc(hidden)]
    #[cfg(feature = "encode-imazen")]
    pub fn with_fast_tier_budgets(
        mut self,
        budgets: Option<crate::fast_heads::FastTierBudgets>,
    ) -> Self {
        self.fast_tier_budgets = budgets;
        self
    }

    /// The stored fast-tier budgets (see [`Self::with_fast_tier_budgets`]).
    #[doc(hidden)]
    #[cfg(feature = "encode-imazen")]
    pub fn fast_tier_budgets_value(&self) -> Option<crate::fast_heads::FastTierBudgets> {
        self.fast_tier_budgets
    }

    /// The stored per-superblock quantizer scale map (see
    /// [`Self::with_sb_q_scale`]).
    #[doc(hidden)]
    #[cfg(any(feature = "two-pass-butteraugli", feature = "two-pass-zensim"))]
    pub fn sb_q_scale_value(&self) -> Option<&[f32]> {
        self.sb_q_scale.as_deref()
    }
}

/// Convert a CICP color primaries code point to the ravif enum.
#[cfg(feature = "encode-ravif")]
fn cicp_to_color_primaries(cp: u8) -> ravif::ColorPrimaries {
    match cp {
        1 => ravif::ColorPrimaries::BT709,
        4 => ravif::ColorPrimaries::BT470M,
        5 => ravif::ColorPrimaries::BT470BG,
        6 => ravif::ColorPrimaries::BT601,
        7 => ravif::ColorPrimaries::SMPTE240,
        8 => ravif::ColorPrimaries::GenericFilm,
        9 => ravif::ColorPrimaries::BT2020,
        10 => ravif::ColorPrimaries::XYZ,
        11 => ravif::ColorPrimaries::SMPTE431,
        12 => ravif::ColorPrimaries::SMPTE432,
        22 => ravif::ColorPrimaries::EBU3213,
        _ => ravif::ColorPrimaries::Unspecified,
    }
}

/// Convert a CICP transfer characteristics code point to the ravif enum.
#[cfg(feature = "encode-ravif")]
fn cicp_to_transfer_characteristics(tc: u8) -> ravif::TransferCharacteristics {
    match tc {
        1 => ravif::TransferCharacteristics::BT709,
        4 => ravif::TransferCharacteristics::BT470M,
        5 => ravif::TransferCharacteristics::BT470BG,
        6 => ravif::TransferCharacteristics::BT601,
        7 => ravif::TransferCharacteristics::SMPTE240,
        8 => ravif::TransferCharacteristics::Linear,
        9 => ravif::TransferCharacteristics::Log100,
        10 => ravif::TransferCharacteristics::Log100Sqrt10,
        11 => ravif::TransferCharacteristics::IEC61966,
        12 => ravif::TransferCharacteristics::BT1361,
        13 => ravif::TransferCharacteristics::SRGB,
        14 => ravif::TransferCharacteristics::BT2020_10Bit,
        15 => ravif::TransferCharacteristics::BT2020_12Bit,
        16 => ravif::TransferCharacteristics::SMPTE2084,
        18 => ravif::TransferCharacteristics::HLG,
        _ => ravif::TransferCharacteristics::Unspecified,
    }
}

/// The configured coded depth as a `ravif::BitDepth`, honouring
/// [`EncodeBitDepth`], including [`EncodeBitDepth::Auto`]'s input-depth rule.
///
#[cfg(feature = "encode-ravif")]
pub(crate) fn resolve_coded_bit_depth(
    config: &EncoderConfig,
    input_is_16bit: bool,
) -> ravif::BitDepth {
    match config.coded_bit_depth_bits(input_is_16bit) {
        8 => ravif::BitDepth::Eight,
        12 => ravif::BitDepth::Twelve,
        _ => ravif::BitDepth::Ten,
    }
}

/// Effective alpha quality: unset follows the color quality, per the
/// [`EncoderConfig::alpha_quality`] contract.
///
/// Shared by `build_ravif_encoder` and `EncoderConfig::resolve_plan`.
/// zenravif's own default would otherwise leave the alpha quantizer at
/// its quality-80 equivalent regardless of the configured color quality
/// (zenravif 0.1.3 `av1encoder.rs`: `Default` sets `alpha_quantizer:
/// quality_to_quantizer(80.)` and `with_quality` never touches it), so
/// this must be forwarded explicitly.
pub(crate) fn effective_alpha_quality(config: &EncoderConfig) -> f32 {
    config.alpha_quality.unwrap_or(config.quality)
}

/// Effective QM after the lossless gate: quantization matrices are
/// meaningless at quantizer 0, so lossless forces them off.
///
/// Shared by `build_ravif_encoder` and `EncoderConfig::resolve_plan`.
#[cfg(feature = "encode-imazen")]
pub(crate) fn effective_qm(config: &EncoderConfig) -> bool {
    config.enable_qm && !config.lossless
}

/// Reject the experimental in-crate-muxing backends on entry points they do
/// not implement.
///
/// The zenav1-svt backend covers still encodes only (RGB/RGBA 8- and
/// 16-bit → 4:2:0 at 8 or 10 bits, plus grayscale); the zenav1-aom backend
/// covers a narrower still slice still (8-bit RGB → 4:2:0 and 8-bit
/// grayscale). Every other entry point — and every entry point when the
/// respective feature is off — fails honestly instead of silently serving
/// the request with zenravif. (The deprecated `Svtav1` variant keeps its
/// historical behavior: rejected by `validate()`, silently zenravif-served
/// otherwise.)
/// A dimension for backend capability queries; an oversize value is refused
/// by every backend's own check.
fn dim_u32(v: usize) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

fn reject_svt_rs_backend(config: &EncoderConfig, entry: &'static str) -> Result<()> {
    if config.backend == Av1Backend::Zenav1Svt {
        // The `zenav1-svt`-feature hint used to be baked into each call site's
        // `entry` string. It moved here on 2026-09-02 because `entry` is now
        // shared with `reject_aom_backend`, and an aom refusal that read
        // "does not support encode_rgb16 (requires the `zenav1-svt` cargo
        // feature)" named the wrong feature entirely. Caught by compiling a
        // real downstream consumer, not by a same-crate test.
        let hint = " (requires the `zenav1-svt` cargo feature)";
        return Err(at!(Error::Encode(format!(
            "Av1Backend::Zenav1Svt does not support {entry}{hint} \
             use Av1Backend::Zenravif"
        ))));
    }
    reject_aom_backend(config, entry)
}

/// Reject `Av1Backend::Zenav1Aom` on entry points it does not implement.
///
/// `aom_encode::key_frame::encode_key_frame` is a ONE-KEY-FRAME entry point:
/// no inter prediction, no reference management, no multi-frame state. So
/// animation is not "not wired yet at this seam", it is absent from the
/// encoder.
///
/// **Alpha is no longer on this list.** `encode_rgba8` / `encode_rgba16` now
/// dispatch to `encoder_aom`, which builds the Cs400 `auxl` alpha item beside
/// the colour item. It was blocked less by the item than by the upstream
/// sequence header pinning `color_range = 0` — an alpha plane is FULL range,
/// so it could not have been signalled correctly before `ColorDescription`
/// landed.
///
/// Depth is NOT on this list any more (2026-09-03): the colour 4:2:0 path
/// codes 8, 10 and 12 bits from both 8- and 16-bit input. What refuses a
/// depth now is `encoder_aom::aom_depth_error`, which names the one case that
/// is still 8-bit-only — the Cs400 grayscale path.
pub(crate) fn reject_aom_backend(config: &EncoderConfig, entry: &'static str) -> Result<()> {
    if config.backend == Av1Backend::Zenav1Aom {
        return Err(at!(Error::Encode(format!(
            "Av1Backend::Zenav1Aom does not support {entry}: it encodes ONE AV1 \
             KEY frame (RGB/RGBA → 4:4:4 or 4:2:0 at 8/10/12 bits, GBR identity, \
             and grayscale stills at 8/10/12 — no animation); \
             use Av1Backend::Zenravif"
        ))));
    }
    Ok(())
}

/// zenravif's lossless mode lives in its `imazen` feature: without
/// `encode-imazen` a lossless request would be coded lossy, so it is refused.
pub(crate) fn zenravif_lossless_error(config: &EncoderConfig) -> Option<&'static str> {
    (cfg!(not(feature = "encode-imazen"))
        && config.backend == Av1Backend::Zenravif
        && config.lossless)
        .then_some("zenravif lossless requires the `encode-imazen` cargo feature")
}

#[cfg(not(feature = "encode-ravif"))]
fn reject_missing_ravif() -> Result<EncodedImage> {
    Err(at!(Error::Unsupported(
        "Av1Backend::Zenravif requires the `encode-ravif` cargo feature"
    )))
}

#[cfg(not(feature = "encode-ravif"))]
fn reject_missing_ravif_animation() -> Result<EncodedAnimation> {
    Err(at!(Error::Unsupported(
        "Av1Backend::Zenravif requires the `encode-ravif` cargo feature"
    )))
}

#[cfg(feature = "encode-ravif")]
fn build_ravif_encoder<'a>(
    config: &'a EncoderConfig,
    stop: almost_enough::StopToken,
    input_is_16bit: bool,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<ravif::Encoder<'a>> {
    if let Some(reason) = zenravif_lossless_error(config) {
        return Err(at!(Error::Unsupported(reason)));
    }
    let mut enc = ravif::Encoder::new()
        .with_quality(config.quality)
        // `speed_effective`, not `speed`: lossless clamps into the
        // registry-era band (imazen/zenavif#8; see encode_plan.rs).
        .with_speed(config.speed_effective())
        .with_bit_depth(resolve_coded_bit_depth(config, input_is_16bit))
        .with_internal_color_model(match config.color_model {
            EncodeColorModel::YCbCr => ravif::ColorModel::YCbCr,
            EncodeColorModel::Rgb => ravif::ColorModel::RGB,
        })
        .with_chroma_subsampling(match config.chroma_subsampling {
            EncodeChromaSubsampling::Yuv444 => ravif::ChromaSubsampling::Yuv444,
            EncodeChromaSubsampling::Yuv420 => ravif::ChromaSubsampling::Yuv420,
            EncodeChromaSubsampling::Yuv422 => {
                return Err(at!(Error::Unsupported(
                    "Zenravif requires 4:2:0 or 4:4:4 chroma",
                )));
            }
        })
        .with_alpha_color_mode(match config.alpha_color_mode {
            EncodeAlphaMode::UnassociatedClean => ravif::AlphaColorMode::UnassociatedClean,
            EncodeAlphaMode::UnassociatedDirty => ravif::AlphaColorMode::UnassociatedDirty,
            EncodeAlphaMode::Premultiplied => ravif::AlphaColorMode::Premultiplied,
        })
        .with_num_threads(config.threads)
        // Always forwarded: zenravif's built-in default pins the alpha
        // quantizer to the quality-80 equivalent instead of following
        // the color quality (see `effective_alpha_quality`).
        .with_alpha_quality(effective_alpha_quality(config));
    if let Some(ref exif_data) = config.exif {
        enc = enc.with_exif(exif_data.as_slice());
    }
    if config.square_pixels {
        enc = enc.with_square_pixels();
    }
    if let Some(ref xmp_data) = config.xmp {
        enc = enc.with_xmp(xmp_data.clone());
    }
    if let Some(ref icc) = config.icc_profile {
        enc = enc.with_icc_profile(icc.clone());
    }
    if let Some(angle) = config.rotation {
        enc = enc.with_rotation(angle);
    }
    if let Some(axis) = config.mirror {
        enc = enc.with_mirror(axis);
    }
    if let Some((max_cll, max_fall)) = config.content_light_level {
        enc = enc.with_content_light(ravif::ContentLight {
            max_content_light_level: max_cll,
            max_frame_average_light_level: max_fall,
        });
    }
    if let Some(md) = config.mastering_display {
        enc = enc.with_mastering_display(ravif::MasteringDisplay {
            primaries: [
                ravif::ChromaticityPoint {
                    x: md.primaries[0].0,
                    y: md.primaries[0].1,
                },
                ravif::ChromaticityPoint {
                    x: md.primaries[1].0,
                    y: md.primaries[1].1,
                },
                ravif::ChromaticityPoint {
                    x: md.primaries[2].0,
                    y: md.primaries[2].1,
                },
            ],
            white_point: ravif::ChromaticityPoint {
                x: md.white_point.0,
                y: md.white_point.1,
            },
            max_luminance: md.max_luminance,
            min_luminance: md.min_luminance,
        });
    }
    if let Some(cp) = config.color_primaries {
        enc = enc.with_color_primaries(cicp_to_color_primaries(cp));
    }
    if let Some(tc) = config.transfer_characteristics {
        enc = enc.with_transfer_characteristics(cicp_to_transfer_characteristics(tc));
    }
    if let Some(pr) = config.pixel_range {
        enc = enc.with_pixel_range(match pr {
            EncodePixelRange::Full => ravif::PixelRange::Full,
            EncodePixelRange::Limited => ravif::PixelRange::Limited,
        });
    }
    if let Some(ref gm) = config.gain_map {
        let md = validated_gain_map(gm)?;
        enc = enc.with_gain_map(ravif::GainMapData {
            av1_data: gm.av1_data.clone(),
            width: gm.width,
            height: gm.height,
            bit_depth: gm.bit_depth,
            metadata: gm.metadata.clone(),
            alt_colr_cicp: config.gain_map_alt_colr,
            chroma_subsampling: (
                md.chroma_subsampling.horizontal,
                md.chroma_subsampling.vertical,
            ),
            monochrome: md.monochrome,
            alt_icc: config.gain_map_alt_icc.clone(),
        });
    }
    #[cfg(feature = "encode-imazen")]
    {
        // QM must be disabled for lossless (quantizer=0); zenravif/zenrav1e
        // handles all other quality levels (the q>=96 cliff was fixed
        // upstream in zenrav1e 0.1.4 — see imazen/zenrav1e#7).
        let qm = effective_qm(config);
        enc = enc
            .with_qm(qm)
            .with_vaq(config.enable_vaq, config.vaq_strength)
            .with_still_image_tuning(config.tune_still_image)
            .with_lossless(config.lossless);
        if let Some(b) = config.seg_boost {
            enc = enc.with_seg_boost(b);
        }
        enc = enc
            .with_cdef(config.override_cdef)
            .with_rdo_tx_decision(config.override_rdo_tx_decision)
            .with_sgr_full(config.override_sgr_full)
            .with_lru_on_skip(config.override_lru_on_skip)
            .with_segmentation_complex(config.override_segmentation_complex)
            .with_encode_bottomup(config.override_encode_bottomup);
        {
            // The deepest knobs live behind ravif's `__expert` feature
            // (which both two-pass features also enable, without exposing
            // zenavif's own `__expert` surface). Mirror EncoderConfig's
            // per-field overrides into ravif's InternalParams in one call.
            // Build via Default + field assignment because
            // `#[non_exhaustive]` prohibits struct literal construction
            // outside the defining crate.
            let mut params = ravif::expert::InternalParams::default();
            params.lrf = config.override_lrf;
            if let Some(budgets) = config.fast_tier_budgets {
                use crate::fast_heads::{PartitionBudget, TxBudget};
                use ravif::expert::FastTierTx;
                params.fast_tier_tx = match budgets.tx {
                    TxBudget::Largest => Some(FastTierTx::Largest),
                    TxBudget::Size1 => None,
                    TxBudget::Min => Some(FastTierTx::Min),
                };
                params.fast_tier_max32 = budgets.partition == PartitionBudget::Max32;
            }
            #[cfg(feature = "__expert")]
            {
                params.partition_range = config.override_partition_range;
                params.complex_prediction_modes = config.override_complex_prediction_modes;
                params.fast_deblock = config.override_fast_deblock;
            }
            // Closed-loop per-SB quantizer scale map (two-pass drivers).
            #[cfg(any(feature = "two-pass-butteraugli", feature = "two-pass-zensim"))]
            {
                params.sb_q_scale = config.sb_q_scale.clone();
            }
            enc = enc.with_internal_params(params);
        }
        if let Some(t) = config.trellis {
            enc = enc.with_trellis(t);
        }
        if let Some(pref) = config.palette_preference {
            use crate::palette_gate::PalettePreference;
            enc = enc.with_palette(match pref {
                PalettePreference::Auto => ravif::PaletteMode::Auto,
                PalettePreference::Always => ravif::PaletteMode::Always,
                PalettePreference::Off => ravif::PaletteMode::Off,
            });
        }
    }
    // Forward pulse (preferred, carries superblock progress + cancellation)
    // or stop token for per-superblock cooperative cancellation.
    if let Some(pulse) = pulse {
        enc = enc.with_pulse(pulse.clone());
    } else {
        enc = enc.with_stop(stop);
    }
    Ok(enc)
}

#[cfg(any(feature = "zenav1-aom-encode", feature = "encode-svt-only"))]
pub(crate) fn associated_color<P>(
    image: ImgRef<'_, Rgba<P>>,
    mode: EncodeAlphaMode,
    stop: &almost_enough::StopToken,
    scale: impl Fn(P, P) -> P,
) -> Result<Option<Vec<Rgba<P>>>>
where
    P: Copy,
{
    if mode != EncodeAlphaMode::Premultiplied {
        return Ok(None);
    }
    let size = image
        .width()
        .checked_mul(image.height())
        .ok_or_else(|| at!(Error::InvalidParameters("RGBA dimensions overflow".into())))?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(size)
        .map_err(|_| at!(Error::OutOfMemory))?;
    for row in image.rows() {
        stop.check().map_err(|e| at!(Error::from(e)))?;
        output.extend(
            row.iter()
                .map(|p| Rgba::new(scale(p.r, p.a), scale(p.g, p.a), scale(p.b, p.a), p.a)),
        );
    }
    Ok(Some(output))
}

#[cfg(any(feature = "zenav1-aom-encode", feature = "encode-svt-only"))]
pub(crate) fn associate_u8(c: u8, a: u8) -> u8 {
    ((u16::from(c) * u16::from(a) + 127) / 255) as u8
}

pub(crate) fn associate_u16(c: u16, a: u16) -> u16 {
    ((u32::from(c) * u32::from(a) + 32767) / 65535) as u16
}

/// Encode an 8-bit RGB image to AVIF.
///
/// This is the default encode path and carries an **automatic per-image
/// RD-vs-time monotonicity guarantee**: on structured content encoded at a
/// bundle speed (6/7/8), it transparently probes the reliable anchor tier and
/// keeps whichever result Pareto-dominates on (bytes, perceptual score), so a
/// *faster* speed can never silently beat the one you asked for. The guarantee
/// needs perceptual scoring (`target-quality`) + content analysis (`auto-tune`);
/// without those features, on photo-like content or non-bundle speeds (where an
/// inversion is impossible), or while the release gate is off, this is exactly a
/// single [encode_rgb8_once](https://github.com/imazen/zenavif/blob/3be52e05d7bba4ca615bee0a065985d609766be3/src/encoder.rs) — no decode, no score, no extra encode. See
/// `docs/MONOTONICITY_PROGRAM.md` "SELECTIVE probe".
///
/// # Arguments
///
/// * `img` - RGB8 image buffer
/// * `config` - Encoder configuration
/// * `stop` - Cancellation token (checked pre-encode, forwarded to ravif per-superblock)
pub fn encode_rgb8(
    img: ImgRef<'_, Rgb<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedImage> {
    encode_rgb8_with_pulse(img, config, stop, None)
}

pub(crate) fn encode_rgb8_with_pulse(
    img: ImgRef<'_, Rgb<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let config = &*crate::backend_router::resolve_still_backend(
        config,
        crate::backend_router::StillInput::Rgb8 {
            width: dim_u32(img.width()),
            height: dim_u32(img.height()),
        },
    );
    // The monotonicity probe's anchor tiers are calibrated for the
    // zenravif speed ladder; the zenav1-svt backend takes the plain
    // single-encode path (its own speed↔RD behavior is unmeasured here).
    if config.backend == Av1Backend::Zenav1Svt || config.backend == Av1Backend::Zenav1Aom {
        return encode_rgb8_once_with_pulse(img, config, stop, pulse);
    }
    #[cfg(all(feature = "target-quality", feature = "auto-tune"))]
    {
        crate::target_quality::encode_rgb8_auto_monotone_with_pulse(img, config, stop, pulse)
    }
    #[cfg(not(all(feature = "target-quality", feature = "auto-tune")))]
    {
        encode_rgb8_once_with_pulse(img, config, stop, pulse)
    }
}

/// Single-encode primitive with no monotonicity probe — the building block used
/// by [`encode_rgb8`], the target-quality search, and the two-pass path (each of
/// which must control its own repeated encodes without nesting the probe).
#[allow(dead_code)]
pub(crate) fn encode_rgb8_once(
    img: ImgRef<'_, Rgb<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedImage> {
    encode_rgb8_once_with_pulse(img, config, stop, None)
}

pub(crate) fn encode_rgb8_once_with_pulse(
    img: ImgRef<'_, Rgb<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let config = &*crate::backend_router::resolve_still_backend(
        config,
        crate::backend_router::StillInput::Rgb8 {
            width: dim_u32(img.width()),
            height: dim_u32(img.height()),
        },
    );
    crate::backend_router::validate_adapter_controls(
        config,
        crate::backend_router::StillInput::Rgb8 {
            width: u32::try_from(img.width())
                .map_err(|_| at!(Error::InvalidParameters("width exceeds u32".into())))?,
            height: u32::try_from(img.height())
                .map_err(|_| at!(Error::InvalidParameters("height exceeds u32".into())))?,
        },
    )
    .map_err(|e| at!(Error::InvalidParameters(e)))?;
    stop.check().map_err(|e| at!(Error::from(e)))?;

    // Backend dispatch: the zenav1-svt backend covers exactly this entry
    // point (8-bit RGB → 4:2:0 still). It must never be served silently
    // by zenravif — the backend field is a contract, not a hint.
    if config.backend == Av1Backend::Zenav1Svt {
        #[cfg(feature = "encode-svt-only")]
        {
            return crate::encoder_svt_rs::encode_rgb8_svt_rs_with_pulse(img, config, stop, pulse);
        }
        #[cfg(not(feature = "encode-svt-only"))]
        {
            return Err(at!(Error::Unsupported(
                "Av1Backend::Zenav1Svt requires the `zenav1-svt` cargo feature"
            )));
        }
    }
    // Same contract for the zenav1-aom backend: RGB → 4:2:0 still (8, 10 or
    // 12 bits) is exactly the slice it implements (`src/encoder_aom.rs`).
    if config.backend == Av1Backend::Zenav1Aom {
        #[cfg(feature = "zenav1-aom-encode")]
        {
            return crate::encoder_aom::encode_rgb8_aom_with_pulse(img, config, stop, pulse);
        }
        #[cfg(not(feature = "zenav1-aom-encode"))]
        {
            return Err(at!(Error::Unsupported(
                "Av1Backend::Zenav1Aom requires the `zenav1-aom-encode` cargo feature"
            )));
        }
    }

    #[cfg(feature = "encode-ravif")]
    {
        let enc = build_ravif_encoder(config, stop, false, pulse)?;
        let result = enc
            .encode_rgb(img)
            .map_err_at(error_from_ravif)
            .at_crate(crate::at_crate_info())?;
        Ok(EncodedImage {
            avif_file: result.avif_file,
            color_byte_size: result.color_byte_size,
            alpha_byte_size: result.alpha_byte_size,
        })
    }
    #[cfg(not(feature = "encode-ravif"))]
    {
        let _ = (img, config, stop, pulse);
        reject_missing_ravif()
    }
}

/// Encode an 8-bit grayscale image to AVIF as true monochrome AV1 (Cs400).
///
/// The bitstream codes only a luma plane — no chroma planes exist and the
/// chroma RDO is skipped entirely, which measures 2–3× faster than the
/// gray→RGB expansion path at output-byte parity (imazen/zenavif#6,
/// `benchmarks/mono_encode_ab_2026-06-11.txt`). The container carries
/// spec-correct mono `av1C`/`pixi` properties.
///
/// `img` holds one `u8` luma sample per pixel (sRGB transfer). The
/// configured chroma subsampling is irrelevant (there is no chroma);
/// bit depth, quality, and speed apply as for color.
#[cfg(feature = "encode-mono")]
pub fn encode_gray8(
    img: ImgRef<'_, u8>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedImage> {
    encode_gray8_with_pulse(img, config, stop, None)
}

#[cfg(feature = "encode-mono")]
pub(crate) fn encode_gray8_with_pulse(
    img: ImgRef<'_, u8>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let config = &*crate::backend_router::resolve_still_backend(
        config,
        crate::backend_router::StillInput::Gray8 {
            width: dim_u32(img.width()),
            height: dim_u32(img.height()),
        },
    );
    stop.check().map_err(|e| at!(Error::from(e)))?;
    config
        .validate_still_input(crate::backend_router::StillInput::Gray8 {
            width: u32::try_from(img.width())
                .map_err(|_| at!(Error::InvalidParameters("width exceeds u32".into())))?,
            height: u32::try_from(img.height())
                .map_err(|_| at!(Error::InvalidParameters("height exceeds u32".into())))?,
        })
        .map_err(|e| at!(Error::InvalidParameters(e.to_string())))?;
    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        return crate::encoder_svt_rs::encode_gray8_svt_rs_with_pulse(img, config, stop, pulse);
    }
    #[cfg(feature = "zenav1-aom-encode")]
    if config.backend == Av1Backend::Zenav1Aom {
        return crate::encoder_aom::encode_gray8_aom_with_pulse(img, config, stop, pulse);
    }
    // Without the feature the fall-through below would reach
    // `reject_aom_backend`, whose message says the backend "does not support
    // encode_gray8" while listing "8-bit grayscale stills" as in scope — a
    // self-contradiction, and it never names the switch. gray8 IS in the aom
    // seam's scope; what is missing in this build is the feature, so name it
    // (the exact message the rgb8 dispatch uses).
    #[cfg(not(feature = "zenav1-aom-encode"))]
    if config.backend == Av1Backend::Zenav1Aom {
        return Err(at!(Error::Unsupported(
            "Av1Backend::Zenav1Aom requires the `zenav1-aom-encode` cargo feature"
        )));
    }
    reject_svt_rs_backend(config, "encode_gray8")?;

    #[cfg(feature = "encode-ravif")]
    {
        let enc = build_ravif_encoder(config, stop, false, pulse)?;
        let result = enc
            .encode_gray8(img)
            .map_err_at(error_from_ravif)
            .at_crate(crate::at_crate_info())?;
        Ok(EncodedImage {
            avif_file: result.avif_file,
            color_byte_size: result.color_byte_size,
            alpha_byte_size: result.alpha_byte_size,
        })
    }
    #[cfg(not(feature = "encode-ravif"))]
    {
        let _ = (img, config, stop, pulse);
        reject_missing_ravif()
    }
}

/// Encode 16-bit grayscale samples as a monochrome AVIF.
#[cfg(feature = "encode-mono")]
pub fn encode_gray16(
    img: ImgRef<'_, u16>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedImage> {
    encode_gray16_with_pulse(img, config, stop, None)
}

#[cfg(feature = "encode-mono")]
pub(crate) fn encode_gray16_with_pulse(
    img: ImgRef<'_, u16>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let (width, height) = (img.width(), img.height());
    let input = crate::backend_router::StillInput::Gray16 {
        width: dim_u32(width),
        height: dim_u32(height),
    };
    let config = &*crate::backend_router::resolve_still_backend(config, input);
    config
        .validate_still_input(input)
        .map_err(|e| at!(Error::InvalidParameters(e.to_string())))?;
    stop.check().map_err(|e| at!(Error::from(e)))?;
    let depth = config.coded_bit_depth_bits(true);
    #[cfg_attr(not(feature = "zenav1-aom-encode"), allow(unused_mut))]
    let mut full = config.pixel_range != Some(EncodePixelRange::Limited);
    #[cfg(feature = "zenav1-aom-encode")]
    if config.backend == Av1Backend::Zenav1Aom {
        full = crate::encoder_aom::wants_full_range(config);
    }
    let map = |value| {
        if full {
            crate::convert::scale_from_u16(value, depth)
        } else {
            let shift = depth - 8;
            (16 << shift) + ((u32::from(value) * (219 << shift) + 32767) / 65535) as u16
        }
    };
    let mut codes = crate::alloc_util::vec_with_capacity(
        crate::alloc_util::AllocPref::Fallible,
        true,
        width
            .checked_mul(height)
            .ok_or_else(|| at!(Error::InvalidParameters("luma dimensions overflow".into())))?,
    )?;
    for row in img.rows() {
        stop.check().map_err(|e| at!(Error::from(e)))?;
        codes.extend(row.iter().copied().map(map));
    }
    match config.backend {
        #[cfg(feature = "zenav1-aom-encode")]
        Av1Backend::Zenav1Aom => crate::encoder_aom::encode_gray_codes(
            &codes, width, height, depth, config, &stop, pulse,
        ),
        #[cfg(feature = "encode-svt-only")]
        Av1Backend::Zenav1Svt => crate::encoder_svt_rs::encode_gray_codes(
            &codes, width, height, depth, config, &stop, pulse,
        ),
        #[cfg(feature = "encode-ravif")]
        _ => {
            let result = build_ravif_encoder(config, stop, true, pulse)?
                .encode_gray_codes(width, height, codes.into_iter())
                .map_err_at(error_from_ravif)
                .at_crate(crate::at_crate_info())?;
            Ok(EncodedImage {
                avif_file: result.avif_file,
                color_byte_size: result.color_byte_size,
                alpha_byte_size: result.alpha_byte_size,
            })
        }
        #[cfg(not(feature = "encode-ravif"))]
        _ => {
            let _ = (codes, width, height, depth, config, stop, pulse);
            reject_missing_ravif()
        }
    }
}

/// Encode an 8-bit RGBA image to AVIF.
///
/// Like [`encode_rgb8`], this default path carries the automatic RD-vs-time
/// monotonicity guarantee (selective probe on structured content; `patch_fraction`
/// is taken over the color channels). Inert (a single [encode_rgba8_once](https://github.com/imazen/zenavif/blob/3be52e05d7bba4ca615bee0a065985d609766be3/src/encoder.rs))
/// without `target-quality` + `auto-tune`, on photo-like content, on non-bundle
/// speeds, or while the release gate is off.
///
/// # Arguments
///
/// * `img` - RGBA8 image buffer
/// * `config` - Encoder configuration
/// * `stop` - Cancellation token (checked pre-encode, forwarded to ravif per-superblock)
pub fn encode_rgba8(
    img: ImgRef<'_, Rgba<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedImage> {
    encode_rgba8_with_pulse(img, config, stop, None)
}

pub(crate) fn encode_rgba8_with_pulse(
    img: ImgRef<'_, Rgba<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let config = &*crate::backend_router::resolve_still_backend(
        config,
        crate::backend_router::StillInput::Rgba8 {
            width: dim_u32(img.width()),
            height: dim_u32(img.height()),
        },
    );
    // Skip the Zenravif monotonicity probe for SVT and AOM: `encode_rgba8_once`
    // dispatches them directly (matching `encode_rgb8_with_pulse`).
    if config.backend == Av1Backend::Zenav1Svt || config.backend == Av1Backend::Zenav1Aom {
        return encode_rgba8_once_with_pulse(img, config, stop, pulse);
    }
    #[cfg(all(feature = "target-quality", feature = "auto-tune"))]
    {
        crate::target_quality::encode_rgba8_auto_monotone_with_pulse(img, config, stop, pulse)
    }
    #[cfg(not(all(feature = "target-quality", feature = "auto-tune")))]
    {
        encode_rgba8_once_with_pulse(img, config, stop, pulse)
    }
}

/// Single-encode RGBA8 primitive (no monotonicity probe) — see [encode_rgb8_once](https://github.com/imazen/zenavif/blob/3be52e05d7bba4ca615bee0a065985d609766be3/src/encoder.rs).
#[allow(dead_code)]
pub(crate) fn encode_rgba8_once(
    img: ImgRef<'_, Rgba<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedImage> {
    encode_rgba8_once_with_pulse(img, config, stop, None)
}

pub(crate) fn encode_rgba8_once_with_pulse(
    img: ImgRef<'_, Rgba<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let config = &*crate::backend_router::resolve_still_backend(
        config,
        crate::backend_router::StillInput::Rgba8 {
            width: dim_u32(img.width()),
            height: dim_u32(img.height()),
        },
    );
    crate::backend_router::validate_adapter_controls(
        config,
        crate::backend_router::StillInput::Rgba8 {
            width: u32::try_from(img.width())
                .map_err(|_| at!(Error::InvalidParameters("width exceeds u32".into())))?,
            height: u32::try_from(img.height())
                .map_err(|_| at!(Error::InvalidParameters("height exceeds u32".into())))?,
        },
    )
    .map_err(|e| at!(Error::InvalidParameters(e)))?;
    stop.check().map_err(|e| at!(Error::from(e)))?;
    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        return crate::encoder_svt_rs::encode_rgba8_svt_rs_with_pulse(img, config, stop, pulse);
    }
    // Alpha is wired for the aom backend as of the Cs400 auxiliary-item
    // landing: a colour item plus a full-range monochrome alpha item. It used
    // to fall through to `reject_aom_backend`.
    #[cfg(feature = "zenav1-aom-encode")]
    if config.backend == Av1Backend::Zenav1Aom {
        return crate::encoder_aom::encode_rgba8_aom_with_pulse(img, config, stop, pulse);
    }
    #[cfg(not(feature = "zenav1-aom-encode"))]
    if config.backend == Av1Backend::Zenav1Aom {
        return Err(at!(Error::Unsupported(
            "Av1Backend::Zenav1Aom requires the `zenav1-aom-encode` cargo feature"
        )));
    }
    reject_svt_rs_backend(config, "encode_rgba8")?;
    #[cfg(feature = "encode-ravif")]
    {
        let enc = build_ravif_encoder(config, stop, false, pulse)?;
        let result = enc
            .encode_rgba(img)
            .map_err_at(error_from_ravif)
            .at_crate(crate::at_crate_info())?;
        Ok(EncodedImage {
            avif_file: result.avif_file,
            color_byte_size: result.color_byte_size,
            alpha_byte_size: result.alpha_byte_size,
        })
    }
    #[cfg(not(feature = "encode-ravif"))]
    {
        let _ = (img, config, stop, pulse);
        reject_missing_ravif()
    }
}

#[cfg(feature = "encode-ravif")]
fn ravif_rgb16_color(
    config: &EncoderConfig,
    depth: u8,
) -> (
    ravif::PixelRange,
    ravif::MatrixCoefficients,
    impl Fn(Rgb<u16>) -> [u16; 3],
) {
    let limited = config.pixel_range == Some(EncodePixelRange::Limited);
    let (range, matrix) = if limited {
        (ravif::PixelRange::Limited, ravif::MatrixCoefficients::BT601)
    } else {
        (ravif::PixelRange::Full, ravif::MatrixCoefficients::Identity)
    };
    let yuv = crate::yuv_convert::rgb16_to_limited_yuv(depth);
    let convert = move |p: Rgb<u16>| {
        if limited {
            yuv(p)
        } else {
            [p.g, p.b, p.r].map(|v| crate::convert::scale_from_u16(v, depth))
        }
    };
    (range, matrix, convert)
}

/// Encode a 16-bit RGB image to AVIF (10-bit AV1 by default)
///
/// Input values should be in full u16 range (0–65535), in the image's native
/// transfer function (typically sRGB gamma).
///
/// The coded depth follows [`EncoderConfig::bit_depth`]: [`EncodeBitDepth::Auto`]
/// (the default) and [`EncodeBitDepth::Ten`] code 10 bits, while
/// [`EncodeBitDepth::Eight`] narrows to an 8-bit stream. Narrowing uses the
/// crate's `scale_from_u16` rule, the exact inverse of LSB replication, so
/// 8-bit content that was promoted to 16 bits round-trips to the same bytes.
///
/// The coding matrix depends on the backend: [`Av1Backend::Zenravif`] codes
/// 16-bit input as identity (GBR, matrix 0) planes, while
/// [`Av1Backend::Zenav1Svt`] and [`Av1Backend::Zenav1Aom`] convert to YCbCr.
/// Select the backend explicitly when the matrix matters (see
/// [`EncoderConfig::backend`]).
///
/// # Arguments
///
/// * `img` - RGB16 image buffer (0–65535)
/// * `config` - Encoder configuration
/// * `stop` - Cancellation token (checked pre-encode, forwarded to ravif per-superblock)
pub fn encode_rgb16(
    img: ImgRef<'_, Rgb<u16>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedImage> {
    encode_rgb16_with_pulse(img, config, stop, None)
}

pub(crate) fn encode_rgb16_with_pulse(
    img: ImgRef<'_, Rgb<u16>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let config = &*crate::backend_router::resolve_still_backend(
        config,
        crate::backend_router::StillInput::Rgb16 {
            width: dim_u32(img.width()),
            height: dim_u32(img.height()),
        },
    );
    crate::backend_router::validate_adapter_controls(
        config,
        crate::backend_router::StillInput::Rgb16 {
            width: u32::try_from(img.width())
                .map_err(|_| at!(Error::InvalidParameters("width exceeds u32".into())))?,
            height: u32::try_from(img.height())
                .map_err(|_| at!(Error::InvalidParameters("height exceeds u32".into())))?,
        },
    )
    .map_err(|e| at!(Error::InvalidParameters(e)))?;
    stop.check().map_err(|e| at!(Error::from(e)))?;
    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        return crate::encoder_svt_rs::encode_rgb16_svt_rs_with_pulse(img, config, stop, pulse);
    }
    // The zenav1-aom seam converts 16-bit RGB to YCbCr 4:2:0 at 8, 10 or 12
    // bits (`EncodeBitDepth::Twelve` is what reaches profile 2). Same
    // shape as the zenav1-svt 16-bit path, NOT zenravif's identity-GBR 4:4:4.
    // The feature-off arm names the missing FEATURE; falling through to
    // `reject_aom_backend` would say "does not support encode_rgb16", which
    // stopped being true on 2026-09-03.
    if config.backend == Av1Backend::Zenav1Aom {
        #[cfg(feature = "zenav1-aom-encode")]
        {
            return crate::encoder_aom::encode_rgb16_aom_with_pulse(img, config, stop, pulse);
        }
        #[cfg(not(feature = "zenav1-aom-encode"))]
        {
            return Err(at!(Error::Unsupported(
                "Av1Backend::Zenav1Aom requires the `zenav1-aom-encode` cargo feature"
            )));
        }
    }
    reject_svt_rs_backend(config, "encode_rgb16")?;
    #[cfg(feature = "encode-ravif")]
    {
        let enc = build_ravif_encoder(config, stop, true, pulse)?;
        let width = img.width();
        let height = img.height();
        let depth = config.coded_bit_depth_bits(true);
        let (pixel_range, matrix, convert) = ravif_rgb16_color(config, depth);
        let result = match resolve_coded_bit_depth(config, true) {
            ravif::BitDepth::Eight => {
                let pixels: Vec<[u8; 3]> = img
                    .pixels()
                    .map(|p| convert(p).map(|code| code as u8))
                    .collect();
                enc.encode_raw_planes_8_bit(
                    width,
                    height,
                    pixels,
                    None::<std::iter::Empty<u8>>,
                    pixel_range,
                    matrix,
                )
            }
            _ => {
                let pixels: Vec<[u16; 3]> = img.pixels().map(convert).collect();
                if depth == 12 {
                    enc.encode_raw_planes_12_bit(
                        width,
                        height,
                        pixels,
                        None::<std::iter::Empty<u16>>,
                        pixel_range,
                        matrix,
                    )
                } else {
                    enc.encode_raw_planes_10_bit(
                        width,
                        height,
                        pixels,
                        None::<std::iter::Empty<u16>>,
                        pixel_range,
                        matrix,
                    )
                }
            }
        }
        .map_err_at(error_from_ravif)
        .at_crate(crate::at_crate_info())?;
        Ok(EncodedImage {
            avif_file: result.avif_file,
            color_byte_size: result.color_byte_size,
            alpha_byte_size: result.alpha_byte_size,
        })
    }
    #[cfg(not(feature = "encode-ravif"))]
    {
        let _ = (img, config, stop, pulse);
        reject_missing_ravif()
    }
}

/// Encode a 16-bit RGBA image to AVIF (10-bit AV1 by default)
///
/// Input values should be in full u16 range (0–65535), in the image's native
/// transfer function (typically sRGB gamma).
///
/// The coded depth follows [`EncoderConfig::bit_depth`] exactly as in
/// [`encode_rgb16`]; colour and alpha are narrowed together.
///
/// # Arguments
///
/// * `img` - RGBA16 image buffer (0–65535)
/// * `config` - Encoder configuration
/// * `stop` - Cancellation token (checked pre-encode, forwarded to ravif per-superblock)
pub fn encode_rgba16(
    img: ImgRef<'_, Rgba<u16>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedImage> {
    encode_rgba16_with_pulse(img, config, stop, None)
}

pub(crate) fn encode_rgba16_with_pulse(
    img: ImgRef<'_, Rgba<u16>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let config = &*crate::backend_router::resolve_still_backend(
        config,
        crate::backend_router::StillInput::Rgba16 {
            width: dim_u32(img.width()),
            height: dim_u32(img.height()),
        },
    );
    crate::backend_router::validate_adapter_controls(
        config,
        crate::backend_router::StillInput::Rgba16 {
            width: u32::try_from(img.width())
                .map_err(|_| at!(Error::InvalidParameters("width exceeds u32".into())))?,
            height: u32::try_from(img.height())
                .map_err(|_| at!(Error::InvalidParameters("height exceeds u32".into())))?,
        },
    )
    .map_err(|e| at!(Error::InvalidParameters(e)))?;
    stop.check().map_err(|e| at!(Error::from(e)))?;
    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        return crate::encoder_svt_rs::encode_rgba16_svt_rs_with_pulse(img, config, stop, pulse);
    }
    // Alpha is wired for the aom backend as of the Cs400 auxiliary-item
    // landing: a colour item plus a full-range monochrome alpha item. It used
    // to fall through to `reject_aom_backend`.
    #[cfg(feature = "zenav1-aom-encode")]
    if config.backend == Av1Backend::Zenav1Aom {
        return crate::encoder_aom::encode_rgba16_aom_with_pulse(img, config, stop, pulse);
    }
    #[cfg(not(feature = "zenav1-aom-encode"))]
    if config.backend == Av1Backend::Zenav1Aom {
        return Err(at!(Error::Unsupported(
            "Av1Backend::Zenav1Aom requires the `zenav1-aom-encode` cargo feature"
        )));
    }
    reject_svt_rs_backend(config, "encode_rgba16")?;
    #[cfg(feature = "encode-ravif")]
    {
        let enc = build_ravif_encoder(config, stop, true, pulse)?;
        let width = img.width();
        let height = img.height();
        let color = |v: u16, a: u16| {
            if config.alpha_color_mode == EncodeAlphaMode::Premultiplied {
                associate_u16(v, a)
            } else {
                v
            }
        };
        let prepare = |p: Rgba<u16>| Rgb::new(color(p.r, p.a), color(p.g, p.a), color(p.b, p.a));
        let depth = config.coded_bit_depth_bits(true);
        let (pixel_range, matrix, convert) = ravif_rgb16_color(config, depth);
        let result = match resolve_coded_bit_depth(config, true) {
            ravif::BitDepth::Eight => {
                let pixels: Vec<[u8; 3]> = img
                    .pixels()
                    .map(|p| convert(prepare(p)).map(|code| code as u8))
                    .collect();
                let alpha: Vec<u8> = img
                    .pixels()
                    .map(|p| crate::convert::narrow_to_u8(p.a))
                    .collect();
                enc.encode_raw_planes_8_bit(width, height, pixels, Some(alpha), pixel_range, matrix)
            }
            _ => {
                let pixels: Vec<[u16; 3]> = img.pixels().map(|p| convert(prepare(p))).collect();
                let alpha: Vec<u16> = img
                    .pixels()
                    .map(|p| crate::convert::scale_from_u16(p.a, depth))
                    .collect();
                if depth == 12 {
                    enc.encode_raw_planes_12_bit(
                        width,
                        height,
                        pixels,
                        Some(alpha),
                        pixel_range,
                        matrix,
                    )
                } else {
                    enc.encode_raw_planes_10_bit(
                        width,
                        height,
                        pixels,
                        Some(alpha),
                        pixel_range,
                        matrix,
                    )
                }
            }
        }
        .map_err_at(error_from_ravif)
        .at_crate(crate::at_crate_info())?;
        Ok(EncodedImage {
            avif_file: result.avif_file,
            color_byte_size: result.color_byte_size,
            alpha_byte_size: result.alpha_byte_size,
        })
    }
    #[cfg(not(feature = "encode-ravif"))]
    {
        let _ = (img, config, stop, pulse);
        reject_missing_ravif()
    }
}

/// A single frame in an animated AVIF sequence
#[derive(Clone)]
pub struct AnimationFrame {
    /// Frame pixel data (RGB8)
    pub pixels: ImgVec<RGB8>,
    /// Duration of this frame in milliseconds
    pub duration_ms: u32,
}

/// A single frame with alpha in an animated AVIF sequence
#[derive(Clone)]
pub struct AnimationFrameRgba {
    /// Frame pixel data (RGBA8)
    pub pixels: ImgVec<RGBA8>,
    /// Duration of this frame in milliseconds
    pub duration_ms: u32,
}

/// An animation frame whose duration is expressed in caller-selected ticks.
#[derive(Clone)]
pub struct TimedAnimationFrame<P: Copy> {
    /// Owned pixel rows, with optional stride padding.
    pub pixels: ImgVec<P>,
    /// Positive duration in the timescale passed to a timed encoding function.
    pub duration_ticks: u32,
}

pub(crate) trait AnimationInput<P: Copy> {
    fn pixels(&self) -> ImgRef<'_, P>;
    fn duration_ticks(&self) -> u32;
}

impl<P: Copy> AnimationInput<P> for TimedAnimationFrame<P> {
    fn pixels(&self) -> ImgRef<'_, P> {
        self.pixels.as_ref()
    }
    fn duration_ticks(&self) -> u32 {
        self.duration_ticks
    }
}

/// Result of animated AVIF encoding
#[non_exhaustive]
#[derive(Clone)]
pub struct EncodedAnimation {
    /// Complete AVIF file bytes
    pub avif_file: Vec<u8>,
    /// Number of frames encoded
    pub frame_count: usize,
    /// Total duration in milliseconds, rounded down for fractional milliseconds.
    pub total_duration_ms: u64,
    /// Exact total duration in `timescale` ticks.
    pub total_duration_ticks: u64,
    /// Number of timing ticks per second.
    pub timescale: u32,
}

// Keep animation input conversion independent of coding depth. Upstream's
// four animation entry points choose a fixed depth from their input type.
// Fallible staging uses logical pixels, so stride padding cannot become pixels.
#[cfg(feature = "encode-ravif")]
fn map_animation_pixels<S: Copy, D>(
    image: ImgRef<'_, S>,
    stop: &almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    convert: impl Fn(S) -> D,
) -> Result<ImgVec<D>> {
    stop.check().map_err(|e| at!(Error::from(e)))?;
    if let Some(stop) = call_stop {
        stop.check().map_err(|e| at!(Error::from(e)))?;
    }
    let count = image
        .width()
        .checked_mul(image.height())
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(count)
        .map_err(|_| at!(Error::OutOfMemory))?;
    for (index, pixel) in image.pixels().enumerate() {
        if index & 1023 == 0 {
            stop.check().map_err(|e| at!(Error::from(e)))?;
            if let Some(stop) = call_stop {
                stop.check().map_err(|e| at!(Error::from(e)))?;
            }
        }
        pixels.push(convert(pixel));
    }
    Ok(ImgVec::new(pixels, image.width(), image.height()))
}

#[cfg(feature = "encode-ravif")]
fn map_animation_frames<S, D>(frames: &[S], convert: impl Fn(&S) -> Result<D>) -> Result<Vec<D>> {
    let mut result = Vec::new();
    result
        .try_reserve_exact(frames.len())
        .map_err(|_| at!(Error::OutOfMemory))?;
    for frame in frames {
        result.push(convert(frame)?);
    }
    Ok(result)
}

/// Encode a sequence of RGB8 frames into an animated AVIF
///
/// All frames must have the same dimensions. Each frame has its own
/// duration in milliseconds. Explicit 8/10-bit output depth is honored
/// independently of input storage; Auto selects 8 bits for this entry point.
///
/// # Arguments
///
/// * `frames` - Sequence of RGB8 frames with durations
/// * `config` - Encoder configuration (quality, speed, etc.)
pub fn encode_animation_rgb8(
    frames: &[AnimationFrame],
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedAnimation> {
    encode_animation_rgb8_inner(frames, 1000, config, stop, None, None)
}

/// Encode RGB8 animation with exact tick durations and ticks per second.
/// Pixel depth conversion and alpha handling match the millisecond API.
pub fn encode_animation_rgb8_timed(
    frames: &[TimedAnimationFrame<RGB8>],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedAnimation> {
    encode_animation_rgb8_inner(frames, timescale, config, stop, None, None)
}

pub(crate) fn encode_animation_rgb8_timed_with_pulse(
    frames: &[TimedAnimationFrame<RGB8>],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedAnimation> {
    encode_animation_rgb8_inner(frames, timescale, config, stop, call_stop, pulse)
}

impl AnimationInput<RGB8> for AnimationFrame {
    fn pixels(&self) -> ImgRef<'_, RGB8> {
        self.pixels.as_ref()
    }
    fn duration_ticks(&self) -> u32 {
        self.duration_ms
    }
}

fn encode_animation_rgb8_inner<F: AnimationInput<RGB8>>(
    frames: &[F],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedAnimation> {
    let config = &*crate::backend_router::resolve_animation_backend(
        config,
        frames
            .first()
            .map(|f| crate::backend_router::AnimationShape {
                width: dim_u32(f.pixels().width()),
                height: dim_u32(f.pixels().height()),
                input_is_16bit: false,
                input_has_alpha: false,
            }),
    );
    stop.check().map_err(|e| at!(Error::from(e)))?;
    if let Some(stop) = call_stop {
        stop.check().map_err(|e| at!(Error::from(e)))?;
    }
    if timescale == 0 {
        return Err(at!(Error::Encode(
            "animation timescale must be positive".into()
        )));
    }
    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        let result = crate::encoder_svt_rs::encode_animation_rgb8_with_pulse(
            frames, timescale, config, stop, call_stop, pulse,
        )?;
        if let Some(stop) = call_stop {
            stop.check().map_err(|e| at!(Error::from(e)))?;
        }
        return Ok(result);
    }
    reject_svt_rs_backend(config, "animation encoding")?;
    #[cfg(not(feature = "encode-ravif"))]
    {
        let _ = (frames, timescale, config, stop, call_stop, pulse);
        reject_missing_ravif_animation()
    }
    #[cfg(feature = "encode-ravif")]
    {
        crate::backend_router::reject_foreign_native_controls(config)
            .and_then(|()| crate::backend_router::check_zenravif_animation_controls(config))
            .map_err(|e| at!(Error::InvalidParameters(e.into())))?;
        if config.coded_bit_depth_bits(false) > 8 {
            let converted = map_animation_frames(frames, |f| {
                Ok(TimedAnimationFrame {
                    pixels: map_animation_pixels(f.pixels(), &stop, call_stop, |p| RGB16 {
                        r: u16::from(p.r) * 257,
                        g: u16::from(p.g) * 257,
                        b: u16::from(p.b) * 257,
                    })?,
                    duration_ticks: f.duration_ticks(),
                })
            })?;
            return encode_animation_rgb16_inner(
                &converted, timescale, config, stop, call_stop, pulse,
            );
        }
        let enc = build_ravif_encoder(config, stop, false, pulse)?;
        let enc = match call_stop {
            Some(stop) => enc.with_animation_stop_ref(stop),
            None => enc,
        };

        let ravif_frames: Vec<ravif::TimedAnimFrame<'_, _>> = frames
            .iter()
            .map(|f| ravif::TimedAnimFrame {
                pixels: f.pixels(),
                duration_ticks: f.duration_ticks(),
            })
            .collect();

        let result = enc
            .encode_animation_rgb_timed(&ravif_frames, timescale)
            .map_err_at(error_from_ravif)
            .at_crate(crate::at_crate_info())?;

        Ok(EncodedAnimation {
            avif_file: result.avif_file,
            frame_count: result.frame_count,
            total_duration_ms: result.total_duration_ms,
            total_duration_ticks: result.total_duration_ticks,
            timescale: result.timescale,
        })
    }
}

/// Encode a sequence of RGBA8 frames into an animated AVIF
///
/// All frames must have the same dimensions. If any frame has
/// non-opaque alpha, an alpha track is included automatically.
///
/// # Arguments
///
/// * `frames` - Sequence of RGBA8 frames with durations
/// * `config` - Encoder configuration (quality, speed, etc.)
/// * `stop` - Cancellation token (checked before encoding starts)
pub fn encode_animation_rgba8(
    frames: &[AnimationFrameRgba],
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedAnimation> {
    encode_animation_rgba8_inner(frames, 1000, config, stop, None, None)
}

/// Encode RGBA8 animation with exact tick durations and ticks per second.
/// Pixel depth conversion and alpha handling match the millisecond API.
pub fn encode_animation_rgba8_timed(
    frames: &[TimedAnimationFrame<RGBA8>],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedAnimation> {
    encode_animation_rgba8_inner(frames, timescale, config, stop, None, None)
}

pub(crate) fn encode_animation_rgba8_timed_with_pulse(
    frames: &[TimedAnimationFrame<RGBA8>],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedAnimation> {
    encode_animation_rgba8_inner(frames, timescale, config, stop, call_stop, pulse)
}

impl AnimationInput<RGBA8> for AnimationFrameRgba {
    fn pixels(&self) -> ImgRef<'_, RGBA8> {
        self.pixels.as_ref()
    }
    fn duration_ticks(&self) -> u32 {
        self.duration_ms
    }
}

fn encode_animation_rgba8_inner<F: AnimationInput<RGBA8>>(
    frames: &[F],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedAnimation> {
    let config = &*crate::backend_router::resolve_animation_backend(
        config,
        frames
            .first()
            .map(|f| crate::backend_router::AnimationShape {
                width: dim_u32(f.pixels().width()),
                height: dim_u32(f.pixels().height()),
                input_is_16bit: false,
                input_has_alpha: true,
            }),
    );
    stop.check().map_err(|e| at!(Error::from(e)))?;
    if let Some(stop) = call_stop {
        stop.check().map_err(|e| at!(Error::from(e)))?;
    }
    if timescale == 0 {
        return Err(at!(Error::Encode(
            "animation timescale must be positive".into()
        )));
    }
    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        let result = crate::encoder_svt_rs::encode_animation_rgba8_with_pulse(
            frames, timescale, config, stop, call_stop, pulse,
        )?;
        if let Some(stop) = call_stop {
            stop.check().map_err(|e| at!(Error::from(e)))?;
        }
        return Ok(result);
    }
    reject_svt_rs_backend(config, "animation encoding")?;
    #[cfg(not(feature = "encode-ravif"))]
    {
        let _ = (frames, timescale, config, stop, call_stop, pulse);
        reject_missing_ravif_animation()
    }
    #[cfg(feature = "encode-ravif")]
    {
        crate::backend_router::reject_foreign_native_controls(config)
            .and_then(|()| crate::backend_router::check_zenravif_animation_controls(config))
            .map_err(|e| at!(Error::InvalidParameters(e.into())))?;
        if config.coded_bit_depth_bits(false) > 8 {
            let converted = map_animation_frames(frames, |f| {
                Ok(TimedAnimationFrame {
                    pixels: map_animation_pixels(f.pixels(), &stop, call_stop, |p| RGBA16 {
                        r: u16::from(p.r) * 257,
                        g: u16::from(p.g) * 257,
                        b: u16::from(p.b) * 257,
                        a: u16::from(p.a) * 257,
                    })?,
                    duration_ticks: f.duration_ticks(),
                })
            })?;
            return encode_animation_rgba16_inner(
                &converted, timescale, config, stop, call_stop, pulse,
            );
        }
        let enc = build_ravif_encoder(config, stop, false, pulse)?;
        let enc = match call_stop {
            Some(stop) => enc.with_animation_stop_ref(stop),
            None => enc,
        };

        let ravif_frames: Vec<ravif::TimedAnimFrame<'_, _>> = frames
            .iter()
            .map(|f| ravif::TimedAnimFrame {
                pixels: f.pixels(),
                duration_ticks: f.duration_ticks(),
            })
            .collect();

        let result = enc
            .encode_animation_rgba_timed(&ravif_frames, timescale)
            .map_err_at(error_from_ravif)
            .at_crate(crate::at_crate_info())?;

        Ok(EncodedAnimation {
            avif_file: result.avif_file,
            frame_count: result.frame_count,
            total_duration_ms: result.total_duration_ms,
            total_duration_ticks: result.total_duration_ticks,
            timescale: result.timescale,
        })
    }
}

/// A single 16-bit RGB frame in an animated AVIF sequence
#[derive(Clone)]
pub struct AnimationFrame16 {
    /// Frame pixel data (RGB16, full 0–65535 range)
    pub pixels: ImgVec<RGB16>,
    /// Duration of this frame in milliseconds
    pub duration_ms: u32,
}

/// A single 16-bit RGBA frame in an animated AVIF sequence
#[derive(Clone)]
pub struct AnimationFrameRgba16 {
    /// Frame pixel data (RGBA16, full 0–65535 range)
    pub pixels: ImgVec<RGBA16>,
    /// Duration of this frame in milliseconds
    pub duration_ms: u32,
}

/// Encode a sequence of 16-bit RGB frames into an animated AVIF
///
/// Input values should be in full u16 range (0–65535), in the image's native
/// transfer function (typically sRGB gamma). Values are scaled to the requested
/// 8/10/12-bit output depth; Auto selects 10 bits. All frames must have the same
/// dimensions.
///
/// # Arguments
///
/// * `frames` - Sequence of RGB16 frames with durations (0–65535)
/// * `config` - Encoder configuration (quality, speed, etc.)
/// * `stop` - Cancellation token (checked before encoding starts)
pub fn encode_animation_rgb16(
    frames: &[AnimationFrame16],
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedAnimation> {
    encode_animation_rgb16_inner(frames, 1000, config, stop, None, None)
}

/// Encode RGB16 animation with exact tick durations and ticks per second.
/// Pixel depth conversion and alpha handling match the millisecond API.
pub fn encode_animation_rgb16_timed(
    frames: &[TimedAnimationFrame<RGB16>],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedAnimation> {
    encode_animation_rgb16_inner(frames, timescale, config, stop, None, None)
}

pub(crate) fn encode_animation_rgb16_timed_with_pulse(
    frames: &[TimedAnimationFrame<RGB16>],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedAnimation> {
    encode_animation_rgb16_inner(frames, timescale, config, stop, call_stop, pulse)
}

impl AnimationInput<RGB16> for AnimationFrame16 {
    fn pixels(&self) -> ImgRef<'_, RGB16> {
        self.pixels.as_ref()
    }
    fn duration_ticks(&self) -> u32 {
        self.duration_ms
    }
}

fn encode_animation_rgb16_inner<F: AnimationInput<RGB16>>(
    frames: &[F],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedAnimation> {
    let config = &*crate::backend_router::resolve_animation_backend(
        config,
        frames
            .first()
            .map(|f| crate::backend_router::AnimationShape {
                width: dim_u32(f.pixels().width()),
                height: dim_u32(f.pixels().height()),
                input_is_16bit: true,
                input_has_alpha: false,
            }),
    );
    #[cfg(feature = "encode-ravif")]
    use crate::convert::scale_from_u16;
    stop.check().map_err(|e| at!(Error::from(e)))?;
    if let Some(stop) = call_stop {
        stop.check().map_err(|e| at!(Error::from(e)))?;
    }
    if timescale == 0 {
        return Err(at!(Error::Encode(
            "animation timescale must be positive".into()
        )));
    }
    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        let result = crate::encoder_svt_rs::encode_animation_rgb16_with_pulse(
            frames, timescale, config, stop, call_stop, pulse,
        )?;
        if let Some(stop) = call_stop {
            stop.check().map_err(|e| at!(Error::from(e)))?;
        }
        return Ok(result);
    }
    reject_svt_rs_backend(config, "animation encoding")?;
    #[cfg(not(feature = "encode-ravif"))]
    {
        let _ = (frames, timescale, config, stop, call_stop, pulse);
        reject_missing_ravif_animation()
    }
    #[cfg(feature = "encode-ravif")]
    {
        crate::backend_router::reject_foreign_native_controls(config)
            .and_then(|()| crate::backend_router::check_zenravif_animation_controls(config))
            .map_err(|e| at!(Error::InvalidParameters(e.into())))?;
        if config.coded_bit_depth_bits(true) == 8 {
            let converted = map_animation_frames(frames, |f| {
                Ok(TimedAnimationFrame {
                    pixels: map_animation_pixels(f.pixels(), &stop, call_stop, |p| RGB8 {
                        r: crate::convert::narrow_to_u8(p.r),
                        g: crate::convert::narrow_to_u8(p.g),
                        b: crate::convert::narrow_to_u8(p.b),
                    })?,
                    duration_ticks: f.duration_ticks(),
                })
            })?;
            return encode_animation_rgb8_inner(
                &converted, timescale, config, stop, call_stop, pulse,
            );
        }
        let enc = build_ravif_encoder(config, stop.clone(), true, pulse)?;
        let enc = match call_stop {
            Some(stop) => enc.with_animation_stop_ref(stop),
            None => enc,
        };

        let depth = config.coded_bit_depth_bits(true);
        let scaled_frames = map_animation_frames(frames, |f| {
            map_animation_pixels(f.pixels(), &stop, call_stop, |p| RGB16 {
                r: scale_from_u16(p.r, depth),
                g: scale_from_u16(p.g, depth),
                b: scale_from_u16(p.b, depth),
            })
        })?;

        let ravif_frames: Vec<ravif::TimedAnimFrame<'_, _>> = scaled_frames
            .iter()
            .zip(frames.iter())
            .map(|(scaled, orig)| ravif::TimedAnimFrame {
                pixels: scaled.as_ref(),
                duration_ticks: orig.duration_ticks(),
            })
            .collect();

        let result = enc
            .encode_animation_rgb16_timed(&ravif_frames, timescale)
            .map_err_at(error_from_ravif)
            .at_crate(crate::at_crate_info())?;

        Ok(EncodedAnimation {
            avif_file: result.avif_file,
            frame_count: result.frame_count,
            total_duration_ms: result.total_duration_ms,
            total_duration_ticks: result.total_duration_ticks,
            timescale: result.timescale,
        })
    }
}

/// Encode a sequence of 16-bit RGBA frames into an animated AVIF
///
/// Input values should be in full u16 range (0–65535), in the image's native
/// transfer function (typically sRGB gamma). Values are scaled to the requested
/// 8/10/12-bit output depth; Auto selects 10 bits. All frames must have the same
/// dimensions.
///
/// # Arguments
///
/// * `frames` - Sequence of RGBA16 frames with durations (0–65535)
/// * `config` - Encoder configuration (quality, speed, etc.)
/// * `stop` - Cancellation token (checked before encoding starts)
pub fn encode_animation_rgba16(
    frames: &[AnimationFrameRgba16],
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedAnimation> {
    encode_animation_rgba16_inner(frames, 1000, config, stop, None, None)
}

/// Encode RGBA16 animation with exact tick durations and ticks per second.
/// Pixel depth conversion and alpha handling match the millisecond API.
pub fn encode_animation_rgba16_timed(
    frames: &[TimedAnimationFrame<RGBA16>],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
) -> Result<EncodedAnimation> {
    encode_animation_rgba16_inner(frames, timescale, config, stop, None, None)
}

pub(crate) fn encode_animation_rgba16_timed_with_pulse(
    frames: &[TimedAnimationFrame<RGBA16>],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedAnimation> {
    encode_animation_rgba16_inner(frames, timescale, config, stop, call_stop, pulse)
}

impl AnimationInput<RGBA16> for AnimationFrameRgba16 {
    fn pixels(&self) -> ImgRef<'_, RGBA16> {
        self.pixels.as_ref()
    }
    fn duration_ticks(&self) -> u32 {
        self.duration_ms
    }
}

fn encode_animation_rgba16_inner<F: AnimationInput<RGBA16>>(
    frames: &[F],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedAnimation> {
    let config = &*crate::backend_router::resolve_animation_backend(
        config,
        frames
            .first()
            .map(|f| crate::backend_router::AnimationShape {
                width: dim_u32(f.pixels().width()),
                height: dim_u32(f.pixels().height()),
                input_is_16bit: true,
                input_has_alpha: true,
            }),
    );
    #[cfg(feature = "encode-ravif")]
    use crate::convert::scale_from_u16;
    stop.check().map_err(|e| at!(Error::from(e)))?;
    if let Some(stop) = call_stop {
        stop.check().map_err(|e| at!(Error::from(e)))?;
    }
    if timescale == 0 {
        return Err(at!(Error::Encode(
            "animation timescale must be positive".into()
        )));
    }
    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        let result = crate::encoder_svt_rs::encode_animation_rgba16_with_pulse(
            frames, timescale, config, stop, call_stop, pulse,
        )?;
        if let Some(stop) = call_stop {
            stop.check().map_err(|e| at!(Error::from(e)))?;
        }
        return Ok(result);
    }
    reject_svt_rs_backend(config, "animation encoding")?;
    #[cfg(not(feature = "encode-ravif"))]
    {
        let _ = (frames, timescale, config, stop, call_stop, pulse);
        reject_missing_ravif_animation()
    }
    #[cfg(feature = "encode-ravif")]
    {
        crate::backend_router::reject_foreign_native_controls(config)
            .and_then(|()| crate::backend_router::check_zenravif_animation_controls(config))
            .map_err(|e| at!(Error::InvalidParameters(e.into())))?;
        if config.coded_bit_depth_bits(true) == 8 {
            let converted = map_animation_frames(frames, |f| {
                Ok(TimedAnimationFrame {
                    pixels: map_animation_pixels(f.pixels(), &stop, call_stop, |p| RGBA8 {
                        r: crate::convert::narrow_to_u8(p.r),
                        g: crate::convert::narrow_to_u8(p.g),
                        b: crate::convert::narrow_to_u8(p.b),
                        a: crate::convert::narrow_to_u8(p.a),
                    })?,
                    duration_ticks: f.duration_ticks(),
                })
            })?;
            return encode_animation_rgba8_inner(
                &converted, timescale, config, stop, call_stop, pulse,
            );
        }
        let enc = build_ravif_encoder(config, stop.clone(), true, pulse)?;
        let enc = match call_stop {
            Some(stop) => enc.with_animation_stop_ref(stop),
            None => enc,
        };

        let depth = config.coded_bit_depth_bits(true);
        let scaled_frames = map_animation_frames(frames, |f| {
            map_animation_pixels(f.pixels(), &stop, call_stop, |p| RGBA16 {
                r: scale_from_u16(p.r, depth),
                g: scale_from_u16(p.g, depth),
                b: scale_from_u16(p.b, depth),
                a: scale_from_u16(p.a, depth),
            })
        })?;

        let ravif_frames: Vec<ravif::TimedAnimFrame<'_, _>> = scaled_frames
            .iter()
            .zip(frames.iter())
            .map(|(scaled, orig)| ravif::TimedAnimFrame {
                pixels: scaled.as_ref(),
                duration_ticks: orig.duration_ticks(),
            })
            .collect();

        let result = enc
            .encode_animation_rgba16_timed(&ravif_frames, timescale)
            .map_err_at(error_from_ravif)
            .at_crate(crate::at_crate_info())?;

        Ok(EncodedAnimation {
            avif_file: result.avif_file,
            frame_count: result.frame_count,
            total_duration_ms: result.total_duration_ms,
            total_duration_ticks: result.total_duration_ticks,
            timescale: result.timescale,
        })
    }
}

// Shared payload agreement check for all three encoder backends.
fn validated_gain_map(gm: &GainMapConfig) -> Result<zenavif_parse::AV1Metadata> {
    let md = zenavif_parse::AV1Metadata::parse_av1_bitstream(&gm.av1_data)
        .map_err_at(|e| {
            Error::InvalidParameters(format!("gain map AV1 payload failed to parse: {e}"))
        })
        .at()
        .at_crate(crate::at_crate_info())?;
    if (md.max_frame_width.get(), md.max_frame_height.get()) != (gm.width, gm.height) {
        return Err(at!(Error::InvalidParameters(format!(
            "gain map dimensions {}x{} do not match its AV1 payload ({}x{})",
            gm.width, gm.height, md.max_frame_width, md.max_frame_height
        ))));
    }
    if md.bit_depth != gm.bit_depth {
        return Err(at!(Error::InvalidParameters(format!(
            "gain map bit depth {} does not match its AV1 payload ({})",
            gm.bit_depth, md.bit_depth
        ))));
    }
    Ok(md)
}

/// Apply the same byte-carried gain-map container metadata to SVT and AOM.
#[cfg(any(feature = "encode-svt-only", feature = "zenav1-aom-encode"))]
pub(crate) fn mux_gain_map(
    config: &EncoderConfig,
    mux: &mut zenavif_serialize::Aviffy,
) -> Result<()> {
    let Some(gm) = &config.gain_map else {
        return Ok(());
    };
    let md = validated_gain_map(gm)?;
    mux.set_gain_map(
        gm.av1_data.clone(),
        gm.width,
        gm.height,
        gm.bit_depth,
        gm.metadata.clone(),
    )
    .set_gain_map_chroma_subsampling((
        md.chroma_subsampling.horizontal,
        md.chroma_subsampling.vertical,
    ))
    .set_gain_map_monochrome(md.monochrome);
    if let Some((cp, tc, mc, full_range_flag)) = config.gain_map_alt_colr {
        use zenavif_serialize::constants::{
            ColorPrimaries as P, MatrixCoefficients as M, TransferCharacteristics as T,
        };
        let unsupported = || {
            at!(Error::InvalidParameters(
                "unsupported gain-map alternate CICP code point".into()
            ))
        };
        let color_primaries = match cp {
            1 => P::Bt709,
            2 => P::Unspecified,
            6 => P::Bt601,
            9 => P::Bt2020,
            11 => P::DciP3,
            12 => P::DisplayP3,
            _ => return Err(unsupported()),
        };
        #[allow(deprecated)]
        let transfer_characteristics = match tc {
            1 => T::Bt709,
            2 => T::Unspecified,
            4 => T::Bt470M,
            5 => T::Bt470BG,
            6 => T::Bt601,
            7 => T::Smpte240,
            8 => T::Linear,
            9 => T::Log,
            10 => T::LogSqrt,
            11 => T::Iec61966,
            12 => T::Bt1361,
            13 => T::Srgb,
            14 => T::Bt2020_10,
            15 => T::Bt2020_12,
            16 => T::Smpte2084,
            17 => T::Smpte428,
            18 => T::Hlg,
            _ => return Err(unsupported()),
        };
        let matrix_coefficients = match mc {
            0 => M::Rgb,
            1 => M::Bt709,
            2 => M::Unspecified,
            6 => M::Bt601,
            8 => M::Ycgco,
            9 => M::Bt2020Ncl,
            10 => M::Bt2020Cl,
            _ => return Err(unsupported()),
        };
        let mut colr = zenavif_serialize::ColrBox::default();
        colr.color_primaries = color_primaries;
        colr.transfer_characteristics = transfer_characteristics;
        colr.matrix_coefficients = matrix_coefficients;
        colr.full_range_flag = full_range_flag;
        mux.set_gain_map_alt_colr(colr);
    }
    if let Some(icc) = &config.gain_map_alt_icc {
        mux.set_gain_map_alt_icc(icc.clone());
    }
    Ok(())
}

/// Sol P1 #3: the zencodec finish-time borrowed stop reaches SVT frame work.
#[cfg(all(test, feature = "encode-svt-only"))]
mod borrowed_stop_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StopOnCall(AtomicUsize, usize);
    impl almost_enough::Stop for StopOnCall {
        fn check(&self) -> core::result::Result<(), almost_enough::StopReason> {
            if self.0.fetch_add(1, Ordering::Relaxed) + 1 >= self.1 {
                Err(almost_enough::StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn svt_animation_polls_the_borrowed_stop_between_frames() {
        let frames: Vec<TimedAnimationFrame<RGB8>> = (0..3u8)
            .map(|k| TimedAnimationFrame {
                pixels: ImgVec::new(vec![RGB8::new(k * 60, 90, 30); 32 * 32], 32, 32),
                duration_ticks: 1,
            })
            .collect();
        let config = EncoderConfig::new()
            .backend(Av1Backend::Zenav1Svt)
            .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
            .speed(8);
        let owned = almost_enough::StopToken::new(almost_enough::Unstoppable);
        // Entry check passes, the first frame starts, then the stop fires.
        let call_stop = StopOnCall(AtomicUsize::new(0), 3);
        let result = encode_animation_rgb8_timed_with_pulse(
            &frames,
            10,
            &config,
            owned,
            Some(&call_stop),
            None,
        );
        assert!(result.is_err(), "the stop must land before the last frame");
        assert!(
            call_stop.0.load(Ordering::Relaxed) <= 3,
            "no frame work after the stop"
        );
        // Unfired, the same request encodes.
        let quiet = StopOnCall(AtomicUsize::new(0), usize::MAX);
        let owned = almost_enough::StopToken::new(almost_enough::Unstoppable);
        encode_animation_rgb8_timed_with_pulse(&frames, 10, &config, owned, Some(&quiet), None)
            .unwrap();
    }
}
