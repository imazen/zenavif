//! zencodec trait implementations for zenavif.
//!
//! Provides [`AvifEncoderConfig`] and [`AvifDecoderConfig`] types that implement
//! the trait hierarchy from zencodec, wrapping the native zenavif API.
//!
//! # Trait mapping
//!
//! | zencodec | zenavif adapter |
//! |----------------|-----------------|
//! | `EncoderConfig` | [`AvifEncoderConfig`] |
//! | `EncodeJob` | [`AvifEncodeJob`] |
//! | `Encoder` | [`AvifEncoder`] |
//! | `DecoderConfig` | [`AvifDecoderConfig`] |
//! | `DecodeJob<'a>` | [`AvifDecodeJob`] |
//! | `Decode` | [`AvifDecoder`] |
//! | `AnimationFrameEncoder` | [`AvifAnimationFrameEncoder`] |
//! | `AnimationFrameDecoder` | [`AvifAnimationFrameDecoder`] |
//!
//! # Layout
//!
//! Each adapter type owns a submodule. The shared decode-side helpers
//! (`orientation`, `color`, `info`, `gain_map`, `negotiate`) and the
//! thread-count policy (`threads`) sit beside them.

// ── Pattern B envelope: the original At<Error> method bodies live in private
// inherent `*_inner` helpers. Each zencodec trait method in these submodules is
// a thin `self.*_inner(..).map_err(zencodec::CodecError::of)` boundary that
// re-wraps the located native error into the shared `At<CodecError>` envelope
// (Pattern B), preserving the whereat trace. The inherent helpers keep the
// verbatim logic.

mod anim_decoder;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
mod anim_encoder;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
mod animation_repetition;
mod animation_spatial;
mod color;
mod controlled;
mod coro_decode;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
mod declared;
mod decode_config;
mod decode_job;
mod decoder;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
mod encode_config;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
mod encode_job;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
mod encoder;
mod gain_map;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
mod gain_map_encode;
pub(crate) mod grid_crop;
mod incremental;
mod info;
#[cfg(feature = "inventory")]
mod inventory;
pub(crate) mod negotiate;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
mod operating_point;
#[cfg(feature = "auto-tune")]
pub(crate) use operating_point::apply_effort_to;
pub(crate) mod orientation;
mod seekable;
mod streaming;
mod threads;

pub use anim_decoder::AvifAnimationFrameDecoder;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
pub use anim_encoder::AvifAnimationFrameEncoder;
pub use decode_config::AvifDecoderConfig;
pub use decode_job::AvifDecodeJob;
pub use decoder::AvifDecoder;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
pub use encode_config::AvifEncoderConfig;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
pub use encode_job::AvifEncodeJob;
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
pub use encoder::{AvifEncoder, AvifRowEncoder};
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
pub use operating_point::AvifCustomParams;
