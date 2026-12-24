//! Full-resolution SVT stills must preserve format, planes, and source pixels.
#![cfg(feature = "zenav1-svt")]
use almost_enough::{StopToken, Unstoppable};
use imgref::ImgRef;
use rgb::{Rgb, Rgba};
use zenavif::{
    Av1Backend, EncodeBitDepth, EncodeChromaSubsampling, EncodeColorModel, EncoderConfig, PlanInput,
};

fn config() -> EncoderConfig {
    EncoderConfig::new()
        .backend(Av1Backend::Zenav1Svt)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
        .threads(Some(1))
        .speed(10)
}
fn stop() -> StopToken {
    StopToken::new(Unstoppable)
}
fn pixels(w: usize, h: usize, stride: usize) -> Vec<Rgb<u8>> {
    (0..(h - 1) * stride + w)
        .map(|i| Rgb {
            r: (i * 37) as u8,
            g: (i * 19 + i / 7) as u8,
            b: (i * 73 + i / 11) as u8,
        })
        .collect()
}

#[test]
fn ycbcr_444_retains_full_resolution_signaling_and_strided_input() {
    let (w, h, stride) = (65, 67, 69);
    let src = pixels(w, h, stride);
    let img = ImgRef::new_stride(&src, w, h, stride);
    let cfg = config().quality(83.0);
    cfg.validate_for_input(PlanInput::rgb8(w as u32, h as u32))
        .unwrap();
    assert!(
        zenavif::backend_router::query_still_backends(&cfg, PlanInput::rgb8(w as u32, h as u32))
            .iter()
            .find(|r| r.backend == Av1Backend::Zenav1Svt)
            .unwrap()
            .supported()
    );
    let out = zenavif::encode_rgb8(img, &cfg, stop()).unwrap();
    let decoder =
        zenavif::ManagedAvifDecoder::new(&out.avif_file, &zenavif::DecoderConfig::default())
            .unwrap();
    let info = decoder.probe_info().unwrap();
    assert_eq!(info.matrix_coefficients.0, 6);
    assert_eq!(info.chroma_sampling, zenavif::ChromaSampling::Cs444);
    let parser = zenavif_parse::AvifParser::from_owned_with_config(
        out.avif_file.clone(),
        &Default::default(),
        &Unstoppable,
    )
    .unwrap();
    let payload = parser.primary_data().unwrap();
    let metadata = zenavif_parse::AV1Metadata::parse_av1_bitstream(&payload).unwrap();
    assert_eq!(metadata.seq_profile, 1);
    assert_eq!(metadata.matrix_coefficients, 6);
    let decoded = zenavif::decode_av1_obu_yuv(&payload, zenavif::DecodeBackend::Rav1dSafe).unwrap();
    assert_eq!((decoded.subsampling_x, decoded.subsampling_y), (0, 0));
    assert_eq!((decoded.width_uv, decoded.height_uv), (w, h));
    let packed: Vec<_> = img.rows().flat_map(|r| r.iter().copied()).collect();
    let tight = zenavif::encode_rgb8(ImgRef::new(&packed, w, h), &cfg, stop()).unwrap();
    assert_eq!(out.avif_file, tight.avif_file);
}

#[test]
fn identity_444_lossless_preserves_all_rgb_and_rgba_samples() {
    for (w, h) in [(1, 1), (7, 9), (65, 67)] {
        let stride = w + 3;
        let src = pixels(w, h, stride);
        let image = ImgRef::new_stride(&src, w, h, stride);
        let expected: Vec<_> = image.rows().flat_map(|r| r.iter().copied()).collect();
        for speed in [1, 4, 6, 10] {
            let cfg = config()
                .color_model(EncodeColorModel::Rgb)
                .with_lossless(true)
                .speed(speed);
            cfg.validate_for_input(PlanInput::rgb8(w as u32, h as u32))
                .unwrap();
            let out = zenavif::encode_rgb8(image, &cfg, stop()).unwrap();
            let decoded = zenavif::decode(&out.avif_file).unwrap();
            let actual = decoded.as_view().as_imgref::<Rgb<u8>>().unwrap();
            assert_eq!(*actual.buf(), expected.as_slice(), "{w}x{h} speed {speed}");
            let rgba: Vec<_> = expected
                .iter()
                .enumerate()
                .map(|(i, p)| Rgba {
                    r: p.r,
                    g: p.g,
                    b: p.b,
                    a: (i * 41) as u8,
                })
                .collect();
            let out = zenavif::encode_rgba8(ImgRef::new(&rgba, w, h), &cfg, stop()).unwrap();
            let decoded = zenavif::decode(&out.avif_file).unwrap();
            assert_eq!(
                *decoded.as_view().as_imgref::<Rgba<u8>>().unwrap().buf(),
                rgba.as_slice(),
                "RGB including alpha-zero color and alpha must be exact: {w}x{h} speed {speed}"
            );
        }
    }
}

#[test]
fn ten_bit_ratchet_444_uses_the_native_admission_and_preserves_plane_geometry() {
    use svtav1::avif::{AvifEncoder, ChromaSubsampling, NativePreset, SvtReference};
    use zenavif::backend_router::{StillInput, query_still_backends};

    let (w, h) = (65, 51);
    let src: Vec<Rgb<u16>> = (0..w * h)
        .map(|i| {
            let x = i % w;
            let y = i / w;
            Rgb {
                r: ((x * 65535) / (w - 1)) as u16,
                g: ((y * 65535) / (h - 1)) as u16,
                b: (((x + y) * 65535) / (w + h - 2)) as u16,
            }
        })
        .collect();
    let img = ImgRef::new(&src, w, h);
    let input = StillInput::Rgb16 {
        width: w as u32,
        height: h as u32,
    };
    for (speed, native_preset) in [(6, 7), (9, 9), (10, 9)] {
        let native = AvifEncoder::new()
            .with_reference(SvtReference::Ratchet)
            .with_chroma_subsampling(ChromaSubsampling::Yuv444)
            .with_bit_depth(10)
            .with_speed(NativePreset::new(native_preset).unwrap());
        let native_supported = native.validate_configuration().is_ok();
        if speed == 6 {
            assert!(native_supported, "the existing M7 path must encode");
        }
        let cfg = config()
            .bit_depth(EncodeBitDepth::Ten)
            .speed(speed)
            .quality(85.0);
        assert_eq!(
            cfg.validate_for_input(input.plan_input()).is_ok(),
            native_supported,
            "speed {speed}"
        );
        let reports = query_still_backends(&cfg, input);
        let report = reports
            .iter()
            .find(|r| r.backend == Av1Backend::Zenav1Svt)
            .unwrap();
        assert_eq!(report.supported(), native_supported, "speed {speed}");

        let result = zenavif::encode_rgb16(img, &cfg, stop());
        if !native_supported {
            assert!(result.is_err(), "speed {speed}: port refused this preset");
            continue;
        }
        let out = result.unwrap();
        let decoder =
            zenavif::ManagedAvifDecoder::new(&out.avif_file, &zenavif::DecoderConfig::default())
                .unwrap();
        let info = decoder.probe_info().unwrap();
        assert_eq!(info.chroma_sampling, zenavif::ChromaSampling::Cs444);
        assert_eq!(info.bit_depth, 10);
        let parser = zenavif_parse::AvifParser::from_owned_with_config(
            out.avif_file,
            &Default::default(),
            &Unstoppable,
        )
        .unwrap();
        let payload = parser.primary_data().unwrap();
        let metadata = zenavif_parse::AV1Metadata::parse_av1_bitstream(&payload).unwrap();
        assert_eq!(metadata.seq_profile, 1);
        assert_eq!(metadata.bit_depth, 10);
        let decoded =
            zenavif::decode_av1_obu_yuv(&payload, zenavif::DecodeBackend::Rav1dSafe).unwrap();
        assert_eq!((decoded.subsampling_x, decoded.subsampling_y), (0, 0));
        assert_eq!((decoded.width_uv, decoded.height_uv), (w, h));
    }
}

#[test]
fn twelve_bit_444_encodes_and_identity_420_remains_explicit_error() {
    let src = pixels(8, 8, 8);
    let cfg = config().bit_depth(EncodeBitDepth::Twelve);
    cfg.validate_for_input(PlanInput::rgb8(8, 8))
        .expect("12-bit 4:4:4 still must validate on SVT");
    let out = zenavif::encode_rgb8(ImgRef::new(&src, 8, 8), &cfg, stop())
        .expect("12-bit 4:4:4 still must encode on SVT");
    let parser = zenavif_parse::AvifParser::from_bytes(&out.avif_file).unwrap();
    let av1c = parser.av1_config().unwrap();
    assert_eq!(av1c.profile, 2);
    assert_eq!(av1c.bit_depth, 12);
    assert_eq!(
        (av1c.chroma_subsampling_x, av1c.chroma_subsampling_y),
        (0, 0)
    );
    zenavif::decode(&out.avif_file).unwrap();

    let cfg = config()
        .color_model(EncodeColorModel::Rgb)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv420);
    assert!(cfg.validate().is_err());
    assert!(zenavif::encode_rgb8(ImgRef::new(&src, 8, 8), &cfg, stop()).is_err());
}

#[test]
fn trait_lossless_keeps_the_svt_native_mode_and_source_samples() {
    use zencodec::encode::{EncoderConfig as _, Fidelity};
    let (w, h) = (17, 19);
    let source = pixels(w, h, w);
    let mut encoder = zenavif::AvifEncoderConfig::new();
    *encoder.inner_mut() = config().color_model(EncodeColorModel::Rgb);
    let encoder = encoder.with_fidelity(Fidelity::Lossless);
    assert_eq!(encoder.resolved_target_fidelity(), Some(Fidelity::Lossless));
    let output = encoder.encode_rgb8(ImgRef::new(&source, w, h)).unwrap();
    let decoded = zenavif::decode(output.data()).unwrap();
    assert_eq!(
        *decoded.as_view().as_imgref::<Rgb<u8>>().unwrap().buf(),
        source.as_slice()
    );
}

#[test]
fn high_precision_input_supports_10bit_lossless_and_refuses_8bit_narrowing() {
    let widen10 = |v: u16| ((u32::from(v) * 65535 + 511) / 1023) as u16;
    let input = vec![
        Rgb {
            r: widen10(1),
            g: widen10(512),
            b: widen10(1023),
        };
        8 * 8
    ];
    let config = config()
        .color_model(EncodeColorModel::Rgb)
        .with_lossless(true);
    config
        .validate_for_input(
            zenavif::backend_router::StillInput::Rgb16 {
                width: 8,
                height: 8,
            }
            .plan_input(),
        )
        .expect("10-bit lossless RGB16 on SVT must validate");
    let encoded = zenavif::encode_rgb16(ImgRef::new(&input, 8, 8), &config, stop()).unwrap();
    let decoded = zenavif::decode(&encoded.avif_file).unwrap();
    assert_eq!(
        *decoded.as_view().as_imgref::<Rgb<u16>>().unwrap().buf(),
        input.as_slice()
    );

    let narrow_8 = config.clone().bit_depth(EncodeBitDepth::Eight);
    assert!(
        narrow_8
            .validate_for_input(
                zenavif::backend_router::StillInput::Rgb16 {
                    width: 8,
                    height: 8,
                }
                .plan_input(),
            )
            .is_err()
    );
    let error = zenavif::encode_rgb16(ImgRef::new(&input, 8, 8), &narrow_8, stop()).unwrap_err();
    assert!(error.to_string().contains("10-bit"), "{error}");

    let widen12 = |v: u16| ((u32::from(v) * 65535 + 2047) / 4095) as u16;
    let input12 = vec![
        Rgb {
            r: widen12(1),
            g: widen12(2048),
            b: widen12(4095),
        };
        8 * 8
    ];
    let twelve = config.bit_depth(EncodeBitDepth::Twelve);
    let encoded12 = zenavif::encode_rgb16(ImgRef::new(&input12, 8, 8), &twelve, stop())
        .expect("12-bit Profile 2 lossless RGB16 on SVT must succeed");
    let decoded12 = zenavif::decode(&encoded12.avif_file).unwrap();
    assert_eq!(
        *decoded12.as_view().as_imgref::<Rgb<u16>>().unwrap().buf(),
        input12.as_slice()
    );
}

#[test]
fn eight_bit_ycbcr_normalizes_rgb_and_rgba_by_source_depth() {
    let rgb = vec![Rgb::new(64u8, 128, 192); 32 * 32];
    let wide = vec![Rgb::new(64u16 * 257, 128 * 257, 192 * 257); 32 * 32];
    let rgba = vec![Rgba::new(64u8, 128, 192, 85); 32 * 32];
    let wide_alpha = vec![Rgba::new(64u16 * 257, 128 * 257, 192 * 257, 85 * 257); 32 * 32];
    for chroma in [
        EncodeChromaSubsampling::Yuv444,
        EncodeChromaSubsampling::Yuv420,
    ] {
        let cfg = config()
            .chroma_subsampling(chroma)
            .bit_depth(EncodeBitDepth::Eight);
        let expected = zenavif::encode_rgb8(ImgRef::new(&rgb, 32, 32), &cfg, stop()).unwrap();
        let actual = zenavif::encode_rgb16(ImgRef::new(&wide, 32, 32), &cfg, stop()).unwrap();
        let first_pixel = |file: &[u8]| {
            let image = zenavif::decode(file).unwrap();
            image.as_view().as_imgref::<Rgb<u8>>().unwrap().buf()[0]
        };
        assert_eq!(
            first_pixel(&actual.avif_file),
            first_pixel(&expected.avif_file)
        );
        assert_eq!(actual.avif_file, expected.avif_file);

        let expected = zenavif::encode_rgba8(ImgRef::new(&rgba, 32, 32), &cfg, stop()).unwrap();
        let actual =
            zenavif::encode_rgba16(ImgRef::new(&wide_alpha, 32, 32), &cfg, stop()).unwrap();
        assert_eq!(actual.avif_file, expected.avif_file);
    }
}
