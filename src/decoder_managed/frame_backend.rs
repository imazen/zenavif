//! Internal AV1 frame-decode backend abstraction.
//!
//! Unifies frame decoding and frame-to-output conversion across:
//! - [`Av1FrameBackend::Rav1dSafe`] (default pure-Rust safe rav1d-safe)
//! - [`Av1FrameBackend::Zenav1Aom`] (`zenav1-aom` feature)
//! - [`Av1FrameBackend::Rav1dFfi`] (`unsafe-asm` feature)
//!
//! Kept crate-private (`pub(crate)`) with `#![deny(unsafe_code)]`; any FFI
//! calls live inside [`crate::decoder`].

#![deny(unsafe_code)]

use super::decoder::ManagedRav1d;
use super::frame_convert::{
    ContainerProps, FrameConvertOpts, FrameSupplements, convert_rav1d_to_image,
};
use super::sink::rav1d_frame_to_strip_converter;
use crate::DecodeBackend;
use crate::config::DecoderConfig;
use crate::error::{Error, Result, error_from_rav1d};
use crate::image::ImageInfo;
use crate::strip_convert::StripConverter;
use enough::Stop;
use rav1d_safe::{Decoder as Rav1dDecoder, Frame, Settings};
use whereat::at;
use zenpixels::PixelBuf;

/// Backend-erased decoded AV1 frame.
#[allow(clippy::large_enum_variant)]
pub(crate) enum DecodedAv1Frame {
    Rav1dSafe(Frame),
    #[cfg(feature = "zenav1-aom")]
    Zenav1Aom(aom_decode::frame::FrameDecode),
    #[cfg(feature = "unsafe-asm")]
    Rav1dFfi(crate::decoder::FfiDecodedFrame),
}

impl DecodedAv1Frame {
    pub(crate) fn width(&self) -> u32 {
        match self {
            Self::Rav1dSafe(f) => f.width(),
            #[cfg(feature = "zenav1-aom")]
            Self::Zenav1Aom(fd) => fd.width as u32,
            #[cfg(feature = "unsafe-asm")]
            Self::Rav1dFfi(f) => f.width(),
        }
    }

    pub(crate) fn height(&self) -> u32 {
        match self {
            Self::Rav1dSafe(f) => f.height(),
            #[cfg(feature = "zenav1-aom")]
            Self::Zenav1Aom(fd) => fd.height as u32,
            #[cfg(feature = "unsafe-asm")]
            Self::Rav1dFfi(f) => f.height(),
        }
    }
}

/// Internal AV1 still-item frame decoder backend.
pub(crate) enum Av1FrameBackend {
    Rav1dSafe(ManagedRav1d),
    #[cfg(feature = "zenav1-aom")]
    Zenav1Aom {
        frame_size_limit: u32,
        alloc_pref: crate::alloc_util::AllocPref,
    },
    #[cfg(feature = "unsafe-asm")]
    Rav1dFfi(crate::decoder::FfiFrameDecoder),
}

impl Av1FrameBackend {
    /// Construct a `Rav1dSafe` backend unconditionally (used by sparse / sans-I/O paths).
    pub(crate) fn new_rav1d_only(config: &DecoderConfig) -> Result<Self> {
        let mut settings = Settings::default();
        settings.threads = config.threads;
        settings.apply_grain = config.apply_grain;
        settings.frame_size_limit = config.frame_size_limit;

        let decoder = Rav1dDecoder::with_settings(settings).map_err(|e| {
            e.map_error(|re| error_from_rav1d(re, "Failed to create decoder"))
                .at()
        })?;
        Ok(Self::Rav1dSafe(ManagedRav1d::new(decoder)))
    }

    /// Construct the managed container decoder's backend (`Zenav1Aom` if
    /// requested and enabled, otherwise `Rav1dSafe`).
    pub(crate) fn new_for_managed(config: &DecoderConfig) -> Result<Self> {
        #[cfg(feature = "zenav1-aom")]
        if config.decode_backend == DecodeBackend::Zenav1Aom {
            return Ok(Self::Zenav1Aom {
                frame_size_limit: config.frame_size_limit,
                alloc_pref: config.alloc_pref,
            });
        }
        let _ = DecodeBackend::Rav1dSafe;
        Self::new_rav1d_only(config)
    }

    /// Construct an FFI `Rav1dFfi` backend.
    #[cfg(feature = "unsafe-asm")]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new_ffi(config: &DecoderConfig) -> Self {
        Self::Rav1dFfi(crate::decoder::FfiFrameDecoder::new(config))
    }

    pub(crate) fn rav1d_mut(&mut self) -> Option<&mut ManagedRav1d> {
        match self {
            Self::Rav1dSafe(m) => Some(m),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    pub(crate) fn is_zenav1_aom(&self) -> bool {
        #[cfg(feature = "zenav1-aom")]
        if matches!(self, Self::Zenav1Aom { .. }) {
            return true;
        }
        false
    }

    pub(crate) fn decode_rav1d_frame(
        &mut self,
        data: &[u8],
        context: &'static str,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Frame> {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        match self {
            Self::Rav1dSafe(rav1d) => rav1d.decode_frame(data, context, stop),
            #[allow(unreachable_patterns)]
            _ => Err(at!(Error::Unsupported(
                "sparse decoder requires Rav1dSafe backend"
            ))),
        }
    }

    /// Decode a single AV1 still-image payload using this backend.
    pub(crate) fn decode_frame(
        &mut self,
        data: &[u8],
        context: &'static str,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        match self {
            Self::Rav1dSafe(rav1d) => rav1d
                .decode_frame(data, context, stop)
                .map(DecodedAv1Frame::Rav1dSafe),
            #[cfg(feature = "zenav1-aom")]
            Self::Zenav1Aom {
                frame_size_limit,
                alloc_pref,
            } => super::aom::decode_item_aom(data, *frame_size_limit, *alloc_pref, stop)
                .map(DecodedAv1Frame::Zenav1Aom),
            #[cfg(feature = "unsafe-asm")]
            Self::Rav1dFfi(ffi) => {
                stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                ffi.decode_frame(data).map(DecodedAv1Frame::Rav1dFfi)
            }
        }
    }

    /// Convert a decoded primary (+ optional alpha) frame into a [`PixelBuf`] and [`ImageInfo`].
    pub(crate) fn convert_to_image(
        primary: DecodedAv1Frame,
        alpha: Option<DecodedAv1Frame>,
        props: ContainerProps<'_>,
        sup: FrameSupplements,
        opts: FrameConvertOpts,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(PixelBuf, ImageInfo)> {
        match (primary, alpha) {
            (DecodedAv1Frame::Rav1dSafe(p), None) => {
                convert_rav1d_to_image(p, None, props, sup, opts, stop)
            }
            (DecodedAv1Frame::Rav1dSafe(p), Some(DecodedAv1Frame::Rav1dSafe(a))) => {
                convert_rav1d_to_image(p, Some(a), props, sup, opts, stop)
            }
            #[cfg(feature = "zenav1-aom")]
            (DecodedAv1Frame::Zenav1Aom(p), None) => {
                super::aom::convert_aom_to_image(p, None, props, sup, opts, stop)
            }
            #[cfg(feature = "zenav1-aom")]
            (DecodedAv1Frame::Zenav1Aom(p), Some(DecodedAv1Frame::Zenav1Aom(a))) => {
                super::aom::convert_aom_to_image(p, Some(a), props, sup, opts, stop)
            }
            #[cfg(feature = "unsafe-asm")]
            (DecodedAv1Frame::Rav1dFfi(p), None) => {
                crate::decoder::convert_ffi_to_image(p, None, props, sup, opts, stop)
            }
            #[cfg(feature = "unsafe-asm")]
            (DecodedAv1Frame::Rav1dFfi(p), Some(DecodedAv1Frame::Rav1dFfi(a))) => {
                crate::decoder::convert_ffi_to_image(p, Some(a), props, sup, opts, stop)
            }
            #[allow(unreachable_patterns)]
            _ => Err(at!(Error::InvalidState(
                "primary and alpha frames decoded with different backends".into(),
            ))),
        }
    }

    /// Build a [`StripConverter`] from a decoded primary (+ optional alpha) frame.
    pub(crate) fn frame_to_strip_converter(
        primary: DecodedAv1Frame,
        alpha: Option<DecodedAv1Frame>,
        props: ContainerProps<'_>,
        sup: FrameSupplements,
        opts: FrameConvertOpts,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(StripConverter, ImageInfo)> {
        match (primary, alpha) {
            (DecodedAv1Frame::Rav1dSafe(p), None) => {
                rav1d_frame_to_strip_converter(p, None, props, sup, opts, stop)
            }
            (DecodedAv1Frame::Rav1dSafe(p), Some(DecodedAv1Frame::Rav1dSafe(a))) => {
                rav1d_frame_to_strip_converter(p, Some(a), props, sup, opts, stop)
            }
            #[allow(unreachable_patterns)]
            (p, a) => {
                let (pixels, info) = Self::convert_to_image(p, a, props, sup, opts, stop)?;
                Ok((StripConverter::new_from_pixels(pixels), info))
            }
        }
    }
}

#[cfg(all(test, feature = "unsafe-asm"))]
mod ffi_backend_tests {
    use super::*;
    use crate::decoder_managed::frame_convert::{
        ContainerProps, FrameConvertOpts, FrameSupplements,
    };
    use crate::decoder_managed::metadata::MetadataSource;

    #[test]
    fn ffi_frame_backend_decodes_still_vector() {
        let data = include_bytes!("../../tests/vectors/zenavif/mono_5x3_8b_full.avif");
        let parser = zenavif_parse::AvifParser::from_bytes(data).unwrap();
        let primary = parser.primary_data().unwrap();
        let mut backend = Av1FrameBackend::new_ffi(&DecoderConfig::new().threads(1));
        let frame = backend
            .decode_frame(&primary, "ffi test", &enough::Unstoppable)
            .unwrap();
        assert_eq!((frame.width(), frame.height()), (5, 3));
        let props = ContainerProps::from_parser(&parser, MetadataSource::Primary);
        let opts = FrameConvertOpts {
            prefer_8bit: false,
            native_gray: false,
            alloc_pref: crate::alloc_util::AllocPref::CodecDefault,
        };
        let (buf, info) = Av1FrameBackend::convert_to_image(
            frame,
            None,
            props,
            FrameSupplements::default(),
            opts,
            &enough::Unstoppable,
        )
        .unwrap();
        assert_eq!(
            (buf.width(), buf.height(), info.width, info.height),
            (5, 3, 5, 3)
        );
    }
}
