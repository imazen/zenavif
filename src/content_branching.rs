//! Zero-blob content-aware AV1 still-encoding branching from live
//! `zenanalyze` Tier-1 features or a caller-supplied [`zenanalyze_api::Offer`].
//!
//! This module ships **no** trained picker weights and is independent of the
//! `auto-tune` feature. Callers can either reuse a shared
//! [`zenanalyze_api::Offer`] (version-pinned per feature via
//! `zenanalyze::versioning::feature_version_hash_by_name`) or fall back to
//! minimal Tier-1 extraction on RGB8 pixels.
//!
//! # Classification & routing
//!
//! Four interpretable content strata are derived from seven Tier-1 features:
//!
//! * [`ContentClass::Photo`] — photographic / continuous-tone imagery.
//! * [`ContentClass::ScreenUiText`] — crisp synthetic UI, documents, charts,
//!   and screen text.
//! * [`ContentClass::FlatIllustration`] — smooth anti-aliased flat vector art
//!   and clipart with broad flat regions and softer chroma transitions.
//! * [`ContentClass::Hybrid`] — screenshots and web pages mixing crisp UI/text
//!   with embedded photography or large color counts.
//!
//! Use [`ContentBranchingPlan::for_rgb8`] (or [`ContentBranchingPlan::for_offer`]
//! to reuse an existing [`zenanalyze_api::Offer`] without touching pixels), then
//! call [`ContentBranchingPlan::apply_to_config`] with
//! [`ChromaBranching::Preserve`] or [`ChromaBranching::AutoAom444`].

use zenanalyze::feature::{AnalysisFeature, AnalysisQuery, FeatureSet};

/// Minimum `patch_fraction_fast` for synthetic / non-photographic imagery.
const SYNTHETIC_PATCH_FRACTION_MIN: f32 = 0.30;
/// Minimum `edge_slope_stdev` for synthetic / non-photographic imagery.
const SYNTHETIC_EDGE_SLOPE_STDEV_MIN: f32 = 35.0;
/// Minimum `max(cb_peak_sharpness, cr_peak_sharpness)` indicating crisp colored
/// chroma edges (text/UI/plots) rather than smooth illustration gradients.
const CRISP_CHROMA_PEAK_MIN: f32 = 7.0;
/// Minimum `flat_color_block_ratio` for smooth flat illustrations.
const FLAT_ILLUSTRATION_RATIO_MIN: f32 = 0.70;
/// Minimum `distinct_color_bins` separating multi-tone flat illustrations from
/// tiny-palette icons or monochrome graphics.
const FLAT_ILLUSTRATION_BINS_MIN: u32 = 200;
/// Above this `distinct_color_bins` count, synthetic pages contain embedded
/// photographic regions (`Hybrid`).
const PURE_UI_MAX_COLOR_BINS: u32 = 1500;
/// Below this `patch_fraction_fast`, synthetic pages contain substantial
/// textured/photographic regions (`Hybrid`).
const PURE_UI_PATCH_FRACTION_MIN: f32 = 0.65;
/// Minimum `distinct_color_bins` before selecting 4:4:4 chroma for crisp
/// colored UI on explicit AOM encodes (avoids upgrading tiny-palette pixel art
/// or monochrome text where 4:2:0 palette/IntraBC already matches 4:4:4).
const PREFER_444_MIN_COLOR_BINS: u32 = 64;

/// Required `zenanalyze` Tier-1 features for [`ContentFeatures`].
const REQUIRED_FEATURES: [AnalysisFeature; 7] = [
    AnalysisFeature::PatchFractionFast,
    AnalysisFeature::FlatColorBlockRatio,
    AnalysisFeature::EdgeSlopeStdev,
    AnalysisFeature::CbPeakSharpness,
    AnalysisFeature::CrPeakSharpness,
    AnalysisFeature::DistinctColorBins,
    AnalysisFeature::PaletteFitsIn256,
];

/// Feature names in the exact order of [`REQUIRED_FEATURES`].
const REQUIRED_FEATURE_NAMES: [&str; 7] = [
    REQUIRED_FEATURES[0].name(),
    REQUIRED_FEATURES[1].name(),
    REQUIRED_FEATURES[2].name(),
    REQUIRED_FEATURES[3].name(),
    REQUIRED_FEATURES[4].name(),
    REQUIRED_FEATURES[5].name(),
    REQUIRED_FEATURES[6].name(),
];

/// Feature names expected when reusing a caller-supplied
/// [`zenanalyze_api::Offer`].
///
/// Orchestrators that run a single shared `zenanalyze` pass across multiple
/// codecs can select these names to populate an [`zenanalyze_api::Offer`] that
/// [`ContentBranchingPlan::for_offer`], [`ContentBranchingPlan::for_rgb8`], and
/// [`ContentFeatures::from_offer`] reuse without touching pixels again.
#[must_use]
pub const fn required_feature_names() -> &'static [&'static str] {
    &REQUIRED_FEATURE_NAMES
}

/// Coarse content stratum used to branch AV1 still-encoding parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ContentClass {
    /// Continuous-tone photograph or natural textured scene.
    Photo,
    /// Crisp synthetic UI, text, terminal, diagram, or plot screenshot.
    ScreenUiText,
    /// Smooth flat vector illustration or anti-aliased clipart.
    FlatIllustration,
    /// Mixed screenshot / webpage combining UI/text with embedded photos.
    Hybrid,
}

/// How [`ContentBranchingPlan::apply_to_config`] handles chroma subsampling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChromaBranching {
    /// Leave the caller's `chroma_subsampling` untouched on every backend.
    #[default]
    Preserve,
    /// For an explicit YCbCr lossy [`crate::Av1Backend::Zenav1Aom`] config,
    /// select `Yuv444` on crisp colored UI/text and `Yuv420` on all other
    /// strata. Preserves caller chroma on RGB identity, lossless, automatic,
    /// SVT, and Zenravif configs.
    AutoAom444,
}

/// Minimal Tier-1 `zenanalyze` features driving [`ContentBranchingPlan`].
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct ContentFeatures {
    patch_fraction_fast: f32,
    flat_color_block_ratio: f32,
    edge_slope_stdev: f32,
    cb_peak_sharpness: f32,
    cr_peak_sharpness: f32,
    distinct_color_bins: u32,
    palette_fits_in_256: bool,
}

impl ContentFeatures {
    /// Fraction of fast-scanned patches classified as flat/synthetic.
    #[must_use]
    pub const fn patch_fraction_fast(&self) -> f32 {
        self.patch_fraction_fast
    }

    /// Fraction of blocks containing near-flat single-color regions.
    #[must_use]
    pub const fn flat_color_block_ratio(&self) -> f32 {
        self.flat_color_block_ratio
    }

    /// Standard deviation of directional edge slopes.
    #[must_use]
    pub const fn edge_slope_stdev(&self) -> f32 {
        self.edge_slope_stdev
    }

    /// Peak sharpness in the Cb chroma channel.
    #[must_use]
    pub const fn cb_peak_sharpness(&self) -> f32 {
        self.cb_peak_sharpness
    }

    /// Peak sharpness in the Cr chroma channel.
    #[must_use]
    pub const fn cr_peak_sharpness(&self) -> f32 {
        self.cr_peak_sharpness
    }

    /// Approximate count of distinct quantized color bins.
    #[must_use]
    pub const fn distinct_color_bins(&self) -> u32 {
        self.distinct_color_bins
    }

    /// Whether the sampled color palette fits in 256 entries.
    #[must_use]
    pub const fn palette_fits_in_256(&self) -> bool {
        self.palette_fits_in_256
    }

    /// Extract features from a shared [`zenanalyze_api::Offer`], version-pinned
    /// per feature against this build's `zenanalyze` feature definitions.
    ///
    /// Returns `None` if the offer uses a non-default config hash, lacks any
    /// required feature, carries a drifted feature code version, or contains
    /// non-finite values.
    #[must_use]
    pub fn from_offer(offer: &zenanalyze_api::Offer<'_>) -> Option<Self> {
        if offer.provenance().config_hash() != 0 {
            return None;
        }
        let vals = crate::offer_reuse::reuse_pinned(offer, required_feature_names())?;
        if vals.len() != REQUIRED_FEATURES.len() || !vals.iter().all(|v| v.is_finite()) {
            return None;
        }
        Some(Self {
            patch_fraction_fast: vals[0],
            flat_color_block_ratio: vals[1],
            edge_slope_stdev: vals[2],
            cb_peak_sharpness: vals[3],
            cr_peak_sharpness: vals[4],
            distinct_color_bins: vals[5].max(0.0) as u32,
            palette_fits_in_256: vals[6] > 0.5,
        })
    }

    /// Extract the minimal 7-feature Tier-1 set directly from packed RGB8
    /// pixels (`rgb.len() == width * height * 3`).
    ///
    /// Returns `None` on zero dimensions, mismatched slice length, or
    /// non-finite analysis output.
    #[must_use]
    pub fn extract_rgb8(rgb: &[u8], width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let expected_len = usize::try_from(width)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?
            .checked_mul(3)?;
        if rgb.len() != expected_len {
            return None;
        }
        let mut set = FeatureSet::new();
        for f in REQUIRED_FEATURES {
            set = set.with(f);
        }
        let query = AnalysisQuery::new(set);
        let res = zenanalyze::analyze_features_rgb8(rgb, width, height, &query);
        let pff = res.get_f32(AnalysisFeature::PatchFractionFast)?;
        let flat = res.get_f32(AnalysisFeature::FlatColorBlockRatio)?;
        let eslv = res.get_f32(AnalysisFeature::EdgeSlopeStdev)?;
        let cbp = res.get_f32(AnalysisFeature::CbPeakSharpness)?;
        let crp = res.get_f32(AnalysisFeature::CrPeakSharpness)?;
        let bins = res.get_f32(AnalysisFeature::DistinctColorBins)?;
        let pal256 = res.get_f32(AnalysisFeature::PaletteFitsIn256)?;
        if ![pff, flat, eslv, cbp, crp, bins, pal256]
            .iter()
            .all(|v| v.is_finite())
        {
            return None;
        }
        Some(Self {
            patch_fraction_fast: pff,
            flat_color_block_ratio: flat,
            edge_slope_stdev: eslv,
            cb_peak_sharpness: cbp,
            cr_peak_sharpness: crp,
            distinct_color_bins: bins.max(0.0) as u32,
            palette_fits_in_256: pal256 > 0.5,
        })
    }

    /// Reuse a valid caller [`zenanalyze_api::Offer`] when available, falling
    /// back to minimal live RGB8 extraction otherwise.
    #[must_use]
    pub fn from_offer_or_rgb8(
        rgb: &[u8],
        width: u32,
        height: u32,
        offer: Option<&zenanalyze_api::Offer<'_>>,
    ) -> Option<Self> {
        if let Some(o) = offer
            && let Some(feats) = Self::from_offer(o)
        {
            return Some(feats);
        }
        Self::extract_rgb8(rgb, width, height)
    }
}

/// Content-aware AV1 still-encoding recommendations produced from
/// [`ContentFeatures`] without any bundled model weights.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct ContentBranchingPlan {
    content_class: ContentClass,
    features: Option<ContentFeatures>,
    prefer_444_for_aom: bool,
}

impl Default for ContentBranchingPlan {
    fn default() -> Self {
        Self {
            content_class: ContentClass::Photo,
            features: None,
            prefer_444_for_aom: false,
        }
    }
}

impl ContentBranchingPlan {
    /// Classify pre-extracted [`ContentFeatures`] into a [`ContentBranchingPlan`].
    #[must_use]
    pub fn from_features(features: &ContentFeatures) -> Self {
        let pff = features.patch_fraction_fast;
        let flat = features.flat_color_block_ratio;
        let eslv = features.edge_slope_stdev;
        let chroma_peak = features.cb_peak_sharpness.max(features.cr_peak_sharpness);
        let bins = features.distinct_color_bins;

        let is_synthetic = pff.is_finite()
            && eslv.is_finite()
            && pff >= SYNTHETIC_PATCH_FRACTION_MIN
            && eslv >= SYNTHETIC_EDGE_SLOPE_STDEV_MIN;

        let content_class = if !is_synthetic {
            ContentClass::Photo
        } else if chroma_peak < CRISP_CHROMA_PEAK_MIN
            && flat >= FLAT_ILLUSTRATION_RATIO_MIN
            && bins >= FLAT_ILLUSTRATION_BINS_MIN
        {
            ContentClass::FlatIllustration
        } else if bins > PURE_UI_MAX_COLOR_BINS || pff < PURE_UI_PATCH_FRACTION_MIN {
            ContentClass::Hybrid
        } else {
            ContentClass::ScreenUiText
        };

        let prefer_444_for_aom = content_class == ContentClass::ScreenUiText
            && chroma_peak >= CRISP_CHROMA_PEAK_MIN
            && bins >= PREFER_444_MIN_COLOR_BINS;

        Self {
            content_class,
            features: Some(*features),
            prefer_444_for_aom,
        }
    }

    /// Build a plan strictly from a caller [`zenanalyze_api::Offer`] without
    /// touching pixels. Returns `None` if the offer cannot supply all
    /// version-pinned features.
    #[must_use]
    pub fn for_offer(offer: &zenanalyze_api::Offer<'_>) -> Option<Self> {
        ContentFeatures::from_offer(offer).map(|f| Self::from_features(&f))
    }

    /// Compute a plan for packed RGB8 pixels, reusing a valid caller
    /// [`zenanalyze_api::Offer`] when supplied.
    ///
    /// On empty, zero-dimension, or malformed inputs, returns a fallback plan
    /// (`features().is_none()`) whose [`Self::apply_to_config`] is a no-op so
    /// caller configurations are never mutated on failed analysis.
    #[must_use]
    pub fn for_rgb8(
        rgb: &[u8],
        width: u32,
        height: u32,
        offer: Option<&zenanalyze_api::Offer<'_>>,
    ) -> Self {
        match ContentFeatures::from_offer_or_rgb8(rgb, width, height, offer) {
            Some(feats) => Self::from_features(&feats),
            None => Self::default(),
        }
    }

    /// Classified content stratum.
    #[must_use]
    pub const fn content_class(&self) -> ContentClass {
        self.content_class
    }

    /// Underlying features when analysis succeeded, or `None` on fallback.
    #[must_use]
    pub const fn features(&self) -> Option<&ContentFeatures> {
        self.features.as_ref()
    }

    /// Whether full-resolution 4:4:4 chroma is recommended for AOM YCbCr
    /// encoding (`true` only for crisp colored anti-aliased UI/text/plots).
    #[must_use]
    pub const fn prefer_444_for_aom(&self) -> bool {
        self.prefer_444_for_aom
    }

    /// Backend-aware chroma recommendation when [`ChromaBranching::AutoAom444`]
    /// is used.
    ///
    /// Returns `Some(Yuv444)` / `Some(Yuv420)` for [`crate::Av1Backend::Zenav1Aom`]
    /// and `None` for other backends (where caller chroma is preserved).
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[must_use]
    pub const fn recommended_chroma(
        &self,
        backend: crate::Av1Backend,
    ) -> Option<crate::EncodeChromaSubsampling> {
        match backend {
            crate::Av1Backend::Zenav1Aom => Some(if self.prefer_444_for_aom {
                crate::EncodeChromaSubsampling::Yuv444
            } else {
                crate::EncodeChromaSubsampling::Yuv420
            }),
            _ => None,
        }
    }

    /// Overlay this plan's screen-content settings onto an existing
    /// [`crate::AomStillTuning`], preserving caller choices for `tune`,
    /// `max_partition`, and `superres`.
    #[cfg(feature = "zenav1-aom-encode")]
    #[must_use]
    pub fn apply_aom_tuning(&self, base: crate::AomStillTuning) -> crate::AomStillTuning {
        let trial = match self.content_class {
            ContentClass::Photo => crate::AomScreenTrial::Off,
            ContentClass::ScreenUiText | ContentClass::FlatIllustration | ContentClass::Hybrid => {
                crate::AomScreenTrial::Nominated
            }
        };
        base.with_palette(true)
            .with_intrabc(true)
            .with_screen_trial(trial)
    }

    /// Overlay this plan's SVT still-image tuning onto an existing
    /// [`crate::SvtTuning`].
    ///
    /// Applies [`crate::SvtTuning::still_image`] only when `base` is completely
    /// default (`base == SvtTuning::new()`). Any explicit caller setting
    /// (including `tune(SvtTune::Psnr)`, `sharpness`, `variance_boost`,
    /// `quantization_matrices`, `screen_content`, or `ac_bias`) is preserved
    /// untouched because `SvtTune::StillImage` overrides individual knobs
    /// inside the encoder.
    ///
    /// Note: this preset is for color (`encode_rgb*` / `encode_rgba*`) inputs;
    /// SVT monochrome (`encode_gray8` / `encode_gray16`) requires default
    /// coding tools and rejects `SvtTune::StillImage`.
    #[cfg(feature = "encode-svt-only")]
    #[must_use]
    pub fn apply_svt_tuning(&self, base: crate::SvtTuning) -> crate::SvtTuning {
        if base == crate::SvtTuning::new() {
            crate::SvtTuning::still_image()
        } else {
            base
        }
    }

    /// Recommended [`crate::PalettePreference`] for the Zenravif backend.
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[must_use]
    pub const fn palette_preference(&self) -> crate::PalettePreference {
        match self.content_class {
            ContentClass::Photo => crate::PalettePreference::Auto,
            ContentClass::ScreenUiText | ContentClass::FlatIllustration | ContentClass::Hybrid => {
                crate::PalettePreference::Always
            }
        }
    }

    /// Apply this plan to an [`crate::EncoderConfig`].
    ///
    /// Contract guarantees:
    /// * **No-op on fallback or lossless:** If analysis failed
    ///   (`self.features().is_none()`) or `config` is lossless, `config` is
    ///   returned unchanged.
    /// * **Automatic configs stay routable:** Backend-specific coding tools are
    ///   applied only when `config.explicit_backend()` names that backend, so
    ///   automatic routing (including lossless and grayscale fallbacks) is
    ///   never locked into a single backend.
    /// * **Caller choices survive:** Existing `AomStillTuning` fields (`tune`,
    ///   `max_partition`, `superres`) and any explicit `SvtTuning` override
    ///   (including explicit `SvtTune::Psnr`, `sharpness`, `variance_boost`,
    ///   `quantization_matrices`, `screen_content`, or `ac_bias`) are preserved.
    ///   On explicit SVT configs, `SvtTuning::still_image()` is applied only on
    ///   default `SvtTuning::new()` 4:2:0 YCbCr color configs (not 4:4:4 until
    ///   upstream SVT QM fixes are pinned, and not for monochrome
    ///   `encode_gray8` / `encode_gray16` inputs, which require default SVT
    ///   coding tools).
    /// * **Chroma branching is opt-in and non-destructive:** Only
    ///   [`ChromaBranching::AutoAom444`] adjusts `chroma_subsampling`, and only
    ///   for explicit YCbCr lossy [`crate::Av1Backend::Zenav1Aom`] configs
    ///   (never downgrading RGB identity, lossless, SVT, Zenravif, or automatic
    ///   configs).
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[must_use]
    #[allow(unused_mut)]
    pub fn apply_to_config(
        &self,
        mut config: crate::EncoderConfig,
        chroma: ChromaBranching,
    ) -> crate::EncoderConfig {
        if self.features.is_none() || config.lossless {
            return config;
        }

        match config.explicit_backend() {
            #[cfg(feature = "zenav1-aom-encode")]
            Some(crate::Av1Backend::Zenav1Aom) => {
                let merged = self.apply_aom_tuning(config.aom_tuning());
                config = config.with_aom_tuning(merged);
                if chroma == ChromaBranching::AutoAom444
                    && config.color_model != crate::EncodeColorModel::Rgb
                    && let Some(target) = self.recommended_chroma(crate::Av1Backend::Zenav1Aom)
                {
                    config = config.chroma_subsampling(target);
                }
            }
            #[cfg(feature = "encode-svt-only")]
            Some(crate::Av1Backend::Zenav1Svt) => {
                // Keep 4:4:4 Mainline SVT safe against QM mismatch until the
                // upstream zenav1-svt pin includes the Mainline QM fix.
                if config.chroma_subsampling == crate::EncodeChromaSubsampling::Yuv420
                    && config.color_model != crate::EncodeColorModel::Rgb
                {
                    let merged = self.apply_svt_tuning(config.svt_tuning());
                    config = config.with_svt_tuning(merged);
                }
            }
            Some(crate::Av1Backend::Zenravif) => {
                #[cfg(feature = "encode-imazen")]
                {
                    config = config.with_palette_preference(Some(self.palette_preference()));
                }
            }
            _ => {
                // Automatic backend selection (or backend compiled out): leave
                // config untouched so automatic routing keeps full fallback
                // eligibility (lossless, grayscale, 16-bit, RGB identity).
                let _ = chroma;
            }
        }
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feats(
        pff: f32,
        flat: f32,
        eslv: f32,
        cbp: f32,
        crp: f32,
        bins: u32,
        pal256: bool,
    ) -> ContentFeatures {
        ContentFeatures {
            patch_fraction_fast: pff,
            flat_color_block_ratio: flat,
            edge_slope_stdev: eslv,
            cb_peak_sharpness: cbp,
            cr_peak_sharpness: crp,
            distinct_color_bins: bins,
            palette_fits_in_256: pal256,
        }
    }

    fn make_offer_with_config(
        pairs: &[(&str, f32)],
        config_hash: u64,
    ) -> zenanalyze_api::OwnedOffer {
        let cells: Vec<zenanalyze_api::OwnedFeatureResult> = pairs
            .iter()
            .filter_map(|(name, value)| {
                let full = zenanalyze::versioning::feature_version_hash_by_name(name)?;
                let qualified = zenanalyze_api::NamedFeature::qualified_for(
                    name,
                    zenanalyze_api::NamedFeature::fold_hash(full),
                );
                Some(zenanalyze_api::OwnedFeatureResult::new(&qualified, *value))
            })
            .collect();
        zenanalyze_api::OwnedOffer::new(
            cells,
            zenanalyze_api::Provenance::new(zenanalyze::analyzer_version())
                .with_config(config_hash),
        )
    }

    fn make_offer(pairs: &[(&str, f32)]) -> zenanalyze_api::OwnedOffer {
        make_offer_with_config(pairs, 0)
    }

    fn as_offer(owned: &zenanalyze_api::OwnedOffer) -> Vec<zenanalyze_api::FeatureResult<'_>> {
        owned
            .features()
            .iter()
            .map(zenanalyze_api::OwnedFeatureResult::as_ref)
            .collect()
    }

    #[test]
    fn classify_four_strata_and_444_gate() {
        let photo =
            ContentBranchingPlan::from_features(&feats(0.08, 0.15, 22.0, 2.1, 1.8, 3200, false));
        assert_eq!(photo.content_class(), ContentClass::Photo);
        assert!(!photo.prefer_444_for_aom());

        let crisp_ui =
            ContentBranchingPlan::from_features(&feats(0.92, 0.85, 58.0, 42.0, 18.0, 280, false));
        assert_eq!(crisp_ui.content_class(), ContentClass::ScreenUiText);
        assert!(crisp_ui.prefer_444_for_aom());

        // Monochrome or tiny-palette UI stays ScreenUiText but does NOT request 4:4:4.
        let mono_text =
            ContentBranchingPlan::from_features(&feats(0.96, 0.90, 72.0, 0.4, 0.3, 18, true));
        assert_eq!(mono_text.content_class(), ContentClass::ScreenUiText);
        assert!(!mono_text.prefer_444_for_aom());

        let tiny_pixel_art =
            ContentBranchingPlan::from_features(&feats(0.88, 0.80, 62.0, 35.0, 25.0, 12, true));
        assert_eq!(tiny_pixel_art.content_class(), ContentClass::ScreenUiText);
        assert!(!tiny_pixel_art.prefer_444_for_aom());

        let flat_art =
            ContentBranchingPlan::from_features(&feats(0.95, 0.88, 60.0, 3.2, 4.1, 410, false));
        assert_eq!(flat_art.content_class(), ContentClass::FlatIllustration);
        assert!(!flat_art.prefer_444_for_aom());

        let hybrid =
            ContentBranchingPlan::from_features(&feats(0.82, 0.78, 55.0, 45.0, 30.0, 5400, false));
        assert_eq!(hybrid.content_class(), ContentClass::Hybrid);
        assert!(!hybrid.prefer_444_for_aom());
    }

    #[test]
    fn offer_reuse_short_circuits_pixel_analysis_and_rejects_custom_config() {
        let names = required_feature_names();
        assert_eq!(names.len(), REQUIRED_FEATURES.len());
        let pairs = [
            (names[0], 0.91),
            (names[1], 0.82),
            (names[2], 61.0),
            (names[3], 48.0),
            (names[4], 12.0),
            (names[5], 320.0),
            (names[6], 0.0),
        ];
        let owned = make_offer(&pairs);
        let cells = as_offer(&owned);
        let offer = zenanalyze_api::Offer::new(&cells, owned.provenance());
        let plan_only = ContentBranchingPlan::for_offer(&offer).expect("offer plan");
        assert_eq!(plan_only.content_class(), ContentClass::ScreenUiText);
        assert!(plan_only.prefer_444_for_aom());

        // Empty pixels prove Offer reuse never reads pixels.
        let plan = ContentBranchingPlan::for_rgb8(&[], 0, 0, Some(&offer));
        assert_eq!(plan, plan_only);

        // Non-zero config_hash must NOT be reused.
        let custom = make_offer_with_config(&pairs, 0x1234);
        let custom_cells = as_offer(&custom);
        let custom_offer = zenanalyze_api::Offer::new(&custom_cells, custom.provenance());
        assert!(ContentBranchingPlan::for_offer(&custom_offer).is_none());
    }

    #[test]
    fn offer_and_own_pass_match_on_synthetic_inputs() {
        let (w, h) = (128u32, 128u32);
        let mut photo = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                let v = x
                    .wrapping_mul(2_654_435_761)
                    .wrapping_add(y.wrapping_mul(2_246_822_519));
                let v = (v ^ (v >> 15)).wrapping_mul(2_246_822_519);
                photo.push((128 + ((v >> 8) & 0x3f) as i32 - 32) as u8);
                photo.push((128 + ((v >> 14) & 0x3f) as i32 - 32) as u8);
                photo.push((128 + ((v >> 20) & 0x3f) as i32 - 32) as u8);
            }
        }
        let direct = ContentBranchingPlan::for_rgb8(&photo, w, h, None);
        assert_eq!(direct.content_class(), ContentClass::Photo);
        let f = direct.features().expect("valid photo features");
        let names = required_feature_names();
        let owned = make_offer(&[
            (names[0], f.patch_fraction_fast()),
            (names[1], f.flat_color_block_ratio()),
            (names[2], f.edge_slope_stdev()),
            (names[3], f.cb_peak_sharpness()),
            (names[4], f.cr_peak_sharpness()),
            (names[5], f.distinct_color_bins() as f32),
            (names[6], if f.palette_fits_in_256() { 1.0 } else { 0.0 }),
        ]);
        let cells = as_offer(&owned);
        let offer = zenanalyze_api::Offer::new(&cells, owned.provenance());
        let reused = ContentBranchingPlan::for_rgb8(&[], 0, 0, Some(&offer));
        assert_eq!(reused, direct);
    }

    #[test]
    fn degenerate_inputs_degrade_to_noop_plan() {
        let empty = ContentBranchingPlan::for_rgb8(&[], 0, 0, None);
        assert_eq!(empty.content_class(), ContentClass::Photo);
        assert!(!empty.prefer_444_for_aom());
        assert!(empty.features().is_none());

        // Short slice must not panic or misread.
        assert!(ContentFeatures::extract_rgb8(&[0u8; 10], 16, 16).is_none());

        let nan_plan = ContentBranchingPlan::from_features(&feats(
            f32::NAN,
            0.9,
            60.0,
            50.0,
            50.0,
            300,
            false,
        ));
        assert_eq!(nan_plan.content_class(), ContentClass::Photo);
        assert!(!nan_plan.prefer_444_for_aom());
    }

    #[cfg(feature = "zenav1-aom-encode")]
    #[test]
    fn apply_preserves_caller_knobs_lossless_auto_and_branches_aom_chroma() {
        let ui =
            ContentBranchingPlan::from_features(&feats(0.90, 0.80, 60.0, 40.0, 22.0, 350, false));
        let base_aom = crate::EncoderConfig::new()
            .backend(crate::Av1Backend::Zenav1Aom)
            .chroma_subsampling(crate::EncodeChromaSubsampling::Yuv420)
            .with_aom_tuning(
                crate::AomStillTuning::new()
                    .with_tune(crate::AomTune::Iq)
                    .with_max_partition(Some(64)),
            );

        // ChromaBranching::Preserve keeps caller's chroma_subsampling AND AomTune / max_partition.
        let preserved = ui.apply_to_config(base_aom.clone(), ChromaBranching::Preserve);
        assert_eq!(
            preserved.chroma_subsampling_value(),
            crate::EncodeChromaSubsampling::Yuv420
        );
        assert_eq!(preserved.aom_tuning().tune, crate::AomTune::Iq);
        assert_eq!(preserved.aom_tuning().max_partition, Some(64));
        assert!(preserved.aom_tuning().palette);
        assert!(preserved.aom_tuning().intrabc);
        assert_eq!(
            preserved.aom_tuning().screen_trial,
            crate::AomScreenTrial::Nominated
        );

        // AutoAom444 selects 4:4:4 for crisp colored UI on explicit AOM.
        let aom_444 = ui.apply_to_config(base_aom, ChromaBranching::AutoAom444);
        assert_eq!(
            aom_444.chroma_subsampling_value(),
            crate::EncodeChromaSubsampling::Yuv444
        );
        assert_eq!(
            ui.recommended_chroma(crate::Av1Backend::Zenav1Aom),
            Some(crate::EncodeChromaSubsampling::Yuv444)
        );
        assert_eq!(ui.recommended_chroma(crate::Av1Backend::Zenav1Svt), None);

        // Default SVT 4:2:0 gets StillImage; explicit caller SVT overrides (including
        // explicit SvtTune::Psnr or sharpness/ac_bias) are left completely untouched.
        let svt_420_default = ui.apply_to_config(
            crate::EncoderConfig::new()
                .backend(crate::Av1Backend::Zenav1Svt)
                .chroma_subsampling(crate::EncodeChromaSubsampling::Yuv420),
            ChromaBranching::AutoAom444,
        );
        assert_eq!(
            svt_420_default.chroma_subsampling_value(),
            crate::EncodeChromaSubsampling::Yuv420
        );
        assert_eq!(
            svt_420_default.svt_tuning(),
            crate::SvtTuning::still_image()
        );

        let custom_svt_tuning = crate::SvtTuning::new().sharpness(-3).ac_bias(1.0);
        let svt_420_custom = ui.apply_to_config(
            crate::EncoderConfig::new()
                .backend(crate::Av1Backend::Zenav1Svt)
                .chroma_subsampling(crate::EncodeChromaSubsampling::Yuv420)
                .with_svt_tuning(custom_svt_tuning),
            ChromaBranching::AutoAom444,
        );
        assert_eq!(svt_420_custom.svt_tuning(), custom_svt_tuning);

        let explicit_psnr_tuning = crate::SvtTuning::new().tune(crate::SvtTune::Psnr);
        let svt_420_psnr = ui.apply_to_config(
            crate::EncoderConfig::new()
                .backend(crate::Av1Backend::Zenav1Svt)
                .chroma_subsampling(crate::EncodeChromaSubsampling::Yuv420)
                .with_svt_tuning(explicit_psnr_tuning),
            ChromaBranching::AutoAom444,
        );
        assert_eq!(svt_420_psnr.svt_tuning(), explicit_psnr_tuning);

        // SVT default 4:4:4 keeps 4:4:4 AND avoids triggering pre-fix Mainline 4:4:4 QM mismatch.
        let svt_444 = ui.apply_to_config(
            crate::EncoderConfig::new().backend(crate::Av1Backend::Zenav1Svt),
            ChromaBranching::AutoAom444,
        );
        assert_eq!(
            svt_444.chroma_subsampling_value(),
            crate::EncodeChromaSubsampling::Yuv444
        );
        assert_eq!(svt_444.svt_tuning().tune_value(), crate::SvtTune::Psnr);

        // Automatic config stays completely routable (no foreign backend tuning, chroma preserved).
        let auto_cfg = ui.apply_to_config(crate::EncoderConfig::new(), ChromaBranching::AutoAom444);
        assert!(auto_cfg.backend_is_automatic());
        assert_eq!(
            auto_cfg.chroma_subsampling_value(),
            crate::EncodeChromaSubsampling::Yuv444
        );
        assert_eq!(auto_cfg.svt_tuning().tune_value(), crate::SvtTune::Psnr);

        // Photo selects 4:2:0 on AOM YCbCr and turns screen_trial Off.
        let photo =
            ContentBranchingPlan::from_features(&feats(0.05, 0.20, 18.0, 2.0, 1.0, 2500, false));
        let aom_photo = photo.apply_to_config(
            crate::EncoderConfig::new().backend(crate::Av1Backend::Zenav1Aom),
            ChromaBranching::AutoAom444,
        );
        assert_eq!(
            aom_photo.chroma_subsampling_value(),
            crate::EncodeChromaSubsampling::Yuv420
        );
        assert_eq!(
            aom_photo.aom_tuning().screen_trial,
            crate::AomScreenTrial::Off
        );

        // RGB color model and lossless configs preserve Yuv444 and never break validate().
        let rgb_photo = photo.apply_to_config(
            crate::EncoderConfig::new()
                .backend(crate::Av1Backend::Zenav1Aom)
                .color_model(crate::EncodeColorModel::Rgb),
            ChromaBranching::AutoAom444,
        );
        assert_eq!(
            rgb_photo.chroma_subsampling_value(),
            crate::EncodeChromaSubsampling::Yuv444
        );
        let lossless_aom = photo.apply_to_config(
            crate::EncoderConfig::new()
                .backend(crate::Av1Backend::Zenav1Aom)
                .with_lossless(true),
            ChromaBranching::AutoAom444,
        );
        assert_eq!(
            lossless_aom.chroma_subsampling_value(),
            crate::EncodeChromaSubsampling::Yuv444
        );
        assert!(!lossless_aom.aom_tuning().palette);

        // Failed analysis (features == None) is a strict no-op even on explicit AOM.
        let failed = ContentBranchingPlan::for_rgb8(&[0u8; 5], 16, 16, None);
        let untouched = failed.apply_to_config(
            crate::EncoderConfig::new()
                .backend(crate::Av1Backend::Zenav1Aom)
                .with_aom_tuning(
                    crate::AomStillTuning::new().with_screen_trial(crate::AomScreenTrial::Detector),
                ),
            ChromaBranching::AutoAom444,
        );
        assert_eq!(
            untouched.chroma_subsampling_value(),
            crate::EncodeChromaSubsampling::Yuv444
        );
        assert_eq!(
            untouched.aom_tuning().screen_trial,
            crate::AomScreenTrial::Detector
        );
    }
}

#[cfg(all(test, feature = "zenav1-aom-encode"))]
mod roundtrip_tests {
    use super::*;
    use crate::{Av1Backend, EncodeChromaSubsampling, EncoderConfig, StopToken, Unstoppable};

    fn make_crisp_colored_ui(w: u32, h: u32) -> Vec<u8> {
        let mut rgb = vec![248u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 3) as usize;
                if y < 24 {
                    rgb[idx] = 30;
                    rgb[idx + 1] = 64;
                    rgb[idx + 2] = 175;
                } else if (x == 16 || x == w - 16) && y > 32 && y < h - 16 {
                    rgb[idx] = 220;
                    rgb[idx + 1] = 38;
                    rgb[idx + 2] = 38;
                } else if y > 40
                    && y < h - 24
                    && (y % 12 == 0 || y % 12 == 1)
                    && x > 24
                    && x < w - 24
                {
                    let band = ((x / 16) + (y / 12)) % 6;
                    let cols: [(u8, u8, u8); 6] = [
                        (220, 38, 38),
                        (22, 163, 74),
                        (37, 99, 235),
                        (217, 119, 6),
                        (147, 51, 234),
                        (15, 23, 42),
                    ];
                    let (r, g, b) = cols[band as usize];
                    rgb[idx] = r;
                    rgb[idx + 1] = g;
                    rgb[idx + 2] = b;
                } else if x > 32 && x < 160 && y > 44 && y < 108 && (x % 8 == 0) {
                    rgb[idx] = ((x * 3) & 0xff) as u8;
                    rgb[idx + 1] = ((y * 5) & 0xff) as u8;
                    rgb[idx + 2] = 210;
                }
            }
        }
        rgb
    }

    fn make_photo_like(w: u32, h: u32) -> Vec<u8> {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            let fy = y as f64 / h.max(1) as f64;
            for x in 0..w {
                let fx = x as f64 / w.max(1) as f64;
                let v = x
                    .wrapping_mul(2_654_435_761)
                    .wrapping_add(y.wrapping_mul(2_246_822_519));
                let v = (v ^ (v >> 15)).wrapping_mul(2_246_822_519);
                let wave1 = (fx * 9.0 + fy * 4.0).sin() * 35.0;
                let wave2 = (fx * 17.0 - fy * 13.0).cos() * 20.0;
                let grain_r = ((v >> 8) & 0x0f) as i32 - 8;
                let grain_g = ((v >> 14) & 0x0f) as i32 - 8;
                let grain_b = ((v >> 20) & 0x0f) as i32 - 8;
                let r = (110.0 + fx * 60.0 + wave1 + wave2) as i32 + grain_r;
                let g = (100.0 + fy * 55.0 + wave1 * 0.7 - wave2 * 0.5) as i32 + grain_g;
                let b = (120.0 + (fx + fy) * 30.0 - wave1 * 0.6 + wave2 * 0.8) as i32 + grain_b;
                rgb.push(r.clamp(0, 255) as u8);
                rgb.push(g.clamp(0, 255) as u8);
                rgb.push(b.clamp(0, 255) as u8);
            }
        }
        rgb
    }

    fn decoded_rgb_psnr(orig_rgb: &[u8], avif: &[u8]) -> f64 {
        let dec = crate::decode(avif).expect("decode AVIF");
        let bytes = dec
            .as_view()
            .to_contiguous_bytes()
            .expect("contiguous decoded RGB8 bytes");
        assert_eq!(orig_rgb.len(), bytes.len());
        let mse: f64 = orig_rgb
            .iter()
            .zip(bytes.iter())
            .map(|(&a, &b)| {
                let d = f64::from(a) - f64::from(b);
                d * d
            })
            .sum::<f64>()
            / orig_rgb.len() as f64;
        if mse < 1e-9 {
            99.0
        } else {
            10.0 * (255.0_f64 * 255.0_f64 / mse).log10()
        }
    }

    #[test]
    fn end_to_end_branched_encode_decode_with_psnr_and_lossless_guards() {
        let (w, h) = (192u32, 128u32);
        let ui = make_crisp_colored_ui(w, h);
        let ui_img = imgref::Img::new(
            bytemuck::cast_slice::<u8, rgb::RGB8>(&ui),
            w as usize,
            h as usize,
        );
        let ui_plan = ContentBranchingPlan::for_rgb8(&ui, w, h, None);
        assert_eq!(ui_plan.content_class(), ContentClass::ScreenUiText);

        // 1. Explicit AOM with AutoAom444 on crisp UI
        let aom_cfg = ui_plan.apply_to_config(
            EncoderConfig::new()
                .backend(Av1Backend::Zenav1Aom)
                .quality(80.0)
                .speed(8),
            ChromaBranching::AutoAom444,
        );
        let aom_out =
            crate::encode_rgb8(ui_img, &aom_cfg, StopToken::new(Unstoppable)).expect("AOM UI");
        let psnr_aom_ui = decoded_rgb_psnr(&ui, &aom_out.avif_file);
        assert!(
            psnr_aom_ui >= 34.0,
            "AOM UI PSNR too low: {psnr_aom_ui:.2} dB"
        );

        // 2. Explicit SVT 4:4:4 with Preserve (must NOT trigger QM mismatch corruption!)
        let svt_444_cfg = ui_plan.apply_to_config(
            EncoderConfig::new()
                .backend(Av1Backend::Zenav1Svt)
                .quality(80.0)
                .speed(8),
            ChromaBranching::Preserve,
        );
        assert_eq!(
            svt_444_cfg.chroma_subsampling_value(),
            EncodeChromaSubsampling::Yuv444
        );
        let svt_444_out = crate::encode_rgb8(ui_img, &svt_444_cfg, StopToken::new(Unstoppable))
            .expect("SVT 4:4:4 UI");
        let psnr_svt_444 = decoded_rgb_psnr(&ui, &svt_444_out.avif_file);
        assert!(
            psnr_svt_444 >= 34.0,
            "SVT 4:4:4 UI PSNR corrupted: {psnr_svt_444:.2} dB"
        );

        // 3. Explicit SVT 4:2:0 gets StillImage cleanly on default SvtTuning, while
        //    an explicit caller SvtTuning override (sharpness -3) produces the exact
        //    un-planned bytes and differs from StillImage output.
        let svt_420_cfg = ui_plan.apply_to_config(
            EncoderConfig::new()
                .backend(Av1Backend::Zenav1Svt)
                .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
                .quality(80.0)
                .speed(8),
            ChromaBranching::AutoAom444,
        );
        let svt_420_out = crate::encode_rgb8(ui_img, &svt_420_cfg, StopToken::new(Unstoppable))
            .expect("SVT 4:2:0 UI");
        let psnr_svt_420 = decoded_rgb_psnr(&ui, &svt_420_out.avif_file);
        assert!(
            psnr_svt_420 >= 25.0,
            "SVT 4:2:0 UI PSNR too low: {psnr_svt_420:.2} dB"
        );

        let svt_420_sharp_raw = EncoderConfig::new()
            .backend(Av1Backend::Zenav1Svt)
            .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
            .with_svt_tuning(crate::SvtTuning::new().sharpness(-3))
            .quality(80.0)
            .speed(8);
        let svt_420_sharp_planned =
            ui_plan.apply_to_config(svt_420_sharp_raw.clone(), ChromaBranching::AutoAom444);
        let raw_bytes = crate::encode_rgb8(ui_img, &svt_420_sharp_raw, StopToken::new(Unstoppable))
            .expect("SVT 4:2:0 raw sharpness(-3)")
            .avif_file;
        let planned_bytes =
            crate::encode_rgb8(ui_img, &svt_420_sharp_planned, StopToken::new(Unstoppable))
                .expect("SVT 4:2:0 planned sharpness(-3)")
                .avif_file;
        assert_eq!(
            planned_bytes, raw_bytes,
            "explicit SvtTuning::sharpness(-3) must not be overridden by StillImage"
        );
        assert_ne!(
            planned_bytes, svt_420_out.avif_file,
            "explicit sharpness(-3) encode must differ from StillImage encode"
        );

        // 4. Automatic config + lossless RGB & YCbCr stay valid & lossless!
        let auto_lossless_rgb = ui_plan.apply_to_config(
            EncoderConfig::new()
                .color_model(crate::EncodeColorModel::Rgb)
                .with_lossless(true)
                .speed(8),
            ChromaBranching::AutoAom444,
        );
        let auto_out = crate::encode_rgb8(ui_img, &auto_lossless_rgb, StopToken::new(Unstoppable))
            .expect("automatic lossless RGB must stay valid");
        let psnr_lossless = decoded_rgb_psnr(&ui, &auto_out.avif_file);
        assert!(
            psnr_lossless >= 90.0,
            "lossless RGB degraded: {psnr_lossless:.2} dB"
        );

        #[cfg(feature = "encode-imazen")]
        {
            let ravif_lossless = ui_plan.apply_to_config(
                EncoderConfig::new()
                    .backend(Av1Backend::Zenravif)
                    .with_lossless(true)
                    .speed(8),
                ChromaBranching::AutoAom444,
            );
            assert_eq!(
                ravif_lossless.chroma_subsampling_value(),
                EncodeChromaSubsampling::Yuv444
            );
            let ravif_out =
                crate::encode_rgb8(ui_img, &ravif_lossless, StopToken::new(Unstoppable))
                    .expect("Zenravif lossless YCbCr must stay valid");
            let psnr_ravif_lossless = decoded_rgb_psnr(&ui, &ravif_out.avif_file);
            assert!(
                psnr_ravif_lossless >= 45.0,
                "Zenravif lossless YCbCr degraded: {psnr_ravif_lossless:.2} dB"
            );
        }

        // 5. Automatic config + encode_rgb16 and encode_gray8 remain routable
        let rgb16: Vec<rgb::Rgb<u16>> = ui
            .chunks_exact(3)
            .map(|c| {
                rgb::Rgb::new(
                    u16::from(c[0]) * 257,
                    u16::from(c[1]) * 257,
                    u16::from(c[2]) * 257,
                )
            })
            .collect();
        let rgb16_img = imgref::Img::new(rgb16.as_slice(), w as usize, h as usize);
        let auto_cfg = ui_plan.apply_to_config(
            EncoderConfig::new().quality(80.0).speed(8),
            ChromaBranching::AutoAom444,
        );
        let rgb16_out = crate::encode_rgb16(rgb16_img, &auto_cfg, StopToken::new(Unstoppable))
            .expect("automatic encode_rgb16 must stay valid");
        assert!(!rgb16_out.avif_file.is_empty());

        #[cfg(feature = "encode-mono")]
        {
            let gray8: Vec<u8> = ui.chunks_exact(3).map(|c| c[1]).collect();
            let gray_img = imgref::Img::new(gray8.as_slice(), w as usize, h as usize);
            let gray_out = crate::encode_gray8(gray_img, &auto_cfg, StopToken::new(Unstoppable))
                .expect("automatic encode_gray8 must stay valid");
            assert!(!gray_out.avif_file.is_empty());
        }

        // 6. Explicit AOM on photo selects 4:2:0 and decodes cleanly
        let photo = make_photo_like(w, h);
        let photo_img = imgref::Img::new(
            bytemuck::cast_slice::<u8, rgb::RGB8>(&photo),
            w as usize,
            h as usize,
        );
        let photo_plan = ContentBranchingPlan::for_rgb8(&photo, w, h, None);
        assert_eq!(photo_plan.content_class(), ContentClass::Photo);
        let photo_cfg = photo_plan.apply_to_config(
            EncoderConfig::new()
                .backend(Av1Backend::Zenav1Aom)
                .quality(75.0)
                .speed(8),
            ChromaBranching::AutoAom444,
        );
        assert_eq!(
            photo_cfg.chroma_subsampling_value(),
            EncodeChromaSubsampling::Yuv420
        );
        let photo_out = crate::encode_rgb8(photo_img, &photo_cfg, StopToken::new(Unstoppable))
            .expect("AOM photo");
        let psnr_photo = decoded_rgb_psnr(&photo, &photo_out.avif_file);
        assert!(
            psnr_photo >= 30.0,
            "AOM photo PSNR too low: {psnr_photo:.2} dB"
        );
    }
}
