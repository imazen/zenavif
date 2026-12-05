//! Lower shared encode requests to the AVIF settings used by the actual job.

use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::hash::{DefaultHasher, Hash, Hasher};

use zencodec::encode::{
    ConflictPolicy, ConflictResolution, CustomCodecParams, DecodeComplexity, DecodeComplexityError,
    DecodeComplexityOption, Effort, EffortError, EffortStep, EffortSupport, EncodeParams,
    EncodeParamsError, EncoderConfig as _, Fidelity, FidelityTargetError, LossyTarget,
    OperatingPoint, ResolutionAdjustment, ResolutionAxis, custom_params_eq,
};
use zencodec::estimate::{ContentClass, ImageCharacteristics};
use zencodec::{ImageFormat, UnsupportedOperation};

use super::encode_config::AvifEncoderConfig;
use crate::pixel::PixelFormatExt as _;
use crate::{
    Av1Backend, EncodeAlphaMode, EncodeBitDepth, EncodeChromaSubsampling, EncodeColorModel,
    EncodePixelRange, EncoderConfig, Error,
};

/// Native AVIF overrides for a shared [`EncodeParams`] request.
///
/// Unset fields inherit the encoder template. Speed is the zenavif wrapper
/// dial (1–10), while [`Effort::CodecSpecific`] uses the selected backend's
/// native dial. AVIF codes its auxiliary alpha as monochrome.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AvifCustomParams {
    speed: Option<u8>,
    backend: Option<Av1Backend>,
    bit_depth: Option<EncodeBitDepth>,
    chroma_subsampling: Option<EncodeChromaSubsampling>,
    color_model: Option<EncodeColorModel>,
    alpha_mode: Option<EncodeAlphaMode>,
    pixel_range: Option<EncodePixelRange>,
    threads: Option<usize>,
    #[cfg(feature = "encode-imazen")]
    still_image_tuning: Option<bool>,
    #[cfg(feature = "encode-imazen")]
    cdef: Option<bool>,
    #[cfg(feature = "encode-imazen")]
    loop_restoration: Option<bool>,
    // Freeze values that otherwise depend on calibration, snapping, and the
    // template. Float bits keep dynamic parameter equality reflexive.
    #[cfg(feature = "zenav1-svt")]
    svt_sharpness: Option<i8>,
    replay: Option<ReplayQuality>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReplayQuality {
    color: u32,
    reported_quality: u32,
    alpha: Option<u32>,
    lossless: bool,
}

macro_rules! native_field {
    ($field:ident, $setter:ident, $ty:ty, $doc:literal) => {
        #[doc = $doc]
        #[must_use]
        pub fn $setter(mut self, value: $ty) -> Self {
            self.$field = Some(value);
            self
        }

        #[doc = concat!("Return the explicit `", stringify!($field), "` override.")]
        #[must_use]
        pub const fn $field(&self) -> Option<$ty> {
            self.$field
        }
    };
}

impl AvifCustomParams {
    /// Create an empty AVIF override.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    native_field!(
        speed,
        with_speed,
        u8,
        "Pin the zenavif speed, from 1 (slow) to 10 (fast)."
    );
    native_field!(backend, with_backend, Av1Backend, "Select the AV1 backend.");
    native_field!(
        bit_depth,
        with_bit_depth,
        EncodeBitDepth,
        "Set the coded bit depth."
    );
    native_field!(
        chroma_subsampling,
        with_chroma_subsampling,
        EncodeChromaSubsampling,
        "Set the color stream's chroma subsampling."
    );
    native_field!(
        color_model,
        with_color_model,
        EncodeColorModel,
        "Set the coded color model."
    );
    native_field!(
        alpha_mode,
        with_alpha_mode,
        EncodeAlphaMode,
        "Set the representation of auxiliary alpha."
    );
    native_field!(
        pixel_range,
        with_pixel_range,
        EncodePixelRange,
        "Set the coded pixel range."
    );
    native_field!(
        threads,
        with_threads,
        usize,
        "Set the thread limit. Zero selects automatic threading."
    );
    #[cfg(feature = "encode-imazen")]
    native_field!(
        still_image_tuning,
        with_still_image_tuning,
        bool,
        "Select Zenravif's still-image tune."
    );
    #[cfg(feature = "encode-imazen")]
    native_field!(
        cdef,
        with_cdef,
        bool,
        "Pin Zenravif's constrained directional enhancement filter."
    );
    #[cfg(feature = "encode-imazen")]
    native_field!(
        loop_restoration,
        with_loop_restoration,
        bool,
        "Pin Zenravif's loop restoration filter."
    );
    #[cfg(feature = "zenav1-svt")]
    native_field!(
        svt_sharpness,
        with_svt_sharpness,
        i8,
        "Set SVT loop filter sharpness (0–7)."
    );
}

impl CustomCodecParams for AvifCustomParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::Avif
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        custom_params_eq(self, other)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct EncodeControls {
    pub(super) effort: Option<Effort>,
    pub(super) decode: Option<DecodeComplexity>,
}

impl EncodeControls {
    pub(super) fn apply(
        self,
        config: &mut EncoderConfig,
        pixels: u64,
        has_alpha: bool,
    ) -> crate::Result<()> {
        if let Some(effort) = self.effort {
            config.speed = effort_speed(config, effort, Some(pixels)).map_err(|_| {
                whereat::at!(Error::UnsupportedOperation(UnsupportedOperation::Effort))
            })?;
        }
        let Some(tier) = self.decode else {
            return Ok(());
        };
        let decode_error = || {
            whereat::at!(Error::UnsupportedOperation(
                UnsupportedOperation::DecodeComplexity
            ))
        };
        if !decode_options(config, false)
            .iter()
            .any(|o| o.matches(tier))
        {
            return Err(decode_error());
        }
        if !restricted(tier) {
            return Ok(());
        }
        if config.gain_map.is_some()
            || (config.backend == Av1Backend::Zenravif && has_alpha && !config.lossless_effective())
        {
            return Err(decode_error());
        }
        let (cdef, restoration) = filter_defaults(config);
        match config.backend {
            #[cfg(feature = "encode-imazen")]
            Av1Backend::Zenravif => {
                if restoration {
                    config.override_lrf = Some(false);
                }
                if cdef && tier == DecodeComplexity::Fastest {
                    config.override_cdef = Some(false);
                }
            }
            #[cfg(feature = "zenav1-aom-encode")]
            Av1Backend::Zenav1Aom => {
                if restoration {
                    config.aom_disable_restoration = Some(true);
                }
            }
            _ => {
                let _ = (cdef, restoration);
            }
        }
        Ok(())
    }
}

const WRAPPER_SPEED: [i32; 2] = [10, 1];

fn backend_enabled(backend: Av1Backend) -> bool {
    backend == Av1Backend::Zenravif
        || (cfg!(feature = "zenav1-aom-encode") && backend == Av1Backend::Zenav1Aom)
        || (cfg!(feature = "zenav1-svt") && backend == Av1Backend::Zenav1Svt)
}

fn speed_range(config: &EncoderConfig) -> [i32; 2] {
    if config.backend == Av1Backend::Zenravif
        && config.lossless_effective()
        && let Some((slow, fast)) = crate::encode_plan::LOSSLESS_REGISTRY_SPEED_BAND
    {
        return [i32::from(fast), i32::from(slow)];
    }
    WRAPPER_SPEED
}

fn native_speed(config: &EncoderConfig, speed: u8) -> i32 {
    match config.backend {
        #[cfg(feature = "zenav1-aom-encode")]
        Av1Backend::Zenav1Aom => crate::encoder_aom::speed_to_cpu_used(speed),
        #[cfg(feature = "zenav1-svt")]
        Av1Backend::Zenav1Svt => config.svt_route_preset.map_or_else(
            || i32::from(crate::encoder_svt_rs::speed_to_svt_preset(speed)),
            |p| i32::from(p.value()),
        ),
        _ => i32::from(speed),
    }
}

pub(super) fn effort_speed(
    config: &EncoderConfig,
    request: Effort,
    pixels: Option<u64>,
) -> Result<u8, EffortError> {
    request.validate()?;
    if !backend_enabled(config.backend) {
        return Err(EffortError::Unsupported);
    }
    let [fast, slow] = speed_range(config);
    match request {
        Effort::Fixed(level) | Effort::Adaptive(level) if level <= 1.0 => {
            let level = match (request, pixels) {
                (Effort::Adaptive(base), Some(pixels)) => {
                    Effort::adaptive_level_for_pixels(base, pixels)
                }
                _ => level,
            };
            Ok(Effort::map_level_to_range(level, [fast, slow]) as u8)
        }
        Effort::CodecSpecific(native) => (slow as u8..=fast as u8)
            .find(|&speed| native_speed(config, speed) == native)
            .ok_or(EffortError::Unsupported),
        _ => Err(EffortError::Unsupported),
    }
}

pub(super) fn effort_options(config: &EncoderConfig) -> EffortSupport {
    if !backend_enabled(config.backend) {
        return EffortSupport::unsupported();
    }
    let range @ [fast, slow] = speed_range(config);
    let mut steps = Vec::new();
    for speed in (slow as u8..=fast as u8).rev() {
        let native = native_speed(config, speed);
        if steps
            .last()
            .is_some_and(|step: &EffortStep| step.native_effort() == Some(native))
        {
            continue;
        }
        let level = Effort::normalize_from_range(i32::from(speed), range);
        let label = match speed {
            1 => "Slowest",
            2..=3 => "Slow",
            4..=6 => "Medium",
            7..=9 => "Fast",
            _ => "Fastest",
        };
        steps.push(EffortStep::new(Effort::fixed(level), label).with_native_effort(native));
    }
    EffortSupport::new(steps)
        .with_max_fixed(Some(1.0))
        .with_adaptive(true)
        .with_native_range([
            native_speed(config, fast as u8),
            native_speed(config, slow as u8),
        ])
}

fn restricted(tier: DecodeComplexity) -> bool {
    matches!(tier, DecodeComplexity::Fastest | DecodeComplexity::Fast)
}

fn filter_defaults(config: &EncoderConfig) -> (bool, bool) {
    match config.backend {
        #[cfg(feature = "encode-imazen")]
        Av1Backend::Zenravif => {
            let speed = config.speed_effective();
            let low_quality = crate::encode_plan::quality_to_quantizer(config.quality) > 150;
            (
                config.override_cdef.unwrap_or(low_quality || speed >= 9),
                config.override_lrf.unwrap_or(low_quality && speed <= 8),
            )
        }
        #[cfg(feature = "zenav1-aom-encode")]
        Av1Backend::Zenav1Aom => (
            false,
            config.speed <= 5 && !config.aom_disable_restoration.unwrap_or(false),
        ),
        _ => (false, false),
    }
}

pub(super) fn decode_options(
    config: &EncoderConfig,
    adaptive: bool,
) -> Cow<'static, [DecodeComplexityOption]> {
    use DecodeComplexity::{Fast, Fastest};
    const DEFAULT: DecodeComplexityOption =
        DecodeComplexityOption::default_combined("AV1 preset filters");
    // Single-threaded planar decode of three opaque 8-bit 4:2:0 photographs
    // at shared quality 40. Libavif/dav1d 1.5.3 vs libjpeg-turbo SOF0,
    // median of per-image CPU-time ratios. These are discovery estimates.
    const RAVIF_DEFAULT: DecodeComplexityOption = DEFAULT.with_decode_cost(3.4);
    const RAVIF_FAST: DecodeComplexityOption =
        DecodeComplexityOption::new(Fast, "AV1 without loop restoration")
            .with_native_level(1)
            .with_decode_cost(3.3);
    const RAVIF_FASTEST: DecodeComplexityOption =
        DecodeComplexityOption::new(Fastest, "AV1 without CDEF or loop restoration")
            .with_native_level(2)
            .with_decode_cost(2.7);
    const AOM_DEFAULT: DecodeComplexityOption = DEFAULT.with_decode_cost(3.8);
    const AOM_FAST: DecodeComplexityOption =
        DecodeComplexityOption::new(Fastest, "AV1 without loop restoration")
            .with_native_level(1)
            .with_alias(Fast)
            .with_decode_cost(3.5);
    const SVT_DEFAULT: DecodeComplexityOption = DEFAULT.with_decode_cost(3.4);
    let (cdef, restoration) = filter_defaults(config);
    if !backend_enabled(config.backend) {
        return Cow::Borrowed(&[]);
    }
    if config.gain_map.is_some() {
        return Cow::Borrowed(&[DEFAULT]);
    }
    match config.backend {
        #[cfg(feature = "encode-imazen")]
        Av1Backend::Zenravif => {
            if config.lossless_effective() {
                Cow::Owned(vec![DEFAULT.with_alias(Fast).with_alias(Fastest)])
            } else if !(adaptive || cdef || restoration) {
                Cow::Owned(vec![
                    DEFAULT
                        .with_decode_cost(2.7)
                        .with_alias(Fast)
                        .with_alias(Fastest),
                ])
            } else if !adaptive && !cdef {
                Cow::Owned(vec![RAVIF_FASTEST.with_alias(Fast), RAVIF_DEFAULT])
            } else if !adaptive && !restoration {
                Cow::Owned(vec![
                    RAVIF_FASTEST,
                    RAVIF_DEFAULT.with_decode_cost(3.3).with_alias(Fast),
                ])
            } else {
                Cow::Borrowed(&[RAVIF_FASTEST, RAVIF_FAST, RAVIF_DEFAULT])
            }
        }
        #[cfg(feature = "zenav1-aom-encode")]
        Av1Backend::Zenav1Aom => {
            if adaptive || restoration {
                Cow::Borrowed(&[AOM_FAST, AOM_DEFAULT])
            } else {
                Cow::Owned(vec![
                    DEFAULT
                        .with_decode_cost(3.5)
                        .with_alias(Fast)
                        .with_alias(Fastest),
                ])
            }
        }
        Av1Backend::Zenav1Svt => Cow::Borrowed(&[SVT_DEFAULT]),
        _ => {
            let _ = (
                adaptive,
                cdef,
                restoration,
                RAVIF_DEFAULT,
                RAVIF_FAST,
                RAVIF_FASTEST,
                AOM_DEFAULT,
                AOM_FAST,
            );
            Cow::Borrowed(&[RAVIF_DEFAULT])
        }
    }
}

fn resembles_calibration_photo(image: &ImageCharacteristics) -> bool {
    if let Some(class) = image.content_class() {
        return class == ContentClass::Photo;
    }
    #[cfg(feature = "auto-tune")]
    {
        // Keep external analysis in its existing shared allocation. A
        // versioned classifier can rule out the small photographic sample;
        // it cannot steer or alter the caller's requested encode settings.
        const FEATURE: &str = "screen_content_likelihood";
        if let Some(offer) = image.analysis_arc::<zenanalyze_api::OwnedOffer>()
            && let Some(cell) = offer.get(FEATURE)
            && let Some(version) = zenanalyze::versioning::feature_version_hash_by_name(FEATURE)
            && cell.version_hash() == zenanalyze_api::NamedFeature::fold_hash(version)
        {
            return !(0.8..=1.0).contains(&cell.float());
        }
    }
    true
}

fn custom_wins(
    policy: ConflictPolicy,
    adjustments: &mut Vec<ResolutionAdjustment>,
    axis: ResolutionAxis,
    field: &'static str,
    detail: &'static str,
) -> Result<bool, EncodeParamsError> {
    let (winner, adjustment) = policy.resolve_conflict(axis, field, detail)?;
    adjustments.push(adjustment);
    Ok(winner == ConflictResolution::UseCustom)
}

pub(super) fn available_fidelity(config: &EncoderConfig) -> bool {
    cfg!(feature = "encode-imazen")
        && (config.backend == Av1Backend::Zenravif
            || (cfg!(feature = "zenav1-aom-encode") && config.backend == Av1Backend::Zenav1Aom))
}

impl AvifEncoderConfig {
    pub(super) fn apply_params(
        mut self,
        params: &EncodeParams,
    ) -> Result<(Self, Vec<ResolutionAdjustment>), EncodeParamsError> {
        let policy = params.conflict_policy();
        let (custom, foreign) = policy.extract_custom::<AvifCustomParams>(params)?;
        let mut adjustments: Vec<_> = foreign.into_iter().collect();
        let custom = custom.cloned().unwrap_or_default();
        let inner = &mut self.inner;
        inner.backend = custom.backend.unwrap_or(inner.backend);
        if !backend_enabled(inner.backend) {
            return Err(EncodeParamsError::UnsupportedKnob {
                axis: ResolutionAxis::Custom,
                detail: "the selected AV1 backend is unavailable in this build",
            });
        }
        inner.bit_depth = custom.bit_depth.unwrap_or(inner.bit_depth);
        inner.chroma_subsampling = custom
            .chroma_subsampling
            .unwrap_or(inner.chroma_subsampling);
        inner.color_model = custom.color_model.unwrap_or(inner.color_model);
        inner.alpha_color_mode = custom.alpha_mode.unwrap_or(inner.alpha_color_mode);
        inner.pixel_range = custom.pixel_range.or(inner.pixel_range);
        if let Some(mut threads) = custom.threads {
            if threads > 256 {
                if policy != ConflictPolicy::SnapToSupported {
                    return Err(EncodeParamsError::InvalidValue {
                        axis: ResolutionAxis::Custom,
                        detail: "AVIF thread limits must be in 0..=256",
                    });
                }
                threads = 256;
                adjustments.push(ResolutionAdjustment::Clamped {
                    axis: ResolutionAxis::Custom,
                    detail: "AVIF thread limit clamped to 256",
                });
            }
            inner.threads = (threads != 0).then_some(threads);
        }
        #[cfg(feature = "zenav1-svt")]
        if let Some(sharpness) = custom.svt_sharpness {
            if inner.backend != Av1Backend::Zenav1Svt {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::Custom,
                    detail: "SVT sharpness requires the SVT encoder",
                });
            }
            if !(0..=7).contains(&sharpness) {
                return Err(EncodeParamsError::InvalidValue {
                    axis: ResolutionAxis::Custom,
                    detail: "SVT sharpness must be in 0..=7",
                });
            }
            inner.svt.sharpness = sharpness;
        }
        #[cfg(feature = "encode-imazen")]
        {
            inner.tune_still_image = custom.still_image_tuning.unwrap_or(inner.tune_still_image);
            inner.override_cdef = custom.cdef.or(inner.override_cdef);
            inner.override_lrf = custom.loop_restoration.or(inner.override_lrf);
            if inner.backend != Av1Backend::Zenravif
                && (custom.still_image_tuning.is_some()
                    || custom.cdef.is_some()
                    || custom.loop_restoration.is_some())
            {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::Custom,
                    detail: "still-image tune and filter overrides require Zenravif",
                });
            }
        }

        self = self.apply_fidelity(params, custom.replay.as_ref(), &mut adjustments)?;
        self.apply_effort(params, custom.speed, &mut adjustments)?;
        self.apply_decode(params, &mut adjustments)?;
        self.apply_alpha(params, custom.replay.as_ref(), &mut adjustments)?;
        if params.prefer_streaming().is_some() {
            adjustments.push(ResolutionAdjustment::IgnoredUnsupported {
                axis: ResolutionAxis::Streaming,
                detail: "AVIF does not switch encode paths based on a streaming preference",
            });
        }
        Ok((self, adjustments))
    }

    fn apply_fidelity(
        mut self,
        params: &EncodeParams,
        replay: Option<&ReplayQuality>,
        adjustments: &mut Vec<ResolutionAdjustment>,
    ) -> Result<Self, EncodeParamsError> {
        let policy = params.conflict_policy();
        if let Some(frozen) = replay {
            let reported = if frozen.lossless {
                Fidelity::Lossless
            } else {
                Fidelity::codec_quality(f32::from_bits(frozen.reported_quality))
            };
            if params.fidelity().is_none_or(|request| request == reported)
                || custom_wins(
                    policy,
                    adjustments,
                    ResolutionAxis::Fidelity,
                    "quality",
                    "shared fidelity differs from the replayed AVIF quality",
                )?
            {
                self.inner.quality = f32::from_bits(frozen.color);
                self.inner.lossless = frozen.lossless;
                self.lossless = frozen.lossless;
                self.trait_quality =
                    (!frozen.lossless).then_some(f32::from_bits(frozen.reported_quality));
                return Ok(self);
            }
        }
        let Some(fidelity) = params.fidelity() else {
            return Ok(self);
        };
        if self.quality_pinned
            && custom_wins(
                policy,
                adjustments,
                ResolutionAxis::Fidelity,
                "quality",
                "shared fidelity would replace the template's native AVIF quality",
            )?
        {
            return Ok(self);
        }
        match fidelity {
            Fidelity::Lossless if available_fidelity(&self.inner) => {
                Ok(self.with_lossless_mode(true))
            }
            Fidelity::Lossy(LossyTarget::CodecSpecificQuality(quality))
                if (0.0..=100.0).contains(&quality) =>
            {
                Ok(self.with_fidelity(fidelity))
            }
            _ if policy == ConflictPolicy::SnapToSupported => {
                // Keep the shared validator's typed non-finite rejection.
                if matches!(
                    self.check_fidelity_target(fidelity),
                    Err(FidelityTargetError::NonFinite)
                ) {
                    return Err(FidelityTargetError::NonFinite.into());
                }
                let configured = self.with_fidelity(fidelity);
                if configured.resolved_target_fidelity().is_none() {
                    return Err(FidelityTargetError::Unreported.into());
                }
                adjustments.push(ResolutionAdjustment::Snapped {
                    axis: ResolutionAxis::Fidelity,
                    detail: "AVIF substituted its calibrated quality dial",
                });
                Ok(configured)
            }
            _ => Ok(self.try_with_fidelity(fidelity)?),
        }
    }

    fn apply_effort(
        &mut self,
        params: &EncodeParams,
        custom_speed: Option<u8>,
        adjustments: &mut Vec<ResolutionAdjustment>,
    ) -> Result<(), EncodeParamsError> {
        let policy = params.conflict_policy();
        let legacy_speed = params
            .generic_effort()
            .map(|level| (10 - level.clamp(0, 10)).max(1) as u8);
        let pinned_speed = custom_speed.or_else(|| {
            (self.speed_pinned
                || (self.controls.effort.is_none()
                    && self.inner.speed != EncoderConfig::default().speed))
                .then_some(self.inner.speed)
        });
        if let Some(mut speed) = pinned_speed {
            if !(1..=10).contains(&speed) {
                if policy != ConflictPolicy::SnapToSupported {
                    return Err(EncodeParamsError::InvalidValue {
                        axis: ResolutionAxis::Custom,
                        detail: "AVIF wrapper speed must be in 1..=10",
                    });
                }
                speed = speed.clamp(1, 10);
                adjustments.push(ResolutionAdjustment::Clamped {
                    axis: ResolutionAxis::Effort,
                    detail: "AVIF wrapper speed clamped to 1..=10",
                });
            }
            self.inner.speed = speed;
            self.speed_pinned = true;
            if custom_speed.is_some() {
                self.controls.effort = None;
            }
        }
        let requested_effort = params.effort();
        let effort = if let Some(request) = requested_effort {
            match effort_speed(&self.inner, request, None) {
                Ok(_) => Some(request),
                Err(EffortError::Unsupported) if policy == ConflictPolicy::SnapToSupported => {
                    let snapped = match request {
                        Effort::Fixed(level) => Effort::Fixed(level.min(1.0)),
                        Effort::Adaptive(level) => Effort::Adaptive(level.min(1.0)),
                        Effort::CodecSpecific(native) => {
                            let options = effort_options(&self.inner);
                            let nearest = options
                                .steps()
                                .iter()
                                .filter_map(EffortStep::native_effort)
                                .min_by_key(|&candidate| candidate.abs_diff(native))
                                .ok_or(EffortError::Unsupported)?;
                            Effort::CodecSpecific(nearest)
                        }
                        _ => return Err(EffortError::Unsupported.into()),
                    };
                    adjustments.push(ResolutionAdjustment::Clamped {
                        axis: ResolutionAxis::Effort,
                        detail: "effort clamped to the selected AV1 backend's supported range",
                    });
                    Some(snapped)
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            let [fast, slow] = speed_range(&self.inner);
            legacy_speed.map(|speed| {
                Effort::CodecSpecific(native_speed(
                    &self.inner,
                    speed.clamp(slow as u8, fast as u8),
                ))
            })
        };
        if let Some(effort) = effort {
            let speed = effort_speed(&self.inner, effort, None)?;
            let differs = self.speed_pinned
                && (matches!(effort, Effort::Adaptive(_))
                    || native_speed(&self.inner, self.inner.speed_effective())
                        != native_speed(&self.inner, speed));
            if !differs
                || !custom_wins(
                    policy,
                    adjustments,
                    ResolutionAxis::Effort,
                    "speed",
                    "shared effort and the native AVIF speed select different presets",
                )?
            {
                self.controls.effort = Some(effort);
                self.speed_pinned = false;
            }
        }
        Ok(())
    }

    fn apply_decode(
        &mut self,
        params: &EncodeParams,
        adjustments: &mut Vec<ResolutionAdjustment>,
    ) -> Result<(), EncodeParamsError> {
        let policy = params.conflict_policy();
        if let Some(request) = params.decode_complexity().or(self.controls.decode) {
            let resolved = self
                .controls
                .effort
                .and_then(|effort| effort_speed(&self.inner, effort, None).ok());
            let mut decode_config = self.inner.clone();
            decode_config.speed = resolved.unwrap_or(decode_config.speed);
            let options = decode_options(
                &decode_config,
                matches!(self.controls.effort, Some(Effort::Adaptive(_))),
            );
            #[allow(unused_mut)] // Zenravif's optional native filters can also override the tier.
            let mut tier = request;
            if !options.iter().any(|o| o.matches(tier)) {
                if policy != ConflictPolicy::SnapToSupported {
                    return Err(DecodeComplexityError::Unsupported.into());
                }
                tier = tier
                    .snap_to_supported(&options)
                    .ok_or(DecodeComplexityError::Unsupported)?
                    .tier();
                adjustments.push(ResolutionAdjustment::Snapped {
                    axis: ResolutionAxis::DecodeComplexity,
                    detail: "decode complexity snapped to a profile implemented by the selected AV1 backend",
                });
            }
            #[cfg(feature = "encode-imazen")]
            if restricted(tier) && self.inner.backend == Av1Backend::Zenravif {
                if self.inner.override_lrf == Some(true) {
                    if custom_wins(
                        policy,
                        adjustments,
                        ResolutionAxis::DecodeComplexity,
                        "loop_restoration",
                        "the requested decode tier disables loop restoration",
                    )? {
                        tier = DecodeComplexity::Unconstrained;
                    } else {
                        self.inner.override_lrf = Some(false);
                    }
                }
                if tier == DecodeComplexity::Fastest && self.inner.override_cdef == Some(true) {
                    if custom_wins(
                        policy,
                        adjustments,
                        ResolutionAxis::DecodeComplexity,
                        "cdef",
                        "the fastest decode tier disables CDEF",
                    )? {
                        tier = DecodeComplexity::Fast;
                    } else {
                        self.inner.override_cdef = Some(false);
                    }
                }
            }
            self.controls.decode = Some(tier);
        }
        Ok(())
    }

    fn apply_alpha(
        &mut self,
        params: &EncodeParams,
        replay: Option<&ReplayQuality>,
        adjustments: &mut Vec<ResolutionAdjustment>,
    ) -> Result<(), EncodeParamsError> {
        let policy = params.conflict_policy();
        if let Some(frozen) = replay {
            self.inner.alpha_quality = frozen.alpha.map(f32::from_bits);
        }
        if let Some(mut alpha) = params.alpha_quality() {
            if !alpha.is_finite()
                || (!(0.0..=100.0).contains(&alpha) && policy != ConflictPolicy::SnapToSupported)
            {
                return Err(EncodeParamsError::InvalidValue {
                    axis: ResolutionAxis::AlphaQuality,
                    detail: "alpha quality must be finite and in 0..=100",
                });
            }
            if !(0.0..=100.0).contains(&alpha) {
                alpha = alpha.clamp(0.0, 100.0);
                adjustments.push(ResolutionAdjustment::Clamped {
                    axis: ResolutionAxis::AlphaQuality,
                    detail: "AVIF alpha quality clamped to 0..=100",
                });
            }
            if self.inner.lossless {
                if matches!(
                    policy,
                    ConflictPolicy::Strict | ConflictPolicy::PreferCustom
                ) {
                    return Err(EncodeParamsError::UnsupportedKnob {
                        axis: ResolutionAxis::AlphaQuality,
                        detail: "lossless AVIF fixes the alpha quantizer",
                    });
                }
                adjustments.push(ResolutionAdjustment::IgnoredUnsupported {
                    axis: ResolutionAxis::AlphaQuality,
                    detail: "lossless AVIF fixes the alpha quantizer",
                });
            } else if self.inner.alpha_quality.is_none_or(|q| q == alpha)
                || !custom_wins(
                    policy,
                    adjustments,
                    ResolutionAxis::AlphaQuality,
                    "alpha_quality",
                    "shared alpha quality differs from the native template",
                )?
            {
                self.inner.alpha_quality = Some(alpha);
            }
        }
        Ok(())
    }

    pub(super) fn resolve_point(
        &self,
        image: &ImageCharacteristics,
        requested: Option<&EncodeParams>,
        mut adjustments: Vec<ResolutionAdjustment>,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        let mut config = self.inner.clone();
        let pixels = image
            .pixels()
            .saturating_mul(u64::from(image.frame_count()));
        let format = image.pixel_format();
        let layout = format.layout();
        let has_alpha = layout.order().has_alpha_slot();
        if !Self::supported_pixel_formats()
            .iter()
            .any(|supported| supported.layout() == layout)
        {
            return Err(EncodeParamsError::UnsupportedKnob {
                axis: ResolutionAxis::Custom,
                detail: "the AVIF encoder cannot read this pixel layout",
            });
        }
        let hdr = matches!(
            format.transfer(),
            zenpixels::Transfer::Pq | zenpixels::Transfer::Hlg(_)
        );
        let animated = image.frame_count() > 1;
        if !animated && hdr {
            if !matches!(config.bit_depth, EncodeBitDepth::Auto | EncodeBitDepth::Ten) {
                adjustments.push(ResolutionAdjustment::Snapped {
                    axis: ResolutionAxis::Custom,
                    detail: "the AVIF HDR input path codes at 10 bits",
                });
            }
            config.bit_depth = EncodeBitDepth::Ten;
        }
        if !animated && format.range() == zenpixels::SignalRange::Narrow {
            config.pixel_range = Some(EncodePixelRange::Limited);
        }
        let requested_tier = requested
            .and_then(EncodeParams::decode_complexity)
            .or(self.controls.decode);
        let tier = self.controls.decode.unwrap_or_default();
        if let Some(effort) = self.controls.effort {
            config.speed = effort_speed(&config, effort, Some(pixels))?;
        }
        let options = decode_options(&config, false);
        let option = options
            .iter()
            .find(|o| o.matches(tier))
            .ok_or(DecodeComplexityError::Unsupported)?;
        let effective_tier = option.tier();
        let mut replay = AvifCustomParams {
            speed: Some(config.speed_effective()),
            backend: Some(config.backend),
            bit_depth: Some(config.bit_depth),
            chroma_subsampling: Some(config.chroma_subsampling),
            color_model: Some(config.color_model),
            alpha_mode: Some(config.alpha_color_mode),
            pixel_range: config.pixel_range,
            threads: Some(config.threads.unwrap_or(0)),
            #[cfg(feature = "encode-imazen")]
            still_image_tuning: (config.backend == Av1Backend::Zenravif)
                .then_some(config.tune_still_image),
            #[cfg(feature = "encode-imazen")]
            cdef: config.override_cdef,
            #[cfg(feature = "encode-imazen")]
            loop_restoration: config.override_lrf,
            #[cfg(feature = "zenav1-svt")]
            svt_sharpness: (config.backend == Av1Backend::Zenav1Svt)
                .then_some(config.svt.sharpness),
            replay: Some(ReplayQuality {
                color: config.quality.to_bits(),
                reported_quality: self.trait_quality.unwrap_or(config.quality).to_bits(),
                alpha: config.alpha_quality.map(f32::to_bits),
                lossless: config.lossless,
            }),
        };
        let speed = config.speed_effective();
        let native = native_speed(&config, speed);
        let effective_effort = Effort::codec_specific(native);
        let requested_effort = requested
            .and_then(EncodeParams::effort)
            .or(self.controls.effort);
        if let Some(Effort::Fixed(level)) = self.controls.effort
            && level != Effort::normalize_from_range(i32::from(speed), speed_range(&config))
        {
            adjustments.push(ResolutionAdjustment::Snapped {
                axis: ResolutionAxis::Effort,
                detail: "normalized effort rounded to a discrete AV1 preset",
            });
        }
        self.controls
            .apply(&mut config, pixels, has_alpha)
            .map_err(|error| {
                if restricted(tier) {
                    EncodeParamsError::DecodeComplexity(DecodeComplexityError::Unsupported)
                } else {
                    EncodeParamsError::Codec(Box::new(error))
                }
            })?;
        let deep = layout.sample() == zenpixels::SampleType::U16
            || (layout.sample() == zenpixels::SampleType::F32 && hdr);
        if !animated {
            let input = if layout == zenpixels::SampleLayout::GRAY8 {
                crate::backend_router::StillInput::Gray8 {
                    width: image.width(),
                    height: image.height(),
                }
            } else {
                crate::PlanInput {
                    width: image.width(),
                    height: image.height(),
                    input_is_16bit: deep,
                    input_has_alpha: has_alpha,
                }
                .into()
            };
            config
                .validate_still_input(input)
                .map_err(|error| EncodeParamsError::Codec(Box::new(error)))?;
        } else if config.backend == Av1Backend::Zenav1Aom
            || format.range() != zenpixels::SignalRange::Full
            || format.color().alpha() == zenpixels::AlphaMode::Premultiplied
            || !matches!(
                layout,
                zenpixels::SampleLayout::RGB8
                    | zenpixels::SampleLayout::RGBA8
                    | zenpixels::SampleLayout::RGB16
                    | zenpixels::SampleLayout::RGBA16
            )
        {
            return Err(EncodeParamsError::UnsupportedKnob {
                axis: ResolutionAxis::Custom,
                detail: "the AVIF animation encoder cannot use this backend or input format",
            });
        }
        let coded_depth = config.coded_bit_depth_bits(deep);
        config.bit_depth = match coded_depth {
            8 => EncodeBitDepth::Eight,
            10 => EncodeBitDepth::Ten,
            12 => EncodeBitDepth::Twelve,
            _ => config.bit_depth,
        };
        replay.bit_depth = Some(config.bit_depth);
        if config.backend == Av1Backend::Zenav1Svt {
            // Wrapper speeds 7 through 10 select the same SVT preset.
            config.speed = effort_speed(&config, effective_effort, None).unwrap_or(speed);
        } else {
            config.speed = speed;
        }
        if !has_alpha || config.lossless {
            config.alpha_quality = None;
        } else {
            config.alpha_quality = Some(crate::encoder::effective_alpha_quality(&config));
        }
        let mut point = OperatingPoint::new(effective_tier)
            .with_effective_effort(effective_effort)
            .with_effective_native_effort(native)
            .with_resolved_fingerprint(fingerprint(&config, image))
            .with_resolved_custom(replay)
            .with_adjustments(adjustments);
        if let Some(request) = requested_tier {
            point = point.with_requested_decode_complexity(request);
        }
        if let Some(request) = requested_effort {
            point = point.with_requested_effort(request);
        }
        if let Some(request) = requested.and_then(EncodeParams::fidelity) {
            point = point.with_requested_fidelity(request);
        }
        let resolved = if self.inner.lossless && available_fidelity(&self.inner) {
            Fidelity::Lossless
        } else {
            Fidelity::codec_quality(self.trait_quality.unwrap_or(self.inner.quality))
        };
        point = point.with_effective_fidelity(resolved);
        if let Some(level) = option.native_level() {
            point = point.with_effective_decode_level(level);
        }
        let estimates_apply = coded_depth == 8
            && config.chroma_subsampling == EncodeChromaSubsampling::Yuv420
            && !config.lossless
            && !has_alpha
            && layout != zenpixels::SampleLayout::GRAY8
            && image.frame_count() == 1
            && resembles_calibration_photo(image);
        if estimates_apply && let Some(cost) = option.decode_cost() {
            point = point.with_decode_cost(cost);
        }
        if effective_tier == DecodeComplexity::Unconstrained {
            point = point.with_relative_file_size(1.0);
        } else if estimates_apply {
            // Median AVIF byte ratios in the same small photographic sample.
            let size = match (config.backend, effective_tier) {
                (Av1Backend::Zenravif, DecodeComplexity::Fast) => 0.998,
                (Av1Backend::Zenravif, DecodeComplexity::Fastest) => 0.997,
                _ => 1.0,
            };
            point = point.with_relative_file_size(size);
        }
        Ok(point)
    }
}

fn fingerprint(config: &EncoderConfig, image: &ImageCharacteristics) -> u64 {
    struct HashWriter(DefaultHasher);
    impl fmt::Write for HashWriter {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0.write(s.as_bytes());
            Ok(())
        }
    }

    // Operating-point identities are local to this build. The derived
    // native config representation includes the metadata, private backend
    // controls and expert knobs that a template can carry.
    let mut config = config.clone();
    if !config.lossless {
        let quantize = match config.backend {
            #[cfg(feature = "zenav1-aom-encode")]
            Av1Backend::Zenav1Aom => |q| crate::encoder_aom::quality_to_cq_level(q) as u8,
            #[cfg(feature = "zenav1-svt")]
            Av1Backend::Zenav1Svt => crate::encoder_svt_rs::quality_to_qp_gated,
            _ => crate::encode_plan::quality_to_quantizer,
        };
        config.quality = f32::from(quantize(config.quality));
        config.alpha_quality = config.alpha_quality.map(|q| f32::from(quantize(q)));
    }
    let mut hash = HashWriter(DefaultHasher::new());
    "zenavif operating point v1".hash(&mut hash.0);
    image.width().hash(&mut hash.0);
    image.height().hash(&mut hash.0);
    image.frame_count().hash(&mut hash.0);
    let _ = write!(hash, "{:?}\n{config:?}", image.pixel_format());
    hash.0.finish()
}
