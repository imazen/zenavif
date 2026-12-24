//! [`AvifEncoderConfig`] — the [`zencodec::encode::EncoderConfig`] adapter:
//! universal quality/effort/lossless settings over the native
//! [`crate::EncoderConfig`], the supported-descriptor and capability statics,
//! and the calibrated generic-quality to AVIF-quality table.

use rgb::{Rgb, Rgba};
use whereat::At;
use zencodec::encode::EncodeOutput;
use zencodec::{CodecError, ImageFormat, ResourceLimits};
use zenpixels::PixelFormat;

use super::encode_job::AvifEncodeJob;
use super::operating_point::{
    EncodeControls, apply_effort_to, decode_options, effort_options, effort_speed,
};
use zencodec::encode::{
    DecodeComplexity, DecodeComplexityError, DecodeComplexityOption, Effort, EffortError,
    EffortSupport, EncodeParams, EncodeParamsError, OperatingPoint,
};
use zencodec::estimate::ImageCharacteristics;

/// AVIF encoder configuration implementing [`zencodec::encode::EncoderConfig`].
///
/// Wraps [`crate::EncoderConfig`] and tracks universal quality/effort/lossless
/// settings for the trait interface. Shared `EncodeParams` can select a
/// backend-native or size-adaptive effort, constrain decode filters, or set
/// independent alpha quality. Decode tier discovery reflects the configured
/// backend and coding tools. Constrained Zenravif tiers require
/// `encode-imazen` and an image without a separately coded lossy alpha track
/// or a pre-encoded gain map.
///
/// # Examples
///
/// ```rust,ignore
/// use zencodec::encode::EncoderConfig;
/// use zenavif::AvifEncoderConfig;
///
/// let enc = AvifEncoderConfig::new()
///     .with_quality(80.0)
///     .with_effort_u32(6);
/// ```
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
#[derive(Clone, Debug)]
pub struct AvifEncoderConfig {
    pub(super) inner: crate::EncoderConfig,
    /// Trait-level effort (0-10 signed scale). Inverted to AVIF speed.
    trait_effort: Option<i32>,
    /// Trait-level calibrated quality (0.0-100.0).
    pub(super) trait_quality: Option<f32>,
    pub(super) quality_pinned: bool,
    /// Whether lossless is explicitly enabled.
    pub(super) lossless: bool,
    /// Native settings to restore when a shared lossless request is replaced.
    fidelity_color: Option<(crate::EncodeColorModel, crate::EncodeAlphaMode)>,
    pub(super) controls: EncodeControls,
    pub(super) speed_pinned: bool,
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl AvifEncoderConfig {
    /// Create a default AVIF encoder config (quality 75, speed 4).
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: crate::EncoderConfig::new(),
            trait_effort: None,
            trait_quality: None,
            quality_pinned: false,
            lossless: false,
            fidelity_color: None,
            controls: EncodeControls::default(),
            speed_pinned: false,
        }
    }

    /// Access the underlying [`crate::EncoderConfig`].
    #[must_use]
    pub fn inner(&self) -> &crate::EncoderConfig {
        &self.inner
    }

    /// Mutable access to the underlying [`crate::EncoderConfig`].
    pub fn inner_mut(&mut self) -> &mut crate::EncoderConfig {
        &mut self.inner
    }

    /// Set encode quality (0.0 = worst, 100.0 = lossless).
    #[must_use]
    pub fn with_quality(mut self, quality: f32) -> Self {
        self.inner = self.inner.quality(quality);
        self.quality_pinned = true;
        self.trait_quality = None;
        self
    }

    /// Set encode effort/speed (0 = slowest/best, 10 = fastest).
    ///
    /// AV1 speed presets run 1..=10, so `0` clamps to `1` (slowest/best)
    /// rather than producing a speed rejected by [`crate::EncoderConfig::validate`].
    #[must_use]
    pub fn with_effort_u32(mut self, effort: u32) -> Self {
        self.inner = self.inner.speed(effort.clamp(1, 10) as u8);
        self.speed_pinned = true;
        self.controls.effort = None;
        self
    }

    /// Enable or disable lossless encoding (inherent method).
    #[must_use]
    pub fn with_lossless_mode(mut self, lossless: bool) -> Self {
        if !lossless && let Some((model, alpha)) = self.fidelity_color.take() {
            if self.inner.color_model == crate::EncodeColorModel::Rgb {
                self.inner.color_model = model;
            }
            if self.inner.alpha_color_mode == crate::EncodeAlphaMode::UnassociatedDirty {
                self.inner.alpha_color_mode = alpha;
            }
        }
        self.lossless = lossless;
        self.inner.lossless = lossless;
        if lossless {
            if self.inner.chroma_subsampling == crate::EncodeChromaSubsampling::Yuv444
                && self.inner.pixel_range != Some(crate::EncodePixelRange::Limited)
                && self.inner.alpha_color_mode != crate::EncodeAlphaMode::Premultiplied
            {
                self.fidelity_color
                    .get_or_insert((self.inner.color_model, self.inner.alpha_color_mode));
                self.inner.color_model = crate::EncodeColorModel::Rgb;
                self.inner.alpha_color_mode = crate::EncodeAlphaMode::UnassociatedDirty;
            }
            self.inner = self.inner.quality(100.0);
        }
        #[cfg(feature = "encode-imazen")]
        {
            self.inner = self.inner.with_lossless(lossless);
        }
        self
    }

    /// Set alpha channel quality (0.0 = worst, 100.0 = lossless) (inherent method).
    #[must_use]
    pub fn with_alpha_quality_value(mut self, quality: f32) -> Self {
        self.inner = self.inner.alpha_quality(quality);
        self
    }

    /// Embed a pre-encoded gain map for UltraHDR / ISO 21496-1.
    ///
    /// See [`crate::EncoderConfig::with_gain_map`] for details.
    #[must_use]
    pub fn with_gain_map(
        mut self,
        av1_data: Vec<u8>,
        width: u32,
        height: u32,
        bit_depth: u8,
        metadata: Vec<u8>,
    ) -> Self {
        self.inner = self
            .inner
            .with_gain_map(av1_data, width, height, bit_depth, metadata);
        self
    }

    /// Convenience: encode RGB8 pixels with this config.
    pub fn encode_rgb8(
        &self,
        img: imgref::ImgRef<'_, Rgb<u8>>,
    ) -> Result<EncodeOutput, At<CodecError>> {
        use zencodec::encode::{EncodeJob as _, Encoder as _, EncoderConfig as _};
        self.clone().job().encoder()?.encode(
            crate::pixel::try_from_imgref(img, PixelFormat::RGB8_SRGB)
                .map_err(zencodec::CodecError::of)?,
        )
    }

    /// Convenience: encode RGBA8 pixels with this config.
    pub fn encode_rgba8(
        &self,
        img: imgref::ImgRef<'_, Rgba<u8>>,
    ) -> Result<EncodeOutput, At<CodecError>> {
        use zencodec::encode::{EncodeJob as _, Encoder as _, EncoderConfig as _};
        self.clone().job().encoder()?.encode(
            crate::pixel::try_from_imgref(img, PixelFormat::RGBA8_SRGB)
                .map_err(zencodec::CodecError::of)?,
        )
    }

    /// Convenience: encode Gray8 pixels with this config.
    pub fn encode_gray8(
        &self,
        img: imgref::ImgRef<'_, rgb::Gray<u8>>,
    ) -> Result<EncodeOutput, At<CodecError>> {
        use zencodec::encode::{EncodeJob as _, Encoder as _, EncoderConfig as _};
        self.clone().job().encoder()?.encode(
            crate::pixel::try_from_imgref(img, PixelFormat::GRAY8_SRGB)
                .map_err(zencodec::CodecError::of)?,
        )
    }

    /// Convenience: encode 16-bit grayscale pixels with this config.
    #[cfg(feature = "encode-mono")]
    pub fn encode_gray16(
        &self,
        img: imgref::ImgRef<'_, rgb::Gray<u16>>,
    ) -> Result<EncodeOutput, At<CodecError>> {
        use zencodec::encode::{EncodeJob as _, Encoder as _, EncoderConfig as _};
        self.clone().job().encoder()?.encode(
            crate::pixel::try_from_imgref(img, PixelFormat::GRAY16_SRGB)
                .map_err(zencodec::CodecError::of)?,
        )
    }

    /// Convenience: encode RGB f32 pixels with this config.
    pub fn encode_rgb_f32(
        &self,
        img: imgref::ImgRef<'_, Rgb<f32>>,
    ) -> Result<EncodeOutput, At<CodecError>> {
        use zencodec::encode::{EncodeJob as _, Encoder as _, EncoderConfig as _};
        self.clone().job().encoder()?.encode(
            crate::pixel::try_from_imgref(img, PixelFormat::RGBF32_LINEAR)
                .map_err(zencodec::CodecError::of)?,
        )
    }

    /// Convenience: encode RGBA f32 pixels with this config.
    pub fn encode_rgba_f32(
        &self,
        img: imgref::ImgRef<'_, Rgba<f32>>,
    ) -> Result<EncodeOutput, At<CodecError>> {
        use zencodec::encode::{EncodeJob as _, Encoder as _, EncoderConfig as _};
        self.clone().job().encoder()?.encode(
            crate::pixel::try_from_imgref(img, PixelFormat::RGBAF32_LINEAR)
                .map_err(zencodec::CodecError::of)?,
        )
    }

    /// Convenience: encode Gray f32 pixels with this config.
    pub fn encode_gray_f32(
        &self,
        img: imgref::ImgRef<'_, rgb::Gray<f32>>,
    ) -> Result<EncodeOutput, At<CodecError>> {
        use zencodec::encode::{EncodeJob as _, Encoder as _, EncoderConfig as _};
        self.clone().job().encoder()?.encode(
            crate::pixel::try_from_imgref(img, PixelFormat::GRAYF32_LINEAR)
                .map_err(zencodec::CodecError::of)?,
        )
    }

    /// Set generic quality on a 0..=100 scale, calibrated to AVIF quality.
    #[must_use]
    pub fn with_generic_quality(mut self, quality: f32) -> Self {
        let clamped = quality.clamp(0.0, 100.0);
        self.trait_quality = Some(clamped);
        self.quality_pinned = false;
        let native = calibrated_avif_quality(clamped);
        self.inner = self.inner.quality(native);
        self
    }

    /// Configured generic quality, if set.
    #[must_use]
    pub fn generic_quality(&self) -> Option<f32> {
        self.trait_quality
    }

    fn with_native_fidelity_quality(self, quality: f32) -> Self {
        let mut config = self
            .with_lossless(false)
            .with_quality(quality.clamp(0.0, 100.0));
        config.quality_pinned = false;
        config
    }

    fn with_exact_lossless(mut self) -> Self {
        use crate::{EncodeAlphaMode, EncodeChromaSubsampling, EncodeColorModel, EncodePixelRange};
        if !super::operating_point::available_fidelity(&self.inner)
            || self.inner.chroma_subsampling != EncodeChromaSubsampling::Yuv444
            || self.inner.pixel_range == Some(EncodePixelRange::Limited)
            || self.inner.alpha_color_mode == EncodeAlphaMode::Premultiplied
        {
            return self.with_native_fidelity_quality(100.0);
        }
        // Preserve RGB samples and hidden color under transparent pixels.
        self.fidelity_color
            .get_or_insert((self.inner.color_model, self.inner.alpha_color_mode));
        self.inner.color_model = EncodeColorModel::Rgb;
        self.inner.alpha_color_mode = EncodeAlphaMode::UnassociatedDirty;
        self.with_lossless_mode(true)
    }

    /// Enable or disable lossless encoding.
    #[must_use]
    pub fn with_lossless(self, lossless: bool) -> Self {
        self.with_lossless_mode(lossless)
    }

    /// Whether lossless encoding is enabled.
    #[must_use]
    pub fn is_lossless(&self) -> Option<bool> {
        Some(self.lossless)
    }
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl Default for AvifEncoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
const fn avif_bt2100(
    layout: zenpixels::SampleLayout,
    transfer: zenpixels::Transfer,
    range: zenpixels::SignalRange,
    alpha: zenpixels::AlphaMode,
) -> PixelFormat {
    PixelFormat::new_const(
        layout,
        zenpixels::ColorSpace::rgb(zenpixels::Primaries::Bt2020, transfer, range, alpha, None),
    )
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
static ENCODE_DESCRIPTORS: &[PixelFormat] = &[
    // SDR
    PixelFormat::RGB8_SRGB,
    PixelFormat::RGBA8_SRGB,
    PixelFormat::BGRA8_SRGB,
    PixelFormat::RGBX8_SRGB,
    PixelFormat::BGRX8_SRGB,
    PixelFormat::GRAY8_SRGB,
    #[cfg(feature = "encode-mono")]
    PixelFormat::GRAY16_SRGB,
    PixelFormat::RGBF32_LINEAR,
    PixelFormat::RGBAF32_LINEAR,
    PixelFormat::GRAYF32_LINEAR,
    // f32 PQ BT.2020 (HDR)
    avif_bt2100(
        zenpixels::SampleLayout::RGBF32,
        zenpixels::Transfer::Pq,
        zenpixels::SignalRange::Full,
        zenpixels::AlphaMode::None,
    ),
    avif_bt2100(
        zenpixels::SampleLayout::RGBAF32,
        zenpixels::Transfer::Pq,
        zenpixels::SignalRange::Full,
        zenpixels::AlphaMode::Straight,
    ),
    // f32 HLG BT.2020 (HDR)
    avif_bt2100(
        zenpixels::SampleLayout::RGBF32,
        zenpixels::Transfer::Hlg(zenpixels::HlgMode::Scene),
        zenpixels::SignalRange::Full,
        zenpixels::AlphaMode::None,
    ),
    avif_bt2100(
        zenpixels::SampleLayout::RGBAF32,
        zenpixels::Transfer::Hlg(zenpixels::HlgMode::Scene),
        zenpixels::SignalRange::Full,
        zenpixels::AlphaMode::Straight,
    ),
    // HDR — 16-bit with PQ/HLG transfer and BT.2020 primaries
    PixelFormat::RGB16_SRGB,
    PixelFormat::RGBA16_SRGB,
    // 16-bit PQ BT.2020
    PixelFormat::RGB16_BT2100_PQ,
    avif_bt2100(
        zenpixels::SampleLayout::RGBA16,
        zenpixels::Transfer::Pq,
        zenpixels::SignalRange::Full,
        zenpixels::AlphaMode::Straight,
    ),
    // 16-bit HLG BT.2020
    PixelFormat::RGB16_BT2100_HLG_SCENE,
    avif_bt2100(
        zenpixels::SampleLayout::RGBA16,
        zenpixels::Transfer::Hlg(zenpixels::HlgMode::Scene),
        zenpixels::SignalRange::Full,
        zenpixels::AlphaMode::Straight,
    ),
    // 16-bit Display P3 sRGB transfer
    PixelFormat::RGB16_DISPLAY_P3,
    PixelFormat::RGBA16_DISPLAY_P3,
    // 16-bit PQ BT.2020 narrow range (broadcast HDR10)
    avif_bt2100(
        zenpixels::SampleLayout::RGB16,
        zenpixels::Transfer::Pq,
        zenpixels::SignalRange::Narrow,
        zenpixels::AlphaMode::None,
    ),
    avif_bt2100(
        zenpixels::SampleLayout::RGBA16,
        zenpixels::Transfer::Pq,
        zenpixels::SignalRange::Narrow,
        zenpixels::AlphaMode::Straight,
    ),
    // 16-bit HLG BT.2020 narrow range (broadcast HLG)
    avif_bt2100(
        zenpixels::SampleLayout::RGB16,
        zenpixels::Transfer::Hlg(zenpixels::HlgMode::Scene),
        zenpixels::SignalRange::Narrow,
        zenpixels::AlphaMode::None,
    ),
    avif_bt2100(
        zenpixels::SampleLayout::RGBA16,
        zenpixels::Transfer::Hlg(zenpixels::HlgMode::Scene),
        zenpixels::SignalRange::Narrow,
        zenpixels::AlphaMode::Straight,
    ),
];

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
pub(super) static AVIF_ENCODE_CAPABILITIES: zencodec::encode::EncodeCapabilities =
    zencodec::encode::EncodeCapabilities::new()
        .with_icc(true)
        .with_exif(true)
        .with_xmp(true)
        .with_cicp(true)
        // AVIF's nclx is a valid carrier, but not a safe *sole* one: vips and
        // ImageMagick act only on a `prof` and show an nclx-only Display P3 AVIF
        // as sRGB (reader-compatibility matrix, imazen/zencodec#132). So a
        // wide-gamut ICC is kept next to the nclx, and a CICP-only source gets a
        // synthesized one. Only JXL is sole-safe.
        .with_cicp_is_valid_carrier(true)
        .with_cicp_safe_sole_carrier(false)
        .with_stop(true)
        .with_lossy(true)
        .with_lossless(cfg!(feature = "encode-imazen"))
        .with_hdr(true)
        .with_gain_map(true)
        .with_animation(true)
        .with_animation_timing(true)
        .with_push_rows(true)
        .with_native_gray(cfg!(feature = "encode-mono"))
        .with_native_16bit(true)
        .with_native_f32(false)
        .with_native_alpha(true)
        .with_enforces_max_pixels(true)
        .with_enforces_max_memory(true)
        .with_effort_range(0, 10)
        .with_quality_range(0.0, 100.0)
        .with_threads_supported_range(1, 256);

/// Map generic quality (libjpeg-turbo scale) to AVIF native quality.
///
/// Calibrated on CID22-512 corpus (209 images) to produce the same median
/// SSIMULACRA2 as libjpeg-turbo at each quality level.
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
fn calibrated_avif_quality(generic_q: f32) -> f32 {
    const TABLE: &[(f32, f32)] = &[
        (5.0, 5.0),
        (10.0, 13.9),
        (15.0, 23.9),
        (20.0, 31.0),
        (25.0, 36.1),
        (30.0, 40.1),
        (35.0, 43.4),
        (40.0, 45.7),
        (45.0, 48.0),
        (50.0, 50.0),
        (55.0, 52.1),
        (60.0, 54.1),
        (65.0, 56.6),
        (70.0, 59.2),
        (72.0, 60.7),
        (75.0, 62.8),
        (78.0, 65.1),
        (80.0, 66.6),
        (82.0, 68.5),
        (85.0, 71.1),
        (87.0, 72.6),
        (90.0, 75.8),
        (92.0, 78.3),
        (95.0, 82.8),
        (97.0, 85.5),
        (99.0, 87.0),
    ];
    interp_quality(TABLE, generic_q)
}

/// Piecewise linear interpolation with clamping at table bounds.
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
fn interp_quality(table: &[(f32, f32)], x: f32) -> f32 {
    if x <= table[0].0 {
        return table[0].1;
    }
    if x >= table[table.len() - 1].0 {
        return table[table.len() - 1].1;
    }
    for i in 1..table.len() {
        if x <= table[i].0 {
            let (x0, y0) = table[i - 1];
            let (x1, y1) = table[i];
            let t = (x - x0) / (x1 - x0);
            return y0 + t * (y1 - y0);
        }
    }
    table[table.len() - 1].1
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl zencodec::encode::EncoderConfig for AvifEncoderConfig {
    type Error = At<CodecError>;
    type Job = AvifEncodeJob;

    fn format() -> ImageFormat {
        ImageFormat::Avif
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        ENCODE_DESCRIPTORS
    }

    fn capabilities() -> &'static zencodec::encode::EncodeCapabilities {
        &AVIF_ENCODE_CAPABILITIES
    }

    fn with_generic_effort(mut self, effort: i32) -> Self {
        let clamped = effort.clamp(0, 10);
        self.trait_effort = Some(clamped);
        self.speed_pinned = true;
        self.controls.effort = None;
        // Invert: effort 0 = fastest (speed 10), effort 10 = slowest (speed 1)
        // rav1e requires speed in 1..=10, so clamp the result
        let speed = (10 - clamped).clamp(1, 10) as u8;
        self.inner = self.inner.speed(speed);
        self
    }

    fn generic_effort(&self) -> Option<i32> {
        self.trait_effort
    }

    fn try_with_effort(mut self, effort: Effort) -> Result<Self, EffortError> {
        if matches!(effort, Effort::CodecSpecific(_)) && self.inner.backend_is_automatic() {
            // A native preset names the preferred automatic encoder's dial.
            self.inner.backend_explicit = true;
        }
        effort_speed(&self.inner, effort, None)?;
        self.controls.effort = Some(effort);
        self.speed_pinned = false;
        Ok(self)
    }

    fn effort(&self) -> Option<Effort> {
        self.controls.effort
    }

    fn supported_efforts(&self) -> EffortSupport {
        effort_options(&self.inner)
    }

    fn try_with_decode_complexity(
        mut self,
        tier: DecodeComplexity,
    ) -> Result<Self, DecodeComplexityError> {
        if !self
            .supported_decode_complexities()
            .iter()
            .any(|o| o.matches(tier))
        {
            return Err(DecodeComplexityError::Unsupported);
        }
        self.controls.decode = Some(tier);
        Ok(self)
    }

    fn decode_complexity(&self) -> Option<DecodeComplexity> {
        self.controls.decode
    }

    fn supported_decode_complexities(&self) -> std::borrow::Cow<'static, [DecodeComplexityOption]> {
        let mut config = self.inner.clone();
        if let Some(effort) = self.controls.effort {
            let _ = apply_effort_to(&mut config, effort, None);
        }
        decode_options(
            &config,
            matches!(self.controls.effort, Some(Effort::Adaptive(_))),
        )
    }

    fn try_with_params(self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        self.apply_params(params).map(|(config, _)| config)
    }

    fn try_resolve_operating_point(
        &self,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        self.resolve_point(image, None, Vec::new())
    }

    fn try_resolve_operating_point_with(
        &self,
        params: &EncodeParams,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        let (config, adjustments) = self.clone().apply_params(params)?;
        config.resolve_point(image, Some(params), adjustments)
    }

    /// Honor a [`Fidelity`](zencodec::encode::Fidelity) target as natively as
    /// AVIF allows.
    ///
    /// - `Lossless` selects qindex 0 and identity RGB for configurations that
    ///   support exact coding. The best-effort setter otherwise selects q100.
    /// - `Lossy(CodecSpecificQuality(q))` → the AVIF quality dial.
    /// - `Lossy(ApproxSsim2(s))` / `Lossy(ApproxButteraugli(d))` → AVIF has no
    ///   native metric loop, so these map coarsely onto the quality dial and are
    ///   reported as `codec_quality`, honest that no convergence happened.
    fn with_fidelity(self, fidelity: zencodec::encode::Fidelity) -> Self {
        use zencodec::encode::{Fidelity, LossyTarget};
        match fidelity {
            Fidelity::Lossless => self.with_exact_lossless(),
            Fidelity::Lossy(LossyTarget::CodecSpecificQuality(q)) => {
                self.with_native_fidelity_quality(q)
            }
            Fidelity::Lossy(LossyTarget::ApproxSsim2(s)) => self.with_native_fidelity_quality(s),
            Fidelity::Lossy(LossyTarget::ApproxButteraugli(d)) => {
                let q = (96.0 - d * 12.0).clamp(0.0, 100.0);
                self.with_native_fidelity_quality(q)
            }
            // `Fidelity` / `LossyTarget` are `#[non_exhaustive]`.
            _ => self.with_lossless(false),
        }
    }

    fn resolved_target_fidelity(&self) -> Option<zencodec::encode::Fidelity> {
        use zencodec::encode::Fidelity;
        if self.inner.lossless
            && self.inner.color_model == crate::EncodeColorModel::Rgb
            && self.inner.chroma_subsampling == crate::EncodeChromaSubsampling::Yuv444
            && self.inner.pixel_range != Some(crate::EncodePixelRange::Limited)
            && self.inner.alpha_color_mode == crate::EncodeAlphaMode::UnassociatedDirty
            && super::operating_point::available_fidelity(&self.inner)
        {
            Some(Fidelity::Lossless)
        } else {
            Some(Fidelity::codec_quality(self.inner.quality))
        }
    }

    fn with_alpha_quality(mut self, quality: f32) -> Self {
        self.inner = self.inner.alpha_quality(quality);
        self
    }

    fn alpha_quality(&self) -> Option<f32> {
        self.inner.alpha_quality
    }

    /// Core-adjusted resource estimate via zencodec's unified `estimate` API.
    ///
    /// Delegates to the crate's calibrated
    /// [`crate::heuristics::estimate_encode_threaded`] (memory / time /
    /// output, keyed on the AV1 `speed` preset and the input bytes-per-pixel
    /// stratum, adjusted for `compute.cores()`): wall time is divided by the
    /// measured Amdahl speedup — better than the linear `at_cores` division,
    /// which is therefore NOT applied on top (it would divide a second time)
    /// — and the peak tiers carry the measured per-thread working-set term
    /// (`ThreadingInfo::mem_bytes_per_thread`), so a many-core environment
    /// sees the higher parallel peak, not the single-thread one. The local
    /// [`crate::heuristics::ThreadingInfo`] maps onto the shared
    /// [`zencodec::estimate::ThreadingInformation`] only here at the boundary —
    /// the codec's local heuristics stay decoupled from the optional `zencodec`
    /// dependency, so a decode-only build still compiles.
    fn estimate_encode_resources(
        &self,
        image: &zencodec::estimate::ImageCharacteristics,
        compute: &zencodec::estimate::ComputeEnvironment,
    ) -> zencodec::estimate::ResourceEstimate {
        use zencodec::estimate::{ResourceEstimate, ThreadingInformation};
        let resolved = super::operating_point::resolve_backend_for_image_with_effort(
            &self.inner,
            self.controls.effort,
            image,
        );
        let speed = self
            .controls
            .effort
            .and_then(|effort| {
                let pixels = image
                    .pixels()
                    .saturating_mul(u64::from(image.frame_count()));
                effort_speed(&resolved, effort, Some(pixels)).ok()
            })
            .unwrap_or_else(|| resolved.speed_effective());
        let bpp = image.pixel_format().layout().bytes_per_pixel() as u8;
        // Estimate for the arm THIS config will actually encode on. The model
        // used to serve one number for every backend, which under-predicted
        // Av1Backend::Zenav1Svt by 1.34x at 4K — a cap sized from that is the
        // unsafe direction. Measured arm ratios:
        // benchmarks/avif_backend_calib_2026-08-13.tsv.
        let arm = crate::heuristics::EstimateArm::for_config(&resolved);
        let lti = crate::heuristics::encode_threading_info(image.pixels());
        let ti = if lti.parallel {
            // The AV1 encode saturates at `max_useful_threads` (the tile count,
            // which scales with image size). The local `parallel_fraction` /
            // `mem_bytes_per_thread` are not carried by the published
            // ThreadingInformation, which models only the saturation knee.
            ThreadingInformation::parallel(lti.max_useful_threads)
        } else {
            ThreadingInformation::SERIAL
        };
        let cores = compute.cores();
        let (w, h) = (image.width(), image.height());
        match (
            crate::heuristics::estimate_encode_for(w, h, bpp, speed, arm),
            crate::heuristics::estimate_encode_threaded_for(w, h, bpp, speed, cores, arm),
        ) {
            (Some(single), Some(threaded)) => {
                // wall = Amdahl-adjusted; cpu = total work ≈ the calibrated
                // single-thread time (threads=1 calibration, wall ≈ user).
                ResourceEstimate::new(threaded.peak_memory_bytes, threaded.time_ms as u64)
                    .with_peak_memory_bytes_max(threaded.peak_memory_bytes_max)
                    .with_cpu_ms(single.time_ms as u64)
                    .with_threading(ti)
            }
            _ => ResourceEstimate::conservative(image).at_cores(cores),
        }
    }

    fn job(self) -> AvifEncodeJob {
        AvifEncodeJob {
            config: self,
            pulse: None,
            exif: None,
            icc_profile: None,
            xmp: None,
            limits: ResourceLimits::none(),
            cicp: None,
            content_light_level: None,
            mastering_display: None,
            rotation: None,
            mirror: None,
            orientation: zencodec::Orientation::Identity,
            orientation_mode: None,
            policy: None,
            required_metadata: None,
            discard_icc: false,
            discard_cicp: false,
            canvas_size: None,
            gain_map: None,
            square_pixels: false,
            loop_count: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use imgref::Img;

    #[cfg(feature = "encode-imazen")]
    #[test]
    fn lossless_to_lossy_clears_native_state() {
        use zencodec::encode::{EncoderConfig as _, Fidelity};
        let lossless = AvifEncoderConfig::new().with_fidelity(Fidelity::Lossless);
        assert!(lossless.inner.lossless);
        for lossy in [
            lossless.clone().with_lossless_mode(false),
            lossless.clone().with_lossless(false),
            lossless.with_fidelity(Fidelity::codec_quality(70.0)),
        ] {
            assert_eq!(lossy.is_lossless(), Some(false));
            assert!(!lossy.inner.lossless);
            assert_ne!(lossy.resolved_target_fidelity(), Some(Fidelity::Lossless));
            assert_eq!(lossy.inner.color_model, crate::EncodeColorModel::default());
            assert_eq!(
                lossy.inner.alpha_color_mode,
                crate::EncodeAlphaMode::default()
            );
        }
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn fidelity_targets_roundtrip() {
        use zencodec::encode::{EncoderConfig as _, Fidelity};

        // Codec quality dial round-trips as itself, on the lossy path.
        let cq = AvifEncoderConfig::new().with_fidelity(Fidelity::codec_quality(70.0));
        assert_eq!(
            cq.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(70.0))
        );
        assert_eq!(cq.is_lossless(), Some(false));

        // SSIM2 + butteraugli map onto the quality dial, reported as codec_quality.
        let s2 = AvifEncoderConfig::new().with_fidelity(Fidelity::ssim2(90.0));
        assert_eq!(
            s2.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(90.0))
        );
        let bt = AvifEncoderConfig::new().with_fidelity(Fidelity::butteraugli(2.0));
        assert_eq!(
            bt.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(72.0))
        );

        // Lossless is real (and reported) only under `encode-imazen`; otherwise
        // it degrades to top quality and is NOT reported as lossless.
        let ll = AvifEncoderConfig::new().with_fidelity(Fidelity::Lossless);
        if cfg!(feature = "encode-imazen") {
            assert_eq!(ll.resolved_target_fidelity(), Some(Fidelity::Lossless));
            assert_eq!(ll.is_lossless(), Some(true));
        } else {
            assert_eq!(
                ll.resolved_target_fidelity(),
                Some(Fidelity::codec_quality(100.0))
            );
            assert_eq!(ll.is_lossless(), Some(false));
        }
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn encoding_default_roundtrip() {
        let enc = AvifEncoderConfig::new().with_quality(80.0);
        let pixels = vec![
            Rgb {
                r: 128u8,
                g: 64,
                b: 32
            };
            64
        ];
        let img = Img::new(pixels, 8, 8);
        let output = enc.encode_rgb8(img.as_ref()).unwrap();
        assert!(!output.data().is_empty());
        assert_eq!(output.format(), ImageFormat::Avif);
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn encoding_rgba8() {
        let enc = AvifEncoderConfig::new().with_quality(80.0);
        let pixels = vec![
            Rgba {
                r: 100u8,
                g: 150,
                b: 200,
                a: 128
            };
            64
        ];
        let img = Img::new(pixels, 8, 8);
        let output = enc.encode_rgba8(img.as_ref()).unwrap();
        assert!(!output.data().is_empty());
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn encoding_gray8() {
        let enc = AvifEncoderConfig::new().with_quality(80.0);
        let pixels = vec![rgb::Gray::new(128u8); 64];
        let img = Img::new(pixels, 8, 8);
        let output = enc.encode_gray8(img.as_ref()).unwrap();
        assert!(!output.data().is_empty());
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn supported_descriptors_includes_rgbx_and_bgrx() {
        use zencodec::encode::EncoderConfig;
        let desc = AvifEncoderConfig::supported_pixel_formats();
        assert!(
            desc.contains(&PixelFormat::RGBX8_SRGB),
            "RGBX8_SRGB must be in supported_pixel_formats"
        );
        assert!(
            desc.contains(&PixelFormat::BGRX8_SRGB),
            "BGRX8_SRGB must be in supported_pixel_formats"
        );
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn effort_and_quality_getters() {
        use zencodec::encode::EncoderConfig;
        let config = AvifEncoderConfig::new()
            .with_generic_quality(75.0)
            .with_generic_effort(5);

        assert_eq!(config.generic_quality(), Some(75.0));
        assert_eq!(config.generic_effort(), Some(5));
        assert_eq!(config.is_lossless(), Some(false));
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn encode_capabilities_match_native_gray_and_f32() {
        use zencodec::encode::EncoderConfig;
        let caps = AvifEncoderConfig::capabilities();
        assert_eq!(
            caps.native_gray(),
            cfg!(feature = "encode-mono"),
            "native_gray is true iff encode-mono encodes Cs400 directly"
        );
        assert!(
            !caps.native_f32(),
            "native_f32 should be false: f32 quantizes to u8/u16"
        );
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn encode_capabilities_include_animation() {
        use zencodec::encode::EncoderConfig;
        let caps = AvifEncoderConfig::capabilities();
        assert!(caps.animation(), "animation should be true");
    }

    /// `estimate_encode_resources` must be thread-aware: more cores → higher
    /// peak (per-thread working-set term) and lower wall time (Amdahl), with
    /// cpu_ms carrying the single-thread work.
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn estimate_encode_resources_is_thread_aware() {
        use zencodec::encode::EncoderConfig as _;
        use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};
        use zenpixels::PixelFormat;

        let config = AvifEncoderConfig::new();
        let image = ImageCharacteristics::new(2048, 2048, PixelFormat::RGB8_SRGB);
        let e1 = config.estimate_encode_resources(&image, &ComputeEnvironment::conservative());
        let e8 = config
            .estimate_encode_resources(&image, &ComputeEnvironment::conservative().with_cores(8));
        assert!(
            e8.peak_memory_bytes_est().unwrap() > e1.peak_memory_bytes_est().unwrap(),
            "peaks must carry the per-thread term"
        );
        assert!(
            e8.peak_memory_bytes_max().unwrap() > e1.peak_memory_bytes_max().unwrap(),
            "max peak must carry the per-thread term"
        );
        assert!(
            e8.wall_ms().unwrap() < e1.wall_ms().unwrap(),
            "wall time must shrink with cores"
        );
        assert_eq!(
            e1.cpu_ms().unwrap(),
            e8.cpu_ms().unwrap(),
            "total CPU work is core-invariant"
        );
    }
}
