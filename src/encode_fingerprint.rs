//! Canonical encoder-state identity shared by operating points and sweep cells.
//!
//! The caller supplies the same input and job context when comparing digests.
//! Preserve archived sweep digests where the existing encoding is unambiguous.
//! Hash new or previously omitted state with tagged extensions.

use crate::encode_plan::{quality_to_quantizer, speed_derived};
use crate::encoder::{EncodeBitDepth, EncodeChromaSubsampling, EncodeColorModel, EncoderConfig};

struct Fnv(u64);
impl Fnv {
    fn new() -> Self {
        Fnv(0xcbf2_9ce4_8422_2325)
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    fn u8(&mut self, v: u8) {
        self.write(&[v]);
    }
    fn u16(&mut self, v: u16) {
        self.write(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.write(&v.to_le_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.write(&v.to_bits().to_le_bytes());
    }
    fn opt_u8(&mut self, v: Option<u8>) {
        match v {
            None => self.u8(0xff),
            Some(x) => {
                self.u8(1);
                self.u8(x);
            }
        }
    }
    fn bytes_opt(&mut self, v: Option<&[u8]>) {
        match v {
            None => self.u8(0),
            Some(b) => {
                self.u8(1);
                self.u64(b.len() as u64);
                self.write(b);
            }
        }
    }
}

#[cfg(any(feature = "__expert", all(test, feature = "encode-svt-only")))]
pub(crate) fn fingerprint(config: &EncoderConfig) -> u64 {
    fingerprint_inner(config, true, config.bit_depth, false, false)
}

pub(crate) fn fingerprint_for_input(config: &EncoderConfig, input: crate::PlanInput) -> u64 {
    let depth = match config.coded_bit_depth_bits(input.input_is_16bit) {
        8 => EncodeBitDepth::Eight,
        10 => EncodeBitDepth::Ten,
        12 => EncodeBitDepth::Twelve,
        _ => config.bit_depth,
    };
    fingerprint_inner(config, input.input_has_alpha, depth, false, false)
}

pub(crate) fn fingerprint_for_still(
    config: &EncoderConfig,
    source: crate::backend_router::StillInput,
) -> u64 {
    let input = source.plan_input();
    let depth = match config.coded_bit_depth_bits(input.input_is_16bit) {
        8 => EncodeBitDepth::Eight,
        10 => EncodeBitDepth::Ten,
        12 => EncodeBitDepth::Twelve,
        _ => config.bit_depth,
    };
    let zenravif_16bit_identity = !source.is_monochrome()
        && input.input_is_16bit
        && !matches!(
            config.backend,
            crate::Av1Backend::Zenav1Svt | crate::Av1Backend::Zenav1Aom
        )
        && config.pixel_range != Some(crate::EncodePixelRange::Limited)
        && config.color_model != EncodeColorModel::Rgb;
    fingerprint_inner(
        config,
        input.input_has_alpha,
        depth,
        source.is_monochrome(),
        zenravif_16bit_identity,
    )
}

fn fingerprint_inner(
    config: &EncoderConfig,
    has_alpha: bool,
    depth: EncodeBitDepth,
    monochrome: bool,
    zenravif_16bit_identity: bool,
) -> u64 {
    use crate::Av1Backend;

    let mut h = Fnv::new();
    #[allow(deprecated)]
    h.u8(match config.backend {
        Av1Backend::Zenravif => 0,
        Av1Backend::Svtav1 => 1,
        Av1Backend::Zenav1Svt => 2,
        Av1Backend::Zenav1Aom => 3,
    });
    let zenravif = !matches!(
        config.backend,
        Av1Backend::Zenav1Svt | Av1Backend::Zenav1Aom
    );
    let lossless = config.lossless_effective();
    let quantizer = quality_to_quantizer(config.quality);
    let alpha_quantizer = if has_alpha {
        quality_to_quantizer(crate::encoder::effective_alpha_quality(config))
    } else {
        quantizer
    };
    if zenravif {
        h.u8(if lossless { 0 } else { quantizer });
        h.u8(if lossless { 0 } else { alpha_quantizer });
    }
    h.u8(u8::from(lossless));

    #[cfg(feature = "encode-svt-only")]
    if config.backend == Av1Backend::Zenav1Svt {
        hash_svt(&mut h, config, has_alpha, depth);
    }
    #[cfg(feature = "zenav1-aom-encode")]
    if config.backend == Av1Backend::Zenav1Aom {
        hash_aom(&mut h, config, has_alpha);
    }

    h.u8(match depth {
        EncodeBitDepth::Eight => 0,
        EncodeBitDepth::Ten => 1,
        // Auto still depends on the input. A caller with concrete input
        // information resolves the depth before hashing.
        EncodeBitDepth::Auto => 2,
        EncodeBitDepth::Twelve => 3,
    });
    h.u8(match config.color_model {
        EncodeColorModel::YCbCr => 0,
        EncodeColorModel::Rgb => 1,
    });
    h.u8(match config.chroma_subsampling {
        EncodeChromaSubsampling::Yuv444 => 0,
        EncodeChromaSubsampling::Yuv420 => 1,
        EncodeChromaSubsampling::Yuv422 => 2,
    });
    #[cfg(feature = "zenav1-aom-encode")]
    if config.backend == Av1Backend::Zenav1Aom {
        // Unlike Zenravif and SVT, AOM uses narrow range by default for YCbCr.
        h.u8(u8::from(crate::encoder_aom::wants_full_range(config)));
    } else {
        hash_pixel_range(&mut h, config);
    }
    #[cfg(not(feature = "zenav1-aom-encode"))]
    hash_pixel_range(&mut h, config);

    h.u8(match has_alpha.then_some(config.alpha_color_mode) {
        Some(crate::EncodeAlphaMode::UnassociatedDirty) => 1,
        Some(crate::EncodeAlphaMode::Premultiplied) => 2,
        _ => 0,
    });

    h.u8(u8::from(config.qm_effective()));
    let vaq = config.vaq_active();
    h.u8(u8::from(vaq));
    if vaq {
        h.f64(config.vaq_strength_effective());
    }
    h.u8(u8::from(config.tune_still_image_effective()));
    h.f64(config.seg_boost_effective());
    h.u8(u8::from(config.trellis_effective()));

    if zenravif {
        hash_zenravif_speed(&mut h, config, quantizer, alpha_quantizer);
    }

    // Keep explicit Zenravif requests, including zero. Auto can use a
    // different pool and the adapter can fit explicit counts to job limits.
    // SVT lowers None and zero identically. AOM does not use this field.
    let threads = match (config.backend, config.threads) {
        (Av1Backend::Zenav1Svt, Some(0)) | (Av1Backend::Zenav1Aom, _) => None,
        (_, threads) => threads,
    };
    h.u64(threads.map_or(u64::MAX, |t| t as u64));

    hash_metadata(&mut h, config);
    if monochrome {
        h.bytes_opt(Some(b"still-monochrome-v1"));
    }
    if zenravif_16bit_identity {
        h.bytes_opt(Some(b"zenravif-16bit-identity-v1"));
    }
    h.0
}

fn hash_pixel_range(h: &mut Fnv, config: &EncoderConfig) {
    h.u8(u8::from(
        config.pixel_range == Some(crate::EncodePixelRange::Limited),
    ));
}

fn hash_zenravif_speed(h: &mut Fnv, config: &EncoderConfig, quantizer: u8, alpha_quantizer: u8) {
    let speed = config.speed_effective();
    h.u8(speed);
    let lossless = config.lossless_effective();
    #[cfg_attr(not(feature = "encode-imazen"), allow(unused_mut))]
    let mut color = speed_derived(speed, if lossless { 0 } else { quantizer });
    let alpha = speed_derived(speed, if lossless { 0 } else { alpha_quantizer });

    #[cfg(feature = "encode-imazen")]
    {
        use crate::palette_gate::PalettePreference;
        if let Some(mode @ (PalettePreference::Auto | PalettePreference::Always)) =
            config.palette_preference
        {
            h.bytes_opt(Some(b"zenravif-palette-v1"));
            h.u8(u8::from(mode == PalettePreference::Always));
        }
        if let Some(budgets) = config
            .fast_tier_budgets
            .filter(|v| *v != crate::fast_heads::FastTierBudgets::default())
        {
            h.bytes_opt(Some(b"zenravif-fast-tier-v1"));
            h.u8(budgets.tx as u8);
            h.u8(budgets.partition as u8);
        }
        let preset = color;
        let coded_q = if lossless { 0 } else { quantizer };
        crate::encode_plan::apply_overrides(&mut color, config);
        // The original table bytes are the archived spelling of the base
        // speed/qindex. Encode a filter change relative to the current
        // preset, since CDEF at s9/s10 changed after the archive was minted.
        let (cdef, lrf) = crate::encode_plan::zenravif_filter_defaults(speed, coded_q);
        color.cdef = preset.cdef ^ config.override_cdef.is_some_and(|v| v != cdef);
        color.lrf = preset.lrf ^ config.override_lrf.is_some_and(|v| v != lrf);

        // At high quality the s2–s4 RDO default also depends on image size.
        // Preserve explicit requests in a config-only key for those presets.
        let rdo = config.override_rdo_tx_decision;
        if (2..=4).contains(&speed) && coded_q < 80 {
            color.rdo_tx_decision = preset.rdo_tx_decision;
            if let Some(rdo) = rdo {
                h.bytes_opt(Some(b"zenravif-size-dependent-rdo-tx-v1"));
                h.u8(u8::from(rdo));
            }
        } else {
            let rdo_default = speed <= 1 || speed <= 4 && coded_q >= 80;
            color.rdo_tx_decision = preset.rdo_tx_decision ^ rdo.is_some_and(|v| v != rdo_default);
        }

        #[cfg(feature = "__expert")]
        {
            // Explicit expert requests stay distinct. Complex prediction,
            // in particular, also disarms a separate top-seven preset arm.
            color.partition_range = preset.partition_range;
            color.complex_prediction_modes = preset.complex_prediction_modes;
            color.fast_deblock = preset.fast_deblock;
            if let Some((min, max)) = config.override_partition_range {
                h.bytes_opt(Some(b"zenravif-expert-partition-v1"));
                h.u8(min);
                h.u8(max);
            }
            if let Some(complex) = config.override_complex_prediction_modes {
                h.bytes_opt(Some(b"zenravif-expert-prediction-v1"));
                h.u8(u8::from(complex));
            }
            if let Some(fast) = config.override_fast_deblock {
                h.bytes_opt(Some(b"zenravif-expert-deblock-v1"));
                h.u8(u8::from(fast));
            }
        }

        #[cfg(any(feature = "two-pass-butteraugli", feature = "two-pass-zensim"))]
        if ravif::FRAME_HINTS_LIVE
            && let Some(scales) = &config.sb_q_scale
        {
            h.bytes_opt(Some(b"zenravif-sb-q-scale-v1"));
            h.u64(scales.len() as u64);
            for scale in scales {
                h.write(&scale.to_bits().to_le_bytes());
            }
        }
    }

    if lossless && (quantizer != 0 || alpha_quantizer != 0) {
        // Zenravif selects its search settings before forcing coded qindex 0.
        h.bytes_opt(Some(b"zenravif-lossless-preset-quantizer-v1"));
        h.u8(quantizer);
        h.u8(alpha_quantizer);
    }
    hash_speed_derived(h, color);
    // Color overrides do not apply to the independent alpha encoder.
    hash_speed_derived(h, alpha);
}

fn hash_speed_derived(h: &mut Fnv, d: crate::encode_plan::SpeedDerived) {
    h.u8(d.partition_range.0);
    h.u8(d.partition_range.1);
    h.u8(u8::from(d.complex_prediction_modes));
    h.u8(u8::from(d.sgr_complexity_full));
    h.u8(u8::from(d.encode_bottomup));
    h.u8(u8::from(d.rdo_tx_decision));
    h.u8(u8::from(d.reduced_tx_set));
    h.u8(u8::from(d.fine_directional_intra));
    h.u8(u8::from(d.fast_deblock));
    h.u8(u8::from(d.lrf));
    h.u8(u8::from(d.cdef));
    h.u8(u8::from(d.inter_tx_split));
    h.u8(u8::from(d.tx_domain_rate));
    h.u8(u8::from(d.segmentation_complex));
    h.u8(u8::from(d.lru_on_skip));
    h.u8(d.non_square_partition_max);
    h.u16(d.min_tile_size);
}

fn hash_metadata(h: &mut Fnv, config: &EncoderConfig) {
    h.bytes_opt(config.exif.as_deref());
    h.bytes_opt(config.xmp.as_deref());
    h.bytes_opt(config.icc_profile.as_deref());
    h.opt_u8(config.rotation);
    h.opt_u8(config.mirror);
    match config.content_light_level {
        None => h.u8(0),
        Some((cll, fall)) => {
            h.u8(1);
            h.u16(cll);
            h.u16(fall);
        }
    }
    match config.mastering_display {
        None => h.u8(0),
        Some(md) => {
            h.u8(1);
            for (x, y) in md.primaries.iter().chain([&md.white_point]) {
                h.u16(*x);
                h.u16(*y);
            }
            h.u64(u64::from(md.max_luminance));
            h.u64(u64::from(md.min_luminance));
        }
    }
    h.opt_u8(config.color_primaries);
    h.opt_u8(config.transfer_characteristics);
    // The matrix comes from the color model on all available backends.
    if let Some(gm) = &config.gain_map {
        h.u8(1);
        h.bytes_opt(Some(b"gain-map-item-properties-v2"));
        h.u64(u64::from(gm.width));
        h.u64(u64::from(gm.height));
        h.u8(gm.bit_depth);
        h.u64(gm.av1_data.len() as u64);
        h.write(&gm.av1_data);
        h.u64(gm.metadata.len() as u64);
        h.write(&gm.metadata);
        if let Some((cp, tc, mc, full)) = config.gain_map_alt_colr {
            h.bytes_opt(Some(b"gain-map-alt-nclx-v1"));
            h.write(&[cp, tc, mc, u8::from(full)]);
        }
        if let Some(icc) = config.gain_map_alt_icc.as_deref() {
            h.bytes_opt(Some(b"gain-map-alt-icc-v1"));
            h.bytes_opt(Some(icc));
        }
    } else {
        h.u8(0);
    }
    if config.square_pixels {
        h.bytes_opt(Some(b"square-pixel-aspect-property-v1"));
    }
}

#[cfg(feature = "zenav1-aom-encode")]
fn hash_aom(h: &mut Fnv, config: &EncoderConfig, has_alpha: bool) {
    let (cpu_used, cq) = crate::encoder_aom::aom_resolved_identity(config);
    h.u8(cpu_used);
    h.u8(cq);
    if has_alpha && !config.lossless_effective() {
        let alpha_cq = crate::encoder_aom::quality_to_cq_level(
            crate::encoder::effective_alpha_quality(config),
        );
        if alpha_cq != i32::from(cq) {
            h.bytes_opt(Some(b"aom-alpha-cq-v1"));
            h.u8(alpha_cq as u8);
        }
    }
    let tuning = config.aom_tuning;
    if cpu_used < 5
        && (config.aom_disable_restoration == Some(true)
            || (tuning.superres.is_some() && !has_alpha))
    {
        h.bytes_opt(Some(b"aom-restoration-off-v1"));
    }
    let controls = [
        tuning.tune as u8,
        u8::from(tuning.palette),
        u8::from(tuning.intrabc),
        tuning.effective_screen_trial() as u8,
        tuning.max_partition.filter(|&p| p != 128).unwrap_or(0),
        tuning.superres.unwrap_or(0),
        u8::from(config.aom_disable_cdef && tuning.tune != crate::AomTune::Psnr),
    ];
    if controls != [0; 7] {
        h.bytes_opt(Some(b"aom-still-tuning-v1"));
        h.write(&controls);
    }
    if let Some(table) = config
        .aom_film_grain
        .as_deref()
        .filter(|table| table.apply_grain)
    {
        h.bytes_opt(Some(b"aom-film-grain-v1"));
        hash_grain_table(h, table);
    }
}

#[cfg(feature = "encode-svt-only")]
fn hash_svt(h: &mut Fnv, config: &EncoderConfig, has_alpha: bool, depth: EncodeBitDepth) {
    let (preset, qp, alpha_qp) = crate::encoder_svt_rs::svt_resolved_identity(config);
    let reference = crate::encoder_svt_rs::effective_svt_reference(
        config,
        match depth {
            EncodeBitDepth::Ten => 10,
            EncodeBitDepth::Twelve => 12,
            _ => 8,
        },
    );
    h.u8(preset as u8); // signed research -1 has the stable 0xff identity
    let auxiliary_preset = crate::encoder_svt_rs::speed_to_svt_preset(config.speed);
    if has_alpha && preset != auxiliary_preset as i8 {
        h.bytes_opt(Some(b"svt-route-native-v1"));
        // Auxiliary monochrome streams still follow the wrapper speed.
        h.u8(auxiliary_preset);
    }
    if reference != svtav1::avif::SvtReference::Mainline431 {
        h.bytes_opt(Some(b"svt-reference-v1"));
        h.bytes_opt(Some(reference.id().as_bytes()));
    }
    for enhancement in [
        svtav1::avif::ZenEnhancement::AomScreenTools,
        svtav1::avif::ZenEnhancement::DeepSearch,
    ] {
        // The native MR already runs the search ladders selected by DeepSearch.
        if config.svt_route_enhancements.contains(enhancement)
            && !(preset == -1 && enhancement == svtav1::avif::ZenEnhancement::DeepSearch)
        {
            h.bytes_opt(Some(enhancement.id().as_bytes()));
        }
    }
    if config.svt_film_grain != Default::default() {
        h.bytes_opt(Some(b"svt-film-grain-v1"));
        hash_svt_grain(h, &config.svt_film_grain);
    }
    if !config.lossless {
        match config.svt_fast_decode {
            svtav1::avif::FastDecode::Normal => {}
            svtav1::avif::FastDecode::Fast => {
                h.bytes_opt(Some(b"svt-fast-decode-fast-v1"));
            }
            svtav1::avif::FastDecode::Fastest => {
                h.bytes_opt(Some(b"svt-fast-decode-fastest-v1"));
            }
            other => {
                h.bytes_opt(Some(b"svt-fast-decode-other-v1"));
                h.u8(other.level());
            }
        }
    }
    h.u8(qp);
    h.u8(if has_alpha { alpha_qp } else { qp });
    // Hash what the encoder runs: the selected reference's defaults with the
    // caller's explicit overrides, then the tune rewrite. For Mainline this is
    // exactly the clamped params, so Mainline identities are unchanged.
    let hdr = crate::encoder_svt_rs::resolved_svt_hdr(config, reference);
    let mut actual = config.svt_params_resolved();
    actual.tune = hdr.tune;
    actual.enable_variance_boost = hdr.enable_variance_boost;
    actual.variance_boost_strength = hdr.variance_boost_strength;
    actual.variance_octile = hdr.variance_octile;
    actual.enable_qm = hdr.enable_qm;
    actual.min_qm_level = hdr.min_qm_level;
    actual.max_qm_level = hdr.max_qm_level;
    actual.sharpness = hdr.sharpness;
    actual.force_screen_content_mode = hdr.screen_content_mode;
    actual.ac_bias = hdr.ac_bias;
    actual.max_tx_size = hdr.max_tx_size;
    // Intent bits are not coding state; identical encodes share an identity.
    actual.explicit = 0;
    let mut resolved = actual.resolved(qp);
    let defaults = crate::svt_params::SvtParams::default();
    if !resolved.enable_variance_boost {
        resolved.variance_boost_strength = defaults.variance_boost_strength;
        resolved.variance_octile = defaults.variance_octile;
    }
    if !resolved.enable_qm {
        resolved.min_qm_level = defaults.min_qm_level;
        resolved.max_qm_level = defaults.max_qm_level;
    }
    if resolved != defaults {
        let r = resolved;
        h.u8(r.tune);
        h.u8(u8::from(r.enable_variance_boost));
        if r.enable_variance_boost {
            // Strengths 3 and 4 saturate to the same plan
            // (`avif.rs:806`), so they must not fingerprint apart.
            h.u8(r.variance_boost_strength.min(3));
            h.u8(r.variance_octile);
        }
        h.u8(u8::from(r.enable_qm));
        if r.enable_qm {
            h.u8(r.min_qm_level);
            h.u8(r.max_qm_level);
        }
        h.u8(r.sharpness as u8);
        h.u8(r.force_screen_content_mode.unwrap_or(0));
        if r.force_screen_content_mode == Some(0) {
            h.bytes_opt(Some(b"svt-explicit-screen-off-v1"));
        }
        h.f64(r.ac_bias);
        h.u8(r.max_tx_size);
        h.u8(r.tile_cols_log2);
        h.u8(r.tile_rows_log2);
        if let Some(denom) = r.superres {
            h.bytes_opt(Some(b"svt-superres-v1"));
            h.u8(denom);
        }
        // Research-only per-plane chroma delta-q: it changes the chroma
        // quantizers, so two cells that differ only here are different
        // encodes and must not dedup together. Hashed only when set, so
        // every cell declared before the knob keeps its fingerprint.
        if let Some((u, v)) = r.chroma_q {
            h.bytes_opt(Some(b"svt-chroma-q-v1"));
            h.u8(u as u8);
            h.u8(v as u8);
        }
    }
}

#[cfg(feature = "encode-svt-only")]
fn hash_svt_grain(h: &mut Fnv, grain: &crate::backend_router::SvtFilmGrainConfig) {
    h.u8(grain.strength());
    h.u8(u8::from(grain.denoise_apply()));
    h.u8(u8::from(grain.adaptive()));
    h.u8(u8::from(grain.ignore_ref()));
    let table = grain.table();
    h.u8(u8::from(table.is_some()));
    if let Some(table) = table {
        hash_grain_table(h, table);
    }
}

#[cfg(feature = "encode-svt-only")]
fn hash_grain_table(h: &mut Fnv, table: &crate::backend_router::SvtFilmGrainTable) {
    let crate::backend_router::SvtFilmGrainTable {
        apply_grain,
        random_seed,
        num_y_points,
        scaling_points_y,
        chroma_scaling_from_luma,
        num_cb_points,
        scaling_points_cb,
        num_cr_points,
        scaling_points_cr,
        scaling_shift,
        ar_coeff_lag,
        ar_coeffs_y,
        ar_coeffs_cb,
        ar_coeffs_cr,
        ar_coeff_shift,
        grain_scale_shift,
        cb_mult,
        cb_luma_mult,
        cb_offset,
        cr_mult,
        cr_luma_mult,
        cr_offset,
        overlap_flag,
        clip_to_restricted_range,
    } = table;
    h.u8(u8::from(*apply_grain));
    h.u16(*random_seed);
    h.u64(*num_y_points as u64);
    for point in scaling_points_y {
        for value in point {
            h.u8(*value);
        }
    }
    h.u8(u8::from(*chroma_scaling_from_luma));
    h.u64(*num_cb_points as u64);
    for point in scaling_points_cb {
        for value in point {
            h.u8(*value);
        }
    }
    h.u64(*num_cr_points as u64);
    for point in scaling_points_cr {
        for value in point {
            h.u8(*value);
        }
    }
    h.u8(*scaling_shift);
    h.u8(*ar_coeff_lag);
    for value in ar_coeffs_y {
        h.u16(*value as u16);
    }
    for value in ar_coeffs_cb {
        h.u16(*value as u16);
    }
    for value in ar_coeffs_cr {
        h.u16(*value as u16);
    }
    h.u8(*ar_coeff_shift);
    h.u8(*grain_scale_shift);
    h.u8(*cb_mult);
    h.u8(*cb_luma_mult);
    h.u16(*cb_offset);
    h.u8(*cr_mult);
    h.u8(*cr_luma_mult);
    h.u16(*cr_offset);
    h.u8(u8::from(*overlap_flag));
    h.u8(u8::from(*clip_to_restricted_range));
}

#[cfg(all(test, feature = "zenav1-aom-encode"))]
#[test]
fn aom_uses_effective_range_alpha_and_restoration() {
    use crate::{Av1Backend, EncodePixelRange};

    let base = EncoderConfig::new().backend(Av1Backend::Zenav1Aom);
    assert_eq!(
        fingerprint(&base),
        fingerprint(&base.clone().pixel_range(EncodePixelRange::Limited)),
    );
    assert_ne!(
        fingerprint(&base),
        fingerprint(&base.clone().pixel_range(EncodePixelRange::Full)),
    );
    assert_ne!(
        fingerprint(&base),
        fingerprint(&base.clone().alpha_quality(20.0)),
    );
    assert_eq!(
        fingerprint(&base),
        fingerprint(&base.clone().alpha_quality(base.quality)),
    );

    let mut no_restoration = base.clone();
    no_restoration.aom_disable_restoration = Some(true);
    assert_ne!(fingerprint(&base), fingerprint(&no_restoration));
    assert_eq!(
        fingerprint(&base.speed(6)),
        fingerprint(&no_restoration.speed(6)),
    );
}
