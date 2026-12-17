//! Backend-owned controls are never silently dropped: every control that only
//! one backend implements is refused by every other backend, on the still and
//! the animation entry points alike, and an automatic request carrying one is
//! served by its owner (or refused by it).

#![cfg(all(feature = "encode", feature = "encode-imazen"))]

use almost_enough::{StopToken, Unstoppable};
use imgref::Img;
use rgb::Rgb;
use zenavif::{AnimationFrame, Av1Backend, EncodeChromaSubsampling, EncoderConfig, SvtTuning};

fn stop() -> StopToken {
    StopToken::new(Unstoppable)
}

fn image() -> Img<Vec<Rgb<u8>>> {
    Img::new(
        (0..32 * 32)
            .map(|i| Rgb::new((i * 7) as u8, (i * 3) as u8, (i % 32 * 8) as u8))
            .collect(),
        32,
        32,
    )
}

/// 4:2:0 so every backend codes the plain request; speed 8 keeps it quick.
fn base() -> EncoderConfig {
    EncoderConfig::new()
        .chroma_subsampling(EncodeChromaSubsampling::Yuv420)
        .speed(8)
        .quality(60.0)
}

type Control = (&'static str, fn(EncoderConfig) -> EncoderConfig);

/// Controls only zenravif implements.
fn zenravif_controls() -> Vec<Control> {
    let v: Vec<Control> = vec![
        ("with_palette_preference", |c| {
            c.with_palette_preference(Some(zenavif::palette_gate::PalettePreference::Always))
        }),
        ("with_qm(false)", |c| c.with_qm(false)),
        ("with_vaq", |c| c.with_vaq(true, 1.5)),
        ("with_still_image_tuning", |c| {
            c.with_still_image_tuning(true)
        }),
        ("with_seg_boost", |c| c.with_seg_boost(Some(1.5))),
        ("with_cdef", |c| c.with_cdef(Some(false))),
        ("with_rdo_tx_decision", |c| {
            c.with_rdo_tx_decision(Some(true))
        }),
        ("with_sgr_full", |c| c.with_sgr_full(Some(true))),
        ("with_lru_on_skip", |c| c.with_lru_on_skip(Some(true))),
        ("with_segmentation_complex", |c| {
            c.with_segmentation_complex(Some(true))
        }),
        ("with_encode_bottomup", |c| {
            c.with_encode_bottomup(Some(true))
        }),
        ("with_trellis", |c| c.with_trellis(Some(true))),
    ];
    #[cfg(any(feature = "two-pass-butteraugli", feature = "two-pass-zensim"))]
    let v = {
        let mut v = v;
        v.push(("with_sb_q_scale", |c| {
            c.with_sb_q_scale(Some(vec![1.5f32; 1].into_boxed_slice()))
        }));
        v
    };
    v
}

/// Controls only zenav1-svt implements.
fn svt_controls() -> Vec<Control> {
    vec![
        ("with_svt_tuning", |c| {
            c.with_svt_tuning(SvtTuning::new().sharpness(3))
        }),
        ("with_svt_film_grain", |c| {
            c.with_svt_film_grain(zenavif::backend_router::SvtFilmGrainConfig::denoise(8))
        }),
    ]
}

fn foreign_backends(owner: Av1Backend) -> Vec<Av1Backend> {
    let mut v = vec![Av1Backend::Zenravif, Av1Backend::Zenav1Svt];
    if cfg!(feature = "zenav1-aom-encode") {
        v.push(Av1Backend::Zenav1Aom);
    }
    v.retain(|&b| b != owner);
    v
}

fn still(config: &EncoderConfig) -> bool {
    zenavif::encode_rgb8(image().as_ref(), config, stop()).is_ok()
}

fn animation(config: &EncoderConfig) -> bool {
    let frames = [
        AnimationFrame {
            pixels: image(),
            duration_ms: 40,
        },
        AnimationFrame {
            pixels: image(),
            duration_ms: 40,
        },
    ];
    zenavif::encode_animation_rgb8(&frames, config, stop()).is_ok()
}

#[test]
fn every_foreign_backend_refuses_owned_controls_on_every_entry_point() {
    let mut accepted = Vec::new();
    for (owner, controls) in [
        (Av1Backend::Zenravif, zenravif_controls()),
        (Av1Backend::Zenav1Svt, svt_controls()),
    ] {
        for (name, apply) in &controls {
            // The plain request is coded by every backend, so a refusal below
            // is the control's, not the request's.
            for backend in foreign_backends(owner) {
                let plain = base().backend(backend);
                let with = apply(plain.clone());
                assert!(still(&plain), "{backend:?} plain still");
                if still(&with) {
                    accepted.push(format!("{name} on {backend:?} still"));
                }
                // AOM has no animation encoder: it refuses every animation.
                if backend != Av1Backend::Zenav1Aom {
                    assert!(animation(&plain), "{backend:?} plain animation");
                    if animation(&with) {
                        accepted.push(format!("{name} on {backend:?} animation"));
                    }
                }
                assert!(
                    with.validate().is_err() || !still(&with),
                    "{name} on {backend:?}: validate() and encode disagree"
                );
            }
            // The owner accepts its own control, and an automatic request
            // carrying it is served by the owner.
            let owned = apply(base().backend(owner));
            let auto = apply(base());
            let owned_bytes = zenavif::encode_rgb8(image().as_ref(), &owned, stop());
            let auto_bytes = zenavif::encode_rgb8(image().as_ref(), &auto, stop());
            match (owned_bytes, auto_bytes) {
                (Ok(o), Ok(a)) => assert_eq!(o.avif_file, a.avif_file, "{name}: automatic owner"),
                (o, a) => panic!(
                    "{name}: owner {owner:?} accepted={} automatic accepted={}",
                    o.is_ok(),
                    a.is_ok()
                ),
            }
        }
    }
    assert!(
        accepted.is_empty(),
        "controls silently dropped by a foreign backend: {accepted:#?}"
    );
}

#[test]
fn unwired_fast_tier_budgets_are_refused_by_every_backend() {
    let pref = |c: EncoderConfig| {
        c.with_fast_tier_budgets(Some(zenavif::fast_heads::FastTierBudgets::default()))
    };
    for backend in foreign_backends(Av1Backend::Zenav1Aom)
        .into_iter()
        .chain(cfg!(feature = "zenav1-aom-encode").then_some(Av1Backend::Zenav1Aom))
    {
        let config = pref(base().backend(backend));
        assert!(!still(&config), "{backend:?} still");
        if backend != Av1Backend::Zenav1Aom {
            assert!(!animation(&config), "{backend:?} animation");
        }
    }
    assert!(!still(&pref(base())), "automatic still");
    assert!(!animation(&pref(base())), "automatic animation");
}

#[test]
fn zenravif_palette_modes_change_the_primary_still_and_refuse_animation() {
    use zenavif::palette_gate::PalettePreference;

    let pixels = Img::new(
        (0..96 * 96)
            .map(|i| {
                let value = [0, 90, 180, 255][((i * 37) ^ (i / 13) ^ (i / 96)) % 4];
                Rgb::new(value, value, value)
            })
            .collect::<Vec<_>>(),
        96,
        96,
    );
    let config = base().backend(Av1Backend::Zenravif).threads(Some(1));
    let still = |config: &EncoderConfig| {
        zenavif::encode_rgb8(pixels.as_ref(), config, stop())
            .unwrap()
            .avif_file
    };
    let off = config
        .clone()
        .with_palette_preference(Some(PalettePreference::Off));
    let always = config
        .clone()
        .with_palette_preference(Some(PalettePreference::Always));
    assert!(still(&config) == still(&off));
    assert!(animation(&off));
    assert!(!animation(&always));
    let still_with_palette = still(&always);
    assert!(still_with_palette != still(&off));
    if let Some(dir) = std::env::var_os("ZENAVIF_OPERATING_POINT_WITNESSES") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("rav-palette-still.avif"), still_with_palette).unwrap();
    }
}
