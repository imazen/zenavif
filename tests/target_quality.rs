//! Contracts for the `target-quality` convergence loop
//! (`encode_rgb8_with_target`): it must actually hit the requested
//! SSIMULACRA2 / zensim score on content where the score-vs-quality curve
//! covers the target, and must say so honestly when it cannot.

#![cfg(feature = "target-quality")]

#[path = "support/pixels.rs"]
mod pixel_support;
use almost_enough::{StopToken, Unstoppable};
use imgref::ImgVec;
#[allow(unused_imports)]
use pixel_support::BufTestExt as _;
use rgb::Rgb;
use zenavif::{EncoderConfig, TargetMetric, TargetOptions, encode_rgb8_with_target};

fn stop() -> StopToken {
    StopToken::new(Unstoppable)
}

/// Deterministic pseudo-random byte without a rand dependency.
fn mix(x: u32, y: u32, salt: u32) -> u8 {
    let mut h = x.wrapping_mul(0x9E37_79B9) ^ y.wrapping_mul(0x85EB_CA6B) ^ salt;
    h ^= h >> 13;
    h = h.wrapping_mul(0xC2B2_AE35);
    (h >> 16) as u8
}

/// Structured content (soft radial gradient + edges + mild texture) — the
/// quality→score curve must move smoothly through the mid range, which pure
/// noise or a flat fill would not give.
fn test_image(w: usize, h: usize) -> ImgVec<Rgb<u8>> {
    let pixels = (0..h)
        .flat_map(|y| {
            (0..w).map(move |x| {
                let dx = x as f32 - w as f32 / 2.0;
                let dy = y as f32 - h as f32 / 2.0;
                let r = (dx * dx + dy * dy).sqrt() / (w as f32 / 2.0);
                let base = (200.0 - 120.0 * r.min(1.0)) as u8;
                let stripe = if (x / 12) % 2 == 0 { 20 } else { 0 };
                let tex = mix(x as u32, y as u32, 7) >> 4; // 0..15 texture
                Rgb {
                    r: base.saturating_add(stripe).saturating_add(tex),
                    g: base.saturating_add(tex),
                    b: (255 - base).saturating_add(stripe),
                }
            })
        })
        .collect();
    ImgVec::new(pixels, w, h)
}

fn base_config() -> EncoderConfig {
    EncoderConfig::new().speed(8).threads(Some(1))
}

#[test]
fn ssim2_target_converges_within_tolerance() {
    let img = test_image(192, 192);
    let opts = TargetOptions {
        tolerance: 1.0,
        max_encodes: 8,
        ..Default::default()
    };
    let out = encode_rgb8_with_target(
        img.as_ref(),
        &base_config(),
        TargetMetric::Ssim2(80.0),
        &opts,
        stop(),
    )
    .expect("targeted encode");
    assert!(
        out.converged,
        "should converge on ssim2 80: got score {:.2} at q {:.1} after {} encodes",
        out.score, out.quality, out.encodes
    );
    assert!(
        (out.score - 80.0).abs() <= 1.0,
        "score {:.2} not within tolerance",
        out.score
    );
    assert!(!out.encoded.avif_file.is_empty());
    assert!(out.encodes >= 1 && out.encodes <= 8);
    let decoded = zenavif::decode_with(
        &out.encoded.avif_file,
        &zenavif::DecoderConfig::new().prefer_8bit(true),
        &stop(),
    )
    .unwrap();
    let source =
        zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap();
    let decoded = zenpixels::PixelView::from_imgref(
        decoded.try_as_imgref::<Rgb<u8>>().unwrap(),
        zenpixels::ColorSpace::SRGB,
    )
    .unwrap();
    let score = fast_ssim2::compute_ssimulacra2(&source, &decoded).unwrap();
    assert!((out.score - score).abs() < 1e-8);
}

#[test]
fn zensim_target_converges_within_tolerance() {
    let img = test_image(192, 192);
    let opts = TargetOptions {
        tolerance: 1.0,
        max_encodes: 8,
        ..Default::default()
    };
    let mut metric = zensim::zenpsy::ZenpsyMetric::new(zensim::ZensimProfile::A);
    let out = zenavif::encode_rgb8_with_metric(
        img.as_ref(),
        &base_config(),
        &mut metric,
        85.0,
        &opts,
        stop(),
    )
    .expect("targeted encode");
    assert!(
        out.converged,
        "should converge on zensim 85: got score {:.2} at q {:.1} after {} encodes",
        out.score, out.quality, out.encodes
    );
    assert!(
        (out.score - 85.0).abs() <= 1.0,
        "score {:.2} not within tolerance",
        out.score
    );
}

#[test]
fn unreachable_target_reports_not_converged() {
    let img = test_image(128, 128);
    // Cap the search at quality 15 and ask for near-lossless: structurally
    // unreachable, and the search must say so instead of pretending.
    let opts = TargetOptions {
        tolerance: 0.5,
        max_encodes: 5,
        min_quality: 1.0,
        max_quality: 15.0,
    };
    let out = encode_rgb8_with_target(
        img.as_ref(),
        &base_config(),
        TargetMetric::Ssim2(92.0),
        &opts,
        stop(),
    )
    .expect("targeted encode");
    assert!(
        !out.converged,
        "q<=15 cannot reach ssim2 92 (got {:.2})",
        out.score
    );
    assert!(out.quality <= 15.0);
    assert!(out.score < 91.5);
    assert!(!out.encoded.avif_file.is_empty());
}

#[test]
fn converged_result_reaches_target_band_with_smallest_file() {
    // The selection policy promises: among iterates at/above target−tol,
    // the returned encode is the lowest-quality (smallest) one. Verify the
    // returned score is inside the acceptable band, not far above it.
    let img = test_image(192, 192);
    let opts = TargetOptions {
        tolerance: 1.5,
        max_encodes: 8,
        ..Default::default()
    };
    let out = encode_rgb8_with_target(
        img.as_ref(),
        &base_config(),
        TargetMetric::Ssim2(70.0),
        &opts,
        stop(),
    )
    .expect("targeted encode");
    assert!(out.converged);
    assert!(
        out.score >= 70.0 - 1.5 && out.score <= 70.0 + 1.5,
        "score {:.2} escaped the target band",
        out.score
    );
}

#[test]
fn rgba_target_converges_and_respects_alpha_scoring() {
    use rgb::Rgba;
    // Textured color + a real alpha gradient (mirrors encode_contracts.rs's
    // alpha-image rationale: the alpha plane must carry signal).
    let (w, h) = (160usize, 160usize);
    let pixels: Vec<Rgba<u8>> = (0..h)
        .flat_map(|y| {
            (0..w).map(move |x| {
                let base = ((x * 255) / w.max(1)) as u8;
                Rgba {
                    r: base,
                    g: 255 - base,
                    b: (mix(x as u32, y as u32, 5) >> 2).saturating_add(100),
                    a: (((x + y) * 255) / (w + h - 2)) as u8,
                }
            })
        })
        .collect();
    let img = imgref::ImgVec::new(pixels, w, h);
    let opts = TargetOptions {
        tolerance: 1.5,
        max_encodes: 8,
        ..Default::default()
    };
    let out = zenavif::encode_rgba8_with_target(
        img.as_ref(),
        &base_config(),
        TargetMetric::Ssim2(78.0),
        &opts,
        stop(),
    )
    .expect("targeted rgba encode");
    assert!(
        out.converged,
        "rgba ssim2 78: got {:.2} at q {:.1} after {} encodes",
        out.score, out.quality, out.encodes
    );
    assert!(!out.encoded.avif_file.is_empty());
    // The encode really carried an alpha payload.
    assert!(out.encoded.alpha_byte_size > 0, "alpha plane missing");
}

#[test]
fn rgb16_target_converges() {
    // 16-bit version of the structured test image (10-bit AV1 encode path).
    let (w, h) = (160usize, 160usize);
    let pixels: Vec<Rgb<u16>> = (0..h)
        .flat_map(|y| {
            (0..w).map(move |x| {
                let dx = x as f32 - w as f32 / 2.0;
                let dy = y as f32 - h as f32 / 2.0;
                let r = (dx * dx + dy * dy).sqrt() / (w as f32 / 2.0);
                let base = ((200.0 - 120.0 * r.min(1.0)) * 257.0) as u16;
                let tex = u16::from(mix(x as u32, y as u32, 7)) << 4;
                Rgb {
                    r: base.saturating_add(tex),
                    g: base,
                    b: 65535 - base,
                }
            })
        })
        .collect();
    let img = imgref::ImgVec::new(pixels, w, h);
    let opts = TargetOptions {
        tolerance: 1.5,
        max_encodes: 8,
        ..Default::default()
    };
    let out = zenavif::encode_rgb16_with_target(
        img.as_ref(),
        &base_config(),
        TargetMetric::Ssim2(80.0),
        &opts,
        stop(),
    )
    .expect("targeted rgb16 encode");
    assert!(
        out.converged,
        "rgb16 ssim2 80: got {:.2} at q {:.1} after {} encodes",
        out.score, out.quality, out.encodes
    );
    assert!(!out.encoded.avif_file.is_empty());
    let decoded = zenavif::decode_with(
        &out.encoded.avif_file,
        &zenavif::DecoderConfig::new().prefer_8bit(false),
        &stop(),
    )
    .unwrap();
    let source =
        zenpixels::PixelView::from_imgref(img.as_ref(), zenpixels::ColorSpace::SRGB).unwrap();
    let decoded = zenpixels::PixelView::from_imgref(
        decoded.try_as_imgref::<Rgb<u16>>().unwrap(),
        zenpixels::ColorSpace::SRGB,
    )
    .unwrap();
    let score = fast_ssim2::compute_ssimulacra2(&source, &decoded).unwrap();
    assert!((out.score - score).abs() < 1e-8);
}

/// q0-head seeding liveness (auto-tune builds): with `max_encodes = 1` the
/// result's `quality` IS the search's starting point, so the contract can
/// observe the seed directly — the ssim2 path must start exactly at
/// [`zenavif::q0_head::predict_q0_for_rgb8`]'s prediction, and the zensim
/// path must keep the anchor curve (documented Q60→~70 / Q90→~89 mapping:
/// t=80 → 60 + 10·30/19).
#[cfg(feature = "auto-tune")]
#[test]
fn q0_seed_is_live_on_ssim2_and_absent_on_zensim() {
    let img = test_image(160, 128);
    let cfg = base_config();
    let opts = TargetOptions {
        max_encodes: 1,
        ..Default::default()
    };

    // Reproduce the wiring's own feature-extraction input.
    let rgb: Vec<u8> = img
        .as_ref()
        .rows()
        .flat_map(|row| row.iter().flat_map(|p| [p.r, p.g, p.b]))
        .collect();
    let expected_q0 = zenavif::q0_head::predict_q0_for_rgb8(
        &rgb,
        img.width() as u32,
        img.height() as u32,
        78.0,
        cfg.speed_value(),
        None,
    )
    .expect("q0 head must predict on plain RGB8 content");

    let out = encode_rgb8_with_target(img.as_ref(), &cfg, TargetMetric::Ssim2(78.0), &opts, stop())
        .expect("single-iterate targeted encode");
    assert_eq!(out.encodes, 1);
    assert!(
        (out.quality - expected_q0).abs() < 1e-3,
        "seeded start {} != q0 prediction {expected_q0}",
        out.quality
    );

    // Injected zensim metrics are NOT q0-fitted — the anchor curve must still rule.
    let mut metric = zensim::zenpsy::ZenpsyMetric::new(zensim::ZensimProfile::A);
    let out_z =
        zenavif::encode_rgb8_with_metric(img.as_ref(), &cfg, &mut metric, 80.0, &opts, stop())
            .expect("single-iterate zensim encode");
    let anchor = 60.0 + (80.0_f32 - 70.0) * (30.0 / 19.0);
    assert!(
        (out_z.quality - anchor).abs() < 1e-3,
        "zensim start {} != anchor {anchor}",
        out_z.quality
    );
}

#[test]
fn returned_zensim_score_is_adopted_revision7_a() {
    let img = test_image(48, 40);
    let opts = TargetOptions {
        max_encodes: 2,
        ..Default::default()
    };
    let mut metric = zensim::zenpsy::ZenpsyMetric::new(zensim::ZensimProfile::A);
    let out = zenavif::encode_rgb8_with_metric(
        img.as_ref(),
        &base_config(),
        &mut metric,
        60.0,
        &opts,
        stop(),
    )
    .unwrap();
    retain_target_witness("rgb8.avif", &out.encoded.avif_file);
    let decoded = zenavif::decode_with(
        &out.encoded.avif_file,
        &zenavif::DecoderConfig::new().prefer_8bit(true),
        &stop(),
    )
    .unwrap();
    let view = decoded.try_as_imgref::<Rgb<u8>>().unwrap();
    let a = zensim::Zensim::new(zensim::ZensimProfile::A)
        .compute(&img.as_ref(), &view)
        .unwrap()
        .score();
    assert!(
        (out.score - a).abs() < 1e-8,
        "reported {}, adopted revision-7 A {a}",
        out.score
    );
}

#[test]
fn rgb16_target_scores_native_precision_with_revision7_a() {
    let (w, h) = (48, 40);
    let pixels: Vec<Rgb<u16>> = (0..w * h)
        .map(|i| {
            Rgb::new(
                (i * 353 % 65536) as u16,
                (i * 181 + 37) as u16,
                (i * 797 + 89) as u16,
            )
        })
        .collect();
    let image = ImgVec::new(pixels, w, h);
    let opts = TargetOptions {
        max_encodes: 2,
        ..Default::default()
    };
    let mut metric = zensim::zenpsy::ZenpsyMetric::new(zensim::ZensimProfile::A);
    let out = zenavif::encode_rgb16_with_metric(
        image.as_ref(),
        &base_config(),
        &mut metric,
        60.0,
        &opts,
        stop(),
    )
    .unwrap();
    retain_target_witness("rgb16.avif", &out.encoded.avif_file);
    let decoded = zenavif::decode_with(
        &out.encoded.avif_file,
        &zenavif::DecoderConfig::new().prefer_8bit(false),
        &stop(),
    )
    .unwrap();
    let view = decoded.try_as_imgref::<Rgb<u16>>().unwrap();
    let rgba = |src: imgref::ImgRef<'_, Rgb<u16>>| -> Vec<[u16; 4]> {
        src.pixels().map(|p| [p.r, p.g, p.b, u16::MAX]).collect()
    };
    let reference = rgba(image.as_ref());
    let reconstruction = rgba(view);
    let reference = zensim::StridedBytes::with_alpha_mode(
        bytemuck::cast_slice(&reference),
        w,
        h,
        w * 8,
        zensim::PixelFormat::Srgb16Rgba,
        zensim::AlphaMode::Opaque,
    );
    let reconstruction = zensim::StridedBytes::with_alpha_mode(
        bytemuck::cast_slice(&reconstruction),
        w,
        h,
        w * 8,
        zensim::PixelFormat::Srgb16Rgba,
        zensim::AlphaMode::Opaque,
    );
    let a = zensim::Zensim::new(zensim::ZensimProfile::A)
        .compute(&reference, &reconstruction)
        .unwrap()
        .score();
    assert!(
        (out.score - a).abs() < 1e-8,
        "reported {}, native16 revision-7 A {a}",
        out.score
    );
}

#[test]
fn target_quality_outer_loop_runs_on_svt_and_aom_backends_with_zenpsy_013() {
    let img = test_image(64, 64);
    let opts = TargetOptions {
        max_encodes: 2,
        ..Default::default()
    };
    let mut metric = zensim::zenpsy::ZenpsyMetric::new(zensim::ZensimProfile::A);

    let svt_cfg = EncoderConfig::new()
        .backend(zenavif::Av1Backend::Zenav1Svt)
        .speed(8)
        .threads(Some(1));
    let svt_out =
        zenavif::encode_rgb8_with_metric(img.as_ref(), &svt_cfg, &mut metric, 75.0, &opts, stop())
            .expect("Zenav1Svt target-quality encode with zenpsy-api 0.1.3");
    assert!(!svt_out.encoded.avif_file.is_empty());
    assert!(
        (1..=2).contains(&svt_out.encodes),
        "encodes={}",
        svt_out.encodes
    );
    assert!(
        svt_out.score.is_finite() && (20.0..=100.0).contains(&svt_out.score),
        "unexpected Zenav1Svt score: {}",
        svt_out.score
    );
    let svt_dec = zenavif::decode_with(
        &svt_out.encoded.avif_file,
        &zenavif::DecoderConfig::new().prefer_8bit(true),
        &stop(),
    )
    .expect("decode Zenav1Svt output");
    assert_eq!((svt_dec.width(), svt_dec.height()), (64, 64));
    retain_target_witness("svt_zenpsy013.avif", &svt_out.encoded.avif_file);

    #[cfg(feature = "zenav1-aom-encode")]
    {
        let aom_cfg = EncoderConfig::new()
            .backend(zenavif::Av1Backend::Zenav1Aom)
            .speed(8)
            .threads(Some(1));
        let aom_out = zenavif::encode_rgb8_with_metric(
            img.as_ref(),
            &aom_cfg,
            &mut metric,
            75.0,
            &opts,
            stop(),
        )
        .expect("Zenav1Aom target-quality encode with zenpsy-api 0.1.3");
        assert!(!aom_out.encoded.avif_file.is_empty());
        assert!(
            (1..=2).contains(&aom_out.encodes),
            "encodes={}",
            aom_out.encodes
        );
        assert!(
            aom_out.score.is_finite() && (20.0..=100.0).contains(&aom_out.score),
            "unexpected Zenav1Aom score: {}",
            aom_out.score
        );
        let aom_dec = zenavif::decode_with(
            &aom_out.encoded.avif_file,
            &zenavif::DecoderConfig::new().prefer_8bit(true),
            &stop(),
        )
        .expect("decode Zenav1Aom output");
        assert_eq!((aom_dec.width(), aom_dec.height()), (64, 64));
        retain_target_witness("aom_zenpsy013.avif", &aom_out.encoded.avif_file);
    }
}

fn retain_target_witness(name: &str, bytes: &[u8]) {
    if let Some(directory) = std::env::var_os("TARGET_QUALITY_ORACLE_OUT") {
        use std::io::Write;
        let path = std::path::PathBuf::from(directory).join(name);
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .expect("fresh target witness path");
        output.write_all(bytes).unwrap();
    }
}
