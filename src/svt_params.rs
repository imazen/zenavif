//! SVT-AV1 still-image encoder knobs for [`crate::Av1Backend::Zenav1Svt`].
//!
//! This module is **private and always compiled**. [`SvtParams`] is reachable
//! from outside the crate only as `zenavif::expert::SvtParams`, which
//! `src/expert.rs` re-exports behind the `__expert` cargo feature — the type
//! is unstable expert surface exactly like the rest of that module.
//!
//! It lives here rather than in `expert.rs` because the svt-rs encode seam
//! (`src/encoder_svt_rs.rs`) needs the type on the ordinary `zenav1-svt`
//! path, where `__expert` is off. Defining it inside the `__expert`-gated
//! module broke every `--features encode` build: `EncoderConfig` names the
//! type in a field, so `cargo check --lib --features encode` failed with
//! `E0433: cannot find \`expert\` in \`crate\`` on 2026-09-02 (CI run
//! 33657668239, red on ubuntu/macos/windows). Keep the definition here and the
//! re-export there.

// ============================================================================
// SVT-AV1 still-image knobs (`Av1Backend::Zenav1Svt`)
// ============================================================================

/// Still-image encoder knobs for the [`crate::Av1Backend::Zenav1Svt`] backend.
///
/// **Unstable surface** — same contract as `expert::InternalParams`: that surface is
/// explicitly not part of the public API and exists so a sweep / picker /
/// calibration pipeline can drive parameter combinations. Apply via
/// [`crate::EncoderConfig::with_svt_params`].
///
/// Every field's [`Default`] is **what the seam configures today**, so a
/// default `SvtParams` is byte-identical to not setting one at all. The
/// defaults are SVT-AV1 v4.2.0 *mainline* defaults (tune 1 = PSNR, QM off,
/// variance boost off, sharpness 0) — deliberately **not** the upstream
/// still-image recipe, which is `--tune 3` + variance boost + QM. Measuring
/// the distance between those two is the point of the knob sweep.
///
/// Fields map one-to-one onto `svtav1_encoder::pipeline::EncodePipeline`'s
/// `hdr` (a `HdrForkConfig`) and its tile fields. Knobs that the port
/// refuses, ignores or has no consumer for are deliberately absent — see
/// `zenmetrics/benchmarks/avif_knob_dossier_2026-09-01.md` §4.2 for the
/// refused/inert inventory and §8.1 for why these nine are the ones worth
/// sweeping.
///
/// # Tune is a super-factor
///
/// `tune` 3 (IQ) and 4 (MS-SSIM) **rewrite other fields of this struct** at
/// encode time via the port's own `HdrForkConfig::apply_tune_overrides`
/// (`enable_qm`, the QM levels, `sharpness`, the variance-boost trio, and for
/// IQ also `max_tx_size` — by qp — and `screen_content_mode`). Setting those
/// fields alongside `tune = 3` does not do what it looks like: the tune wins.
/// [`Self::resolved`] applies exactly that rewrite, which is what the sweep
/// planner fingerprints, so aliased spellings collapse to one cell instead of
/// being encoded repeatedly under different names.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(feature = "routing-replay", serde(deny_unknown_fields))]
pub struct SvtParams {
    /// Numeric rate-distortion tune. See [`SvtTune`] for codes 0–6.
    pub tune: u8,
    /// `--enable-variance-boost`: per-64×64 delta-q that lowers qindex on
    /// low-variance superblocks. The main perceptual lever that is not the
    /// quantizer. Off in SVT mainline; forced on by tune 3/4.
    pub enable_variance_boost: bool,
    /// `--variance-boost-strength`, 1..=4. Upstream: "strength 3 is best for
    /// still images". **3 and 4 saturate to the same plan**, so there are
    /// three distinct levels. Out-of-range values panic in a release build
    /// (the port guards this with `debug_assert` only), so
    /// [`Self::clamped`] pins it — apply it before handing a value to the
    /// encoder.
    pub variance_boost_strength: u8,
    /// `--variance-octile`, 1..=8 (upstream recommends 4–7): how much of a
    /// superblock must be low-contrast to be boosted. Same release-mode
    /// out-of-range panic as `variance_boost_strength`; same clamp.
    pub variance_octile: u8,
    /// `--enable-qm`: quantization matrices. **Off by default in SVT**, in
    /// contrast to libaom, which turns them on for images.
    pub enable_qm: bool,
    /// `--qm-min`, 0..=15. Applied to luma and chroma alike, matching what
    /// the port's tune-IQ override does.
    pub min_qm_level: u8,
    /// `--qm-max`, 0..=15 (15 = identity).
    pub max_qm_level: u8,
    /// `--sharpness`, -7..=7. **Categorical, not a linear dial** — both
    /// backends' image tunes force 7, and the underlying behaviour is a set of
    /// discrete switches rather than a smooth ramp. Negative values bias the
    /// loop filter toward smoothing, as in C SVT-AV1.
    pub sharpness: i8,
    /// `--scm`: `None` derives the screen-content mode from the preset (the
    /// default); `Some(3)` forces the anti-alias-aware detector on at any
    /// preset, enabling palette + IntraBC. Decisive on text/UI content.
    pub force_screen_content_mode: Option<u8>,
    /// `--ac-bias`, 0.0..=8.0: RD bias toward high-frequency error (texture
    /// and grain retention). Live in mainline; default 0.0.
    pub ac_bias: f64,
    /// `--max-tx-size`, **32 or 64 only** (the port hard-refuses anything
    /// else). 32 forbids 64×64 square transforms. Tune IQ selects it *by qp*
    /// (32 at qp ≤ 45), i.e. upstream's own optimum is quality-dependent.
    pub max_tx_size: u8,
    /// `--tile-columns` as log2. Encode + decode parallelism at an efficiency
    /// cost; unlike `threads` it moves bytes, so it is a modelled axis.
    pub tile_cols_log2: u8,
    /// `--tile-rows` as log2.
    pub tile_rows_log2: u8,
    /// Horizontal superres denominator, 9–16. `None` keeps the coded width.
    #[cfg_attr(feature = "routing-replay", serde(default))]
    pub superres: Option<u8>,
    /// **Research-only**: fixed per-plane chroma delta-q `(u, v)` in qindex
    /// units, replacing the derived chroma deltas (zenav1-svt's `__expert`
    /// `ChromaQOverride`). Each value must be in `-64..=63` and applies to
    /// both the DC and AC quantizer of its plane; positive is coarser.
    /// `u != v` signals `separate_uv_delta_q = 1`.
    ///
    /// For decorrelated-plane research stimuli (chroma much coarser or finer
    /// than luma), not a quality knob, and with no C counterpart. Refused on
    /// every backend other than [`crate::Av1Backend::Zenav1Svt`], under
    /// `SvtParity`, for monochrome input, and in builds without `__expert`
    /// (where it could not be applied) — never silently dropped.
    #[cfg_attr(feature = "routing-replay", serde(default))]
    pub chroma_q: Option<(i8, i8)>,
    /// Which tuning fields the caller set explicitly through [`SvtTuning`]
    /// (`EXPLICIT_*` bits). A reference with its own defaults (Ratchet) must
    /// still honor an explicit request for the Mainline value, such as
    /// "variance boost off" or "sharpness 0". Fields assigned directly on
    /// this expert struct count as explicit when they differ from Mainline.
    #[cfg_attr(feature = "routing-replay", serde(default))]
    pub(crate) explicit: u16,
}

pub(crate) const EXPLICIT_TUNE: u16 = 1 << 0;
pub(crate) const EXPLICIT_BOOST: u16 = 1 << 1;
pub(crate) const EXPLICIT_BOOST_STRENGTH: u16 = 1 << 2;
pub(crate) const EXPLICIT_OCTILE: u16 = 1 << 3;
pub(crate) const EXPLICIT_QM: u16 = 1 << 4;
pub(crate) const EXPLICIT_QM_LEVELS: u16 = 1 << 5;
pub(crate) const EXPLICIT_SHARPNESS: u16 = 1 << 6;
pub(crate) const EXPLICIT_SCREEN: u16 = 1 << 7;
pub(crate) const EXPLICIT_AC_BIAS: u16 = 1 << 8;

impl Default for SvtParams {
    fn default() -> Self {
        Self {
            tune: 1,
            enable_variance_boost: false,
            variance_boost_strength: 2,
            variance_octile: 5,
            enable_qm: false,
            min_qm_level: 8,
            max_qm_level: 15,
            sharpness: 0,
            force_screen_content_mode: None,
            ac_bias: 0.0,
            max_tx_size: 64,
            tile_cols_log2: 0,
            tile_rows_log2: 0,
            chroma_q: None,
            superres: None,
            explicit: 0,
        }
    }
}

// `is_default` / `deviations` / `resolved` are consumed only by the
// `__expert`-gated sweep planner (`src/sweep.rs`); `clamped` is on the
// ordinary encode path. Without `__expert` the first three are genuinely
// unreachable, so silence dead_code there rather than crate-wide.
#[cfg_attr(not(feature = "__expert"), allow(dead_code))]
impl SvtParams {
    /// `true` when every field is at its [`Default`] — i.e. this config asks
    /// for exactly what the seam does with no `SvtParams` at all.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// How many fields deviate from the default, counting the
    /// variance-boost trio and the QM triple as **one** deviation each
    /// (they are one knob with a compound value, not three independent
    /// ones — a design that counted them separately would spend its
    /// interaction budget crossing a knob with itself).
    // `ac_bias` is an f64, but its values are literal grid points copied from
    // the axis definition, never computed, so exact comparison is asking the
    // right question: "is this field still the default spelling?"
    #[allow(clippy::float_cmp)]
    #[must_use]
    pub fn deviations(&self) -> u8 {
        let d = Self::default();
        u8::from(self.tune != d.tune)
            + u8::from(
                self.enable_variance_boost != d.enable_variance_boost
                    || self.variance_boost_strength != d.variance_boost_strength
                    || self.variance_octile != d.variance_octile,
            )
            + u8::from(
                self.enable_qm != d.enable_qm
                    || self.min_qm_level != d.min_qm_level
                    || self.max_qm_level != d.max_qm_level,
            )
            + u8::from(self.sharpness != d.sharpness)
            + u8::from(self.force_screen_content_mode != d.force_screen_content_mode)
            + u8::from(self.ac_bias != d.ac_bias)
            + u8::from(self.max_tx_size != d.max_tx_size)
            + u8::from(
                self.tile_cols_log2 != d.tile_cols_log2 || self.tile_rows_log2 != d.tile_rows_log2,
            )
            + u8::from(self.chroma_q != d.chroma_q)
    }

    /// Whether the caller explicitly set a tuning field (`EXPLICIT_*`).
    pub(crate) fn is_explicit(&self, bit: u16) -> bool {
        self.explicit & bit != 0
    }

    /// Clamp the two fields the port guards with `debug_assert` only.
    ///
    /// `variance_boost_strength` indexes a `[f64; 5]` and `variance_octile`
    /// feeds `octile * SUBBLOCKS_IN_OCTILE - 1`, both behind assertions that
    /// **vanish in a release build** — and every fleet worker is a release
    /// build. The seam clamps rather than refuses so a sweep cell can never
    /// take down a worker.
    #[must_use]
    pub fn clamped(mut self) -> Self {
        self.variance_boost_strength = self.variance_boost_strength.clamp(1, 4);
        self.variance_octile = self.variance_octile.clamp(1, 8);
        self.min_qm_level = self.min_qm_level.min(15);
        self.max_qm_level = self.max_qm_level.min(15);
        self.max_tx_size = if self.max_tx_size == 32 { 32 } else { 64 };
        self.sharpness = self.sharpness.clamp(-7, 7);
        self
    }

    /// The configuration the encoder will actually run: [`Self::clamped`]
    /// with the port's own tune overrides applied for the given CLI-domain
    /// `qp`.
    ///
    /// This is a **transcription** of `HdrForkConfig::apply_tune_overrides`
    /// (zenav1-svt `hdr_mode.rs`), restricted to the fields this struct
    /// carries. It is kept here rather than called through the port so the
    /// sweep planner can resolve a cell without an `zenav1-svt` build; the
    /// test `resolved_matches_the_port_tune_overrides` (behind that feature)
    /// pins the two together.
    #[must_use]
    pub fn resolved(self, qp: u8) -> Self {
        let mut r = self.clamped();
        // TUNE_IQ (3) and TUNE_MS_SSIM (4) share this block.
        if r.tune == 3 || r.tune == 4 {
            r.enable_qm = true;
            r.min_qm_level = 4;
            r.max_qm_level = 10;
            r.sharpness = 7;
            r.enable_variance_boost = true;
            r.variance_boost_strength = 3;
        }
        // IQ only, on top of the shared block.
        if r.tune == 3 {
            r.max_tx_size = if qp <= 45 { 32 } else { 64 };
            r.force_screen_content_mode = Some(3);
        }
        r
    }
}

// ============================================================================
// Stable SVT tuning surface
// ============================================================================

/// The rate-distortion target the SVT encoder optimizes (`--tune`).
///
/// [`SvtTune::StillImage`] is SVT-AV1's still-image recipe ("tune IQ"): it
/// turns on quantization matrices, variance boost and sharpness 7, picks the
/// largest transform by quantizer, and forces screen-content detection. It
/// overrides those individual [`SvtTuning`] settings while selected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[cfg_attr(
    feature = "routing-replay",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum SvtTune {
    /// Visual quality (`--tune 0`).
    VisualQuality,
    /// PSNR (`--tune 1`), SVT-AV1's mainline default.
    #[default]
    Psnr,
    /// SSIM (`--tune 2`).
    Ssim,
    /// The still-image recipe (`--tune 3`, "IQ").
    StillImage,
    /// MS-SSIM (`--tune 4`). Shares the still-image coding-tool overrides
    /// except the transform-size and screen-content choices.
    MsSsim,
    /// VMAF (`--tune 5`). Zen stills allow this tune. C parity refuses it
    /// for all-intra coding.
    Vmaf,
    /// Ratchet's FilmGrain rate-distortion tune (`--tune 6`).
    /// Grain synthesis and signaling use a separate configuration.
    FilmGrain,
}

impl SvtTune {
    const fn code(self) -> u8 {
        match self {
            Self::VisualQuality => 0,
            Self::Psnr => 1,
            Self::Ssim => 2,
            Self::StillImage => 3,
            Self::MsSsim => 4,
            Self::Vmaf => 5,
            Self::FilmGrain => 6,
        }
    }

    const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::VisualQuality,
            1 => Self::Psnr,
            2 => Self::Ssim,
            3 => Self::StillImage,
            4 => Self::MsSsim,
            5 => Self::Vmaf,
            6 => Self::FilmGrain,
            _ => return None,
        })
    }
}

/// Perceptual tuning for the [`crate::Av1Backend::Zenav1Svt`] encoder.
///
/// [`SvtTuning::new`] is SVT-AV1's mainline configuration (tune PSNR, no
/// quantization matrices, no variance boost, sharpness 0) and is what an
/// untuned SVT config uses. [`SvtTuning::still_image`] is the
/// upstream still-image recipe. Every setter clamps to the encoder's legal
/// range; out-of-range values never reach it.
///
/// Apply with [`crate::EncoderConfig::with_svt_tuning`]. Speed, quality, bit
/// depth, chroma subsampling, lossless and film grain stay on
/// [`crate::EncoderConfig`] because they are not SVT-specific.
///
/// ```
/// use zenavif::{EncoderConfig, SvtTune, SvtTuning};
///
/// let config = EncoderConfig::new().quality(80.0).with_svt_tuning(
///     SvtTuning::new()
///         .tune(SvtTune::Ssim)
///         .sharpness(4)
///         .variance_boost(Some(3)),
/// );
/// assert_eq!(config.svt_tuning().tune_value(), SvtTune::Ssim);
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct SvtTuning {
    params: SvtParams,
}

// The only float, `ac_bias`, is always finite: the setter and `from_params`
// map non-finite values to 0.0, so equality is reflexive.
impl Eq for SvtTuning {}

impl Default for SvtTuning {
    fn default() -> Self {
        Self::new()
    }
}

impl SvtTuning {
    /// SVT-AV1's mainline configuration: what an untuned config encodes with.
    #[must_use]
    pub fn new() -> Self {
        Self {
            params: SvtParams::default(),
        }
    }

    /// The upstream still-image recipe: [`SvtTune::StillImage`]. This is the
    /// SVT counterpart of zenravif's `EncoderConfig::still_image_preset` (with
    /// `encode-imazen`);
    /// each applies only to its own backend.
    #[must_use]
    pub fn still_image() -> Self {
        Self::new().tune(SvtTune::StillImage)
    }

    /// Use horizontal AV1 superres on lossy 4:2:0. The displayed width is unchanged.
    pub fn superres(mut self, denominator: Option<u8>) -> Self {
        self.params.superres = denominator;
        self
    }

    /// Select the rate-distortion target.
    #[must_use]
    pub fn tune(mut self, tune: SvtTune) -> Self {
        self.params.tune = tune.code();
        self.params.explicit |= EXPLICIT_TUNE;
        self
    }

    /// Loop-filter sharpness, -7..=7 (clamped), as in SVT-AV1's
    /// `--sharpness`. Behaves as a set of discrete switches rather than a
    /// smooth dial; negative values favor smoothing.
    #[must_use]
    pub fn sharpness(mut self, sharpness: i8) -> Self {
        self.params.sharpness = sharpness.clamp(-7, 7);
        self.params.explicit |= EXPLICIT_SHARPNESS;
        self
    }

    /// Variance boost (adaptive quantization): lower the quantizer on
    /// low-contrast superblocks. `None` turns it off; `Some(strength)` turns
    /// it on at strength 1..=4 (clamped). Strengths 3 and 4 code the same.
    #[must_use]
    pub fn variance_boost(mut self, strength: Option<u8>) -> Self {
        self.params.enable_variance_boost = strength.is_some();
        self.params.explicit |= EXPLICIT_BOOST;
        if let Some(strength) = strength {
            self.params.variance_boost_strength = strength.clamp(1, 4);
            self.params.explicit |= EXPLICIT_BOOST_STRENGTH;
        }
        self
    }

    /// How much of a superblock must be low-contrast before variance boost
    /// applies, in eighths, 1..=8 (clamped; upstream recommends 4–7).
    #[must_use]
    pub fn variance_octile(mut self, octile: u8) -> Self {
        self.params.variance_octile = octile.clamp(1, 8);
        self.params.explicit |= EXPLICIT_OCTILE;
        self
    }

    /// Quantization matrices. `None` turns them off; `Some((min, max))`
    /// turns them on with levels 0..=15 (clamped, 15 = flat), applied to luma
    /// and chroma alike. Levels are ordered so that `min <= max`.
    #[must_use]
    pub fn quantization_matrices(mut self, levels: Option<(u8, u8)>) -> Self {
        self.params.enable_qm = levels.is_some();
        self.params.explicit |= EXPLICIT_QM;
        if let Some((a, b)) = levels {
            let (a, b) = (a.min(15), b.min(15));
            self.params.min_qm_level = a.min(b);
            self.params.max_qm_level = a.max(b);
            self.params.explicit |= EXPLICIT_QM_LEVELS;
        }
        self
    }

    /// Screen-content tools (palette and intra block copy). `None` lets the
    /// speed preset decide; `Some(true)` forces anti-alias-aware detection on,
    /// which is decisive on text and UI; `Some(false)` turns them off.
    #[must_use]
    pub fn screen_content(mut self, mode: Option<bool>) -> Self {
        self.params.force_screen_content_mode = mode.map(|on| if on { 3 } else { 0 });
        self.params.explicit |= EXPLICIT_SCREEN;
        self
    }

    /// Bias rate-distortion decisions toward retaining high-frequency texture
    /// and grain, 0.0..=8.0 (clamped; non-finite values select 0.0).
    #[must_use]
    pub fn ac_bias(mut self, bias: f32) -> Self {
        self.params.ac_bias = if bias.is_finite() {
            f64::from(bias.clamp(0.0, 8.0))
        } else {
            0.0
        };
        self.params.explicit |= EXPLICIT_AC_BIAS;
        self
    }

    /// The selected rate-distortion target.
    #[must_use]
    pub fn tune_value(&self) -> SvtTune {
        SvtTune::from_code(self.params.tune).unwrap_or_default()
    }

    /// The loop-filter sharpness.
    #[must_use]
    pub fn sharpness_value(&self) -> i8 {
        self.params.sharpness.clamp(-7, 7)
    }

    /// The variance-boost strength, or `None` when off.
    #[must_use]
    pub fn variance_boost_value(&self) -> Option<u8> {
        self.params
            .enable_variance_boost
            .then_some(self.params.variance_boost_strength)
    }

    /// The variance-boost octile.
    #[must_use]
    pub fn variance_octile_value(&self) -> u8 {
        self.params.variance_octile
    }

    /// The quantization-matrix levels, or `None` when off.
    #[must_use]
    pub fn quantization_matrices_value(&self) -> Option<(u8, u8)> {
        self.params
            .enable_qm
            .then_some((self.params.min_qm_level, self.params.max_qm_level))
    }

    /// The screen-content choice, or `None` when the preset decides.
    #[must_use]
    pub fn screen_content_value(&self) -> Option<bool> {
        self.params.force_screen_content_mode.map(|m| m != 0)
    }

    /// The AC bias.
    #[must_use]
    pub fn ac_bias_value(&self) -> f32 {
        self.params.ac_bias as f32
    }

    /// Replace the tuning fields of `params`, keeping its tile layout,
    /// transform-size cap and research-only chroma override.
    pub(crate) fn apply_to(self, params: &mut SvtParams) {
        let t = self.params;
        params.tune = t.tune;
        params.enable_variance_boost = t.enable_variance_boost;
        params.variance_boost_strength = t.variance_boost_strength;
        params.variance_octile = t.variance_octile;
        params.enable_qm = t.enable_qm;
        params.min_qm_level = t.min_qm_level;
        params.max_qm_level = t.max_qm_level;
        params.sharpness = t.sharpness;
        params.force_screen_content_mode = t.force_screen_content_mode;
        params.ac_bias = t.ac_bias;
        params.superres = t.superres;
        params.explicit = t.explicit;
    }

    /// The tuning fields of `params`.
    pub(crate) fn from_params(params: &SvtParams) -> Self {
        let mut tuning = Self::new();
        tuning.params.tune = params.tune;
        tuning.params.enable_variance_boost = params.enable_variance_boost;
        tuning.params.variance_boost_strength = params.variance_boost_strength;
        tuning.params.variance_octile = params.variance_octile;
        tuning.params.enable_qm = params.enable_qm;
        tuning.params.min_qm_level = params.min_qm_level;
        tuning.params.max_qm_level = params.max_qm_level;
        tuning.params.sharpness = params.sharpness;
        tuning.params.force_screen_content_mode = params.force_screen_content_mode;
        tuning.params.ac_bias = if params.ac_bias.is_finite() {
            params.ac_bias.clamp(0.0, 8.0)
        } else {
            0.0
        };
        tuning.params.explicit = params.explicit;
        tuning.params.superres = params.superres;
        tuning
    }
}

#[cfg(test)]
mod svt_tuning_tests {
    use super::{SvtParams, SvtTune, SvtTuning};

    #[test]
    fn new_is_the_untuned_seam_configuration() {
        let mut params = SvtParams::default();
        SvtTuning::new().apply_to(&mut params);
        assert_eq!(params, SvtParams::default());
        assert_eq!(
            SvtTuning::from_params(&SvtParams::default()),
            SvtTuning::new()
        );
    }

    #[test]
    fn setters_clamp_into_the_encoder_range() {
        let t = SvtTuning::new()
            .sharpness(100)
            .variance_boost(Some(9))
            .variance_octile(0)
            .quantization_matrices(Some((40, 3)))
            .ac_bias(f32::NAN);
        assert_eq!(t.sharpness_value(), 7);
        assert_eq!(t.variance_boost_value(), Some(4));
        assert_eq!(t.variance_octile_value(), 1);
        assert_eq!(t.quantization_matrices_value(), Some((3, 15)));
        assert_eq!(t.ac_bias_value(), 0.0);
        let mut params = SvtParams::default();
        t.apply_to(&mut params);
        assert_eq!(params, params.clamped(), "already inside the encoder range");
    }

    #[test]
    fn apply_keeps_non_tuning_fields() {
        let mut params = SvtParams {
            tile_cols_log2: 2,
            max_tx_size: 32,
            ..SvtParams::default()
        };
        SvtTuning::still_image()
            .screen_content(Some(false))
            .apply_to(&mut params);
        assert_eq!((params.tile_cols_log2, params.max_tx_size), (2, 32));
        assert_eq!(params.tune, 3);
        assert_eq!(params.force_screen_content_mode, Some(0));
        let back = SvtTuning::from_params(&params);
        assert_eq!(back.tune_value(), SvtTune::StillImage);
        assert_eq!(back.screen_content_value(), Some(false));
    }

    #[test]
    fn tune_codes_round_trip() {
        for tune in [
            SvtTune::VisualQuality,
            SvtTune::Psnr,
            SvtTune::Ssim,
            SvtTune::StillImage,
            SvtTune::MsSsim,
        ] {
            assert_eq!(SvtTuning::new().tune(tune).tune_value(), tune);
        }
    }
}
