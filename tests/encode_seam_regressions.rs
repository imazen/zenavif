//! Focused regression tests for cross-backend AVIF encode seam invariants:
//! premultiplied alpha preparation, limited-range studio swing, zencodec
//! effort/lossless adapters, monochrome lossless & fingerprint identity,
//! and effort-aware/arm-aware memory sizing.

#![cfg(feature = "encode")]

use almost_enough::{StopToken, Unstoppable};
use imgref::Img;
use rgb::{Rgb, Rgba};
use zenavif::{
    Av1Backend, AvifEncoderConfig, EncodeAlphaMode, EncodeBitDepth, EncodeChromaSubsampling,
    EncodeColorModel, EncodePixelRange, EncoderConfig,
};

fn stop() -> StopToken {
    StopToken::new(Unstoppable)
}

#[test]
fn premultiplied_alpha_roundtrips_straight_across_all_backends() {
    let mut backends = vec![Av1Backend::Zenravif];
    #[cfg(feature = "zenav1-svt")]
    backends.push(Av1Backend::Zenav1Svt);
    #[cfg(feature = "zenav1-aom-encode")]
    backends.push(Av1Backend::Zenav1Aom);

    let (w, h) = (64usize, 64usize);
    let src8 = vec![
        Rgba {
            r: 100u8,
            g: 120,
            b: 140,
            a: 128,
        };
        w * h
    ];

    for backend in &backends {
        for depth in [EncodeBitDepth::Eight, EncodeBitDepth::Ten] {
            for subsampling in [
                EncodeChromaSubsampling::Yuv420,
                EncodeChromaSubsampling::Yuv444,
            ] {
                let speed = if *backend == Av1Backend::Zenav1Svt
                    && depth == EncodeBitDepth::Ten
                    && subsampling == EncodeChromaSubsampling::Yuv444
                {
                    6
                } else {
                    8
                };
                let cfg = EncoderConfig::new()
                    .backend(*backend)
                    .bit_depth(depth)
                    .chroma_subsampling(subsampling)
                    .speed(speed)
                    .quality(92.0)
                    .alpha_color_mode(EncodeAlphaMode::Premultiplied);
                let encoded = zenavif::encode_rgba8(Img::new(src8.as_slice(), w, h), &cfg, stop())
                    .unwrap_or_else(|e| {
                        panic!("{backend:?} {depth:?} {subsampling:?} rgba8 encode failed: {e}")
                    });
                let parser = zenavif_parse::AvifParser::from_bytes(&encoded.avif_file).unwrap();
                assert!(
                    parser.premultiplied_alpha(),
                    "{backend:?} {depth:?} {subsampling:?} must signal prem"
                );
                let decoded = zenavif::decode(&encoded.avif_file).unwrap();
                let view = decoded.as_view();
                match depth {
                    EncodeBitDepth::Eight => {
                        let img = view.as_imgref::<Rgba<u8>>().unwrap();
                        let p = img.rows().nth(32).unwrap()[32];
                        for (got, exp) in [(p.r, 100u8), (p.g, 120), (p.b, 140), (p.a, 128)] {
                            assert!(
                                got.abs_diff(exp) <= 5,
                                "{backend:?} 8-bit {subsampling:?} premul roundtrip mismatch: got {p:?}, expected (100,120,140,128)"
                            );
                        }
                    }
                    EncodeBitDepth::Ten => {
                        let img = view.as_imgref::<Rgba<u16>>().unwrap();
                        let p = img.rows().nth(32).unwrap()[32];
                        let to_u8 = |v: u16| ((u32::from(v) * 255 + 32767) / 65535) as u8;
                        let got = [to_u8(p.r), to_u8(p.g), to_u8(p.b), to_u8(p.a)];
                        for (g, exp) in got.into_iter().zip([100u8, 120, 140, 128]) {
                            assert!(
                                g.abs_diff(exp) <= 5,
                                "{backend:?} 10-bit {subsampling:?} premul roundtrip mismatch: got {got:?}, expected [100,120,140,128]"
                            );
                        }
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    // 16-bit RGBA premultiplied roundtrip on SVT (both 8-bit narrowed & 10-bit coded)
    #[cfg(feature = "zenav1-svt")]
    {
        let src16 = vec![
            Rgba {
                r: 25_700u16,
                g: 30_840,
                b: 35_980,
                a: 32_896,
            };
            w * h
        ];
        for depth in [EncodeBitDepth::Eight, EncodeBitDepth::Ten] {
            let cfg = EncoderConfig::new()
                .backend(Av1Backend::Zenav1Svt)
                .bit_depth(depth)
                .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
                .speed(8)
                .quality(92.0)
                .alpha_color_mode(EncodeAlphaMode::Premultiplied);
            let encoded = zenavif::encode_rgba16(Img::new(src16.as_slice(), w, h), &cfg, stop())
                .unwrap_or_else(|e| panic!("SVT {depth:?} rgba16 premul encode failed: {e}"));
            let decoded = zenavif::decode(&encoded.avif_file).unwrap();
            let view = decoded.as_view();
            match depth {
                EncodeBitDepth::Eight => {
                    let img = view.as_imgref::<Rgba<u8>>().unwrap();
                    let p = img.rows().nth(32).unwrap()[32];
                    for (got, exp) in [(p.r, 100u8), (p.g, 120), (p.b, 140), (p.a, 128)] {
                        assert!(
                            got.abs_diff(exp) <= 5,
                            "SVT rgba16->8-bit premul mismatch: got {p:?}"
                        );
                    }
                }
                EncodeBitDepth::Ten => {
                    let img = view.as_imgref::<Rgba<u16>>().unwrap();
                    let p = img.rows().nth(32).unwrap()[32];
                    for (got, exp) in [
                        (p.r, 25_700u16),
                        (p.g, 30_840),
                        (p.b, 35_980),
                        (p.a, 32_896),
                    ] {
                        assert!(
                            got.abs_diff(exp) <= 1_400,
                            "SVT rgba16->10-bit premul mismatch: got {p:?}"
                        );
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

#[test]
fn limited_range_stills_preserve_studio_swing_across_all_backends() {
    let mut backends = vec![Av1Backend::Zenravif];
    #[cfg(feature = "zenav1-svt")]
    backends.push(Av1Backend::Zenav1Svt);
    #[cfg(feature = "zenav1-aom-encode")]
    backends.push(Av1Backend::Zenav1Aom);

    let (w, h) = (64usize, 64usize);
    for backend in &backends {
        // RGB identity + Limited must be rejected consistently on every backend.
        let bad = EncoderConfig::new()
            .backend(*backend)
            .color_model(EncodeColorModel::Rgb)
            .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
            .pixel_range(EncodePixelRange::Limited);
        assert!(
            bad.validate().is_err(),
            "{backend:?} must reject Rgb + Limited in validate()"
        );

        for level in [16u8, 235u8] {
            for depth in [EncodeBitDepth::Eight, EncodeBitDepth::Ten] {
                let cfg = EncoderConfig::new()
                    .backend(*backend)
                    .bit_depth(depth)
                    .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
                    .pixel_range(EncodePixelRange::Limited)
                    .speed(8)
                    .quality(92.0);

                // RGB8
                let rgb = vec![Rgb::new(level, level, level); w * h];
                let enc = zenavif::encode_rgb8(Img::new(rgb.as_slice(), w, h), &cfg, stop())
                    .unwrap_or_else(|e| panic!("{backend:?} {depth:?} limited rgb8 failed: {e}"));
                let dec = zenavif::decode(&enc.avif_file).unwrap();
                let view = dec.as_view();
                let got_r = match depth {
                    EncodeBitDepth::Eight => {
                        view.as_imgref::<Rgb<u8>>().unwrap().rows().nth(32).unwrap()[32].r
                    }
                    EncodeBitDepth::Ten => {
                        let v = view
                            .as_imgref::<Rgb<u16>>()
                            .unwrap()
                            .rows()
                            .nth(32)
                            .unwrap()[32]
                            .r;
                        ((u32::from(v) * 255 + 32767) / 65535) as u8
                    }
                    _ => unreachable!(),
                };
                assert!(
                    got_r.abs_diff(level) <= 3,
                    "{backend:?} {depth:?} limited RGB8({level}): decoded {got_r} (expected ~{level}, not full-range clipped)"
                );

                // RGBA8 (with non-opaque alpha so alpha path runs)
                let rgba = vec![Rgba::new(level, level, level, 180); w * h];
                let enc_a = zenavif::encode_rgba8(Img::new(rgba.as_slice(), w, h), &cfg, stop())
                    .unwrap_or_else(|e| panic!("{backend:?} {depth:?} limited rgba8 failed: {e}"));
                let dec_a = zenavif::decode(&enc_a.avif_file).unwrap();
                let view_a = dec_a.as_view();
                let got_ra = match depth {
                    EncodeBitDepth::Eight => {
                        view_a
                            .as_imgref::<Rgba<u8>>()
                            .unwrap()
                            .rows()
                            .nth(32)
                            .unwrap()[32]
                            .r
                    }
                    EncodeBitDepth::Ten => {
                        let v = view_a
                            .as_imgref::<Rgba<u16>>()
                            .unwrap()
                            .rows()
                            .nth(32)
                            .unwrap()[32]
                            .r;
                        ((u32::from(v) * 255 + 32767) / 65535) as u8
                    }
                    _ => unreachable!(),
                };
                assert!(
                    got_ra.abs_diff(level) <= 3,
                    "{backend:?} {depth:?} limited RGBA8({level}): decoded {got_ra}"
                );

                // Gray8
                #[cfg(feature = "encode-mono")]
                {
                    let gray = vec![level; w * h];
                    let enc_g =
                        zenavif::encode_gray8(Img::new(gray.as_slice(), w, h), &cfg, stop())
                            .unwrap_or_else(|e| {
                                panic!("{backend:?} {depth:?} limited gray8 failed: {e}")
                            });
                    let dec_g = zenavif::decode(&enc_g.avif_file).unwrap();
                    let view_g = dec_g.as_view();
                    let got_g = match depth {
                        EncodeBitDepth::Eight => {
                            view_g
                                .as_imgref::<Rgb<u8>>()
                                .unwrap()
                                .rows()
                                .nth(32)
                                .unwrap()[32]
                                .r
                        }
                        EncodeBitDepth::Ten => {
                            let v = view_g
                                .as_imgref::<Rgb<u16>>()
                                .unwrap()
                                .rows()
                                .nth(32)
                                .unwrap()[32]
                                .r;
                            ((u32::from(v) * 255 + 32767) / 65535) as u8
                        }
                        _ => unreachable!(),
                    };
                    assert!(
                        got_g.abs_diff(level) <= 3,
                        "{backend:?} {depth:?} limited Gray8({level}): decoded {got_g}"
                    );
                }
            }
        }
    }
}

#[test]
fn narrow_input_and_full_input_agree_at_the_same_coded_range() {
    use zencodec::encode::{EncodeJob, EncodeParams, Encoder, EncoderConfig as _};
    use zencodec::estimate::ImageCharacteristics;
    use zenpixels::{PixelFormat, PixelView, SignalRange};

    let backends = [
        #[cfg(feature = "zenav1-svt")]
        Av1Backend::Zenav1Svt,
        #[cfg(feature = "zenav1-aom-encode")]
        Av1Backend::Zenav1Aom,
        Av1Backend::Zenravif,
    ];
    for backend in backends {
        for range in [EncodePixelRange::Limited, EncodePixelRange::Full] {
            let config = EncoderConfig::new()
                .backend(backend)
                .chroma_subsampling(if backend == Av1Backend::Zenravif {
                    EncodeChromaSubsampling::Yuv444
                } else {
                    EncodeChromaSubsampling::Yuv420
                })
                .bit_depth(EncodeBitDepth::Ten)
                .pixel_range(range)
                .speed(8)
                .quality(95.0);
            let mut adapter = AvifEncoderConfig::new();
            *adapter.inner_mut() = config;
            let native = [Rgba::new(0u16, 65535, 65535, 32768); 64 * 64];
            let narrow = [Rgba::new(4096u16, 60160, 60160, 32768); 64 * 64];
            let encode = |values: &[Rgba<u16>], format| {
                let view =
                    PixelView::from_bytes(bytemuck::cast_slice(values), 64, 64, format).unwrap();
                adapter
                    .clone()
                    .job()
                    .encoder()
                    .unwrap()
                    .encode(view)
                    .unwrap()
            };
            let full = encode(&native, PixelFormat::RGBA16_SRGB);
            let format = PixelFormat::RGBA16_SRGB
                .with_range(SignalRange::Narrow)
                .unwrap();
            let direct = encode(&narrow, format.clone());
            let image = ImageCharacteristics::new(64, 64, format.clone());
            let point = adapter.try_resolve_operating_point(&image).unwrap();
            let params = point.apply_to_params(&EncodeParams::new());
            let view =
                PixelView::from_bytes(bytemuck::cast_slice(&narrow), 64, 64, format).unwrap();
            let replay = params.apply(adapter).unwrap().encode(view).unwrap();
            assert!(full.data() == direct.data(), "{backend:?} coded {range:?}");
            assert!(
                direct.data() == replay.data(),
                "{backend:?} replay {range:?}"
            );
            if let Some(directory) = std::env::var_os("AVIF_NARROW_ORACLE_OUT") {
                let file =
                    std::path::Path::new(&directory).join(format!("{backend:?}-{range:?}.avif"));
                std::fs::write(file, direct.data()).unwrap();
            }
        }
    }
}

#[test]
fn effort_u32_zero_and_lossless_mode_encode_cleanly() {
    use zencodec::encode::{EncoderConfig as _, Fidelity};
    let (w, h) = (16usize, 16usize);
    let src: Vec<Rgb<u8>> = (0..w * h)
        .map(|i| Rgb::new((i * 11) as u8, (i * 5) as u8, (i * 19) as u8))
        .collect();

    // Effort 0 clamps to valid speed 1 instead of failing SVT validate().
    let effort0 = AvifEncoderConfig::new().with_effort_u32(0);
    assert!(effort0.inner().validate().is_ok());
    let out0 = effort0.encode_rgb8(Img::new(src.as_slice(), w, h)).unwrap();
    assert!(!out0.data().is_empty());

    // with_lossless(true) produces exact lossless RGB and with_lossless(false) restores defaults.
    let ll = AvifEncoderConfig::new().with_lossless(true);
    let out_ll = ll.encode_rgb8(Img::new(src.as_slice(), w, h)).unwrap();
    let decoded = zenavif::decode(out_ll.data()).unwrap();
    let got = decoded.as_view().as_imgref::<Rgb<u8>>().unwrap();
    assert_eq!(
        *got.buf(),
        src.as_slice(),
        "with_lossless(true) must be exact"
    );

    let restored = ll.with_lossless(false);
    assert_eq!(restored.is_lossless(), Some(false));
    assert_ne!(
        restored.resolved_target_fidelity(),
        Some(Fidelity::Lossless)
    );
}

#[cfg(feature = "encode-mono")]
#[test]
fn monochrome_fingerprint_and_lossless_behave_consistently() {
    use zenavif::backend_router::{BackendSelection, RoutingRequest, StillInput};
    use zencodec::encode::EncoderConfig as _;
    use zencodec::estimate::ImageCharacteristics;
    use zenpixels::PixelFormat;

    let (w, h) = (32u32, 32u32);
    let base = EncoderConfig::new()
        .backend(Av1Backend::Zenravif)
        .speed(8)
        .quality(80.0);
    let rgb_route = base
        .resolve_route(
            RoutingRequest::default()
                .with_backend(BackendSelection::Explicit(Av1Backend::Zenravif)),
            StillInput::Rgb8 {
                width: w,
                height: h,
            },
        )
        .unwrap();
    let gray_route = base
        .resolve_route(
            RoutingRequest::default()
                .with_backend(BackendSelection::Explicit(Av1Backend::Zenravif)),
            StillInput::Gray8 {
                width: w,
                height: h,
            },
        )
        .unwrap();
    assert_ne!(
        rgb_route.resolved_fingerprint(),
        gray_route.resolved_fingerprint(),
        "Gray8 and Rgb8 ResolvedRoute fingerprints must not collide"
    );

    let codec_cfg = AvifEncoderConfig::new();
    let rgb_pt = codec_cfg
        .try_resolve_operating_point(&ImageCharacteristics::new(w, h, PixelFormat::RGB8_SRGB))
        .unwrap();
    let gray_pt = codec_cfg
        .try_resolve_operating_point(&ImageCharacteristics::new(w, h, PixelFormat::GRAY8_SRGB))
        .unwrap();
    assert_ne!(
        rgb_pt.resolved_fingerprint(),
        gray_pt.resolved_fingerprint(),
        "Gray8 and Rgb8 OperatingPoint fingerprints must not collide"
    );

    // Gray8 lossless works on SVT and AOM without manually requesting RGB color_model.
    let gray: Vec<u8> = (0..(w * h) as usize)
        .map(|i| ((i * 17) % 256) as u8)
        .collect();
    #[cfg(feature = "zenav1-svt")]
    {
        let cfg = EncoderConfig::new()
            .backend(Av1Backend::Zenav1Svt)
            .bit_depth(EncodeBitDepth::Eight)
            .with_lossless(true);
        let enc = zenavif::encode_gray8(
            Img::new(gray.as_slice(), w as usize, h as usize),
            &cfg,
            stop(),
        )
        .expect("SVT Gray8 lossless must succeed without color_model(Rgb)");
        let dec = zenavif::decode(&enc.avif_file).unwrap();
        let img = dec.as_view().as_imgref::<Rgb<u8>>().unwrap();
        for (px, &exp) in img.pixels().zip(&gray) {
            assert_eq!(px.r, exp, "SVT Gray8 lossless mismatch");
        }
    }
    #[cfg(feature = "zenav1-aom-encode")]
    {
        let cfg = EncoderConfig::new()
            .backend(Av1Backend::Zenav1Aom)
            .bit_depth(EncodeBitDepth::Eight)
            .with_lossless(true);
        let enc = zenavif::encode_gray8(
            Img::new(gray.as_slice(), w as usize, h as usize),
            &cfg,
            stop(),
        )
        .expect("AOM Gray8 lossless must succeed without color_model(Rgb)");
        let dec = zenavif::decode(&enc.avif_file).unwrap();
        let img = dec.as_view().as_imgref::<Rgb<u8>>().unwrap();
        for (px, &exp) in img.pixels().zip(&gray) {
            assert_eq!(px.r, exp, "AOM Gray8 lossless mismatch");
        }
    }
}

#[cfg(feature = "zenav1-aom-encode")]
#[test]
fn aom_fidelity_lossless_does_not_require_encode_imazen() {
    use zencodec::encode::{EncoderConfig as _, Fidelity};
    let mut cfg = AvifEncoderConfig::new();
    *cfg.inner_mut() = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Aom)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
        .color_model(EncodeColorModel::Rgb);
    let ll = cfg.with_fidelity(Fidelity::Lossless);
    assert_eq!(ll.resolved_target_fidelity(), Some(Fidelity::Lossless));
    assert_eq!(ll.is_lossless(), Some(true));
}

#[test]
fn resource_estimates_use_resolved_arm_and_gray16_high_depth() {
    use zencodec::encode::EncoderConfig as _;
    use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};
    use zenpixels::PixelFormat;

    // Gray16 (bpp=2) must select the high-depth stratum (> Gray8 bpp=1).
    let g8 = zenavif::heuristics::estimate_encode(1024, 1024, 1, 8).unwrap();
    let g16 = zenavif::heuristics::estimate_encode(1024, 1024, 2, 8).unwrap();
    assert!(
        g16.peak_memory_bytes > g8.peak_memory_bytes + 1_048_576,
        "Gray16 must use the high-depth stratum (g8={}, g16={})",
        g8.peak_memory_bytes,
        g16.peak_memory_bytes
    );

    // Automatic AvifEncoderConfig resolves SVT before estimating resources when SVT is built.
    #[cfg(feature = "zenav1-svt")]
    {
        let image = ImageCharacteristics::new(2048, 1024, PixelFormat::RGB8_SRGB);
        let env = ComputeEnvironment::default();
        let auto_est = AvifEncoderConfig::new().estimate_encode_resources(&image, &env);
        let mut explicit_svt = AvifEncoderConfig::new();
        *explicit_svt.inner_mut() = EncoderConfig::new().backend(Av1Backend::Zenav1Svt);
        let svt_est = explicit_svt.estimate_encode_resources(&image, &env);
        assert_eq!(
            auto_est.peak_memory_bytes_est(),
            svt_est.peak_memory_bytes_est(),
            "automatic resource estimate must resolve to SVT arm when SVT handles the image"
        );

        // Effort-aware resolution: 10-bit 4:4:4 at fastest effort falls off SVT
        // onto a 10-bit 4:4:4 backend, so estimate_encode_resources must probe
        // effort identically to try_resolve_operating_point.
        let deep_444 = ImageCharacteristics::new(1024, 1024, PixelFormat::RGB16_SRGB);
        let fast_effort = AvifEncoderConfig::new()
            .try_with_effort(zencodec::encode::Effort::Fixed(0.0))
            .unwrap();
        let point = fast_effort.try_resolve_operating_point(&deep_444).unwrap();
        let params = point.apply_to_params(&zencodec::encode::EncodeParams::new());
        let resolved_cfg = params.apply(AvifEncoderConfig::new()).unwrap();
        let est_auto = fast_effort.estimate_encode_resources(&deep_444, &env);
        let est_resolved = resolved_cfg.estimate_encode_resources(&deep_444, &env);
        assert_eq!(
            est_auto.peak_memory_bytes_est(),
            est_resolved.peak_memory_bytes_est(),
            "effort-aware estimate_encode_resources must match resolved operating point backend"
        );
    }
}
