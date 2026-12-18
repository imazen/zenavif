//! Exercise shared search, freeze, and execution with the real AVIF encoder.

#![cfg(feature = "encode")]

#[cfg(feature = "encode-imazen")]
use zenavif::EncodeBitDepth;
use zenavif::{AvifCustomParams, AvifEncoderConfig, EncodeChromaSubsampling};
use zencodec::encode::{
    ConflictPolicy, CustomCodecParams, DecodeComplexity, Effort, EffortError, EncodeParams,
    EncodeParamsError, EncoderConfig as _, ResolutionAdjustment, ResolutionAxis, custom_params_eq,
    enumerate_dyn_operating_points_with, enumerate_operating_points_with, select_dyn_encode_params,
    select_encode_params,
};
#[cfg(feature = "encode-imazen")]
use zencodec::encode::{DynEncoderConfig, Fidelity};
use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};
use zencodec::{CodecSet, ImageFormat};
use zenpixels::{PixelFormat, PixelView, formats};

const W: u32 = 64;
const H: u32 = 48;

fn sample(channels: usize) -> Vec<u8> {
    (0..W * H)
        .flat_map(|i| {
            let (x, y) = (i % W, i / W);
            let rgb = [
                (x * 13 + y) as u8,
                (y * 11 + x) as u8,
                (i * 7) as u8,
                (i * 3) as u8,
            ];
            rgb.into_iter().take(channels)
        })
        .collect()
}

fn config() -> AvifEncoderConfig {
    let mut config = AvifEncoderConfig::new();
    *config.inner_mut() = config.inner().clone().threads(Some(1));
    config
}

/// For assertions calibrated on zenravif's native speed dial and decode tiers.
fn zenravif_config() -> AvifEncoderConfig {
    let mut config = config();
    *config.inner_mut() = config
        .inner()
        .clone()
        .backend(zenavif::Av1Backend::Zenravif);
    config
}

fn encode(config: &AvifEncoderConfig, params: &EncodeParams, pixels: PixelView<'_>) -> Vec<u8> {
    params
        .apply(config.clone())
        .unwrap()
        .encode(pixels)
        .unwrap()
        .data()
        .to_vec()
}

fn witness(name: &str, data: &[u8]) {
    if let Some(dir) = std::env::var_os("ZENAVIF_OPERATING_POINT_WITNESSES") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{name}.avif")), data).unwrap();
    }
}

#[test]
fn effort_levels_are_native_and_adaptive_uses_image_size() {
    let config = zenravif_config();
    let support = config.supported_efforts();
    assert_eq!(support.native_range(), Some([10, 1]));
    assert_eq!(support.steps().len(), 10);
    assert!(support.supports_adaptive());
    assert!(!support.supports_work_budget());
    assert!(matches!(
        config.clone().try_with_effort(Effort::Fixed(f32::NAN)),
        Err(EffortError::InvalidValue)
    ));
    assert!(matches!(
        config
            .clone()
            .try_with_effort(Effort::Work(zencodec::encode::WorkBudget::PerImage(1))),
        Err(EffortError::Unsupported)
    ));
    assert!(matches!(
        config.clone().try_with_effort(Effort::ARCHIVAL),
        Err(EffortError::Unsupported)
    ));

    let small = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let large = ImageCharacteristics::new(1024, 1024, PixelFormat::RGB8_SRGB);
    let request = Effort::adaptive(0.25);
    let adaptive = config.clone().try_with_effort(request).unwrap();
    assert_eq!(adaptive.effort(), Some(request));
    let point = adaptive.try_resolve_operating_point(&small).unwrap();
    assert_ne!(
        point.effective_native_effort(),
        adaptive
            .try_resolve_operating_point(&large)
            .unwrap()
            .effective_native_effort()
    );
    let rgba = sample(3);
    let pixels = PixelView::from_bytes(&rgba, W, H, &formats::RGB8_SRGB).unwrap();
    let expected =
        Effort::map_level_to_range(Effort::adaptive_level_for_image(0.25, &small), [10, 1]);
    assert_eq!(point.effective_native_effort(), Some(expected));
    let adaptive_avif = adaptive.encode(pixels.clone()).unwrap();
    assert_eq!(
        adaptive_avif.data(),
        encode(
            &config,
            &EncodeParams::new().with_effort(Effort::codec_specific(expected)),
            pixels
        )
    );
    witness("adaptive", adaptive_avif.data());
    #[cfg(feature = "encode-imazen")]
    assert_eq!(
        config
            .with_lossless(true)
            .supported_efforts()
            .native_range(),
        Some([8, 6])
    );
}

#[derive(Debug, PartialEq)]
struct Foreign;

impl CustomCodecParams for Foreign {
    fn format(&self) -> ImageFormat {
        ImageFormat::Png
    }
    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        custom_params_eq(self, other)
    }
}

#[test]
fn conflict_policies_and_alpha_are_checked_atomically() {
    let config = zenravif_config();
    let image = ImageCharacteristics::new(W, H, PixelFormat::RGBA8_SRGB);
    let params = EncodeParams::new()
        .with_effort(Effort::codec_specific(8))
        .with_custom(AvifCustomParams::new().with_speed(2));
    assert!(matches!(
        params.apply(config.clone()),
        Err(EncodeParamsError::Custom(_))
    ));
    for (policy, native) in [
        (ConflictPolicy::PreferStandard, 8),
        (ConflictPolicy::PreferCustom, 2),
        (ConflictPolicy::SnapToSupported, 8),
    ] {
        let point = config
            .try_resolve_operating_point_with(&params.clone().with_conflict_policy(policy), &image)
            .unwrap();
        assert_eq!(point.effective_native_effort(), Some(native));
        assert!(!point.is_exact());
        assert_eq!(point.adjustments()[0].axis(), Some(ResolutionAxis::Effort));
        assert!(matches!(
            (policy, &point.adjustments()[0]),
            (
                ConflictPolicy::PreferCustom,
                ResolutionAdjustment::StandardOverridden { .. }
            ) | (_, ResolutionAdjustment::CustomOverridden { .. })
        ));
    }
    assert_eq!(config.effort(), None);

    for policy in [ConflictPolicy::Strict, ConflictPolicy::PreferCustom] {
        let foreign = EncodeParams::new()
            .with_custom(Foreign)
            .with_conflict_policy(policy);
        assert!(matches!(
            foreign.apply(config.clone()),
            Err(EncodeParamsError::Custom(_))
        ));
    }
    for policy in [
        ConflictPolicy::PreferStandard,
        ConflictPolicy::SnapToSupported,
    ] {
        let foreign = EncodeParams::new()
            .with_custom(Foreign)
            .with_conflict_policy(policy);
        let point = config
            .try_resolve_operating_point_with(&foreign, &image)
            .unwrap();
        assert!(matches!(
            point.adjustments(),
            [ResolutionAdjustment::IgnoredForeignCustom { .. }]
        ));
    }

    let invalid = EncodeParams::new().with_alpha_quality(125.0);
    assert!(matches!(
        invalid.apply(config.clone()),
        Err(EncodeParamsError::InvalidValue {
            axis: ResolutionAxis::AlphaQuality,
            ..
        })
    ));
    let snapped = invalid.with_conflict_policy(ConflictPolicy::SnapToSupported);
    assert_eq!(
        snapped.apply(config.clone()).unwrap().alpha_quality(),
        Some(100.0)
    );
    assert!(matches!(
        config
            .try_resolve_operating_point_with(&snapped, &image)
            .unwrap()
            .adjustments(),
        [ResolutionAdjustment::Clamped {
            axis: ResolutionAxis::AlphaQuality,
            ..
        }]
    ));

    let rgb = sample(4);
    let pixels = PixelView::from_bytes(&rgb, W, H, &formats::RGBA8_SRGB).unwrap();
    let low = EncodeParams::new().with_alpha_quality(20.0);
    let high = EncodeParams::new().with_alpha_quality(90.0);
    let low_bytes = encode(&config, &low, pixels.clone());
    let high_bytes = encode(&config, &high, pixels);
    let low_file = zenavif_parse::AvifParser::from_bytes(&low_bytes).unwrap();
    let high_file = zenavif_parse::AvifParser::from_bytes(&high_bytes).unwrap();
    assert_eq!(
        low_file.primary_data().unwrap(),
        high_file.primary_data().unwrap()
    );
    assert_ne!(
        low_file.alpha_data().unwrap().unwrap(),
        high_file.alpha_data().unwrap().unwrap()
    );
    witness("alpha-low", &low_bytes);
    witness("alpha-high", &high_bytes);
}

#[cfg(feature = "encode-imazen")]
#[test]
fn decode_tiers_change_bitstreams_and_replay_through_every_entry_point() {
    let config = zenravif_config();
    let image = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let rgb = sample(3);
    let pixels = PixelView::from_bytes(&rgb, W, H, &formats::RGB8_SRGB).unwrap();
    let base = EncodeParams::new()
        .with_fidelity(Fidelity::codec_quality(40.0))
        .with_effort(Effort::codec_specific(5))
        .with_custom(
            AvifCustomParams::new()
                .with_bit_depth(EncodeBitDepth::Ten)
                .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420),
        );
    let normal = base
        .clone()
        .with_decode_complexity(DecodeComplexity::Normal);
    let unlimited = base
        .clone()
        .with_decode_complexity(DecodeComplexity::Unconstrained);
    let fast = base.clone().with_decode_complexity(DecodeComplexity::Fast);
    let fastest = base
        .clone()
        .with_decode_complexity(DecodeComplexity::Fastest);
    let resolve = |params| {
        config
            .try_resolve_operating_point_with(params, &image)
            .unwrap()
    };
    let point = resolve(&fastest);
    assert!(point.is_exact());
    assert_eq!(
        point.effective_decode_complexity(),
        DecodeComplexity::Fastest
    );
    assert_eq!(point.effective_decode_level(), Some(2));
    assert_eq!(
        point
            .resolved_custom_as::<AvifCustomParams>()
            .unwrap()
            .bit_depth(),
        Some(EncodeBitDepth::Ten)
    );
    assert!(resolve(&normal).collapses_with(&resolve(&unlimited)));
    assert!(!resolve(&normal).collapses_with(&resolve(&fast)));
    assert!(!point.collapses_with(&resolve(&fast)));
    let options = base
        .apply(config.clone())
        .unwrap()
        .supported_decode_complexities();
    assert_eq!(options.len(), 3);
    assert!(options[2].matches(DecodeComplexity::Normal));
    assert!(options[2].matches(DecodeComplexity::Unconstrained));

    let (normal_bytes, fast_bytes, fastest_bytes) = (
        encode(&config, &normal, pixels.clone()),
        encode(&config, &fast, pixels.clone()),
        encode(&config, &fastest, pixels.clone()),
    );
    assert_ne!(normal_bytes, fast_bytes);
    assert_ne!(fast_bytes, fastest_bytes);
    let parsed = zenavif_parse::AvifParser::from_bytes(&fastest_bytes).unwrap();
    let av1 = parsed.primary_metadata().unwrap();
    assert_eq!(av1.bit_depth, 10);
    assert!(av1.chroma_subsampling.horizontal && av1.chroma_subsampling.vertical);

    let replay = point.apply_to_params(&fastest);
    assert!(point.collapses_with(&resolve(&replay)));
    assert_eq!(fastest_bytes, encode(&config, &replay, pixels.clone()));
    let set = CodecSet::new().with_encoder(config.clone());
    let erased: &dyn DynEncoderConfig = &config;
    assert_eq!(
        fastest_bytes,
        erased
            .dyn_job_with(&replay)
            .unwrap()
            .encode(pixels.clone())
            .unwrap()
            .data()
    );
    assert_eq!(
        fastest_bytes,
        set.encode_job_from(erased, Some(&replay))
            .unwrap()
            .encode(pixels.clone())
            .unwrap()
            .data()
    );
    assert_eq!(
        fastest_bytes,
        set.encode_with_params(ImageFormat::Avif, &replay, pixels)
            .unwrap()
            .data()
    );
    for (name, bytes) in [
        ("normal", normal_bytes),
        ("fast", fast_bytes),
        ("fastest", fastest_bytes),
    ] {
        witness(name, &bytes);
    }
}

#[test]
fn concrete_and_erased_enumeration_and_selection_agree() {
    let config = config();
    let image = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let compute = ComputeEnvironment::default();
    let base = EncodeParams::new();
    let typed =
        enumerate_operating_points_with(&config, &base, &image, &compute, None, None).unwrap();
    let erased =
        enumerate_dyn_operating_points_with(&config, &base, &image, &compute, None, None).unwrap();
    assert!(!typed.is_empty());
    assert_eq!(typed.len(), erased.len());
    for (a, b) in typed.iter().zip(erased.iter()) {
        assert!(a.operating_point().collapses_with(b.operating_point()));
        assert_eq!(a.collapsed_pairs(), b.collapsed_pairs());
    }
    let ranked = [
        EncodeParams::new().with_effort(Effort::work(4)),
        EncodeParams::new().with_effort(Effort::codec_specific(5)),
    ];
    let typed = select_encode_params(&config, &ranked, &image, &compute, None, None).unwrap();
    let erased = select_dyn_encode_params(&config, &ranked, &image, &compute, None, None).unwrap();
    assert_eq!((typed.index(), erased.index()), (1, 1));
    assert!(
        typed
            .operating_point()
            .collapses_with(erased.operating_point())
    );
    for rejections in [typed.prior_rejections(), erased.prior_rejections()] {
        assert_eq!(rejections.len(), 1);
        assert!(matches!(
            rejections[0].encode_params_error(),
            Some(EncodeParamsError::Effort(EffortError::Unsupported))
        ));
    }
}

#[cfg(feature = "zenav1-aom-encode")]
#[test]
fn aom_restoration_stops_collapse_at_fast_presets() {
    use zenavif::Av1Backend;
    let config = config();
    let image = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let rgb = sample(3);
    let pixels = PixelView::from_bytes(&rgb, W, H, &formats::RGB8_SRGB).unwrap();
    let base = EncodeParams::new().with_custom(
        AvifCustomParams::new()
            .with_backend(Av1Backend::Zenav1Aom)
            .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420),
    );
    let low = base.clone().with_effort(Effort::codec_specific(3));
    let fast = low.clone().with_decode_complexity(DecodeComplexity::Fast);
    let fastest = low
        .clone()
        .with_decode_complexity(DecodeComplexity::Fastest);
    let resolve = |params| {
        config
            .try_resolve_operating_point_with(params, &image)
            .unwrap()
    };
    let point = resolve(&fast);
    assert_eq!(point.effective_native_effort(), Some(3));
    assert!(point.collapses_with(&resolve(&fastest)));
    let normal_bytes = encode(&config, &low, pixels.clone());
    let fast_bytes = encode(&config, &fast, pixels.clone());
    assert_ne!(normal_bytes, fast_bytes);
    assert_eq!(
        fast_bytes,
        encode(&config, &point.apply_to_params(&fast), pixels)
    );
    let high = base.with_effort(Effort::codec_specific(5));
    assert!(resolve(&high).collapses_with(&resolve(
        &high.clone().with_decode_complexity(DecodeComplexity::Fast)
    ),));
    witness("aom-normal", &normal_bytes);
    witness("aom-fast", &fast_bytes);
}

#[cfg(feature = "zenav1-svt")]
#[test]
fn svt_exposes_fast_decode_tiers_and_collapses_aliased_speeds_and_lossless() {
    use zenavif::Av1Backend;
    use zencodec::encode::Fidelity;

    // SVT disables loop restoration on frames with width or height < 64
    // (small_frame_disables_restoration), so exercise a 128x96 input where
    // Normal / Fast / Fastest produce distinct in-loop filter bitstreams.
    let (sw, sh) = (128u32, 96u32);
    let svt_rgb: Vec<u8> = (0..sw * sh)
        .flat_map(|i| {
            let (x, y) = (i % sw, i / sw);
            [(x * 13 + y) as u8, (y * 11 + x) as u8, (i * 7) as u8]
        })
        .collect();
    let config = config();
    let image = ImageCharacteristics::new(sw, sh, PixelFormat::RGB8_SRGB);
    let pixels = PixelView::from_bytes(&svt_rgb, sw, sh, &formats::RGB8_SRGB).unwrap();
    let base_no_effort = EncodeParams::new().with_custom(
        AvifCustomParams::new()
            .with_backend(Av1Backend::Zenav1Svt)
            .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420),
    );
    let base = base_no_effort
        .clone()
        .with_effort(Effort::codec_specific(5));
    let current = base.apply(config.clone()).unwrap();
    let support = current.supported_efforts();
    assert_eq!(support.steps().len(), 13);
    assert_eq!(
        support
            .steps()
            .iter()
            .filter(|step| matches!(step.effort(), Effort::Fixed(_)))
            .count(),
        7
    );
    assert_eq!(support.native_range(), Some([9, -3]));
    assert_eq!(current.supported_decode_complexities().len(), 3);
    assert!(
        current
            .clone()
            .try_with_decode_complexity(DecodeComplexity::Fast)
            .is_ok()
    );
    assert!(
        current
            .try_with_decode_complexity(DecodeComplexity::Fastest)
            .is_ok()
    );

    let resolve = |params| {
        config
            .try_resolve_operating_point_with(params, &image)
            .unwrap()
    };
    let fast_params = base.clone().with_decode_complexity(DecodeComplexity::Fast);
    let fastest_params = base
        .clone()
        .with_decode_complexity(DecodeComplexity::Fastest);
    let normal_pt = resolve(&base);
    let fast_pt = resolve(&fast_params);
    let fastest_pt = resolve(&fastest_params);
    assert_eq!(
        normal_pt.effective_decode_complexity(),
        DecodeComplexity::Unconstrained
    );
    assert_eq!(
        fast_pt.effective_decode_complexity(),
        DecodeComplexity::Fast
    );
    assert_eq!(
        fastest_pt.effective_decode_complexity(),
        DecodeComplexity::Fastest
    );
    assert!(!normal_pt.collapses_with(&fast_pt));
    assert!(!fast_pt.collapses_with(&fastest_pt));
    assert!(!normal_pt.collapses_with(&fastest_pt));

    let normal_bytes = encode(&config, &base, pixels.clone());
    let fast_bytes = encode(&config, &fast_params, pixels.clone());
    let fastest_bytes = encode(&config, &fastest_params, pixels.clone());
    assert_ne!(normal_bytes, fast_bytes);
    assert_ne!(fast_bytes, fastest_bytes);
    assert_ne!(normal_bytes, fastest_bytes);
    assert_eq!(
        fast_bytes,
        encode(
            &config,
            &fast_pt.apply_to_params(&fast_params),
            pixels.clone()
        )
    );
    assert_eq!(
        fastest_bytes,
        encode(
            &config,
            &fastest_pt.apply_to_params(&fastest_params),
            pixels.clone()
        )
    );
    witness("svt-normal", &normal_bytes);
    witness("svt-fast", &fast_bytes);
    witness("svt-fastest", &fastest_bytes);

    let lossless_base = EncodeParams::new().with_custom(
        AvifCustomParams::new()
            .with_backend(Av1Backend::Zenav1Svt)
            .with_color_model(zenavif::EncodeColorModel::Rgb)
            .with_chroma_subsampling(EncodeChromaSubsampling::Yuv444),
    );
    let lossless_normal = lossless_base.clone().with_fidelity(Fidelity::Lossless);
    let lossless_fastest = lossless_normal
        .clone()
        .with_decode_complexity(DecodeComplexity::Fastest);
    let normal_ll_pt = resolve(&lossless_normal);
    let fastest_ll_pt = resolve(&lossless_fastest);
    assert_eq!(
        fastest_ll_pt.effective_decode_complexity(),
        DecodeComplexity::Unconstrained
    );
    assert!(normal_ll_pt.collapses_with(&fastest_ll_pt));
    let by_speed = |speed| {
        let custom = base_no_effort
            .custom_as::<AvifCustomParams>()
            .unwrap()
            .clone()
            .with_speed(speed);
        config
            .try_resolve_operating_point_with(&base_no_effort.clone().with_custom(custom), &image)
            .unwrap()
    };
    assert!(by_speed(7).collapses_with(&by_speed(10)));

    // Below 64px on either axis, SVT disables loop restoration already, so
    // Fast collapses to Normal (same tier, fingerprint, and encoded bytes) while
    // Fastest still disables CDEF.
    let (mw, mh) = (32u32, 32u32);
    let small_rgb: Vec<u8> = (0..mw * mh)
        .flat_map(|i| [(i * 13) as u8, (i * 29) as u8, (i * 7) as u8])
        .collect();
    let small_image = ImageCharacteristics::new(mw, mh, PixelFormat::RGB8_SRGB);
    let small_pixels = PixelView::from_bytes(&small_rgb, mw, mh, &formats::RGB8_SRGB).unwrap();
    let small_normal_pt = config
        .try_resolve_operating_point_with(&base, &small_image)
        .unwrap();
    let small_fast_params = base.clone().with_decode_complexity(DecodeComplexity::Fast);
    let small_fast_pt = config
        .try_resolve_operating_point_with(&small_fast_params, &small_image)
        .unwrap();
    let small_fastest_params = base
        .clone()
        .with_decode_complexity(DecodeComplexity::Fastest);
    let small_fastest_pt = config
        .try_resolve_operating_point_with(&small_fastest_params, &small_image)
        .unwrap();
    assert_eq!(
        small_fast_pt.effective_decode_complexity(),
        DecodeComplexity::Unconstrained
    );
    assert!(small_normal_pt.collapses_with(&small_fast_pt));
    assert_eq!(
        encode(
            &config,
            &small_normal_pt.apply_to_params(&base),
            small_pixels.clone()
        ),
        encode(
            &config,
            &small_fast_pt.apply_to_params(&small_fast_params),
            small_pixels
        )
    );
    assert_eq!(
        small_fastest_pt.effective_decode_complexity(),
        DecodeComplexity::Fastest
    );
    assert!(!small_normal_pt.collapses_with(&small_fastest_pt));

    // Fast still presets (>= M7) also disable loop restoration already, so
    // Fast collapses to Normal while Fastest still disables CDEF.
    let fast_preset = base_no_effort
        .clone()
        .with_effort(Effort::codec_specific(8));
    let fast_preset_fast = fast_preset
        .clone()
        .with_decode_complexity(DecodeComplexity::Fast);
    let fast_preset_fastest = fast_preset
        .clone()
        .with_decode_complexity(DecodeComplexity::Fastest);
    let fp_norm_pt = resolve(&fast_preset);
    let fp_fast_pt = resolve(&fast_preset_fast);
    let fp_fastest_pt = resolve(&fast_preset_fastest);
    assert_eq!(
        fp_fast_pt.effective_decode_complexity(),
        DecodeComplexity::Unconstrained
    );
    assert!(fp_norm_pt.collapses_with(&fp_fast_pt));
    assert_eq!(
        encode(
            &config,
            &fp_norm_pt.apply_to_params(&fast_preset),
            pixels.clone()
        ),
        encode(
            &config,
            &fp_fast_pt.apply_to_params(&fast_preset_fast),
            pixels.clone(),
        )
    );
    assert_eq!(
        fp_fastest_pt.effective_decode_complexity(),
        DecodeComplexity::Fastest
    );

    // Above 360p (1280x720) at native preset 9, upstream Fast changes the
    // all-intra CDEF level from 10 to 0 while Fastest disables CDEF and
    // deblocking — so all three tiers stay distinct and produce distinct bytes.
    let (hd_w, hd_h) = (1280u32, 720u32);
    let hd_rgb: Vec<u8> = (0..hd_w * hd_h)
        .flat_map(|i| {
            let (x, y) = (i % hd_w, i / hd_w);
            [
                (x * 7 + y * 3) as u8,
                (y * 11 + x * 5) as u8,
                (i * 13) as u8,
            ]
        })
        .collect();
    let hd_image = ImageCharacteristics::new(hd_w, hd_h, PixelFormat::RGB8_SRGB);
    let hd_pixels = PixelView::from_bytes(&hd_rgb, hd_w, hd_h, &formats::RGB8_SRGB).unwrap();
    let p9 = base_no_effort
        .clone()
        .with_effort(Effort::codec_specific(9));
    let p9_fast = p9.clone().with_decode_complexity(DecodeComplexity::Fast);
    let p9_fastest = p9.clone().with_decode_complexity(DecodeComplexity::Fastest);
    let p9_norm_pt = config
        .try_resolve_operating_point_with(&p9, &hd_image)
        .unwrap();
    let p9_fast_pt = config
        .try_resolve_operating_point_with(&p9_fast, &hd_image)
        .unwrap();
    let p9_fastest_pt = config
        .try_resolve_operating_point_with(&p9_fastest, &hd_image)
        .unwrap();
    assert_eq!(
        p9_fast_pt.effective_decode_complexity(),
        DecodeComplexity::Fast
    );
    assert_eq!(
        p9_fastest_pt.effective_decode_complexity(),
        DecodeComplexity::Fastest
    );
    assert!(!p9_norm_pt.collapses_with(&p9_fast_pt));
    assert!(!p9_fast_pt.collapses_with(&p9_fastest_pt));
    let p9_norm_bytes = encode(&config, &p9, hd_pixels.clone());
    let p9_fast_bytes = encode(&config, &p9_fast, hd_pixels.clone());
    let p9_fastest_bytes = encode(&config, &p9_fastest, hd_pixels.clone());
    assert_ne!(p9_norm_bytes, p9_fast_bytes);
    assert_ne!(p9_fast_bytes, p9_fastest_bytes);
    assert_eq!(
        p9_fast_bytes,
        encode(&config, &p9_fast_pt.apply_to_params(&p9_fast), hd_pixels)
    );

    #[cfg(feature = "__expert")]
    {
        // SvtParams::tune = 5 (VMAF) keeps normal CDEF/restoration active, while
        // tune = 6 (FilmGrain) clears CDEF and restoration (collapsing Fast to
        // Normal) while keeping deblocking active until Fastest.
        let with_tune = |tune: u8| {
            let mut cfg = AvifEncoderConfig::new();
            let mut svt = cfg.inner().svt_params();
            svt.tune = tune;
            *cfg.inner_mut() = cfg
                .inner()
                .clone()
                .backend(Av1Backend::Zenav1Svt)
                .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
                .with_svt_params(svt);
            cfg
        };
        let vmaf_cfg = with_tune(5);
        // Native preset 6 keeps restoration active (so VMAF Fast differs from
        // Normal) and uses by-Q deblocking (so FilmGrain Normal differs from
        // Fastest cleanly regardless of pixel content).
        let p6 = EncodeParams::new()
            .with_effort(Effort::codec_specific(6))
            .with_fidelity(Fidelity::codec_quality(40.0));
        let vmaf_fast_pt = vmaf_cfg
            .try_resolve_operating_point_with(
                &p6.clone().with_decode_complexity(DecodeComplexity::Fast),
                &image,
            )
            .unwrap();
        assert_eq!(
            vmaf_fast_pt.effective_decode_complexity(),
            DecodeComplexity::Fast
        );
        assert_ne!(
            encode(&vmaf_cfg, &p6, pixels.clone()),
            encode(
                &vmaf_cfg,
                &p6.clone().with_decode_complexity(DecodeComplexity::Fast),
                pixels.clone(),
            )
        );

        let grain_cfg = with_tune(6);
        let grain_norm_pt = grain_cfg
            .try_resolve_operating_point_with(&p6, &image)
            .unwrap();
        let grain_fast_pt = grain_cfg
            .try_resolve_operating_point_with(
                &p6.clone().with_decode_complexity(DecodeComplexity::Fast),
                &image,
            )
            .unwrap();
        let grain_fastest_pt = grain_cfg
            .try_resolve_operating_point_with(
                &p6.clone().with_decode_complexity(DecodeComplexity::Fastest),
                &image,
            )
            .unwrap();
        assert_eq!(
            grain_fast_pt.effective_decode_complexity(),
            DecodeComplexity::Unconstrained
        );
        assert!(grain_norm_pt.collapses_with(&grain_fast_pt));
        assert_eq!(
            grain_fastest_pt.effective_decode_complexity(),
            DecodeComplexity::Fastest
        );
        assert_eq!(
            encode(&grain_cfg, &p6, pixels.clone()),
            encode(
                &grain_cfg,
                &p6.clone().with_decode_complexity(DecodeComplexity::Fast),
                pixels.clone(),
            )
        );
        assert_ne!(
            encode(&grain_cfg, &p6, pixels.clone()),
            encode(
                &grain_cfg,
                &p6.clone().with_decode_complexity(DecodeComplexity::Fastest),
                pixels.clone(),
            )
        );

        // Separate alpha stays on SVT's Mainline defaults (loop restoration enabled at
        // preset <= 6, >= 64x64), so FilmGrain + Fast must remain distinct on RGBA.
        let rgba_samples: Vec<u8> = (0..sw * sh)
            .flat_map(|i| {
                let (x, y) = (i % sw, i / sw);
                [
                    (x * 7 + y * 3) as u8,
                    (y * 11 + x * 5) as u8,
                    (i * 13) as u8,
                    ((x * 17 + y * 9) & 0xff) as u8,
                ]
            })
            .collect();
        let rgba_image = ImageCharacteristics::new(sw, sh, PixelFormat::RGBA8_SRGB);
        let rgba_pixels =
            PixelView::from_bytes(&rgba_samples, sw, sh, &formats::RGBA8_SRGB).unwrap();
        let grain_rgba_norm_pt = grain_cfg
            .try_resolve_operating_point_with(&p6, &rgba_image)
            .unwrap();
        let grain_rgba_fast_pt = grain_cfg
            .try_resolve_operating_point_with(
                &p6.clone().with_decode_complexity(DecodeComplexity::Fast),
                &rgba_image,
            )
            .unwrap();
        assert_eq!(
            grain_rgba_fast_pt.effective_decode_complexity(),
            DecodeComplexity::Fast
        );
        assert!(!grain_rgba_norm_pt.collapses_with(&grain_rgba_fast_pt));
        assert_ne!(
            encode(&grain_cfg, &p6, rgba_pixels.clone()),
            encode(
                &grain_cfg,
                &p6.with_decode_complexity(DecodeComplexity::Fast),
                rgba_pixels,
            )
        );
    }
}

#[test]
fn adaptive_point_replays_across_row_boundaries() {
    use zencodec::encode::{EncodeDeclaration, RowEncodeStart, RowEncoder};
    use zenpixels::PixelRect;

    let config = config();
    let samples = sample(3);
    let pixels = PixelView::from_bytes(&samples, W, H, &formats::RGB8_SRGB).unwrap();
    let params = EncodeParams::new().with_effort(Effort::adaptive(0.25));
    let image = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let point = config
        .try_resolve_operating_point_with(&params, &image)
        .unwrap();
    let frozen = point.apply_to_params(&params);
    let set = CodecSet::new().with_encoder(config.clone());
    let mut rows = set
        .row_start(ImageFormat::Avif)
        .with_params(frozen)
        .start(&EncodeDeclaration::new(W, H, PixelFormat::RGB8_SRGB))
        .unwrap();
    for (y, height) in [(0, 13), (13, H - 13)] {
        rows.push_rows(pixels.crop(PixelRect::new(0, y, W, height)).unwrap())
            .unwrap();
    }
    let output = rows.finish().unwrap();
    assert_eq!(output.data(), encode(&config, &params, pixels));
    witness("rows", output.data());
}

#[cfg(feature = "encode-imazen")]
#[test]
fn measured_costs_apply_to_the_calibrated_photo_shape() {
    use zencodec::estimate::ContentClass;

    let config = zenravif_config();
    let params = EncodeParams::new()
        .with_fidelity(Fidelity::codec_quality(40.0))
        .with_effort(Effort::codec_specific(5))
        .with_decode_complexity(DecodeComplexity::Fastest)
        .with_custom(
            AvifCustomParams::new().with_chroma_subsampling(EncodeChromaSubsampling::Yuv420),
        );
    let image = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let point = config
        .try_resolve_operating_point_with(
            &params,
            &image.clone().with_content_class(ContentClass::Photo),
        )
        .unwrap();
    assert_eq!(point.decode_cost(), Some(2.7));
    assert_eq!(point.relative_file_size(), Some(0.997));
    let graphic = config
        .try_resolve_operating_point_with(&params, &image.with_content_class(ContentClass::Graphic))
        .unwrap();
    assert_eq!(graphic.decode_cost(), None);
    assert_eq!(graphic.relative_file_size(), None);
    assert!(point.collapses_with(&graphic));
}

#[cfg(feature = "__expert")]
#[test]
fn sweep_and_operating_points_agree_over_resolved_settings() {
    use zenavif::{EncodePixelRange, expert::InternalParams, sweep::fingerprint};

    let config = zenravif_config();
    let image = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    for effort in [
        Effort::fixed(0.0),
        Effort::fixed(0.5),
        Effort::adaptive(0.35),
        Effort::codec_specific(3),
    ] {
        for tier in [
            DecodeComplexity::Normal,
            DecodeComplexity::Unconstrained,
            DecodeComplexity::Fast,
            DecodeComplexity::Fastest,
        ] {
            for quality in [30.0, 87.0] {
                for (depth, chroma, range, threads) in [
                    (
                        EncodeBitDepth::Eight,
                        EncodeChromaSubsampling::Yuv444,
                        EncodePixelRange::Full,
                        1,
                    ),
                    (
                        EncodeBitDepth::Ten,
                        EncodeChromaSubsampling::Yuv420,
                        EncodePixelRange::Limited,
                        2,
                    ),
                ] {
                    let params = EncodeParams::new()
                        .with_effort(effort)
                        .with_decode_complexity(tier)
                        .with_fidelity(Fidelity::codec_quality(quality))
                        .with_custom(
                            AvifCustomParams::new()
                                .with_bit_depth(depth)
                                .with_chroma_subsampling(chroma)
                                .with_pixel_range(range)
                                .with_threads(threads),
                        );
                    let point = config
                        .try_resolve_operating_point_with(&params, &image)
                        .unwrap();
                    let expected_speed = match effort {
                        Effort::CodecSpecific(speed) => speed,
                        Effort::Adaptive(base) => Effort::map_level_to_range(
                            Effort::adaptive_level_for_image(base, &image),
                            [10, 1],
                        ),
                        Effort::Fixed(level) => Effort::map_level_to_range(level, [10, 1]),
                        _ => unreachable!(),
                    };
                    assert_eq!(point.effective_native_effort(), Some(expected_speed));
                    let configured = params.apply(config.clone()).unwrap();
                    let mut filters = InternalParams::default();
                    if matches!(tier, DecodeComplexity::Fast | DecodeComplexity::Fastest) {
                        filters.lrf = Some(false);
                    }
                    let native = configured
                        .inner()
                        .clone()
                        .speed(expected_speed as u8)
                        .with_cdef((tier == DecodeComplexity::Fastest).then_some(false))
                        .with_internal_params(filters);
                    assert_eq!(
                        point.resolved_fingerprint(),
                        Some(fingerprint(&native)),
                        "{effort:?} {tier:?} q{quality} {depth:?} {chroma:?} {range:?}",
                    );
                    assert_eq!(
                        config
                            .try_resolve_operating_point_with(
                                &point.apply_to_params(&params),
                                &image
                            )
                            .unwrap()
                            .resolved_fingerprint(),
                        point.resolved_fingerprint(),
                    );
                }
            }
        }
    }
}

#[cfg(feature = "__expert")]
#[test]
fn expert_speed_overrides_are_distinct_from_the_shared_base_digest() {
    use zenavif::{expert::InternalParams, sweep::fingerprint};

    let image = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let mut config = zenravif_config();
    *config.inner_mut() = config.inner().clone().bit_depth(EncodeBitDepth::Eight);
    let base = config.try_resolve_operating_point(&image).unwrap();
    assert_eq!(
        base.resolved_fingerprint(),
        Some(fingerprint(config.inner()))
    );

    let mut partition = InternalParams::default();
    partition.partition_range = Some((4, 16));
    let mut prediction = InternalParams::default();
    prediction.complex_prediction_modes = Some(false);
    let mut deblock = InternalParams::default();
    deblock.fast_deblock = Some(false);
    let mut restoration = InternalParams::default();
    restoration.lrf = Some(true);
    let mut digests = std::collections::HashSet::from([base.resolved_fingerprint().unwrap()]);
    for params in [partition, prediction, deblock, restoration] {
        let mut overridden = config.clone();
        *overridden.inner_mut() = config.inner().clone().with_internal_params(params);
        let native = fingerprint(overridden.inner());
        assert!(digests.insert(native));
        assert_eq!(
            overridden
                .try_resolve_operating_point(&image)
                .unwrap()
                .resolved_fingerprint(),
            Some(native),
        );
    }
}

#[cfg(feature = "zenav1-svt")]
#[test]
fn svt_native_research_points_are_discoverable_executable_and_replayable() {
    let config = config();
    let input = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let rgb = sample(3);
    let pixels = PixelView::from_bytes(&rgb, W, H, &formats::RGB8_SRGB).unwrap();
    let base = EncodeParams::new().with_custom(
        AvifCustomParams::new()
            .with_backend(zenavif::Av1Backend::Zenav1Svt)
            .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420),
    );
    let support = base.apply(config.clone()).unwrap().supported_efforts();
    let native: Vec<_> = support
        .steps()
        .iter()
        .filter_map(|step| step.native_effort())
        .collect();
    assert_eq!(native, (-3..=9).rev().collect::<Vec<_>>());
    for (preset, expected_archival) in [(-3, true), (-2, true), (-1, true), (5, false)] {
        let step = support
            .steps()
            .iter()
            .find(|step| step.native_effort() == Some(preset))
            .unwrap();
        assert_eq!(step.is_archival(), expected_archival);
        let params = base.clone().with_effort(step.effort());
        let resolved = config
            .try_resolve_operating_point_with(&params, &input)
            .unwrap();
        assert_eq!(resolved.effective_native_effort(), Some(preset));
        let bytes = encode(&config, &params, pixels.clone());
        let replay = resolved.apply_to_params(&EncodeParams::new());
        assert!(
            encode(&config, &replay, pixels.clone()) == bytes,
            "native preset {preset} must replay byte-for-byte"
        );
        let replay_point = config
            .try_resolve_operating_point_with(&replay, &input)
            .unwrap();
        assert!(resolved.collapses_with(&replay_point));
        witness(&format!("svt-native-{preset}"), &bytes);
    }

    // Wrapper speed 4 lowers to M4. Using it as a proxy for native M5 used
    // to make Strict accept two conflicting controls.
    let custom = base
        .custom_as::<AvifCustomParams>()
        .unwrap()
        .clone()
        .with_speed(4);
    let conflicting = base
        .with_custom(custom)
        .with_effort(Effort::codec_specific(5));
    assert!(matches!(
        conflicting.apply(config),
        Err(EncodeParamsError::Custom(_))
    ));
}

#[cfg(feature = "zenav1-svt")]
#[test]
fn svt_vmaf_and_film_grain_profiles_replay_as_typed_tunes() {
    let template = config();
    let input = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let rgb = sample(3);
    let pixels = PixelView::from_bytes(&rgb, W, H, &formats::RGB8_SRGB).unwrap();
    for (name, tune) in [
        ("vmaf", zenavif::SvtTune::Vmaf),
        ("film-grain-tune", zenavif::SvtTune::FilmGrain),
    ] {
        let params = EncodeParams::new()
            .with_custom(
                AvifCustomParams::new()
                    .with_backend(zenavif::Av1Backend::Zenav1Svt)
                    .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420)
                    .with_svt_tune(tune),
            )
            .with_effort(Effort::codec_specific(0));
        let selected = params.apply(template.clone()).unwrap();
        assert_eq!(selected.inner().svt_tuning().tune_value(), tune);
        let point = template
            .try_resolve_operating_point_with(&params, &input)
            .unwrap();
        let bytes = encode(&template, &params, pixels.clone());
        let replay = point.apply_to_params(&EncodeParams::new());
        assert!(
            encode(&template, &replay, pixels.clone()) == bytes,
            "{name}"
        );
        witness(name, &bytes);
    }
}

#[cfg(all(feature = "encode-imazen", feature = "zenav1-aom-encode"))]
#[test]
fn aom_lossless_receipt_keeps_the_selected_cpu_used() {
    let template = config();
    let input = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let rgb = sample(3);
    let pixels = PixelView::from_bytes(&rgb, W, H, &formats::RGB8_SRGB).unwrap();
    let params = EncodeParams::new()
        .with_custom(
            AvifCustomParams::new()
                .with_backend(zenavif::Av1Backend::Zenav1Aom)
                .with_chroma_subsampling(EncodeChromaSubsampling::Yuv444)
                .with_color_model(zenavif::EncodeColorModel::Rgb),
        )
        .with_fidelity(Fidelity::Lossless)
        .with_effort(Effort::codec_specific(0));
    let point = template
        .try_resolve_operating_point_with(&params, &input)
        .unwrap();
    assert_eq!(point.effective_native_effort(), Some(0));
    let bytes = encode(&template, &params, pixels.clone());
    let replay = point.apply_to_params(&EncodeParams::new());
    assert!(encode(&template, &replay, pixels) == bytes);
    witness("aom-lossless-cpu0", &bytes);
}

#[cfg(feature = "zenav1-aom-encode")]
#[test]
fn tuned_aom_cdef_is_removed_only_at_the_fastest_decode_tier() {
    use zenavif::{AomStillTuning, AomTune, Av1Backend};
    let config = config();
    let image = ImageCharacteristics::new(W, H, PixelFormat::RGB8_SRGB);
    let rgb = sample(3);
    let pixels = PixelView::from_bytes(&rgb, W, H, &formats::RGB8_SRGB).unwrap();
    let base = EncodeParams::new()
        .with_effort(Effort::codec_specific(6))
        .with_custom(
            AvifCustomParams::new()
                .with_backend(Av1Backend::Zenav1Aom)
                .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420)
                .with_aom_tuning(AomStillTuning::new().with_tune(AomTune::Iq)),
        );
    let fast = base.clone().with_decode_complexity(DecodeComplexity::Fast);
    let fastest = base
        .clone()
        .with_decode_complexity(DecodeComplexity::Fastest);
    let resolve = |params| {
        config
            .try_resolve_operating_point_with(params, &image)
            .unwrap()
    };
    let normal_point = resolve(&base);
    let fast_point = resolve(&fast);
    let fastest_point = resolve(&fastest);
    assert!(normal_point.collapses_with(&fast_point));
    assert_eq!(
        fast_point.effective_decode_complexity(),
        DecodeComplexity::Unconstrained
    );
    assert!(!normal_point.collapses_with(&fastest_point));
    let normal_bytes = encode(&config, &base, pixels.clone());
    let fastest_bytes = encode(&config, &fastest, pixels.clone());
    assert_ne!(normal_bytes, fastest_bytes);
    assert_eq!(
        fastest_bytes,
        encode(&config, &fastest_point.apply_to_params(&fastest), pixels)
    );
    witness("aom-tuned-normal", &normal_bytes);
    witness("aom-tuned-fastest", &fastest_bytes);
}
