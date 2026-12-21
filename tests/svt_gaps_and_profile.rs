//! End-to-end verification of SVT gap unblocks (issues #116 & #117) and the
//! slim `encode-svt-only` feature profile (works with or without `encode-ravif`).
#![cfg(feature = "encode-svt-only")]

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use enough::Unstoppable;
use imgref::{Img, ImgVec};
use rgb::{RGB8, RGB16, RGBA8, RGBA16};
use zenavif::{
    AnimationDecoder, AnimationFrame, AnimationFrame16, AnimationFrameRgba, AnimationFrameRgba16,
    Av1Backend, DecoderConfig, EncodeBitDepth, EncodeChromaSubsampling, EncodeColorModel,
    EncodePixelRange, EncoderConfig, ManagedAvifDecoder, StopToken,
    backend_router::{StillInput, query_still_backends},
    encode_animation_rgb8, encode_animation_rgb16, encode_animation_rgba8, encode_animation_rgba16,
    encode_rgb8, encode_rgb16, encode_rgba8, encode_rgba16,
};

static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

fn unique_tmp_dir(tag: &str) -> std::path::PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("zenavif-svt-gaps-{}-{n}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Widen a 10-bit code (0..=1023) to canonical full-range u16 (matching zenavif's
/// `full_range_code_map(10, 16)` / `scale_from_u16(_, 10)` round-trip).
fn widen_10_to_16(v: u16) -> u16 {
    ((u32::from(v) * 65535 + 511) / 1023) as u16
}

fn verify_avifdec_still(avif: &[u8], tag: &str) {
    let Ok(ver_out) = Command::new("avifdec").arg("--version").output() else {
        return;
    };
    let ver = String::from_utf8_lossy(&ver_out.stdout);
    let dir = unique_tmp_dir(tag);
    let avif_path = dir.join("in.avif");
    std::fs::write(&avif_path, avif).unwrap();

    let dav_png = dir.join("dav.png");
    let dav_res = Command::new("avifdec")
        .args(["-c", "dav1d", "-j", "1"])
        .arg(&avif_path)
        .arg(&dav_png)
        .output()
        .expect("avifdec -c dav1d");
    assert!(
        dav_res.status.success(),
        "{tag}: avifdec -c dav1d failed: {}",
        String::from_utf8_lossy(&dav_res.stderr)
    );
    if ver.contains("aom [enc/dec]") {
        let aom_png = dir.join("aom.png");
        let aom_res = Command::new("avifdec")
            .args(["-c", "aom", "-j", "1"])
            .arg(&avif_path)
            .arg(&aom_png)
            .output()
            .expect("avifdec -c aom");
        assert!(
            aom_res.status.success(),
            "{tag}: avifdec -c aom failed: {}",
            String::from_utf8_lossy(&aom_res.stderr)
        );
        assert_eq!(
            std::fs::read(&dav_png).unwrap(),
            std::fs::read(&aom_png).unwrap(),
            "{tag}: dav1d and libaom PNGs must match byte-for-byte"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn verify_avifdec_anim(avif: &[u8], frame_count: usize, tag: &str) {
    let Ok(ver_out) = Command::new("avifdec").arg("--version").output() else {
        return;
    };
    let ver = String::from_utf8_lossy(&ver_out.stdout);
    let dir = unique_tmp_dir(tag);
    let avif_path = dir.join("seq.avif");
    std::fs::write(&avif_path, avif).unwrap();

    let dav_res = Command::new("avifdec")
        .args(["-c", "dav1d", "-j", "1", "--index", "all"])
        .arg(&avif_path)
        .arg(dir.join("dav.png"))
        .output()
        .expect("avifdec -c dav1d --index all");
    assert!(
        dav_res.status.success(),
        "{tag}: avifdec -c dav1d failed: {}",
        String::from_utf8_lossy(&dav_res.stderr)
    );
    if ver.contains("aom [enc/dec]") {
        let aom_res = Command::new("avifdec")
            .args(["-c", "aom", "-j", "1", "--index", "all"])
            .arg(&avif_path)
            .arg(dir.join("aom.png"))
            .output()
            .expect("avifdec -c aom --index all");
        assert!(
            aom_res.status.success(),
            "{tag}: avifdec -c aom failed: {}",
            String::from_utf8_lossy(&aom_res.stderr)
        );
        for i in 0..frame_count {
            let dav = std::fs::read(dir.join(format!("dav-{i:010}.png"))).unwrap();
            let aom = std::fs::read(dir.join(format!("aom-{i:010}.png"))).unwrap();
            assert_eq!(dav, aom, "{tag}: dav1d vs libaom frame {i} mismatch");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn svt_limited_pixel_range_roundtrips_still_and_animation() {
    let (w, h) = (36usize, 28usize);
    let pixels: Vec<RGB8> = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            RGB8::new((x * 7) as u8, (y * 9) as u8, ((x + y) * 4) as u8)
        })
        .collect();
    let cfg = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Svt)
        .quality(80.0)
        .speed(6)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
        .pixel_range(EncodePixelRange::Limited);

    let still = encode_rgb8(Img::new(&pixels, w, h), &cfg, StopToken::new(Unstoppable))
        .expect("SVT limited-range 8-bit still");
    let parser = zenavif_parse::AvifParser::from_bytes(&still.avif_file).unwrap();
    assert_eq!(
        parser.color_info(),
        Some(&zenavif_parse::ColorInformation::Nclx {
            color_primaries: 1,
            transfer_characteristics: 13,
            matrix_coefficients: 6,
            full_range: false,
        })
    );
    let dec = zenavif::decode(&still.avif_file).expect("decode limited-range still");
    assert_eq!((dec.width() as usize, dec.height() as usize), (w, h));
    verify_avifdec_still(&still.avif_file, "svt-limited-still");

    let frames = [
        AnimationFrame {
            pixels: ImgVec::new(pixels.clone(), w, h),
            duration_ms: 80,
        },
        AnimationFrame {
            pixels: ImgVec::new(
                pixels.iter().map(|p| RGB8::new(p.b, p.r, p.g)).collect(),
                w,
                h,
            ),
            duration_ms: 120,
        },
    ];
    let anim = encode_animation_rgb8(&frames, &cfg, StopToken::new(Unstoppable))
        .expect("SVT limited-range animation");
    let aparser = zenavif_parse::AvifParser::from_bytes(&anim.avif_file).unwrap();
    assert_eq!(
        aparser.color_info(),
        Some(&zenavif_parse::ColorInformation::Nclx {
            color_primaries: 1,
            transfer_characteristics: 13,
            matrix_coefficients: 6,
            full_range: false,
        })
    );
    verify_avifdec_anim(&anim.avif_file, 2, "svt-limited-anim");
}

#[test]
fn svt_10bit_and_16bit_source_lossless_rgb_and_rgba_roundtrip_exact() {
    let (w, h) = (35usize, 27usize);
    let rgb16: Vec<RGB16> = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let r10 = ((x * 29 + y * 13) % 1024) as u16;
            let g10 = ((x * 7 + y * 37 + 100) % 1024) as u16;
            let b10 = ((x * 19 + y * 11 + 500) % 1024) as u16;
            RGB16::new(
                widen_10_to_16(r10),
                widen_10_to_16(g10),
                widen_10_to_16(b10),
            )
        })
        .collect();
    let rgba16: Vec<RGBA16> = rgb16
        .iter()
        .enumerate()
        .map(|(i, &p)| {
            let a10 = ((i * 17 + 31) % 1024) as u16;
            RGBA16::new(p.r, p.g, p.b, widen_10_to_16(a10))
        })
        .collect();

    // Speed 10 maps to SVT preset 9: lossless (QP 0) must be admitted even at preset > 8.
    let cfg = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Svt)
        .color_model(EncodeColorModel::Rgb)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
        .bit_depth(EncodeBitDepth::Ten)
        .speed(10)
        .with_lossless(true);

    let enc_rgb = encode_rgb16(Img::new(&rgb16, w, h), &cfg, StopToken::new(Unstoppable))
        .expect("SVT 10-bit RGB16 lossless at speed 10");
    let parser = zenavif_parse::AvifParser::from_bytes(&enc_rgb.avif_file).unwrap();
    let av1c = parser.av1_config().unwrap();
    assert_eq!(av1c.profile, 1);
    assert_eq!(av1c.bit_depth, 10);
    assert_eq!(
        (av1c.chroma_subsampling_x, av1c.chroma_subsampling_y),
        (0, 0)
    );

    let (dec_rgb, _) = ManagedAvifDecoder::new(&enc_rgb.avif_file, &DecoderConfig::new())
        .unwrap()
        .decode_full(&Unstoppable)
        .unwrap();
    let got_rgb = dec_rgb
        .as_view()
        .as_imgref::<RGB16>()
        .expect("RGB16 output");
    assert_eq!(
        *got_rgb.buf(),
        rgb16.as_slice(),
        "10-bit RGB16 lossless must be bit-exact"
    );
    verify_avifdec_still(&enc_rgb.avif_file, "svt-10bit-lossless-rgb16");

    let enc_rgba = encode_rgba16(Img::new(&rgba16, w, h), &cfg, StopToken::new(Unstoppable))
        .expect("SVT 10-bit RGBA16 lossless at speed 10");
    let (dec_rgba, _) = ManagedAvifDecoder::new(&enc_rgba.avif_file, &DecoderConfig::new())
        .unwrap()
        .decode_full(&Unstoppable)
        .unwrap();
    let got_rgba = dec_rgba
        .as_view()
        .as_imgref::<RGBA16>()
        .expect("RGBA16 output");
    assert_eq!(
        *got_rgba.buf(),
        rgba16.as_slice(),
        "10-bit RGBA16 lossless must be bit-exact"
    );
    verify_avifdec_still(&enc_rgba.avif_file, "svt-10bit-lossless-rgba16");

    // 8-bit RGBA widened to 10-bit lossless on SVT at speed 10.
    let rgba8: Vec<RGBA8> = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            RGBA8::new(
                (x * 7) as u8,
                (y * 9) as u8,
                ((x + y) * 3) as u8,
                ((x * 5 + y) % 256) as u8,
            )
        })
        .collect();
    let enc_rgba8_10 = encode_rgba8(Img::new(&rgba8, w, h), &cfg, StopToken::new(Unstoppable))
        .expect("SVT 8-bit RGBA widened to 10-bit lossless at speed 10");
    let (dec_rgba8_10, _) = ManagedAvifDecoder::new(
        &enc_rgba8_10.avif_file,
        &DecoderConfig::new().prefer_8bit(true),
    )
    .unwrap()
    .decode_full(&Unstoppable)
    .unwrap();
    let got_rgba8 = dec_rgba8_10
        .as_view()
        .as_imgref::<RGBA8>()
        .expect("RGBA8 output");
    assert_eq!(
        *got_rgba8.buf(),
        rgba8.as_slice(),
        "8-bit RGBA -> 10-bit lossless -> 8-bit must round-trip bit-exact"
    );
    verify_avifdec_still(&enc_rgba8_10.avif_file, "svt-10bit-lossless-rgba8");

    // 16-bit input narrowed to 8-bit cannot claim source-lossless on SVT.
    let bad_narrow = cfg.clone().bit_depth(EncodeBitDepth::Eight);
    assert!(
        encode_rgb16(
            Img::new(&rgb16, w, h),
            &bad_narrow,
            StopToken::new(Unstoppable)
        )
        .is_err(),
        "16-bit input with 8-bit lossless on SVT must refuse"
    );
}

#[test]
fn svt_444_and_lossless_sync_sample_animation_roundtrips_exact() {
    let (w, h) = (33usize, 29usize);
    let make_rgba8 = |f: usize| -> ImgVec<RGBA8> {
        let px: Vec<RGBA8> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                RGBA8::new(
                    ((x * 7 + f * 41) % 256) as u8,
                    ((y * 9 + f * 29) % 256) as u8,
                    (((x + y) * 5 + f * 67) % 256) as u8,
                    ((x * 3 + y * 5 + f * 53) % 256) as u8,
                )
            })
            .collect();
        ImgVec::new(px, w, h)
    };
    let frames8 = [
        AnimationFrameRgba {
            pixels: make_rgba8(0),
            duration_ms: 60,
        },
        AnimationFrameRgba {
            pixels: make_rgba8(1),
            duration_ms: 120,
        },
        AnimationFrameRgba {
            pixels: make_rgba8(2),
            duration_ms: 90,
        },
    ];
    let cfg8 = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Svt)
        .color_model(EncodeColorModel::Rgb)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
        .speed(10)
        .with_lossless(true);
    let anim8 = encode_animation_rgba8(&frames8, &cfg8, StopToken::new(Unstoppable))
        .expect("SVT 8-bit 4:4:4 RGBA lossless animation");
    let p8 = zenavif_parse::AvifParser::from_bytes(&anim8.avif_file).unwrap();
    let cfg_box = p8.av1_config().unwrap();
    assert_eq!(cfg_box.profile, 1);
    assert_eq!(cfg_box.bit_depth, 8);
    assert_eq!(
        (cfg_box.chroma_subsampling_x, cfg_box.chroma_subsampling_y),
        (0, 0)
    );
    assert_eq!(
        p8.color_info(),
        Some(&zenavif_parse::ColorInformation::Nclx {
            color_primaries: 1,
            transfer_characteristics: 13,
            matrix_coefficients: 0,
            full_range: true,
        })
    );
    let mut dec8 = AnimationDecoder::new(&anim8.avif_file, &DecoderConfig::new()).unwrap();
    assert_eq!(dec8.info().frame_count, 3);
    for (idx, expected) in frames8.iter().enumerate() {
        let frame = dec8.next_frame(&Unstoppable).unwrap().unwrap();
        let got = frame
            .pixels
            .as_view()
            .as_imgref::<RGBA8>()
            .expect("RGBA8 frame");
        assert_eq!(
            *got.buf(),
            expected.pixels.buf(),
            "8-bit lossless animation frame {idx} mismatch"
        );
    }
    verify_avifdec_anim(&anim8.avif_file, 3, "svt-444-lossless-anim8");

    // 10-bit RGB16 & RGBA16 4:4:4 lossless animation at speed 10.
    let make_rgba16 = |f: usize| -> ImgVec<RGBA16> {
        let px: Vec<RGBA16> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                RGBA16::new(
                    widen_10_to_16(((x * 23 + f * 131) % 1024) as u16),
                    widen_10_to_16(((y * 31 + f * 97) % 1024) as u16),
                    widen_10_to_16((((x + y) * 19 + f * 173) % 1024) as u16),
                    widen_10_to_16(((x * 11 + y * 17 + f * 79) % 1024) as u16),
                )
            })
            .collect();
        ImgVec::new(px, w, h)
    };
    let frames16_rgba = [
        AnimationFrameRgba16 {
            pixels: make_rgba16(0),
            duration_ms: 50,
        },
        AnimationFrameRgba16 {
            pixels: make_rgba16(1),
            duration_ms: 100,
        },
    ];
    let cfg10 = cfg8.clone().bit_depth(EncodeBitDepth::Ten);
    let anim10 = encode_animation_rgba16(&frames16_rgba, &cfg10, StopToken::new(Unstoppable))
        .expect("SVT 10-bit 4:4:4 RGBA16 lossless animation");
    let p10 = zenavif_parse::AvifParser::from_bytes(&anim10.avif_file).unwrap();
    let cfg_box10 = p10.av1_config().unwrap();
    assert_eq!(cfg_box10.profile, 1);
    assert_eq!(cfg_box10.bit_depth, 10);
    assert_eq!(
        (
            cfg_box10.chroma_subsampling_x,
            cfg_box10.chroma_subsampling_y
        ),
        (0, 0)
    );
    let mut dec10 = AnimationDecoder::new(&anim10.avif_file, &DecoderConfig::new()).unwrap();
    for (idx, expected) in frames16_rgba.iter().enumerate() {
        let frame = dec10.next_frame(&Unstoppable).unwrap().unwrap();
        let got = frame
            .pixels
            .as_view()
            .as_imgref::<RGBA16>()
            .expect("RGBA16 frame");
        assert_eq!(
            *got.buf(),
            expected.pixels.buf(),
            "10-bit lossless animation frame {idx} mismatch"
        );
    }
    verify_avifdec_anim(&anim10.avif_file, 2, "svt-444-lossless-anim10");

    // 10-bit RGB16 4:4:4 lossy YCbCr animation (speed 6 = preset 7, supported on published 0.2.0).
    let frames16_rgb = [
        AnimationFrame16 {
            pixels: ImgVec::new(
                make_rgba16(0)
                    .pixels()
                    .map(|p| RGB16::new(p.r, p.g, p.b))
                    .collect(),
                w,
                h,
            ),
            duration_ms: 70,
        },
        AnimationFrame16 {
            pixels: ImgVec::new(
                make_rgba16(1)
                    .pixels()
                    .map(|p| RGB16::new(p.r, p.g, p.b))
                    .collect(),
                w,
                h,
            ),
            duration_ms: 140,
        },
    ];
    let cfg10_lossy = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Svt)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
        .bit_depth(EncodeBitDepth::Ten)
        .quality(75.0)
        .speed(6);
    let anim10_lossy =
        encode_animation_rgb16(&frames16_rgb, &cfg10_lossy, StopToken::new(Unstoppable))
            .expect("SVT 10-bit 4:4:4 YCbCr lossy animation");
    let p10l = zenavif_parse::AvifParser::from_bytes(&anim10_lossy.avif_file).unwrap();
    assert_eq!(p10l.av1_config().unwrap().profile, 1);
    verify_avifdec_anim(&anim10_lossy.avif_file, 2, "svt-444-lossy-anim10");
}

#[test]
fn automatic_routing_uses_svt_and_reports_ravif_availability() {
    let cfg = EncoderConfig::new()
        .color_model(EncodeColorModel::Rgb)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
        .bit_depth(EncodeBitDepth::Ten)
        .speed(10)
        .with_lossless(true);
    let reports = query_still_backends(
        &cfg,
        StillInput::Rgb16 {
            width: 32,
            height: 32,
        },
    );
    let svt = reports
        .iter()
        .find(|r| r.backend == Av1Backend::Zenav1Svt)
        .unwrap();
    assert!(
        svt.supported(),
        "SVT must support 10-bit RGB16 lossless at speed 10, got {:?}",
        svt.refusal
    );

    #[cfg(not(feature = "encode-ravif"))]
    {
        let ravif = reports
            .iter()
            .find(|r| r.backend == Av1Backend::Zenravif)
            .unwrap();
        assert!(
            ravif
                .refusal
                .as_deref()
                .is_some_and(|msg| msg.contains("encode-ravif")),
            "Zenravif must report encode-ravif unavailable, got {:?}",
            ravif.refusal
        );

        let explicit_ravif = EncoderConfig::new().backend(Av1Backend::Zenravif);
        assert!(explicit_ravif.validate().is_err());
        let px = vec![RGB8::new(100, 120, 140); 16 * 16];
        let err = encode_rgb8(
            Img::new(&px, 16, 16),
            &explicit_ravif,
            StopToken::new(Unstoppable),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("encode-ravif"),
            "explicit Zenravif without encode-ravif must name the feature: {err}"
        );

        use zencodec::encode::{EncodeParams, EncodeParamsError, EncoderConfig as _};
        let params = EncodeParams::new()
            .with_custom(zenavif::AvifCustomParams::new().with_backend(Av1Backend::Zenravif));
        assert!(matches!(
            zenavif::AvifEncoderConfig::new().try_with_params(&params),
            Err(EncodeParamsError::UnsupportedKnob { .. })
        ));
        let mut ravif_codec_cfg = zenavif::AvifEncoderConfig::new();
        *ravif_codec_cfg.inner_mut() = explicit_ravif;
        assert!(
            ravif_codec_cfg.supported_efforts().steps().is_empty(),
            "unavailable Zenravif backend must not advertise supported_efforts"
        );
    }
}

fn widen_12_to_16(v: u16) -> u16 {
    ((u32::from(v) * 65535 + 2047) / 4095) as u16
}

#[test]
fn svt_12bit_profile2_420_444_lossless_mono_and_refusals() {
    let (w, h) = (65usize, 51usize);
    let rgba16: Vec<RGBA16> = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            RGBA16::new(
                widen_12_to_16(((x * 63 + y * 17) % 4096) as u16),
                widen_12_to_16(((y * 79 + x * 13) % 4096) as u16),
                widen_12_to_16((((x + y) * 53 + 123) % 4096) as u16),
                widen_12_to_16(((x * 29 + y * 41) % 4096) as u16),
            )
        })
        .collect();
    let rgb16: Vec<RGB16> = rgba16.iter().map(|p| RGB16::new(p.r, p.g, p.b)).collect();

    // 1. 12-bit 4:2:0 lossy RGB16 & RGBA16.
    let cfg_420 = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Svt)
        .bit_depth(EncodeBitDepth::Twelve)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
        .quality(75.0)
        .speed(6);
    let enc_420 = encode_rgb16(
        Img::new(&rgb16, w, h),
        &cfg_420,
        StopToken::new(Unstoppable),
    )
    .expect("SVT 12-bit 4:2:0 RGB16 lossy");
    let p_420 = zenavif_parse::AvifParser::from_bytes(&enc_420.avif_file).unwrap();
    let av1c_420 = p_420.av1_config().unwrap();
    assert_eq!((av1c_420.profile, av1c_420.bit_depth), (2, 12));
    assert_eq!(
        (av1c_420.chroma_subsampling_x, av1c_420.chroma_subsampling_y),
        (1, 1)
    );
    let (dec_420, _) = ManagedAvifDecoder::new(&enc_420.avif_file, &DecoderConfig::new())
        .unwrap()
        .decode_full(&Unstoppable)
        .unwrap();
    assert_eq!((dec_420.width(), dec_420.height()), (w as u32, h as u32));
    verify_avifdec_still(&enc_420.avif_file, "svt-12bit-420-rgb16");

    let enc_420a = encode_rgba16(
        Img::new(&rgba16, w, h),
        &cfg_420,
        StopToken::new(Unstoppable),
    )
    .expect("SVT 12-bit 4:2:0 RGBA16 lossy");
    verify_avifdec_still(&enc_420a.avif_file, "svt-12bit-420-rgba16");

    // 2. 12-bit 4:4:4 source-lossless RGB16 & RGBA16 (speed 10 -> M9).
    let cfg_lossless = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Svt)
        .bit_depth(EncodeBitDepth::Twelve)
        .color_model(EncodeColorModel::Rgb)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
        .speed(10)
        .with_lossless(true);
    let enc_rgb12 = encode_rgb16(
        Img::new(&rgb16, w, h),
        &cfg_lossless,
        StopToken::new(Unstoppable),
    )
    .expect("SVT 12-bit RGB16 lossless");
    let p_rgb12 = zenavif_parse::AvifParser::from_bytes(&enc_rgb12.avif_file).unwrap();
    let av1c_rgb12 = p_rgb12.av1_config().unwrap();
    assert_eq!((av1c_rgb12.profile, av1c_rgb12.bit_depth), (2, 12));
    assert_eq!(
        (
            av1c_rgb12.chroma_subsampling_x,
            av1c_rgb12.chroma_subsampling_y
        ),
        (0, 0)
    );
    let (dec_rgb12, _) = ManagedAvifDecoder::new(&enc_rgb12.avif_file, &DecoderConfig::new())
        .unwrap()
        .decode_full(&Unstoppable)
        .unwrap();
    assert_eq!(
        *dec_rgb12
            .as_view()
            .as_imgref::<RGB16>()
            .expect("RGB16 output")
            .buf(),
        rgb16.as_slice(),
        "12-bit RGB16 lossless must round-trip bit-exact on the 12-bit grid"
    );
    verify_avifdec_still(&enc_rgb12.avif_file, "svt-12bit-lossless-rgb16");

    let enc_rgba12 = encode_rgba16(
        Img::new(&rgba16, w, h),
        &cfg_lossless,
        StopToken::new(Unstoppable),
    )
    .expect("SVT 12-bit RGBA16 lossless");
    let (dec_rgba12, _) = ManagedAvifDecoder::new(&enc_rgba12.avif_file, &DecoderConfig::new())
        .unwrap()
        .decode_full(&Unstoppable)
        .unwrap();
    assert_eq!(
        *dec_rgba12
            .as_view()
            .as_imgref::<RGBA16>()
            .expect("RGBA16 output")
            .buf(),
        rgba16.as_slice(),
        "12-bit RGBA16 lossless must round-trip bit-exact on the 12-bit grid"
    );
    verify_avifdec_still(&enc_rgba12.avif_file, "svt-12bit-lossless-rgba16");

    // 3. 12-bit 4:4:4 YCbCr lossy at speed 6.
    let cfg_444_lossy = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Svt)
        .bit_depth(EncodeBitDepth::Twelve)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
        .quality(75.0)
        .speed(6);
    let enc_444 = encode_rgb16(
        Img::new(&rgb16, w, h),
        &cfg_444_lossy,
        StopToken::new(Unstoppable),
    )
    .expect("SVT 12-bit 4:4:4 YCbCr lossy");
    verify_avifdec_still(&enc_444.avif_file, "svt-12bit-444-lossy");

    // 4. 12-bit Monochrome (Gray16 lossless + lossy).
    #[cfg(feature = "encode-mono")]
    {
        let gray16: Vec<u16> = (0..w * h)
            .map(|i| widen_12_to_16(((i * 97 + 19) % 4096) as u16))
            .collect();
        let cfg_mono_lossless = EncoderConfig::new()
            .backend(Av1Backend::Zenav1Svt)
            .bit_depth(EncodeBitDepth::Twelve)
            .speed(10)
            .with_lossless(true);
        let enc_mono = zenavif::encode_gray16(
            Img::new(&gray16, w, h),
            &cfg_mono_lossless,
            StopToken::new(Unstoppable),
        )
        .expect("SVT 12-bit Gray16 lossless");
        let p_mono = zenavif_parse::AvifParser::from_bytes(&enc_mono.avif_file).unwrap();
        let av1c_mono = p_mono.av1_config().unwrap();
        assert_eq!((av1c_mono.profile, av1c_mono.bit_depth), (2, 12));
        assert!(av1c_mono.monochrome);
        let (dec_mono, _) = ManagedAvifDecoder::new(&enc_mono.avif_file, &DecoderConfig::new())
            .unwrap()
            .decode_full(&Unstoppable)
            .unwrap();
        let expected_rgb: Vec<RGB16> = gray16.iter().map(|&v| RGB16::new(v, v, v)).collect();
        assert_eq!(
            *dec_mono
                .as_view()
                .as_imgref::<RGB16>()
                .expect("RGB16 output from 12-bit monochrome AVIF")
                .buf(),
            expected_rgb.as_slice(),
            "12-bit Gray16 lossless must round-trip bit-exact"
        );
        verify_avifdec_still(&enc_mono.avif_file, "svt-12bit-mono-lossless");
    }

    // 5. 12-bit SVT animation remains explicitly refused.
    let anim_frames = [AnimationFrame16 {
        pixels: ImgVec::new(rgb16.clone(), w, h),
        duration_ms: 100,
    }];
    assert!(
        encode_animation_rgb16(&anim_frames, &cfg_420, StopToken::new(Unstoppable)).is_err(),
        "12-bit animation must remain refused on Zenav1Svt"
    );

    // 6. 12-bit superres & film grain refused at validate and encode.
    let sr_cfg = cfg_420
        .clone()
        .with_svt_tuning(zenavif::SvtTuning::new().superres(Some(12)));
    assert!(sr_cfg.validate().is_err());
    assert!(encode_rgb16(Img::new(&rgb16, w, h), &sr_cfg, StopToken::new(Unstoppable)).is_err());
    let grain_cfg = cfg_420
        .clone()
        .with_svt_film_grain(zenavif::backend_router::SvtFilmGrainConfig::denoise(8));
    assert!(grain_cfg.validate().is_err());
    assert!(
        encode_rgb16(
            Img::new(&rgb16, w, h),
            &grain_cfg,
            StopToken::new(Unstoppable)
        )
        .is_err()
    );
}
