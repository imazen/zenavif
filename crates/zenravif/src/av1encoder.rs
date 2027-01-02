#![allow(deprecated)]
use crate::Result;
use crate::cancel::CancellationToken;
use crate::dirtyalpha::blurred_dirty_alpha;
use crate::error::Error;
#[cfg(not(feature = "threading"))]
use crate::rayoff as rayon;
use imgref::{Img, ImgVec};
use rgb::{RGB8, RGBA8};
use std::borrow::Cow;
use whereat::{ResultAtExt as _, at};
use zenrav1e::prelude::*;

/// Helper to check cancellation with minimal overhead
/// Returns Error::Cancelled if cancellation is requested
#[inline(always)]
fn check_cancellation(
    cancel_token: Option<&CancellationToken>,
    deadline: Option<std::time::Instant>,
) -> core::result::Result<(), Error> {
    if cancel_token.is_some_and(|t| t.is_cancelled()) {
        return Err(Error::Cancelled);
    }
    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
        return Err(Error::Cancelled);
    }
    Ok(())
}

/// For [`Encoder::with_internal_color_model`]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum ColorModel {
    /// Standard color model for photographic content. Usually the best choice.
    /// This library always uses full-resolution color (4:4:4).
    /// This library will automatically choose between BT.601 or BT.709.
    YCbCr,
    /// RGB channels are encoded without color space transformation.
    /// Usually results in larger file sizes, and is less compatible than `YCbCr`.
    /// Use only if the content really makes use of RGB, e.g. anaglyph images or RGB subpixel anti-aliasing.
    RGB,
}

/// Chroma subsampling mode. For [`Encoder::with_chroma_subsampling`]
#[derive(Debug, Copy, Clone, Eq, PartialEq, Default)]
pub enum ChromaSubsampling {
    /// Full-resolution chroma (4:4:4). Best quality, larger files.
    /// This is the default and generally recommended for AVIF.
    #[default]
    Yuv444,
    /// Half-resolution chroma in both dimensions (4:2:0).
    /// Reduces file size by ~25-35% with minimal quality loss on photographic content.
    /// Not recommended for text, sharp edges, or synthetic images.
    /// Cannot be used with [`ColorModel::RGB`].
    Yuv420,
}

/// Handling of color channels in transparent images. For [`Encoder::with_alpha_color_mode`]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum AlphaColorMode {
    /// Use unassociated alpha channel and leave color channels unchanged, even if there's redundant color data in transparent areas.
    UnassociatedDirty,
    /// Use unassociated alpha channel, but set color channels of transparent areas to a solid color to eliminate invisible data and improve compression.
    UnassociatedClean,
    /// Store color channels of transparent images in premultiplied form.
    /// This requires support for premultiplied alpha in AVIF decoders.
    ///
    /// It may reduce file sizes due to clearing of fully-transparent pixels, but
    /// may also increase file sizes due to creation of new edges in the color channels.
    ///
    /// Note that this is only internal detail for the AVIF file.
    /// It does not change meaning of `RGBA` in this library — it's always unassociated.
    Premultiplied,
}

#[derive(Default, Debug, Copy, Clone, Eq, PartialEq)]
pub enum BitDepth {
    Eight,
    Ten,
    Twelve,
    /// Same as `Ten`
    #[default]
    Auto,
}

/// Pre-encoded gain map data for embedding in an AVIF file.
///
/// Contains an already-encoded AV1 bitstream of the gain map image
/// plus the ISO 21496-1 binary metadata describing how to apply it.
///
/// The gain map is used for SDR/HDR tone mapping: the SDR base image
/// is stored as the primary item, and the gain map allows reconstruction
/// of the HDR rendition.
#[derive(Debug, Clone)]
pub struct GainMapData {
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
    /// CICP color description of the **alternate rendition**, written as a
    /// `colr` (nclx) property on the `tmap` item: `(color_primaries,
    /// transfer_characteristics, matrix_coefficients, full_range)` as raw
    /// ITU-T H.273 code points. Code points outside the muxer's supported
    /// set fail the encode with [`Error::Unsupported`] rather than being
    /// silently dropped.
    pub alt_colr_cicp: Option<(u8, u8, u8, bool)>,
    /// Chroma subsampling `(horizontal, vertical)` of the gain-map AV1
    /// payload — written into the gain-map item's `av1C`, which must
    /// describe the actual bitstream. `(false, false)` = 4:4:4,
    /// `(true, true)` = 4:2:0.
    pub chroma_subsampling: (bool, bool),
    /// Whether the gain-map AV1 payload is monochrome (av1C flag).
    pub monochrome: bool,
    /// ICC profile of the **alternate rendition**, written as a `colr` box
    /// of type `prof` on the `tmap` item. May be combined with
    /// `alt_colr_cicp` (ISOBMFF allows one `colr` of each type per item).
    pub alt_icc: Option<Vec<u8>>,
}

/// Map raw H.273 CICP code points onto the muxer's `ColrBox` enums,
/// erroring honestly on code points the muxer cannot represent.
fn gain_map_alt_colr_box(
    p: u8,
    t: u8,
    m: u8,
    full_range: bool,
) -> Result<zenavif_serialize::ColrBox> {
    use zenavif_serialize::constants::{
        ColorPrimaries as CP, MatrixCoefficients as MC, TransferCharacteristics as TC,
    };
    let color_primaries = match p {
        1 => CP::Bt709,
        2 => CP::Unspecified,
        6 => CP::Bt601,
        9 => CP::Bt2020,
        11 => CP::DciP3,
        12 => CP::DisplayP3,
        _ => {
            return Err(at!(Error::Unsupported(
                "gain map alt colr: color primaries code point"
            )));
        }
    };
    let transfer_characteristics = match t {
        1 => TC::Bt709,
        2 => TC::Unspecified,
        6 => TC::Bt601,
        7 => TC::Smpte240,
        8 => TC::Linear,
        9 => TC::Log,
        10 => TC::LogSqrt,
        11 => TC::Iec61966,
        13 => TC::Srgb,
        14 => TC::Bt2020_10,
        15 => TC::Bt2020_12,
        16 => TC::Smpte2084,
        17 => TC::Smpte428,
        18 => TC::Hlg,
        _ => {
            return Err(at!(Error::Unsupported(
                "gain map alt colr: transfer characteristics code point",
            )));
        }
    };
    let matrix_coefficients = match m {
        0 => MC::Rgb,
        1 => MC::Bt709,
        2 => MC::Unspecified,
        6 => MC::Bt601,
        8 => MC::Ycgco,
        9 => MC::Bt2020Ncl,
        10 => MC::Bt2020Cl,
        _ => {
            return Err(at!(Error::Unsupported(
                "gain map alt colr: matrix coefficients code point"
            )));
        }
    };
    // `#[non_exhaustive]` prohibits literal construction outside the
    // defining crate — build via Default + field assignment.
    let mut colr = zenavif_serialize::ColrBox::default();
    colr.color_primaries = color_primaries;
    colr.transfer_characteristics = transfer_characteristics;
    colr.matrix_coefficients = matrix_coefficients;
    colr.full_range_flag = full_range;
    Ok(colr)
}

/// The newly-created image file + extra info FYI
#[non_exhaustive]
#[derive(Clone)]
pub struct EncodedImage {
    /// AVIF (HEIF+AV1) encoded image data
    pub avif_file: Vec<u8>,
    /// FYI: number of bytes of AV1 payload used for the color
    pub color_byte_size: usize,
    /// FYI: number of bytes of AV1 payload used for the alpha channel
    pub alpha_byte_size: usize,
}

#[cfg(feature = "stop")]
#[derive(Clone, Copy)]
struct AnimationStopRef<'a>(&'a dyn almost_enough::Stop);
#[cfg(feature = "stop")]
impl core::fmt::Debug for AnimationStopRef<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("AnimationStopRef(..)")
    }
}

/// Encoder config builder
///
/// The lifetime covers borrowed EXIF and per-call animation cancellation.
/// Use `Encoder<'static>` when neither is borrowed.
#[derive(Debug, Clone)]
pub struct Encoder<'exif_slice> {
    /// 0-255 scale
    pub(crate) quantizer: u8,
    /// 0-255 scale
    pub(crate) alpha_quantizer: u8,
    /// User-supplied quality value, retained verbatim for [`Encoder::validate`].
    /// `None` means the setter was never called (i.e. default).
    pub(crate) quality_input: Option<f32>,
    /// User-supplied alpha quality, retained for validation.
    pub(crate) alpha_quality_input: Option<f32>,
    /// User-supplied libavif quality, retained for validation.
    pub(crate) libavif_quality_input: Option<f32>,
    /// rav1e preset 1 (slow) 10 (fast but crappy)
    pub(crate) speed: u8,
    /// Whether output color data is premultiplied and signals that association.
    pub(crate) premultiplied_alpha: bool,
    /// Which pixel format to use in AVIF file. RGB tends to give larger files.
    pub(crate) color_model: ColorModel,
    /// How many threads should be used (0 = match core count), None - use global rayon thread pool
    threads: Option<usize>,
    /// [`AlphaColorMode`]
    alpha_color_mode: AlphaColorMode,
    /// 8 or 10
    output_depth: BitDepth,
    /// [`ChromaSubsampling`]
    pub(crate) chroma_subsampling: ChromaSubsampling,
    /// Dropped into MPEG infe BOX
    exif: Option<Cow<'exif_slice, [u8]>>,
    /// Optional cancellation token for interrupting encoding
    cancellation_token: Option<CancellationToken>,
    /// Optional cooperative stop token (from zencodec/enough).
    /// When the `stop` feature is enabled, this is forwarded to zenrav1e's
    /// per-superblock cancellation via `Context::set_stop()`.
    #[cfg(feature = "stop")]
    stop_token: Option<almost_enough::StopToken>,
    /// Optional cooperative cancellation and progress pulse.
    /// When the `stop` feature is enabled, this is forwarded to zenrav1e's
    /// per-superblock cancellation and progress tracking via `Context::set_pulse()`.
    #[cfg(feature = "stop")]
    pulse: Option<how_far::SharedPulse>,
    /// Borrowed per-operation cancellation, checked at animation row/packet boundaries.
    #[cfg(feature = "stop")]
    animation_stop: Option<AnimationStopRef<'exif_slice>>,
    /// Optional timeout duration for encoding
    timeout: Option<std::time::Duration>,
    /// Override color primaries (default: BT709 for sRGB)
    pub(crate) color_primaries: Option<ColorPrimaries>,
    /// Override transfer characteristics (default: SRGB)
    pub(crate) transfer_characteristics: Option<TransferCharacteristics>,
    /// Override pixel range (default: Full)
    pub(crate) pixel_range: Option<PixelRange>,
    /// HDR mastering display metadata (SMPTE ST 2086)
    pub(crate) mastering_display: Option<MasteringDisplay>,
    /// HDR content light level metadata (CEA-861.3)
    pub(crate) content_light: Option<ContentLight>,
    /// Image rotation as counter-clockwise quarter turns: 0..=3.
    rotation: Option<u8>,
    /// Image mirror axis (0 exchanges top/bottom, 1 exchanges left/right).
    mirror: Option<u8>,
    /// ICC color profile
    icc_profile: Option<Vec<u8>>,
    /// XMP metadata
    xmp: Option<Vec<u8>>,
    /// Pre-encoded gain map for UltraHDR / ISO 21496-1
    gain_map: Option<GainMapData>,
    square_pixels: bool,
    /// Enable AV1 quantization matrices (imazen/rav1e fork)
    #[cfg(feature = "imazen")]
    pub(crate) enable_qm: bool,
    /// Enable variance adaptive quantization (imazen/rav1e fork)
    #[cfg(feature = "imazen")]
    enable_vaq: bool,
    /// VAQ strength 0.0–4.0 (imazen/rav1e fork)
    #[cfg(feature = "imazen")]
    vaq_strength: f64,
    /// Use Tune::StillImage instead of Tune::Psychovisual (imazen/rav1e fork)
    #[cfg(feature = "imazen")]
    tune_still_image: bool,
    /// Mathematically lossless encoding (quantizer=0) (imazen/rav1e fork)
    #[cfg(feature = "imazen")]
    lossless: bool,
    /// Segmentation boost power (1.0 = off, >1.0 = wider QP deltas)
    #[cfg(feature = "imazen")]
    seg_boost: f64,
    /// Override CDEF on/off (None = use speed preset default)
    #[cfg(feature = "imazen")]
    override_cdef: Option<bool>,
    /// Override rdo_tx_decision on/off (None = use speed preset default)
    #[cfg(feature = "imazen")]
    override_rdo_tx_decision: Option<bool>,
    /// Override SGR complexity to Full (all 16 parameter sets vs 8 at speed ≥5)
    #[cfg(feature = "imazen")]
    override_sgr_complexity: Option<bool>,
    /// Override LRU on skip (search loop restoration on skip blocks)
    #[cfg(feature = "imazen")]
    override_lru_on_skip: Option<bool>,
    /// Override segmentation to Complex (k-means vs Simple at speed ≥3)
    #[cfg(feature = "imazen")]
    override_segmentation_complex: Option<bool>,
    /// Override bottom-up partition search (vs top-down at speed ≥4)
    #[cfg(feature = "imazen")]
    override_encode_bottomup: Option<bool>,
    /// Override partition block-size range (min, max) in pixels.
    /// Valid sizes: 4, 8, 16, 32, 64, 128. Smaller mins help screen/text;
    /// larger maxes help smooth photo content.
    #[cfg(feature = "imazen")]
    override_partition_range: Option<(u8, u8)>,
    #[cfg(feature = "__expert")]
    fast_tier_tx: Option<crate::expert::FastTierTx>,
    #[cfg(feature = "__expert")]
    fast_tier_max32: bool,
    /// Override prediction-modes setting. `Some(true)` = ComplexAll (slowest,
    /// all intra modes). `Some(false)` = Simple (fastest). `None` = preset.
    /// Note: ComplexAll currently disabled by default for stills (zenrav1e#5).
    #[cfg(feature = "imazen")]
    override_complex_prediction_modes: Option<bool>,
    /// Override loop restoration filter (Wiener / SGR). Helps smooth/noisy
    /// content; can soften line art.
    #[cfg(feature = "imazen")]
    override_lrf: Option<bool>,
    /// Override fast deblock vs full deblock. Off (full) preserves edges
    /// better; on (fast) reduces blocking artifacts faster.
    #[cfg(feature = "imazen")]
    override_fast_deblock: Option<bool>,
    #[cfg(feature = "imazen")]
    palette: Option<PaletteMode>,
    /// Per-superblock AC quantizer scale map for the color encode
    /// (closed-loop second pass; see `expert::InternalParams::sb_q_scale`).
    #[cfg(feature = "imazen")]
    override_sb_q_scale: Option<Box<[f32]>>,
    /// Enable trellis quantization (Viterbi DP coefficient optimization)
    #[cfg(feature = "imazen")]
    enable_trellis: bool,
    /// Pre-flight pixel cap: `width * height` must not exceed this before
    /// encoding starts. Defaults to 120 megapixels. `0` disables the cap
    /// (unlimited). See [`Encoder::with_max_pixels`]. Also forwarded to
    /// zenrav1e's own `max_pixel_count` guard so it isn't nulled.
    pub(crate) max_pixels: u64,
}

impl<'exif_slice> Default for Encoder<'exif_slice> {
    fn default() -> Self {
        Self {
            quantizer: quality_to_quantizer(80.),
            alpha_quantizer: quality_to_quantizer(80.),
            quality_input: None,
            alpha_quality_input: None,
            libavif_quality_input: None,
            speed: 5,
            output_depth: BitDepth::default(),
            chroma_subsampling: ChromaSubsampling::default(),
            premultiplied_alpha: false,
            color_model: ColorModel::YCbCr,
            threads: None,
            exif: None,
            alpha_color_mode: AlphaColorMode::UnassociatedClean,
            cancellation_token: None,
            #[cfg(feature = "stop")]
            stop_token: None,
            #[cfg(feature = "stop")]
            pulse: None,
            #[cfg(feature = "stop")]
            animation_stop: None,
            timeout: None,
            color_primaries: None,
            transfer_characteristics: None,
            pixel_range: None,
            mastering_display: None,
            content_light: None,
            rotation: None,
            mirror: None,
            icc_profile: None,
            xmp: None,
            gain_map: None,
            square_pixels: false,
            #[cfg(feature = "imazen")]
            enable_qm: true,
            #[cfg(feature = "imazen")]
            enable_vaq: false,
            #[cfg(feature = "imazen")]
            vaq_strength: 1.0,
            #[cfg(feature = "imazen")]
            tune_still_image: false,
            #[cfg(feature = "imazen")]
            lossless: false,
            #[cfg(feature = "imazen")]
            seg_boost: 1.0,
            #[cfg(feature = "imazen")]
            override_cdef: None,
            #[cfg(feature = "imazen")]
            override_rdo_tx_decision: None,
            #[cfg(feature = "imazen")]
            override_sgr_complexity: None,
            #[cfg(feature = "imazen")]
            override_lru_on_skip: None,
            #[cfg(feature = "imazen")]
            override_segmentation_complex: None,
            #[cfg(feature = "imazen")]
            override_encode_bottomup: None,
            #[cfg(feature = "imazen")]
            override_partition_range: None,
            #[cfg(feature = "__expert")]
            fast_tier_tx: None,
            #[cfg(feature = "__expert")]
            fast_tier_max32: false,
            #[cfg(feature = "imazen")]
            override_complex_prediction_modes: None,
            #[cfg(feature = "imazen")]
            override_lrf: None,
            #[cfg(feature = "imazen")]
            override_fast_deblock: None,
            #[cfg(feature = "imazen")]
            palette: None,
            #[cfg(feature = "imazen")]
            override_sb_q_scale: None,
            #[cfg(feature = "imazen")]
            enable_trellis: false,
            max_pixels: DEFAULT_MAX_PIXELS,
        }
    }
}

/// Default pre-flight pixel cap: 120 megapixels.
///
/// Large enough to admit current high-resolution phone/camera stills
/// (e.g. 108 MP sensors) while rejecting attacker-controlled dimensions
/// that would otherwise allocate unbounded memory before any encoding
/// guard fires. Matches zenrav1e's own default `max_pixel_count`.
pub const DEFAULT_MAX_PIXELS: u64 = 120_000_000;

/// Builder methods
impl<'exif_slice> Encoder<'exif_slice> {
    /// Start here
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Quality `1..=100`. Out-of-range values are silently clamped to the
    /// valid range during encoding; call [`Encoder::validate`] before encoding
    /// for fail-fast behaviour.
    #[inline(always)]
    #[track_caller]
    #[must_use]
    pub fn with_quality(mut self, quality: f32) -> Self {
        self.quality_input = Some(quality);
        self.quantizer = quality_to_quantizer(quality);
        self
    }

    #[doc(hidden)]
    #[deprecated(note = "Renamed to with_bit_depth")]
    #[must_use]
    pub fn with_depth(self, depth: Option<u8>) -> Self {
        self.with_bit_depth(
            depth
                .map(|d| {
                    if d >= 10 {
                        BitDepth::Ten
                    } else {
                        BitDepth::Eight
                    }
                })
                .unwrap_or(BitDepth::Auto),
        )
    }

    /// Internal precision to use in the encoded AV1 data, for both color and alpha. 10-bit depth works best, even for 8-bit inputs/outputs.
    ///
    /// Use 8-bit depth only as a workaround for decoders that need it.
    ///
    /// This setting does not affect pixel inputs for this library.
    #[inline(always)]
    #[must_use]
    pub fn with_bit_depth(mut self, depth: BitDepth) -> Self {
        self.output_depth = depth;
        self
    }

    /// Quality for the alpha channel only. `1..=100`. Out-of-range values are
    /// silently clamped during encoding; call [`Encoder::validate`] before
    /// encoding for fail-fast behaviour.
    #[inline(always)]
    #[track_caller]
    #[must_use]
    pub fn with_alpha_quality(mut self, quality: f32) -> Self {
        self.alpha_quality_input = Some(quality);
        self.alpha_quantizer = quality_to_quantizer(quality);
        self
    }

    /// Quality `1..=100` using libavif-compatible linear mapping.
    ///
    /// Use this when you want Q numbers to match avifenc behavior.
    /// At the same Q, this produces similar quality to avifenc but
    /// with ~7% smaller files due to rav1e's efficiency.
    /// Quality `1..=100` using libavif-compatible linear mapping.
    ///
    /// Produces the same perceived visual quality (Butteraugli error) as avifenc at the
    /// same Q number. Use this for fair comparisons against libavif/avifenc.
    ///
    /// Note: At the same perceived quality, zenravif typically produces smaller files
    /// due to rav1e's superior encoding efficiency. This advantage appears when
    /// comparing images with matched visual quality scores, not matched Q numbers.
    #[inline(always)]
    #[track_caller]
    #[must_use]
    pub fn with_libavif_quality(mut self, quality: f32) -> Self {
        self.libavif_quality_input = Some(quality);
        let q = quality.clamp(1., 100.);
        // Use exact libavif mapping: qindex = (100 - q) * 255 / 100
        self.quantizer = ((100. - q) * 255. / 100.).round() as u8;
        self
    }

    /// * 1 = very very slow, but max compression.
    /// * 10 = quick, but larger file sizes and lower quality.
    ///
    /// Values outside `1..=10` are silently accepted (the encoder treats
    /// `speed > 10` as the fastest preset and `speed = 0` as the slowest).
    /// Call [`Encoder::validate`] before encoding for fail-fast behaviour.
    #[inline(always)]
    #[track_caller]
    #[must_use]
    pub fn with_speed(mut self, speed: u8) -> Self {
        self.speed = speed;
        self
    }

    /// Maximum number of pixels (`width * height`) any single encode is
    /// allowed to process. The encode functions reject larger inputs
    /// **pre-flight** — before allocating planes or building the rav1e
    /// context — returning [`Error::TooManyPixels`].
    ///
    /// The default is [`DEFAULT_MAX_PIXELS`] (120 megapixels), which admits
    /// current high-resolution stills while bounding memory for
    /// attacker-controlled dimensions on a server. This value is also
    /// forwarded to zenrav1e's own `max_pixel_count` guard.
    ///
    /// Pass `0` to **disable** the cap (unlimited). Only do this when the
    /// dimensions are already trusted/bounded by the caller.
    ///
    /// ```
    /// use zenravif::Encoder;
    /// // Allow up to 200 megapixels:
    /// let enc = Encoder::new().with_max_pixels(200_000_000);
    /// // Or remove the cap entirely (trusted input only):
    /// let unlimited = Encoder::new().with_max_pixels(0);
    /// ```
    #[inline(always)]
    #[must_use]
    pub fn with_max_pixels(mut self, max_pixels: u64) -> Self {
        self.max_pixels = max_pixels;
        self
    }

    /// Changes how color channels are stored in the image. The default is YCbCr.
    ///
    /// Note that this is only internal detail for the AVIF file, and doesn't
    /// change color model of inputs to encode functions.
    #[inline(always)]
    #[must_use]
    pub fn with_internal_color_model(mut self, color_model: ColorModel) -> Self {
        self.color_model = color_model;
        self
    }

    #[doc(hidden)]
    #[deprecated = "Renamed to `with_internal_color_model()`"]
    #[must_use]
    pub fn with_internal_color_space(self, color_model: ColorModel) -> Self {
        self.with_internal_color_model(color_model)
    }

    /// Configures `rayon` thread pool size.
    /// The default `None` is to use all threads in the default `rayon` thread pool.
    #[inline(always)]
    #[track_caller]
    #[must_use]
    pub fn with_num_threads(mut self, num_threads: Option<usize>) -> Self {
        self.threads = num_threads;
        self
    }

    /// Configure handling of color channels in transparent images
    ///
    /// Note that this doesn't affect input format for this library,
    /// which for RGBA is always uncorrelated alpha.
    #[inline(always)]
    #[must_use]
    pub fn with_alpha_color_mode(mut self, mode: AlphaColorMode) -> Self {
        self.alpha_color_mode = mode;
        self.premultiplied_alpha = mode == AlphaColorMode::Premultiplied;
        self
    }

    /// Set chroma subsampling mode.
    ///
    /// [`ChromaSubsampling::Yuv444`] (default) keeps full-resolution chroma for best quality.
    /// [`ChromaSubsampling::Yuv420`] halves chroma resolution in both dimensions,
    /// reducing file size by ~25-35% with minimal quality loss on photographic content.
    ///
    /// Cannot be combined with [`ColorModel::RGB`].
    #[inline(always)]
    #[must_use]
    pub fn with_chroma_subsampling(mut self, subsampling: ChromaSubsampling) -> Self {
        self.chroma_subsampling = subsampling;
        self
    }

    /// Embedded into AVIF file as-is
    ///
    /// The data can be `Vec<u8>`, or `&[u8]` if the encoder instance doesn't leave its scope.
    pub fn with_exif(mut self, exif_data: impl Into<Cow<'exif_slice, [u8]>>) -> Self {
        self.set_exif(exif_data);
        self
    }

    /// Embedded into AVIF file as-is
    ///
    /// The data can be `Vec<u8>`, or `&[u8]` if the encoder instance doesn't leave its scope.
    pub fn set_exif(&mut self, exif_data: impl Into<Cow<'exif_slice, [u8]>>) {
        self.exif = Some(exif_data.into());
    }

    /// Sets the AV1 palette search mode for the primary still image.
    #[cfg(feature = "imazen")]
    pub fn with_palette(mut self, mode: PaletteMode) -> Self {
        self.palette = Some(mode);
        self
    }

    pub(crate) fn check_animation_palette(&self) -> Result<()> {
        #[cfg(feature = "imazen")]
        if matches!(self.palette, Some(PaletteMode::Auto | PaletteMode::Always)) {
            return Err(at!(Error::Unsupported(
                "palette search requires a still picture"
            )));
        }
        Ok(())
    }

    pub(crate) fn animation_speed(
        &self,
        quantizer: u8,
        max_dimension: usize,
        is_alpha: bool,
    ) -> SpeedTweaks {
        #[cfg_attr(not(feature = "imazen"), allow(unused_mut))]
        let mut speed = SpeedTweaks::from_my_preset(self.speed, quantizer, max_dimension);
        // Match the still-image policy: explicit color speed overrides do
        // not change the independently configured monochrome alpha track.
        #[cfg(feature = "imazen")]
        if !is_alpha {
            if let Some(value) = self.override_cdef {
                speed.cdef = Some(value);
            }
            if let Some(value) = self.override_lrf {
                speed.lrf = Some(value);
            }
            if let Some(value) = self.override_rdo_tx_decision {
                speed.rdo_tx_decision = Some(value);
            }
            if let Some(value) = self.override_sgr_complexity {
                speed.sgr_complexity_full = Some(value);
            }
            if let Some(value) = self.override_lru_on_skip {
                speed.lru_on_skip = Some(value);
            }
            if let Some(value) = self.override_segmentation_complex {
                speed.segmentation = Some(if value {
                    SegmentationLevel::Complex
                } else {
                    SegmentationLevel::Simple
                });
            }
            if let Some(value) = self.override_encode_bottomup {
                speed.encode_bottomup = Some(value);
            }
            if let Some(value) = self.override_partition_range {
                speed.partition_range = Some(value);
            }
            if let Some(value) = self.override_complex_prediction_modes {
                speed.complex_prediction_modes = Some(value);
                // An explicit mode override owns this axis, including at s6–s8.
                speed.intra_top7 = None;
            }
            if let Some(value) = self.override_fast_deblock {
                speed.fast_deblock = Some(value);
            }
        }
        #[cfg(not(feature = "imazen"))]
        let _ = is_alpha;
        speed
    }

    pub(crate) fn configure_animation_coding(&self, config: &mut EncoderConfig, is_alpha: bool) {
        #[cfg(feature = "imazen")]
        {
            // Match the still-image policy: lossless covers both tracks;
            // perceptual coding controls apply only to the color track.
            if self.lossless {
                config.quantizer = 0;
                config.min_quantizer = 0;
            }
            if !is_alpha {
                config.enable_vaq = self.enable_vaq;
                config.vaq_strength = self.vaq_strength;
                config.seg_boost = self.seg_boost;
                config.enable_trellis = self.enable_trellis;
                config.tune = if self.tune_still_image {
                    Tune::StillImage
                } else {
                    Tune::Psychovisual
                };
            }
        }
        #[cfg(not(feature = "imazen"))]
        let _ = (config, is_alpha);
    }

    pub(crate) fn animation_frame_parameters(&self, is_alpha: bool) -> FrameParameters {
        #[cfg(feature = "imazen")]
        if !is_alpha && FRAME_HINTS_LIVE {
            return FrameParameters {
                frame_hints: self
                    .override_sb_q_scale
                    .clone()
                    .map(|map| std::sync::Arc::new(FrameHints::new().with_sb_q_scale(map))),
                ..Default::default()
            };
        }
        #[cfg(not(feature = "imazen"))]
        let _ = is_alpha;
        FrameParameters::default()
    }

    pub(crate) fn configure_animation_threads(&self, config: Config) -> Config {
        match self.threads {
            Some(0) => config.with_threads(rayon::current_num_threads()),
            Some(threads) => config.with_threads(threads),
            None => config,
        }
    }

    /// Attach a borrowed animation cancellation check. This supplements the
    /// owned token from `with_stop`: the owned token reaches AV1 superblocks,
    /// while this check runs during pixel preparation and between packets.
    #[cfg(feature = "stop")]
    pub fn with_animation_stop_ref<'call>(
        self,
        stop: &'call dyn almost_enough::Stop,
    ) -> Encoder<'call>
    where
        'exif_slice: 'call,
    {
        let mut encoder: Encoder<'call> = self;
        encoder.animation_stop = Some(AnimationStopRef(stop));
        encoder
    }

    // Native animation inputs carry integer codes, not normalized U16.
    // Auto retains the historical U8→8 / U16→10 behavior. An explicit depth
    // must use an entry point whose word type can represent that code domain.
    pub(crate) fn animation_depth(&self, high_storage: bool) -> core::result::Result<u8, Error> {
        match (self.output_depth, high_storage) {
            (BitDepth::Auto, false) | (BitDepth::Eight, false) => Ok(8),
            (BitDepth::Auto, true) | (BitDepth::Ten, true) => Ok(10),
            (BitDepth::Twelve, true) => Ok(12),
            _ => Err(Error::Unsupported(
                "animation input type must match the requested code depth; use U16 codes for 10/12-bit output",
            )),
        }
    }

    pub(crate) fn animation_control(&self) -> crate::animated::AnimationControl<'_> {
        crate::animated::AnimationControl {
            cancellation_token: self.cancellation_token.clone(),
            deadline: self
                .timeout
                .and_then(|t| std::time::Instant::now().checked_add(t)),
            #[cfg(feature = "stop")]
            stop_token: self.stop_token.clone(),
            #[cfg(feature = "stop")]
            pulse: self.pulse.clone(),
            #[cfg(feature = "stop")]
            call_stop: self.animation_stop.map(|stop| stop.0),
            marker: core::marker::PhantomData,
        }
    }

    /// Set a cancellation token for interrupting encoding
    ///
    /// The encoder checks the token on every packet iteration (~5-15ns overhead per check)
    /// and returns `Error::Cancelled` if cancellation is requested.
    ///
    /// The cancellation token can be cloned and cancelled from another thread.
    /// Actual response time depends on encoding speed (10-200ms at typical speeds).
    #[inline(always)]
    #[must_use]
    pub fn with_cancellation_token(mut self, token: CancellationToken) -> Self {
        self.cancellation_token = Some(token);
        self
    }

    /// Set a cooperative stop token for per-superblock cancellation.
    ///
    /// When the `stop` feature is enabled, this token is forwarded to
    /// zenrav1e's `Context::set_stop()`, enabling cancellation during
    /// encoding (not just between packets). The encoder checks the token
    /// once per superblock (~64x64 pixels), providing sub-millisecond
    /// cancellation response.
    ///
    /// This is the preferred cancellation mechanism for integration with
    /// the `enough` crate's cooperative cancellation framework.
    #[cfg(feature = "stop")]
    #[inline(always)]
    #[must_use]
    pub fn with_stop(mut self, stop: almost_enough::StopToken) -> Self {
        self.stop_token = Some(stop);
        self
    }

    /// Set a cooperative cancellation and progress pulse for per-superblock
    /// tracking and cancellation.
    ///
    /// When the `stop` feature is enabled, this pulse is forwarded to
    /// zenrav1e's `Context::set_pulse()`, reporting superblock and
    /// frame-packaging progress alongside cooperative cancellation.
    #[cfg(feature = "stop")]
    #[inline(always)]
    #[must_use]
    pub fn with_pulse(mut self, pulse: how_far::SharedPulse) -> Self {
        self.pulse = Some(pulse);
        self
    }

    /// Set a timeout for encoding
    ///
    /// If encoding takes longer than the specified duration, it will be cancelled
    /// and return `Error::Cancelled`.
    ///
    /// The timeout is checked every 10ms or every 10 packets (whichever comes first),
    /// providing responsive cancellation with minimal overhead (~20-50ns per check).
    ///
    /// # Example
    ///
    /// ```
    /// use zenravif::*;
    /// use std::time::Duration;
    /// # fn example(pixels: &[RGBA8], width: usize, height: usize) {
    ///
    /// let encoder = Encoder::new()
    ///     .with_quality(70.0)
    ///     .with_timeout(Duration::from_millis(100));
    ///
    /// match encoder.encode_rgba(Img::new(pixels, width, height)) {
    ///     Ok(result) => println!("Encoded successfully"),
    ///     // The encode error is `At<Error>`; borrow the inner error to match it.
    ///     Err(e) if matches!(e.error(), Error::Cancelled) => println!("Encoding timed out"),
    ///     Err(e) => eprintln!("Error: {:?} at {}", e.error(), e.full_trace()),
    /// }
    /// # }
    /// ```
    #[inline(always)]
    #[must_use]
    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Set color primaries for the encoded image.
    ///
    /// Default is [`ColorPrimaries::BT709`] (sRGB). Use [`ColorPrimaries::BT2020`] for
    /// wide gamut / HDR content, or [`ColorPrimaries::SMPTE432`] for Display P3.
    ///
    /// This must match the actual color space of the input pixels.
    #[inline(always)]
    #[must_use]
    pub fn with_color_primaries(mut self, cp: ColorPrimaries) -> Self {
        self.color_primaries = Some(cp);
        self
    }

    /// Set transfer characteristics for the encoded image.
    ///
    /// Default is [`TransferCharacteristics::SRGB`]. Use [`TransferCharacteristics::SMPTE2084`]
    /// for PQ (HDR10) or [`TransferCharacteristics::HLG`] for HLG.
    ///
    /// This must match the actual transfer function of the input pixels.
    #[inline(always)]
    #[must_use]
    pub fn with_transfer_characteristics(mut self, tc: TransferCharacteristics) -> Self {
        self.transfer_characteristics = Some(tc);
        self
    }

    /// Set pixel value range.
    ///
    /// Default is [`PixelRange::Full`]. Use [`PixelRange::Limited`] for broadcast/studio
    /// content with limited (narrow) range values.
    #[inline(always)]
    #[must_use]
    pub fn with_pixel_range(mut self, range: PixelRange) -> Self {
        self.pixel_range = Some(range);
        self
    }

    /// Set HDR mastering display color volume metadata (SMPTE ST 2086).
    ///
    /// This metadata describes the display on which the content was mastered.
    /// It is embedded in both the AV1 bitstream and the AVIF container.
    #[inline(always)]
    #[must_use]
    pub fn with_mastering_display(mut self, md: MasteringDisplay) -> Self {
        self.mastering_display = Some(md);
        self
    }

    /// Set HDR content light level metadata (CEA-861.3).
    ///
    /// Describes the maximum and average light levels of the content.
    /// It is embedded in both the AV1 bitstream and the AVIF container.
    #[inline(always)]
    #[must_use]
    pub fn with_content_light(mut self, cl: ContentLight) -> Self {
        self.content_light = Some(cl);
        self
    }

    /// Set image rotation in the AVIF container.
    ///
    /// Angle is a count of counter-clockwise quarter turns: 0, 1, 2, or 3.
    #[inline(always)]
    #[must_use]
    pub fn with_rotation(mut self, angle: u8) -> Self {
        self.rotation = Some(angle);
        self
    }

    /// Set image mirror axis in the AVIF container.
    ///
    /// `0` exchanges top and bottom; `1` exchanges left and right.
    #[inline(always)]
    #[must_use]
    pub fn with_mirror(mut self, axis: u8) -> Self {
        self.mirror = Some(axis);
        self
    }

    /// Set ICC color profile to embed in the AVIF container.
    #[inline(always)]
    #[must_use]
    pub fn with_icc_profile(mut self, profile: Vec<u8>) -> Self {
        self.icc_profile = Some(profile);
        self
    }

    /// Set XMP metadata to embed in the AVIF container.
    #[inline(always)]
    #[must_use]
    pub fn with_xmp(mut self, xmp: Vec<u8>) -> Self {
        self.xmp = Some(xmp);
        self
    }

    /// Embed a pre-encoded gain map for UltraHDR / ISO 21496-1.
    ///
    /// The gain map enables SDR/HDR tone mapping: the primary image is the SDR
    /// base, and the gain map allows reconstruction of the HDR rendition.
    ///
    /// * `gain_map` - Pre-encoded AV1 gain map data with ISO 21496-1 metadata.
    #[inline(always)]
    #[must_use]
    pub fn with_gain_map(mut self, gain_map: GainMapData) -> Self {
        self.gain_map = Some(gain_map);
        self
    }

    #[doc(hidden)]
    pub fn with_square_pixels(mut self) -> Self {
        self.square_pixels = true;
        self
    }

    /// Enable/disable AV1 quantization matrices (imazen/rav1e fork).
    ///
    /// QM applies frequency-dependent quantization weights based on contrast
    /// sensitivity, giving ~10% BD-rate improvement for photographic content.
    /// Default: enabled.
    #[cfg(feature = "imazen")]
    #[inline(always)]
    #[must_use]
    pub fn with_qm(mut self, enable: bool) -> Self {
        self.enable_qm = enable;
        self
    }

    /// Enable/disable variance adaptive quantization (imazen/rav1e fork).
    ///
    /// VAQ allocates more bits to smooth regions where artifacts are visible
    /// and fewer bits to textured regions. Default: disabled; strength 1.0 when enabled.
    #[cfg(feature = "imazen")]
    #[inline(always)]
    #[must_use]
    pub fn with_vaq(mut self, enable: bool, strength: f64) -> Self {
        self.enable_vaq = enable;
        self.vaq_strength = strength;
        self
    }

    /// Enable/disable still-image tuning (imazen/rav1e fork).
    ///
    /// Uses `Tune::StillImage` which applies perceptual distortion metric with
    /// activity masking plus reduced CDEF/deblock for detail preservation.
    /// Default: disabled.
    #[cfg(feature = "imazen")]
    #[inline(always)]
    #[must_use]
    pub fn with_still_image_tuning(mut self, enable: bool) -> Self {
        self.tune_still_image = enable;
        self
    }

    /// Enable/disable mathematically lossless encoding (imazen/rav1e fork).
    ///
    /// Sets quantizer to 0 for lossless output. Default: disabled.
    #[cfg(feature = "imazen")]
    #[inline(always)]
    #[must_use]
    pub fn with_lossless(mut self, lossless: bool) -> Self {
        self.lossless = lossless;
        self
    }

    /// Set segmentation boost power (1.0 = off, >1.0 = wider QP deltas).
    /// Amplifies the dynamic range of segmentation independently of RDO.
    #[cfg(feature = "imazen")]
    #[must_use]
    pub fn with_seg_boost(mut self, boost: f64) -> Self {
        self.seg_boost = boost;
        self
    }

    /// Override CDEF enable/disable (None = use speed preset default).
    #[cfg(feature = "imazen")]
    #[must_use]
    pub fn with_cdef(mut self, enable: Option<bool>) -> Self {
        self.override_cdef = enable;
        self
    }

    /// Override rdo_tx_decision enable/disable (None = use speed preset default).
    #[cfg(feature = "imazen")]
    #[must_use]
    pub fn with_rdo_tx_decision(mut self, enable: Option<bool>) -> Self {
        self.override_rdo_tx_decision = enable;
        self
    }

    /// Override SGR complexity to Full (all 16 parameter sets).
    /// At speed ≥5, rav1e uses Reduced (8 sets). Full searches all 16.
    #[cfg(feature = "imazen")]
    #[must_use]
    pub fn with_sgr_full(mut self, enable: Option<bool>) -> Self {
        self.override_sgr_complexity = enable;
        self
    }

    /// Override LRU on skip (search loop restoration on blocks with no coefficients).
    /// Off by default at speed ≥1.
    #[cfg(feature = "imazen")]
    #[must_use]
    pub fn with_lru_on_skip(mut self, enable: Option<bool>) -> Self {
        self.override_lru_on_skip = enable;
        self
    }

    /// Override segmentation to Complex (k-means, vs Simple at speed ≥3).
    #[cfg(feature = "imazen")]
    #[must_use]
    pub fn with_segmentation_complex(mut self, enable: Option<bool>) -> Self {
        self.override_segmentation_complex = enable;
        self
    }

    /// Override bottom-up partition search (off at speed ≥4).
    #[cfg(feature = "imazen")]
    #[must_use]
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
    #[cfg(feature = "__expert")]
    #[must_use]
    pub fn with_internal_params(mut self, params: crate::expert::InternalParams) -> Self {
        self.override_partition_range = params.partition_range;
        self.fast_tier_tx = params.fast_tier_tx;
        self.fast_tier_max32 = params.fast_tier_max32;
        self.override_complex_prediction_modes = params.complex_prediction_modes;
        self.override_lrf = params.lrf;
        self.override_fast_deblock = params.fast_deblock;
        self.override_sb_q_scale = params.sb_q_scale;
        self
    }

    /// Enable trellis quantization (Viterbi DP coefficient optimization).
    /// Optimizes coefficient levels jointly using rate-distortion cost.
    #[cfg(feature = "imazen")]
    #[must_use]
    pub fn with_trellis(mut self, enable: bool) -> Self {
        self.enable_trellis = enable;
        self
    }

    /// Validate the configuration without encoding.
    ///
    /// Returns `Err(ValidationError)` for the **first** failure found, in
    /// roughly the order parameters were configured. Returns `Ok(())` when
    /// every parameter is in its accepted range and no cross-parameter
    /// invariant is violated.
    ///
    /// The existing `encode_*` methods clamp / mask out-of-range values
    /// silently. Use `validate()` before encoding when you need fail-fast
    /// behaviour for batch jobs that should not spend compute on
    /// configurations that won't be respected anyway.
    ///
    /// # Example
    ///
    /// ```
    /// use zenravif::Encoder;
    /// let enc = Encoder::new().with_quality(150.0); // clamped at encode time
    /// assert!(enc.validate().is_err());
    /// ```
    // `validate()` is a config-shape check, not an encode call, so it keeps
    // returning the bare `ValidationError` (the crate's `Result` alias is the
    // `At<Error>` encode result; spell out `core::result::Result` here).
    pub fn validate(&self) -> core::result::Result<(), crate::ValidationError> {
        use crate::ValidationError as E;
        use crate::validate as v;

        if let Some(q) = self.quality_input
            && !v::QUALITY_RANGE.contains(&q)
        {
            return Err(E::QualityOutOfRange {
                value: q,
                valid: v::QUALITY_RANGE,
            });
        }
        if let Some(q) = self.alpha_quality_input
            && !v::QUALITY_RANGE.contains(&q)
        {
            return Err(E::AlphaQualityOutOfRange {
                value: q,
                valid: v::QUALITY_RANGE,
            });
        }
        if let Some(q) = self.libavif_quality_input
            && !v::QUALITY_RANGE.contains(&q)
        {
            return Err(E::LibavifQualityOutOfRange {
                value: q,
                valid: v::QUALITY_RANGE,
            });
        }
        if !v::SPEED_RANGE.contains(&self.speed) {
            return Err(E::SpeedOutOfRange {
                value: self.speed,
                valid: v::SPEED_RANGE,
            });
        }
        if let Some(0) = self.threads {
            return Err(E::NumThreadsZero);
        }
        if let Some(angle) = self.rotation
            && !v::ROTATION_RANGE.contains(&angle)
        {
            return Err(E::RotationOutOfRange {
                value: angle,
                valid: v::ROTATION_RANGE,
            });
        }
        if let Some(axis) = self.mirror
            && !v::MIRROR_RANGE.contains(&axis)
        {
            return Err(E::MirrorOutOfRange {
                value: axis,
                valid: v::MIRROR_RANGE,
            });
        }

        // Cross-parameter: 4:2:0 chroma subsampling is rejected at encode
        // time when combined with the RGB internal color model
        // (encode_raw_planes_internal: `Error::Unsupported(..)`).
        if matches!(self.chroma_subsampling, ChromaSubsampling::Yuv420)
            && matches!(self.color_model, ColorModel::RGB)
        {
            return Err(E::MutuallyExclusive {
                a: "chroma_subsampling=Yuv420",
                b: "color_model=RGB",
            });
        }

        #[cfg(feature = "imazen")]
        {
            // VAQ strength is clamped to 0.0..=4.0 in zenrav1e
            // (encoder.rs apply_vaq_strength). Only meaningful when VAQ is
            // enabled, but we still validate the stored value so that
            // `with_vaq(false, weird_value)` is also rejected.
            if !v::VAQ_STRENGTH_RANGE.contains(&self.vaq_strength) {
                return Err(E::VaqStrengthOutOfRange {
                    value: self.vaq_strength,
                    valid: v::VAQ_STRENGTH_RANGE,
                });
            }
            // seg_boost: 1.0 is the documented no-op; outside that we
            // require zenrav1e's clamp range (encoder.rs:913).
            if (self.seg_boost - 1.0).abs() > f64::EPSILON
                && !v::SEG_BOOST_RANGE.contains(&self.seg_boost)
            {
                return Err(E::SegBoostOutOfRange {
                    value: self.seg_boost,
                    valid: v::SEG_BOOST_RANGE,
                });
            }
            if let Some((min, max)) = self.override_partition_range
                && (!v::is_valid_partition_size(min)
                    || !v::is_valid_partition_size(max)
                    || min > max)
            {
                return Err(E::PartitionRangeInvalid { min, max });
            }
        }

        Ok(())
    }
}

type PlaneFillFn<'a, P> = &'a mut (
            dyn FnMut(
    &mut Frame<P>,
    Option<&CancellationToken>,
    Option<std::time::Instant>,
) -> core::result::Result<(), Error>
                + Send
        );

/// Once done with config, call one of the `encode_*` functions
impl Encoder<'_> {
    /// Pre-flight dimension guard. Rejects `width * height` greater than
    /// the configured [`Encoder::with_max_pixels`] limit **before** any
    /// plane allocation or rav1e context construction. A limit of `0`
    /// means unlimited (the cap is disabled). Uses a saturating multiply
    /// so an overflowing `width * height` cannot wrap past the limit.
    #[inline]
    pub(crate) fn check_pixel_limit(&self, width: usize, height: usize) -> Result<()> {
        if self.max_pixels == 0 {
            return Ok(());
        }
        let pixels = (width as u64).saturating_mul(height as u64);
        if pixels > self.max_pixels {
            // Pre-flight rejection: trace the origin so server logs show the
            // exact dimensions and the call site that rejected them.
            return Err(at!(Error::TooManyPixels {
                width,
                height,
                max_pixels: self.max_pixels,
            }));
        }
        Ok(())
    }

    /// Make a new AVIF image from RGBA pixels (non-premultiplied, alpha last)
    ///
    /// Make the `Img` for the `buffer` like this:
    ///
    /// ```rust,ignore
    /// Img::new(&pixels_rgba[..], width, height)
    /// ```
    ///
    /// If you have pixels as `u8` slice, then use the `rgb` crate, and do:
    ///
    /// ```rust,ignore
    /// use rgb::ComponentSlice;
    /// let pixels_rgba = pixels_u8.as_rgba();
    /// ```
    ///
    /// If all pixels are opaque, the alpha channel will be left out automatically.
    ///
    /// This function takes 8-bit inputs, but will generate an AVIF file using 10-bit depth.
    ///
    /// returns AVIF file with info about sizes about AV1 payload.
    pub fn encode_rgba(&self, in_buffer: Img<&[rgb::RGBA<u8>]>) -> Result<EncodedImage> {
        // Pre-flight: reject oversized dimensions before any pixel work
        // (convert_alpha_8bit below scans the whole buffer).
        self.check_pixel_limit(in_buffer.width(), in_buffer.height())
            .at()?;
        let new_alpha = self.convert_alpha_8bit(in_buffer);
        let buffer = new_alpha.as_ref().map(|b| b.as_ref()).unwrap_or(in_buffer);
        let use_alpha = buffer.pixels().any(|px| px.a != 255);
        if !use_alpha {
            return self
                .encode_rgb_internal_from_8bit(
                    buffer.width(),
                    buffer.height(),
                    buffer.pixels().map(|px| px.rgb()),
                )
                .at();
        }

        let width = buffer.width();
        let height = buffer.height();
        let matrix_coefficients = match self.color_model {
            ColorModel::YCbCr => MatrixCoefficients::BT601,
            ColorModel::RGB => MatrixCoefficients::Identity,
        };
        let pixel_range = self.pixel_range.unwrap_or(PixelRange::Full);
        if self.color_model == ColorModel::RGB && pixel_range == PixelRange::Limited {
            return Err(at!(Error::Unsupported(
                "RGB identity requires full pixel range"
            )));
        }
        match self.output_depth {
            BitDepth::Eight => {
                let planes = buffer.pixels().map(|px| match self.color_model {
                    ColorModel::YCbCr => {
                        rgb_to_8_bit_ycbcr_range(px.rgb(), BT601, pixel_range).into()
                    }
                    ColorModel::RGB => rgb_to_8_bit_gbr(px.rgb()).into(),
                });
                let alpha = buffer.pixels().map(|px| px.a);
                self.encode_raw_planes_8_bit(
                    width,
                    height,
                    planes,
                    Some(alpha),
                    pixel_range,
                    matrix_coefficients,
                )
                .at()
            }
            BitDepth::Ten | BitDepth::Auto => {
                let planes = buffer.pixels().map(|px| match self.color_model {
                    ColorModel::YCbCr => {
                        rgb_to_10_bit_ycbcr_range(px.rgb(), BT601, pixel_range).into()
                    }
                    ColorModel::RGB => rgb_to_10_bit_gbr(px.rgb()).into(),
                });
                let alpha = buffer.pixels().map(|px| to_ten(px.a));
                self.encode_raw_planes_10_bit(
                    width,
                    height,
                    planes,
                    Some(alpha),
                    pixel_range,
                    matrix_coefficients,
                )
                .at()
            }
            BitDepth::Twelve => {
                let planes = buffer.pixels().map(|px| match self.color_model {
                    ColorModel::YCbCr => {
                        rgb_to_12_bit_ycbcr_range(px.rgb(), BT601, pixel_range).into()
                    }
                    ColorModel::RGB => rgb_to_12_bit_gbr(px.rgb()).into(),
                });
                let alpha = buffer.pixels().map(|px| to_twelve(px.a));
                self.encode_raw_planes_12_bit(
                    width,
                    height,
                    planes,
                    Some(alpha),
                    pixel_range,
                    matrix_coefficients,
                )
                .at()
            }
        }
    }

    /// Configure the animation container from the same metadata as stills.
    /// Color signaling follows the selected animation pixel conversion.
    pub(crate) fn configure_animation_metadata(
        &self,
        image: &mut zenavif_serialize::animated::AnimatedImage,
        has_alpha: bool,
    ) {
        image.set_color_description(
            self.color_primaries.unwrap_or(ColorPrimaries::BT709) as u16,
            self.transfer_characteristics
                .unwrap_or(TransferCharacteristics::SRGB) as u16,
            if self.color_model == ColorModel::RGB {
                MatrixCoefficients::Identity
            } else {
                MatrixCoefficients::BT601
            } as u16,
            self.pixel_range.unwrap_or(PixelRange::Full) == PixelRange::Full,
        );
        image.set_premultiplied_alpha(has_alpha && self.premultiplied_alpha);
        if let Some(exif) = &self.exif {
            image.set_exif(exif.to_vec());
        }
        if let Some(icc) = &self.icc_profile {
            image.set_icc_profile(icc.clone());
        }
        if let Some(xmp) = &self.xmp {
            image.set_xmp(xmp.clone());
        }
        if let Some(rotation) = self.rotation {
            image.set_rotation(rotation);
        }
        if let Some(mirror) = self.mirror {
            image.set_mirror(mirror);
        }
        if self.square_pixels {
            image.set_pixel_aspect_ratio(1, 1);
        }
        if let Some(cl) = self.content_light {
            image.set_clli(zenavif_serialize::ClliBox::new(
                cl.max_content_light_level,
                cl.max_frame_average_light_level,
            ));
        }
        if let Some(md) = self.mastering_display {
            image.set_mdcv(zenavif_serialize::MdcvBox::new(
                [
                    (md.primaries[0].x, md.primaries[0].y),
                    (md.primaries[1].x, md.primaries[1].y),
                    (md.primaries[2].x, md.primaries[2].y),
                ],
                (md.white_point.x, md.white_point.y),
                md.max_luminance,
                md.min_luminance,
            ));
        }
    }

    fn convert_alpha_8bit(&self, in_buffer: Img<&[RGBA8]>) -> Option<ImgVec<RGBA8>> {
        match self.alpha_color_mode {
            AlphaColorMode::UnassociatedDirty => None,
            AlphaColorMode::UnassociatedClean => blurred_dirty_alpha(in_buffer),
            AlphaColorMode::Premultiplied => {
                let prem = in_buffer
                    .pixels()
                    .map(|px| {
                        let premultiply =
                            |v: u8| ((u16::from(v) * u16::from(px.a) + 127) / 255) as u8;
                        RGBA8::new(
                            premultiply(px.r),
                            premultiply(px.g),
                            premultiply(px.b),
                            px.a,
                        )
                    })
                    .collect();
                Some(ImgVec::new(prem, in_buffer.width(), in_buffer.height()))
            }
        }
    }

    /// Make a new AVIF image from RGB pixels
    ///
    /// Make the `Img` for the `buffer` like this:
    ///
    /// ```rust,ignore
    /// Img::new(&pixels_rgb[..], width, height)
    /// ```
    ///
    /// If you have pixels as `u8` slice, then first do:
    ///
    /// ```rust,ignore
    /// use rgb::ComponentSlice;
    /// let pixels_rgb = pixels_u8.as_rgb();
    /// ```
    ///
    /// returns AVIF file, size of color metadata
    #[inline]
    pub fn encode_rgb(&self, buffer: Img<&[RGB8]>) -> Result<EncodedImage> {
        // Pre-flight: reject oversized dimensions before any pixel work.
        self.check_pixel_limit(buffer.width(), buffer.height())
            .at()?;
        self.encode_rgb_internal_from_8bit(buffer.width(), buffer.height(), buffer.pixels())
            .at()
    }

    fn encode_rgb_internal_from_8bit(
        &self,
        width: usize,
        height: usize,
        pixels: impl Iterator<Item = RGB8> + Send + Sync,
    ) -> Result<EncodedImage> {
        let matrix_coefficients = match self.color_model {
            ColorModel::YCbCr => MatrixCoefficients::BT601,
            ColorModel::RGB => MatrixCoefficients::Identity,
        };

        let pixel_range = self.pixel_range.unwrap_or(PixelRange::Full);
        if self.color_model == ColorModel::RGB && pixel_range == PixelRange::Limited {
            return Err(at!(Error::Unsupported(
                "RGB identity requires full pixel range"
            )));
        }
        match self.output_depth {
            BitDepth::Eight => {
                let planes = pixels.map(|px| {
                    let (y, u, v) = match self.color_model {
                        ColorModel::YCbCr => rgb_to_8_bit_ycbcr_range(px, BT601, pixel_range),
                        ColorModel::RGB => rgb_to_8_bit_gbr(px),
                    };
                    [y, u, v]
                });
                self.encode_raw_planes_8_bit(
                    width,
                    height,
                    planes,
                    None::<[_; 0]>,
                    pixel_range,
                    matrix_coefficients,
                )
            }
            BitDepth::Ten | BitDepth::Auto => {
                let planes = pixels.map(|px| {
                    let (y, u, v) = match self.color_model {
                        ColorModel::YCbCr => rgb_to_10_bit_ycbcr_range(px, BT601, pixel_range),
                        ColorModel::RGB => rgb_to_10_bit_gbr(px),
                    };
                    [y, u, v]
                });
                self.encode_raw_planes_10_bit(
                    width,
                    height,
                    planes,
                    None::<[_; 0]>,
                    pixel_range,
                    matrix_coefficients,
                )
            }
            BitDepth::Twelve => {
                let planes = pixels.map(|px| {
                    let (y, u, v) = match self.color_model {
                        ColorModel::YCbCr => rgb_to_12_bit_ycbcr_range(px, BT601, pixel_range),
                        ColorModel::RGB => rgb_to_12_bit_gbr(px),
                    };
                    [y, u, v]
                });
                self.encode_raw_planes_12_bit(
                    width,
                    height,
                    planes,
                    None::<[_; 0]>,
                    pixel_range,
                    matrix_coefficients,
                )
            }
        }
    }

    /// Encodes an 8-bit grayscale image as a true monochrome AVIF
    /// (AV1 `Cs400`: the bitstream codes only a luma plane — no chroma).
    ///
    /// `buffer` holds one `u8` luma sample per pixel (sRGB transfer).
    /// The image's `av1C`/`pixi` properties are written in monochrome form
    /// (seq_profile 0/2, 1 channel).
    ///
    /// Compared to expanding gray to RGB and calling [`Self::encode_rgb`],
    /// output bytes are at parity on typical content (neutral chroma is
    /// skip-coded by the RDO anyway), but encoding is measurably faster —
    /// about 2–3× — because chroma RDO is skipped entirely
    /// (imazen/zenavif#6, benchmarks/mono_encode_ab_2026-06-11.txt).
    ///
    /// [`Self::with_bit_depth`] is honored: `Eight` stays 8-bit,
    /// `Ten`/`Auto` widen to 10-bit, `Twelve` to 12-bit.
    /// Alpha-related settings are ignored (there is no alpha item).
    pub fn encode_gray8(&self, buffer: Img<&[u8]>) -> Result<EncodedImage> {
        // Pre-flight: reject oversized dimensions before any pixel work.
        self.check_pixel_limit(buffer.width(), buffer.height())
            .at()?;
        let (width, height) = (buffer.width(), buffer.height());
        let limited = self.pixel_range == Some(PixelRange::Limited);
        match self.output_depth {
            BitDepth::Eight => self
                .encode_gray_planes_internal::<u8>(
                    width,
                    height,
                    buffer.pixels().map(|v| {
                        if limited {
                            gray8_to_limited(v, 8) as u8
                        } else {
                            v
                        }
                    }),
                    8,
                )
                .at(),
            BitDepth::Ten | BitDepth::Auto => self
                .encode_gray_planes_internal::<u16>(
                    width,
                    height,
                    buffer.pixels().map(|v| {
                        if limited {
                            gray8_to_limited(v, 10)
                        } else {
                            to_ten(v)
                        }
                    }),
                    10,
                )
                .at(),
            BitDepth::Twelve => self
                .encode_gray_planes_internal::<u16>(
                    width,
                    height,
                    buffer.pixels().map(|v| {
                        if limited {
                            gray8_to_limited(v, 12)
                        } else {
                            to_twelve(v)
                        }
                    }),
                    12,
                )
                .at(),
        }
    }

    /// Encode native luma codes at the configured AV1 bit depth.
    #[doc(hidden)]
    pub fn encode_gray_codes(
        &self,
        width: usize,
        height: usize,
        codes: impl Iterator<Item = u16> + Send,
    ) -> Result<EncodedImage> {
        self.check_pixel_limit(width, height).at()?;
        match self.output_depth {
            BitDepth::Eight => self.encode_gray_planes_internal::<u8>(
                width,
                height,
                codes.map(|code| code as u8),
                8,
            ),
            BitDepth::Auto | BitDepth::Ten => {
                self.encode_gray_planes_internal::<u16>(width, height, codes, 10)
            }
            BitDepth::Twelve => self.encode_gray_planes_internal::<u16>(width, height, codes, 12),
        }
    }

    fn encode_gray_planes_internal<P: zenrav1e::Pixel + Default>(
        &self,
        width: usize,
        height: usize,
        planes: impl IntoIterator<Item = P> + Send,
        input_pixels_bit_depth: u8,
    ) -> Result<EncodedImage> {
        let color_pixel_range = self.pixel_range.unwrap_or(PixelRange::Full);

        // Monochrome has no chroma to describe; MC is signaled Unspecified
        // (Identity would additionally be rejected for non-4:4:4 layouts).
        let color_description = Some(ColorDescription {
            transfer_characteristics: self
                .transfer_characteristics
                .unwrap_or(TransferCharacteristics::SRGB),
            color_primaries: self.color_primaries.unwrap_or(ColorPrimaries::BT709),
            matrix_coefficients: MatrixCoefficients::Unspecified,
        });

        let threads = self.threads.map(|threads| {
            if threads > 0 {
                threads
            } else {
                rayon::current_num_threads()
            }
        });
        let cancel_token = self.cancellation_token.as_ref();
        let deadline = self
            .timeout
            .map(|timeout| std::time::Instant::now() + timeout);

        #[cfg_attr(not(feature = "imazen"), allow(unused_mut))]
        let mut speed = SpeedTweaks::from_my_preset(self.speed, self.quantizer, width.max(height));
        #[cfg(feature = "imazen")]
        {
            speed.palette = self.palette;
            #[cfg(feature = "__expert")]
            speed.apply_fast_tier(self.fast_tier_tx, self.fast_tier_max32);
            if let Some(v) = self.override_cdef {
                speed.cdef = Some(v);
            }
            if let Some(v) = self.override_rdo_tx_decision {
                speed.rdo_tx_decision = Some(v);
            }
            if let Some(v) = self.override_sgr_complexity {
                speed.sgr_complexity_full = Some(v);
            }
            if let Some(v) = self.override_lru_on_skip {
                speed.lru_on_skip = Some(v);
            }
            if let Some(v) = self.override_segmentation_complex {
                speed.segmentation = Some(if v {
                    SegmentationLevel::Complex
                } else {
                    SegmentationLevel::Simple
                });
            }
            if let Some(v) = self.override_encode_bottomup {
                speed.encode_bottomup = Some(v);
            }
            if let Some(r) = self.override_partition_range {
                speed.partition_range = Some(r);
            }
            if let Some(v) = self.override_complex_prediction_modes {
                speed.complex_prediction_modes = Some(v);
                // An explicit prediction-modes override takes this axis over
                // from the speed table: the s6-s8 top-7 arm (S6_INTRA7_LIVE)
                // must not clobber what the caller asked for.
                speed.intra_top7 = None;
            }
            if let Some(v) = self.override_lrf {
                speed.lrf = Some(v);
            }
            if let Some(v) = self.override_fast_deblock {
                speed.fast_deblock = Some(v);
            }
        }

        let color = encode_to_av1::<P>(
            &Av1EncodeConfig {
                width,
                height,
                bit_depth: input_pixels_bit_depth.into(),
                quantizer: self.quantizer.into(),
                speed,
                threads,
                pixel_range: color_pixel_range,
                chroma_sampling: ChromaSampling::Cs400,
                color_description,
                mastering_display: self.mastering_display,
                content_light: self.content_light,
                #[cfg(feature = "imazen")]
                enable_qm: self.enable_qm,
                #[cfg(feature = "imazen")]
                enable_vaq: self.enable_vaq,
                #[cfg(feature = "imazen")]
                vaq_strength: self.vaq_strength,
                #[cfg(feature = "imazen")]
                tune_still_image: self.tune_still_image,
                #[cfg(feature = "imazen")]
                lossless: self.lossless,
                #[cfg(feature = "imazen")]
                seg_boost: self.seg_boost,
                #[cfg(feature = "imazen")]
                override_cdef: self.override_cdef,
                #[cfg(feature = "imazen")]
                override_rdo_tx_decision: self.override_rdo_tx_decision,
                #[cfg(feature = "imazen")]
                enable_trellis: self.enable_trellis,
                // The gray plane IS the primary luma plane, so the
                // keyframe-scoped per-SB delta-q hints apply to it exactly
                // as they do to the color path's luma.
                #[cfg(feature = "imazen")]
                frame_hints_sb_q_scale: self.override_sb_q_scale.clone(),
                max_pixels: self.max_pixels,
                #[cfg(feature = "stop")]
                stop_token: self.stop_token.clone(),
                #[cfg(feature = "stop")]
                pulse: self.pulse.clone(),
            },
            cancel_token,
            deadline,
            &mut {
                let mut planes = Some(planes);
                move |frame| match planes.take() {
                    Some(planes) => {
                        init_frame_1(width, height, planes, frame, cancel_token, deadline)
                    }
                    None => Ok(()),
                }
            },
        )
        .at()?;

        let mut serializer_config = zenavif_serialize::Aviffy::new();
        serializer_config
            .set_monochrome(true)
            .matrix_coefficients(zenavif_serialize::constants::MatrixCoefficients::Unspecified);

        let tc = self
            .transfer_characteristics
            .unwrap_or(TransferCharacteristics::SRGB);
        serializer_config.set_transfer_characteristics(map_transfer_characteristics(tc));
        let cp = self.color_primaries.unwrap_or(ColorPrimaries::BT709);
        serializer_config.set_color_primaries(map_color_primaries(cp));
        serializer_config.set_full_color_range(color_pixel_range == PixelRange::Full);

        if let Some(exif) = &self.exif {
            serializer_config.set_exif(exif.to_vec());
        }
        if let Some(md) = self.mastering_display {
            serializer_config.set_mastering_display(
                [
                    (md.primaries[0].x, md.primaries[0].y),
                    (md.primaries[1].x, md.primaries[1].y),
                    (md.primaries[2].x, md.primaries[2].y),
                ],
                (md.white_point.x, md.white_point.y),
                md.max_luminance,
                md.min_luminance,
            );
        }
        if let Some(cl) = self.content_light {
            serializer_config.set_content_light_level(
                cl.max_content_light_level,
                cl.max_frame_average_light_level,
            );
        }
        if let Some(angle) = self.rotation {
            serializer_config.set_rotation(angle);
        }
        if let Some(axis) = self.mirror {
            serializer_config.set_mirror(axis);
        }
        if let Some(ref icc) = self.icc_profile {
            serializer_config.set_icc_profile(icc.clone());
        }
        if let Some(ref xmp) = self.xmp {
            serializer_config.set_xmp(xmp.clone());
        }
        self.set_still_properties(&mut serializer_config)?;

        let avif_file = serializer_config
            .try_to_vec(
                &color,
                None,
                width as u32,
                height as u32,
                input_pixels_bit_depth,
            )
            .map_err(|e| at!(Error::SerializationError(e.to_string())))?;
        let color_byte_size = color.len();

        Ok(EncodedImage {
            avif_file,
            color_byte_size,
            alpha_byte_size: 0,
        })
    }

    /// Encodes AVIF from 3 planar channels that are in the color space described by `matrix_coefficients`,
    /// with sRGB transfer characteristics and color primaries.
    ///
    /// Alpha always uses full range. Chroma subsampling is not supported, and it's a bad idea for AVIF anyway.
    /// If there's no alpha, use `None::<[_; 0]>`.
    ///
    /// `color_pixel_range` should be `PixelRange::Full` to avoid worsening already small 8-bit dynamic range.
    /// Support for limited range may be removed in the future.
    ///
    /// If `AlphaColorMode::Premultiplied` has been set, the alpha pixels must be premultiplied.
    /// `AlphaColorMode::UnassociatedClean` has no effect in this function, and is equivalent to `AlphaColorMode::UnassociatedDirty`.
    ///
    /// returns AVIF file, size of color metadata, size of alpha metadata overhead
    #[inline]
    pub fn encode_raw_planes_8_bit(
        &self,
        width: usize,
        height: usize,
        planes: impl IntoIterator<Item = [u8; 3]> + Send,
        alpha: Option<impl IntoIterator<Item = u8> + Send>,
        color_pixel_range: PixelRange,
        matrix_coefficients: MatrixCoefficients,
    ) -> Result<EncodedImage> {
        self.encode_raw_planes_internal(
            width,
            height,
            planes,
            alpha,
            color_pixel_range,
            matrix_coefficients,
            8,
        )
        .at()
    }

    /// Encodes AVIF from 3 planar channels that are in the color space described by `matrix_coefficients`,
    /// with sRGB transfer characteristics and color primaries.
    ///
    /// The pixels are 10-bit (values `0..=1023`) in host's native endian.
    ///
    /// Alpha always uses full range. Chroma subsampling is not supported, and it's a bad idea for AVIF anyway.
    /// If there's no alpha, use `None::<[_; 0]>`.
    ///
    /// `color_pixel_range` should be `PixelRange::Full`. Support for limited range may be removed in the future.
    ///
    /// If `AlphaColorMode::Premultiplied` has been set, the alpha pixels must be premultiplied.
    /// `AlphaColorMode::UnassociatedClean` has no effect in this function, and is equivalent to `AlphaColorMode::UnassociatedDirty`.
    ///
    /// returns AVIF file, size of color metadata, size of alpha metadata overhead
    #[inline]
    pub fn encode_raw_planes_10_bit(
        &self,
        width: usize,
        height: usize,
        planes: impl IntoIterator<Item = [u16; 3]> + Send,
        alpha: Option<impl IntoIterator<Item = u16> + Send>,
        color_pixel_range: PixelRange,
        matrix_coefficients: MatrixCoefficients,
    ) -> Result<EncodedImage> {
        self.encode_raw_planes_internal(
            width,
            height,
            planes,
            alpha,
            color_pixel_range,
            matrix_coefficients,
            10,
        )
        .at()
    }

    /// Encodes AVIF from 3 planar channels that are in the color space described by `matrix_coefficients`.
    ///
    /// The pixels are 12-bit (values `0..=4095`) in host's native endian.
    /// 12-bit depth is useful for HDR content with PQ or HLG transfer characteristics.
    ///
    /// Alpha always uses full range. If there's no alpha, use `None::<[_; 0]>`.
    ///
    /// returns AVIF file, size of color metadata, size of alpha metadata overhead
    #[inline]
    pub fn encode_raw_planes_12_bit(
        &self,
        width: usize,
        height: usize,
        planes: impl IntoIterator<Item = [u16; 3]> + Send,
        alpha: Option<impl IntoIterator<Item = u16> + Send>,
        color_pixel_range: PixelRange,
        matrix_coefficients: MatrixCoefficients,
    ) -> Result<EncodedImage> {
        self.encode_raw_planes_internal(
            width,
            height,
            planes,
            alpha,
            color_pixel_range,
            matrix_coefficients,
            12,
        )
        .at()
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_raw_planes_internal<P: zenrav1e::Pixel + Default>(
        &self,
        width: usize,
        height: usize,
        planes: impl IntoIterator<Item = [P; 3]> + Send,
        alpha: Option<impl IntoIterator<Item = P> + Send>,
        color_pixel_range: PixelRange,
        matrix_coefficients: MatrixCoefficients,
        input_pixels_bit_depth: u8,
    ) -> Result<EncodedImage> {
        let use_420 = self.chroma_subsampling == ChromaSubsampling::Yuv420;
        let mut planes = Some(planes);
        let mut fill_color =
            move |frame: &mut Frame<P>,
                  cancel_token: Option<&CancellationToken>,
                  deadline: Option<std::time::Instant>| {
                match planes.take() {
                    Some(planes) => {
                        if use_420 {
                            init_frame_3_420(width, height, planes, frame, cancel_token, deadline)
                        } else {
                            init_frame_3(width, height, planes, frame, cancel_token, deadline)
                        }
                    }
                    None => Ok(()),
                }
            };
        let mut alpha_closure = alpha.map(|alpha| {
            let mut alpha = Some(alpha);
            move |frame: &mut Frame<P>,
                  cancel_token: Option<&CancellationToken>,
                  deadline: Option<std::time::Instant>| match alpha.take() {
                Some(alpha) => init_frame_1(width, height, alpha, frame, cancel_token, deadline),
                None => Ok(()),
            }
        });
        let alpha_fill: Option<PlaneFillFn<'_, P>> = match alpha_closure.as_mut() {
            Some(f) => Some(f),
            None => None,
        };
        self.encode_raw_planes_erased(
            width,
            height,
            &mut fill_color,
            alpha_fill,
            color_pixel_range,
            matrix_coefficients,
            input_pixels_bit_depth,
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn encode_raw_planes_erased<P: zenrav1e::Pixel + Default>(
        &self,
        width: usize,
        height: usize,
        fill_color: PlaneFillFn<'_, P>,
        fill_alpha: Option<PlaneFillFn<'_, P>>,
        color_pixel_range: PixelRange,
        matrix_coefficients: MatrixCoefficients,
        input_pixels_bit_depth: u8,
    ) -> Result<EncodedImage> {
        // Pre-flight: the single shared chokepoint for every still encode
        // path (encode_rgba / encode_rgb / encode_raw_planes_{8,10,12}_bit).
        // Rejecting oversized dimensions here — before the rav1e context is
        // built — guarantees no public entry point can bypass the cap.
        self.check_pixel_limit(width, height).at()?;
        if self.chroma_subsampling == ChromaSubsampling::Yuv420
            && matrix_coefficients == MatrixCoefficients::Identity
        {
            return Err(at!(Error::Unsupported(
                "4:2:0 chroma subsampling with RGB color model"
            )));
        }
        if color_pixel_range == PixelRange::Limited
            && matrix_coefficients == MatrixCoefficients::Identity
        {
            return Err(at!(Error::Unsupported(
                "RGB identity requires full pixel range"
            )));
        }

        let color_description = Some(ColorDescription {
            transfer_characteristics: self
                .transfer_characteristics
                .unwrap_or(TransferCharacteristics::SRGB),
            color_primaries: self.color_primaries.unwrap_or(ColorPrimaries::BT709),
            matrix_coefficients,
        });

        let threads = self.threads.map(|threads| {
            if threads > 0 {
                threads
            } else {
                rayon::current_num_threads()
            }
        });

        let cancel_token = self.cancellation_token.as_ref();
        let cancel_token_alpha = self.cancellation_token.as_ref();

        // Calculate deadline from timeout if set
        let deadline = self
            .timeout
            .map(|timeout| std::time::Instant::now() + timeout);

        let chroma_sampling = match self.chroma_subsampling {
            ChromaSubsampling::Yuv444 => ChromaSampling::Cs444,
            ChromaSubsampling::Yuv420 => ChromaSampling::Cs420,
        };

        let mastering_display = self.mastering_display;
        let content_light = self.content_light;
        #[cfg(feature = "imazen")]
        let override_cdef = self.override_cdef;
        #[cfg(feature = "imazen")]
        let override_rdo_tx_decision = self.override_rdo_tx_decision;
        #[cfg(feature = "imazen")]
        let override_sgr_complexity = self.override_sgr_complexity;
        #[cfg(feature = "imazen")]
        let override_lru_on_skip = self.override_lru_on_skip;
        #[cfg(feature = "imazen")]
        let override_segmentation_complex = self.override_segmentation_complex;
        #[cfg(feature = "imazen")]
        let override_encode_bottomup = self.override_encode_bottomup;
        #[cfg(feature = "imazen")]
        let override_partition_range = self.override_partition_range;
        #[cfg(feature = "imazen")]
        let override_complex_prediction_modes = self.override_complex_prediction_modes;
        #[cfg(feature = "imazen")]
        let override_lrf = self.override_lrf;
        #[cfg(feature = "imazen")]
        let override_fast_deblock = self.override_fast_deblock;
        #[cfg(feature = "imazen")]
        let override_sb_q_scale = self.override_sb_q_scale.clone();
        #[allow(unused_mut)]
        let mut encode_color = move || {
            #[cfg_attr(not(feature = "imazen"), allow(unused_mut))]
            let mut speed =
                SpeedTweaks::from_my_preset(self.speed, self.quantizer, width.max(height));
            #[cfg(feature = "imazen")]
            {
                speed.palette = self.palette;
                #[cfg(feature = "__expert")]
                speed.apply_fast_tier(self.fast_tier_tx, self.fast_tier_max32);
                if let Some(v) = override_cdef {
                    speed.cdef = Some(v);
                }
                if let Some(v) = override_rdo_tx_decision {
                    speed.rdo_tx_decision = Some(v);
                }
                if let Some(v) = override_sgr_complexity {
                    speed.sgr_complexity_full = Some(v);
                }
                if let Some(v) = override_lru_on_skip {
                    speed.lru_on_skip = Some(v);
                }
                if let Some(v) = override_segmentation_complex {
                    speed.segmentation = Some(if v {
                        SegmentationLevel::Complex
                    } else {
                        SegmentationLevel::Simple
                    });
                }
                if let Some(v) = override_encode_bottomup {
                    speed.encode_bottomup = Some(v);
                }
                if let Some(r) = override_partition_range {
                    speed.partition_range = Some(r);
                }
                if let Some(v) = override_complex_prediction_modes {
                    speed.complex_prediction_modes = Some(v);
                    // See the still-image path: an explicit override owns the
                    // axis, so disarm the S6_INTRA7_LIVE table arm.
                    speed.intra_top7 = None;
                }
                if let Some(v) = override_lrf {
                    speed.lrf = Some(v);
                }
                if let Some(v) = override_fast_deblock {
                    speed.fast_deblock = Some(v);
                }
            }
            encode_to_av1::<P>(
                &Av1EncodeConfig {
                    width,
                    height,
                    bit_depth: input_pixels_bit_depth.into(),
                    quantizer: self.quantizer.into(),
                    speed,
                    threads,
                    pixel_range: color_pixel_range,
                    chroma_sampling,
                    color_description,
                    mastering_display,
                    content_light,
                    #[cfg(feature = "imazen")]
                    enable_qm: self.enable_qm,
                    #[cfg(feature = "imazen")]
                    enable_vaq: self.enable_vaq,
                    #[cfg(feature = "imazen")]
                    vaq_strength: self.vaq_strength,
                    #[cfg(feature = "imazen")]
                    tune_still_image: self.tune_still_image,
                    #[cfg(feature = "imazen")]
                    lossless: self.lossless,
                    #[cfg(feature = "imazen")]
                    seg_boost: self.seg_boost,
                    #[cfg(feature = "imazen")]
                    override_cdef,
                    #[cfg(feature = "imazen")]
                    override_rdo_tx_decision,
                    #[cfg(feature = "imazen")]
                    enable_trellis: self.enable_trellis,
                    #[cfg(feature = "imazen")]
                    frame_hints_sb_q_scale: override_sb_q_scale,
                    max_pixels: self.max_pixels,
                    #[cfg(feature = "stop")]
                    stop_token: self.stop_token.clone(),
                    #[cfg(feature = "stop")]
                    pulse: self.pulse.clone(),
                },
                cancel_token,
                deadline,
                &mut |frame| fill_color(frame, cancel_token, deadline),
            )
        };
        let encode_alpha = move || {
            fill_alpha.map(|fill_alpha| {
                encode_to_av1::<P>(
                    &Av1EncodeConfig {
                        width,
                        height,
                        bit_depth: input_pixels_bit_depth.into(),
                        quantizer: self.alpha_quantizer.into(),
                        speed: SpeedTweaks::from_my_preset(
                            self.speed,
                            self.alpha_quantizer,
                            width.max(height),
                        ),
                        threads,
                        pixel_range: PixelRange::Full,
                        chroma_sampling: ChromaSampling::Cs400,
                        color_description: None,
                        mastering_display: None,
                        content_light: None,
                        #[cfg(feature = "imazen")]
                        enable_qm: false,
                        #[cfg(feature = "imazen")]
                        enable_vaq: false,
                        #[cfg(feature = "imazen")]
                        vaq_strength: 1.0,
                        #[cfg(feature = "imazen")]
                        tune_still_image: false,
                        #[cfg(feature = "imazen")]
                        lossless: self.lossless,
                        #[cfg(feature = "imazen")]
                        seg_boost: 1.0,
                        #[cfg(feature = "imazen")]
                        override_cdef: None,
                        #[cfg(feature = "imazen")]
                        override_rdo_tx_decision: None,
                        #[cfg(feature = "imazen")]
                        enable_trellis: false,
                        // Per-SB hints are a color-plane signal; the alpha
                        // encode never receives the map.
                        #[cfg(feature = "imazen")]
                        frame_hints_sb_q_scale: None,
                        max_pixels: self.max_pixels,
                        #[cfg(feature = "stop")]
                        stop_token: match (&self.stop_token, &self.pulse) {
                            (Some(stop), Some(pulse)) if almost_enough::Stop::may_stop(stop) => {
                                Some(almost_enough::StopToken::new(almost_enough::OrStop::new(
                                    stop.clone(),
                                    pulse.clone(),
                                )))
                            }
                            (Some(stop), _) => Some(stop.clone()),
                            (None, Some(pulse)) => {
                                Some(almost_enough::StopToken::new(pulse.clone()))
                            }
                            (None, None) => None,
                        },
                        // Progress is tracked on the color encode; alpha only
                        // inherits cancellation so parallel tracks cannot race
                        // on `set_total`.
                        #[cfg(feature = "stop")]
                        pulse: None,
                    },
                    cancel_token_alpha,
                    deadline,
                    &mut |frame| fill_alpha(frame, cancel_token_alpha, deadline),
                )
            })
        };
        #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
        let (color, alpha) = (encode_color(), encode_alpha());
        #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
        let (color, alpha) = rayon::join(encode_color, encode_alpha);
        let (color, alpha) = (color.at()?, alpha.transpose().at()?);

        let mut serializer_config = zenavif_serialize::Aviffy::new();
        serializer_config
            .matrix_coefficients(match matrix_coefficients {
                MatrixCoefficients::Identity => {
                    zenavif_serialize::constants::MatrixCoefficients::Rgb
                }
                MatrixCoefficients::BT709 => {
                    zenavif_serialize::constants::MatrixCoefficients::Bt709
                }
                MatrixCoefficients::Unspecified => {
                    zenavif_serialize::constants::MatrixCoefficients::Unspecified
                }
                MatrixCoefficients::BT601 => {
                    zenavif_serialize::constants::MatrixCoefficients::Bt601
                }
                MatrixCoefficients::YCgCo => {
                    zenavif_serialize::constants::MatrixCoefficients::Ycgco
                }
                MatrixCoefficients::BT2020NCL => {
                    zenavif_serialize::constants::MatrixCoefficients::Bt2020Ncl
                }
                MatrixCoefficients::BT2020CL => {
                    zenavif_serialize::constants::MatrixCoefficients::Bt2020Cl
                }
                _ => return Err(at!(Error::Unsupported("matrix coefficients"))),
            })
            .premultiplied_alpha(self.premultiplied_alpha);

        let tc = self
            .transfer_characteristics
            .unwrap_or(TransferCharacteristics::SRGB);
        serializer_config.set_transfer_characteristics(map_transfer_characteristics(tc));

        let cp = self.color_primaries.unwrap_or(ColorPrimaries::BT709);
        serializer_config.set_color_primaries(map_color_primaries(cp));

        let pixel_range = self.pixel_range.unwrap_or(PixelRange::Full);
        serializer_config.set_full_color_range(pixel_range == PixelRange::Full);

        if self.chroma_subsampling == ChromaSubsampling::Yuv420 {
            serializer_config.set_chroma_subsampling((true, true));
            serializer_config.set_seq_profile(0); // Main profile for 4:2:0
        }
        if let Some(exif) = &self.exif {
            serializer_config.set_exif(exif.to_vec());
        }
        if let Some(md) = self.mastering_display {
            serializer_config.set_mastering_display(
                [
                    (md.primaries[0].x, md.primaries[0].y),
                    (md.primaries[1].x, md.primaries[1].y),
                    (md.primaries[2].x, md.primaries[2].y),
                ],
                (md.white_point.x, md.white_point.y),
                md.max_luminance,
                md.min_luminance,
            );
        }
        if let Some(cl) = self.content_light {
            serializer_config.set_content_light_level(
                cl.max_content_light_level,
                cl.max_frame_average_light_level,
            );
        }
        if let Some(angle) = self.rotation {
            serializer_config.set_rotation(angle);
        }
        if let Some(axis) = self.mirror {
            serializer_config.set_mirror(axis);
        }
        if let Some(ref icc) = self.icc_profile {
            serializer_config.set_icc_profile(icc.clone());
        }
        if let Some(ref xmp) = self.xmp {
            serializer_config.set_xmp(xmp.clone());
        }
        self.set_still_properties(&mut serializer_config)?;
        let avif_file = serializer_config
            .try_to_vec(
                &color,
                alpha.as_deref(),
                width as u32,
                height as u32,
                input_pixels_bit_depth,
            )
            .map_err(|e| at!(Error::SerializationError(e.to_string())))?;
        let color_byte_size = color.len();
        let alpha_byte_size = alpha.as_ref().map_or(0, |a| a.len());

        Ok(EncodedImage {
            avif_file,
            color_byte_size,
            alpha_byte_size,
        })
    }

    fn set_still_properties(&self, mux: &mut zenavif_serialize::Aviffy) -> Result<()> {
        if self.square_pixels {
            mux.set_pixel_aspect_ratio(1, 1);
        }
        if let Some(ref gm) = self.gain_map {
            mux.set_gain_map(
                gm.av1_data.clone(),
                gm.width,
                gm.height,
                gm.bit_depth,
                gm.metadata.clone(),
            );
            // The gain-map item's av1C must describe its actual payload.
            mux.set_gain_map_chroma_subsampling(zenavif_serialize::ChromaSubsampling {
                horizontal: gm.chroma_subsampling.0,
                vertical: gm.chroma_subsampling.1,
            });
            mux.set_gain_map_monochrome(gm.monochrome);
            if let Some((p, t, m, full)) = gm.alt_colr_cicp {
                mux.set_gain_map_alt_colr(gain_map_alt_colr_box(p, t, m, full)?);
            }
            if let Some(ref icc) = gm.alt_icc {
                mux.set_gain_map_alt_icc(icc.clone());
            }
        }
        Ok(())
    }
}

/// Native endian
#[inline(always)]
fn to_ten(x: u8) -> u16 {
    (u16::from(x) << 2) | (u16::from(x) >> 6)
}

/// Native endian
#[inline(always)]
fn rgb_to_10_bit_gbr(px: rgb::RGB<u8>) -> (u16, u16, u16) {
    (to_ten(px.g), to_ten(px.b), to_ten(px.r))
}

/// Scale 8-bit to 12-bit: [0,255] → [0,4095]
#[inline(always)]
fn to_twelve(x: u8) -> u16 {
    (u16::from(x) << 4) | (u16::from(x) >> 4)
}

/// Native endian
#[inline(always)]
fn rgb_to_12_bit_gbr(px: rgb::RGB<u8>) -> (u16, u16, u16) {
    (to_twelve(px.g), to_twelve(px.b), to_twelve(px.r))
}

#[inline(always)]
fn rgb_to_8_bit_gbr(px: rgb::RGB<u8>) -> (u8, u8, u8) {
    (px.g, px.b, px.r)
}

// const REC709: [f32; 3] = [0.2126, 0.7152, 0.0722];
const BT601: [f32; 3] = [0.2990, 0.5870, 0.1140];

#[inline(always)]
fn rgb_to_ycbcr(px: rgb::RGB<u8>, depth: u8, matrix: [f32; 3]) -> (f32, f32, f32) {
    let max_value = ((1 << depth) - 1) as f32;
    let scale = max_value / 255.;
    let shift = (max_value * 0.5).round();
    let y = (scale * matrix[2]).mul_add(
        f32::from(px.b),
        (scale * matrix[0]).mul_add(f32::from(px.r), scale * matrix[1] * f32::from(px.g)),
    );
    let cb = f32::from(px.b)
        .mul_add(scale, -y)
        .mul_add(0.5 / (1. - matrix[2]), shift);
    let cr = f32::from(px.r)
        .mul_add(scale, -y)
        .mul_add(0.5 / (1. - matrix[0]), shift);
    (y.round(), cb.round(), cr.round())
}

#[inline(always)]
fn gray8_to_limited(v: u8, depth: u8) -> u16 {
    let shift = depth - 8;
    let scaled = (u32::from(v) * (219u32 << shift) + 127) / 255;
    (16u16 << shift) + scaled as u16
}

#[inline(always)]
fn rgb_to_ycbcr_range(
    px: rgb::RGB<u8>,
    depth: u8,
    matrix: [f32; 3],
    pixel_range: PixelRange,
) -> (f32, f32, f32) {
    if pixel_range == PixelRange::Full {
        return rgb_to_ycbcr(px, depth, matrix);
    }
    let scale = f32::from(1u16 << (depth - 8));
    let y_scale = 219.0 * scale / 255.0;
    let c_scale = 224.0 * scale / 255.0;
    let offset = 16.0 * scale;
    let mid = f32::from(1u16 << (depth - 1));
    let rf = f32::from(px.r);
    let gf = f32::from(px.g);
    let bf = f32::from(px.b);
    let luma = matrix[0] * rf + matrix[1] * gf + matrix[2] * bf;
    let y = offset + y_scale * luma;
    let cb = mid + c_scale * (bf - luma) * (0.5 / (1.0 - matrix[2]));
    let cr = mid + c_scale * (rf - luma) * (0.5 / (1.0 - matrix[0]));
    (y.round(), cb.round(), cr.round())
}

#[inline(always)]
fn rgb_to_10_bit_ycbcr_range(
    px: rgb::RGB<u8>,
    matrix: [f32; 3],
    pixel_range: PixelRange,
) -> (u16, u16, u16) {
    let (y, u, v) = rgb_to_ycbcr_range(px, 10, matrix, pixel_range);
    (y as u16, u as u16, v as u16)
}

#[inline(always)]
fn rgb_to_12_bit_ycbcr_range(
    px: rgb::RGB<u8>,
    matrix: [f32; 3],
    pixel_range: PixelRange,
) -> (u16, u16, u16) {
    let (y, u, v) = rgb_to_ycbcr_range(px, 12, matrix, pixel_range);
    (y as u16, u as u16, v as u16)
}

#[inline(always)]
fn rgb_to_8_bit_ycbcr_range(
    px: rgb::RGB<u8>,
    matrix: [f32; 3],
    pixel_range: PixelRange,
) -> (u8, u8, u8) {
    let (y, u, v) = rgb_to_ycbcr_range(px, 8, matrix, pixel_range);
    (y as u8, u as u8, v as u8)
}

pub(crate) fn quality_to_quantizer(quality: f32) -> u8 {
    let q = quality.clamp(1., 100.) / 100.;
    let x = if q >= 0.70 {
        (1. - q) * 1.4 // Q70-100 → qindex 0-107
    } else if q > 0.10 {
        0.42 + (0.70 - q) * 0.85 // Q10-70 → qindex 107-237
    } else {
        0.93 + (0.10 - q) * 0.78 // Q1-10 → qindex 237-255
    };
    (x.min(1.0) * 255.).round() as u8
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct SpeedTweaks {
    pub speed_preset: u8,
    #[cfg(feature = "imazen")]
    pub palette: Option<PaletteMode>,

    pub fast_deblock: Option<bool>,
    pub reduced_tx_set: Option<bool>,
    pub tx_domain_distortion: Option<bool>,
    pub tx_domain_rate: Option<bool>,
    pub encode_bottomup: Option<bool>,
    pub rdo_tx_decision: Option<bool>,
    pub cdef: Option<bool>,
    /// loop restoration filter
    pub lrf: Option<bool>,
    pub sgr_complexity_full: Option<bool>,
    pub use_satd_subpel: Option<bool>,
    pub inter_tx_split: Option<bool>,
    pub fine_directional_intra: Option<bool>,
    pub complex_prediction_modes: Option<bool>,
    pub partition_range: Option<(u8, u8)>,
    pub segmentation: Option<SegmentationLevel>,
    pub lru_on_skip: Option<bool>,
    pub non_square_partition_max_threshold: Option<BlockSize>,
    /// Offer AV1's mixed 3-way partition types (HORZ_A/B, VERT_A/B) in the
    /// RDO search. ~1.5x encode time for a small compression win — the s1
    /// "deep" mode ingredient (zenrav1e#27).
    pub mixed_3way_partitions: Option<bool>,
    /// Top-7 keyframe intra RDO via `ComplexKeyframes` +
    /// `filter_intra=Some(false)` (the zenrav1e#5-safe form) — the P2HEADS
    /// measured global fast-tier arm (see `S6_INTRA7_LIVE`).
    pub intra_top7: Option<bool>,
    /// Recursion depth of the topdown SPLIT-trial cost refinement (1 = the
    /// shipped one-level estimate; measured depth-2 verdict below at the
    /// `split_trial_depth` arm — zenrav1e#27).
    pub split_trial_depth: Option<u8>,
    /// Decoupled intra tx-SIZE RDO (zenrav1e `rdo_tx_size_override`): keep
    /// the tx-size search alive at tiers whose `rdo_tx_decision` is off,
    /// without re-enabling the tx-TYPE search (DCT-only). The s6-s8 arm of
    /// the FASTWINS P0 decomposition — see `S6_TX_SIZE_RDO_LIVE`.
    pub rdo_tx_size_override: Option<bool>,
    #[cfg(feature = "__expert")]
    rdo_tx_type_override: Option<bool>,
    /// Depth cap for the intra tx-size RDO walk (zenrav1e
    /// `rdo_tx_size_depth`): 1 = largest + one split level, the measured
    /// sweet spot of the P0 decomposition (depth 2 adds ~-0.7% median BD
    /// for +10% time).
    pub rdo_tx_size_depth: Option<u8>,
    /// P1 partition-pruning arm (zenrav1e `topdown_prune`, P1PART
    /// 2026-07-04): NONE-first top-down candidate walk + the opt-in gates
    /// below, used to keep HORZ/VERT partitions affordable at fast tiers
    /// whose tables previously amputated them. See `S6_PART_PRUNE_LIVE`.
    pub prune_none_breakout: Option<f32>,
    pub prune_rect_margin: Option<f32>,
    /// `Some(0.0)` = HORZ_4/VERT_4 (and mixed 3-way) candidates evaluated
    /// only on SPLIT-dominant blocks (the one-sided NONE-dominance gate at
    /// margin 0: any NONE advantage over the SPLIT-trial estimate skips
    /// them) while HORZ/VERT stay unconditionally live — the shipped s4-s8
    /// configuration.
    pub prune_four_way_margin: Option<f32>,
    pub prune_homogeneity_gate: Option<f32>,
    /// SATD-decides intra budget (zenrav1e `num_modes_rdo_override`,
    /// 071e9844): cap the number of SATD-ranked intra candidates that get
    /// full RD. `Some(1)` = RD codes only the SATD winner — the aom
    /// winner_mode_reduction analog, the S10-program s9'/s10' ingredient
    /// (see `S10_RETIER_LIVE`).
    pub num_modes_rdo_override: Option<u8>,
    pub min_tile_size: u16,
}

impl SpeedTweaks {
    // READ BEFORE RE-TUNING ANY GATE BELOW. Several of these consts cite
    // `benchmarks/gate_flip_summary_2026-08-06.tsv` for their RD evidence.
    // That record was scored through rav1d-safe a6a7e232 on aarch64 — the
    // wrong side of the aarch64 NEON conformance campaign of 2026-08-07/08
    // (302/766 dav1d vectors matching before it, 766/766 after). So its
    // ssim2-derived columns are invalid: `ssim2` itself and, because they are
    // integrated/interpolated over that axis, `bd_rate_pct` and
    // `bytes_ratio_at_ssim2_*`. Any BD-rate percentage quoted below inherits
    // that. What is NOT affected, and is measured rather than assumed: every
    // byte-level claim (sha-identity, the "INERT at 64 px" byte-identity note
    // on S1_DEEP_ARMS_LIVE, the byte-liveness and encode-cost tables) and the
    // 10-bit HDR tail numbers on S6_TX_SIZE_RDO_LIVE — the 10-bit path was
    // measured not to move anywhere across the rev range. Full notice: the
    // banner at the top of `benchmarks/gate_flip_summary_2026-08-06.tsv.meta`;
    // corroborating measurement: `benchmarks/rav1d_pin_66f58fa6_2026-08-29`.
    // Re-measure an ssim2 baseline on the current pin before the next flip.

    /// Master switch for the speed-1 "deep" arms (mixed 3-way partitions,
    /// unconditional tx RDO, tuned partition range, deeper SPLIT trial).
    /// LIVE since the zenrav1e dep moved to master/0.2.0 (the knobs the deep
    /// arms rely on landed after 0.1.4); see zenrav1e#27. Speed 1 is no longer
    /// byte-identical to speed 2 — that is the point of the row.
    /// Re-measured on the dep-bump config (`benchmarks/gate_flip_summary_
    /// 2026-08-06.tsv`, tune-off — see the GATE_FLIP note there about the
    /// difference from the tune-ss2 conditions the arms were originally fit
    /// under). Scope note: the arms are INERT at the 64 px tier on that
    /// corpus (byte-identical pre/post at every quality) — the deep partition
    /// levers have nothing to reach on a sub-superblock frame.
    const S1_DEEP_ARMS_LIVE: bool = true;

    /// Master switch for the s6-s8 depth-1 tx-size RDO arms (FASTWINS P0,
    /// FAST_TIER_PARITY_PLAN; zenavif benchmarks/rd_gap_fastwins_2026-07-04
    /// .tsv). The s4->s6 cliff decomposition measured that the coupled
    /// `rdo_tx_decision` boolean's two halves price very differently at s6
    /// (train26, tune-ss2, vs s6-base): depth-1 tx-SIZE RDO with DCT-only
    /// types recovers 51% of the whole s6->s4 RD step (median ssim2 BD
    /// -2.8%, butteraugli-3n -4.4%, butteraugli-max -6.7%, 19-20/24 images
    /// better) at ~1.5x encode time, while the tx-TYPE half costs 2.4x for
    /// -4.5% ssim2 with a butteraugli-max VETO (+0.29 median, better on only
    /// 10/23) — so only the size half ships. Wedge-family recovery at s6:
    /// 6000 scans -14.2%, 9000 clipart -21.8%, 5000 nps -11.3%, 9226
    /// AI-products -7.4% (the traffic-weighted wedge). s8 mirrors it
    /// (-2.9/-4.4/-6.5 at 1.4x). Known cost: fam-7000 plots pay +2..18%
    /// bytes on ~3 KB near-lossless-floor files (worst 7050 +19 BD) — the
    /// class the intraBC/near-lossless program owns, accepted per the
    /// wins+median rule. LIVE since the zenrav1e dep moved to master/0.2.0
    /// (the `rdo_tx_size_override`/`rdo_tx_size_depth` knobs landed after
    /// 0.1.4). Re-measured composed on the dep-bump config:
    /// `benchmarks/gate_flip_summary_2026-08-06.tsv`.
    ///
    /// KNOWN 10-BIT SIDE EFFECT — read before re-tuning this arm. Arming it
    /// widens the worst-case per-channel error on isolated specular impulses
    /// in 10-bit identity-matrix (GBR) encodes, which turns zenavif's
    /// `tests/hdr_roundtrip.rs::pq10_pixel_fidelity_within_bounds` red:
    /// q95/s8 max |Δ| 607 → 1281 in 16-bit units against that test's 900
    /// budget (`S6_PART_PRUNE_LIVE` alone takes it to 960; `S1_DEEP_ARMS_LIVE`
    /// and `S10_RETIER_LIVE` do not apply at s8 and are exactly inert there —
    /// bisected with `examples/hdr_pq10_probe.rs`, which reproduces that test
    /// inside this crate). It is an RD reallocation, not corruption: exactly
    /// ONE cell of 9,216 crosses the budget (a single max-white specular
    /// pixel, 1023 → 1003 in ten-bit units, one channel), the ramp and
    /// colour-patch regions are unchanged in their maxima (461/420 both
    /// sides), mean |Δ| IMPROVES at every quality, and bytes drop 18-25%.
    /// Compared at matched BYTES rather than at a matched quality *setting*
    /// the arm wins the tail too: baseline q90 = 1125 B / max 1665 / mean 85
    /// versus armed q95 = 1127 B / max 1281 / mean 47. Caveats: n = 1
    /// synthetic fixture, no perceptual metric on the 10-bit path, and this
    /// arm's whole fitting record is 8-bit YCbCr. Whether that test's 900
    /// budget should move is a user decision and was deliberately NOT taken
    /// here. Full record: the "10-BIT HDR TAIL" section of
    /// `benchmarks/gate_flip_summary_2026-08-06.tsv.meta`.
    const S6_TX_SIZE_RDO_LIVE: bool = true;

    /// Master switch for the s4-s8 rect-partition liveness arms (P1PART
    /// 2026-07-04, FAST_TIER_PARITY_PLAN P1 lever 1; zenavif
    /// benchmarks/rd_gap_p1part_2026-07-04.tsv). The speed table amputated
    /// HORZ/VERT at s4+ (`non_square_partition_max_threshold` 8×8) and the
    /// SPEED_LADDER wedge map attributed the un-recovered share of the
    /// interiors/food/nature families to exactly that. Ships the measured
    /// gate triple over 16×16-threshold liveness: NONE-first walk +
    /// skip-gated `none_breakout` 1.0 + 16-parent 4-ways restricted to
    /// SPLIT-dominant blocks (`four_way_margin=0.0`, one-sided) +
    /// homogeneity vargate 2.0 — cheaper than the same liveness ungated at
    /// every tier (solo 2.16/2.08/1.75× vs 2.33/2.23/1.91× at s6/s8/s4).
    /// Full-grid 12-q confirms (train26 tune-ss2, vs s6+size1 / s8+size1 /
    /// stock-s4 bases; ssim2/ba3n/bamax medians): s6 −2.89/−2.51/−2.45
    /// (24/24 both primaries), s8 −3.00/−2.49/−2.86 (24/24), s4
    /// −1.94/−2.32/−2.74 (22/23) — no butteraugli-max veto anywhere.
    /// Ladder movement (photos, vs cached aom-allintra arms): s6 vs
    /// cpu4def-ai +1.4→−4.6/−6.3 (crossed both metrics), vs cpu4iq-ai
    /// +7.1→+2.9/+0.9; s8 vs cpu6iq-ai +0.3→−3.6/−5.1 (crossed); s4 vs
    /// cpu2def-ai +2.8→−0.9/−5.6 (crossed). s6 per-family recovery of the
    /// remaining (s6+size1)→s4 step: interiors 60%, food 68%, nps 63%,
    /// scans 183%, screens 175%, ALL 77%. Honest budget note: the ~1.7×
    /// per-lever aspiration is NOT met — the cheapest liveness point IS
    /// 1.75-2.2×; rects-only (`four_way_margin=-1.0`, no other gates)
    /// measured −2.40 median at ~1.8× solo as the fallback, and the
    /// beyond-budget vargate/max32 arms (88-104% step recovery at
    /// 2.4-2.9×) are recorded as P2 per-image-hint targets.
    /// The beyond-budget points (homogeneity-vargate arms at 2.4-2.9×
    /// keeping 88-104% of the remaining s6→s4 step) are recorded in the TSV
    /// as P2 per-image-hint targets, not shipped. Gate decomposition:
    /// NONE-dominance margins on rects are a measured dead end (26-48%
    /// retention in both semantics), the skip-gated none_breakout is a null
    /// at every τ, and the 4×4-log-var homogeneity gate is the one gate
    /// that pays — but it exceeds the per-lever time budget, so the shipped
    /// config is pure liveness + 4-way-off. LIVE since the zenrav1e dep
    /// moved to master/0.2.0 (the `topdown_prune` knob landed after 0.1.4);
    /// arming it also un-gates the 16×16 `non_square_partition_max_threshold`
    /// value, which was already live in bottom-up edge-superblock coding.
    /// SCOPE CAVEAT: the shipped band is 4..=8, but the P1PART record above
    /// only measured s4, s6 and s8 — s5 and s7 ride along un-fit. The
    /// dep-bump re-measurement (`benchmarks/gate_flip_summary_2026-08-06
    /// .tsv`) covers all five rows; keep s5/s7 in any future refit.
    const S6_PART_PRUNE_LIVE: bool = true;

    /// Master switch for the s6-s8 top-7 keyframe intra RDO arm (P2HEADS
    /// 2026-07-04, FAST_TIER_PARITY_PLAN P2 head-3 axis; zenavif
    /// benchmarks/rd_gap_p2heads_2026-07-04.tsv). The table forces
    /// `Simple` (top-3 intra RDO) at every speed as the zenrav1e#5
    /// filter_intra guard; the safe top-7 form is `ComplexKeyframes` +
    /// `filter_intra=Some(false)` (the override knob landed
    /// zenrav1e@49982460, post-0.1.4). Measured on train26 (coarse 6-q,
    /// tune-ss2, veto-adjusted per-image BD): s6 −0.56 med / −0.72 mean
    /// (17/24 better), s8 −1.17 med / −1.03 mean (16/24), composition-
    /// stable on the P1 partition ship point (−0.51 med on-ship), one
    /// +1.4 regressor (8268 screenshot) with no per-image feature
    /// structure at n=24 → a GLOBAL arm, not a zenavif head. On the P2
    /// composed fast mode it added −0.39 med (train26) / −1.34 med (VAL:
    /// composed+i7 −5.32 vs base, 13/13 better, 0 butteraugli vetoes).
    /// Solo cost: see the P2HEADS TSV timing section (p2t_intra7*).
    ///
    /// The zenrav1e dep bump (master/0.2.0) satisfied this arm's release
    /// condition — the `filter_intra` override is present and the apply
    /// block below is live — but the const is STILL FALSE, deliberately, and
    /// NOT because the arm measures badly. Arming it changes the s6-s8
    /// *default* prediction-mode setting from forced-`Simple` to
    /// `ComplexKeyframes` + `filter_intra=Some(false)`, and two
    /// `expert_tests` (`complex_prediction_modes_false_matches_default`,
    /// `partition_range_fixed_16_changes_bytes`) assert the old default on a
    /// speed-6 fixture. Those tests are not wrong to fail — their premise
    /// genuinely changed — but fixing them means editing test fixtures, which
    /// needs a human decision, so the arm waits rather than the tests being
    /// weakened.
    ///
    /// MEASURED, and it is a WIN — this const is NOT false for RD reasons.
    /// Isolated on the dep-bump config (2026-08-06,
    /// `benchmarks/gate_flip_summary_2026-08-06.tsv`, comparison
    /// `intra7_isolated` = 4-arm shipped vs 5-arm; 5 content classes ×
    /// {64,256,1024} px × q5-100 step 5, tune-off, pareto-front ssim2
    /// BD-rate), it reproduces the train26 numbers above closely:
    /// **s6 −0.55% median BD (n=14 curves), s7 −1.29% (n=13), s8 −1.29%
    /// (n=13)**, with every other speed row byte-identical (100/100 cells) —
    /// which also proves the apply block is live and correctly bounded to
    /// 6..=8.
    /// TO ARM: repoint those two tests at a speed outside the 6..=8 band
    /// (their assertions do not need to change — only the fixture speed, so
    /// the premise they encode is true again), then flip this to `true`.
    const S6_INTRA7_LIVE: bool = false;

    /// Small-rendition effort mode (zenavif size-decay non-tune A/B,
    /// 2026-07-03): keep tx-size/type RDO ON at high quality when the frame's
    /// long edge is below 1024. Measured (tune-off s2, 12 photo-like train
    /// origins x 16-q, vs the byte-identical baseline): median ssim2 BD
    /// +0.80 @256 / +0.88 @512, arm better 12/12 at BOTH sizes, butteraugli
    /// 3n +2.5/+1.7 agreeing; moves the vs-aom-cpu2 median from +4.17 to
    /// +3.31 @256 and +0.81 to -0.46 @512. Cost is confined to the hi-q band
    /// where the gate flips (~6.5x those cells: ~0.3->2.0 s @256), which is
    /// the point: small frames are where deep search is affordable — the
    /// same philosophy as libaom's resolution-keyed speed features. FALSE
    /// FLIPPED ON 2026-07-03 per user policy sign-off ("you can flip the
    /// smallpx rdo live on"): small renditions (long_edge < 1024) keep
    /// tx-size/type RDO at every quality. Measured (size-decay A/B,
    /// pre-registered rule; the A/B convicted NO default -- this is a
    /// uniform win with size-conditional COST taken deliberately):
    /// VAL +1.44% ssim2 BD @256 / +1.30% @512 (12/12 both), butteraugli
    /// +3.7/+2.9, vs-cpu2 val 512 flips negative; ~6.5x encode time on the
    /// changed high-q small-frame cells only; >=1024 byte-identical by
    /// construction. Record: zenavif docs/RD_GAP_VS_LIBAOM.md "Non-tune size
    /// decay isolation A/B" + benchmarks/hyperparam_sizedecay_nontune_2026-07-03.tsv.
    const SMALL_PX_RDO_TX_LIVE: bool = true;

    /// 2026-09-07 correction: the historical SATD-one-candidate arm described
    /// below is no longer the default. It was fitted under a different tune;
    /// the as-shipped audit in benchmarks/quality_drift_2026-09-07.md restores
    /// the preset's full mode budget while retaining CDEF/transform choices.
    /// The percentages below describe the historical fit, not the current row.
    ///
    /// Master switch for the S10-program re-tiered s9/s10 rows (2026-07-05,
    /// zenavif docs/S10_PROGRAM.md + benchmarks/rd_gap_s10_2026-07-05.tsv).
    /// The JPEG-anchored scoreboard measured the shipped s10 row LOSING to
    /// mozjpeg-class JPEG outright on bytes at matched ssim2 (registry
    /// config 1.05-1.06x jpeg-moz at ssim2<=60, >=1.0 in 7/12 train26
    /// families; with the ss2 tune 0.79-0.84x at 4.6x jpeg-moz encode
    /// time), and decomposed the cliff: `tx_domain_rate` -7.45% median
    /// ssim2 BD for 1.14x (22/22 better, all three metrics), CDEF-on
    /// -1.70% at 1.04x (22-23/23), the (16,16) partition floor -13.5/-17.1/
    /// -20.7 at s9 (23/23), depth-1 tx-size RDO -7.8/-13.3/-13.0 at 1.49x;
    /// fine-directional-intra and reduced_tx_set measured null, (8,32)
    /// ruled out (+10/+18 — 32px blocks misprice under TX LARGEST).
    /// Re-tiered rows (measured composed, train26 6q, tune-ss2+palette,
    /// 0 CELLFAIL / 0 PALCONF failures anywhere):
    ///   s10' = txdr off + CDEF on + SATD-decides intra (num_modes_rdo 1):
    ///          the c11 arm — see the TSV; c1 (txdr+cdef alone) is -8.8%
    ///          median BD at 1.24x, SATD-decides claws back ~19% time.
    ///   s9'  = s10' + partition floor (8,16) + depth-1 tx-size RDO: the
    ///          c7/c13 shape — -28.9/-33.8/-31.2 median BD vs the old s10
    ///          rung at 2.09x its RD-pass time (~678 solo ms/MP = 9.2x
    ///          mozjpeg-class JPEG, bytes 0.54-0.61x JPEG at matched ssim2
    ///          50-80); the old s9 (411 ms/MP) sat at 0.67-0.78x.
    /// The old rungs were off the pareto the moment the scoreboard anchor
    /// became JPEG; the re-tiered ladder is monotone: s10' ~340 ms/MP →
    /// s9' ~680 → s8-composed ~2394 (solo internal, 1 MP renditions).
    /// LIVE since the zenrav1e dep moved to master/0.2.0 (the tx-size and
    /// `num_modes_rdo_override` knobs landed after 0.1.4).
    /// CONDITIONS CAVEAT, read before trusting the numbers above: the S10
    /// program measured these rows under `Tune::Ssimulacra2` +
    /// `PaletteMode::Auto`, and ravif still selects NEITHER (its tune is
    /// Psychovisual / StillImage, and there is no palette pass-through yet).
    /// So the rows ship in a configuration the original grid did not cover.
    /// They were therefore re-measured as-shipped, tune-off, at the dep bump:
    /// `benchmarks/gate_flip_summary_2026-08-06.tsv`. Revisit both rows if
    /// a tune/palette pass-through ever lands.
    /// Alpha-channel caveat: these rows also govern the alpha (Cs400)
    /// encode; the corpus carries no alpha — cost impact there unmeasured.
    const S10_RETIER_LIVE: bool = true;

    pub fn from_my_preset(speed: u8, quantizer: u8, long_edge: usize) -> Self {
        // Use fixed quantizer thresholds instead of quality_to_quantizer()
        // so these don't shift when the quality curve changes
        let low_quality = quantizer > 150; // ~Q50 and below
        let high_quality = quantizer < 80; // ~Q80 and above
        let max_block_size = if high_quality { 16 } else { 64 };
        let small_px_rdo_tx = Self::SMALL_PX_RDO_TX_LIVE && long_edge < 1024 && long_edge > 0;

        Self {
            speed_preset: speed,

            // Speed 1 is the "deep" maximum-RD mode (no longer byte-identical
            // to speed 2): mixed 3-way partition types, unconditional
            // tx-size/type RDO, and partition_range (4,32) at every quality —
            // the winner of the 16/32/64 s1-bundle ablation (zenavif
            // benchmarks/rd_gap_s1_2026-07-02.tsv; 64 helps only a few smooth
            // images and bleeds elsewhere, 16 starves large blocks).
            partition_range: Some(match speed {
                0 => (4, 64.min(max_block_size)),
                1 if Self::S1_DEEP_ARMS_LIVE => (4, 32.min(max_block_size)),
                1 if low_quality => (4, 64.min(max_block_size)),
                2 if low_quality => (4, 32.min(max_block_size)),
                1..=4 => (4, 16),
                5..=8 => (8, 16),
                // S10 program: the (16,16) floor was the s9 cliff's dominant
                // owner (-13.5/-17.1/-20.7 median BD, 23/23; S10_RETIER_LIVE).
                9 if Self::S10_RETIER_LIVE => (8, 16),
                _ => (16, 16),
            }),

            // ComplexAll only affects inter frames — for AVIF still images
            // (all keyframes), ComplexKeyframes already searches all intra modes.
            // ComplexAll triggers filter_intra RDO paths with broken cost estimation
            // (see zenrav1e#5), causing 12 dB PSNR regression at speed 1.
            complex_prediction_modes: Some(false),
            sgr_complexity_full: Some(speed <= 2),
            // Bottom-up partition search interacts badly with QM: the RDO
            // cost model doesn't account for QM's frequency-dependent weights,
            // causing bottomup to select partitions that are suboptimal under QM.
            // Disabling produces identical quality with QM off and 2-3x faster.
            // TODO: fix the bottomup RDO cost model to account for QM weights
            encode_bottomup: Some(false),

            // big blocks disabled at 3

            // these two are together?
            // Speed 1 keeps tx RDO on at every quality: the !high_quality
            // gate is a matched-speed tradeoff (~7.5x time at -Q80-95 for
            // -5.7% median bytes AND better ssim2 — measured 2026-07-01,
            // zenavif docs/RD_GAP_VS_LIBAOM.md §6b); s1 deliberately spends
            // that time.
            rdo_tx_decision: Some(if speed <= 1 && Self::S1_DEEP_ARMS_LIVE {
                true
            } else if small_px_rdo_tx && speed <= 4 {
                // Small-rendition effort mode: see SMALL_PX_RDO_TX_LIVE.
                true
            } else {
                speed <= 4 && !high_quality // it tends to blur subtle textures
            }),
            reduced_tx_set: Some(speed == 4 || speed >= 9), // It interacts with tx_domain_distortion too?

            // 4px blocks disabled at 5
            fine_directional_intra: Some(speed <= 6),
            fast_deblock: Some(speed >= 7 && !high_quality), // mixed bag?

            // 8px blocks disabled at 8
            lrf: Some(low_quality && speed <= 8), // hardly any help for hi-q images. recovers some q at low quality
            // S10 program: CDEF forced on at s9/s10 measured -1.70/-2.45/
            // -1.89 median BD at 1.04x (22-23/23 better) at s10; +0.30
            // marginal at s9 (S10_RETIER_LIVE).
            cdef: Some(if Self::S10_RETIER_LIVE && speed >= 9 {
                true
            } else {
                low_quality && speed <= 9
            }), // hardly any help for hi-q images. recovers some q at low quality

            inter_tx_split: Some(speed >= 9), // mixed bag even when it works, and it backfires if not used together with reduced_tx_set
            // The "10% larger files" was under-sold: on the JPEG-anchored
            // scoreboard txdr costs -7.45% median ssim2 BD (22/22 better off,
            // all metrics) for only 1.14x time — the s10 cliff's #1 owner
            // (S10_RETIER_LIVE turns it off).
            tx_domain_rate: Some(speed >= 10 && !Self::S10_RETIER_LIVE), // 20% faster, but also 10% larger files!

            tx_domain_distortion: None, // very mixed bag, sometimes helps speed sometimes it doesn't
            use_satd_subpel: Some(false), // doesn't make sense
            segmentation: Some(if speed <= 2 {
                SegmentationLevel::Complex
            } else {
                SegmentationLevel::Simple
            }),
            lru_on_skip: Some(speed <= 1),
            non_square_partition_max_threshold: Some(match speed {
                0..=2 => BlockSize::BLOCK_64X64,
                3 => BlockSize::BLOCK_32X32,
                // s4-s8 rect liveness (P1PART; see S6_PART_PRUNE_LIVE). The
                // value itself must stay gated: it is live in bottom-up
                // edge-superblock coding even on registry zenrav1e builds.
                // s9-s10 unmeasured (s10's 16×16 block floor would make
                // 16×16-threshold rects its ONLY split shapes): keep 8×8.
                4..=8 if Self::S6_PART_PRUNE_LIVE => BlockSize::BLOCK_16X16,
                _ => BlockSize::BLOCK_8X8,
            }),
            mixed_3way_partitions: Some(speed <= 1 && Self::S1_DEEP_ARMS_LIVE),
            // s6-s8 top-7 keyframe intra RDO (P2HEADS head-3 axis; see
            // S6_INTRA7_LIVE). None elsewhere = the forced-Simple top-3
            // (s2-s5 unmeasured for this arm; s9-s10 drop angle deltas so
            // the top-7 premium is a different question there).
            intra_top7: if Self::S6_INTRA7_LIVE && (6..=8).contains(&speed) {
                Some(true)
            } else {
                None
            },
            // Depth 2 was measured (2026-07-02 s1 ablation): it rescues the
            // worst outliers and turns the mean negative, but loses the
            // pre-registered wins+median rule vs depth 1 at (4,32) — ships 1.
            split_trial_depth: Some(1),
            // s6-s8 keep depth-1 intra tx-SIZE RDO (DCT-only): the measured
            // half of the s4->s6 rdo_tx cliff that pays for itself (see
            // S6_TX_SIZE_RDO_LIVE). None elsewhere = follow rdo_tx_decision
            // exactly (s2-s4 coupled behavior unchanged; s9-s10 unmeasured).
            rdo_tx_size_override: if (Self::S6_TX_SIZE_RDO_LIVE && (6..=8).contains(&speed))
                || (Self::S10_RETIER_LIVE && speed == 9)
            {
                Some(true)
            } else {
                None
            },
            #[cfg(feature = "__expert")]
            rdo_tx_type_override: None,
            rdo_tx_size_depth: if (Self::S6_TX_SIZE_RDO_LIVE && (6..=8).contains(&speed))
                || (Self::S10_RETIER_LIVE && speed == 9)
            {
                Some(1)
            } else {
                None
            },
            // s4-s8 keep HORZ/VERT live (rect threshold 16×16, gated above)
            // under the NONE-first topdown_prune walk with the measured
            // gate triple: skip-gated none_breakout τ=1.0, 16-parent
            // 4-ways restricted to SPLIT-dominant blocks (one-sided margin
            // 0.0), homogeneity vargate 2.0 — cheaper than the same
            // liveness without the gates at every tier (solo 2.16/2.08/
            // 1.75× vs 2.33/2.23/1.91× at s6/s8/s4) at equal RD (see
            // S6_PART_PRUNE_LIVE). All-None elsewhere = historical
            // candidate walk exactly.
            prune_none_breakout: if Self::S6_PART_PRUNE_LIVE && (4..=8).contains(&speed) {
                Some(1.0)
            } else {
                None
            },
            prune_rect_margin: None,
            prune_four_way_margin: if Self::S6_PART_PRUNE_LIVE && (4..=8).contains(&speed) {
                Some(0.0)
            } else {
                None
            },
            prune_homogeneity_gate: if Self::S6_PART_PRUNE_LIVE && (4..=8).contains(&speed) {
                Some(2.0)
            } else {
                None
            },
            // Keep the preset's full intra mode budget. The former one-candidate
            // cap regressed the shipped tune's photo RD; removing it improves
            // matched-quality rate on all 35 audited photo/screen images (median
            // -3.33%, ~1.23x encode time). CDEF and transform-domain choices stay
            // independently live. The backend's explicit mode-budget knob and
            // its application below are retained.
            num_modes_rdo_override: None,
            #[cfg(feature = "imazen")]
            palette: None,
            min_tile_size: match speed {
                0 => 4096,
                1 => 2048,
                2 => 1024,
                3 => 512,
                4 => 256,
                _ => 128,
            } * if high_quality { 2 } else { 1 },
        }
    }

    #[cfg(feature = "__expert")]
    fn apply_fast_tier(&mut self, tx: Option<crate::expert::FastTierTx>, max32: bool) {
        use crate::expert::FastTierTx;
        match tx {
            Some(FastTierTx::Largest) => self.rdo_tx_size_override = Some(false),
            Some(FastTierTx::Min) => {
                self.rdo_tx_size_override = Some(true);
                self.rdo_tx_size_depth = Some(1);
                self.rdo_tx_type_override = Some(true);
                self.reduced_tx_set = Some(true);
            }
            None => {}
        }
        if max32 {
            let min = self.partition_range.map_or(8, |(min, _)| min);
            self.partition_range = Some((min, 32));
            self.non_square_partition_max_threshold = Some(BlockSize::BLOCK_16X16);
            self.prune_four_way_margin = None;
        }
    }

    pub(crate) fn speed_settings(&self) -> SpeedSettings {
        let mut speed_settings = SpeedSettings::from_preset(self.speed_preset);
        #[cfg(feature = "imazen")]
        if let Some(mode) = self.palette {
            speed_settings.prediction.palette = mode;
        }

        speed_settings.multiref = false;
        speed_settings.rdo_lookahead_frames = 1;
        speed_settings.scene_detection_mode = SceneDetectionSpeed::None;
        speed_settings.motion.include_near_mvs = false;

        if let Some(v) = self.fast_deblock {
            speed_settings.fast_deblock = v;
        }
        if let Some(v) = self.reduced_tx_set {
            speed_settings.transform.reduced_tx_set = v;
        }
        if let Some(v) = self.tx_domain_distortion {
            speed_settings.transform.tx_domain_distortion = v;
        }
        if let Some(v) = self.tx_domain_rate {
            speed_settings.transform.tx_domain_rate = v;
        }
        if let Some(v) = self.encode_bottomup {
            speed_settings.partition.encode_bottomup = v;
        }
        if let Some(v) = self.rdo_tx_decision {
            speed_settings.transform.rdo_tx_decision = v;
        }
        if let Some(v) = self.cdef {
            speed_settings.cdef = v;
        }
        if let Some(v) = self.lrf {
            speed_settings.lrf = v;
        }
        if let Some(v) = self.inter_tx_split {
            speed_settings.transform.enable_inter_tx_split = v;
        }
        if let Some(v) = self.sgr_complexity_full {
            speed_settings.sgr_complexity = if v {
                SGRComplexityLevel::Full
            } else {
                SGRComplexityLevel::Reduced
            }
        }
        if let Some(v) = self.use_satd_subpel {
            speed_settings.motion.use_satd_subpel = v;
        }
        if let Some(v) = self.fine_directional_intra {
            speed_settings.prediction.fine_directional_intra = v;
        }
        if let Some(v) = self.complex_prediction_modes {
            speed_settings.prediction.prediction_modes = if v {
                PredictionModesSetting::ComplexAll
            } else {
                PredictionModesSetting::Simple
            }
        }
        // Must stay AFTER the complex_prediction_modes apply (it refines the
        // forced-Simple guard); see S6_INTRA7_LIVE.
        if self.intra_top7 == Some(true) {
            speed_settings.prediction.prediction_modes = PredictionModesSetting::ComplexKeyframes;
            speed_settings.prediction.filter_intra = Some(false);
        }
        if let Some((min, max)) = self.partition_range {
            debug_assert!(min <= max);
            fn sz(s: u8) -> BlockSize {
                match s {
                    4 => BlockSize::BLOCK_4X4,
                    8 => BlockSize::BLOCK_8X8,
                    16 => BlockSize::BLOCK_16X16,
                    32 => BlockSize::BLOCK_32X32,
                    64 => BlockSize::BLOCK_64X64,
                    128 => BlockSize::BLOCK_128X128,
                    _ => panic!("bad size {s}"),
                }
            }
            speed_settings.partition.partition_range = PartitionRange::new(sz(min), sz(max));
        }
        if let Some(v) = self.segmentation {
            speed_settings.segmentation = v;
        }
        if let Some(v) = self.lru_on_skip {
            speed_settings.lru_on_skip = v;
        }
        if let Some(v) = self.non_square_partition_max_threshold {
            speed_settings.partition.non_square_partition_max_threshold = v;
        }
        // See S1_DEEP_ARMS_LIVE:
        if let Some(v) = self.mixed_3way_partitions {
            speed_settings.partition.mixed_3way_partitions = v;
        }
        if let Some(v) = self.split_trial_depth {
            speed_settings.partition.split_trial_depth = v;
        }
        // See S6_TX_SIZE_RDO_LIVE (and the s9 row of S10_RETIER_LIVE):
        if let Some(v) = self.rdo_tx_size_override {
            speed_settings.transform.rdo_tx_size_override = Some(v);
        }
        #[cfg(feature = "__expert")]
        if let Some(v) = self.rdo_tx_type_override {
            speed_settings.transform.rdo_tx_type_override = Some(v);
        }
        if let Some(v) = self.rdo_tx_size_depth {
            speed_settings.transform.rdo_tx_size_depth = Some(v);
        }
        // See S10_RETIER_LIVE:
        if let Some(v) = self.num_modes_rdo_override {
            speed_settings.prediction.num_modes_rdo_override = Some(v);
        }
        // See S6_PART_PRUNE_LIVE:
        if self.prune_none_breakout.is_some()
            || self.prune_rect_margin.is_some()
            || self.prune_four_way_margin.is_some()
            || self.prune_homogeneity_gate.is_some()
        {
            speed_settings.partition.topdown_prune = Some(TopdownPartitionPrune {
                none_breakout: self.prune_none_breakout,
                rect_margin: self.prune_rect_margin,
                four_way_margin: self.prune_four_way_margin,
                homogeneity_gate: self.prune_homogeneity_gate,
            });
        }

        speed_settings
    }
}

struct Av1EncodeConfig {
    pub width: usize,
    pub height: usize,
    pub bit_depth: usize,
    pub quantizer: usize,
    pub speed: SpeedTweaks,
    /// 0 means num_cpus
    pub threads: Option<usize>,
    pub pixel_range: PixelRange,
    pub chroma_sampling: ChromaSampling,
    pub color_description: Option<ColorDescription>,
    pub mastering_display: Option<MasteringDisplay>,
    pub content_light: Option<ContentLight>,
    #[cfg(feature = "imazen")]
    pub enable_qm: bool,
    #[cfg(feature = "imazen")]
    pub enable_vaq: bool,
    #[cfg(feature = "imazen")]
    pub vaq_strength: f64,
    #[cfg(feature = "imazen")]
    pub tune_still_image: bool,
    #[cfg(feature = "imazen")]
    pub lossless: bool,
    #[cfg(feature = "imazen")]
    pub seg_boost: f64,
    // Stored on the `Av1EncodeConfig` for forward-compat plumbing,
    // but actually consumed via `SpeedTweaks` before the config is
    // built — so the fields here are write-only.
    #[cfg(feature = "imazen")]
    #[allow(dead_code)]
    pub override_cdef: Option<bool>,
    #[cfg(feature = "imazen")]
    #[allow(dead_code)]
    pub override_rdo_tx_decision: Option<bool>,
    #[cfg(feature = "imazen")]
    pub enable_trellis: bool,
    /// Per-superblock AC quantizer scale map forwarded to zenrav1e as
    /// `FrameHints::sb_q_scale` (live — see [`FRAME_HINTS_LIVE`]).
    #[cfg(feature = "imazen")]
    pub frame_hints_sb_q_scale: Option<Box<[f32]>>,
    /// Forwarded to zenrav1e's `max_pixel_count` guard. `0` = unlimited.
    pub max_pixels: u64,
    #[cfg(feature = "stop")]
    pub stop_token: Option<almost_enough::StopToken>,
    #[cfg(feature = "stop")]
    pub pulse: Option<how_far::SharedPulse>,
}

fn rav1e_config(p: &Av1EncodeConfig) -> Config {
    // Tiles are zenrav1e's only intra-frame parallelism unit — but every
    // additional tile costs bytes: each tile restarts entropy-context (CDF)
    // adaptation and truncates cross-tile intra prediction, and the loss is
    // largest exactly where bytes matter most (low quality / low-entropy
    // content, where per-tile adaptation waste is a big share of a small
    // file). Measured on 1024px-class stills (s6, tune-ss2, Q30/60/85,
    // photo/screenshot/product): median +0.9% bytes at 2 tiles, +2.0% at 4,
    // +7.9% at 64 — up to +28% at Q30 on smooth content. See zenavif
    // docs/SPEED_LADDER.md ("Wrapper-level threading/tiling hazard") and
    // zenavif benchmarks/rd_gap_fastwins_2026-07-04.tsv.
    //
    // Default policy: host core count must never silently degrade
    // compression. The tile count is capped so every tile keeps at least
    // TILE_RD_MIN_AREA pixels: images at or below 1 MP never tile (their
    // bytes are identical on a 1-core laptop and a 48-core server), and
    // larger images tile only as far as ≥1 MP tiles allow (4 MP → ≤4,
    // 12 MP → ≤12), which keeps multi-core wins where encodes are actually
    // slow. The speed-preset min_tile_size floor still applies where it is
    // stricter (slow presets). A thread pool wider than the tile count
    // idles during the tile encode loop, so small-image encodes give wall
    // time back on many-core hosts — that is the RD-honest default; prefer
    // a faster `speed` preset over tiling for cheaper small-image encodes.
    //
    // The tile count is a pure function of image size and speed preset —
    // NOT of the thread count. The earlier form of this policy still took
    // `min(threads, …)`, which made >1 MP bitstreams depend on the host's
    // core count / `with_num_threads` value (a 2.3 MP encode differed
    // between threads=1 and threads=8 — caught by zenavif's
    // `gate_kit determinism`, engineering-baseline invariant A3). That
    // violated this comment's own principle: byte output must be identical
    // on a 1-core laptop and a 48-core server. The thread pool now sizes
    // only the tile-encode worker pool (wall time), never the bitstream;
    // a low-thread host encoding a large image pays the same small
    // area-capped tile overhead as everyone else and stays byte-identical.
    let tiles = {
        // Minimum pixel area per tile before the default policy adds a tile.
        const TILE_RD_MIN_AREA: usize = 1 << 20; // 1 MP
        let px = p.width * p.height;
        (px / TILE_RD_MIN_AREA).min(px / (p.speed.min_tile_size as usize).pow(2))
    };
    let speed_settings = p.speed.speed_settings();
    let cfg = Config::new().with_encoder_config(EncoderConfig {
        width: p.width,
        height: p.height,
        time_base: Rational::new(1, 1),
        sample_aspect_ratio: Rational::new(1, 1),
        bit_depth: p.bit_depth,
        chroma_sampling: p.chroma_sampling,
        chroma_sample_position: ChromaSamplePosition::Unknown,
        pixel_range: p.pixel_range,
        color_description: p.color_description,
        mastering_display: p.mastering_display,
        content_light: p.content_light,
        enable_timing_info: false,
        still_picture: true,
        error_resilient: false,
        switch_frame_interval: 0,
        min_key_frame_interval: 0,
        max_key_frame_interval: 0,
        reservoir_frame_delay: None,
        low_latency: false,
        quantizer: {
            #[cfg(feature = "imazen")]
            {
                if p.lossless { 0 } else { p.quantizer }
            }
            #[cfg(not(feature = "imazen"))]
            {
                p.quantizer
            }
        },
        min_quantizer: {
            #[cfg(feature = "imazen")]
            {
                if p.lossless { 0 } else { p.quantizer as _ }
            }
            #[cfg(not(feature = "imazen"))]
            {
                p.quantizer as _
            }
        },
        bitrate: 0,
        tune: {
            #[cfg(feature = "imazen")]
            {
                if p.tune_still_image {
                    Tune::StillImage
                } else {
                    Tune::Psychovisual
                }
            }
            #[cfg(not(feature = "imazen"))]
            {
                Tune::Psychovisual
            }
        },
        tile_cols: 0,
        tile_rows: 0,
        tiles,
        film_grain_params: None,
        level_idx: None,
        enable_qm: {
            #[cfg(feature = "imazen")]
            {
                p.enable_qm
            }
            #[cfg(not(feature = "imazen"))]
            {
                false
            }
        },
        enable_vaq: {
            #[cfg(feature = "imazen")]
            {
                p.enable_vaq
            }
            #[cfg(not(feature = "imazen"))]
            {
                false
            }
        },
        vaq_strength: {
            #[cfg(feature = "imazen")]
            {
                p.vaq_strength
            }
            #[cfg(not(feature = "imazen"))]
            {
                1.0
            }
        },
        seg_boost: {
            #[cfg(feature = "imazen")]
            {
                p.seg_boost
            }
            #[cfg(not(feature = "imazen"))]
            {
                1.0
            }
        },
        enable_trellis: {
            #[cfg(feature = "imazen")]
            {
                p.enable_trellis
            }
            #[cfg(not(feature = "imazen"))]
            {
                false
            }
        },
        // Forward zenravif's pixel cap to zenrav1e's own guard instead of
        // nulling it with u64::MAX. `0` keeps the guard disabled (unlimited),
        // matching zenrav1e's `max_pixel_count > 0` convention.
        max_pixel_count: p.max_pixels,
        speed_settings,
        // zenrav1e master added knobs after 0.1.4 (coeff_rd_stack,
        // quant_rounding_bias, ssim_rdmult_strength, ...). Take their
        // defaults rather than pinning values here: this crate has not
        // measured them, and a guessed value would silently change RD.
        ..Default::default()
    });

    if let Some(threads) = p.threads {
        cfg.with_threads(threads)
    } else {
        cfg
    }
}

/// Map rav1e TransferCharacteristics to avif-serialize TransferCharacteristics.
/// Both use CICP values, so this is a 1:1 mapping on the common variants.
fn map_transfer_characteristics(
    tc: TransferCharacteristics,
) -> zenavif_serialize::constants::TransferCharacteristics {
    use zenavif_serialize::constants::TransferCharacteristics as TC;
    match tc {
        TransferCharacteristics::BT709 => TC::Bt709,
        TransferCharacteristics::Unspecified => TC::Unspecified,
        TransferCharacteristics::BT470M => TC::Bt470M,
        TransferCharacteristics::BT470BG => TC::Bt470BG,
        TransferCharacteristics::BT601 => TC::Bt601,
        TransferCharacteristics::SMPTE240 => TC::Smpte240,
        TransferCharacteristics::Linear => TC::Linear,
        TransferCharacteristics::Log100 => TC::Log,
        TransferCharacteristics::Log100Sqrt10 => TC::LogSqrt,
        TransferCharacteristics::IEC61966 => TC::Iec61966,
        TransferCharacteristics::BT1361 => TC::Bt1361,
        TransferCharacteristics::SRGB => TC::Srgb,
        TransferCharacteristics::BT2020_10Bit => TC::Bt2020_10,
        TransferCharacteristics::BT2020_12Bit => TC::Bt2020_12,
        TransferCharacteristics::SMPTE2084 => TC::Smpte2084,
        TransferCharacteristics::SMPTE428 => TC::Smpte428,
        TransferCharacteristics::HLG => TC::Hlg,
    }
}

/// Map rav1e ColorPrimaries to avif-serialize ColorPrimaries.
/// Both use CICP values. avif-serialize has fewer variants, so some map to Unspecified.
fn map_color_primaries(cp: ColorPrimaries) -> zenavif_serialize::constants::ColorPrimaries {
    use zenavif_serialize::constants::ColorPrimaries as CP;
    match cp {
        ColorPrimaries::BT709 => CP::Bt709,
        ColorPrimaries::Unspecified => CP::Unspecified,
        ColorPrimaries::BT601 => CP::Bt601,
        ColorPrimaries::BT2020 => CP::Bt2020,
        ColorPrimaries::SMPTE431 => CP::DciP3,
        ColorPrimaries::SMPTE432 => CP::DisplayP3,
        ColorPrimaries::BT470M
        | ColorPrimaries::BT470BG
        | ColorPrimaries::SMPTE240
        | ColorPrimaries::GenericFilm
        | ColorPrimaries::XYZ
        | ColorPrimaries::EBU3213 => CP::Unspecified,
    }
}

fn init_frame_3<P: zenrav1e::Pixel + Default>(
    width: usize,
    height: usize,
    planes: impl IntoIterator<Item = [P; 3]> + Send,
    frame: &mut Frame<P>,
    cancel_token: Option<&CancellationToken>,
    deadline: Option<std::time::Instant>,
) -> core::result::Result<(), Error> {
    let mut f = frame.planes.iter_mut();
    let mut planes = planes.into_iter();

    // it doesn't seem to be necessary to fill padding area
    let mut y = f.next().unwrap().mut_slice(Default::default());
    let mut u = f.next().unwrap().mut_slice(Default::default());
    let mut v = f.next().unwrap().mut_slice(Default::default());

    let mut pixel_count = 0usize;
    const CHECK_INTERVAL: usize = 1_000_000; // Check every ~1MP

    for ((y, u), v) in y
        .rows_iter_mut()
        .zip(u.rows_iter_mut())
        .zip(v.rows_iter_mut())
        .take(height)
    {
        let y = &mut y[..width];
        let u = &mut u[..width];
        let v = &mut v[..width];
        for ((y, u), v) in y.iter_mut().zip(u).zip(v) {
            let px = planes.next().ok_or(Error::TooFewPixels)?;
            *y = px[0];
            *u = px[1];
            *v = px[2];

            pixel_count += 1;
            if pixel_count.is_multiple_of(CHECK_INTERVAL) {
                check_cancellation(cancel_token, deadline)?;
            }
        }
    }
    Ok(())
}

/// Initialize a frame with 4:2:0 chroma subsampling.
/// Luma is written at full resolution, chroma is box-filtered to half resolution.
fn init_frame_3_420<P: zenrav1e::Pixel + Default>(
    width: usize,
    height: usize,
    planes: impl IntoIterator<Item = [P; 3]> + Send,
    frame: &mut Frame<P>,
    cancel_token: Option<&CancellationToken>,
    deadline: Option<std::time::Instant>,
) -> core::result::Result<(), Error> {
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);

    let mut f = frame.planes.iter_mut();
    let mut planes = planes.into_iter();

    let mut y_plane = f.next().unwrap().mut_slice(Default::default());
    let mut u_plane = f.next().unwrap().mut_slice(Default::default());
    let mut v_plane = f.next().unwrap().mut_slice(Default::default());

    // Process two luma rows at a time, producing one chroma row each pair
    let mut y_rows = y_plane.rows_iter_mut();
    let mut u_rows = u_plane.rows_iter_mut();
    let mut v_rows = v_plane.rows_iter_mut();

    let mut pixel_count = 0usize;
    const CHECK_INTERVAL: usize = 1_000_000;

    // We need to buffer one row of chroma accumulators
    // Use u32 to avoid overflow when summing up to 4 P values
    let mut u_acc: Vec<u32> = vec![0; chroma_width];
    let mut v_acc: Vec<u32> = vec![0; chroma_width];
    let mut row_count: Vec<u8> = vec![0; chroma_width];

    for row_idx in 0..height {
        let y_row = y_rows.next().unwrap();
        let y_row = &mut y_row[..width];

        for (col_idx, y_out) in y_row.iter_mut().enumerate() {
            let px = planes.next().ok_or(Error::TooFewPixels)?;
            *y_out = px[0];

            let cx = col_idx / 2;
            u_acc[cx] += Into::<u32>::into(px[1]);
            v_acc[cx] += Into::<u32>::into(px[2]);
            // Track how many pixels contribute to this chroma sample
            // (1, 2, or 4 depending on edge conditions)
            if row_idx % 2 == 0 && col_idx % 2 == 0 {
                row_count[cx] = 1;
            } else {
                row_count[cx] += 1;
            }

            pixel_count += 1;
            if pixel_count.is_multiple_of(CHECK_INTERVAL) {
                check_cancellation(cancel_token, deadline)?;
            }
        }

        // After every second row (or the last row if height is odd), write chroma
        if row_idx % 2 == 1 || row_idx == height - 1 {
            let chroma_row_idx = row_idx / 2;
            if chroma_row_idx < chroma_height {
                let u_row = u_rows.next().unwrap();
                let v_row = v_rows.next().unwrap();
                let u_row = &mut u_row[..chroma_width];
                let v_row = &mut v_row[..chroma_width];

                for cx in 0..chroma_width {
                    let count = u32::from(row_count[cx]);
                    // Box filter: average with rounding
                    let u_val = (u_acc[cx] + count / 2) / count;
                    let v_val = (v_acc[cx] + count / 2) / count;
                    u_row[cx] = P::cast_from(u_val);
                    v_row[cx] = P::cast_from(v_val);
                }

                // Reset accumulators for next pair
                u_acc.iter_mut().for_each(|v| *v = 0);
                v_acc.iter_mut().for_each(|v| *v = 0);
            }
        }
    }
    Ok(())
}

fn init_frame_1<P: zenrav1e::Pixel + Default>(
    width: usize,
    height: usize,
    planes: impl IntoIterator<Item = P> + Send,
    frame: &mut Frame<P>,
    cancel_token: Option<&CancellationToken>,
    deadline: Option<std::time::Instant>,
) -> core::result::Result<(), Error> {
    let mut y = frame.planes[0].mut_slice(Default::default());
    let mut planes = planes.into_iter();

    let mut pixel_count = 0usize;
    const CHECK_INTERVAL: usize = 1_000_000; // Check every ~1MP

    for y in y.rows_iter_mut().take(height) {
        let y = &mut y[..width];
        for y in y.iter_mut() {
            *y = planes.next().ok_or(Error::TooFewPixels)?;

            pixel_count += 1;
            if pixel_count.is_multiple_of(CHECK_INTERVAL) {
                check_cancellation(cancel_token, deadline)?;
            }
        }
    }
    Ok(())
}

/// Whether the per-superblock quantizer-scale hint passthrough
/// (`expert::InternalParams::sb_q_scale` → zenrav1e `FrameHints`) is
/// active in this build. **TRUE since the zenrav1e dep moved to master
/// (0.2.0)**, which carries the `FrameHints` input (`c4047cec`). The
/// constant stays public because it is the honest signal a closed-loop
/// caller checks before paying for a second pass: were the crate ever
/// built against a zenrav1e without `FrameParameters::frame_hints`, this
/// would be `false` and supplied maps would be accepted-then-discarded.
/// Liveness is pinned by `tests/frame_hints_live.rs`.
#[cfg(feature = "imazen")]
pub const FRAME_HINTS_LIVE: bool = true;

#[inline(never)]
fn encode_to_av1<P: zenrav1e::Pixel>(
    p: &Av1EncodeConfig,
    cancel_token: Option<&CancellationToken>,
    deadline: Option<std::time::Instant>,
    // `init` runs the per-pixel fill loop, so it stays bare `Error` (no `At`)
    // and we attach the trace once, at the single call site below.
    init: &mut dyn FnMut(&mut Frame<P>) -> core::result::Result<(), Error>,
) -> Result<Vec<u8>> {
    // Check cancellation/timeout before starting
    if cancel_token.is_some_and(|t| t.is_cancelled()) {
        return Err(at!(Error::Cancelled));
    }
    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
        return Err(at!(Error::Cancelled));
    }

    // Consume zenrav1e's bare `InvalidConfig` and trace it here. `Error::from`
    // preserves the rav1e reason string (see error.rs).
    // TODO(whereat): when this crate bumps to zenrav1e ^0.2.0 (which returns
    // `At<InvalidConfig>`), switch this to `.map_err_at(Error::from)?` to carry
    // zenrav1e's own trace instead of starting a fresh one here.
    let mut ctx: Context<P> = rav1e_config(p)
        .new_context()
        .map_err(|e| at!(Error::from(e)))?;

    // Wire per-superblock cooperative cancellation and progress via zenrav1e's
    // stop feature. Preserve all active caller controls (`stop_token`,
    // `cancel_token`, and `deadline`) alongside `pulse` so adding `with_pulse`
    // never drops token/timeout cancellation inside the encode kernel.
    #[cfg(feature = "stop")]
    {
        struct ExtraStop {
            stop_token: Option<almost_enough::StopToken>,
            cancel_token: Option<CancellationToken>,
            deadline: Option<std::time::Instant>,
        }
        impl almost_enough::Stop for ExtraStop {
            fn check(&self) -> core::result::Result<(), almost_enough::StopReason> {
                if let Some(ref s) = self.stop_token {
                    s.check()?;
                }
                if self.cancel_token.as_ref().is_some_and(|t| t.is_cancelled()) {
                    return Err(almost_enough::StopReason::Cancelled);
                }
                if self
                    .deadline
                    .is_some_and(|d| std::time::Instant::now() >= d)
                {
                    return Err(almost_enough::StopReason::TimedOut);
                }
                Ok(())
            }
            fn may_stop(&self) -> bool {
                self.stop_token
                    .as_ref()
                    .is_some_and(almost_enough::Stop::may_stop)
                    || self.cancel_token.is_some()
                    || self.deadline.is_some()
            }
        }
        let extra = ExtraStop {
            stop_token: p
                .stop_token
                .as_ref()
                .filter(|s| almost_enough::Stop::may_stop(*s))
                .cloned(),
            cancel_token: cancel_token.cloned(),
            deadline,
        };
        if let Some(ref pulse) = p.pulse {
            if almost_enough::Stop::may_stop(&extra) {
                // Wrap `pulse` (`&SharedPulse`, which is itself infallibly
                // shareable) rather than `pulse.as_pulse()`, so custom inner
                // `Pulse` impls returning `NotShareable` never drop `extra`.
                let combined = how_far::Pulse::share(&how_far::WithStop::new(pulse, extra))
                    .unwrap_or_else(|_| pulse.clone());
                ctx.set_pulse(combined);
            } else {
                ctx.set_pulse(pulse.clone());
            }
        } else if almost_enough::Stop::may_stop(&extra) {
            ctx.set_stop(std::sync::Arc::new(extra));
        }
    }

    let mut frame = ctx.new_frame();

    // `init` ran the per-pixel fill loop with bare errors; trace it here, at the
    // boundary, rather than inside the loop.
    init(&mut frame).map_err(|e| at!(e))?;
    // `send_frame` returns a bare `EncoderStatus`; convert it (preserving the
    // rav1e reason) and trace it at this boundary.
    //
    // Per-SB quantizer-scale hints (closed-loop second pass). LIVE: the
    // `FrameParameters.frame_hints` field + `FrameHints` type came in with the
    // zenrav1e master (0.2.0) dep. See `FRAME_HINTS_LIVE`.
    #[cfg(feature = "imazen")]
    if FRAME_HINTS_LIVE && let Some(sb_q_scale) = p.frame_hints_sb_q_scale.clone() {
        let hints = zenrav1e::prelude::FrameHints::new().with_sb_q_scale(sb_q_scale);
        let params = zenrav1e::prelude::FrameParameters {
            frame_hints: Some(std::sync::Arc::new(hints)),
            ..Default::default()
        };
        ctx.send_frame((std::sync::Arc::new(frame), params))
            .map_err(|e| at!(Error::from(e)))?;
    } else {
        ctx.send_frame(frame).map_err(|e| at!(Error::from(e)))?;
    }
    #[cfg(not(feature = "imazen"))]
    ctx.send_frame(frame).map_err(|e| at!(Error::from(e)))?;
    ctx.flush();

    let mut out = Vec::new();

    loop {
        // Check cancellation on every iteration (fast: ~5-15ns for token, ~20-50ns for timeout)
        // This ensures responsive cancellation even if receive_packet() is slow.
        // These are genuine cancellation EXITS (not bare receive_packet status
        // matching), so they trace via `at!`.
        if cancel_token.is_some_and(|t| t.is_cancelled()) {
            return Err(at!(Error::Cancelled));
        }
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return Err(at!(Error::Cancelled));
        }

        // Hot loop: bare `EncoderStatus` matching for the non-error control-flow
        // statuses (Encoded/LimitReached → break) stays untraced by design.
        // Only the genuine-error exits below trace via `at!`.
        match ctx.receive_packet() {
            Ok(mut packet) => match packet.frame_type {
                FrameType::KEY => {
                    out.append(&mut packet.data);
                }
                _ => continue,
            },
            Err(EncoderStatus::Encoded | EncoderStatus::LimitReached) => break,
            #[cfg(feature = "stop")]
            Err(EncoderStatus::Cancelled) => return Err(at!(Error::Cancelled)),
            Err(err) => return Err(at!(Error::from(err))),
        }
    }
    Ok(out)
}

#[cfg(all(test, feature = "__expert"))]
mod animation_speed_tests {
    use super::*;

    #[test]
    fn animation_speed_overrides_replace_presets_and_preserve_alpha() {
        for preset in [1, 6, 8, 10] {
            for value in [false, true] {
                let base = Encoder::new().with_speed(preset);
                let params = crate::expert::InternalParams {
                    partition_range: Some((4, 16)),
                    complex_prediction_modes: Some(value),
                    lrf: Some(value),
                    fast_deblock: Some(value),
                    ..Default::default()
                };
                let enc = base
                    .clone()
                    .with_internal_params(params)
                    .with_cdef(Some(value))
                    .with_rdo_tx_decision(Some(value))
                    .with_sgr_full(Some(value))
                    .with_lru_on_skip(Some(value))
                    .with_segmentation_complex(Some(value))
                    .with_encode_bottomup(Some(value));
                let speed = enc.animation_speed(enc.quantizer, 67, false);
                assert_eq!(speed.partition_range, Some((4, 16)));
                assert_eq!(speed.intra_top7, None);
                let settings = speed.speed_settings();
                assert_eq!(settings.cdef, value);
                assert_eq!(settings.lrf, value);
                assert_eq!(settings.fast_deblock, value);
                assert_eq!(settings.transform.rdo_tx_decision, value);
                assert_eq!(settings.lru_on_skip, value);
                assert_eq!(settings.partition.encode_bottomup, value);
                assert_eq!(
                    settings.sgr_complexity,
                    if value {
                        SGRComplexityLevel::Full
                    } else {
                        SGRComplexityLevel::Reduced
                    }
                );
                assert_eq!(
                    settings.segmentation,
                    if value {
                        SegmentationLevel::Complex
                    } else {
                        SegmentationLevel::Simple
                    }
                );
                assert_eq!(
                    settings.prediction.prediction_modes,
                    if value {
                        PredictionModesSetting::ComplexAll
                    } else {
                        PredictionModesSetting::Simple
                    }
                );
                assert_eq!(
                    format!(
                        "{:?}",
                        enc.animation_speed(enc.alpha_quantizer, 67, true)
                            .speed_settings()
                    ),
                    format!(
                        "{:?}",
                        base.animation_speed(base.alpha_quantizer, 67, true)
                            .speed_settings()
                    ),
                    "color speed overrides must not change alpha settings",
                );
            }
        }
    }
}

#[cfg(all(test, feature = "imazen"))]
mod animation_coding_tests {
    use super::*;

    #[test]
    fn animation_coding_configuration_matches_color_and_alpha_policy() {
        for enabled in [false, true] {
            let enc = Encoder::new()
                .with_vaq(enabled, 2.0)
                .with_seg_boost(1.5)
                .with_still_image_tuning(enabled)
                .with_trellis(enabled)
                .with_lossless(enabled);
            for alpha in [false, true] {
                let mut config = EncoderConfig {
                    quantizer: 155,
                    min_quantizer: 155,
                    enable_vaq: false,
                    vaq_strength: 1.0,
                    seg_boost: 1.0,
                    enable_trellis: false,
                    tune: Tune::Psychovisual,
                    ..Default::default()
                };
                enc.configure_animation_coding(&mut config, alpha);
                assert_eq!(config.quantizer, if enabled { 0 } else { 155 });
                assert_eq!(config.min_quantizer, if enabled { 0 } else { 155 });
                assert_eq!(config.enable_vaq, enabled && !alpha);
                assert_eq!(config.vaq_strength, if alpha { 1.0 } else { 2.0 });
                assert_eq!(config.seg_boost, if alpha { 1.0 } else { 1.5 });
                assert_eq!(config.enable_trellis, enabled && !alpha);
                assert_eq!(
                    config.tune,
                    if enabled && !alpha {
                        Tune::StillImage
                    } else {
                        Tune::Psychovisual
                    }
                );
            }
        }
    }
}

#[cfg(all(test, feature = "stop"))]
mod pulse_cancel_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Clone)]
    struct TriggerTokenOnAdvance {
        advances: Arc<AtomicU64>,
        token: CancellationToken,
        allow_share: bool,
    }

    impl almost_enough::Stop for TriggerTokenOnAdvance {
        fn check(&self) -> core::result::Result<(), almost_enough::StopReason> {
            Ok(())
        }
    }

    impl how_far::Report for TriggerTokenOnAdvance {
        fn advance(&self, completed: u64) {
            if self.advances.fetch_add(completed, Ordering::Relaxed) + completed >= 1 {
                self.token.cancel();
            }
        }
    }

    impl how_far::ChildPulse for TriggerTokenOnAdvance {
        fn finish(
            self: Box<Self>,
            _outcome: how_far::Outcome,
        ) -> core::result::Result<(), how_far::PlanError> {
            Ok(())
        }
    }

    impl how_far::Pulse for TriggerTokenOnAdvance {
        fn split(
            &self,
            _execution: how_far::Execution,
            parts: &[how_far::PhaseSpec<'_>],
        ) -> core::result::Result<Vec<how_far::Child<'_>>, how_far::PlanError> {
            how_far::PhaseSpec::validate_split(parts)?;
            Ok(parts
                .iter()
                .map(|_| how_far::Child::new(self.clone()))
                .collect())
        }

        fn set_total(
            &self,
            _total: how_far::Total,
        ) -> core::result::Result<(), how_far::PlanError> {
            Ok(())
        }

        fn share(&self) -> core::result::Result<how_far::SharedPulse, how_far::PlanError> {
            if self.allow_share {
                Ok(how_far::SharedPulse::new(self.clone()))
            } else {
                Err(how_far::PlanError::NotShareable)
            }
        }
    }

    #[test]
    fn with_pulse_preserves_cancellation_token_inside_still_encode() {
        for allow_share in [true, false] {
            let token = CancellationToken::new();
            let advances = Arc::new(AtomicU64::new(0));
            let pulse = how_far::SharedPulse::new(TriggerTokenOnAdvance {
                advances: Arc::clone(&advances),
                token: token.clone(),
                allow_share,
            });
            let (w, h) = (128, 128);
            let pixels: Vec<RGB8> = (0..w * h)
                .map(|i| RGB8::new((i * 13) as u8, (i * 29) as u8, (i * 7) as u8))
                .collect();
            let err = match Encoder::new()
                .with_speed(6)
                .with_num_threads(Some(1))
                .with_pulse(pulse)
                .with_cancellation_token(token)
                .encode_rgb(Img::new(&pixels, w, h))
            {
                Ok(_) => {
                    panic!("expected encode_rgb to cancel mid-encode (allow_share={allow_share})")
                }
                Err(err) => err,
            };
            assert!(
                matches!(err.error(), Error::Cancelled),
                "expected Cancelled when CancellationToken triggers mid-encode alongside with_pulse (allow_share={allow_share}), got {err:?}"
            );
            assert!(
                advances.load(Ordering::Relaxed) >= 1,
                "expected CancellationToken to fire inside still-encode superblock loop (allow_share={allow_share})"
            );
        }
    }
}
