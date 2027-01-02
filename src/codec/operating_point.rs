//! Lower shared encode requests to the AVIF settings used by the actual job.

use std::borrow::Cow;

use zencodec::encode::{
    ConflictPolicy, ConflictResolution, CustomCodecParams, DecodeComplexity, DecodeComplexityError,
    DecodeComplexityOption, Effort, EffortError, EffortStep, EffortSupport, EncodeParams,
    EncodeParamsError, EncoderConfig as _, Fidelity, FidelityTargetError, LossyTarget,
    OperatingPoint, ResolutionAdjustment, ResolutionAxis, custom_params_eq,
};
use zencodec::estimate::{ContentClass, ImageCharacteristics};
use zencodec::{ImageFormat, UnsupportedOperation};

use super::encode_config::AvifEncoderConfig;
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
    #[cfg(feature = "encode-imazen")]
    palette: Option<crate::palette_gate::PalettePreference>,
    #[cfg(feature = "encode-imazen")]
    fast_tier_budgets: Option<crate::fast_heads::FastTierBudgets>,
    // Freeze values that otherwise depend on calibration, snapping, and the
    // template. Float bits keep dynamic parameter equality reflexive.
    #[cfg(feature = "encode-svt-only")]
    svt_sharpness: Option<i8>,
    #[cfg(feature = "encode-svt-only")]
    svt_tune: Option<crate::SvtTune>,
    #[cfg(feature = "encode-svt-only")]
    svt_tuning: Option<crate::SvtTuning>,
    #[cfg(feature = "zenav1-aom-encode")]
    aom_tuning: Option<crate::AomStillTuning>,
    #[cfg(feature = "zenav1-aom-encode")]
    aom_film_grain: Option<Option<Box<crate::AomFilmGrainTable>>>,
    replay: Option<ReplayQuality>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReplayQuality {
    color: u32,
    reported_quality: u32,
    alpha: Option<u32>,
    lossless: bool,
    #[cfg(feature = "encode-svt-only")]
    svt_preset: Option<i8>,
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

    #[cfg(feature = "zenav1-aom-encode")]
    native_field!(
        aom_tuning,
        with_aom_tuning,
        crate::AomStillTuning,
        "Set the AOM still-item coding controls."
    );

    /// Supply or clear the AV1 film-grain table on the AOM primary item.
    #[cfg(feature = "zenav1-aom-encode")]
    pub fn with_aom_film_grain(mut self, table: Option<crate::AomFilmGrainTable>) -> Self {
        self.aom_film_grain = Some(table.filter(|table| table.apply_grain).map(Box::new));
        self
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
    #[cfg(feature = "encode-imazen")]
    native_field!(
        palette,
        with_palette,
        crate::palette_gate::PalettePreference,
        "Choose the Zenravif screen-content palette mode."
    );
    #[cfg(feature = "encode-imazen")]
    native_field!(
        fast_tier_budgets,
        with_fast_tier_budgets,
        crate::fast_heads::FastTierBudgets,
        "Set Zenravif's primary lossy still search budgets."
    );
    #[cfg(feature = "encode-svt-only")]
    native_field!(
        svt_sharpness,
        with_svt_sharpness,
        i8,
        "Set SVT loop filter sharpness (-7–7)."
    );
    #[cfg(feature = "encode-svt-only")]
    native_field!(
        svt_tune,
        with_svt_tune,
        crate::SvtTune,
        "Select the SVT rate-distortion target."
    );
    #[cfg(feature = "encode-svt-only")]
    native_field!(
        svt_tuning,
        with_svt_tuning,
        crate::SvtTuning,
        "Replace the whole SVT tuning (see [`crate::SvtTuning`]). Applied before \
         [`Self::with_svt_sharpness`] and [`Self::with_svt_tune`], which refine it. \
         Resolved operating points record the full tuning so replay reproduces it."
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
        width: u32,
        height: u32,
        pixels: u64,
        has_alpha: bool,
    ) -> crate::Result<()> {
        if let Some(effort) = self.effort {
            apply_effort_to(config, effort, Some(pixels)).map_err(|_| {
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
        let dims = Some((width, height));
        if !decode_options_for_dims(config, false, dims, has_alpha)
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
        let filters = backend_filters(config, dims, has_alpha);
        match config.backend {
            #[cfg(feature = "encode-imazen")]
            Av1Backend::Zenravif => {
                if filters.restoration {
                    config.override_lrf = Some(false);
                }
                if filters.cdef && tier == DecodeComplexity::Fastest {
                    config.override_cdef = Some(false);
                }
            }
            #[cfg(feature = "zenav1-aom-encode")]
            Av1Backend::Zenav1Aom => {
                if filters.restoration {
                    config.aom_disable_restoration = Some(true);
                }
                if filters.cdef && tier == DecodeComplexity::Fastest {
                    config.aom_disable_cdef = true;
                }
            }
            #[cfg(feature = "encode-svt-only")]
            Av1Backend::Zenav1Svt => {
                if !config.lossless_effective() {
                    config.svt_fast_decode = match tier {
                        DecodeComplexity::Fast if filters.fast_differs => {
                            svtav1::avif::FastDecode::Fast
                        }
                        DecodeComplexity::Fastest if filters.fastest_differs => {
                            svtav1::avif::FastDecode::Fastest
                        }
                        _ => config.svt_fast_decode,
                    };
                }
            }
            _ => {
                let _ = filters;
            }
        }
        Ok(())
    }
}

const WRAPPER_SPEED: [i32; 2] = [10, 1];

fn backend_enabled(backend: Av1Backend) -> bool {
    (cfg!(feature = "encode-ravif") && backend == Av1Backend::Zenravif)
        || (cfg!(feature = "zenav1-aom-encode") && backend == Av1Backend::Zenav1Aom)
        || (cfg!(feature = "encode-svt-only") && backend == Av1Backend::Zenav1Svt)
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
        #[cfg(feature = "encode-svt-only")]
        Av1Backend::Zenav1Svt => config.svt_route_preset.map_or_else(
            || i32::from(crate::encoder_svt_rs::speed_to_svt_preset(speed)),
            |p| i32::from(p.value()),
        ),
        _ => i32::from(speed),
    }
}

#[cfg(feature = "encode-svt-only")]
fn svt_native_range(config: &EncoderConfig) -> [i32; 2] {
    use svtav1::avif::{EncodingPolicy, SvtReference};
    let slow = match config.svt_route_policy {
        Some(EncodingPolicy::SvtParity(SvtReference::Mainline431)) => -1,
        _ => -3,
    };
    [9, slow]
}

/// Resolve the signed native preset and its nearest wrapper speed for alpha.
#[cfg(feature = "encode-svt-only")]
fn svt_native_effort(
    config: &EncoderConfig,
    native: i32,
) -> Option<(u8, svtav1::avif::NativePreset)> {
    if config.backend == Av1Backend::Zenav1Svt {
        let [fast, slow] = svt_native_range(config);
        if !(slow..=fast).contains(&native) {
            return None;
        }
        let preset = svtav1::avif::NativePreset::new(native as i8)?;
        let speed = (1u8..=10)
            .min_by_key(|&speed| {
                let mapped = i32::from(crate::encoder_svt_rs::speed_to_svt_preset(speed));
                ((mapped - native).abs(), speed)
            })
            .unwrap_or(1);
        return Some((speed, preset));
    }
    None
}

/// Apply the wrapper and native controls together. Replay can retain a
/// separate wrapper speed for an SVT auxiliary stream.
pub(crate) fn apply_effort_to(
    config: &mut EncoderConfig,
    request: Effort,
    pixels: Option<u64>,
) -> Result<(), EffortError> {
    let speed = effort_speed(config, request, pixels)?;
    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        config.svt_route_preset = match request {
            Effort::CodecSpecific(native) => svt_native_effort(config, native).map(|p| p.1),
            _ => None,
        };
    }
    config.speed = speed;
    Ok(())
}

/// The still input an adapter encode of this layout actually runs, matching
/// the dispatch in `AvifEncoder::encode_inner`.
pub(super) fn still_input_for(
    layout: zenpixels::SampleLayout,
    hdr: bool,
    width: u32,
    height: u32,
) -> crate::backend_router::StillInput {
    use crate::backend_router::StillInput;
    use zenpixels::SampleLayout as L;
    match layout {
        L::RGBA8 | L::BGRA8 => StillInput::Rgba8 { width, height },
        L::GRAY8 if cfg!(feature = "encode-mono") => StillInput::Gray8 { width, height },
        L::GRAY16 if cfg!(feature = "encode-mono") => StillInput::Gray16 { width, height },
        L::RGB16 => StillInput::Rgb16 { width, height },
        L::RGBA16 => StillInput::Rgba16 { width, height },
        L::RGBF32 if hdr => StillInput::Rgb16 { width, height },
        L::RGBAF32 if hdr => StillInput::Rgba16 { width, height },
        L::RGBAF32 => StillInput::Rgba8 { width, height },
        _ => StillInput::Rgb8 { width, height },
    }
}

/// Apply the source format defaults that can affect still backend admission.
pub(super) fn apply_still_format_defaults(
    config: &mut EncoderConfig,
    format: &zenpixels::PixelFormat,
) {
    if matches!(
        format.transfer(),
        Some(zenpixels::Transfer::Pq | zenpixels::Transfer::Hlg(_))
    ) {
        config.bit_depth = EncodeBitDepth::Ten;
    }
    if config.pixel_range.is_none() && format.range() == Some(zenpixels::SignalRange::Narrow) {
        config.pixel_range = Some(EncodePixelRange::Limited);
    }
}

/// Resolve an automatic backend for one image after probing any requested
/// effort, since effort/speed gates backend capabilities (such as SVT 10-bit
/// 4:4:4) without mutating the caller's config before resolution.
pub(super) fn resolve_backend_for_image_with_effort<'a>(
    config: &'a EncoderConfig,
    effort: Option<Effort>,
    image: &ImageCharacteristics,
) -> Cow<'a, EncoderConfig> {
    if !config.backend_is_automatic() {
        return Cow::Borrowed(config);
    }
    let pixels = image
        .pixels()
        .saturating_mul(u64::from(image.frame_count()));
    let mut probe = config.clone();
    if image.frame_count() <= 1 {
        apply_still_format_defaults(&mut probe, image.pixel_format());
    }
    if let Some(effort) = effort {
        let _ = apply_effort_to(&mut probe, effort, Some(pixels));
    }
    let resolved = resolve_backend_for_image(&probe, image);
    let mut out = config.clone();
    out.backend = resolved.backend;
    out.backend_explicit = true;
    if image.frame_count() <= 1 {
        let format = image.pixel_format();
        let hdr = matches!(
            format.transfer().unwrap_or(zenpixels::Transfer::Unknown),
            zenpixels::Transfer::Pq | zenpixels::Transfer::Hlg(_)
        );
        if still_input_for(format.layout(), hdr, image.width(), image.height()).is_monochrome() {
            out.chroma_subsampling = resolved.chroma_subsampling;
            out.color_model = resolved.color_model;
        }
    }
    Cow::Owned(out)
}

/// Resolve an automatic backend for one image, before anything depends on it.
pub(super) fn resolve_backend_for_image<'a>(
    config: &'a EncoderConfig,
    image: &ImageCharacteristics,
) -> Cow<'a, EncoderConfig> {
    if !config.backend_is_automatic() {
        return Cow::Borrowed(config);
    }
    let format = image.pixel_format();
    let layout = format.layout();
    let hdr = matches!(
        format.transfer().unwrap_or(zenpixels::Transfer::Unknown),
        zenpixels::Transfer::Pq | zenpixels::Transfer::Hlg(_)
    );
    if image.frame_count() > 1 {
        crate::backend_router::resolve_animation_backend(
            config,
            Some(crate::backend_router::AnimationShape {
                width: image.width(),
                height: image.height(),
                input_is_16bit: layout.sample() == zenpixels::SampleType::U16,
                input_has_alpha: layout.order().has_alpha_slot(),
            }),
        )
    } else {
        crate::backend_router::resolve_still_backend(
            config,
            still_input_for(layout, hdr, image.width(), image.height()),
        )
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
        Effort::CodecSpecific(native) => {
            #[cfg(feature = "encode-svt-only")]
            if config.backend == Av1Backend::Zenav1Svt {
                let (speed, preset) =
                    svt_native_effort(config, native).ok_or(EffortError::Unsupported)?;
                return Ok(if config.svt_route_preset == Some(preset) {
                    config.speed_effective()
                } else {
                    speed
                });
            }
            (slow as u8..=fast as u8)
                .find(|&speed| native_speed(config, speed) == native)
                .ok_or(EffortError::Unsupported)
        }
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
        // Derive the practical ladder independently of any preset already
        // stored on this template.
        #[cfg(feature = "encode-svt-only")]
        let native = if config.backend == Av1Backend::Zenav1Svt {
            i32::from(crate::encoder_svt_rs::speed_to_svt_preset(speed))
        } else {
            native_speed(config, speed)
        };
        #[cfg(not(feature = "encode-svt-only"))]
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
    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        let range @ [fast, slow] = svt_native_range(config);
        for native in (slow..=fast).rev() {
            if steps
                .iter()
                .all(|step| step.native_effort() != Some(native))
            {
                let label = if native < 0 {
                    "SVT research"
                } else {
                    "SVT native"
                };
                steps.push(
                    EffortStep::new(Effort::codec_specific(native), label)
                        .with_native_effort(native)
                        .with_archival(native < 0),
                );
            }
        }
        // Small list (<= 16 effort steps): insertion sort avoids instantiating
        // `core::slice::sort::unstable` for `EffortStep`.
        for i in 1..steps.len() {
            let mut j = i;
            while j > 0 && steps[j - 1].native_effort() < steps[j].native_effort() {
                steps.swap(j - 1, j);
                j -= 1;
            }
        }
        return EffortSupport::new(steps)
            .with_max_fixed(Some(1.0))
            .with_adaptive(true)
            .with_native_range(range);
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

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
struct BackendFilters {
    fast_differs: bool,
    fastest_differs: bool,
    cdef: bool,
    restoration: bool,
}

fn backend_filters(
    config: &EncoderConfig,
    dims: Option<(u32, u32)>,
    has_alpha: bool,
) -> BackendFilters {
    let _ = (dims, has_alpha);
    match config.backend {
        #[cfg(feature = "encode-imazen")]
        Av1Backend::Zenravif => {
            if config.lossless_effective() {
                return BackendFilters {
                    fast_differs: false,
                    fastest_differs: false,
                    cdef: false,
                    restoration: false,
                };
            }
            let (cdef_d, lrf_d) = crate::encode_plan::zenravif_filter_defaults(
                config.speed_effective(),
                crate::encode_plan::quality_to_quantizer(config.quality),
            );
            let cdef = config.override_cdef.unwrap_or(cdef_d);
            let restoration = config.override_lrf.unwrap_or(lrf_d);
            BackendFilters {
                fast_differs: restoration,
                fastest_differs: cdef || restoration,
                cdef,
                restoration,
            }
        }
        #[cfg(feature = "zenav1-aom-encode")]
        Av1Backend::Zenav1Aom => {
            let restoration = config.speed <= 5
                && !config.lossless_effective()
                && !config.aom_disable_restoration.unwrap_or(false)
                && (config.aom_tuning.superres.is_none() || has_alpha);
            let cdef = !config.lossless_effective()
                && !config.aom_disable_cdef
                && config.aom_tuning.tune != crate::AomTune::Psnr;
            BackendFilters {
                fast_differs: restoration,
                fastest_differs: cdef || restoration,
                cdef,
                restoration,
            }
        }
        #[cfg(feature = "encode-svt-only")]
        Av1Backend::Zenav1Svt => {
            if config.lossless_effective() {
                return BackendFilters {
                    fast_differs: false,
                    fastest_differs: false,
                    cdef: false,
                    restoration: false,
                };
            }
            let alpha_preset =
                crate::encoder_svt_rs::speed_to_svt_preset(config.speed_effective()) as i8;
            let preset = config
                .svt_route_preset
                .map(svtav1::avif::NativePreset::value)
                .unwrap_or(alpha_preset);
            // Upstream Ratchet clears both CDEF and loop restoration for FilmGrain (tune 6)
            // on the color plane, but the separate monochrome alpha plane stays at Mainline
            // defaults and keeps CDEF/restoration whenever `has_alpha` is true.
            let film_grain_clears_cdef_and_lr = config.svt.tune
                == svtav1::avif::SvtTune::FilmGrain.to_raw()
                && crate::encoder_svt_rs::effective_svt_reference(config, 8)
                    == svtav1::avif::SvtReference::Ratchet;
            let small_dims = dims.is_some_and(|(w, h)| w < 64 || h < 64);
            // Aligned luma area >= 0x4CE00 exceeds ResolutionRange::R360p, where
            // FastDecode::Fast changes CDEF search/recon controls in all-intra mode.
            // Align in u64 first so u32::MAX dimensions never overflow.
            let above_360p = dims.is_none_or(|(w, h)| {
                u64::from(w)
                    .next_multiple_of(8)
                    .saturating_mul(u64::from(h).next_multiple_of(8))
                    >= 0x4CE00
            });
            let color_active = !film_grain_clears_cdef_and_lr;
            let cdef = (color_active || has_alpha)
                && config.svt_fast_decode != svtav1::avif::FastDecode::Fastest;
            let restoration = ((color_active && preset <= 6) || (has_alpha && alpha_preset <= 6))
                && !small_dims
                && config.svt_fast_decode == svtav1::avif::FastDecode::Normal;
            let cdef_changes_at_fast = cdef && above_360p;
            BackendFilters {
                fast_differs: restoration || cdef_changes_at_fast,
                // Lossy SVT always runs deblocking under Normal/Fast and disables it at Fastest.
                fastest_differs: true,
                cdef,
                restoration,
            }
        }
        _ => {
            let _ = dims;
            BackendFilters {
                fast_differs: false,
                fastest_differs: false,
                cdef: false,
                restoration: false,
            }
        }
    }
}

pub(super) fn decode_options(
    config: &EncoderConfig,
    adaptive: bool,
) -> Cow<'static, [DecodeComplexityOption]> {
    decode_options_for_dims(config, adaptive, None, true)
}

fn decode_options_for_dims(
    config: &EncoderConfig,
    adaptive: bool,
    dims: Option<(u32, u32)>,
    has_alpha: bool,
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
    #[cfg(feature = "encode-svt-only")]
    const SVT_FAST: DecodeComplexityOption =
        DecodeComplexityOption::new(Fast, "AV1 without loop restoration").with_native_level(1);
    #[cfg(feature = "encode-svt-only")]
    const SVT_FASTEST: DecodeComplexityOption =
        DecodeComplexityOption::new(Fastest, "AV1 without CDEF, loop restoration, or deblocking")
            .with_native_level(2);
    let filters = backend_filters(config, dims, has_alpha);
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
            } else if !(adaptive || filters.cdef || filters.restoration) {
                Cow::Owned(vec![
                    DEFAULT
                        .with_decode_cost(2.7)
                        .with_alias(Fast)
                        .with_alias(Fastest),
                ])
            } else if !adaptive && !filters.cdef {
                Cow::Owned(vec![RAVIF_FASTEST.with_alias(Fast), RAVIF_DEFAULT])
            } else if !adaptive && !filters.restoration {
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
            if filters.cdef {
                let mut options = vec![
                    DecodeComplexityOption::new(Fastest, "AV1 without CDEF or loop restoration")
                        .with_native_level(2),
                ];
                if adaptive || filters.restoration {
                    options.push(
                        DecodeComplexityOption::new(Fast, "AV1 without loop restoration")
                            .with_native_level(1),
                    );
                    options.push(AOM_DEFAULT);
                } else {
                    options.push(AOM_DEFAULT.with_alias(Fast));
                }
                Cow::Owned(options)
            } else if adaptive || filters.restoration {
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
        #[cfg(feature = "encode-svt-only")]
        Av1Backend::Zenav1Svt => {
            if config.lossless_effective() {
                Cow::Owned(vec![DEFAULT.with_alias(Fast).with_alias(Fastest)])
            } else if !adaptive && !filters.fast_differs {
                Cow::Owned(vec![SVT_FASTEST, SVT_DEFAULT.with_alias(Fast)])
            } else {
                Cow::Borrowed(&[SVT_FASTEST, SVT_FAST, SVT_DEFAULT])
            }
        }
        #[cfg(not(feature = "encode-svt-only"))]
        Av1Backend::Zenav1Svt => Cow::Borrowed(&[SVT_DEFAULT]),
        _ => {
            let _ = (
                adaptive,
                filters,
                RAVIF_DEFAULT,
                RAVIF_FAST,
                RAVIF_FASTEST,
                AOM_DEFAULT,
                AOM_FAST,
                SVT_DEFAULT,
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
    if config.backend_is_automatic() {
        // Some backend an automatic request may resolve to codes lossless.
        return crate::backend_router::automatic_candidates(false).any(|backend| {
            let mut candidate = config.clone();
            candidate.backend = backend;
            candidate.backend_explicit = true;
            available_fidelity(&candidate)
        });
    }
    (cfg!(feature = "encode-imazen") && config.backend == Av1Backend::Zenravif)
        || (((cfg!(feature = "encode-svt-only") && config.backend == Av1Backend::Zenav1Svt)
            || (cfg!(feature = "zenav1-aom-encode") && config.backend == Av1Backend::Zenav1Aom))
            && config.color_model == crate::EncodeColorModel::Rgb
            && config.chroma_subsampling == crate::EncodeChromaSubsampling::Yuv444)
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
        if let Some(backend) = custom.backend {
            inner.backend = backend;
            inner.backend_explicit = true;
        }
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
        #[cfg(feature = "zenav1-aom-encode")]
        if custom.aom_tuning.is_some() || custom.aom_film_grain.is_some() {
            if inner.backend_explicit && inner.backend != Av1Backend::Zenav1Aom {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::Custom,
                    detail: "AOM coding controls require the AOM still encoder",
                });
            }
            if let Some(tuning) = custom.aom_tuning {
                inner.aom_tuning = tuning;
            }
            if let Some(grain) = &custom.aom_film_grain {
                inner.aom_film_grain = grain.clone();
            }
        }
        #[cfg(feature = "encode-svt-only")]
        if let Some(tuning) = custom.svt_tuning {
            if inner.backend_explicit && inner.backend != Av1Backend::Zenav1Svt {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::Custom,
                    detail: "SVT tuning requires the SVT encoder",
                });
            }
            tuning.apply_to(&mut inner.svt);
        }
        #[cfg(feature = "encode-svt-only")]
        if let Some(sharpness) = custom.svt_sharpness {
            if inner.backend_explicit && inner.backend != Av1Backend::Zenav1Svt {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::Custom,
                    detail: "SVT sharpness requires the SVT encoder",
                });
            }
            if !(-7..=7).contains(&sharpness) {
                return Err(EncodeParamsError::InvalidValue {
                    axis: ResolutionAxis::Custom,
                    detail: "SVT sharpness must be in -7..=7",
                });
            }
            inner
                .svt_tuning()
                .sharpness(sharpness)
                .apply_to(&mut inner.svt);
        }
        #[cfg(feature = "encode-svt-only")]
        if let Some(tune) = custom.svt_tune {
            if inner.backend_explicit && inner.backend != Av1Backend::Zenav1Svt {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::Custom,
                    detail: "SVT tune requires the SVT encoder",
                });
            }
            inner.svt_tuning().tune(tune).apply_to(&mut inner.svt);
        }
        #[cfg(feature = "encode-imazen")]
        {
            inner.tune_still_image = custom.still_image_tuning.unwrap_or(inner.tune_still_image);
            inner.override_cdef = custom.cdef.or(inner.override_cdef);
            inner.override_lrf = custom.loop_restoration.or(inner.override_lrf);
            inner.palette_preference = custom.palette.or(inner.palette_preference);
            inner.fast_tier_budgets = custom.fast_tier_budgets.or(inner.fast_tier_budgets);
            if inner.backend_explicit
                && inner.backend != Av1Backend::Zenravif
                && (custom.still_image_tuning.is_some()
                    || custom.cdef.is_some()
                    || custom.loop_restoration.is_some()
                    || custom.palette.is_some()
                    || custom.fast_tier_budgets.is_some())
            {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::Custom,
                    detail: "Zenravif tune, filter and palette controls require Zenravif",
                });
            }
        }

        self = self.apply_fidelity(params, &custom, &mut adjustments)?;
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
        custom: &AvifCustomParams,
        adjustments: &mut Vec<ResolutionAdjustment>,
    ) -> Result<Self, EncodeParamsError> {
        let policy = params.conflict_policy();
        if let Some(frozen) = &custom.replay {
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
        if fidelity == Fidelity::Lossless
            && (custom.color_model == Some(EncodeColorModel::YCbCr)
                || custom.alpha_mode == Some(EncodeAlphaMode::UnassociatedClean))
            && custom_wins(
                policy,
                adjustments,
                ResolutionAxis::Fidelity,
                "color_model/alpha_mode",
                "exact AVIF fidelity requires identity color and preserved alpha samples",
            )?
        {
            return Ok(self);
        }
        match fidelity {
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
                if configured.resolved_target_fidelity() == Some(fidelity) {
                    return Ok(configured);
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
                #[cfg(feature = "encode-svt-only")]
                {
                    self.inner.svt_route_preset = params
                        .custom_as::<AvifCustomParams>()
                        .and_then(|custom| custom.replay.as_ref())
                        .and_then(|replay| replay.svt_preset)
                        .and_then(svtav1::avif::NativePreset::new);
                }
            }
        }
        let requested_effort = params.effort();
        if matches!(requested_effort, Some(Effort::CodecSpecific(_)))
            && self.inner.backend_is_automatic()
        {
            // A native preset means something only to one encoder: the one an
            // automatic request prefers.
            self.inner.backend_explicit = true;
        }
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
            let range @ [fast, slow] = speed_range(&self.inner);
            legacy_speed.map(|speed| {
                let speed = speed.clamp(slow as u8, fast as u8);
                if self.inner.backend_is_automatic() {
                    // Backend-neutral until the input resolves the backend.
                    Effort::Fixed(Effort::normalize_from_range(i32::from(speed), range))
                } else {
                    Effort::CodecSpecific(native_speed(&self.inner, speed))
                }
            })
        };
        if let Some(effort) = effort {
            let differs = if self.speed_pinned {
                let mut resolved = self.inner.clone();
                apply_effort_to(&mut resolved, effort, None)?;
                matches!(effort, Effort::Adaptive(_))
                    || native_speed(&self.inner, self.inner.speed_effective())
                        != native_speed(&resolved, resolved.speed_effective())
            } else {
                false
            };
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
            let mut decode_config = self.inner.clone();
            if let Some(effort) = self.controls.effort {
                let _ = apply_effort_to(&mut decode_config, effort, None);
            }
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
            format.transfer().unwrap_or(zenpixels::Transfer::Unknown),
            zenpixels::Transfer::Pq | zenpixels::Transfer::Hlg(_)
        );
        let animated = image.frame_count() > 1;
        if !animated
            && format.range() == Some(zenpixels::SignalRange::Narrow)
            && !matches!(
                layout.sample(),
                zenpixels::SampleType::U8 | zenpixels::SampleType::U16
            )
        {
            return Err(EncodeParamsError::UnsupportedKnob {
                axis: ResolutionAxis::Custom,
                detail: "narrow-range AVIF input requires integer RGB or grayscale samples",
            });
        }
        if !animated
            && hdr
            && !matches!(config.bit_depth, EncodeBitDepth::Auto | EncodeBitDepth::Ten)
        {
            adjustments.push(ResolutionAdjustment::Snapped {
                axis: ResolutionAxis::Custom,
                detail: "the AVIF HDR input path codes at 10 bits",
            });
        }
        if !animated {
            apply_still_format_defaults(&mut config, format);
        }
        if config.backend_is_automatic() {
            config = resolve_backend_for_image_with_effort(&config, self.controls.effort, image)
                .into_owned();
        }
        let requested_tier = requested
            .and_then(EncodeParams::decode_complexity)
            .or(self.controls.decode);
        let tier = self.controls.decode.unwrap_or_default();
        if let Some(effort) = self.controls.effort {
            apply_effort_to(&mut config, effort, Some(pixels))?;
        }
        let options = decode_options_for_dims(
            &config,
            false,
            Some((image.width(), image.height())),
            has_alpha,
        );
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
            #[cfg(feature = "encode-imazen")]
            palette: config.palette_preference,
            #[cfg(feature = "encode-imazen")]
            fast_tier_budgets: config.fast_tier_budgets,
            #[cfg(feature = "encode-svt-only")]
            svt_sharpness: None,
            #[cfg(feature = "encode-svt-only")]
            svt_tune: None,
            #[cfg(feature = "encode-svt-only")]
            svt_tuning: (config.backend == Av1Backend::Zenav1Svt).then(|| config.svt_tuning()),
            #[cfg(feature = "zenav1-aom-encode")]
            aom_tuning: (config.backend == Av1Backend::Zenav1Aom).then_some(config.aom_tuning),
            #[cfg(feature = "zenav1-aom-encode")]
            aom_film_grain: (config.backend == Av1Backend::Zenav1Aom)
                .then(|| config.aom_film_grain.clone()),
            replay: Some(ReplayQuality {
                color: config.quality.to_bits(),
                reported_quality: config.quality.to_bits(),
                alpha: config.alpha_quality.map(f32::to_bits),
                lossless: config.lossless,
                #[cfg(feature = "encode-svt-only")]
                svt_preset: config.svt_route_preset.map(|preset| preset.value()),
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
            .apply(
                &mut config,
                image.width(),
                image.height(),
                pixels,
                has_alpha,
            )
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
            let input = still_input_for(layout, hdr, image.width(), image.height());
            config
                .validate_still_input(input)
                .map_err(|error| EncodeParamsError::Codec(Box::new(error)))?;
        } else if config.backend == Av1Backend::Zenav1Aom
            || format.range().unwrap_or(zenpixels::SignalRange::Full)
                != zenpixels::SignalRange::Full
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
        } else {
            // The same admission the animation encoder applies before frame
            // work, so a receipt never promises what the encode refuses.
            crate::backend_router::query_animation(
                &config,
                crate::backend_router::AnimationShape {
                    width: image.width(),
                    height: image.height(),
                    input_is_16bit: deep,
                    input_has_alpha: has_alpha,
                },
                config.backend,
            )
            .map_err(|reason| {
                EncodeParamsError::Codec(Box::new(crate::backend_router::RouteError(reason)))
            })?;
        }
        let coded_depth = config.coded_bit_depth_bits(deep);
        config.bit_depth = match coded_depth {
            8 => EncodeBitDepth::Eight,
            10 => EncodeBitDepth::Ten,
            12 => EncodeBitDepth::Twelve,
            _ => config.bit_depth,
        };
        replay.bit_depth = Some(config.bit_depth);
        // Keep the resolved wrapper speed and alpha fallback. SVT can use
        // wrapper speed for alpha even when color uses a routed native preset.
        config.speed = speed;
        let fingerprint = if !animated {
            crate::encode_fingerprint::fingerprint_for_still(
                &config,
                still_input_for(layout, hdr, image.width(), image.height()),
            )
        } else {
            crate::encode_fingerprint::fingerprint_for_input(
                &config,
                crate::PlanInput {
                    width: image.width(),
                    height: image.height(),
                    input_is_16bit: deep,
                    input_has_alpha: has_alpha,
                },
            )
        };
        let mut point = OperatingPoint::new(effective_tier)
            .with_effective_effort(effective_effort)
            .with_effective_native_effort(native)
            .with_resolved_fingerprint(fingerprint)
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
        if let Some(resolved) = self.resolved_target_fidelity() {
            point = point.with_effective_fidelity(resolved);
        }
        if let Some(level) = option.native_level() {
            point = point.with_effective_decode_level(level);
        }
        #[cfg(feature = "zenav1-aom-encode")]
        let calibrated_controls = config.aom_tuning == crate::AomStillTuning::default()
            && config.aom_film_grain.is_none();
        #[cfg(not(feature = "zenav1-aom-encode"))]
        let calibrated_controls = true;
        let estimates_apply = calibrated_controls
            && coded_depth == 8
            && config.chroma_subsampling == EncodeChromaSubsampling::Yuv420
            && !config.lossless
            && !has_alpha
            && !layout.order().is_gray_family()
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

#[cfg(all(test, feature = "encode-svt-only"))]
mod tests {
    use super::*;
    use zencodec::encode::EncodeParams;
    use zencodec::estimate::ImageCharacteristics;
    use zenpixels::PixelFormat;

    #[test]
    fn svt_decode_complexity_applies_and_collapses_lossless() {
        let base_params = EncodeParams::new().with_custom(
            AvifCustomParams::new()
                .with_backend(Av1Backend::Zenav1Svt)
                .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420),
        );
        let base = base_params.apply(AvifEncoderConfig::new()).unwrap();
        let image = ImageCharacteristics::new(64, 64, PixelFormat::RGB8_SRGB);

        let resolve_fast_decode =
            |params: EncodeParams, w: u32, h: u32| -> svtav1::avif::FastDecode {
                let cfg = params.apply(base.clone()).unwrap();
                let mut native = cfg.inner().clone();
                cfg.controls
                    .apply(&mut native, w, h, u64::from(w) * u64::from(h), false)
                    .unwrap();
                native.svt_fast_decode
            };

        let lossy = EncodeParams::new().with_effort(Effort::codec_specific(5));
        assert_eq!(
            resolve_fast_decode(lossy.clone(), 64, 64),
            svtav1::avif::FastDecode::Normal
        );
        assert_eq!(
            resolve_fast_decode(
                lossy.clone().with_decode_complexity(DecodeComplexity::Fast),
                64,
                64,
            ),
            svtav1::avif::FastDecode::Fast
        );
        assert_eq!(
            resolve_fast_decode(
                lossy
                    .clone()
                    .with_decode_complexity(DecodeComplexity::Fastest),
                64,
                64,
            ),
            svtav1::avif::FastDecode::Fastest
        );

        // Below 64px on either axis, SVT disables loop restoration already,
        // so Fast collapses to Normal while Fastest still disables CDEF.
        assert_eq!(
            resolve_fast_decode(
                lossy.clone().with_decode_complexity(DecodeComplexity::Fast),
                32,
                32,
            ),
            svtav1::avif::FastDecode::Normal
        );
        assert_eq!(
            resolve_fast_decode(
                lossy
                    .clone()
                    .with_decode_complexity(DecodeComplexity::Fastest),
                32,
                32,
            ),
            svtav1::avif::FastDecode::Fastest
        );
        let small = ImageCharacteristics::new(32, 32, PixelFormat::RGB8_SRGB);
        let small_normal = base
            .try_resolve_operating_point_with(
                &EncodeParams::new().with_effort(Effort::codec_specific(5)),
                &small,
            )
            .unwrap();
        let small_fast = base
            .try_resolve_operating_point_with(
                &EncodeParams::new()
                    .with_effort(Effort::codec_specific(5))
                    .with_decode_complexity(DecodeComplexity::Fast),
                &small,
            )
            .unwrap();
        assert_eq!(
            small_fast.effective_decode_complexity(),
            DecodeComplexity::Unconstrained
        );
        assert_eq!(
            small_fast.resolved_fingerprint(),
            small_normal.resolved_fingerprint()
        );

        // Fast still presets (>= M7) below R360p already disable loop restoration
        // without changing CDEF, so Fast collapses to Normal on 64x64.
        let fast_preset = EncodeParams::new()
            .with_effort(Effort::codec_specific(8))
            .with_decode_complexity(DecodeComplexity::Fast);
        let fast_preset_pt = base
            .try_resolve_operating_point_with(&fast_preset, &image)
            .unwrap();
        assert_eq!(
            fast_preset_pt.effective_decode_complexity(),
            DecodeComplexity::Unconstrained
        );
        assert_eq!(
            resolve_fast_decode(fast_preset.clone(), 64, 64),
            svtav1::avif::FastDecode::Normal
        );

        // Above R360p (e.g. 1280x720) at native preset 9, Fast changes the
        // all-intra CDEF level from 10 to 0, so it remains distinct from Normal.
        let hd = ImageCharacteristics::new(1280, 720, PixelFormat::RGB8_SRGB);
        let hd_preset9_fast = EncodeParams::new()
            .with_effort(Effort::codec_specific(9))
            .with_decode_complexity(DecodeComplexity::Fast);
        let hd_preset9_pt = base
            .try_resolve_operating_point_with(&hd_preset9_fast, &hd)
            .unwrap();
        assert_eq!(
            hd_preset9_pt.effective_decode_complexity(),
            DecodeComplexity::Fast
        );
        assert_eq!(
            resolve_fast_decode(hd_preset9_fast, 1280, 720),
            svtav1::avif::FastDecode::Fast
        );

        // VMAF (tune 5) preserves normal CDEF/restoration/deblocking, so Fast and
        // Fastest stay distinct; FilmGrain (tune 6) already disables CDEF/LR so Fast
        // collapses to Normal while Fastest still disables deblocking.
        let mut vmaf_base = base.clone();
        vmaf_base.inner_mut().svt.tune = 5;
        let vmaf_fast = vmaf_base
            .try_resolve_operating_point_with(
                &lossy.clone().with_decode_complexity(DecodeComplexity::Fast),
                &image,
            )
            .unwrap();
        assert_eq!(
            vmaf_fast.effective_decode_complexity(),
            DecodeComplexity::Fast
        );

        let mut grain_base = base;
        grain_base.inner_mut().svt.tune = 6;
        let grain_fast = grain_base
            .try_resolve_operating_point_with(
                &lossy.clone().with_decode_complexity(DecodeComplexity::Fast),
                &hd,
            )
            .unwrap();
        assert_eq!(
            grain_fast.effective_decode_complexity(),
            DecodeComplexity::Unconstrained
        );
        let grain_fastest = grain_base
            .try_resolve_operating_point_with(
                &lossy.with_decode_complexity(DecodeComplexity::Fastest),
                &hd,
            )
            .unwrap();
        assert_eq!(
            grain_fastest.effective_decode_complexity(),
            DecodeComplexity::Fastest
        );

        // RGBA still encodes alpha with Mainline defaults (loop restoration enabled at
        // preset <= 6, >= 64x64), so FilmGrain + Fast must remain distinct on RGBA.
        let rgba_64 = ImageCharacteristics::new(64, 64, PixelFormat::RGBA8_SRGB);
        let grain_rgba_fast = grain_base
            .try_resolve_operating_point_with(
                &EncodeParams::new()
                    .with_effort(Effort::codec_specific(6))
                    .with_decode_complexity(DecodeComplexity::Fast),
                &rgba_64,
            )
            .unwrap();
        assert_eq!(
            grain_rgba_fast.effective_decode_complexity(),
            DecodeComplexity::Fast
        );

        // Extreme dimensions must align in u64 without overflowing u32::MAX.
        for huge in [
            ImageCharacteristics::new(u32::MAX, u32::MAX, PixelFormat::RGB8_SRGB),
            ImageCharacteristics::new(u32::MAX, 64, PixelFormat::RGB8_SRGB),
        ] {
            let _ = grain_base.try_resolve_operating_point_with(
                &EncodeParams::new()
                    .with_effort(Effort::codec_specific(9))
                    .with_decode_complexity(DecodeComplexity::Fast),
                &huge,
            );
        }

        let lossless_base = EncodeParams::new()
            .with_custom(
                AvifCustomParams::new()
                    .with_backend(Av1Backend::Zenav1Svt)
                    .with_color_model(crate::EncodeColorModel::Rgb)
                    .with_chroma_subsampling(EncodeChromaSubsampling::Yuv444),
            )
            .apply(AvifEncoderConfig::new())
            .unwrap();
        let lossless = EncodeParams::new()
            .with_fidelity(zencodec::encode::Fidelity::Lossless)
            .with_decode_complexity(DecodeComplexity::Fastest);
        let point = lossless_base
            .try_resolve_operating_point_with(&lossless, &image)
            .unwrap();
        assert_eq!(
            point.effective_decode_complexity(),
            DecodeComplexity::Unconstrained
        );
        let cfg = lossless.apply(lossless_base).unwrap();
        let mut native = cfg.inner().clone();
        cfg.controls
            .apply(&mut native, 64, 64, 64 * 64, false)
            .unwrap();
        assert_eq!(native.svt_fast_decode, svtav1::avif::FastDecode::Normal);
    }
}
