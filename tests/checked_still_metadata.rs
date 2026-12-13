#![cfg(feature = "encode")]

use std::borrow::Cow;

use zenavif::{Av1Backend, AvifDecoderConfig, AvifEncoderConfig, EncodeChromaSubsampling};
use zencodec::{
    Cicp, Metadata, MetadataPolicy, Orientation, UnsupportedOperation,
    decode::{Decode, DecodeJob, DecoderConfig},
    encode::{EncodeJob, EncodeOrientation, Encoder, EncoderConfig},
    errors::CodecErrorExt,
};
use zencodec_testkit::{TestImage, check_metadata_retained};

fn config(backend: Av1Backend) -> AvifEncoderConfig {
    let mut config = AvifEncoderConfig::new().with_effort_u32(8);
    *config.inner_mut() = config.inner().clone().backend(backend).threads(Some(1));
    config
}

fn rotated_exif() -> Metadata {
    let mut exif = zenmeta::exif::Exif::new(zenmeta::exif::TextEncoding::Ascii);
    exif.set_orientation(Orientation::Rotate90);
    let meta = Metadata::none().with_exif(exif.to_bytes());
    zenmeta::metadata::with_copyright(meta, "Exact orientation fixture")
}

fn decode(bytes: &[u8]) -> zencodec::decode::DecodeOutput {
    AvifDecoderConfig::new()
        .job()
        .decoder(Cow::Borrowed(bytes), &[])
        .unwrap()
        .decode()
        .unwrap()
}

#[test]
fn checked_srgb_selects_identity_coding_from_the_default_color_model() {
    let image = TestImage::rgb8_gradient(32, 24);
    let exact = Metadata::none().with_cicp(Cicp::SRGB);
    let output = config(Av1Backend::Zenravif)
        .job()
        .try_with_metadata_policy(exact.clone(), MetadataPolicy::PreserveExact)
        .unwrap()
        .encoder()
        .unwrap()
        .encode(image.as_slice())
        .unwrap();
    check_metadata_retained(&exact, &decode(output.data()).metadata()).unwrap();
}

#[test]
fn checked_metadata_preserves_stored_orientation_and_identity_cicp() {
    let image = TestImage::rgb8_gradient(32, 24);
    let required = rotated_exif().with_cicp(Cicp::SRGB);
    for backend in [Av1Backend::Zenravif, Av1Backend::Zenav1Svt] {
        let config = config(backend);
        let output = config
            .clone()
            .job()
            .try_with_metadata_policy(required.clone(), MetadataPolicy::PreserveExact)
            .unwrap()
            .encoder()
            .unwrap()
            .encode(image.as_slice())
            .unwrap();
        let parser = zenavif_parse::AvifParser::from_bytes(output.data()).unwrap();
        let header = parser.primary_metadata().unwrap();
        assert_eq!(
            Cicp::new(
                header.color_primaries,
                header.transfer_characteristics,
                header.matrix_coefficients,
                header.full_range
            ),
            Cicp::SRGB,
        );
        let decoded = decode(output.data());
        check_metadata_retained(&required, &decoded.metadata()).unwrap();
        assert_eq!(
            (decoded.pixels().width(), decoded.pixels().height()),
            (32, 24)
        );

        // Stored orientation only changes the container metadata.
        let reference = config
            .job()
            .try_with_metadata_policy(
                Metadata::none().with_cicp(Cicp::SRGB),
                MetadataPolicy::PreserveExact,
            )
            .unwrap()
            .encoder()
            .unwrap()
            .encode(image.as_slice())
            .unwrap();
        let reference = zenavif_parse::AvifParser::from_bytes(reference.data()).unwrap();
        assert_eq!(
            parser.primary_data().unwrap(),
            reference.primary_data().unwrap()
        );

        if let Some(dir) = std::env::var_os("ZENAVIF_CHECKED_METADATA_WITNESSES") {
            let dir = std::path::Path::new(&dir);
            std::fs::write(dir.join(format!("checked-{backend:?}.avif")), output.data()).unwrap();
            std::fs::write(dir.join("source.exif"), required.exif.as_deref().unwrap()).unwrap();
        }
    }
}

#[test]
fn metadata_request_and_explicit_stored_mode_agree_through_the_registry() {
    use zencodec::operation::EncodeOptions;
    let image = TestImage::rgb8_gradient(32, 24);
    let required = rotated_exif().with_cicp(Cicp::SRGB);
    let codecs = zencodec::CodecSet::new().with_send_encoder(config(Av1Backend::Zenravif));
    let request = EncodeOptions::new(zencodec::ImageFormat::Avif)
        .require_metadata_policy(required.clone(), MetadataPolicy::PreserveExact)
        .require_orientation_mode(EncodeOrientation::PreserveStored);
    let job = request.prepare(&codecs).unwrap().pop().unwrap().into_job();
    let output = job
        .into_encoder()
        .unwrap()
        .encode(image.as_slice())
        .unwrap();
    check_metadata_retained(&required, &decode(output.data()).metadata()).unwrap();
    let job = request
        .prepare_send(&codecs)
        .unwrap()
        .pop()
        .unwrap()
        .into_job();
    let output = job
        .into_encoder()
        .unwrap()
        .encode(image.as_slice())
        .unwrap();
    check_metadata_retained(&required, &decode(output.data()).metadata()).unwrap();
}

#[test]
fn conflicting_bake_and_subsampling_requests_are_atomic() {
    let image = TestImage::rgb8_gradient(32, 24);
    let required = rotated_exif();
    let config = config(Av1Backend::Zenravif);
    let mut job = config.clone().job();
    job.try_set_orientation_mode(EncodeOrientation::Bake)
        .unwrap();
    let err = job
        .try_set_metadata_policy(required.clone(), MetadataPolicy::PreserveExact)
        .unwrap_err();
    assert_eq!(
        err.unsupported_operation(),
        Some(&UnsupportedOperation::MetadataRetention)
    );
    let output = job.encoder().unwrap().encode(image.as_slice()).unwrap();
    assert!(decode(output.data()).metadata().exif.is_none());

    let mut job = config
        .clone()
        .job()
        .try_with_metadata_policy(required.clone(), MetadataPolicy::PreserveExact)
        .unwrap();
    assert_eq!(
        job.try_set_orientation_mode(EncodeOrientation::Bake),
        Err(UnsupportedOperation::EncodeOrientation)
    );
    let output = job.encoder().unwrap().encode(image.as_slice()).unwrap();
    check_metadata_retained(&required, &decode(output.data()).metadata()).unwrap();

    let mut config = config;
    *config.inner_mut() = config
        .inner()
        .clone()
        .chroma_subsampling(EncodeChromaSubsampling::Yuv420);
    let mut job = config.job();
    let err = job
        .try_set_metadata_policy(
            Metadata::none().with_cicp(Cicp::SRGB),
            MetadataPolicy::PreserveExact,
        )
        .unwrap_err();
    assert_eq!(
        err.unsupported_operation(),
        Some(&UnsupportedOperation::MetadataRetention)
    );
    let output = job.encoder().unwrap().encode(image.as_slice()).unwrap();
    let header = zenavif_parse::AvifParser::from_bytes(output.data())
        .unwrap()
        .primary_metadata()
        .unwrap();
    assert!(header.chroma_subsampling.horizontal);
    assert!(header.chroma_subsampling.vertical);
    assert_eq!(header.matrix_coefficients, 6);
}

#[test]
fn filtered_legacy_metadata_keeps_the_bake_and_native_matrix_policy() {
    let image = TestImage::rgb8_gradient(32, 24);
    let required = rotated_exif().with_cicp(Cicp::SRGB);
    let filtered = zenmeta::metadata::filter(&required, &MetadataPolicy::PreserveExact);
    let output = config(Av1Backend::Zenravif)
        .job()
        .with_unfiltered_metadata(filtered)
        .encoder()
        .unwrap()
        .encode(image.as_slice())
        .unwrap();
    let decoded = decode(output.data());
    assert_eq!(
        (decoded.pixels().width(), decoded.pixels().height()),
        (24, 32)
    );
    let actual = decoded.metadata();
    let mut expected = required
        .with_orientation(Orientation::Identity)
        .with_cicp(Cicp::new(1, 13, 6, true));
    expected.exif = zencodec::helpers::set_exif_orientation(
        expected.exif.as_deref().unwrap(),
        Orientation::Identity,
    )
    .map(Into::into);
    assert!(expected.exif.is_some());
    check_metadata_retained(&expected, &actual).unwrap();

    let stored = rotated_exif();
    let output = config(Av1Backend::Zenravif)
        .job()
        .with_unfiltered_metadata(zenmeta::metadata::filter(
            &stored,
            &MetadataPolicy::PreserveExact,
        ))
        .try_with_orientation_mode(EncodeOrientation::PreserveStored)
        .unwrap()
        .encoder()
        .unwrap()
        .encode(image.as_slice())
        .unwrap();
    check_metadata_retained(&stored, &decode(output.data()).metadata()).unwrap();
}
