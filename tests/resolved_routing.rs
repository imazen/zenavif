#![cfg(feature = "encode")]
use almost_enough::{StopToken, Unstoppable};
use imgref::Img;
use rgb::{Rgb, Rgba};
#[cfg(feature = "zenav1-aom-encode")]
use zenavif::EncodeBitDepth;
use zenavif::backend_router::{
    BackendSelection, Effort, ParityReference, RouteCalibration, RouteReason, RoutingRequest,
    StillPolicy,
};
use zenavif::{Av1Backend, EncodeChromaSubsampling, EncoderConfig, PlanInput};
fn stop() -> StopToken {
    StopToken::new(Unstoppable)
}
fn config(backend: Av1Backend) -> EncoderConfig {
    EncoderConfig::new()
        .backend(backend)
        .speed(10)
        .threads(Some(1))
        .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
}
#[test]
fn rejects_invalid_effort_and_incompatible_parity_before_encoding() {
    for e in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
        assert!(Effort::new(e).is_err());
    }
    let request = RoutingRequest::default()
        .with_policy(StillPolicy::SvtParity(ParityReference::Mainline431))
        .with_backend(BackendSelection::Explicit(Av1Backend::Zenravif));
    assert!(
        config(Av1Backend::Zenravif)
            .resolve_route(request, PlanInput::rgb8(32, 32))
            .is_err()
    );
    assert!(
        config(Av1Backend::Zenravif)
            .resolve_route(RoutingRequest::default(), PlanInput::rgb8(0, 32))
            .is_err()
    );
}
#[test]
fn uncalibrated_route_executes_preferred_backend_and_rejects_changed_input() {
    let cfg = config(Av1Backend::Zenravif);
    let route = cfg
        .resolve_route(RoutingRequest::default(), PlanInput::rgb8(32, 32))
        .unwrap();
    assert_eq!(route.reason(), RouteReason::PreferredBackendSupported);
    assert_eq!(route.calibration(), RouteCalibration::Unavailable);
    let image = Img::new(vec![Rgb::new(80, 100, 120); 32 * 32], 32, 32);
    let routed = route.encode_rgb8(image.as_ref(), stop()).unwrap();
    let explicit = zenavif::encode_rgb8(image.as_ref(), &cfg, stop()).unwrap();
    assert_eq!(routed.avif_file, explicit.avif_file);
    zenavif::decode(&routed.avif_file).unwrap();
    let wrong = Img::new(vec![Rgb::new(80, 100, 120); 16 * 16], 16, 16);
    assert!(route.encode_rgb8(wrong.as_ref(), stop()).is_err());
    let wrong_kind = Img::new(vec![Rgba::new(80, 100, 120, 128); 32 * 32], 32, 32);
    assert!(route.encode_rgba8(wrong_kind.as_ref(), stop()).is_err());
}
#[cfg(feature = "zenav1-aom-encode")]
#[test]
fn twelve_bit_is_served_in_place_by_svt_and_yuv422_falls_back_to_aom() {
    let cfg = config(Av1Backend::Zenav1Svt).bit_depth(EncodeBitDepth::Twelve);
    let route = cfg
        .resolve_route(RoutingRequest::default(), PlanInput::rgb8(32, 32))
        .unwrap();
    assert_eq!(route.backend(), Av1Backend::Zenav1Svt);
    assert_eq!(route.reason(), RouteReason::PreferredBackendSupported);
    let img = Img::new(vec![Rgb::new(80, 100, 120); 32 * 32], 32, 32);
    let routed = route.encode_rgb8(img.as_ref(), stop()).unwrap();
    let explicit = zenavif::encode_rgb8(img.as_ref(), route.config(), stop()).unwrap();
    assert_eq!(routed.avif_file, explicit.avif_file);
    let parser = zenavif_parse::AvifParser::from_owned_with_config(
        routed.avif_file.clone(),
        &Default::default(),
        &Unstoppable,
    )
    .unwrap();
    assert_eq!(parser.primary_metadata().unwrap().bit_depth, 12);
    zenavif::decode(&routed.avif_file).unwrap();

    // 4:2:2 still falls back from SVT to AOM and fails under explicit SVT.
    let cfg_422 = config(Av1Backend::Zenav1Svt).chroma_subsampling(EncodeChromaSubsampling::Yuv422);
    let route_422 = cfg_422
        .resolve_route(RoutingRequest::default(), PlanInput::rgb8(32, 32))
        .unwrap();
    assert_eq!(route_422.backend(), Av1Backend::Zenav1Aom);
    assert_eq!(route_422.reason(), RouteReason::CapabilityFallback);
    let exact =
        RoutingRequest::default().with_backend(BackendSelection::Explicit(Av1Backend::Zenav1Svt));
    assert!(
        cfg_422
            .resolve_route(exact, PlanInput::rgb8(32, 32))
            .is_err()
    );
}
/// **Alpha no longer forces a fallback away from aom — it is served in place.**
///
/// This test used to assert `assert_ne!(route.backend(), Zenav1Aom)`, because
/// the aom seam refused RGBA outright and the router had to route around it.
/// The seam now emits the auxiliary Cs400 full-range item AVIF requires, so
/// routing away would be routing away from a backend that supports the
/// request. The assertion is inverted rather than deleted: the property worth
/// gating was never "some other backend runs", it is that **the encode keeps
/// the alpha**, and that half is unchanged and still asserted below.
#[cfg(feature = "zenav1-aom-encode")]
#[test]
fn alpha_is_served_by_aom_in_place_and_the_rgba_encode_keeps_alpha() {
    let cfg = config(Av1Backend::Zenav1Aom);
    let route = cfg
        .resolve_route(RoutingRequest::default(), PlanInput::rgba8(32, 32))
        .unwrap();
    assert_eq!(
        route.backend(),
        Av1Backend::Zenav1Aom,
        "aom supports auxiliary alpha now; routing away from it would be a stale capability model"
    );
    assert_eq!(
        route.reason(),
        RouteReason::PreferredBackendSupported,
        "and the reason must say the preferred backend was supported, not that it fell back"
    );
    let img = Img::new(vec![Rgba::new(80, 100, 120, 128); 32 * 32], 32, 32);
    let out = route.encode_rgba8(img.as_ref(), stop()).unwrap();
    assert!(
        out.alpha_byte_size > 0,
        "the auxiliary alpha item must carry bytes"
    );
    zenavif::decode(&out.avif_file).unwrap();
}
#[cfg(feature = "zenav1-svt")]
#[test]
fn parity_and_native_research_resolution_are_wired_into_real_svt_execution() {
    let cfg = config(Av1Backend::Zenravif);
    let request = RoutingRequest::default()
        .with_policy(StillPolicy::SvtParity(ParityReference::Mainline431))
        .with_effort(Effort::new(1.0).unwrap());
    let route = cfg.resolve_route(request, PlanInput::rgb8(32, 32)).unwrap();
    assert_eq!(route.backend(), Av1Backend::Zenav1Svt);
    assert_eq!(route.reason(), RouteReason::StrictParity);
    assert_eq!(route.primary_native_settings().value, -1);
    assert!(
        route
            .primary_native_settings()
            .reference
            .unwrap()
            .contains("svt-mainline-4.3.1")
    );
    assert!(
        route
            .config()
            .clone()
            .backend(Av1Backend::Zenravif)
            .validate()
            .is_err()
    );
    let img = Img::new(vec![Rgb::new(80, 100, 120); 32 * 32], 32, 32);
    let out = route.encode_rgb8(img.as_ref(), stop()).unwrap();
    zenavif::decode(&out.avif_file).unwrap();
    assert!(
        cfg.resolve_route(request, PlanInput::rgba8(32, 32))
            .is_err()
    );
}

#[cfg(all(feature = "zenav1-aom-encode", feature = "zenav1-svt"))]
#[test]
fn both_deep_input_entry_points_execute_and_preserve_requested_depth_and_alpha() {
    let deep = PlanInput {
        width: 32,
        height: 32,
        input_is_16bit: true,
        input_has_alpha: false,
    };
    let cfg = config(Av1Backend::Zenav1Svt).bit_depth(EncodeBitDepth::Twelve);
    let route = cfg.resolve_route(RoutingRequest::default(), deep).unwrap();
    assert_eq!(route.backend(), Av1Backend::Zenav1Svt);
    let rgb = Img::new(vec![Rgb::new(12345u16, 23456, 34567); 1024], 32, 32);
    let out = route.encode_rgb16(rgb.as_ref(), stop()).unwrap();
    let parser = zenavif_parse::AvifParser::from_owned_with_config(
        out.avif_file.clone(),
        &Default::default(),
        &Unstoppable,
    )
    .unwrap();
    assert_eq!(parser.primary_metadata().unwrap().bit_depth, 12);
    zenavif::decode(&out.avif_file).unwrap();
    let rgba = Img::new(vec![Rgba::new(12345u16, 23456, 34567, 32768); 1024], 32, 32);
    let route = config(Av1Backend::Zenav1Aom)
        .resolve_route(
            RoutingRequest::default(),
            PlanInput {
                input_has_alpha: true,
                ..deep
            },
        )
        .unwrap();
    // zenav1-aom serves alpha in place (see
    // alpha_is_served_by_aom_in_place_and_the_rgba_encode_keeps_alpha), so a
    // 16-bit RGBA request stays on the preferred backend.
    assert_eq!(route.backend(), Av1Backend::Zenav1Aom);
    let out = route.encode_rgba16(rgba.as_ref(), stop()).unwrap();
    assert!(out.alpha_byte_size > 0);
    zenavif::decode(&out.avif_file).unwrap();
}

#[cfg(all(feature = "zenav1-svt", feature = "__expert"))]
#[test]
fn fingerprints_distinguish_native_effort_and_pinned_reference() {
    let cfg = config(Av1Backend::Zenav1Svt);
    let input = PlanInput::rgb8(32, 32);
    let route = |reference, effort| {
        cfg.resolve_route(
            RoutingRequest::default()
                .with_policy(StillPolicy::SvtParity(reference))
                .with_effort(Effort::new(effort).unwrap()),
            input,
        )
        .unwrap()
    };
    let main = route(ParityReference::Mainline431, 1.0);
    let hybrid = route(ParityReference::Ratchet, 1.0);
    let fast = route(ParityReference::Mainline431, 0.0);
    assert_ne!(
        zenavif::sweep::fingerprint(main.config()),
        zenavif::sweep::fingerprint(hybrid.config())
    );
    assert_ne!(
        zenavif::sweep::fingerprint(main.config()),
        zenavif::sweep::fingerprint(fast.config())
    );
}

#[cfg(all(feature = "zenav1-svt", feature = "__expert"))]
#[test]
fn explicit_zen_enhancement_is_encoded_and_cannot_be_dropped_by_routing() {
    use zenavif::backend_router::SvtEnhancement;
    let cfg = config(Av1Backend::Zenav1Svt);
    let input = PlanInput::rgb8(128, 128);
    // Effort 0.0 -> speed 10 -> SVT preset 9: `DeepSearch` re-evaluates the
    // search-effort ladders at enc_mode -1, which changes winners at fast
    // presets; at preset 0/-1 the ladders already sit at their deepest tier
    // and the enhancement is byte-inert by design.
    let request = RoutingRequest::default().with_effort(Effort::new(0.0).unwrap());
    let plain = cfg.resolve_route(request, input).unwrap();
    let enhanced_request = request.with_svt_enhancement(SvtEnhancement::DeepSearch);
    let enhanced = cfg.resolve_route(enhanced_request, input).unwrap();
    let replanned = enhanced
        .config()
        .resolve_route(RoutingRequest::default(), input)
        .unwrap();
    assert_eq!(
        replanned.primary_native_settings(),
        enhanced.primary_native_settings()
    );
    assert_eq!(replanned.svt_enhancements(), enhanced.svt_enhancements());
    assert!(
        enhanced
            .svt_enhancements()
            .contains(SvtEnhancement::DeepSearch)
    );
    // A deterministic textured image: on flat input the deepest-tier
    // candidate set collapses to the same winners the preset search picks,
    // which made `DeepSearch` byte-inert and failed `assert_ne` below.
    let pixels: Vec<Rgb<u8>> = (0..128 * 128)
        .map(|i| {
            let (x, y) = (i % 128, i / 128);
            Rgb::new(
                ((x * 37 + y * 91 + x * y * 3) % 256) as u8,
                ((x * 53 + y * 17 + x * y * 7 + 40) % 256) as u8,
                ((x * 11 + y * 71 + x * x + 90) % 256) as u8,
            )
        })
        .collect();
    let image = Img::new(pixels, 128, 128);
    let a = plain.encode_rgb8(image.as_ref(), stop()).unwrap();
    let b = enhanced.encode_rgb8(image.as_ref(), stop()).unwrap();
    assert_ne!(a.avif_file, b.avif_file);
    zenavif::decode(&b.avif_file).unwrap();
    assert!(
        cfg.resolve_route(
            enhanced_request.with_backend(BackendSelection::Explicit(Av1Backend::Zenravif)),
            input
        )
        .is_err()
    );
    assert!(
        cfg.resolve_route(
            enhanced_request.with_policy(StillPolicy::SvtParity(ParityReference::Mainline431)),
            input
        )
        .is_err()
    );
    // An effort-only change used to be refused because the removed
    // `AomIntraEdgeFilter` variant was preset-scoped; the surviving
    // `DeepSearch` validates at every effort (allintra 4:2:0 8-bit), so no
    // request-knob change on this test's dimensions produces a refusal.
    #[cfg(feature = "__expert")]
    assert_ne!(
        zenavif::sweep::fingerprint(plain.config()),
        zenavif::sweep::fingerprint(enhanced.config())
    );
}

#[cfg(all(
    feature = "encode-mono",
    feature = "zenav1-svt",
    feature = "zenav1-aom-encode"
))]
#[test]
fn monochrome_query_encode_and_strided_input_agree() {
    use zenavif::backend_router::{StillInput, query_still_backends};
    let input = StillInput::Gray8 {
        width: 17,
        height: 19,
    };
    let pixels: Vec<u8> = (0..23 * 19)
        .map(|i| ((i * 31 + i / 23) % 256) as u8)
        .collect();
    let padded = imgref::Img::new_stride(pixels, 17, 19, 23);
    let tight = Img::new(padded.rows().flatten().copied().collect::<Vec<_>>(), 17, 19);
    for backend in [
        Av1Backend::Zenravif,
        Av1Backend::Zenav1Svt,
        Av1Backend::Zenav1Aom,
    ] {
        for depth in [
            EncodeBitDepth::Eight,
            EncodeBitDepth::Ten,
            EncodeBitDepth::Twelve,
        ] {
            let cfg = config(backend).bit_depth(depth);
            let report = query_still_backends(&cfg, input)
                .into_iter()
                .find(|r| r.backend == backend)
                .unwrap();
            let encoded = zenavif::encode_gray8(padded.as_ref(), &cfg, stop());
            assert_eq!(
                report.supported(),
                encoded.is_ok(),
                "{backend:?} {depth:?}: {report:?} {encoded:?}"
            );
            if report.supported() {
                let route = cfg
                    .resolve_route(
                        RoutingRequest::default().with_backend(BackendSelection::Explicit(backend)),
                        input,
                    )
                    .unwrap();
                let bytes = route
                    .encode_gray8(tight.as_ref(), stop())
                    .unwrap()
                    .avif_file;
                assert_eq!(bytes, encoded.unwrap().avif_file);
                zenavif::decode(&bytes).unwrap();
                let rgb = Img::new(vec![Rgb::new(0, 0, 0); 17 * 19], 17, 19);
                assert!(route.encode_rgb8(rgb.as_ref(), stop()).is_err());
            }
        }
    }
    let research = config(Av1Backend::Zenav1Svt)
        .resolve_route(
            RoutingRequest::default()
                .with_backend(BackendSelection::Explicit(Av1Backend::Zenav1Svt))
                .with_effort(Effort::new(1.0).unwrap()),
            input,
        )
        .unwrap();
    assert_eq!(research.primary_native_settings().value, -1);
    zenavif::decode(
        &research
            .encode_gray8(tight.as_ref(), stop())
            .unwrap()
            .avif_file,
    )
    .unwrap();
    assert!(
        config(Av1Backend::Zenav1Svt)
            .resolve_route(
                RoutingRequest::default()
                    .with_policy(StillPolicy::SvtParity(ParityReference::Mainline431)),
                input
            )
            .is_err()
    );
}

#[cfg(all(feature = "encode-mono", feature = "zenav1-svt"))]
#[test]
fn svt_research_presets_encode_primary_grayscale() {
    use zencodec::encode::{Effort as SharedEffort, EncoderConfig as _};

    let image = (0..64 * 48)
        .map(|i| ((i * 29 + i / 64) % 256) as u8)
        .collect::<Vec<_>>();
    let format = &zenpixels::formats::GRAY8_SRGB;
    let pixels = zenpixels::PixelView::from_bytes(&image, 64, 48, format).unwrap();
    let input = zencodec::estimate::ImageCharacteristics::new(64, 48, format.clone());
    let mut template = zenavif::AvifEncoderConfig::new();
    *template.inner_mut() = config(Av1Backend::Zenav1Svt);
    for preset in [-3, -2] {
        let config = template
            .clone()
            .try_with_effort(SharedEffort::codec_specific(preset))
            .unwrap();
        let point = config.try_resolve_operating_point(&input).unwrap();
        assert_eq!(point.effective_native_effort(), Some(preset));
        let encoded = config.encode(pixels.clone()).unwrap();
        zenavif::decode(encoded.data()).unwrap();
        if let Some(dir) = std::env::var_os("ZENAVIF_OPERATING_POINT_WITNESSES") {
            let dir = std::path::PathBuf::from(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("svt-gray-{preset}.avif")), encoded.data()).unwrap();
        }
    }
}

#[cfg(not(feature = "encode-mono"))]
#[test]
fn missing_monochrome_feature_is_reported_before_selection() {
    let source = zenavif::backend_router::StillInput::Gray8 {
        width: 17,
        height: 19,
    };
    assert!(
        config(Av1Backend::Zenravif)
            .resolve_route(RoutingRequest::default(), source)
            .is_err()
    );
}

#[cfg(feature = "routing-replay")]
#[test]
fn portable_replay_preserves_bytes_metadata_and_complete_cache_identity() {
    use zenavif::backend_router::ResolvedRoute;
    let build = "test-build-manifest-sha256";
    let cfg = config(Av1Backend::Zenravif)
        .xmp(b"<x:xmpmeta>test</x:xmpmeta>".to_vec())
        .content_light_level(1000, 400);
    let source = PlanInput::rgba8(17, 19);
    let route = cfg
        .resolve_route(RoutingRequest::default(), source)
        .unwrap();
    let json = route.to_replay_json(build).unwrap();
    let restored = ResolvedRoute::from_replay_json(&json, build).unwrap();
    assert_eq!(restored.to_replay_json(build).unwrap(), json);
    let image = Img::new(
        (0..17 * 19)
            .map(|i| Rgba::new(i as u8, (i * 13) as u8, (i * 17) as u8, 128))
            .collect::<Vec<_>>(),
        17,
        19,
    );
    let bytes = route
        .encode_rgba8(image.as_ref(), stop())
        .unwrap()
        .avif_file;
    assert_eq!(
        restored
            .encode_rgba8(image.as_ref(), stop())
            .unwrap()
            .avif_file,
        bytes
    );
    zenavif::decode(&bytes).unwrap();
    let key = route.cache_key(build, [0; 32]).unwrap();
    assert_eq!(key, restored.cache_key(build, [0; 32]).unwrap());
    assert_ne!(key, route.cache_key(build, [1; 32]).unwrap());
    assert_ne!(key, route.cache_key("different-build", [0; 32]).unwrap());
    let changed = cfg
        .xmp(b"different-metadata".to_vec())
        .resolve_route(RoutingRequest::default(), source)
        .unwrap();
    assert_ne!(key, changed.cache_key(build, [0; 32]).unwrap());
    assert!(ResolvedRoute::from_replay_json(&json, "different-build").is_err());
    for (field, value) in [
        ("schema", serde_json::json!(999)),
        ("features", serde_json::json!(["not-compiled"])),
        ("unknown", serde_json::json!(true)),
    ] {
        let mut record: serde_json::Value = serde_json::from_str(&json).unwrap();
        record[field] = value;
        assert!(
            ResolvedRoute::from_replay_json(&record.to_string(), build).is_err(),
            "{field}"
        );
    }
    let mut record: serde_json::Value = serde_json::from_str(&json).unwrap();
    record["config"]["unexpected_control"] = serde_json::json!(true);
    assert!(ResolvedRoute::from_replay_json(&record.to_string(), build).is_err());
    let unpinned = config(Av1Backend::Zenravif)
        .threads(None)
        .resolve_route(RoutingRequest::default(), source)
        .unwrap();
    assert!(unpinned.to_replay_json(build).is_err());
}

#[cfg(all(feature = "routing-replay", feature = "zenav1-svt"))]
#[test]
fn portable_replay_preserves_signed_preset_reference_and_enhancements() {
    use zenavif::backend_router::ResolvedRoute;
    #[cfg(feature = "__expert")]
    use zenavif::backend_router::SvtEnhancement;
    let image = Img::new(
        (0..32 * 32)
            .map(|i| Rgb::new(i as u8, (i * 13) as u8, (i * 17) as u8))
            .collect::<Vec<_>>(),
        32,
        32,
    );
    let requests = [
        RoutingRequest::default().with_policy(StillPolicy::SvtParity(ParityReference::Mainline431)),
        RoutingRequest::default().with_policy(StillPolicy::SvtParity(ParityReference::Ratchet)),
        #[cfg(feature = "__expert")]
        RoutingRequest::default().with_svt_enhancement(SvtEnhancement::DeepSearch),
    ];
    for request in requests {
        let route = config(Av1Backend::Zenav1Svt)
            .resolve_route(
                request.with_effort(Effort::new(1.0).unwrap()),
                PlanInput::rgb8(32, 32),
            )
            .unwrap();
        let json = route.to_replay_json("test-svt-build").unwrap();
        let restored = ResolvedRoute::from_replay_json(&json, "test-svt-build").unwrap();
        assert_eq!(
            restored.primary_native_settings(),
            route.primary_native_settings()
        );
        #[cfg(feature = "__expert")]
        assert_eq!(restored.svt_enhancements(), route.svt_enhancements());
        assert_eq!(
            restored
                .encode_rgb8(image.as_ref(), stop())
                .unwrap()
                .avif_file,
            route.encode_rgb8(image.as_ref(), stop()).unwrap().avif_file
        );
        let mut record: serde_json::Value = serde_json::from_str(&json).unwrap();
        let original = record.clone();
        record["effort"] = serde_json::json!(0.5);
        assert!(ResolvedRoute::from_replay_json(&record.to_string(), "test-svt-build").is_err());
        record = original;
        record["config"]["svt_route_preset"] = serde_json::json!(-2);
        assert!(ResolvedRoute::from_replay_json(&record.to_string(), "test-svt-build").is_err());
    }
}

#[cfg(all(
    feature = "routing-replay",
    feature = "zenav1-svt",
    not(feature = "__expert")
))]
#[test]
fn portable_replay_without_expert_rejects_nonzero_config_enhancements() {
    use zenavif::backend_router::ResolvedRoute;
    let route = config(Av1Backend::Zenav1Svt)
        .resolve_route(RoutingRequest::default(), PlanInput::rgb8(32, 32))
        .unwrap();
    let json = route.to_replay_json("test-svt-build").unwrap();
    let mut record: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(record["requested_enhancements"], serde_json::json!(0));
    assert_eq!(
        record["config"]["svt_route_enhancements"],
        serde_json::json!(0)
    );
    record["config"]["svt_route_enhancements"] = serde_json::json!(2);
    let err = ResolvedRoute::from_replay_json(&record.to_string(), "test-svt-build").unwrap_err();
    assert!(
        err.to_string().contains("SVT enhancements unavailable"),
        "unexpected error: {err}"
    );
}

#[cfg(all(
    feature = "zenav1-svt",
    feature = "zenav1-aom-encode",
    feature = "encode-imazen"
))]
#[test]
fn support_audit_refuses_ignored_controls_and_preserves_transfer_codes() {
    let source = PlanInput::rgb8(16, 16);
    let image = Img::new(vec![Rgb::new(64, 96, 128); 256], 16, 16);
    for backend in [Av1Backend::Zenav1Svt, Av1Backend::Zenav1Aom] {
        for cfg in [
            config(backend).matrix_coefficients(1),
            config(backend).color_primaries(5),
            config(backend).with_vaq(true, 2.0),
        ] {
            assert!(cfg.validate_still_input(source).is_err());
            assert!(zenavif::encode_rgb8(image.as_ref(), &cfg, stop()).is_err());
        }
        for tc in [1, 2, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18] {
            let cfg = config(backend).transfer_characteristics(tc);
            cfg.validate_still_input(source).unwrap();
            let encoded = zenavif::encode_rgb8(image.as_ref(), &cfg, stop()).unwrap();
            let parser = zenavif_parse::AvifParser::from_owned_with_config(
                encoded.avif_file.clone(),
                &Default::default(),
                &Unstoppable,
            )
            .unwrap();
            let actual_tc = match parser.nclx_color_info() {
                Some(zenavif_parse::ColorInformation::Nclx {
                    transfer_characteristics,
                    ..
                }) => *transfer_characteristics as u8,
                None => parser.primary_metadata().unwrap().transfer_characteristics,
                _ => panic!("nclx query returned ICC"),
            };
            assert_eq!(actual_tc, tc, "{backend:?}");
            zenavif::decode(&encoded.avif_file).unwrap();
        }
        let cfg = config(backend).quality(0.0);
        cfg.validate_still_input(source).unwrap();
        zenavif::encode_rgb8(image.as_ref(), &cfg, stop()).unwrap();
    }
}

#[cfg(all(feature = "zenav1-svt", feature = "zenav1-aom-encode"))]
#[test]
fn adapter_preserves_icc_and_explicit_cicp_independently() {
    let image = Img::new(vec![Rgb::new(80, 100, 120); 16 * 16], 16, 16);
    let icc = vec![42; 128]; // opaque metadata payload: this test does not interpret the profile
    for backend in [Av1Backend::Zenav1Svt, Av1Backend::Zenav1Aom] {
        let cfg = config(backend)
            .color_primaries(9)
            .transfer_characteristics(16)
            .icc_profile(icc.clone());
        let route = cfg
            .resolve_route(
                RoutingRequest::default().with_backend(BackendSelection::Explicit(backend)),
                PlanInput::rgb8(16, 16),
            )
            .unwrap();
        let encoded = route.encode_rgb8(image.as_ref(), stop()).unwrap();
        let parser = zenavif_parse::AvifParser::from_owned_with_config(
            encoded.avif_file,
            &Default::default(),
            &Unstoppable,
        )
        .unwrap();
        assert!(
            matches!(parser.color_info(), Some(zenavif_parse::ColorInformation::IccProfile(bytes)) if bytes == &icc)
        );
        assert!(matches!(
            parser.nclx_color_info(),
            Some(zenavif_parse::ColorInformation::Nclx {
                color_primaries: 9,
                transfer_characteristics: 16,
                ..
            })
        ));
    }
}

#[cfg(all(feature = "encode-mono", feature = "zenav1-aom-encode"))]
#[test]
fn monochrome_aom_range_matches_displayed_gray_samples() {
    for value in [0, 16, 64, 128, 235, 255] {
        let image = Img::new(vec![value; 16 * 16], 16, 16);
        let cfg = config(Av1Backend::Zenav1Aom).quality(100.0);
        let encoded = zenavif::encode_gray8(image.as_ref(), &cfg, stop()).unwrap();
        let decoded = zenavif::decode(&encoded.avif_file).unwrap();
        let rgb = decoded.as_view().as_imgref::<Rgb<u8>>().unwrap();
        for pixel in rgb.rows().flatten() {
            assert_eq!(*pixel, Rgb::new(value, value, value), "input gray={value}");
        }
    }
}

#[cfg(all(
    feature = "zenav1-svt",
    feature = "routing-replay",
    feature = "encode-mono"
))]
#[test]
fn film_grain_is_queried_encoded_replayed_and_never_dropped() {
    use zenavif::backend_router::{
        ResolvedRoute, StillInput, SvtFilmGrainConfig, SvtFilmGrainTable,
    };
    let mut table = SvtFilmGrainTable {
        apply_grain: true,
        num_y_points: 2,
        scaling_shift: 8,
        ar_coeff_shift: 6,
        ..Default::default()
    };
    table.scaling_points_y[0] = [0, 80];
    table.scaling_points_y[1] = [255, 80];
    let grain = SvtFilmGrainConfig::new().with_table(table);
    let cfg = config(Av1Backend::Zenav1Svt).with_svt_film_grain(grain);
    let source = PlanInput::rgb8(32, 32);
    let route = cfg
        .resolve_route(
            RoutingRequest::default()
                .with_policy(StillPolicy::SvtParity(ParityReference::Mainline431)),
            source,
        )
        .unwrap();
    let image = Img::new(vec![Rgb::new(128, 128, 128); 32 * 32], 32, 32);
    let encoded = route.encode_rgb8(image.as_ref(), stop()).unwrap();
    let plain_route = config(Av1Backend::Zenav1Svt)
        .resolve_route(
            RoutingRequest::default()
                .with_policy(StillPolicy::SvtParity(ParityReference::Mainline431)),
            source,
        )
        .unwrap();
    let plain = plain_route.encode_rgb8(image.as_ref(), stop()).unwrap();
    assert_ne!(plain.avif_file, encoded.avif_file);
    let decoded = zenavif::decode(&encoded.avif_file).unwrap();
    assert!(
        decoded
            .as_view()
            .as_imgref::<Rgb<u8>>()
            .unwrap()
            .rows()
            .flatten()
            .any(|p| *p != Rgb::new(128, 128, 128)),
        "grain must reach displayed samples"
    );
    let record = route.to_replay_json("grain-test-build").unwrap();
    let replay = ResolvedRoute::from_replay_json(&record, "grain-test-build").unwrap();
    assert_eq!(
        replay
            .encode_rgb8(image.as_ref(), stop())
            .unwrap()
            .avif_file,
        encoded.avif_file
    );
    assert_ne!(
        route.cache_key("grain-test-build", [0; 32]).unwrap(),
        plain_route.cache_key("grain-test-build", [0; 32]).unwrap()
    );
    #[cfg(feature = "__expert")]
    assert_ne!(
        zenavif::sweep::fingerprint(route.config()),
        zenavif::sweep::fingerprint(plain_route.config())
    );
    assert!(
        cfg.resolve_route(
            RoutingRequest::default()
                .with_backend(BackendSelection::Explicit(Av1Backend::Zenravif)),
            source
        )
        .is_err()
    );
    assert!(
        cfg.resolve_route(
            RoutingRequest::default(),
            StillInput::Gray8 {
                width: 32,
                height: 32
            }
        )
        .is_err()
    );
    let invalid =
        config(Av1Backend::Zenav1Svt).with_svt_film_grain(SvtFilmGrainConfig::denoise(51));
    assert!(
        invalid
            .resolve_route(RoutingRequest::default(), source)
            .is_err()
    );
    assert!(zenavif::encode_rgb8(image.as_ref(), &invalid, stop()).is_err());
}

#[cfg(all(
    feature = "encode-mono",
    feature = "zenav1-svt",
    feature = "zenav1-aom-encode"
))]
#[test]
fn support_matrix_matches_all_five_pixel_entry_points() {
    use zenavif::backend_router::{StillInput, query_still_backends};
    let rgb8 = Img::new(vec![Rgb::new(60u8, 100, 140); 17 * 19], 17, 19);
    let rgba8 = Img::new(vec![Rgba::new(60u8, 100, 140, 128); 17 * 19], 17, 19);
    let rgb16 = Img::new(vec![Rgb::new(15420u16, 25700, 35980); 17 * 19], 17, 19);
    let rgba16 = Img::new(
        vec![Rgba::new(15420u16, 25700, 35980, 32896); 17 * 19],
        17,
        19,
    );
    let gray = Img::new(vec![100u8; 17 * 19], 17, 19);
    let mut cells = 0;
    for backend in [
        Av1Backend::Zenravif,
        Av1Backend::Zenav1Svt,
        Av1Backend::Zenav1Aom,
    ] {
        for depth in [
            EncodeBitDepth::Eight,
            EncodeBitDepth::Ten,
            EncodeBitDepth::Twelve,
        ] {
            for chroma in [
                EncodeChromaSubsampling::Yuv420,
                EncodeChromaSubsampling::Yuv444,
            ] {
                for input in [
                    StillInput::Rgb8 {
                        width: 17,
                        height: 19,
                    },
                    StillInput::Rgba8 {
                        width: 17,
                        height: 19,
                    },
                    StillInput::Rgb16 {
                        width: 17,
                        height: 19,
                    },
                    StillInput::Rgba16 {
                        width: 17,
                        height: 19,
                    },
                    StillInput::Gray8 {
                        width: 17,
                        height: 19,
                    },
                ] {
                    let cfg = config(backend).bit_depth(depth).chroma_subsampling(chroma);
                    let report = query_still_backends(&cfg, input)
                        .into_iter()
                        .find(|r| r.backend == backend)
                        .unwrap();
                    let result = match input {
                        StillInput::Rgb8 { .. } => {
                            zenavif::encode_rgb8(rgb8.as_ref(), &cfg, stop())
                        }
                        StillInput::Rgba8 { .. } => {
                            zenavif::encode_rgba8(rgba8.as_ref(), &cfg, stop())
                        }
                        StillInput::Rgb16 { .. } => {
                            zenavif::encode_rgb16(rgb16.as_ref(), &cfg, stop())
                        }
                        StillInput::Rgba16 { .. } => {
                            zenavif::encode_rgba16(rgba16.as_ref(), &cfg, stop())
                        }
                        StillInput::Gray8 { .. } => {
                            zenavif::encode_gray8(gray.as_ref(), &cfg, stop())
                        }
                        _ => unreachable!("the matrix contains only its declared inputs"),
                    };
                    assert_eq!(
                        report.supported(),
                        result.is_ok(),
                        "{backend:?} {depth:?} {chroma:?} {input:?}: {report:?} {result:?}"
                    );
                    if let Ok(encoded) = result {
                        zenavif::decode(&encoded.avif_file).unwrap();
                    }
                    cells += 1;
                }
            }
        }
    }
    assert_eq!(cells, 90);
    // zenravif codes 12-bit since PR 66: a 12-bit 4:4:4 request at an odd
    // size stays on it and decodes as 12-bit.
    let route = config(Av1Backend::Zenravif)
        .bit_depth(EncodeBitDepth::Twelve)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444)
        .resolve_route(RoutingRequest::default(), PlanInput::rgb8(17, 19))
        .unwrap();
    assert_eq!(route.backend(), Av1Backend::Zenravif);
    let img = Img::new(vec![Rgb::new(30u8, 140, 220); 17 * 19], 17, 19);
    let out = route.encode_rgb8(img.as_ref(), stop()).unwrap();
    let parser = zenavif_parse::AvifParser::from_owned_with_config(
        out.avif_file.clone(),
        &Default::default(),
        &Unstoppable,
    )
    .unwrap();
    assert_eq!(parser.primary_metadata().unwrap().bit_depth, 12);
    zenavif::decode(&out.avif_file).unwrap();
}

#[cfg(all(feature = "zenav1-svt", feature = "__expert"))]
#[test]
fn strict_still_policy_refuses_vmaf_for_all_intra_coding() {
    let mut params = zenavif::expert::SvtParams::default();
    params.tune = 5; // C refuses VMAF for all-intra coding.
    let cfg = config(Av1Backend::Zenav1Svt).with_svt_params(params);
    assert!(
        cfg.resolve_route(
            RoutingRequest::default()
                .with_policy(StillPolicy::SvtParity(ParityReference::Mainline431)),
            PlanInput::rgb8(16, 16)
        )
        .is_err()
    );
    params.tune = 255;
    assert!(
        config(Av1Backend::Zenav1Svt)
            .with_svt_params(params)
            .validate_still_input(PlanInput::rgb8(16, 16))
            .is_err()
    );
    params.tune = 1;
    params.ac_bias = f64::NAN;
    assert!(
        config(Av1Backend::Zenav1Svt)
            .with_svt_params(params)
            .validate_still_input(PlanInput::rgb8(16, 16))
            .is_err()
    );
}

#[cfg(feature = "zenav1-svt")]
#[test]
fn svt_aliases_collapse_for_the_actual_input() {
    let image = Img::new(
        (0..64 * 48)
            .map(|i| Rgb::new(i as u8, (i / 3) as u8, 101))
            .collect::<Vec<_>>(),
        64,
        48,
    );
    let opaque = PlanInput::rgb8(64, 48);
    let alpha = PlanInput::rgba8(64, 48);
    let config = config(Av1Backend::Zenav1Svt);
    let wrapper = config
        .resolve_route(RoutingRequest::default(), opaque)
        .unwrap();
    let native_req = RoutingRequest::default().with_effort(Effort::new(0.0).unwrap());
    let native = config
        .clone()
        .alpha_quality(12.0)
        .resolve_route(native_req, opaque)
        .unwrap();
    assert_eq!(
        wrapper.primary_native_settings(),
        native.primary_native_settings()
    );
    assert_eq!(
        wrapper.resolved_fingerprint(),
        native.resolved_fingerprint()
    );
    assert_eq!(
        wrapper
            .encode_rgb8(image.as_ref(), stop())
            .unwrap()
            .avif_file,
        native
            .encode_rgb8(image.as_ref(), stop())
            .unwrap()
            .avif_file
    );
    assert_ne!(
        config
            .resolve_route(native_req, alpha)
            .unwrap()
            .resolved_fingerprint(),
        config
            .clone()
            .alpha_quality(12.0)
            .resolve_route(native_req, alpha)
            .unwrap()
            .resolved_fingerprint(),
    );
    let parity = config
        .resolve_route(
            RoutingRequest::default()
                .with_policy(StillPolicy::SvtParity(ParityReference::Mainline431)),
            opaque,
        )
        .unwrap();
    assert_eq!(
        parity.resolved_fingerprint(),
        wrapper.resolved_fingerprint()
    );
    #[cfg(feature = "__expert")]
    {
        use zenavif::backend_router::SvtEnhancement;
        let research = RoutingRequest::default().with_effort(Effort::new(1.0).unwrap());
        let plain = config.resolve_route(research, opaque).unwrap();
        let deep = config
            .resolve_route(
                research.with_svt_enhancement(SvtEnhancement::DeepSearch),
                opaque,
            )
            .unwrap();
        assert_eq!(plain.resolved_fingerprint(), deep.resolved_fingerprint());
        assert_eq!(
            plain.encode_rgb8(image.as_ref(), stop()).unwrap().avif_file,
            deep.encode_rgb8(image.as_ref(), stop()).unwrap().avif_file
        );
    }
}

#[cfg(all(feature = "zenav1-aom-encode", feature = "routing-replay"))]
#[test]
fn aom_primary_tuning_changes_the_point_and_survives_replay() {
    use zenavif::backend_router::{ResolvedRoute, StillInput};
    use zenavif::{AomStillTuning, AomTune};
    let (w, h) = (65, 49);
    let pixels: Vec<_> = (0..w * h)
        .map(|i| rgb::Rgb::new((i * 29) as u8, (i * 11) as u8, (i * 71) as u8))
        .collect();
    let pixels = imgref::Img::new(pixels.as_slice(), w, h);
    let input = StillInput::Rgb8 {
        width: w as u32,
        height: h as u32,
    };
    let base = EncoderConfig::new()
        .backend(Av1Backend::Zenav1Aom)
        .threads(Some(1))
        .quality(40.0)
        .speed(7);
    let baseline = base
        .resolve_route(RoutingRequest::default(), input)
        .unwrap();
    let tuned = base
        .with_aom_tuning(
            AomStillTuning::new()
                .with_tune(AomTune::Ssimulacra2)
                .with_palette(true),
        )
        .resolve_route(RoutingRequest::default(), input)
        .unwrap();
    assert_ne!(
        baseline.resolved_fingerprint(),
        tuned.resolved_fingerprint()
    );
    let replay =
        ResolvedRoute::from_replay_json(&tuned.to_replay_json("aom-tuning").unwrap(), "aom-tuning")
            .unwrap();
    assert_eq!(replay.resolved_fingerprint(), tuned.resolved_fingerprint());
    let encode = |route: &ResolvedRoute| route.encode_rgb8(pixels, stop()).unwrap().avif_file;
    let bytes = encode(&tuned);
    assert_ne!(bytes, encode(&baseline));
    let mut legacy: serde_json::Value =
        serde_json::from_str(&baseline.to_replay_json("aom-tuning").unwrap()).unwrap();
    legacy["schema"] = 2.into();
    let fields = legacy["config"].as_object_mut().unwrap();
    for field in ["aom_tuning", "aom_disable_cdef", "aom_film_grain"] {
        fields.remove(field);
    }
    fields
        .get_mut("svt")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("superres");
    let legacy = ResolvedRoute::from_replay_json(&legacy.to_string(), "aom-tuning").unwrap();
    assert_eq!(encode(&legacy), encode(&baseline));
    assert_eq!(bytes, encode(&replay));
    if let Some(dir) = std::env::var_os("AVIF_WRAPPER_ORACLE_OUT") {
        std::fs::write(std::path::Path::new(&dir).join("aom-tuned.avif"), &bytes).unwrap();
    }
}

#[cfg(all(feature = "zenav1-aom-encode", feature = "routing-replay"))]
#[test]
fn aom_422_depths_and_primary_grain_survive_replay() {
    use zenavif::backend_router::{ResolvedRoute, StillInput, SvtFilmGrainTable};
    let (w, h) = (35, 27);
    let rgb: Vec<_> = (0..w * h)
        .map(|i| Rgb::new((i * 571) as u16, (i * 349) as u16, (i * 913) as u16))
        .collect();
    let input = StillInput::Rgb16 {
        width: w as u32,
        height: h as u32,
    };
    let img = Img::new(rgb.as_slice(), w, h);
    let mut grain = SvtFilmGrainTable {
        apply_grain: true,
        random_seed: 7391,
        num_y_points: 2,
        scaling_shift: 8,
        ar_coeff_shift: 6,
        overlap_flag: true,
        ..Default::default()
    };
    grain.scaling_points_y[..2].copy_from_slice(&[[0, 20], [255, 40]]);
    for depth in [
        EncodeBitDepth::Eight,
        EncodeBitDepth::Ten,
        EncodeBitDepth::Twelve,
    ] {
        let base = config(Av1Backend::Zenav1Aom)
            .speed(8)
            .chroma_subsampling(EncodeChromaSubsampling::Yuv422)
            .bit_depth(depth);
        let plain = base
            .resolve_route(RoutingRequest::default(), input)
            .unwrap();
        let with_grain = base
            .with_aom_film_grain(Some(grain.clone()))
            .resolve_route(RoutingRequest::default(), input)
            .unwrap();
        assert_ne!(
            plain.resolved_fingerprint(),
            with_grain.resolved_fingerprint()
        );
        let json = with_grain.to_replay_json("aom-422-grain").unwrap();
        let replay = ResolvedRoute::from_replay_json(&json, "aom-422-grain").unwrap();
        assert_eq!(
            replay.resolved_fingerprint(),
            with_grain.resolved_fingerprint()
        );
        let encode = |r: &ResolvedRoute| r.encode_rgb16(img, stop()).unwrap().avif_file;
        let data = encode(&with_grain);
        assert_eq!(data, encode(&replay));
        assert_ne!(data, encode(&plain));
        let decoded = zenavif::decode(&data).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (w as u32, h as u32));
        if let Some(dir) = std::env::var_os("AVIF_WRAPPER_ORACLE_OUT") {
            std::fs::write(
                std::path::Path::new(&dir).join(format!("aom-422-{depth:?}.avif")),
                &data,
            )
            .unwrap();
        }
    }
}

#[cfg(all(feature = "zenav1-aom-encode", feature = "routing-replay"))]
#[test]
fn aom_superres_preserves_canvas_and_refuses_incompatible_controls() {
    use zenavif::backend_router::StillInput;
    use zenavif::{AomStillTuning, AomTune};
    let img = Img::new(vec![Rgb::new(20u8, 90, 170); 65 * 49], 65, 49);
    let input = StillInput::Rgb8 {
        width: 65,
        height: 49,
    };
    let base = config(Av1Backend::Zenav1Aom).quality(40.0).speed(4);
    let tuning = AomStillTuning::new().with_superres(Some(12));
    let encode = |tuning| {
        base.clone()
            .with_aom_tuning(tuning)
            .resolve_route(RoutingRequest::default(), input)
    };
    assert!(encode(tuning.with_tune(AomTune::Iq)).is_err());
    let route = encode(tuning).unwrap();
    let bytes = route.encode_rgb8(img.as_ref(), stop()).unwrap().avif_file;
    let rendered = zenavif::decode(&bytes).unwrap();
    assert_eq!((rendered.width(), rendered.height()), (65, 49));
    if let Some(dir) = std::env::var_os("AVIF_WRAPPER_ORACLE_OUT") {
        std::fs::write(std::path::Path::new(&dir).join("aom-superres.avif"), &bytes).unwrap();
    }
}

#[cfg(all(feature = "encode-imazen", feature = "routing-replay"))]
#[test]
fn zenravif_fast_tier_budgets_change_search_and_replay() {
    use zenavif::backend_router::{ResolvedRoute, StillInput};
    use zenavif::fast_heads::{FastTierBudgets, PartitionBudget, TxBudget};
    let (w, h) = (96, 81);
    let pixels: Vec<_> = (0..w * h)
        .map(|i| {
            let x = i % w;
            let y = i / w;
            Rgb::new(
                (x * 11 + y * 3) as u8,
                (x * x + y * 7) as u8,
                (x ^ (y * 5)) as u8,
            )
        })
        .collect();
    let image = Img::new(pixels.as_slice(), w, h);
    let base = config(Av1Backend::Zenravif).quality(55.0).speed(6);
    let input = StillInput::Rgb8 {
        width: w as u32,
        height: h as u32,
    };
    let resolve = |budgets| {
        base.clone()
            .with_fast_tier_budgets(budgets)
            .resolve_route(RoutingRequest::default(), input)
            .unwrap()
    };
    let encode = |r: &ResolvedRoute| r.encode_rgb8(image, stop()).unwrap().avif_file;
    let baseline = resolve(None);
    let neutral = resolve(Some(FastTierBudgets::default()));
    let original = encode(&baseline);
    assert_eq!(original, encode(&neutral));
    assert_eq!(
        baseline.resolved_fingerprint(),
        neutral.resolved_fingerprint()
    );
    for (name, budgets) in [
        (
            "largest",
            FastTierBudgets {
                tx: TxBudget::Largest,
                partition: PartitionBudget::Ship,
            },
        ),
        (
            "min",
            FastTierBudgets {
                tx: TxBudget::Min,
                partition: PartitionBudget::Ship,
            },
        ),
        (
            "max32",
            FastTierBudgets {
                tx: TxBudget::Size1,
                partition: PartitionBudget::Max32,
            },
        ),
    ] {
        let route = resolve(Some(budgets));
        let bytes = encode(&route);
        assert_ne!(bytes, original, "{name}");
        assert_ne!(
            route.resolved_fingerprint(),
            baseline.resolved_fingerprint()
        );
        let replay = ResolvedRoute::from_replay_json(
            &route.to_replay_json("zenravif-fast-tier").unwrap(),
            "zenravif-fast-tier",
        )
        .unwrap();
        assert_eq!(bytes, encode(&replay));
        let decoded = zenavif::decode(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (w as u32, h as u32));
        if let Some(dir) = std::env::var_os("AVIF_WRAPPER_ORACLE_OUT") {
            std::fs::write(
                std::path::Path::new(&dir).join(format!("ravif-{name}.avif")),
                &bytes,
            )
            .unwrap();
        }
    }
}

#[cfg(feature = "encode-mono")]
#[test]
fn gray16_routes_and_codec_encode_native_luma() {
    use zenavif::backend_router::StillInput;
    let (w, h) = (33, 25);
    let src: Vec<_> = (0..w * h).map(|i| ((i % w) * 2047) as u16).collect();
    let gray: Vec<_> = src.iter().copied().map(rgb::Gray::new).collect();
    let backends = [Av1Backend::Zenravif, Av1Backend::Zenav1Svt];
    for backend in backends
        .into_iter()
        .chain(cfg!(feature = "zenav1-aom-encode").then_some(Av1Backend::Zenav1Aom))
    {
        let cfg = config(backend)
            .quality(85.0)
            .pixel_range(zenavif::EncodePixelRange::Full);
        let input = StillInput::Gray16 {
            width: w as u32,
            height: h as u32,
        };
        let route = cfg.resolve_route(RoutingRequest::default(), input).unwrap();
        let out = route
            .encode_gray16(Img::new(src.as_slice(), w, h), stop())
            .unwrap();
        let mut codec = zenavif::AvifEncoderConfig::new();
        *codec.inner_mut() = cfg;
        let encoded = codec
            .encode_gray16(Img::new(gray.as_slice(), w, h))
            .unwrap();
        assert_eq!(out.avif_file, encoded.data(), "{backend:?}");
        let parser = zenavif_parse::AvifParser::from_bytes(encoded.data()).unwrap();
        let av1 = parser.av1_config().unwrap();
        assert!(av1.monochrome);
        assert_eq!(av1.bit_depth, 10);
        if let Some(dir) = std::env::var_os("AVIF_WRAPPER_ORACLE_OUT") {
            std::fs::write(
                std::path::Path::new(&dir).join(format!("gray16-{backend:?}.avif")),
                &out.avif_file,
            )
            .unwrap();
        }
    }
}

#[cfg(feature = "zenav1-svt")]
#[test]
fn svt_signals_the_studio_swing_it_codes_and_scales_deep_identity() {
    use zenavif::backend_router::StillInput;
    use zenavif::{EncodeBitDepth, EncodeColorModel, EncodePixelRange};
    let (w, h) = (35, 27);
    let input = StillInput::Rgb16 {
        width: w as u32,
        height: h as u32,
    };
    let values = [Rgb::new(0u16, 0, 0), Rgb::new(16_384, 32_768, 49_152)];
    let pixels: Vec<_> = (0..w * h)
        .map(|i| values[usize::from(i % w >= 16)])
        .collect();
    let base = config(Av1Backend::Zenav1Svt)
        .quality(100.0)
        .bit_depth(EncodeBitDepth::Ten)
        .speed(5);
    let read = |cfg: EncoderConfig, name| {
        let route = cfg.resolve_route(RoutingRequest::default(), input).unwrap();
        let encoded = route
            .encode_rgb16(Img::new(pixels.as_slice(), w, h), stop())
            .unwrap();
        if let Some(dir) = std::env::var_os("AVIF_WRAPPER_ORACLE_OUT") {
            std::fs::write(std::path::Path::new(&dir).join(name), &encoded.avif_file).unwrap();
        }
        encoded.avif_file
    };
    let limited = read(
        base.clone().pixel_range(EncodePixelRange::Limited),
        "svt-limited.avif",
    );
    let identity = read(
        base.color_model(EncodeColorModel::Rgb)
            .chroma_subsampling(EncodeChromaSubsampling::Yuv444),
        "svt-deep-rgb.avif",
    );
    for f in [&limited, &identity] {
        let rendered = zenavif::decode(f).unwrap();
        let view = rendered.as_view();
        let img = view.as_imgref::<Rgb<u16>>().unwrap();
        let sample = img.rows().nth(8).unwrap()[26];
        let black = img.rows().nth(8).unwrap()[6];
        for (actual, expected) in [
            (sample.r, 16_384),
            (sample.g, 32_768),
            (sample.b, 49_152),
            (black.r, 0),
        ] {
            assert!(
                actual.abs_diff(expected) < 768,
                "{sample:?} black {black:?}"
            );
        }
    }
}

#[cfg(feature = "zenav1-svt")]
#[test]
fn svt_superres_resolves_native_geometry_and_keeps_the_display_canvas() {
    use zenavif::backend_router::StillInput;
    use zenavif::{EncodeBitDepth, SvtTuning};
    let (w, h) = (129, 97);
    let input = StillInput::Rgb8 {
        width: w as u32,
        height: h as u32,
    };
    let pixels: Vec<_> = (0..w * h)
        .map(|i| Rgb::new((i * 17) as u8, (i * 11) as u8, (i * 7) as u8))
        .collect();
    let img = Img::new(pixels.as_slice(), w, h);
    let tuning = SvtTuning::new().superres(Some(12));
    let base = config(Av1Backend::Zenav1Svt);
    let route_request =
        RoutingRequest::default().with_backend(BackendSelection::Explicit(Av1Backend::Zenav1Svt));
    assert!(
        base.clone()
            .with_svt_tuning(tuning)
            .speed(2)
            .resolve_route(route_request, input)
            .is_err()
    );
    for depth in [EncodeBitDepth::Eight, EncodeBitDepth::Ten] {
        let cfg = base.clone().bit_depth(depth);
        let control = cfg.resolve_route(route_request, input).unwrap();
        let route = cfg
            .with_svt_tuning(tuning)
            .resolve_route(route_request, input)
            .unwrap();
        assert_ne!(route.resolved_fingerprint(), control.resolved_fingerprint());
        let encoded = route.encode_rgb8(img, stop()).unwrap();
        assert_ne!(
            encoded.avif_file,
            control.encode_rgb8(img, stop()).unwrap().avif_file
        );
        let decoded = zenavif::decode(&encoded.avif_file).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (w as u32, h as u32));
        #[cfg(feature = "routing-replay")]
        {
            let json = route.to_replay_json("svt-superres").unwrap();
            let replay =
                zenavif::backend_router::ResolvedRoute::from_replay_json(&json, "svt-superres")
                    .unwrap();
            assert_eq!(
                encoded.avif_file,
                replay.encode_rgb8(img, stop()).unwrap().avif_file
            );
        }
        if let Some(dir) = std::env::var_os("AVIF_WRAPPER_ORACLE_OUT") {
            std::fs::write(
                std::path::Path::new(&dir).join(format!("svt-superres-{depth:?}.avif")),
                &encoded.avif_file,
            )
            .unwrap();
        }
    }
}
