//! A lossless request is honoured exactly or refused, in every build.
//!
//! `with_lossless` exists whenever `encode` is on, but zenravif's lossless
//! mode lives in its `imazen` feature. Builds without `encode-imazen` used to
//! code a lossless request lossy (explicit zenravif, automatic fallback, and
//! the AOM backend, whose lossless path was compiled out), while `validate()`
//! reported it fine.

#![cfg(feature = "encode")]

#[path = "support/pixels.rs"]
mod pixel_support;

use almost_enough::{StopToken, Unstoppable};
use imgref::Img;
use pixel_support::BufTestExt as _;
use rgb::Rgb;
use zenavif::{Av1Backend, EncodeChromaSubsampling, EncodeColorModel, EncoderConfig};

const W: usize = 16;
const H: usize = 16;

fn source() -> Vec<Rgb<u8>> {
    (0..W * H)
        .map(|i| Rgb::new((i * 13) as u8, (i * 7) as u8, (i * 3) as u8))
        .collect()
}

/// `Some(max abs error)` when the encode succeeds, `None` when refused.
fn encode(config: &EncoderConfig) -> Option<u8> {
    let px = source();
    let encoded = zenavif::encode_rgb8(
        Img::new(px.as_slice(), W, H),
        config,
        StopToken::new(Unstoppable),
    )
    .ok()?;
    let decoded = zenavif::decode(&encoded.avif_file).unwrap();
    let bytes = decoded.copy_to_contiguous_bytes();
    let src: Vec<u8> = px.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    assert_eq!(bytes.len(), src.len(), "decoded RGB8");
    Some(
        bytes
            .iter()
            .zip(&src)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap(),
    )
}

fn lossless(model: EncodeColorModel, backend: Option<Av1Backend>) -> EncoderConfig {
    let c = EncoderConfig::new()
        .with_lossless(true)
        .color_model(model)
        .chroma_subsampling(EncodeChromaSubsampling::Yuv444);
    match backend {
        Some(b) => c.backend(b),
        None => c,
    }
}

#[test]
fn identity_lossless_is_exact_or_refused_on_every_backend() {
    let mut backends = vec![
        None,
        Some(Av1Backend::Zenav1Svt),
        Some(Av1Backend::Zenravif),
    ];
    if cfg!(feature = "zenav1-aom-encode") {
        backends.push(Some(Av1Backend::Zenav1Aom));
    }
    for backend in backends {
        let config = lossless(EncodeColorModel::Rgb, backend);
        let result = encode(&config);
        assert_eq!(
            config.validate().is_ok(),
            result.is_some(),
            "{backend:?}: validate() and the encode disagree"
        );
        match result {
            Some(err) => assert_eq!(err, 0, "{backend:?}: lossless encode is lossy"),
            None => assert!(
                backend == Some(Av1Backend::Zenravif) && cfg!(not(feature = "encode-imazen")),
                "{backend:?}: identity lossless refused"
            ),
        }
    }
}

#[cfg(not(feature = "encode-imazen"))]
#[test]
fn zenravif_refuses_lossless_without_encode_imazen() {
    for model in [EncodeColorModel::YCbCr, EncodeColorModel::Rgb] {
        let config = lossless(model, Some(Av1Backend::Zenravif));
        assert!(config.validate().is_err(), "{model:?}: validate");
        assert_eq!(encode(&config), None, "{model:?}: encode");
    }
    // YCbCr lossless has no exact backend in this build (SVT and AOM need
    // identity planes), so the automatic request is refused, not coded lossy.
    assert_eq!(encode(&lossless(EncodeColorModel::YCbCr, None)), None);
}

#[cfg(feature = "zenav1-aom-encode")]
#[test]
fn aom_refuses_ycbcr_lossless_in_every_build() {
    let config = lossless(EncodeColorModel::YCbCr, Some(Av1Backend::Zenav1Aom));
    assert!(config.validate().is_err());
    assert_eq!(encode(&config), None);
}
