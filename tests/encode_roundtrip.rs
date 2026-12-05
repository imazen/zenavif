//! Roundtrip encode/decode tests for the encode feature

#![cfg(feature = "encode")]

use almost_enough::{StopToken, Unstoppable};
use imgref::Img;
use rgb::{Rgb, Rgba};
use zenavif::{
    EncodeBitDepth, EncodeColorModel, EncoderConfig, PixelBuf, encode, encode_rgb8, encode_rgb16,
    encode_rgba8, encode_rgba16, encode_with,
};

fn stop() -> StopToken {
    StopToken::new(Unstoppable)
}

/// Create a simple 16x16 RGB8 test image with a gradient
fn make_rgb8_image() -> Img<Vec<Rgb<u8>>> {
    let mut pixels = Vec::with_capacity(16 * 16);
    for y in 0..16u8 {
        for x in 0..16u8 {
            pixels.push(Rgb {
                r: x * 16,
                g: y * 16,
                b: 128,
            });
        }
    }
    Img::new(pixels, 16, 16)
}

/// Create a simple 16x16 RGBA8 test image with a gradient and alpha
fn make_rgba8_image() -> Img<Vec<Rgba<u8>>> {
    let mut pixels = Vec::with_capacity(16 * 16);
    for y in 0..16u8 {
        for x in 0..16u8 {
            pixels.push(Rgba {
                r: x * 16,
                g: y * 16,
                b: 128,
                a: 200,
            });
        }
    }
    Img::new(pixels, 16, 16)
}

#[test]
fn roundtrip_rgb8() {
    let img = make_rgb8_image();
    let config = EncoderConfig::new().quality(80.0).speed(10);
    let encoded = encode_rgb8(img.as_ref(), &config, stop()).expect("encode should succeed");

    assert!(!encoded.avif_file.is_empty());
    assert!(encoded.color_byte_size > 0);
    assert_eq!(encoded.alpha_byte_size, 0);

    // Decode it back
    let decoded = zenavif::decode(&encoded.avif_file).expect("decode should succeed");
    assert_eq!(decoded.width(), 16);
    assert_eq!(decoded.height(), 16);
    assert!(!decoded.format().layout().order().has_alpha_slot());
}

#[test]
fn roundtrip_rgba8() {
    let img = make_rgba8_image();
    let config = EncoderConfig::new().quality(80.0).speed(10);
    let encoded = encode_rgba8(img.as_ref(), &config, stop()).expect("encode should succeed");

    assert!(!encoded.avif_file.is_empty());
    assert!(encoded.color_byte_size > 0);
    assert!(encoded.alpha_byte_size > 0);

    // Decode it back
    let decoded = zenavif::decode(&encoded.avif_file).expect("decode should succeed");
    assert_eq!(decoded.width(), 16);
    assert_eq!(decoded.height(), 16);
    assert!(decoded.format().layout().order().has_alpha_slot());
}

#[test]
fn convenience_encode_rgb8() {
    let img = make_rgb8_image();
    let pb: PixelBuf = PixelBuf::from_imgvec(img, zenpixels::ColorSpace::SRGB).unwrap();
    let encoded = encode(&pb).expect("convenience encode should succeed");

    assert!(!encoded.avif_file.is_empty());
    let roundtrip = zenavif::decode(&encoded.avif_file).expect("decode should succeed");
    assert_eq!(roundtrip.width(), 16);
    assert_eq!(roundtrip.height(), 16);
}

#[test]
fn convenience_encode_rgba8() {
    let img = make_rgba8_image();
    let pb: PixelBuf = PixelBuf::from_imgvec(img, zenpixels::ColorSpace::SRGB_ALPHA).unwrap();
    let encoded = encode(&pb).expect("convenience encode should succeed");

    assert!(!encoded.avif_file.is_empty());
    let roundtrip = zenavif::decode(&encoded.avif_file).expect("decode should succeed");
    assert_eq!(roundtrip.width(), 16);
    assert_eq!(roundtrip.height(), 16);
    assert!(roundtrip.format().layout().order().has_alpha_slot());
}

#[test]
fn encoder_config_builder_chains() {
    let config = EncoderConfig::new()
        .quality(90.0)
        .speed(3)
        .alpha_quality(85.0)
        .bit_depth(EncodeBitDepth::Eight)
        .color_model(EncodeColorModel::YCbCr)
        .threads(Some(1))
        .exif(vec![0xFF, 0xD8]);

    let img = make_rgb8_image();
    let encoded = encode_rgb8(img.as_ref(), &config, stop()).expect("encode should succeed");
    assert!(!encoded.avif_file.is_empty());
}

/// Create a simple 16x16 RGB16 test image with full u16 range values
fn make_rgb16_image() -> Img<Vec<Rgb<u16>>> {
    let mut pixels = Vec::with_capacity(16 * 16);
    for y in 0..16u16 {
        for x in 0..16u16 {
            pixels.push(Rgb {
                r: x * 4096, // 0–61440, full u16 range
                g: y * 4096,
                b: 32768,
            });
        }
    }
    Img::new(pixels, 16, 16)
}

/// Create a simple 16x16 RGBA16 test image with full u16 range values
fn make_rgba16_image() -> Img<Vec<Rgba<u16>>> {
    let mut pixels = Vec::with_capacity(16 * 16);
    for y in 0..16u16 {
        for x in 0..16u16 {
            pixels.push(Rgba {
                r: x * 4096,
                g: y * 4096,
                b: 32768,
                a: 51200,
            });
        }
    }
    Img::new(pixels, 16, 16)
}

#[test]
fn roundtrip_rgb16() {
    let img = make_rgb16_image();
    let config = EncoderConfig::new().quality(80.0).speed(10);
    let encoded = encode_rgb16(img.as_ref(), &config, stop()).expect("encode should succeed");

    assert!(!encoded.avif_file.is_empty());
    assert!(encoded.color_byte_size > 0);
    assert_eq!(encoded.alpha_byte_size, 0);

    // Decode it back
    let decoded = zenavif::decode(&encoded.avif_file).expect("decode should succeed");
    assert_eq!(decoded.width(), 16);
    assert_eq!(decoded.height(), 16);
    assert!(!decoded.format().layout().order().has_alpha_slot());
}

#[test]
fn roundtrip_rgba16() {
    let img = make_rgba16_image();
    let config = EncoderConfig::new().quality(80.0).speed(10);
    let encoded = encode_rgba16(img.as_ref(), &config, stop()).expect("encode should succeed");

    assert!(!encoded.avif_file.is_empty());
    assert!(encoded.color_byte_size > 0);
    assert!(encoded.alpha_byte_size > 0);

    // Decode it back
    let decoded = zenavif::decode(&encoded.avif_file).expect("decode should succeed");
    assert_eq!(decoded.width(), 16);
    assert_eq!(decoded.height(), 16);
    assert!(decoded.format().layout().order().has_alpha_slot());
}

#[test]
fn convenience_encode_rgb16() {
    let img = make_rgb16_image();
    let pb: PixelBuf = PixelBuf::from_imgvec(img, zenpixels::ColorSpace::SRGB).unwrap();
    let encoded = encode(&pb).expect("convenience encode should succeed");

    assert!(!encoded.avif_file.is_empty());
    let roundtrip = zenavif::decode(&encoded.avif_file).expect("decode should succeed");
    assert_eq!(roundtrip.width(), 16);
    assert_eq!(roundtrip.height(), 16);
}

#[test]
fn unsupported_grayscale_input() {
    let pixels: Vec<rgb::Gray<u8>> = vec![rgb::Gray::new(128); 4];
    let img = Img::new(pixels, 2, 2);
    let pb: PixelBuf = PixelBuf::from_imgvec(img, zenpixels::ColorSpace::GRAY_SRGB).unwrap();

    let result = encode(&pb);
    assert!(result.is_err());
    let err = result.unwrap_err();
    // `encode_with`'s pixel-format dispatch falls through to the shared
    // `zencodec::UnsupportedOperation::SampleLayout` cause (same variant the
    // animation-encode pixel-format-mismatch sites in this file already use),
    // rather than an ad-hoc string — structured so a consumer can match on it
    // without naming zenavif's own `Error` type.
    assert!(
        err.to_string().contains("pixel_format"),
        "error should mention the unsupported pixel format: {err}"
    );
}

#[test]
fn encode_with_custom_config() {
    let img = make_rgb8_image();
    let pb: PixelBuf = PixelBuf::from_imgvec(img, zenpixels::ColorSpace::SRGB).unwrap();
    let config = EncoderConfig::new().quality(50.0).speed(10);

    let encoded = encode_with(&pb, &config, stop()).expect("encode_with should succeed");
    assert!(!encoded.avif_file.is_empty());
}
