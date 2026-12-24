//! The stable SVT tuning surface (`SvtTuning` / `SvtTune`) reaches the
//! zenav1-svt encoder and is refused, not dropped, on other backends.

#![cfg(feature = "zenav1-svt")]

use almost_enough::{StopToken, Unstoppable};
use imgref::Img;
use rgb::Rgb;
use zenavif::{Av1Backend, EncodeChromaSubsampling, EncoderConfig, SvtTune, SvtTuning};

fn stop() -> StopToken {
    StopToken::new(Unstoppable)
}

fn textured_rgb8(w: usize, h: usize) -> Img<Vec<Rgb<u8>>> {
    let mut pixels = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let n = ((x * 7919 + y * 104_729) % 61) as u8;
            pixels.push(Rgb {
                r: ((x * 255) / w) as u8 ^ n,
                g: ((y * 255) / h) as u8,
                b: (((x + y) * 255) / (w + h)) as u8 ^ (n / 2),
            });
        }
    }
    Img::new(pixels, w, h)
}

fn svt() -> EncoderConfig {
    EncoderConfig::new()
        .backend(Av1Backend::Zenav1Svt)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
        .quality(60.0)
        .speed(6)
}

#[test]
fn still_image_tuning_changes_the_bitstream_and_decodes() {
    let img = textured_rgb8(96, 80);
    let plain = zenavif::encode_rgb8(img.as_ref(), &svt(), stop()).expect("untuned SVT encode");
    let tuned_config = svt().with_svt_tuning(SvtTuning::still_image());
    assert_eq!(tuned_config.svt_tuning().tune_value(), SvtTune::StillImage);
    let tuned =
        zenavif::encode_rgb8(img.as_ref(), &tuned_config, stop()).expect("tuned SVT encode");
    assert_ne!(
        plain.avif_file, tuned.avif_file,
        "tune IQ (QM, variance boost, sharpness 7) must reach the encoder"
    );
    for file in [&plain.avif_file, &tuned.avif_file] {
        let decoded = zenavif::decode(file).expect("decode");
        assert_eq!((decoded.width(), decoded.height()), (96, 80));
    }
}

#[test]
fn untuned_tuning_is_byte_identical_to_no_tuning() {
    let img = textured_rgb8(64, 64);
    let plain = zenavif::encode_rgb8(img.as_ref(), &svt(), stop()).expect("encode");
    let same = zenavif::encode_rgb8(
        img.as_ref(),
        &svt().with_svt_tuning(SvtTuning::new()),
        stop(),
    )
    .expect("encode");
    assert_eq!(plain.avif_file, same.avif_file);
}

#[test]
fn individual_controls_reach_the_encoder() {
    let img = textured_rgb8(96, 80);
    let plain = zenavif::encode_rgb8(img.as_ref(), &svt(), stop()).expect("encode");
    for tuning in [
        SvtTuning::new().quantization_matrices(Some((4, 10))),
        SvtTuning::new().variance_boost(Some(3)),
        SvtTuning::new().tune(SvtTune::Ssim),
    ] {
        let out = zenavif::encode_rgb8(img.as_ref(), &svt().with_svt_tuning(tuning), stop())
            .unwrap_or_else(|e| panic!("{tuning:?}: {e}"));
        assert_ne!(plain.avif_file, out.avif_file, "{tuning:?} changed nothing");
    }
}

#[test]
fn svt_tuning_is_refused_on_zenravif() {
    let img = textured_rgb8(32, 32);
    let config = EncoderConfig::new()
        .backend(Av1Backend::Zenravif)
        .with_svt_tuning(SvtTuning::still_image());
    let err = zenavif::encode_rgb8(img.as_ref(), &config, stop())
        .expect_err("SVT tuning must not be silently dropped by zenravif");
    assert!(err.to_string().contains("SVT"), "{err}");
}

mod zencodec_adapter {
    use zenavif::{AvifCustomParams, AvifEncoderConfig, EncodeChromaSubsampling, SvtTuning};
    use zencodec::encode::{Effort, EncodeParams, EncoderConfig as _};
    use zencodec::estimate::ImageCharacteristics;
    use zenpixels::PixelFormat;

    fn svt(chroma: EncodeChromaSubsampling) -> AvifEncoderConfig {
        let mut config = AvifEncoderConfig::new();
        *config.inner_mut() = config
            .inner()
            .clone()
            .backend(zenavif::Av1Backend::Zenav1Svt)
            .chroma_subsampling(chroma);
        config
    }

    /// Animation receipts follow the SVT chroma and depth limits.
    #[test]
    fn svt_animation_receipts_admit_444_and_refuse_12_bit() {
        use EncodeChromaSubsampling::{Yuv420, Yuv422, Yuv444};
        use zenavif::EncodeBitDepth::{Eight, Ten, Twelve};

        let image = ImageCharacteristics::new(32, 32, PixelFormat::RGB8_SRGB).with_frame_count(3);
        let resolve = |chroma, depth| {
            let mut config = svt(chroma);
            *config.inner_mut() = config.inner().clone().bit_depth(depth);
            config.try_resolve_operating_point(&image)
        };
        for depth in [Eight, Ten] {
            let point420 = resolve(Yuv420, depth).unwrap();
            let point444 = resolve(Yuv444, depth).unwrap();
            assert_ne!(
                point420.resolved_fingerprint(),
                point444.resolved_fingerprint()
            );
            assert!(resolve(Yuv422, depth).is_err());
        }
        for chroma in [Yuv420, Yuv444] {
            let Err(err) = resolve(chroma, Twelve) else {
                panic!("SVT admitted 12-bit animation with {chroma:?}");
            };
            assert!(err.to_string().contains("12-bit"), "{err}");
        }
    }

    /// Sol P1 #4: native presets without a wrapper-speed spelling (M8) resolve.
    #[test]
    fn native_svt_presets_without_wrapper_speeds_resolve() {
        let image = ImageCharacteristics::new(64, 48, PixelFormat::RGB8_SRGB);
        for native in [2, 5, 8] {
            let params = EncodeParams::new().with_effort(Effort::codec_specific(native));
            let point = svt(EncodeChromaSubsampling::Yuv420)
                .try_resolve_operating_point_with(&params, &image)
                .unwrap();
            assert_eq!(point.effective_native_effort(), Some(native));
        }
    }

    /// Sol P1 #4: the receipt records the whole SVT tuning, so replay on a
    /// fresh template reproduces the resolved identity.
    #[test]
    fn replay_on_a_fresh_template_restores_the_full_tuning() {
        let image = ImageCharacteristics::new(64, 48, PixelFormat::RGB8_SRGB);
        let tuning = SvtTuning::new()
            .quantization_matrices(Some((4, 9)))
            .variance_boost(Some(3))
            .screen_content(Some(true))
            .ac_bias(1.5)
            .sharpness(-2);
        let mut tuned = svt(EncodeChromaSubsampling::Yuv420);
        *tuned.inner_mut() = tuned.inner().clone().with_svt_tuning(tuning);
        let params = EncodeParams::new();
        let point = tuned
            .try_resolve_operating_point_with(&params, &image)
            .unwrap();
        let custom = point
            .resolved_custom_as::<AvifCustomParams>()
            .expect("AVIF receipt");
        assert_eq!(custom.svt_tuning(), Some(tuning));
        let replay = point.apply_to_params(&params);
        let fresh = AvifEncoderConfig::new()
            .try_resolve_operating_point_with(&replay, &image)
            .unwrap();
        assert_eq!(fresh.resolved_fingerprint(), point.resolved_fingerprint());
    }
}
