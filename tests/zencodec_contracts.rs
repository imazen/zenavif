use std::borrow::Cow;

use zenavif::AvifDecoderConfig;
use zencodec::decode::{
    Decode, DecodeJob, DecodeParams, DecoderConfig, DynDecoderConfig, GainMapRender,
    StreamingDecode,
};
use zencodec::gainmap::{DecodedGainMap, GainMapSource};

#[test]
fn decode_params_and_erased_extract_gain_map() {
    let data = std::fs::read("tests/vectors/libavif/seine_sdr_gainmap_srgb.avif").unwrap();
    let config = AvifDecoderConfig::new();
    let params = DecodeParams::new().with_gain_map_render(GainMapRender::Components);
    let from_params = params
        .apply_job(config.clone().job())
        .decoder(Cow::Borrowed(&data), &[])
        .unwrap()
        .decode()
        .unwrap();
    let mut job = config.dyn_job();
    job.set_extract_gain_map(true);
    let from_erased = job
        .into_decoder(Cow::Borrowed(&data), &[])
        .unwrap()
        .decode()
        .unwrap();
    let mut job = config.dyn_job();
    job.set_extract_gain_map(true);
    job.set_extract_gain_map(false);
    let disabled = job
        .into_decoder(Cow::Borrowed(&data), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert!(disabled.extras::<GainMapSource>().is_none());
    assert!(disabled.extras::<DecodedGainMap>().is_none());
    let a = from_params.extras::<GainMapSource>().unwrap();
    let b = from_erased.extras::<GainMapSource>().unwrap();
    assert_eq!(a.data, b.data);
    assert_eq!(a.metadata, b.metadata);
    let a = from_params.extras::<DecodedGainMap>().unwrap();
    let b = from_erased.extras::<DecodedGainMap>().unwrap();
    assert_eq!(a.metadata, b.metadata);
    for y in 0..a.height() {
        assert_eq!(a.pixels.as_view().row(y), b.pixels.as_view().row(y));
    }
}

#[test]
fn crop_hint_preserves_the_canvas_and_strip_adapter_is_exact() {
    let data = include_bytes!("vectors/libavif/kodim03_yuv420_8bpc.avif");
    let config = AvifDecoderConfig::new();
    let params = DecodeParams::new().with_crop_hint(zenpixels::PixelRect::new(1, 2, 8, 9));
    let mut decoder = config
        .dyn_job_with(&params)
        .into_decoder(Cow::Borrowed(data), &[])
        .unwrap();
    let descriptor = decoder.prepare_output().unwrap().unwrap();
    let output = decoder.decode().unwrap();
    assert_eq!(&descriptor, output.buffer().format());
    assert_eq!(
        (output.pixels().width(), output.pixels().height()),
        (768, 512)
    );
    let mut strips = config
        .job()
        .streaming_decoder(Cow::Borrowed(data), &[])
        .unwrap();
    let mut next_y = 0;
    while let Some(strip) = strips.next_strip().unwrap() {
        assert_eq!(strip.start_y, next_y);
        let zenpixels::Strip::Packed(band) = strip.strip else {
            panic!("AVIF advertises packed strips");
        };
        assert_eq!(band.format(), &descriptor);
        for y in 0..band.height() {
            assert_eq!(band.row(y), output.pixels().row(next_y));
            next_y += 1;
        }
    }
    assert_eq!(next_y, output.pixels().height());
    assert!(strips.next_strip().unwrap().is_none());
}

#[test]
fn before_eof_preference_is_unavailable_for_buffered_decode() {
    let params = DecodeParams::new().with_prefer_streaming(true);
    let configured = params.apply_config(AvifDecoderConfig::new());
    assert_eq!(configured.prefers_streaming(), None);
}

#[test]
fn decode_errors_survive_erasure() {
    zencodec_testkit::check_decode_error_envelope(AvifDecoderConfig::new(), b"").unwrap();
}

#[cfg(feature = "encode")]
mod encode {
    use super::*;
    use zenavif::{Av1Backend, AvifEncoderConfig, EncodeBitDepth};
    use zenavif_parse::{AV1Metadata, AvifParser};
    use zencodec::encode::{EncodeJob, EncodeParams, Encoder, EncoderConfig, Fidelity};
    use zencodec::errors::ResolutionError;
    use zencodec::gainmap::{
        GainMapChannels, GainMapColorSpace, GainMapComponent, GainMapInfo, GainMapMetadata,
        SignedFraction, UnsignedFraction,
    };
    use zencodec::{ImageFormat, Resolution, ResolutionUnit, ResourceLimits, UnsupportedOperation};
    use zencodec_testkit::TestImage;
    use zenpixels::{AlphaMode, ColorSpace, PixelBuf, PixelFormat, SampleLayout};

    fn config() -> AvifEncoderConfig {
        let mut config = AvifEncoderConfig::new().with_effort_u32(10);
        *config.inner_mut() = config
            .inner()
            .clone()
            .backend(Av1Backend::Zenravif)
            .threads(Some(1));
        config
    }

    #[test]
    fn capability_and_fidelity_conformance() {
        let img = TestImage::rgb8_gradient(24, 20);
        let config = config();
        assert_eq!(
            AvifEncoderConfig::capabilities().native_gray(),
            cfg!(feature = "encode-mono")
        );
        assert!(AvifEncoderConfig::capabilities().push_rows());
        zencodec_testkit::check_fidelity_honesty(config, AvifDecoderConfig::new(), &img).unwrap();
    }

    #[test]
    fn declared_animation_begin_rejects_unsupported_descriptor() {
        let accepted = TestImage::rgb8_gradient(24, 20);
        let unsupported = PixelFormat::new(
            SampleLayout::CMYK8,
            ColorSpace::untagged(4, AlphaMode::None),
        )
        .unwrap();
        let rejected = PixelBuf::new(24, 20, unsupported).unwrap();
        zencodec_testkit::check_animation_begin_refusal(
            config(),
            accepted.as_slice(),
            rejected.as_view(),
            zencodec_testkit::ExpectedError::Unsupported(UnsupportedOperation::PixelFormat),
        )
        .unwrap();
    }

    #[test]
    fn checked_fidelity_uses_the_native_quality_dial() {
        let config = config();
        let target = Fidelity::codec_quality(80.0);
        let approximate = Fidelity::ssim2(85.0);
        config.check_fidelity_target(target).unwrap();
        assert!(config.check_fidelity_target(approximate).is_err());
        let (index, selected) = config.select_fidelity(&[approximate, target]).unwrap();
        assert_eq!(index, 1);
        assert_eq!(selected.inner().quality_value(), 80.0);
        assert_eq!(selected.resolved_target_fidelity(), Some(target));
        let img = TestImage::rgb8_gradient(32, 24);
        let a = EncodeParams::new()
            .with_fidelity(target)
            .apply(config.clone())
            .unwrap()
            .encode(img.as_slice())
            .unwrap();
        let b = config
            .with_quality(80.0)
            .job()
            .encoder()
            .unwrap()
            .encode(img.as_slice())
            .unwrap();
        assert_eq!(a.data(), b.data());
    }

    #[cfg(feature = "encode-imazen")]
    #[test]
    fn encode_params_lossless_preserves_rgb_even_under_zero_alpha() {
        let config = config();
        let spec = PixelFormat::RGBA8_SRGB;
        let samples: Vec<_> = (0..32 * 24)
            .flat_map(|i| {
                [
                    (i * 13) as u8,
                    (i * 7) as u8,
                    i as u8,
                    if i % 2 == 0 { 0 } else { 127 },
                ]
            })
            .collect();
        let pixels = PixelBuf::from_bytes(samples, 32, 24, spec).unwrap();
        let request = EncodeParams::new().with_fidelity(Fidelity::Lossless);
        let bytes = request
            .apply(config.clone())
            .unwrap()
            .encode(pixels.as_view())
            .unwrap();
        let decoded = AvifDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(bytes.data()), &[])
            .unwrap()
            .decode()
            .unwrap();
        let pixels = pixels.as_view();
        for y in 0..pixels.height() {
            assert_eq!(decoded.pixels().row(y), pixels.row(y));
        }

        let conflict = request.with_custom(
            zenavif::AvifCustomParams::new().with_color_model(zenavif::EncodeColorModel::YCbCr),
        );
        assert!(conflict.apply(config).is_err());
    }

    #[test]
    fn encode_params_report_buffered_output_honestly() {
        use zencodec::encode::{ResolutionAdjustment, ResolutionAxis};
        use zencodec::estimate::ImageCharacteristics;

        let config = config();
        assert_eq!(
            config
                .clone()
                .with_prefer_streaming(true)
                .prefers_streaming(),
            None
        );
        let params = EncodeParams::new().with_prefer_streaming(true);
        let image = ImageCharacteristics::new(32, 24, PixelFormat::RGB8_SRGB);
        let point = config
            .try_resolve_operating_point_with(&params, &image)
            .unwrap();
        assert!(point.adjustments().iter().any(|adjustment| matches!(
            adjustment,
            ResolutionAdjustment::IgnoredUnsupported {
                axis: ResolutionAxis::Streaming,
                ..
            }
        )));
    }

    fn mono_gain_map() -> DecodedGainMap {
        let desc = PixelFormat::new(
            SampleLayout::GRAY8,
            ColorSpace::untagged(1, AlphaMode::None),
        )
        .unwrap();
        let samples = (0u8..64).map(|n| 64 + n * 2).collect();
        let pixels = PixelBuf::from_bytes(samples, 8, 8, desc).unwrap();
        let channel = GainMapComponent::new(
            SignedFraction::ZERO,
            SignedFraction::try_new(2, 1).unwrap(),
            UnsignedFraction::try_new(1, 1).unwrap(),
            SignedFraction::ZERO,
            SignedFraction::ZERO,
        )
        .unwrap();
        let params = GainMapMetadata::new(
            GainMapChannels::Shared(channel),
            UnsignedFraction::ZERO,
            UnsignedFraction::try_new(2, 1).unwrap(),
            GainMapColorSpace::Base,
        )
        .unwrap();
        DecodedGainMap::try_new(pixels, GainMapInfo::new(params, 8, 8, 1)).unwrap()
    }

    #[test]
    fn encoded_gain_map_carries_raw_and_wrapped_av1_verbatim() {
        let img = TestImage::rgb8_gradient(32, 24);
        let base = config().with_quality(80.0).job();
        let initial = base
            .with_gain_map_pixels(mono_gain_map())
            .unwrap()
            .encoder()
            .unwrap()
            .encode(img.as_slice())
            .unwrap();
        let render = |data: Vec<u8>, mode| {
            AvifDecoderConfig::new()
                .job()
                .with_gain_map_render(mode)
                .decoder(Cow::Owned(data), &[])
                .unwrap()
                .decode()
                .unwrap()
        };
        let initial = initial.into_vec();
        let components = render(initial.clone(), GainMapRender::Components);
        let source = components.extras::<GainMapSource>().unwrap();
        let recon_mode = GainMapRender::ReconstructHdr {
            target_headroom: None,
        };
        let reference = render(initial.clone(), recon_mode);
        let parser = AvifParser::from_bytes(&initial).unwrap();
        let initial_base = parser.primary_data().unwrap();
        assert_eq!(parser.gain_map_data().unwrap().unwrap(), source.data);
        let mut mux = zenavif_serialize::Aviffy::new();
        mux.set_monochrome(true);
        let wrapped = mux.to_vec(&source.data, None, 8, 8, 8);

        for data in [source.data.clone(), wrapped] {
            let input = GainMapSource::new(data, ImageFormat::Avif, source.metadata.clone());
            let bytes = config()
                .with_quality(80.0)
                .job()
                .with_gain_map_encoded(input)
                .unwrap()
                .encoder()
                .unwrap()
                .encode(img.as_slice())
                .unwrap()
                .into_vec();
            let parsed = AvifParser::from_bytes(&bytes).unwrap();
            assert_eq!(parsed.primary_data().unwrap(), initial_base);
            assert_eq!(parsed.gain_map_data().unwrap().unwrap(), source.data);
            assert_eq!(parsed.gain_map_metadata(), parser.gain_map_metadata());
            let roundtrip = render(bytes, recon_mode);
            for y in 0..reference.pixels().height() {
                assert_eq!(reference.pixels().row(y), roundtrip.pixels().row(y));
            }
        }
        if let Some(dir) = std::env::var_os("AVIF_ZENCODEC_ORACLE_OUT") {
            std::fs::write(std::path::Path::new(&dir).join("gain-map.avif"), initial).unwrap();
        }
    }

    #[test]
    fn high_depth_gain_samples_survive_as_u16_components() {
        let base = TestImage::rgb8_gradient(32, 24);
        let mut params = mono_gain_map().metadata.params;
        for (bits, layout, channels) in [
            (10, SampleLayout::GRAY16, 1),
            (12, SampleLayout::RGB16, 3),
            (16, SampleLayout::GRAY16, 1),
        ] {
            let bit_depth = bits.min(12);
            if channels == 3 {
                params = params
                    .with_headrooms(
                        UnsignedFraction::try_new(2, 1).unwrap(),
                        UnsignedFraction::ZERO,
                    )
                    .unwrap()
                    .with_backward_direction(true)
                    .unwrap();
            }
            let spec =
                PixelFormat::new(layout, ColorSpace::untagged(channels, AlphaMode::None)).unwrap();
            let samples = (0..64)
                .flat_map(|i| {
                    (0..channels).flat_map(move |c| {
                        let code = 5000 + 843 * i + 722 * u16::from(c);
                        code.to_ne_bytes()
                    })
                })
                .collect();
            let pixels = PixelBuf::from_bytes(samples, 8, 8, spec).unwrap();
            let metadata = GainMapInfo::new(params.clone(), 8, 8, channels).with_bit_depth(bits);
            let map = DecodedGainMap::try_new(pixels, metadata).unwrap();
            let bytes = config()
                .job()
                .with_gain_map_pixels(map)
                .unwrap()
                .encoder()
                .unwrap()
                .encode(base.as_slice())
                .unwrap()
                .into_vec();
            let output = AvifDecoderConfig::new()
                .job()
                .with_gain_map_render(GainMapRender::ReconstructHdr {
                    target_headroom: None,
                })
                .decoder(Cow::Borrowed(&bytes), &[])
                .unwrap()
                .decode()
                .unwrap();
            let raw = output.extras::<GainMapSource>().unwrap();
            let map = output.extras::<DecodedGainMap>().unwrap();
            assert_eq!(raw.metadata.bit_depth, bit_depth);
            assert_eq!(map.metadata.bit_depth, bit_depth);
            assert_eq!(map.pixels.format().layout(), layout);
            assert_eq!(map.metadata.params.direction(), params.direction());
            assert_eq!(map.metadata.params.channels(), params.channels());
            let av1 = AV1Metadata::parse_av1_bitstream(&raw.data).unwrap();
            assert_eq!(av1.bit_depth, bit_depth);
            assert_eq!(av1.monochrome, channels == 1);
            assert!(av1.full_range);
            if channels == 3 {
                assert_eq!(av1.matrix_coefficients, 0);
                // The base uses BT.601 and this fixture declares no alternate
                // color. Only the gain-map item can supply this RGB nclx.
                assert!(
                    bytes
                        .windows(19)
                        .any(|b| b == b"\0\0\0\x13colrnclx\0\x02\0\x02\0\0\x80")
                );
            }
            let coded =
                zenavif::decode_av1_obu_yuv(&raw.data, zenavif::DecodeBackend::Rav1dSafe).unwrap();
            let max = (1u32 << bit_depth) - 1;
            for y in 0..8 {
                let view = map.pixels.as_view();
                for x in 0..8 {
                    let i = y * 8 + x;
                    let planes = if channels == 1 {
                        [coded.y[i], 0, 0]
                    } else {
                        [coded.v[i], coded.y[i], coded.u[i]]
                    };
                    let row = view.row(y as u32);
                    for (c, code) in planes.into_iter().take(usize::from(channels)).enumerate() {
                        let pos = (x * usize::from(channels) + c) * 2;
                        let sample = u16::from_ne_bytes([row[pos], row[pos + 1]]);
                        assert_eq!(u32::from(sample), (u32::from(code) * 65535 + max / 2) / max);
                    }
                }
            }
            if let Some(dir) = std::env::var_os("AVIF_ZENCODEC_ORACLE_OUT") {
                let dir = std::path::Path::new(&dir);
                std::fs::write(dir.join(format!("gain-map-{bits}.avif")), bytes).unwrap();
                let view = map.pixels.as_view();
                let samples: Vec<_> = (0..8)
                    .flat_map(|y| view.row(y).as_chunks::<2>().0)
                    .flat_map(|word| u16::from_ne_bytes(*word).to_le_bytes())
                    .collect();
                std::fs::write(dir.join(format!("gain-map-{bits}.u16le")), samples).unwrap();
            }
        }
    }

    #[test]
    fn packed_and_normalized_gain_codes_produce_the_same_av1() {
        let base = TestImage::rgb8_gradient(32, 24);
        let params = mono_gain_map().metadata.params;
        let encode = |packing, pack: fn(u16) -> u16| {
            let layout = SampleLayout::GRAY16.try_with_packing(packing).unwrap();
            let spec = PixelFormat::new(layout, ColorSpace::untagged(1, AlphaMode::None)).unwrap();
            let bytes = (0..64).flat_map(|i| pack(i * 16).to_ne_bytes()).collect();
            let pixels = PixelBuf::from_bytes(bytes, 8, 8, spec).unwrap();
            let metadata = GainMapInfo::new(params.clone(), 8, 8, 1).with_bit_depth(10);
            let map = DecodedGainMap::try_new(pixels, metadata).unwrap();
            let output = config()
                .job()
                .with_gain_map_pixels(map)
                .unwrap()
                .encoder()
                .unwrap()
                .encode(base.as_slice())
                .unwrap();
            AvifParser::from_bytes(output.data())
                .unwrap()
                .gain_map_data()
                .unwrap()
                .unwrap()
                .into_owned()
        };
        use zenpixels::BitPacking;
        let normalized = encode(BitPacking::Full, |code| {
            ((u32::from(code) * 65535 + 511) / 1023) as u16
        });
        assert_eq!(normalized, encode(BitPacking::U10_LSB, |code| code));
        assert_eq!(normalized, encode(BitPacking::P010, |code| code << 6));
    }

    #[test]
    fn gain_map_limits_and_animation_refusals_are_enforced() {
        use zencodec::errors::CodecErrorExt as _;
        let limits = ResourceLimits::none().with_max_width(7);
        let job = config()
            .job()
            .with_gain_map_pixels(mono_gain_map())
            .unwrap()
            .with_limits(limits);
        assert_eq!(job.resource_limits().unwrap().max_width, Some(7));
        assert_eq!(
            job.encoder().err().unwrap().error_category(),
            Some(zencodec::ErrorCategory::Resource(
                zencodec::errors::ResourceError::Limits(zencodec::errors::LimitKind::Pixels,)
            )),
        );
        let job = config()
            .job()
            .with_gain_map_pixels(mono_gain_map())
            .unwrap();
        assert_eq!(
            job.animation_frame_encoder()
                .err()
                .unwrap()
                .unsupported_operation(),
            Some(&UnsupportedOperation::GainMapEncode)
        );
        let map = mono_gain_map();
        let raw = GainMapSource::new(vec![0], ImageFormat::Avif, map.metadata.clone());
        assert!(
            config()
                .job()
                .with_gain_map_encoded(raw.clone().with_depth(1))
                .is_err()
        );
        assert!(config().job().with_gain_map_encoded(raw).is_err());
    }

    #[test]
    fn required_square_pixels_survive_rejected_resolution_updates() {
        let img = TestImage::rgb8_gradient(32, 24);
        for backend in [Av1Backend::Zenravif, Av1Backend::Zenav1Svt] {
            let mut config = config();
            *config.inner_mut() = config
                .inner()
                .clone()
                .backend(backend)
                .bit_depth(EncodeBitDepth::Eight);
            let mut job = config.job();
            job.try_set_resolution(Resolution {
                x: 2.5,
                y: 2.5,
                unit: ResolutionUnit::Unknown,
            })
            .unwrap();
            assert_eq!(
                job.try_set_resolution(Resolution {
                    x: 2.5,
                    y: 5.0,
                    unit: ResolutionUnit::Unknown
                }),
                Err(ResolutionError::NotRepresentable)
            );
            assert_eq!(
                job.try_set_resolution(Resolution {
                    x: 300.0,
                    y: 300.0,
                    unit: ResolutionUnit::Inch
                }),
                Err(ResolutionError::Unsupported)
            );
            let bytes = job.encoder().unwrap().encode(img.as_slice()).unwrap();
            let parsed = AvifParser::from_bytes(bytes.data()).unwrap();
            let pasp = parsed.pixel_aspect_ratio().unwrap();
            assert_eq!((pasp.h_spacing, pasp.v_spacing), (1, 1));
            let av1 = AV1Metadata::parse_av1_bitstream(&parsed.primary_data().unwrap()).unwrap();
            assert_eq!(
                (av1.max_frame_width.get(), av1.max_frame_height.get()),
                (32, 24)
            );
            if let Some(dir) = std::env::var_os("AVIF_ZENCODEC_ORACLE_OUT") {
                std::fs::write(
                    std::path::Path::new(&dir).join(format!("pasp-{backend:?}.avif")),
                    bytes.data(),
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn gain_map_decode_enforces_memory_and_pixel_budgets() {
        use zencodec::ErrorCategory;
        use zencodec::errors::{CodecErrorExt as _, LimitKind, ResourceError};

        // 32x32 RGB8 base (1024 px, 3072 B; RGBAF32 = 16384 B) + 64x64 GRAY8 gain map
        // (4096 px; 4096 B YUV + 4096 B raster = 8192 B live conversion peak).
        let img = TestImage::rgb8_gradient(32, 32);
        let gm_desc = PixelFormat::new(
            SampleLayout::GRAY8,
            ColorSpace::untagged(1, AlphaMode::None),
        )
        .unwrap();
        let gm_samples: Vec<u8> = (0..64 * 64).map(|i| ((i * 7) % 256) as u8).collect();
        let gm_pixels = PixelBuf::from_bytes(gm_samples, 64, 64, gm_desc).unwrap();
        let channel = GainMapComponent::new(
            SignedFraction::ZERO,
            SignedFraction::try_new(2, 1).unwrap(),
            UnsignedFraction::try_new(1, 1).unwrap(),
            SignedFraction::ZERO,
            SignedFraction::ZERO,
        )
        .unwrap();
        let params = GainMapMetadata::new(
            GainMapChannels::Shared(channel),
            UnsignedFraction::ZERO,
            UnsignedFraction::try_new(2, 1).unwrap(),
            GainMapColorSpace::Base,
        )
        .unwrap();
        let gain_map =
            DecodedGainMap::try_new(gm_pixels, GainMapInfo::new(params, 64, 64, 1)).unwrap();

        let encoded = config()
            .with_quality(80.0)
            .job()
            .with_gain_map_pixels(gain_map)
            .unwrap()
            .encoder()
            .unwrap()
            .encode(img.as_slice())
            .unwrap();
        let avif_bytes = encoded.into_vec();

        // 4096 bytes admits the 3072-byte base, but base + gain-map conversion peak (11264 B) exceeds it.
        let tight_mem = ResourceLimits::none().with_max_memory(4096);

        // BaseOnly without extract_gain_map must still succeed.
        AvifDecoderConfig::new()
            .job()
            .with_limits(tight_mem)
            .decoder(Cow::Borrowed(&avif_bytes), &[])
            .unwrap()
            .decode()
            .unwrap();

        let mem_limit_cat = Some(ErrorCategory::Resource(ResourceError::Limits(
            LimitKind::Memory,
        )));

        let err = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_mem)
            .with_extract_gain_map(true)
            .decoder(Cow::Borrowed(&avif_bytes), &[])
            .unwrap()
            .decode()
            .expect_err("extract_gain_map must enforce max_memory_bytes");
        assert_eq!(err.error_category(), mem_limit_cat);

        let err = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_mem)
            .with_gain_map_render(GainMapRender::Components)
            .decoder(Cow::Borrowed(&avif_bytes), &[])
            .unwrap()
            .decode()
            .expect_err("GainMapRender::Components must enforce max_memory_bytes");
        assert_eq!(err.error_category(), mem_limit_cat);

        let err = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_mem)
            .with_gain_map_render(GainMapRender::ReconstructHdr {
                target_headroom: None,
            })
            .decoder(Cow::Borrowed(&avif_bytes), &[])
            .unwrap()
            .decode()
            .expect_err("ReconstructHdr must enforce max_memory_bytes");
        assert_eq!(err.error_category(), mem_limit_cat);

        let stream_err = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_mem)
            .with_gain_map_render(GainMapRender::ReconstructHdr {
                target_headroom: None,
            })
            .streaming_decoder(Cow::Borrowed(&avif_bytes), &[])
            .err()
            .expect("streaming ReconstructHdr must enforce max_memory_bytes");
        assert_eq!(stream_err.error_category(), mem_limit_cat);

        // 12,000 bytes admits base (3072) + gain-map conversion peak (8192) = 11264,
        // but not RGBAF32 reconstruction (3072 + 4096 + 16384 = 23552).
        let mid_mem = ResourceLimits::none().with_max_memory(12_000);
        assert!(
            AvifDecoderConfig::new()
                .job()
                .with_limits(mid_mem)
                .with_gain_map_render(GainMapRender::Components)
                .decoder(Cow::Borrowed(&avif_bytes), &[])
                .unwrap()
                .decode()
                .is_ok()
        );
        let recon_err = AvifDecoderConfig::new()
            .job()
            .with_limits(mid_mem)
            .with_gain_map_render(GainMapRender::ReconstructHdr {
                target_headroom: None,
            })
            .decoder(Cow::Borrowed(&avif_bytes), &[])
            .unwrap()
            .decode()
            .expect_err("ReconstructHdr must account for RGBAF32 reconstruction buffer");
        assert_eq!(recon_err.error_category(), mem_limit_cat);

        // Roomy budget succeeds for ReconstructHdr too.
        let roomy_mem = ResourceLimits::none().with_max_memory(25_000);
        assert!(
            AvifDecoderConfig::new()
                .job()
                .with_limits(roomy_mem)
                .with_gain_map_render(GainMapRender::ReconstructHdr {
                    target_headroom: None,
                })
                .decoder(Cow::Borrowed(&avif_bytes), &[])
                .unwrap()
                .decode()
                .is_ok()
        );

        // Gain-map dimensions also respect max_pixels even when the base fits easily.
        let tight_px = ResourceLimits::none().with_max_pixels(2048);
        assert!(
            AvifDecoderConfig::new()
                .job()
                .with_limits(tight_px)
                .decoder(Cow::Borrowed(&avif_bytes), &[])
                .unwrap()
                .decode()
                .is_ok()
        );
        let px_err = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_px)
            .with_gain_map_render(GainMapRender::Components)
            .decoder(Cow::Borrowed(&avif_bytes), &[])
            .unwrap()
            .decode()
            .expect_err("gain map must enforce max_pixels");
        assert_eq!(
            px_err.error_category(),
            Some(ErrorCategory::Resource(ResourceError::Limits(
                LimitKind::Pixels
            )))
        );
    }

    #[test]
    fn gain_map_reconstruct_hdr_with_rotation_enforces_bake_budget() {
        use zencodec::ErrorCategory;
        use zencodec::errors::{CodecErrorExt as _, LimitKind, ResourceError};

        // 32x32 RGB8 base (3072 B; RGBAF32 = 16384 B) + 64x64 GRAY8 gain map
        // (4096 B raster) + irot=90 deg CCW (non-identity orientation).
        // Preserve peaks at 3072 + 4096 + 16384 = 23552 B.
        // Correct peaks during bake_orientation at gm_raster + 2 * hdr_f32 = 4096 + 32768 = 36864 B.
        let img = TestImage::rgb8_gradient(32, 32);
        let gm_desc = PixelFormat::new(
            SampleLayout::GRAY8,
            ColorSpace::untagged(1, AlphaMode::None),
        )
        .unwrap();
        let gm_samples: Vec<u8> = (0..64 * 64).map(|i| ((i * 7) % 256) as u8).collect();
        let gm_pixels = PixelBuf::from_bytes(gm_samples, 64, 64, gm_desc).unwrap();
        let channel = GainMapComponent::new(
            SignedFraction::ZERO,
            SignedFraction::try_new(2, 1).unwrap(),
            UnsignedFraction::try_new(1, 1).unwrap(),
            SignedFraction::ZERO,
            SignedFraction::ZERO,
        )
        .unwrap();
        let params = GainMapMetadata::new(
            GainMapChannels::Shared(channel),
            UnsignedFraction::ZERO,
            UnsignedFraction::try_new(2, 1).unwrap(),
            GainMapColorSpace::Base,
        )
        .unwrap();
        let gain_map =
            DecodedGainMap::try_new(gm_pixels, GainMapInfo::new(params, 64, 64, 1)).unwrap();

        let mut cfg = config().with_quality(80.0);
        *cfg.inner_mut() = cfg.inner().clone().rotation(1);
        let avif_bytes = cfg
            .job()
            .with_gain_map_pixels(gain_map)
            .unwrap()
            .encoder()
            .unwrap()
            .encode(img.as_slice())
            .unwrap()
            .into_vec();

        let mem_limit_cat = Some(ErrorCategory::Resource(ResourceError::Limits(
            LimitKind::Memory,
        )));

        // Preserve skips orientation bake, so 25_000 B succeeds.
        let preserve_mem = ResourceLimits::none().with_max_memory(25_000);
        assert!(
            AvifDecoderConfig::new()
                .job()
                .with_limits(preserve_mem)
                .with_orientation(zencodec::OrientationHint::Preserve)
                .with_gain_map_render(GainMapRender::ReconstructHdr {
                    target_headroom: None,
                })
                .decoder(Cow::Borrowed(&avif_bytes), &[])
                .unwrap()
                .decode()
                .is_ok()
        );

        // Correct bakes orientation after HDR reconstruction: 36_863 B (< 4096 + 2 * 16384) must fail.
        let just_under = ResourceLimits::none().with_max_memory(36_863);
        let err = AvifDecoderConfig::new()
            .job()
            .with_limits(just_under)
            .with_orientation(zencodec::OrientationHint::Correct)
            .with_gain_map_render(GainMapRender::ReconstructHdr {
                target_headroom: None,
            })
            .decoder(Cow::Borrowed(&avif_bytes), &[])
            .unwrap()
            .decode()
            .expect_err("ReconstructHdr + Correct must enforce gm_raster + 2 * hdr_f32");
        assert_eq!(err.error_category(), mem_limit_cat);

        let stream_err = AvifDecoderConfig::new()
            .job()
            .with_limits(just_under)
            .with_orientation(zencodec::OrientationHint::Correct)
            .with_gain_map_render(GainMapRender::ReconstructHdr {
                target_headroom: None,
            })
            .streaming_decoder(Cow::Borrowed(&avif_bytes), &[])
            .err()
            .expect("streaming ReconstructHdr + Correct must enforce gm_raster + 2 * hdr_f32");
        assert_eq!(stream_err.error_category(), mem_limit_cat);

        // Exact 36_864 B admits both buffered and streaming decode with Correct.
        let exact_bake = ResourceLimits::none().with_max_memory(36_864);
        assert!(
            AvifDecoderConfig::new()
                .job()
                .with_limits(exact_bake)
                .with_orientation(zencodec::OrientationHint::Correct)
                .with_gain_map_render(GainMapRender::ReconstructHdr {
                    target_headroom: None,
                })
                .decoder(Cow::Borrowed(&avif_bytes), &[])
                .unwrap()
                .decode()
                .is_ok()
        );
        assert!(
            AvifDecoderConfig::new()
                .job()
                .with_limits(exact_bake)
                .with_orientation(zencodec::OrientationHint::Correct)
                .with_gain_map_render(GainMapRender::ReconstructHdr {
                    target_headroom: None,
                })
                .streaming_decoder(Cow::Borrowed(&avif_bytes), &[])
                .is_ok()
        );
    }
}
