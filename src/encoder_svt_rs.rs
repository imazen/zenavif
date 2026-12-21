//! zenav1-svt AVIF encode backend (`zenav1-svt` feature, EXPERIMENTAL).
//!
//! Drives the pure Rust SVT-AV1 `EncodePipeline` and muxes the coded items
//! through `zenavif-serialize`.
//!
//! # Wired scope
//!
//! Still RGB/RGBA images use full- or studio-range BT.601 YCbCr in 4:2:0
//! or 4:4:4. RGB identity uses full-range 4:4:4. Grayscale and the separate
//! alpha item use Cs400. The adapter supports 8-, 10-, and 12-bit coded
//! output, including native 10- and 12-bit samples from 16-bit input.
//! Lossless stills use 8-, 10-, or 12-bit RGB identity or grayscale and
//! unassociated alpha. The lossy quality dial uses QP >= 1. SVT 4:2:0 and
//! 4:4:4 (including lossless RGB identity) animation uses 8- or 10-bit full
//! sequence headers and independent sync samples.
//!
//! # Quality and speed
//!
//! Quality uses SVT's linear 1..=100 to QP 63..=0 mapping with the QP >= 1
//! clamp. Speed uses the upstream rounded 0..=13 mapping, clamped to M9 for
//! all-intra coding, so speeds 7..=10 are aliases. Sweep fingerprints use
//! these same resolved values.
//!
//! # Verification
//!
//! `tests/svt_rs_backend.rs` checks real AVIF round trips, unchanged pixel
//! quality floors, supported geometry/depth combinations, and direct QP-0
//! source reconstruction with independent raw decoders. The pinned upstream
//! merge's C regression and native-lossless results are recorded in
//! `rust/benchmarks/main_merge_2026-09-07.md` in zenav1-svt. These are scoped
//! measurements, not a claim that every C feature or coding case is exact.

mod animation;
pub(crate) use animation::{
    encode_animation_rgb8_with_pulse, encode_animation_rgb16_with_pulse,
    encode_animation_rgba8_with_pulse, encode_animation_rgba16_with_pulse, svt_animation_gate,
};

use crate::Result;
use crate::encoder::{EncodeChromaSubsampling, EncodeColorModel, EncodePixelRange};
use crate::encoder::{EncodedImage, EncoderConfig};
use crate::error::Error;
use almost_enough::Stop;
use imgref::ImgRef;
use rgb::Rgb;
use whereat::at;

/// CICP defaults when the config sets none — same defaults the zenravif
/// backend uses (zenravif `av1encoder.rs`: BT.709 primaries + sRGB transfer).
const DEFAULT_COLOR_PRIMARIES: u8 = 1; // BT.709
const DEFAULT_TRANSFER_CHARACTERISTICS: u8 = 13; // sRGB
/// The matrix this backend always converts with and signals. Matches the
/// zenavif YCbCr convention (zenravif also derives BT.601 for YCbCr; the
/// `EncoderConfig::matrix_coefficients` CICP field is not consulted by any
/// available backend — see that method's docs).
const MATRIX_COEFFICIENTS_BT601: u8 = 6;

pub(crate) fn coded_matrix_coefficients(config: &EncoderConfig) -> u8 {
    if config.color_model == EncodeColorModel::Rgb {
        0
    } else {
        MATRIX_COEFFICIENTS_BT601
    }
}

/// Effective `SvtReference` for a still encode or routing query.
///
/// Explicit `SvtParity(reference)` always wins. Under `Zen` policy, 10/12-bit
/// 4:4:4 stills, research presets below -1 (`-2`/`-3`), and tune 6 (FilmGrain)
/// select `SvtReference::Ratchet`; all other cases retain `Mainline431` so
/// default 4:2:0 / 8-bit / monochrome / expert-param paths stay unchanged.
pub(crate) fn effective_svt_reference(
    config: &EncoderConfig,
    bit_depth: u8,
) -> svtav1::avif::SvtReference {
    if let Some(svtav1::avif::EncodingPolicy::SvtParity(reference)) = config.svt_route_policy {
        return reference;
    }
    let preset = resolved_still_preset(config).value();
    if (config.chroma_subsampling == EncodeChromaSubsampling::Yuv444
        && matches!(bit_depth, 10 | 12))
        || preset < -1
        || config.svt.tune == 6
    {
        svtav1::avif::SvtReference::Ratchet
    } else {
        svtav1::avif::SvtReference::Mainline431
    }
}

/// Map a fallible zenav1-svt pipeline failure onto the matching zenavif
/// [`Error`] variant so the failure category survives to
/// `CategorizedError::category()` (backend-seam obligation 1). This replaces
/// the old `is_empty()` heuristic on the infallible `encode_frame*` calls
/// (obligation 4: an out-of-envelope config now surfaces as a structured
/// refusal instead of a possibly-corrupt bitstream or a panic).
fn map_svt_encode_error(e: whereat::At<svtav1::pipeline::EncodeError>) -> whereat::At<Error> {
    use svtav1::pipeline::EncodeError as SvtError;
    e.map_error(|err| match err {
        SvtError::Cancelled(reason) => Error::Cancelled(reason),
        SvtError::AllocFailed { .. } => Error::OutOfMemory,
        SvtError::InvalidDimensions {
            width,
            height,
            reason,
        } => Error::Encode(format!(
            "zenav1-svt rejected dimensions {width}x{height}: {reason}"
        )),
        SvtError::UnsupportedConfig(what) => Error::Unsupported(what),
        // `EncodeError` is #[non_exhaustive]; future variants degrade to the
        // generic encode bucket rather than failing the build.
        other => Error::Encode(format!("zenav1-svt encode failed: {other}")),
    })
    .at()
    .at_crate(crate::at_crate_info())
}

/// Map the lossy quality ladder to SVT QP >= 1.
///
/// Upstream implements coded-lossless QP 0 for 8/10-bit color and mono, but
/// this RGB adapter cannot promise source-lossless reconstruction: 4:2:0
/// subsampling is lossy upstream of the coder, so `EncoderConfig::lossless`
/// is refused by validate rather than served a QP-0 stream that is not
/// mathematically identical. The quality dial retains QP >= 1;
/// `svt_rs_quality_100_does_not_corrupt` covers the ladder.
pub(crate) fn quality_to_qp_gated(quality: f32) -> u8 {
    svtav1::avif::AvifEncoder::quality_to_qp_static(quality).max(1)
}

/// Map speed 1..=10 to an SVT-AV1 preset 0..=9.
///
/// Provenance: mirrors the private `AvifEncoder::speed_to_preset` in
/// imazen/svtav1 `svtav1-rs/svtav1/src/avif.rs` (speed 1 → preset 0
/// slowest/best, speed 10 → preset 9 fastest; linear with rounding into
/// 0..=13, then clamped to M9).
///
/// # The M9 clamp (mirror repair, 2026-09-01)
///
/// This helper used to return the un-clamped `0..=13` value while
/// upstream's `speed_to_preset` clamps with `.min(9)`, because **C
/// remaps every all-intra preset above M9 down to M9**
/// (`enc_handle.c:4416-4419`) — a still encoded at "preset 13" IS an M9
/// encode. The drift was byte-neutral (upstream's
/// `speed_to_preset_boundaries` records presets 9, 10 and 13 as each
/// byte-identical to C's M9 output, hence to each other) but it made the
/// dial advertise a distinction the encoder does not have: zenavif
/// speeds 7, 8, 9 and 10 all encode identically. MEASURED 2026-09-01 on
/// the live AVIF subsample sweep (`zenmetrics
/// benchmarks/avif_sweep_permutation_retrofit_2026-09-01.md` §3): speeds
/// 7/8/9/10 produce identical encoded_bytes AND identical SSIMULACRA2 to
/// six decimals on 2 images × 4 quality points, while speed 6 (preset 7)
/// differs on every cell — the discriminating control.
///
/// Speeds 1..=6 map to 0/1/3/4/6/7; speeds 7..=10 map to 9.
pub(crate) fn speed_to_svt_preset(speed: u8) -> u8 {
    let clamped = speed.clamp(1, 10) as u32;
    ((((clamped - 1) * 13 + 4) / 9) as u8).min(9)
}

pub(crate) fn resolved_still_preset(config: &EncoderConfig) -> svtav1::avif::NativePreset {
    config.svt_route_preset.unwrap_or_else(|| {
        svtav1::avif::NativePreset::new(speed_to_svt_preset(config.speed) as i8).unwrap()
    })
}

/// The RESOLVED encoder state an svt-rs cell actually encodes with:
/// `(preset, qp, alpha_qp)`.
///
/// This is the svt-rs half of the sweep planner's byte-identity
/// contract ([`crate::sweep::fingerprint`]). The planner's default
/// mediators are zenravif's (`quality_to_quantizer` + the
/// `speed_derived` search table) and the svt-rs backend reads NEITHER —
/// it resolves quality through [`quality_to_qp_gated`] and speed through
/// [`speed_to_svt_preset`]. Fingerprinting an svt-rs config with
/// zenravif's mediators would therefore both miss real aliases and risk
/// merging cells that differ, so the fingerprint routes here instead.
pub(crate) fn svt_resolved_identity(config: &crate::EncoderConfig) -> (i8, u8, u8) {
    (
        resolved_still_preset(config).value(),
        if config.lossless {
            0
        } else {
            quality_to_qp_gated(config.quality)
        },
        if config.lossless {
            0
        } else {
            quality_to_qp_gated(crate::encoder::effective_alpha_quality(config))
        },
    )
}

/// Push `expert::SvtParams` onto a colour `EncodePipeline`.
///
/// The seam's historical behaviour is `SvtParams::default()`, which is
/// SVT-AV1 v4.2.0's **mainline** default set (tune 1 = PSNR, QM off,
/// variance boost off, sharpness 0, `max_tx_size` 64, preset-derived
/// screen-content mode, no tiles) — so a caller that never touches
/// `with_svt_params` gets byte-identical output to before this function
/// existed. Gated by `svt_params_default_leaves_the_pipeline_at_mainline`.
///
/// Values are `SvtParams::clamped` first: the port guards
/// `variance_boost_strength` and `variance_octile` with `debug_assert` only
/// (`var_boost.rs` indexes a `[f64; 5]` and computes
/// `octile * SUBBLOCKS_IN_OCTILE - 1`), and every fleet worker is a release
/// build — an unclamped sweep value is a worker crash, not a measurement.
///
/// Chroma QM levels are set to the same window as luma, mirroring what the
/// port's own `apply_tune_overrides` does for tune IQ/MS-SSIM.
///
/// Not applied to the monochrome path ([`encode_mono_plane_svt`]): alpha and
/// grayscale items stay at the mainline defaults, which is also what libavif
/// does (it drives alpha with `tune=psnr`).
fn apply_svt_params(
    pipeline: &mut svtav1::pipeline::EncodePipeline,
    config: &crate::EncoderConfig,
) {
    let p = config.svt_params_resolved();
    pipeline.hdr = resolved_svt_hdr(config, pipeline.reference);
    pipeline.tile_cols_log2 = p.tile_cols_log2;
    pipeline.tile_rows_log2 = p.tile_rows_log2;
    // Color path only (this fn is not called for mono/alpha planes);
    // `validate_still_controls` refuses `chroma_q` wherever it cannot land.
    #[cfg(feature = "__expert")]
    {
        pipeline.chroma_q_override = p
            .chroma_q
            .map(|(u, v)| svtav1::avif::ChromaQOverride::new(u, v));
    }
}

/// Shared query/encode HDR fork configuration for a selected `SvtReference`.
///
/// Mainline takes every tuning field. A reference with its own defaults
/// (Ratchet) keeps them except for fields the caller set explicitly
/// ([`crate::svt_params::SvtTuning`] records that intent, so an explicit
/// "off" or "0" survives) or changed from the Mainline value. Each field is
/// applied on its own: setting only the variance-boost octile must not turn
/// Ratchet's variance boost off.
pub(crate) fn resolved_svt_hdr(
    config: &EncoderConfig,
    reference: svtav1::avif::SvtReference,
) -> svtav1::pipeline::HdrForkConfig {
    use crate::svt_params::{
        EXPLICIT_AC_BIAS, EXPLICIT_BOOST, EXPLICIT_BOOST_STRENGTH, EXPLICIT_OCTILE, EXPLICIT_QM,
        EXPLICIT_QM_LEVELS, EXPLICIT_SCREEN, EXPLICIT_SHARPNESS, EXPLICIT_TUNE,
    };
    let d = crate::svt_params::SvtParams::default();
    let p = config.svt_params_resolved();
    match reference {
        svtav1::avif::SvtReference::Ratchet => {
            let mut hdr = svtav1::pipeline::HdrForkConfig::ratchet();
            let set = |bit: u16, differs: bool| p.is_explicit(bit) || differs;
            if set(EXPLICIT_TUNE, p.tune != d.tune) {
                hdr.tune = p.tune;
            }
            if set(
                EXPLICIT_BOOST,
                p.enable_variance_boost != d.enable_variance_boost,
            ) {
                hdr.enable_variance_boost = p.enable_variance_boost;
            }
            if set(
                EXPLICIT_BOOST_STRENGTH,
                p.variance_boost_strength != d.variance_boost_strength,
            ) {
                hdr.variance_boost_strength = p.variance_boost_strength;
            }
            if set(EXPLICIT_OCTILE, p.variance_octile != d.variance_octile) {
                hdr.variance_octile = p.variance_octile;
            }
            if set(EXPLICIT_QM, p.enable_qm != d.enable_qm) {
                hdr.enable_qm = p.enable_qm;
            }
            if set(
                EXPLICIT_QM_LEVELS,
                p.min_qm_level != d.min_qm_level || p.max_qm_level != d.max_qm_level,
            ) {
                hdr.min_qm_level = p.min_qm_level;
                hdr.max_qm_level = p.max_qm_level;
                hdr.min_chroma_qm_level = p.min_qm_level;
                hdr.max_chroma_qm_level = p.max_qm_level;
            }
            if set(EXPLICIT_SHARPNESS, p.sharpness != d.sharpness) {
                hdr.sharpness = p.sharpness;
            }
            if set(
                EXPLICIT_SCREEN,
                p.force_screen_content_mode != d.force_screen_content_mode,
            ) {
                hdr.screen_content_mode = p.force_screen_content_mode;
            }
            #[allow(clippy::float_cmp)] // literal default, never computed
            if set(EXPLICIT_AC_BIAS, p.ac_bias != d.ac_bias) {
                hdr.ac_bias = p.ac_bias;
            }
            if p.max_tx_size != d.max_tx_size {
                hdr.max_tx_size = p.max_tx_size;
            }
            hdr
        }
        _ => svtav1::pipeline::HdrForkConfig {
            tune: p.tune,
            enable_variance_boost: p.enable_variance_boost,
            variance_boost_strength: p.variance_boost_strength,
            variance_octile: p.variance_octile,
            enable_qm: p.enable_qm,
            min_qm_level: p.min_qm_level,
            max_qm_level: p.max_qm_level,
            min_chroma_qm_level: p.min_qm_level,
            max_chroma_qm_level: p.max_qm_level,
            sharpness: p.sharpness,
            screen_content_mode: p.force_screen_content_mode,
            ac_bias: p.ac_bias,
            max_tx_size: p.max_tx_size,
            ..svtav1::pipeline::HdrForkConfig::mainline()
        },
    }
}

pub(crate) fn validate_still_controls(
    config: &EncoderConfig,
    monochrome: bool,
    input_is_16bit: bool,
) -> core::result::Result<(), String> {
    if !monochrome && config.chroma_subsampling == EncodeChromaSubsampling::Yuv422 {
        return Err("AVIF 4:2:2 requires the AOM still encoder".into());
    }
    let bit_depth = effective_bit_depth(config, input_is_16bit);
    if bit_depth == 12 {
        if config.svt.superres.is_some() {
            return Err("12-bit Profile 2 stills do not support superres".into());
        }
        if config.svt_film_grain.enabled() {
            return Err("12-bit Profile 2 stills do not support film grain".into());
        }
        if config.svt.tune == 5 {
            return Err("tune 5 (VMAF) still extension requires 8-bit input".into());
        }
        if matches!(
            config.svt_route_policy,
            Some(svtav1::avif::EncodingPolicy::SvtParity(_))
        ) {
            return Err(
                "SvtParity: C SVT refuses 12-bit encoding; select EncodingPolicy::Zen".into(),
            );
        }
    }
    if let Some(denom) = config.svt.superres {
        if !(9..=16).contains(&denom) {
            return Err("SVT superres denominator must be in 9..=16".into());
        }
        if monochrome
            || config.lossless
            || config.chroma_subsampling != EncodeChromaSubsampling::Yuv420
        {
            return Err("SVT superres requires lossy 4:2:0 color".into());
        }
        let hdr = resolved_svt_hdr(config, effective_svt_reference(config, bit_depth));
        if bit_depth == 10
            && config.svt_film_grain.strength() > 0
            && config.svt_film_grain.table().is_none()
            && !(hdr.is_fork() && hdr.noise_strength > 0)
        {
            return Err(
                "SVT superres with native 10-bit input requires film-grain denoise off".into(),
            );
        }
    }
    let preset = resolved_still_preset(config).value();
    if config.lossless {
        if input_is_16bit && bit_depth == 8 {
            return Err(
                "source-lossless SVT on 16-bit input requires 10-bit or 12-bit output".into(),
            );
        }
        if !matches!(bit_depth, 8 | 10 | 12) {
            return Err("source-lossless SVT supports 8-, 10-, and 12-bit output only".into());
        }
        if config.svt != crate::svt_params::SvtParams::default()
            || !config.svt_route_enhancements.is_empty()
            || config.svt_film_grain.enabled()
        {
            return Err("source-lossless SVT currently requires default coding tools".into());
        }
        if config.alpha_color_mode == crate::EncodeAlphaMode::Premultiplied {
            return Err("source-lossless SVT requires unassociated alpha".into());
        }
    }
    if !monochrome && config.chroma_subsampling == EncodeChromaSubsampling::Yuv444 {
        if config.svt_film_grain.enabled() {
            return Err("C film grain requires 8/10-bit 4:2:0".into());
        }
        if matches!(
            config.svt_route_policy,
            Some(svtav1::avif::EncodingPolicy::SvtParity(
                svtav1::avif::SvtReference::Mainline431
            ))
        ) {
            return Err(
                "SvtParity(Mainline431): Mainline C refuses 4:4:4; select Ratchet or Zen".into(),
            );
        }
    }
    if config.svt.tune > 6 {
        return Err("SVT adapter tune must be 0..=6".into());
    }
    if config.svt_route_policy.is_some() && config.svt.tune == 5 {
        return Err(
            "SvtParity cannot use tune 5 (VMAF): C refuses tune 5 on all-intra stills".into(),
        );
    }
    if !config.svt.ac_bias.is_finite() || !(0.0..=8.0).contains(&config.svt.ac_bias) {
        return Err("SVT AC bias must be finite and in 0..=8".into());
    }
    if config.svt.force_screen_content_mode.is_some_and(|m| m > 3) {
        return Err("SVT screen-content mode must be 0..=3".into());
    }
    if config.svt.chroma_q.is_some() {
        if config.svt_route_policy.is_some() {
            return Err("SvtParity cannot carry SvtParams::chroma_q: the per-plane chroma override has no C counterpart".into());
        }
        // Without `__expert` the pipeline has no override field to set, so a
        // chroma_q that reached here (e.g. from a routing replay) would be
        // dropped silently. Refuse instead.
        #[cfg(not(feature = "__expert"))]
        return Err("SvtParams::chroma_q needs zenavif's __expert feature to be applied".into());
    }
    svtav1::encoder::film_grain_config::validate_config(&config.svt_film_grain)
        .map_err(str::to_owned)?;
    if monochrome && config.svt_film_grain.enabled() {
        return Err("C film grain requires 8/10-bit 4:2:0".into());
    }
    let reference = effective_svt_reference(config, bit_depth);
    let hdr = resolved_svt_hdr(config, reference);
    if bit_depth == 12 && hdr.noise_strength > 0 {
        return Err("12-bit Profile 2 stills do not support film grain or photon noise".into());
    }
    if monochrome
        && (config.svt_route_policy.is_some()
            || !config.svt_route_enhancements.is_empty()
            || config.svt != crate::svt_params::SvtParams::default())
    {
        return Err("SVT monochrome uses the Rust extension with default coding tools; parity, color-tool overrides and enhancements are unsupported".into());
    }
    if let Some(svtav1::avif::EncodingPolicy::SvtParity(policy_ref)) = config.svt_route_policy {
        policy_ref
            .validate_hdr_config(&hdr)
            .map_err(str::to_owned)?;
    }
    config
        .svt_route_enhancements
        .validate(
            preset,
            true,
            !monochrome && config.chroma_subsampling == EncodeChromaSubsampling::Yuv420,
            // The coded depth, as the pipeline will see it: the port's
            // per-member envelopes are depth-scoped (deep search is 8-bit
            // only), so the query and the encode must judge the same depth.
            bit_depth,
        )
        .map_err(str::to_owned)?;
    Ok(())
}

/// Check the native still superres geometry before preparing RGB planes.
pub(crate) fn validate_superres_dimensions(
    config: &EncoderConfig,
    width: u32,
    height: u32,
) -> core::result::Result<(), &'static str> {
    if config.svt.superres.is_none() {
        return Ok(());
    }
    if width > u32::from(u16::MAX) {
        return Err("SVT superres input width exceeds its 16-bit native geometry");
    }
    let (preset, _, _) = svt_resolved_identity(config);
    let tools = svtav1::encoder::speed_config::seq_tools_for_preset(preset, true, 0);
    // The native still path disables restoration when either upscaled
    // dimension is below 64. Otherwise it cannot combine LR with superres.
    if tools.enable_restoration && width >= 64 && height >= 64 {
        return Err("SVT superres requires a preset or geometry with native restoration off");
    }
    Ok(())
}

/// All public speeds support partial and odd-size color, mono and alpha.
/// Keep validation and encode-time checks together; the pinned port owns
/// detailed geometry validation and returns its dimensions and reason.
pub(crate) fn svt_rs_dims_error(
    width: usize,
    height: usize,
    _speed: u8,
    _mono_plane: bool,
) -> Option<&'static str> {
    if width == 0 || height == 0 {
        Some("cannot encode an empty image")
    } else {
        None
    }
}

/// Reject configuration the zenav1-svt backend cannot honor.
///
/// Encode entry points clamp/reject independently of the opt-in
/// [`crate::EncoderConfig::validate`], so these checks run on the encode
/// path too — a config asking for something this backend cannot produce
/// must never be served silently different output.
fn reject_unsupported_config(config: &EncoderConfig, input_is_16bit: bool) -> Result<()> {
    reject_unsupported_config_inner(config, input_is_16bit, false)
}

fn reject_unsupported_config_inner(
    config: &EncoderConfig,
    input_is_16bit: bool,
    monochrome: bool,
) -> Result<()> {
    config
        .validate()
        .map_err(|e| at!(Error::InvalidParameters(e.to_string())))?;
    validate_still_controls(config, monochrome, input_is_16bit)
        .map_err(|e| at!(Error::InvalidParameters(e)))?;
    Ok(())
}

pub(super) fn svt_full_range(config: &EncoderConfig) -> bool {
    config.pixel_range != Some(EncodePixelRange::Limited)
}

fn svt_yuv_range(config: &EncoderConfig) -> crate::yuv_convert::YuvRange {
    if svt_full_range(config) {
        crate::yuv_convert::YuvRange::Full
    } else {
        crate::yuv_convert::YuvRange::Limited
    }
}

/// Map a raw CICP color-primaries code point to the muxer's enum.
///
/// Same mapping shape as zenravif's `map_color_primaries`; unmapped code
/// points degrade to `Unspecified` (readers fall back to the AVIF defaults).
fn cicp_to_serialize_primaries(cp: u8) -> zenavif_serialize::constants::ColorPrimaries {
    use zenavif_serialize::constants::ColorPrimaries as CP;
    match cp {
        1 => CP::Bt709,
        6 => CP::Bt601,
        9 => CP::Bt2020,
        11 => CP::DciP3,
        12 => CP::DisplayP3,
        _ => CP::Unspecified,
    }
}

/// Map a raw CICP transfer-characteristics code point to the muxer's enum.
#[allow(deprecated)]
fn cicp_to_serialize_transfer(tc: u8) -> zenavif_serialize::constants::TransferCharacteristics {
    use zenavif_serialize::constants::TransferCharacteristics as TC;
    match tc {
        1 => TC::Bt709,
        4 => TC::Bt470M,
        5 => TC::Bt470BG,
        6 => TC::Bt601,
        7 => TC::Smpte240,
        9 => TC::Log,
        10 => TC::LogSqrt,
        11 => TC::Iec61966,
        12 => TC::Bt1361,
        15 => TC::Bt2020_12,
        17 => TC::Smpte428,
        8 => TC::Linear,
        13 => TC::Srgb,
        14 => TC::Bt2020_10,
        16 => TC::Smpte2084,
        18 => TC::Hlg,
        _ => TC::Unspecified,
    }
}

/// Reject dimensions outside this backend's envelope — the encode-time
/// twin of the `validate_for_input` check, both driven by
/// [`svt_rs_dims_error`]. `mono_plane` is true when the encode emits a
/// Cs400 stream (alpha auxiliary item or grayscale colour item).
fn reject_out_of_envelope_dims(
    width: usize,
    height: usize,
    config: &EncoderConfig,
    mono_plane: bool,
) -> Result<()> {
    match svt_rs_dims_error(width, height, config.speed, mono_plane) {
        None => Ok(()),
        Some(reason) => Err(at!(Error::Encode(format!(
            "{reason} (got {width}x{height} at speed {} = SVT preset {})",
            config.speed,
            speed_to_svt_preset(config.speed)
        )))),
    }
}

/// Bit depth this backend codes for a request, from the one shared resolver
/// ([`crate::EncoderConfig::coded_bit_depth_bits`]) -- so a depth this port
/// cannot code reaches its own gate below rather than being silently ignored.
fn effective_bit_depth(config: &EncoderConfig, input_is_16bit: bool) -> u8 {
    config.coded_bit_depth_bits(input_is_16bit)
}

/// The pinned SVT port supports native 8-, 10-, and 12-bit stills (color,
/// monochrome, and alpha) at every public speed.
pub(crate) fn svt_rs_depth_error(
    bit_depth: u8,
    _speed: u8,
    _mono_plane: bool,
) -> Option<&'static str> {
    if !matches!(bit_depth, 8 | 10 | 12) {
        return Some("Av1Backend::Zenav1Svt codes 8-, 10-, and 12-bit AV1 stills only");
    }
    None
}

/// Ask the selected port whether it admits native 10/12-bit 4:4:4 stills
/// at the requested preset.
pub(crate) fn svt_rs_444_depth_preset_error(
    config: &EncoderConfig,
    bit_depth: u8,
) -> Option<&'static str> {
    use svtav1::avif::{AvifEncoder, ChromaSubsampling, EncodeError};

    if config.chroma_subsampling != EncodeChromaSubsampling::Yuv444 || !matches!(bit_depth, 10 | 12)
    {
        return None;
    }
    let mut encoder = AvifEncoder::new()
        .with_reference(effective_svt_reference(config, bit_depth))
        .with_speed(resolved_still_preset(config))
        .with_bit_depth(bit_depth)
        .with_chroma_subsampling(ChromaSubsampling::Yuv444)
        .with_lossless(config.lossless);
    if let Some(policy) = config.svt_route_policy {
        encoder = encoder.with_policy(policy);
    }
    encoder
        .validate_configuration()
        .err()
        .map(|error| match error.error() {
            EncodeError::UnsupportedConfig(reason) => reason,
            _ => "SVT refused native 10/12-bit 4:4:4 still configuration",
        })
}

/// Encode-time twin of the `validate_for_input` depth check, both driven
/// by [`svt_rs_depth_error`].
fn reject_out_of_envelope_depth(
    bit_depth: u8,
    config: &EncoderConfig,
    mono_plane: bool,
) -> Result<()> {
    if let Some(reason) = svt_rs_depth_error(bit_depth, config.speed, mono_plane) {
        return Err(at!(Error::Unsupported(reason)));
    }
    if !mono_plane && let Some(reason) = svt_rs_444_depth_preset_error(config, bit_depth) {
        return Err(at!(Error::Unsupported(reason)));
    }
    Ok(())
}

/// One monochrome plane at the depth the stream is coded at.
enum MonoPlane<'a> {
    Eight(&'a [u8]),
    Hbd { bit_depth: u8, data: &'a [u16] },
}

/// Run one still-frame monochrome encode through the zenav1-svt pipeline.
///
/// `plane` is `stride`-strided (`stride >= width`), `width`/`height` already
/// inside the mono envelope of [`svt_rs_dims_error`] and the depth inside
/// [`svt_rs_depth_error`]. Returns the TD + sequence header + frame OBU
/// payload. Used for grayscale color items and alpha auxiliary items (both
/// are Cs400 streams).
#[expect(clippy::too_many_arguments, reason = "internal plane-encode helper")]
fn encode_mono_plane_svt(
    plane: MonoPlane<'_>,
    width: usize,
    height: usize,
    stride: usize,
    preset: i8,
    qp: u8,
    threads: usize,
    fast_decode: svtav1::avif::FastDecode,
    color_description: svtav1::pipeline::ColorDescription,
    stop: &almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
    mode: FrameMode,
) -> Result<Vec<u8>> {
    if let Some(p) = pulse {
        p.check().map_err(|e| at!(Error::from(e)))?;
    }
    let w = u32::try_from(width).map_err(|_| at!(Error::Encode("width exceeds u32".into())))?;
    let h = u32::try_from(height).map_err(|_| at!(Error::Encode("height exceeds u32".into())))?;
    let rc = svtav1::pipeline::RcConfig {
        mode: svtav1::pipeline::RcMode::Cqp,
        qp,
        ..svtav1::pipeline::RcConfig::default()
    };
    let mut pipeline = svtav1::pipeline::EncodePipeline::new_with_preset(
        w,
        h,
        svtav1::avif::NativePreset::new(preset)
            .ok_or_else(|| at!(Error::InvalidParameters("invalid native preset".into())))?,
        rc,
        0,
        1,
    )
    .with_fast_decode(fast_decode);
    if preset < -1 {
        pipeline = pipeline.with_reference(svtav1::avif::SvtReference::Ratchet);
    }
    pipeline.bit_depth = match plane {
        MonoPlane::Eight(_) => 8,
        MonoPlane::Hbd { bit_depth, .. } => bit_depth,
    };
    pipeline.color_description = color_description;
    // Cooperative cancellation inside the pipeline (SB-cadence polling) —
    // backend-seam obligation 3: a capability the backend accepts must be
    // threaded through in the same change.
    pipeline = mode.configure(pipeline);
    pipeline = match pulse {
        Some(p) if stop.may_stop() => {
            pipeline.with_stop(almost_enough::OrStop::new(stop.clone(), p.clone()))
        }
        Some(p) => pipeline.with_stop(p.clone()),
        None => pipeline.with_stop(stop.clone()),
    };
    // Bounded tile-parallel threading (byte-inert — tiles reassemble in
    // order; inert on today's single-tile frames but wired so a future
    // tile knob inherits the caller's thread budget). 0 = auto.
    pipeline.thread_count = threads;

    let payload = match plane {
        // The u8 pipeline reads a tight `stride`-strided plane; make it
        // tight when the caller's buffer is padded.
        MonoPlane::Eight(plane) => {
            if stride == width {
                pipeline.try_encode_frame(plane, width)
            } else {
                let mut tight = Vec::with_capacity(width * height);
                for row in plane.chunks(stride).take(height) {
                    tight.extend_from_slice(&row[..width]);
                }
                pipeline.try_encode_frame(&tight, width)
            }
        }
        // The hbd entry point takes the stride itself.
        MonoPlane::Hbd { data, .. } => pipeline.try_encode_frame_hbd(data, stride),
    }
    .map_err(map_svt_encode_error)?;
    if let Some(p) = pulse {
        use zencodec::how_far::ProgressExt as _;
        p.step(1).map_err(|e| at!(Error::from(e)))?;
    }
    Ok(payload)
}

/// Tight colour planes; subsampling is selected by the validated config.
enum ColorPlanes {
    Eight {
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
    },
    Hbd {
        bit_depth: u8,
        y: Vec<u16>,
        u: Vec<u16>,
        v: Vec<u16>,
    },
}

impl ColorPlanes {
    fn bit_depth(&self) -> u8 {
        match self {
            ColorPlanes::Eight { .. } => 8,
            ColorPlanes::Hbd { bit_depth, .. } => *bit_depth,
        }
    }

    /// Full-resolution 8- or 10-bit planes. Identity maps RGB to G/B/R;
    /// YCbCr uses BT.601 at the requested output range.
    fn convert_444<P: crate::yuv_convert::ForwardPixel>(
        rgb: &[P],
        stride: usize,
        width: usize,
        height: usize,
        bit_depth: u8,
        config: &EncoderConfig,
    ) -> Self {
        if bit_depth == 8 {
            let mut y = vec![0u8; width * height];
            let mut u = vec![0u8; width * height];
            let mut v = vec![0u8; width * height];
            if config.color_model == EncodeColorModel::Rgb {
                for row in 0..height {
                    for col in 0..width {
                        let (r, g, b) = rgb[row * stride + col].rgb_u8_exact();
                        let i = row * width + col;
                        y[i] = g;
                        u[i] = b;
                        v[i] = r;
                    }
                }
            } else {
                crate::yuv_convert::rgbx_to_yuv444(
                    rgb,
                    stride,
                    width,
                    height,
                    svt_yuv_range(config),
                    crate::yuv_convert::YuvMatrix::Bt601,
                    &mut y,
                    &mut u,
                    &mut v,
                );
            }
            ColorPlanes::Eight { y, u, v }
        } else {
            let mut y = vec![0u16; width * height];
            let mut u = vec![0u16; width * height];
            let mut v = vec![0u16; width * height];
            if config.color_model == EncodeColorModel::Rgb {
                for row in 0..height {
                    for col in 0..width {
                        let (r, g, b) = rgb[row * stride + col].rgb_u16_scaled(bit_depth);
                        let i = row * width + col;
                        y[i] = g;
                        u[i] = b;
                        v[i] = r;
                    }
                }
            } else {
                crate::yuv_convert::rgbx_to_yuv444_u16(
                    rgb,
                    stride,
                    width,
                    height,
                    bit_depth,
                    svt_yuv_range(config),
                    crate::yuv_convert::YuvMatrix::Bt601,
                    &mut y,
                    &mut u,
                    &mut v,
                );
            }
            ColorPlanes::Hbd { bit_depth, y, u, v }
        }
    }

    /// RGB(A) of any source depth -> 4:2:0 at `bit_depth` (8, 10, or 12)
    /// through the depth-generic BT.601 f32 recipe. At 8 bits from an 8-bit
    /// source the entry points use the dedicated `rgb8_to_yuv420` /
    /// `rgba8_to_yuv420` kernels instead (byte-identical output to the
    /// 8-bit-only seam); this path serves 10/12-bit output and 16-bit input.
    fn convert<P: crate::yuv_convert::ForwardPixel>(
        rgb: &[P],
        stride: usize,
        width: usize,
        height: usize,
        bit_depth: u8,
        config: &EncoderConfig,
    ) -> Self {
        let cw = width.div_ceil(2);
        let ch = height.div_ceil(2);
        let mut y = vec![0u16; width * height];
        let mut u = vec![0u16; cw * ch];
        let mut v = vec![0u16; cw * ch];
        crate::yuv_convert::rgbx_to_yuv420_u16(
            rgb,
            stride,
            width,
            height,
            bit_depth,
            svt_yuv_range(config),
            crate::yuv_convert::YuvMatrix::Bt601,
            &mut y,
            &mut u,
            &mut v,
        );
        if bit_depth == 8 {
            // Quantized at 8 bits by the kernel; narrow the container.
            let narrow = |p: Vec<u16>| p.into_iter().map(|s| s as u8).collect();
            ColorPlanes::Eight {
                y: narrow(y),
                u: narrow(u),
                v: narrow(v),
            }
        } else {
            ColorPlanes::Hbd { bit_depth, y, u, v }
        }
    }
}

/// Run one still-frame colour encode through the zenav1-svt pipeline
/// at the planes' depth. Returns the TD + sequence header + frame OBU
/// payload.
#[expect(
    clippy::too_many_arguments,
    reason = "shared color pipeline configuration"
)]
fn encode_color_svt(
    planes: &ColorPlanes,
    width: usize,
    height: usize,
    config: &EncoderConfig,
    color_primaries: u8,
    transfer_characteristics: u8,
    stop: &almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
    mode: FrameMode,
) -> Result<Vec<u8>> {
    if let Some(p) = pulse {
        p.check().map_err(|e| at!(Error::from(e)))?;
    }
    let w = u32::try_from(width).map_err(|_| at!(Error::Encode("width exceeds u32".into())))?;
    let h = u32::try_from(height).map_err(|_| at!(Error::Encode("height exceeds u32".into())))?;
    let qp = if config.lossless {
        0
    } else {
        quality_to_qp_gated(config.quality)
    };
    let rc = svtav1::pipeline::RcConfig {
        mode: svtav1::pipeline::RcMode::Cqp,
        qp,
        ..svtav1::pipeline::RcConfig::default()
    };
    // hierarchical_levels 0 + intra_period 1: single still key frame with a
    // reduced still-picture sequence header (the AvifEncoder pattern).
    let native = resolved_still_preset(config);
    let is_444 = config.chroma_subsampling == EncodeChromaSubsampling::Yuv444;
    let reference = effective_svt_reference(config, planes.bit_depth());
    let mut pipeline = svtav1::pipeline::EncodePipeline::new_with_preset(w, h, native, rc, 0, 1)
        .with_reference(reference)
        .with_chroma_format(Some(if is_444 {
            svtav1::pipeline::ChromaFormat::Yuv444
        } else {
            svtav1::pipeline::ChromaFormat::Yuv420
        }))
        .with_fast_decode(config.svt_fast_decode);
    apply_svt_params(&mut pipeline, config);
    pipeline.enhancements = config.svt_route_enhancements;
    pipeline.film_grain = config.svt_film_grain.clone();
    if let Some(svtav1::avif::EncodingPolicy::SvtParity(policy_ref)) = config.svt_route_policy {
        policy_ref
            .validate_hdr_config(&pipeline.hdr)
            .map_err(|e| at!(Error::InvalidParameters(e.into())))?;
    }
    validate_superres_dimensions(config, w, h).map_err(|reason| at!(Error::Unsupported(reason)))?;
    if let Some(denom) = config.svt.superres {
        pipeline = pipeline.with_superres(denom);
    }
    pipeline.bit_depth = planes.bit_depth();
    pipeline.color_description = svtav1::pipeline::ColorDescription {
        color_primaries,
        transfer_characteristics,
        matrix_coefficients: coded_matrix_coefficients(config),
        full_range: svt_full_range(config),
    };
    pipeline = mode.configure(pipeline);
    pipeline = match pulse {
        Some(p) if stop.may_stop() => {
            pipeline.with_stop(almost_enough::OrStop::new(stop.clone(), p.clone()))
        }
        Some(p) => pipeline.with_stop(p.clone()),
        None => pipeline.with_stop(stop.clone()),
    };
    // Caller's thread budget (see encode_mono_plane_svt for semantics).
    pipeline.thread_count = config.threads.unwrap_or(0);

    // TD + sequence header + frame OBUs, muxed verbatim (module docs).
    let payload = match planes {
        ColorPlanes::Eight { y, u, v } => {
            if is_444 {
                pipeline.try_encode_frame_444(y, u, v, width)
            } else {
                pipeline.try_encode_frame_420(y, u, v, width)
            }
        }
        ColorPlanes::Hbd { y, u, v, .. } => {
            if is_444 {
                pipeline.try_encode_frame_444_hbd(y, u, v, width)
            } else {
                pipeline.try_encode_frame_420_hbd(y, u, v, width)
            }
        }
    }
    .map_err(map_svt_encode_error)?;
    if let Some(p) = pulse {
        use zencodec::how_far::ProgressExt as _;
        p.step(1).map_err(|e| at!(Error::from(e)))?;
    }
    Ok(payload)
}

/// Build the AVIF muxer with the config's container-level metadata applied
/// (EXIF/XMP/ICC, rotation/mirror, HDR metadata, CICP).
fn build_aviffy(
    config: &EncoderConfig,
    color_primaries: u8,
    transfer_characteristics: u8,
    matrix_coefficients: zenavif_serialize::constants::MatrixCoefficients,
    monochrome: bool,
    bit_depth: u8,
) -> zenavif_serialize::Aviffy {
    let mut aviffy = zenavif_serialize::Aviffy::new();
    let full_chroma = !monochrome && config.chroma_subsampling == EncodeChromaSubsampling::Yuv444;
    let seq_profile = if bit_depth == 12 {
        2
    } else {
        u8::from(full_chroma)
    };
    aviffy
        .set_strict_payload_agreement(true)
        .set_seq_profile(seq_profile)
        .set_chroma_subsampling((!full_chroma, !full_chroma))
        .set_monochrome(monochrome)
        .set_full_color_range(svt_full_range(config))
        .set_color_primaries(cicp_to_serialize_primaries(color_primaries))
        .set_transfer_characteristics(cicp_to_serialize_transfer(transfer_characteristics))
        .set_matrix_coefficients(matrix_coefficients);
    if let Some(ref exif) = config.exif {
        aviffy.set_exif(exif.clone());
    }
    if let Some(ref xmp) = config.xmp {
        aviffy.set_xmp(xmp.clone());
    }
    if let Some(ref icc) = config.icc_profile {
        aviffy.set_icc_profile(icc.clone());
    }
    if let Some(angle) = config.rotation {
        aviffy.set_rotation(angle);
    }
    if let Some(axis) = config.mirror {
        aviffy.set_mirror(axis);
    }
    if let Some((max_cll, max_fall)) = config.content_light_level {
        aviffy.set_content_light_level(max_cll, max_fall);
    }
    if let Some(md) = config.mastering_display {
        aviffy.set_mastering_display(
            md.primaries,
            md.white_point,
            md.max_luminance,
            md.min_luminance,
        );
    }
    aviffy
}

/// Mux a colour payload (and optional alpha payload) into an AVIF file
/// with the config's container-level metadata.
/// Coded pixels shared by still-item and animation-track serialization.
struct CodedSvtFrame {
    color: Vec<u8>,
    alpha: Option<Vec<u8>>,
    width: u32,
    height: u32,
    bit_depth: u8,
    color_primaries: u8,
    transfer_characteristics: u8,
    monochrome: bool,
}

impl CodedSvtFrame {
    fn mux_still(self, config: &EncoderConfig) -> Result<EncodedImage> {
        let mut aviffy = build_aviffy(
            config,
            self.color_primaries,
            self.transfer_characteristics,
            if self.monochrome {
                zenavif_serialize::constants::MatrixCoefficients::Unspecified
            } else if config.color_model == EncodeColorModel::Rgb {
                zenavif_serialize::constants::MatrixCoefficients::Rgb
            } else {
                zenavif_serialize::constants::MatrixCoefficients::Bt601
            },
            self.monochrome,
            self.bit_depth,
        );
        if config.square_pixels {
            aviffy.set_pixel_aspect_ratio(1, 1);
        }
        crate::encoder::mux_gain_map(config, &mut aviffy)?;
        aviffy.set_premultiplied_alpha(
            self.alpha.is_some()
                && config.alpha_color_mode == crate::EncodeAlphaMode::Premultiplied,
        );
        let avif_file = aviffy
            .try_to_vec(
                &self.color,
                self.alpha.as_deref(),
                self.width,
                self.height,
                self.bit_depth,
            )
            .map_err(|e| crate::encoder::map_encode_error(e, "AVIF serialization failed"))?;
        Ok(EncodedImage {
            color_byte_size: self.color.len(),
            alpha_byte_size: self.alpha.as_ref().map_or(0, Vec::len),
            avif_file,
        })
    }
}

#[derive(Clone, Copy)]
enum FrameMode {
    Still,
    Sequence { framerate: f64 },
}
impl FrameMode {
    fn configure(
        self,
        mut pipeline: svtav1::pipeline::EncodePipeline,
    ) -> svtav1::pipeline::EncodePipeline {
        if let Self::Sequence { framerate } = self {
            pipeline = pipeline.with_image_sequence();
            pipeline.rc_config.framerate = framerate;
        }
        pipeline
    }
}

#[expect(clippy::too_many_arguments, reason = "coded frame construction")]
fn coded_frame(
    color: Vec<u8>,
    alpha: Option<Vec<u8>>,
    width: usize,
    height: usize,
    bit_depth: u8,
    color_primaries: u8,
    transfer_characteristics: u8,
    monochrome: bool,
) -> Result<CodedSvtFrame> {
    let width = u32::try_from(width).map_err(|_| at!(Error::Encode("width exceeds u32".into())))?;
    let height =
        u32::try_from(height).map_err(|_| at!(Error::Encode("height exceeds u32".into())))?;
    Ok(CodedSvtFrame {
        color,
        alpha,
        width,
        height,
        bit_depth,
        color_primaries,
        transfer_characteristics,
        monochrome,
    })
}

/// Exact 8 -> `bit_depth` (10 or 12) sample scaling
/// (`round(v * ((1 << bit_depth) - 1) / 255)`) for alpha and gray planes
/// widened to a high-bit-depth Cs400 stream.
#[inline]
fn widen_8_to_hbd(v: u8, bit_depth: u8) -> u16 {
    let max = (1u32 << bit_depth) - 1;
    ((u32::from(v) * max + 127) / 255) as u16
}

/// Encode an 8-bit RGB image to AVIF via the zenav1-svt backend.
///
/// See the module docs for scope and constraints. Cancellation is checked
/// at the seam's phase boundaries (pre-conversion, pre-encode, pre-mux)
/// AND inside the pipeline itself: the token handed to `pipeline.stop` is
/// polled at superblock cadence by the encode loops at the pinned rev.
fn encode_rgb8_frame(
    img: ImgRef<'_, Rgb<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
    mode: FrameMode,
) -> Result<CodedSvtFrame> {
    stop.check().map_err(|e| at!(Error::from(e)))?;
    reject_unsupported_config(config, false)?;

    let width = img.width();
    let height = img.height();
    reject_out_of_envelope_dims(width, height, config, false)?;
    let bit_depth = effective_bit_depth(config, false);
    reject_out_of_envelope_depth(bit_depth, config, false)?;

    // The conversion range matches the sequence header and the AVIF colr box.
    let planes = if config.chroma_subsampling == EncodeChromaSubsampling::Yuv444 {
        ColorPlanes::convert_444(img.buf(), img.stride(), width, height, bit_depth, config)
    } else if bit_depth == 8 {
        let cw = width.div_ceil(2);
        let ch = height.div_ceil(2);
        let mut y = vec![0u8; width * height];
        let mut u = vec![0u8; cw * ch];
        let mut v = vec![0u8; cw * ch];
        crate::yuv_convert::rgb8_to_yuv420(
            img.buf(),
            img.stride(),
            width,
            height,
            svt_yuv_range(config),
            crate::yuv_convert::YuvMatrix::Bt601,
            &mut y,
            &mut u,
            &mut v,
        );
        ColorPlanes::Eight { y, u, v }
    } else {
        ColorPlanes::convert(img.buf(), img.stride(), width, height, bit_depth, config)
    };

    // ---- zenav1-svt still-frame encode -----------------------------------
    stop.check().map_err(|e| at!(Error::from(e)))?;
    let color_primaries = config.color_primaries.unwrap_or(DEFAULT_COLOR_PRIMARIES);
    let transfer_characteristics = config
        .transfer_characteristics
        .unwrap_or(DEFAULT_TRANSFER_CHARACTERISTICS);
    let av1_payload = encode_color_svt(
        &planes,
        width,
        height,
        config,
        color_primaries,
        transfer_characteristics,
        &stop,
        pulse,
        mode,
    )?;

    // ---- AVIF container --------------------------------------------------
    stop.check().map_err(|e| at!(Error::from(e)))?;
    coded_frame(
        av1_payload,
        None,
        width,
        height,
        bit_depth,
        color_primaries,
        transfer_characteristics,
        false,
    )
}

/// CICP "unspecified" code point — what the alpha auxiliary stream signals
/// (an alpha plane has no colorimetry; readers ignore its CICP per MIAF).
const CICP_UNSPECIFIED: u8 = 2;

/// Colour description for a Cs400 alpha stream (no colorimetry).
fn alpha_color_description() -> svtav1::pipeline::ColorDescription {
    svtav1::pipeline::ColorDescription {
        color_primaries: CICP_UNSPECIFIED,
        transfer_characteristics: CICP_UNSPECIFIED,
        matrix_coefficients: CICP_UNSPECIFIED,
        full_range: true,
    }
}

/// Encode a colour 4:2:0 payload plus a Cs400 alpha payload — the
/// shared tail of the RGBA entry points. `alpha` is a tight plane at
/// `bit_depth` (8 or 10).
#[expect(clippy::too_many_arguments, reason = "internal color+alpha helper")]
fn encode_rgba_planes_svt(
    planes: &ColorPlanes,
    alpha: MonoPlane<'_>,
    width: usize,
    height: usize,
    config: &EncoderConfig,
    stop: &almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
    mode: FrameMode,
) -> Result<CodedSvtFrame> {
    stop.check().map_err(|e| at!(Error::from(e)))?;
    let alpha_qp = if config.lossless {
        0
    } else {
        quality_to_qp_gated(crate::encoder::effective_alpha_quality(config))
    };
    let preset = speed_to_svt_preset(config.speed);
    let color_primaries = config.color_primaries.unwrap_or(DEFAULT_COLOR_PRIMARIES);
    let transfer_characteristics = config
        .transfer_characteristics
        .unwrap_or(DEFAULT_TRANSFER_CHARACTERISTICS);
    let color_payload = encode_color_svt(
        planes,
        width,
        height,
        config,
        color_primaries,
        transfer_characteristics,
        stop,
        pulse,
        mode,
    )?;

    stop.check().map_err(|e| at!(Error::from(e)))?;
    let alpha_payload = encode_mono_plane_svt(
        alpha,
        width,
        height,
        width,
        preset as i8,
        alpha_qp,
        config.threads.unwrap_or(0),
        config.svt_fast_decode,
        alpha_color_description(),
        stop,
        pulse,
        mode,
    )?;

    // ---- AVIF container (color item + auxl alpha item) -------------------
    stop.check().map_err(|e| at!(Error::from(e)))?;
    coded_frame(
        color_payload,
        Some(alpha_payload),
        width,
        height,
        planes.bit_depth(),
        color_primaries,
        transfer_characteristics,
        false,
    )
}

/// Encode an 8-bit RGBA image to AVIF via the zenav1-svt backend.
///
/// Color travels exactly like [`encode_rgb8_svt_rs`] (4:2:0 BT.601 full
/// range); the straight (non-premultiplied) alpha plane is encoded as a
/// separate monochrome (Cs400) still and muxed as an `auxl` auxiliary item.
/// Alpha quality follows the [`crate::EncoderConfig::alpha_quality`]
/// contract (falls back to the color quality).
fn encode_rgba8_frame(
    img: ImgRef<'_, rgb::Rgba<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
    mode: FrameMode,
) -> Result<CodedSvtFrame> {
    stop.check().map_err(|e| at!(Error::from(e)))?;
    reject_unsupported_config(config, false)?;

    let width = img.width();
    let height = img.height();
    // The alpha plane is a Cs400 stream with matching depth and dimensions.
    reject_out_of_envelope_dims(width, height, config, true)?;
    let bit_depth = effective_bit_depth(config, false);
    reject_out_of_envelope_depth(bit_depth, config, true)?;

    // ---- RGBA -> YUV 4:2:0 color + tight alpha plane --------------------
    // Same forward kernel as the RGB path (alpha ignored here — it rides
    // as its own Cs400 stream below), so RGB and RGBA encodes of the same
    // pixels produce byte-identical color payloads by construction.
    stop.check().map_err(|e| at!(Error::from(e)))?;
    // Associate color samples before color conversion whenever the container
    // signals premultiplied alpha (`prem`), matching AOM and Zenravif.
    let associated = crate::encoder::associated_color(
        img,
        config.alpha_color_mode,
        &stop,
        crate::encoder::associate_u8,
    )?;
    let (buf, stride) = match associated.as_deref() {
        Some(buf) => (buf, width),
        None => (*img.buf(), img.stride()),
    };
    let planes = if config.chroma_subsampling == EncodeChromaSubsampling::Yuv444 {
        ColorPlanes::convert_444(buf, stride, width, height, bit_depth, config)
    } else if bit_depth == 8 {
        let cw = width.div_ceil(2);
        let ch = height.div_ceil(2);
        let mut y = vec![0u8; width * height];
        let mut u = vec![0u8; cw * ch];
        let mut v = vec![0u8; cw * ch];
        crate::yuv_convert::rgba8_to_yuv420(
            buf,
            stride,
            width,
            height,
            svt_yuv_range(config),
            crate::yuv_convert::YuvMatrix::Bt601,
            &mut y,
            &mut u,
            &mut v,
        );
        ColorPlanes::Eight { y, u, v }
    } else {
        ColorPlanes::convert(buf, stride, width, height, bit_depth, config)
    };
    if bit_depth == 8 {
        let mut alpha = Vec::with_capacity(width * height);
        for row in img.rows() {
            alpha.extend(row.iter().map(|px| px.a));
        }
        encode_rgba_planes_svt(
            &planes,
            MonoPlane::Eight(&alpha),
            width,
            height,
            config,
            &stop,
            pulse,
            mode,
        )
    } else {
        let mut alpha = Vec::with_capacity(width * height);
        for row in img.rows() {
            alpha.extend(row.iter().map(|px| widen_8_to_hbd(px.a, bit_depth)));
        }
        encode_rgba_planes_svt(
            &planes,
            MonoPlane::Hbd {
                bit_depth,
                data: &alpha,
            },
            width,
            height,
            config,
            &stop,
            pulse,
            mode,
        )
    }
}

/// Encode a 16-bit RGB image to a 10-bit (profile 0, 4:2:0) AVIF via the
/// zenav1-svt backend (issue #33).
///
/// Input values are full u16 range (0–65535) in the image's own transfer
/// function; the RGB → YCbCr conversion runs at 10-bit precision from the
/// 16-bit source and the u16 planes are handed to the port's native
/// `try_encode_frame_420_hbd`. [`crate::EncodeBitDepth::Eight`] codes an
/// 8-bit stream from the same conversion.
fn encode_rgb16_frame(
    img: ImgRef<'_, Rgb<u16>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
    mode: FrameMode,
) -> Result<CodedSvtFrame> {
    stop.check().map_err(|e| at!(Error::from(e)))?;
    reject_unsupported_config(config, true)?;

    let width = img.width();
    let height = img.height();
    reject_out_of_envelope_dims(width, height, config, false)?;
    let bit_depth = effective_bit_depth(config, true);
    reject_out_of_envelope_depth(bit_depth, config, false)?;

    stop.check().map_err(|e| at!(Error::from(e)))?;
    let planes = if config.chroma_subsampling == EncodeChromaSubsampling::Yuv444 {
        ColorPlanes::convert_444(img.buf(), img.stride(), width, height, bit_depth, config)
    } else {
        ColorPlanes::convert(img.buf(), img.stride(), width, height, bit_depth, config)
    };

    stop.check().map_err(|e| at!(Error::from(e)))?;
    let color_primaries = config.color_primaries.unwrap_or(DEFAULT_COLOR_PRIMARIES);
    let transfer_characteristics = config
        .transfer_characteristics
        .unwrap_or(DEFAULT_TRANSFER_CHARACTERISTICS);
    let av1_payload = encode_color_svt(
        &planes,
        width,
        height,
        config,
        color_primaries,
        transfer_characteristics,
        &stop,
        pulse,
        mode,
    )?;

    stop.check().map_err(|e| at!(Error::from(e)))?;
    coded_frame(
        av1_payload,
        None,
        width,
        height,
        bit_depth,
        color_primaries,
        transfer_characteristics,
        false,
    )
}

/// Encode a 16-bit RGBA image to a 10-bit AVIF via the zenav1-svt backend
/// (issue #33): colour as [`encode_rgb16_svt_rs`], the alpha plane scaled
/// to 10 bits (`scale_from_u16`) as a Cs400 `auxl` item at every speed.
fn encode_rgba16_frame(
    img: ImgRef<'_, rgb::Rgba<u16>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
    mode: FrameMode,
) -> Result<CodedSvtFrame> {
    stop.check().map_err(|e| at!(Error::from(e)))?;
    reject_unsupported_config(config, true)?;

    let width = img.width();
    let height = img.height();
    reject_out_of_envelope_dims(width, height, config, true)?;
    let bit_depth = effective_bit_depth(config, true);
    reject_out_of_envelope_depth(bit_depth, config, true)?;

    stop.check().map_err(|e| at!(Error::from(e)))?;
    let associated = crate::encoder::associated_color(
        img,
        config.alpha_color_mode,
        &stop,
        crate::encoder::associate_u16,
    )?;
    let (buf, stride) = match associated.as_deref() {
        Some(buf) => (buf, width),
        None => (*img.buf(), img.stride()),
    };
    let planes = if config.chroma_subsampling == EncodeChromaSubsampling::Yuv444 {
        ColorPlanes::convert_444(buf, stride, width, height, bit_depth, config)
    } else {
        ColorPlanes::convert(buf, stride, width, height, bit_depth, config)
    };
    if bit_depth == 8 {
        let mut alpha = Vec::with_capacity(width * height);
        for row in img.rows() {
            alpha.extend(row.iter().map(|px| crate::convert::narrow_to_u8(px.a)));
        }
        encode_rgba_planes_svt(
            &planes,
            MonoPlane::Eight(&alpha),
            width,
            height,
            config,
            &stop,
            pulse,
            mode,
        )
    } else {
        let mut alpha = Vec::with_capacity(width * height);
        for row in img.rows() {
            alpha.extend(
                row.iter()
                    .map(|px| crate::convert::scale_from_u16(px.a, bit_depth)),
            );
        }
        encode_rgba_planes_svt(
            &planes,
            MonoPlane::Hbd {
                bit_depth,
                data: &alpha,
            },
            width,
            height,
            config,
            &stop,
            pulse,
            mode,
        )
    }
}

/// Encode an 8-bit grayscale image to a monochrome (Cs400) AVIF via the
/// zenav1-svt backend — the same still-frame mono pipeline the alpha plane
/// uses, muxed as a monochrome color item. [`crate::EncodeBitDepth::Ten`]
/// widens to a 10-bit Cs400 stream at every speed.
#[cfg(feature = "encode-mono")]
fn encode_gray8_frame(
    img: ImgRef<'_, u8>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
    mode: FrameMode,
) -> Result<CodedSvtFrame> {
    stop.check().map_err(|e| at!(Error::from(e)))?;
    reject_unsupported_config_inner(config, false, true)?;

    let width = img.width();
    let height = img.height();
    // Grayscale uses the shared Cs400 depth and dimension checks.
    reject_out_of_envelope_dims(width, height, config, true)?;
    let bit_depth = effective_bit_depth(config, false);
    reject_out_of_envelope_depth(bit_depth, config, true)?;

    stop.check().map_err(|e| at!(Error::from(e)))?;
    let qp = if config.lossless {
        0
    } else {
        quality_to_qp_gated(config.quality)
    };
    let preset = resolved_still_preset(config).value();
    let color_primaries = config.color_primaries.unwrap_or(DEFAULT_COLOR_PRIMARIES);
    let transfer_characteristics = config
        .transfer_characteristics
        .unwrap_or(DEFAULT_TRANSFER_CHARACTERISTICS);
    let color_description = svtav1::pipeline::ColorDescription {
        color_primaries,
        transfer_characteristics,
        // Monochrome streams carry no chroma; matrix is unspecified.
        matrix_coefficients: CICP_UNSPECIFIED,
        full_range: svt_full_range(config),
    };

    let studio_u8 = |v: u8| (16 + (u16::from(v) * 219 + 127) / 255) as u8;
    let studio_hbd = |v: u8| {
        let sh = u32::from(bit_depth - 8);
        (16u32 << sh) as u16 + ((u32::from(v) * (219u32 << sh) + 127) / 255) as u16
    };
    let av1_payload = if bit_depth == 8 {
        let limited = (!color_description.full_range)
            .then(|| img.pixels().map(studio_u8).collect::<Vec<_>>());
        let (samples, stride) = limited
            .as_deref()
            .map_or((*img.buf(), img.stride()), |p| (p, width));
        encode_mono_plane_svt(
            MonoPlane::Eight(samples),
            width,
            height,
            stride,
            preset,
            qp,
            config.threads.unwrap_or(0),
            config.svt_fast_decode,
            color_description,
            &stop,
            pulse,
            mode,
        )?
    } else {
        let mut wide = Vec::with_capacity(width * height);
        for row in img.rows() {
            wide.extend(row.iter().map(|&v| {
                if color_description.full_range {
                    widen_8_to_hbd(v, bit_depth)
                } else {
                    studio_hbd(v)
                }
            }));
        }
        encode_mono_plane_svt(
            MonoPlane::Hbd {
                bit_depth,
                data: &wide,
            },
            width,
            height,
            width,
            preset,
            qp,
            config.threads.unwrap_or(0),
            config.svt_fast_decode,
            color_description,
            &stop,
            pulse,
            mode,
        )?
    };

    stop.check().map_err(|e| at!(Error::from(e)))?;
    coded_frame(
        av1_payload,
        None,
        width,
        height,
        bit_depth,
        color_primaries,
        transfer_characteristics,
        true,
    )
}

#[cfg(feature = "encode-mono")]
pub(crate) fn encode_gray_codes(
    codes: &[u16],
    width: usize,
    height: usize,
    bit_depth: u8,
    config: &EncoderConfig,
    stop: &almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    let mut narrow = Vec::new();
    let plane = if bit_depth == 8 {
        narrow
            .try_reserve_exact(codes.len())
            .map_err(|_| at!(Error::OutOfMemory))?;
        narrow.extend(codes.iter().map(|&c| c as u8));
        MonoPlane::Eight(&narrow)
    } else {
        MonoPlane::Hbd {
            bit_depth,
            data: codes,
        }
    };
    let qp = if config.lossless {
        0
    } else {
        quality_to_qp_gated(config.quality)
    };
    let preset = resolved_still_preset(config).value();
    let color_primaries = config.color_primaries.unwrap_or(DEFAULT_COLOR_PRIMARIES);
    let transfer_characteristics = config
        .transfer_characteristics
        .unwrap_or(DEFAULT_TRANSFER_CHARACTERISTICS);
    let color = encode_mono_plane_svt(
        plane,
        width,
        height,
        width,
        preset,
        qp,
        config.threads.unwrap_or(0),
        config.svt_fast_decode,
        svtav1::pipeline::ColorDescription {
            color_primaries,
            transfer_characteristics,
            matrix_coefficients: CICP_UNSPECIFIED,
            full_range: svt_full_range(config),
        },
        stop,
        pulse,
        FrameMode::Still,
    )?;
    coded_frame(
        color,
        None,
        width,
        height,
        bit_depth,
        color_primaries,
        transfer_characteristics,
        true,
    )?
    .mux_still(config)
}

pub(crate) fn encode_rgb8_svt_rs_with_pulse(
    img: ImgRef<'_, Rgb<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    encode_rgb8_frame(img, config, stop, pulse, FrameMode::Still)?.mux_still(config)
}

pub(crate) fn encode_rgba8_svt_rs_with_pulse(
    img: ImgRef<'_, rgb::Rgba<u8>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    encode_rgba8_frame(img, config, stop, pulse, FrameMode::Still)?.mux_still(config)
}

pub(crate) fn encode_rgb16_svt_rs_with_pulse(
    img: ImgRef<'_, Rgb<u16>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    encode_rgb16_frame(img, config, stop, pulse, FrameMode::Still)?.mux_still(config)
}

pub(crate) fn encode_rgba16_svt_rs_with_pulse(
    img: ImgRef<'_, rgb::Rgba<u16>>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    encode_rgba16_frame(img, config, stop, pulse, FrameMode::Still)?.mux_still(config)
}

#[cfg(feature = "encode-mono")]
pub(crate) fn encode_gray8_svt_rs_with_pulse(
    img: ImgRef<'_, u8>,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<EncodedImage> {
    encode_gray8_frame(img, config, stop, pulse, FrameMode::Still)?.mux_still(config)
}

#[cfg(test)]
mod tests {
    use super::speed_to_svt_preset;

    #[test]
    fn still_mux_preserves_serializer_trace() {
        let frame = super::CodedSvtFrame {
            color: vec![0],
            alpha: None,
            width: 64,
            height: 64,
            bit_depth: 9,
            color_primaries: 1,
            transfer_characteristics: 1,
            monochrome: true,
        };
        let err = frame.mux_still(&crate::EncoderConfig::new()).unwrap_err();
        assert!(
            matches!(err.error(), crate::Error::Encode(msg) if msg.starts_with("AVIF serialization failed: "))
        );
        assert_eq!(err.crate_info().unwrap().name(), "zenavif-serialize");
        assert!(err.frame_count() >= 2);
        assert_eq!(
            err.frames().last().unwrap().location().unwrap().file(),
            file!()
        );
    }

    #[test]
    fn svt_error_preserves_trace_and_classification() {
        use crate::Error;
        use svtav1::pipeline::{EncodeError, EncodePipeline, RcConfig};
        use zencodec::errors::{CategorizedError, ErrorCategory, InternalKind};

        let mut pipeline = EncodePipeline::new(64, 64, 6, RcConfig::default(), 0, 1);
        let upstream = pipeline
            .try_encode_frame(&[], 64)
            .unwrap_err()
            .at()
            .at_str("luma");
        let origin = upstream.crate_info().unwrap();
        assert_eq!(origin.name(), "zenav1-svt-encoder");
        let locations: Vec<_> = upstream.frames().map(|f| f.location()).collect();
        let mapped = super::map_svt_encode_error(upstream);
        assert!(matches!(mapped.error(), Error::Encode(msg) if msg.contains("64x64")));
        assert_eq!(
            mapped.category(),
            ErrorCategory::Internal(InternalKind::Dependency)
        );
        assert!(std::ptr::eq(mapped.crate_info().unwrap(), origin));
        assert_eq!(mapped.frame_count(), locations.len() + 1);
        assert!(
            mapped
                .frames()
                .take(locations.len())
                .map(|f| f.location())
                .eq(locations)
        );
        assert!(mapped.contexts().any(|c| c.as_text() == Some("luma")));
        let boundary = mapped.frames().last().unwrap();
        assert_eq!(boundary.location().unwrap().file(), file!());
        assert!(
            boundary
                .contexts()
                .any(|c| c.as_crate_info().is_some_and(|i| i.name() == "zenavif"))
        );

        let reason = enough::StopReason::TimedOut;
        for (error, expected) in [
            (EncodeError::Cancelled(reason), Error::Cancelled(reason)),
            (
                EncodeError::AllocFailed {
                    requested_bytes: 64,
                    context: "plane",
                },
                Error::OutOfMemory,
            ),
            (
                EncodeError::UnsupportedConfig("policy"),
                Error::Unsupported("policy"),
            ),
        ] {
            let mapped = super::map_svt_encode_error(whereat::at(error));
            assert_eq!(mapped.category(), expected.category());
            assert_eq!(mapped.error().to_string(), expected.to_string());
        }
    }

    /// Pin the mirrored speed→preset mapping to the upstream boundary
    /// values (svtav1 avif.rs `speed_to_preset_boundaries`).
    #[test]
    fn speed_to_preset_matches_upstream_boundaries() {
        assert_eq!(speed_to_svt_preset(1), 0);
        // 9, NOT 13: C remaps every all-intra preset above M9 down to M9
        // (enc_handle.c:4416-4419), so upstream's own
        // `speed_to_preset_boundaries` asserts 9 here. This assertion read
        // 13 until 2026-09-01 — a drifted mirror, byte-neutral but it made
        // speeds 7..=10 look distinct when they encode identically.
        assert_eq!(speed_to_svt_preset(10), 9);
        assert_eq!(speed_to_svt_preset(5), 6);
        // The whole M9 class, spelled out: these four speeds are ONE encode.
        for s in [7u8, 8, 9, 10] {
            assert_eq!(speed_to_svt_preset(s), 9, "speed {s} must resolve to M9");
        }
        // Monotonic across the whole range.
        let mut prev = 0u8;
        for s in 1..=10u8 {
            let p = speed_to_svt_preset(s);
            assert!(p >= prev, "not monotonic at speed {s}");
            prev = p;
        }
    }

    /// `SvtParams::resolved` transcribes the port's
    /// `HdrForkConfig::apply_tune_overrides`. The sweep planner uses the
    /// transcription (so a cell resolves without an encode), so the two
    /// must not drift: drive the REAL port config through the REAL
    /// override and compare field by field, at a qp on each side of the
    /// tune-IQ `max_tx_size` switch.
    // `SvtParams` is #[non_exhaustive], so Default + field assignment is the
    // only spelling available — same reason `KnobProbe::apply` carries this.
    #[allow(clippy::field_reassign_with_default)]
    #[test]
    fn resolved_matches_the_port_tune_overrides() {
        for tune in [0u8, 1, 2, 3, 4] {
            for qp in [10u8, 45, 46, 63] {
                let mut ours = crate::svt_params::SvtParams::default();
                ours.tune = tune;
                let ours = ours.resolved(qp);

                let mut theirs = svtav1::pipeline::HdrForkConfig::mainline();
                theirs.tune = tune;
                theirs.apply_tune_overrides(qp);

                assert_eq!(
                    ours.enable_qm, theirs.enable_qm,
                    "tune {tune} qp {qp}: enable_qm"
                );
                assert_eq!(
                    ours.min_qm_level, theirs.min_qm_level,
                    "tune {tune} qp {qp}: qm_min"
                );
                assert_eq!(
                    ours.max_qm_level, theirs.max_qm_level,
                    "tune {tune} qp {qp}: qm_max"
                );
                assert_eq!(
                    ours.sharpness, theirs.sharpness,
                    "tune {tune} qp {qp}: sharpness"
                );
                assert_eq!(
                    ours.enable_variance_boost, theirs.enable_variance_boost,
                    "tune {tune} qp {qp}: variance boost"
                );
                assert_eq!(
                    ours.variance_boost_strength, theirs.variance_boost_strength,
                    "tune {tune} qp {qp}: vb strength"
                );
                assert_eq!(
                    ours.max_tx_size, theirs.max_tx_size,
                    "tune {tune} qp {qp}: max_tx_size"
                );
                assert_eq!(
                    ours.force_screen_content_mode, theirs.screen_content_mode,
                    "tune {tune} qp {qp}: screen_content_mode"
                );
            }
        }
    }

    /// The seam's historical behaviour IS `SvtParams::default()`: applying
    /// the default set must leave the pipeline's `hdr` at the port's own
    /// mainline default and its tiles at 0/0, so a caller that never
    /// touches `with_svt_params` encodes byte-identically to before the
    /// knob axis existed.
    #[test]
    fn svt_params_default_leaves_the_pipeline_at_mainline() {
        let rc = svtav1::pipeline::RcConfig {
            mode: svtav1::pipeline::RcMode::Cqp,
            qp: 35,
            ..svtav1::pipeline::RcConfig::default()
        };
        let mut pipeline =
            svtav1::pipeline::EncodePipeline::new(64, 64, 6, rc, 0, 1).with_chroma_420(true);
        let before = pipeline.hdr.clone();
        super::apply_svt_params(&mut pipeline, &crate::EncoderConfig::new());
        assert_eq!(pipeline.hdr, before, "default SvtParams must be inert");
        assert_eq!(pipeline.hdr, svtav1::pipeline::HdrForkConfig::mainline());
        assert_eq!((pipeline.tile_cols_log2, pipeline.tile_rows_log2), (0, 0));
    }
}

/// Sol P1 #1: explicit tuning survives a reference with its own defaults.
#[cfg(test)]
mod ratchet_override_tests {
    use super::{effective_svt_reference, resolved_svt_hdr};
    use crate::svt_params::SvtTuning;
    use crate::{Av1Backend, EncodeBitDepth, EncodeChromaSubsampling, EncoderConfig};
    use svtav1::avif::SvtReference;
    use svtav1::pipeline::HdrForkConfig;

    /// 10-bit 4:4:4 at speed 4 selects Ratchet.
    fn ratchet(tuning: SvtTuning) -> EncoderConfig {
        EncoderConfig::new()
            .backend(Av1Backend::Zenav1Svt)
            .bit_depth(EncodeBitDepth::Ten)
            .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
            .speed(4)
            .with_svt_tuning(tuning)
    }

    #[test]
    fn explicit_mainline_values_override_ratchet_defaults() {
        let native = HdrForkConfig::ratchet();
        // Preconditions: Ratchet's defaults differ from the values set below.
        assert!(native.enable_variance_boost && native.enable_qm);
        assert_eq!(native.sharpness, 1);
        assert!(native.ac_bias > 0.0);

        let untuned = ratchet(SvtTuning::new());
        assert_eq!(effective_svt_reference(&untuned, 10), SvtReference::Ratchet);
        let hdr = resolved_svt_hdr(&untuned, SvtReference::Ratchet);
        assert!(
            hdr.enable_variance_boost && hdr.enable_qm,
            "untuned keeps Ratchet"
        );

        let off = ratchet(
            SvtTuning::new()
                .variance_boost(None)
                .quantization_matrices(None)
                .sharpness(0)
                .ac_bias(0.0),
        );
        let hdr = resolved_svt_hdr(&off, SvtReference::Ratchet);
        assert!(!hdr.enable_variance_boost, "explicit boost off");
        assert!(!hdr.enable_qm, "explicit QM off");
        assert_eq!(hdr.sharpness, 0, "explicit sharpness 0");
        assert_eq!(hdr.ac_bias.to_bits(), 0f64.to_bits(), "explicit AC bias 0");
    }

    #[test]
    fn octile_alone_keeps_ratchet_boost_and_its_own_identity() {
        let octile = ratchet(SvtTuning::new().variance_octile(6));
        let hdr = resolved_svt_hdr(&octile, SvtReference::Ratchet);
        assert!(
            hdr.enable_variance_boost,
            "octile alone must not disable boost"
        );
        assert_eq!(hdr.variance_octile, 6);
        let fp = crate::encode_fingerprint::fingerprint;
        assert_ne!(fp(&octile), fp(&ratchet(SvtTuning::new())));
        assert_ne!(
            fp(&octile),
            fp(&ratchet(SvtTuning::new().variance_boost(None)))
        );
    }

    #[test]
    fn mainline_identities_ignore_intent_bits() {
        // Explicitly asking for the Mainline value codes the same bytes on
        // Mainline, so it must share the untuned identity.
        let mainline = |t| {
            EncoderConfig::new()
                .backend(Av1Backend::Zenav1Svt)
                .with_svt_tuning(t)
        };
        let fp = crate::encode_fingerprint::fingerprint;
        assert_eq!(
            fp(&mainline(
                SvtTuning::new().sharpness(0).variance_boost(None)
            )),
            fp(&mainline(SvtTuning::new()))
        );
        assert_ne!(
            fp(&mainline(SvtTuning::new().sharpness(-3))),
            fp(&mainline(SvtTuning::new()))
        );
    }

    #[test]
    fn twelve_bit_444_fingerprints_resolve_ratchet_and_distinguish_overrides() {
        let ratchet12 = |tuning: SvtTuning| {
            EncoderConfig::new()
                .backend(Av1Backend::Zenav1Svt)
                .bit_depth(EncodeBitDepth::Twelve)
                .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
                .speed(4)
                .with_svt_tuning(tuning)
        };
        let untuned = ratchet12(SvtTuning::new());
        assert_eq!(effective_svt_reference(&untuned, 12), SvtReference::Ratchet);
        let mainline_overrides = ratchet12(
            SvtTuning::new()
                .sharpness(0)
                .variance_boost(None)
                .quantization_matrices(None)
                .ac_bias(0.0),
        );
        let fp = crate::encode_fingerprint::fingerprint;
        assert_ne!(
            fp(&untuned),
            fp(&mainline_overrides),
            "12-bit 4:4:4 untuned (Ratchet) must not collide with explicit Mainline overrides"
        );
        assert_ne!(
            fp(&ratchet12(SvtTuning::new().variance_octile(6))),
            fp(&ratchet12(
                SvtTuning::new().variance_octile(6).variance_boost(None)
            )),
            "12-bit 4:4:4 octile alone must not collide with variance_boost off"
        );
    }
}
