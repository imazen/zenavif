//! Automatic backend selection: an `EncoderConfig` without `.backend(..)`
//! prefers zenav1-svt and falls back, before any work, to a backend that can
//! code the request. An explicit backend stays a strict contract.

#![cfg(feature = "encode")]

#[path = "support/pixels.rs"]
mod pixel_support;

use almost_enough::{StopToken, Unstoppable};
use imgref::Img;
use rgb::{Rgb, Rgba};
use zenavif::{
    AnimationFrame, AnimationFrameRgba, Av1Backend, EncodeBitDepth, EncodeChromaSubsampling,
    EncoderConfig, SvtTuning,
};

fn stop() -> StopToken {
    StopToken::new(Unstoppable)
}

fn rgb8(w: usize, h: usize) -> Img<Vec<Rgb<u8>>> {
    Img::new(
        (0..w * h)
            .map(|i| Rgb::new((i * 7) as u8, (i * 13 / 3) as u8, (i % w * 5) as u8))
            .collect(),
        w,
        h,
    )
}

fn rgb16(w: usize, h: usize) -> Img<Vec<Rgb<u16>>> {
    Img::new(
        (0..w * h)
            .map(|i| {
                Rgb::new(
                    (i * 173 + 3000) as u16,
                    (i * 113 + 9000) as u16,
                    (i * 239) as u16,
                )
            })
            .collect(),
        w,
        h,
    )
}

/// The backend a 12-bit automatic request falls back to.
fn twelve_bit_fallback() -> Av1Backend {
    if cfg!(feature = "zenav1-aom-encode") {
        Av1Backend::Zenav1Aom
    } else {
        Av1Backend::Zenravif
    }
}

#[test]
fn a_new_config_is_automatic_until_a_backend_is_chosen() {
    let auto = EncoderConfig::new();
    assert!(auto.backend_is_automatic());
    assert_eq!(auto.explicit_backend(), None);
    let pinned = EncoderConfig::new().backend(Av1Backend::Zenravif);
    assert!(!pinned.backend_is_automatic());
    assert_eq!(pinned.explicit_backend(), Some(Av1Backend::Zenravif));
}

#[test]
fn automatic_prefers_svt_when_it_codes_the_request() {
    let img = rgb8(48, 40);
    let base = EncoderConfig::new()
        .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
        .quality(60.0)
        .speed(6);
    let auto = zenavif::encode_rgb8(img.as_ref(), &base, stop()).unwrap();
    let svt = zenavif::encode_rgb8(
        img.as_ref(),
        &base.clone().backend(Av1Backend::Zenav1Svt),
        stop(),
    )
    .unwrap();
    assert_eq!(auto.avif_file, svt.avif_file);
}

#[test]
fn automatic_falls_back_where_svt_refuses_and_explicit_svt_stays_strict() {
    let img = rgb16(24, 20);
    // Automatic 12-bit stills are now served in place by SVT.
    let base12 = EncoderConfig::new()
        .bit_depth(EncodeBitDepth::Twelve)
        .quality(70.0)
        .speed(8);
    let auto12 = zenavif::encode_rgb16(img.as_ref(), &base12, stop()).expect("automatic 12-bit");
    let svt12 = zenavif::encode_rgb16(
        img.as_ref(),
        &base12.clone().backend(Av1Backend::Zenav1Svt),
        stop(),
    )
    .expect("explicit SVT 12-bit");
    assert_eq!(auto12.avif_file, svt12.avif_file);

    // 4:2:2 is unsupported on SVT; automatic falls back where available while
    // explicit SVT refuses strictly.
    #[cfg(feature = "zenav1-aom-encode")]
    {
        let base422 = EncoderConfig::new()
            .chroma_subsampling(EncodeChromaSubsampling::Yuv422)
            .quality(70.0)
            .speed(8);
        let auto = zenavif::encode_rgb16(img.as_ref(), &base422, stop()).expect("automatic 4:2:2");
        let fallback = zenavif::encode_rgb16(
            img.as_ref(),
            &base422.clone().backend(Av1Backend::Zenav1Aom),
            stop(),
        )
        .unwrap();
        assert_eq!(auto.avif_file, fallback.avif_file);

        let strict = base422.clone().backend(Av1Backend::Zenav1Svt);
        assert!(zenavif::encode_rgb16(img.as_ref(), &strict, stop()).is_err());
    }
    let _ = twelve_bit_fallback();
}

#[test]
fn svt_only_controls_keep_an_automatic_request_on_svt() {
    let img = rgb16(24, 20);
    let tuned12 = EncoderConfig::new()
        .bit_depth(EncodeBitDepth::Twelve)
        .with_svt_tuning(SvtTuning::still_image());
    zenavif::encode_rgb16(img.as_ref(), &tuned12, stop())
        .expect("12-bit SVT tuning succeeds on SVT");

    let tuned_422 = EncoderConfig::new()
        .chroma_subsampling(EncodeChromaSubsampling::Yuv422)
        .with_svt_tuning(SvtTuning::still_image());
    let err = zenavif::encode_rgb16(img.as_ref(), &tuned_422, stop())
        .expect_err("4:2:2 with SVT tuning cannot migrate to another backend");
    assert!(
        err.to_string().contains("Zenav1Svt") || err.to_string().contains("4:2:2"),
        "{err}"
    );
}

/// Only zenravif codes YCbCr lossless, and only with `encode-imazen`; other
/// builds refuse it (`tests/lossless_contract.rs`).
#[cfg(feature = "encode-imazen")]
#[test]
fn source_lossless_ycbcr_falls_back_to_a_lossless_backend() {
    let img = rgb8(16, 16);
    let lossless = EncoderConfig::new().with_lossless(true);
    let encoded = zenavif::encode_rgb8(img.as_ref(), &lossless, stop())
        .expect("automatic lossless finds a backend");
    let decoded = zenavif::decode(&encoded.avif_file).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (16, 16));
}

#[test]
fn automatic_animation_uses_svt_for_420_and_444_and_falls_back_for_12bit() {
    let frames: Vec<AnimationFrame> = (0..2)
        .map(|k| AnimationFrame {
            pixels: Img::new(
                rgb8(32, 32)
                    .into_buf()
                    .into_iter()
                    .map(|p| Rgb::new(p.r.wrapping_add(k * 40), p.g, p.b))
                    .collect(),
                32,
                32,
            ),
            duration_ms: 50,
        })
        .collect();
    let s420 = EncoderConfig::new()
        .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
        .speed(8);
    assert_eq!(
        zenavif::encode_animation_rgb8(&frames, &s420, stop())
            .unwrap()
            .avif_file,
        zenavif::encode_animation_rgb8(
            &frames,
            &s420.clone().backend(Av1Backend::Zenav1Svt),
            stop()
        )
        .unwrap()
        .avif_file
    );
    let s444 = EncoderConfig::new()
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
        .speed(8);
    assert_eq!(
        zenavif::encode_animation_rgb8(&frames, &s444, stop())
            .unwrap()
            .avif_file,
        zenavif::encode_animation_rgb8(
            &frames,
            &s444.clone().backend(Av1Backend::Zenav1Svt),
            stop()
        )
        .unwrap()
        .avif_file
    );
    let s12 = EncoderConfig::new()
        .bit_depth(zenavif::EncodeBitDepth::Twelve)
        .speed(8);
    assert_eq!(
        zenavif::encode_animation_rgb8(&frames, &s12, stop())
            .unwrap()
            .avif_file,
        zenavif::encode_animation_rgb8(&frames, &s12.clone().backend(Av1Backend::Zenravif), stop())
            .unwrap()
            .avif_file
    );
    assert!(
        zenavif::encode_animation_rgb8(&frames, &s12.backend(Av1Backend::Zenav1Svt), stop())
            .is_err()
    );
}

/// Sol P1 #2: direct zenravif animation must refuse SVT tuning, as stills do.
#[test]
fn zenravif_animation_refuses_svt_tuning() {
    let config = EncoderConfig::new()
        .backend(Av1Backend::Zenravif)
        .with_svt_tuning(SvtTuning::new().sharpness(3));
    let rgb = [AnimationFrame {
        pixels: rgb8(16, 16),
        duration_ms: 40,
    }];
    let Err(err) = zenavif::encode_animation_rgb8(&rgb, &config, stop()) else {
        panic!("zenravif animation accepted SVT tuning");
    };
    assert!(err.to_string().contains("SVT"), "{err}");
    let rgba = [AnimationFrameRgba {
        pixels: Img::new(vec![Rgba::new(1, 2, 3, 200); 256], 16, 16),
        duration_ms: 40,
    }];
    let Err(err) = zenavif::encode_animation_rgba8(&rgba, &config, stop()) else {
        panic!("zenravif RGBA animation accepted SVT tuning");
    };
    assert!(err.to_string().contains("SVT"), "{err}");
}

/// Sol P1 #5: an AOM configuration refusal carries the backend's own reason.
#[cfg(all(feature = "zenav1-aom-encode", feature = "encode-imazen"))]
#[test]
fn aom_configuration_refusals_are_owned_errors() {
    let err = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Aom)
        .color_model(zenavif::EncodeColorModel::YCbCr)
        .with_lossless(true)
        .validate()
        .unwrap_err();
    assert!(
        matches!(err, zenavif::ValidationError::BackendRefused { .. }),
        "{err:?}"
    );
}

/// The stored associated samples and the AVIF association flag must agree.
#[cfg(feature = "zenav1-aom-encode")]
#[test]
fn aom_encodes_associated_alpha_instead_of_only_signaling_it() {
    use crate::pixel_support::BufTestExt as _;
    use zenavif::{EncodeAlphaMode, EncodeBitDepth, EncodeColorModel};
    let base = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Aom)
        .quality(100.0)
        .color_model(EncodeColorModel::Rgb)
        .alpha_color_mode(EncodeAlphaMode::Premultiplied);
    let img = Img::new(vec![Rgba::new(40u8, 80, 120, 128); 19 * 17], 19, 17);
    let out = zenavif::encode_rgba8(img.as_ref(), &base, stop()).unwrap();
    let decoded = zenavif::decode(&out.avif_file).unwrap();
    assert!(
        decoded
            .try_as_imgref::<Rgba<u8>>()
            .unwrap()
            .pixels()
            .all(|p| p == Rgba::new(40, 80, 120, 128))
    );
    assert!(
        zenavif::encode_rgba8(img.as_ref(), &base.clone().with_lossless(true), stop()).is_err()
    );
    let img = Img::new(
        vec![Rgba::new(40u16 * 257, 80 * 257, 120 * 257, 32776); 19 * 17],
        19,
        17,
    );
    let high = zenavif::encode_rgba16(
        img.as_ref(),
        &base.bit_depth(EncodeBitDepth::Twelve),
        stop(),
    )
    .unwrap();
    let decoded = zenavif::decode(&high.avif_file).unwrap();
    assert!(
        decoded
            .try_as_imgref::<Rgba<u16>>()
            .unwrap()
            .pixels()
            .all(|p| p.r.abs_diff(40 * 257) <= 32
                && p.g.abs_diff(80 * 257) <= 32
                && p.b.abs_diff(120 * 257) <= 32
                && p.a.abs_diff(32776) <= 16)
    );
    if let Some(dir) = std::env::var_os("AVIF_WRAPPER_ORACLE_OUT") {
        for (name, bytes) in [
            ("aom-premult-8.avif", out.avif_file),
            ("aom-premult-12.avif", high.avif_file),
        ] {
            std::fs::write(std::path::Path::new(&dir).join(name), bytes).unwrap();
        }
    }
}

/// Lossless 12-bit identity encodes from 16-bit input narrow to the nearest
/// code on every backend, so AOM and zenravif decode bit-identically (colour
/// and alpha), and the automatic choice decodes the same pixels.
#[cfg(all(feature = "zenav1-aom-encode", feature = "encode-imazen"))]
#[test]
fn lossless_twelve_bit_is_bit_identical_across_backends() {
    use crate::pixel_support::BufTestExt as _;
    use zenavif::EncodeColorModel;
    let (w, h) = (17usize, 13usize);
    let rgba: Vec<Rgba<u16>> = (0..w * h)
        .map(|i| {
            Rgba::new(
                (i * 173 + 32769) as u16,
                (i * 113 + 16387) as u16,
                (i * 239 + 123) as u16,
                (i * 37 + 49151) as u16,
            )
        })
        .collect();
    let rgb: Vec<Rgb<u16>> = rgba.iter().map(|p| Rgb::new(p.r, p.g, p.b)).collect();
    let base = EncoderConfig::new()
        .bit_depth(EncodeBitDepth::Twelve)
        .with_lossless(true)
        .color_model(EncodeColorModel::Rgb)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444);
    let with = |b: Option<Av1Backend>| match b {
        Some(b) => base.clone().backend(b),
        None => base.clone(),
    };
    let decode_rgb = |b| {
        let e = zenavif::encode_rgb16(Img::new(rgb.as_slice(), w, h), &with(b), stop()).unwrap();
        let d = zenavif::decode(&e.avif_file).unwrap();
        d.try_as_imgref::<Rgb<u16>>()
            .expect("16-bit RGB")
            .pixels()
            .collect::<Vec<_>>()
    };
    let decode_rgba = |b| {
        let e = zenavif::encode_rgba16(Img::new(rgba.as_slice(), w, h), &with(b), stop()).unwrap();
        let d = zenavif::decode(&e.avif_file).unwrap();
        d.try_as_imgref::<Rgba<u16>>()
            .expect("16-bit RGBA")
            .pixels()
            .collect::<Vec<_>>()
    };
    let aom = Some(Av1Backend::Zenav1Aom);
    let ravif = Some(Av1Backend::Zenravif);
    let svt = Some(Av1Backend::Zenav1Svt);
    assert_eq!(
        decode_rgb(aom),
        decode_rgb(ravif),
        "RGB colour AOM vs ravif"
    );
    assert_eq!(
        decode_rgb(svt),
        decode_rgb(ravif),
        "RGB colour SVT vs ravif"
    );
    assert_eq!(decode_rgb(None), decode_rgb(ravif), "automatic RGB");
    assert_eq!(
        decode_rgba(aom),
        decode_rgba(ravif),
        "RGBA colour and alpha AOM vs ravif"
    );
    assert_eq!(
        decode_rgba(svt),
        decode_rgba(ravif),
        "RGBA colour and alpha SVT vs ravif"
    );
    assert_eq!(decode_rgba(None), decode_rgba(ravif), "automatic RGBA");
}
