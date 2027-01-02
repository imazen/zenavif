#![cfg_attr(not(feature = "c_api"), forbid(unsafe_code))]
#![cfg_attr(feature = "c_api", deny(unsafe_code))]
#![allow(clippy::missing_safety_doc)]
//! AVIF container parser (ISOBMFF/MIAF demuxer).
//!
//! Extracts AV1 payloads, alpha channels, grid tiles, animation frames,
//! and container metadata from AVIF files. Written in safe Rust with
//! fallible allocations throughout.
//!
//! The primary API is [`AvifParser`], which performs zero-copy parsing by
//! recording byte offsets and resolving data on demand.
//!
//! A legacy eager API (`read_avif`) is available behind the `eager` feature flag.

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use log::{debug, warn};

use byteorder::ReadBytesExt;
use fallible_collections::TryReserveError;
use std::borrow::Cow;
use std::convert::{TryFrom, TryInto as _};

use std::io::{Read, Seek, SeekFrom, Take};
use std::num::NonZeroU32;
#[cfg(feature = "eager")]
use std::ops::Range;

mod meta_graph;
use meta_graph::{
    AvifInternalMeta, ExtentBounds, ExtentRange, InternalItemTransform, ItemExtents, ItemLayering,
    ResolvedExtent, extract_meta_items_with_bounds, get_item_extents, parse_grid_descriptor,
    parse_iovl_descriptor, parse_tone_map_image, read_amve, read_av1c, read_avif_meta,
    read_avif_meta_scoped_tracked, read_avif_meta_sparse, read_cclv, read_clap, read_clli,
    read_colr,
    read_hdlr, read_imir, read_irot, read_mdcv, read_pasp, resolve_grid_layout,
    retain_color_property,
};

mod obu;

mod boxes;
use crate::boxes::BoxType;
pub use crate::boxes::FourCC;

mod sparse;
pub use sparse::{
    BoxHeader, ExtentSource, ItemLocation, SparseAvifMeta, SparseOverlayLayer, parse_box_header,
    parse_exif_payload,
};

/// This crate can be used from C.
#[cfg(feature = "c_api")]
pub mod c_api;

pub use enough::{Stop, StopReason, Unstoppable};
use whereat::at;

// Registers `at_crate_info()` so the `at!()` macro can tag error origins with
// crate-aware source locations (file:line:col + GitHub links).
whereat::define_at_crate_info!();

// Arbitrary buffer size limit used for raw read_bufs on a box.
// const BUF_SIZE_LIMIT: u64 = 10 * 1024 * 1024;

/// A trait to indicate a type can be infallibly converted to `u64`.
/// This should only be implemented for infallible conversions, so only unsigned types are valid.
trait ToU64 {
    fn to_u64(self) -> u64;
}

/// Infallible: usize always fits in u64.
impl ToU64 for usize {
    fn to_u64(self) -> u64 {
        const _: () = assert!(std::mem::size_of::<usize>() <= std::mem::size_of::<u64>());
        self as u64
    }
}

/// A trait to indicate a type can be infallibly converted to `usize`.
/// This should only be implemented for infallible conversions, so only unsigned types are valid.
pub(crate) trait ToUsize {
    fn to_usize(self) -> usize;
}

/// Infallible widening cast: `$from_type` always fits in `usize`.
macro_rules! impl_to_usize_from {
    ( $from_type:ty ) => {
        impl ToUsize for $from_type {
            fn to_usize(self) -> usize {
                const _: () = assert!(std::mem::size_of::<$from_type>() <= std::mem::size_of::<usize>());
                self as usize
            }
        }
    };
}

impl_to_usize_from!(u8);
impl_to_usize_from!(u16);
impl_to_usize_from!(u32);

/// Indicate the current offset (i.e., bytes already read) in a reader
trait Offset {
    fn offset(&self) -> u64;
}

/// Wraps a reader to track the current offset
struct OffsetReader<'a, T: ?Sized> {
    reader: &'a mut T,
    offset: u64,
}

impl<'a, T: ?Sized> OffsetReader<'a, T> {
    fn new(reader: &'a mut T) -> Self {
        Self { reader, offset: 0 }
    }
}

impl<T: ?Sized> Offset for OffsetReader<'_, T> {
    fn offset(&self) -> u64 {
        self.offset
    }
}

impl<T: Read + ?Sized> Read for OffsetReader<'_, T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let bytes_read = self.reader.read(buf)?;
        self.offset = self
            .offset
            .checked_add(bytes_read.to_u64())
            // This is a `std::io::Read` impl, so the error must be a bare
            // `Error` (it converts to `std::io::Error` via `From<Error>`); the
            // `at!()` location wrapper is only for the crate's `At<Error>` results.
            .ok_or(Error::Unsupported("total bytes read too large for offset type"))?;
        Ok(bytes_read)
    }
}

pub(crate) type TryVec<T> = fallible_collections::TryVec<T>;
pub(crate) type TryString = fallible_collections::TryVec<u8>;

// To ensure we don't use stdlib allocating types by accident
#[allow(dead_code)]
struct Vec;
#[allow(dead_code)]
struct Box;
#[allow(dead_code)]
struct HashMap;
#[allow(dead_code)]
struct String;

/// Describes parser failures.
///
/// This enum wraps the standard `io::Error` type, unified with
/// our own parser error states and those of crates we use.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Parse error caused by corrupt or malformed data.
    InvalidData(&'static str),
    /// Parse error caused by limited parser support rather than invalid data.
    Unsupported(&'static str),
    /// Reflect `std::io::ErrorKind::UnexpectedEof` for short data.
    UnexpectedEOF,
    /// Propagate underlying errors from `std::io`.
    Io(std::io::Error),
    /// `read_mp4` terminated without detecting a moov box.
    NoMoov,
    /// Out of memory
    OutOfMemory,
    /// Resource limit exceeded during parsing
    ResourceLimitExceeded(&'static str),
    /// Operation was stopped/cancelled
    Stopped(enough::StopReason),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            Self::InvalidData(s) | Self::Unsupported(s) | Self::ResourceLimitExceeded(s) => s,
            Self::UnexpectedEOF => "EOF",
            Self::Io(err) => return err.fmt(f),
            Self::NoMoov => "Missing Moov box",
            Self::OutOfMemory => "OOM",
            Self::Stopped(reason) => return write!(f, "Stopped: {}", reason),
        };
        f.write_str(msg)
    }
}

impl std::error::Error for Error {}

impl From<bitreader::BitReaderError> for Error {
    #[cold]
    #[cfg_attr(debug_assertions, track_caller)]
    fn from(err: bitreader::BitReaderError) -> Self {
        log::warn!("bitreader: {err}");
        Self::InvalidData("truncated bits")
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        match err.kind() {
            std::io::ErrorKind::UnexpectedEof => Self::UnexpectedEOF,
            _ => Self::Io(err),
        }
    }
}

impl From<std::string::FromUtf8Error> for Error {
    fn from(_: std::string::FromUtf8Error) -> Self {
        Self::InvalidData("invalid utf8")
    }
}

impl From<std::num::TryFromIntError> for Error {
    fn from(_: std::num::TryFromIntError) -> Self {
        Self::Unsupported("integer conversion failed")
    }
}

impl From<Error> for std::io::Error {
    fn from(err: Error) -> Self {
        let kind = match err {
            Error::InvalidData(_) => std::io::ErrorKind::InvalidData,
            Error::UnexpectedEOF => std::io::ErrorKind::UnexpectedEof,
            Error::Io(io_err) => return io_err,
            _ => std::io::ErrorKind::Other,
        };
        Self::new(kind, err)
    }
}

impl From<TryReserveError> for Error {
    fn from(_: TryReserveError) -> Self {
        Self::OutOfMemory
    }
}

impl From<enough::StopReason> for Error {
    fn from(reason: enough::StopReason) -> Self {
        Self::Stopped(reason)
    }
}

// Codec-agnostic error taxonomy (zencodec PR #103). Maps every [`Error`]
// variant to exactly one coarse [`zencodec::ErrorCategory`] so a consumer can
// route on the category (HTTP status, retry policy, logging) without naming
// this enum. `zencodec` is a *hard* dependency of this crate (the legacy
// `zencodec` cargo feature is a deprecated no-op), so the impl is unconditional.
//
// `codec_name()` is `Some("zenavif-parse")`: this is the container demuxer's own
// crate, and when the sibling `zenavif` codec wraps a parse error it delegates
// only the `category()` (its own `CategorizedError` reports
// `codec_name() == Some("zenavif")`), so this name is what a consumer sees only
// when using the parser directly.
impl zencodec::errors::CategorizedError for Error {
    fn codec_name(&self) -> Option<&'static str> {
        Some("zenavif-parse")
    }

    fn category(&self) -> zencodec::ErrorCategory {
        // zencodec 0.1.26 shipped `ErrorCategory` as an origin-first, two-level
        // enum (`Image`/`Request`/`Resource`/`Policy`/`Stopped`/`Io`/`Internal`),
        // not the flat enum this mapping was originally written against (the
        // `cancellation-classification-99` git-patch predates a same-day reshape
        // that landed before the crates.io publish). Every arm below maps to the
        // same semantic bucket as before, just through the new nesting; the leaf
        // `From` shortcuts (`ImageError::Malformed.into()`, `L::Pixels.into()`,
        // etc.) avoid spelling the outer wrapper at every call site.
        use zencodec::errors::{
            CodecIoKind, ErrorCategory, ImageError, LimitKind as L, ResourceError,
            UnsupportedImageKind as U,
        };
        match self {
            // Corrupt or malformed container/bitstream content.
            Self::InvalidData(_) => ImageError::Malformed.into(),
            // A missing `moov` box is a structurally incomplete/malformed container.
            Self::NoMoov => ImageError::Malformed.into(),
            // The container parsed, but uses a feature this demuxer doesn't handle.
            Self::Unsupported(_) => U::Feature.into(),
            // Input ended before a complete structure could be read.
            Self::UnexpectedEOF => ImageError::UnexpectedEof.into(),
            // An underlying `std::io` failure. The opaque `CodecIoKind` is the
            // portable choice: this crate enables `zencodec` with
            // `default-features = false`, so the std `ErrorKind` payload is absent.
            Self::Io(_) => ErrorCategory::Io(CodecIoKind::opaque()),
            // Allocation failed (distinct from a configured resource limit).
            Self::OutOfMemory => ResourceError::OutOfMemory.into(),
            // A configured parser cap was hit. The variant carries only a
            // `&'static str` label (not a structured kind), so recover the
            // precise `LimitKind` by matching the label text against the
            // fixed set this crate constructs (see the `ResourceLimitExceeded`
            // construction sites). Any future/unrecognized label falls back to
            // `Pixels`, the dominant decode-size axis.
            Self::ResourceLimitExceeded(label) => match *label {
                // Reader-side cap on raw bytes read from an untrusted input
                // stream before any container parsing happens — bounds the
                // size of the encoded input, not decoded pixel memory.
                "input exceeds peak_memory_limit" | "input size exceeds max_input_bytes" => {
                    L::InputSize.into()
                }
                // Tracked peak allocation during eager box/sample parsing.
                "peak memory limit exceeded" | "box payload exceeds peak_memory_limit" => {
                    L::Memory.into()
                }
                "total megapixels limit exceeded" => L::TotalPixels.into(),
                "animation frame count limit exceeded" => L::Frames.into(),
                // Grid tile count doesn't have its own `LimitKind`; it bounds
                // the number of image tiles composited into the final decode,
                // so `Pixels` (the decode-size axis) is the true fallback.
                "grid tile count limit exceeded" => L::Pixels.into(),
                _ => L::Pixels.into(),
            },
            // Cooperative cancellation / deadline — delegate to the zencodec
            // `StopReason` arm (`Cancelled` vs `TimedOut`).
            Self::Stopped(reason) => reason.category(),
        }
    }
}

// NOTE on `?`-propagation of foreign errors:
//
// whereat provides a blanket `impl<E> From<E> for At<E>`, which gives us
// `From<Error> for At<Error>` for free — so a bare `Error` value propagates
// through `?` into an `At<Error>` result (without an added location frame; the
// frame is captured at the origin via `at!()`).
//
// We CANNOT add `impl From<ForeignError> for At<Error>` for foreign error types
// (bitreader::BitReaderError, std::io::Error, …): both `At` and those error
// types are defined outside this crate, so such impls violate the orphan rule.
// Instead, every site that propagates a foreign error into an `At<Error>`
// result wraps it explicitly with `.map_err(|e| at!(Error::from(e)))?`, which
// both converts to `Error` and captures the location. This matches the sibling
// `zenavif` crate's pattern.

/// Result shorthand using our Error enum, with source-location tracking.
///
/// The error type is [`whereat::At<Error>`], which wraps the underlying
/// [`Error`] together with the source location(s) it propagated through.
/// Use [`At::error`] (borrow) or [`At::decompose`] (consume) to inspect the
/// inner [`Error`].
pub type Result<T, E = whereat::At<Error>> = std::result::Result<T, E>;

#[cfg(test)]
mod error_category_tests {
    use super::Error;
    use zencodec::errors::{
        CategorizedError, CodecIoKind, ErrorCategory as C, ImageError, LimitKind as L,
        ResourceError, UnsupportedImageKind as U,
    };

    #[test]
    fn error_category_mapping() {
        assert_eq!(Error::InvalidData("x").codec_name(), Some("zenavif-parse"));

        // Malformed / corrupt container content.
        assert_eq!(Error::InvalidData("bad").category(), C::Image(ImageError::Malformed));
        assert_eq!(Error::NoMoov.category(), C::Image(ImageError::Malformed));

        // Parser doesn't handle this container feature.
        assert_eq!(
            Error::Unsupported("construction method").category(),
            C::Image(ImageError::Unsupported(U::Feature))
        );

        // Truncated input.
        assert_eq!(Error::UnexpectedEOF.category(), C::Image(ImageError::UnexpectedEof));

        // Underlying I/O.
        assert_eq!(
            Error::Io(std::io::Error::other("disk")).category(),
            C::Io(CodecIoKind::opaque())
        );

        // Allocation failure.
        assert_eq!(Error::OutOfMemory.category(), C::Resource(ResourceError::OutOfMemory));

        // Configured parser cap -> precise LimitKind per label text, matching
        // every `ResourceLimitExceeded` construction site in this crate.
        assert_eq!(
            Error::ResourceLimitExceeded("input exceeds peak_memory_limit").category(),
            C::Resource(ResourceError::Limits(L::InputSize))
        );
        assert_eq!(
            Error::ResourceLimitExceeded("input size exceeds max_input_bytes").category(),
            C::Resource(ResourceError::Limits(L::InputSize))
        );
        assert_eq!(
            Error::ResourceLimitExceeded("peak memory limit exceeded").category(),
            C::Resource(ResourceError::Limits(L::Memory))
        );
        assert_eq!(
            Error::ResourceLimitExceeded("box payload exceeds peak_memory_limit").category(),
            C::Resource(ResourceError::Limits(L::Memory))
        );
        assert_eq!(
            Error::ResourceLimitExceeded("total megapixels limit exceeded").category(),
            C::Resource(ResourceError::Limits(L::TotalPixels))
        );
        assert_eq!(
            Error::ResourceLimitExceeded("animation frame count limit exceeded").category(),
            C::Resource(ResourceError::Limits(L::Frames))
        );
        assert_eq!(
            Error::ResourceLimitExceeded("grid tile count limit exceeded").category(),
            C::Resource(ResourceError::Limits(L::Pixels))
        );
        // Unrecognized label -> true fallback (Pixels).
        assert_eq!(
            Error::ResourceLimitExceeded("some future limit").category(),
            C::Resource(ResourceError::Limits(L::Pixels))
        );

        // Cooperative cancellation / deadline -> delegated to StopReason.
        assert_eq!(
            Error::Stopped(enough::StopReason::Cancelled).category(),
            C::Stopped(enough::StopReason::Cancelled)
        );
        assert_eq!(
            Error::Stopped(enough::StopReason::TimedOut).category(),
            C::Stopped(enough::StopReason::TimedOut)
        );

        // The blanket `impl CategorizedError for At<E>` forwards both axes.
        let at_err = whereat::At::from(Error::InvalidData("x"));
        assert_eq!(at_err.category(), C::Image(ImageError::Malformed));
        assert_eq!(at_err.codec_name(), Some("zenavif-parse"));
    }
}

/// Basic ISO box structure.
///
/// mp4 files are a sequence of possibly-nested 'box' structures.  Each box
/// begins with a header describing the length of the box's data and a
/// four-byte box type which identifies the type of the box. Together these
/// are enough to interpret the contents of that section of the file.
///
/// See ISO 14496-12:2015 § 4.2
#[derive(Debug, Clone, Copy)]
struct RawBoxHeader {
    /// Box type.
    name: BoxType,
    /// Size of the box in bytes.
    size: u64,
    /// Offset to the start of the contained data (or header size).
    offset: u64,
    /// Uuid for extended type.
    #[allow(unused)]
    uuid: Option<[u8; 16]>,
}

impl RawBoxHeader {
    /// 4-byte size + 4-byte type
    const MIN_SIZE: u64 = 8;
    /// 4-byte size + 4-byte type + 16-byte size
    const MIN_LARGE_SIZE: u64 = 16;
}

/// File type box 'ftyp'.
#[derive(Debug)]
#[allow(unused)]
struct FileTypeBox {
    major_brand: FourCC,
    minor_version: u32,
    compatible_brands: TryVec<FourCC>,
}

/// AV1 codec configuration from the `av1C` property box.
///
/// Contains the AV1 codec parameters as signaled in the container.
/// See AV1-ISOBMFF § 2.3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AV1Config {
    /// AV1 seq_profile (0=Main, 1=High, 2=Professional)
    pub profile: u8,
    /// AV1 seq_level_idx for operating point 0
    pub level: u8,
    /// AV1 seq_tier for operating point 0
    pub tier: u8,
    /// Bit depth (8, 10, or 12)
    pub bit_depth: u8,
    /// True if monochrome (no chroma planes)
    pub monochrome: bool,
    /// Chroma subsampling X (1 = horizontally subsampled)
    pub chroma_subsampling_x: u8,
    /// Chroma subsampling Y (1 = vertically subsampled)
    pub chroma_subsampling_y: u8,
    /// Chroma sample position (0=unknown, 1=vertical, 2=colocated)
    pub chroma_sample_position: u8,
}

/// Colour information from the `colr` property box.
///
/// Can be either CICP-based (`nclx`) or an ICC profile (`rICC`/`prof`).
/// See ISOBMFF § 12.1.5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColorInformation {
    /// CICP-based color information (colour_type = 'nclx')
    Nclx {
        /// Colour primaries (ITU-T H.273 Table 2)
        color_primaries: u16,
        /// Transfer characteristics (ITU-T H.273 Table 3)
        transfer_characteristics: u16,
        /// Matrix coefficients (ITU-T H.273 Table 4)
        matrix_coefficients: u16,
        /// True if full range (0-255 for 8-bit), false if limited/studio range
        full_range: bool,
    },
    /// ICC profile (colour_type = 'rICC' or 'prof')
    IccProfile(std::vec::Vec<u8>),
}

/// Image dimensions declared by the container's `ispe` property.
///
/// These values come only from the primary item's Image Spatial Extents box;
/// they are not inferred from the AV1 bitstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSpatialExtents {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// Image rotation from the `irot` property box.
///
/// Specifies a counter-clockwise rotation to apply after decoding.
/// See ISOBMFF § 12.1.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageRotation {
    /// Rotation angle in degrees counter-clockwise: 0, 90, 180, or 270.
    pub angle: u16,
}

/// Image mirror from the `imir` property box.
///
/// Specifies a mirror (flip) axis to apply after rotation.
/// See ISOBMFF § 12.1.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageMirror {
    /// Mirror axis: 0 exchanges top and bottom; 1 exchanges left and right.
    pub axis: u8,
}

/// Clean aperture from the `clap` property box.
///
/// Defines a crop rectangle as a centered region. All values are
/// stored as exact rationals (numerator/denominator).
/// See ISOBMFF § 12.1.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanAperture {
    /// Width of the clean aperture (numerator)
    pub width_n: u32,
    /// Width of the clean aperture (denominator)
    pub width_d: u32,
    /// Height of the clean aperture (numerator)
    pub height_n: u32,
    /// Height of the clean aperture (denominator)
    pub height_d: u32,
    /// Horizontal offset of the clean aperture center (numerator, signed)
    pub horiz_off_n: i32,
    /// Horizontal offset of the clean aperture center (denominator)
    pub horiz_off_d: u32,
    /// Vertical offset of the clean aperture center (numerator, signed)
    pub vert_off_n: i32,
    /// Vertical offset of the clean aperture center (denominator)
    pub vert_off_d: u32,
}

/// Pixel aspect ratio from the `pasp` property box.
///
/// For AVIF, the spec requires this to be 1:1 if present.
/// See ISOBMFF § 12.1.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelAspectRatio {
    /// Horizontal spacing
    pub h_spacing: u32,
    /// Vertical spacing
    pub v_spacing: u32,
}

/// Content light level info from the `clli` property box.
///
/// HDR metadata for display mapping.
/// See ISOBMFF § 12.1.5 / ITU-T H.274.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentLightLevel {
    /// Maximum content light level (cd/m²)
    pub max_content_light_level: u16,
    /// Maximum picture average light level (cd/m²)
    pub max_pic_average_light_level: u16,
}

/// Mastering display colour volume from the `mdcv` property box.
///
/// HDR metadata describing the mastering display's color volume.
/// See ISOBMFF § 12.1.5 / SMPTE ST 2086.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MasteringDisplayColourVolume {
    /// Display primaries: [(x, y); 3] in 0.00002 units (CIE 1931)
    /// Order: green, blue, red (per SMPTE ST 2086)
    pub primaries: [(u16, u16); 3],
    /// White point (x, y) in 0.00002 units
    pub white_point: (u16, u16),
    /// Maximum display luminance in 0.0001 cd/m² units
    pub max_luminance: u32,
    /// Minimum display luminance in 0.0001 cd/m² units
    pub min_luminance: u32,
}

/// Content colour volume from the `cclv` property box.
///
/// Describes the colour volume of the content. Derived from H.265 D.2.40 /
/// ITU-T H.274. All fields are optional, controlled by presence flags.
/// See ISOBMFF § 12.1.5.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentColourVolume {
    /// Content colour primaries (x, y) for 3 primaries, as signed i32.
    /// Present only if `ccv_primaries_present_flag` was set.
    pub primaries: Option<[(i32, i32); 3]>,
    /// Minimum luminance value. Present only if flag was set.
    pub min_luminance: Option<u32>,
    /// Maximum luminance value. Present only if flag was set.
    pub max_luminance: Option<u32>,
    /// Average luminance value. Present only if flag was set.
    pub avg_luminance: Option<u32>,
}

/// Ambient viewing environment from the `amve` property box.
///
/// Describes the ambient viewing conditions under which the content
/// was authored. See ISOBMFF § 12.1.5 / H.265 D.2.39.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmbientViewingEnvironment {
    /// Ambient illuminance in units of 1/10000 lux
    pub ambient_illuminance: u32,
    /// Ambient light x chromaticity (CIE 1931), units of 1/50000
    pub ambient_light_x: u16,
    /// Ambient light y chromaticity (CIE 1931), units of 1/50000
    pub ambient_light_y: u16,
}

/// Per-channel gain map parameters from ISO 21496-1.
///
/// Each field is a rational number (numerator/denominator pair) describing
/// how to apply the gain map for this channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GainMapChannel {
    /// Minimum gain map value (numerator).
    pub gain_map_min_n: i32,
    /// Minimum gain map value (denominator).
    pub gain_map_min_d: u32,
    /// Maximum gain map value (numerator).
    pub gain_map_max_n: i32,
    /// Maximum gain map value (denominator).
    pub gain_map_max_d: u32,
    /// Gamma curve parameter (numerator).
    pub gamma_n: u32,
    /// Gamma curve parameter (denominator).
    pub gamma_d: u32,
    /// Base image offset (numerator).
    pub base_offset_n: i32,
    /// Base image offset (denominator).
    pub base_offset_d: u32,
    /// Alternate image offset (numerator).
    pub alternate_offset_n: i32,
    /// Alternate image offset (denominator).
    pub alternate_offset_d: u32,
}

/// Gain map metadata from a ToneMapImage (`tmap`) derived image item.
///
/// Describes how to apply a gain map to convert between SDR and HDR
/// renditions. The gain map is a separate AV1-encoded image that, combined
/// with this metadata, allows reconstructing an HDR image from the SDR base.
///
/// See ISO 21496-1:2025 for the full specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GainMapMetadata {
    /// If true, each RGB channel has independent gain map parameters.
    /// If false, `channels[0]` applies to all three channels.
    pub is_multichannel: bool,
    /// If true, the gain map is encoded in the base image's colour space.
    /// If false, it's in the alternate image's colour space.
    pub use_base_colour_space: bool,
    /// ISO 21496-1 backward direction flag (bit 2 of flags byte).
    /// When true, the base image is HDR and the alternate is SDR.
    /// Default false = base is SDR, alternate is HDR.
    pub backward_direction: bool,
    /// Base HDR headroom (numerator).
    pub base_hdr_headroom_n: u32,
    /// Base HDR headroom (denominator).
    pub base_hdr_headroom_d: u32,
    /// Alternate HDR headroom (numerator).
    pub alternate_hdr_headroom_n: u32,
    /// Alternate HDR headroom (denominator).
    pub alternate_hdr_headroom_d: u32,
    /// Per-channel parameters. For single-channel mode, only index 0 is
    /// meaningful (indices 1 and 2 are copies of index 0).
    pub channels: [GainMapChannel; 3],
}

impl GainMapMetadata {
    /// Parse an ISO 21496-1 AVIF `tmap` item payload into a `GainMapMetadata`.
    ///
    /// This is the public mirror of the internal parser. Useful for testing
    /// and for consumers who hold raw tmap payload bytes.
    pub fn parse_tmap_bytes(data: &[u8]) -> Result<Self> {
        parse_tone_map_image(data)
    }

    /// Serialize this metadata to the ISO 21496-1 AVIF `tmap` item payload format.
    ///
    /// This is the inverse of the internal `parse_tone_map_image` function and
    /// produces the exact byte sequence expected in an AVIF `tmap` item. The
    /// output can be passed to `zenavif_serialize::Aviffy::set_gain_map` or
    /// used for byte-level roundtrip testing.
    ///
    /// Always writes the full (non-common-denominator) wire form: inputs that
    /// were parsed from the `FLAG_COMMON_DENOMINATOR` compact layout are
    /// re-expanded to per-field `(numerator, denominator)` pairs and the
    /// compact form is NOT preserved.
    // TODO: optional byte-exact preservation of common-denominator inputs
    // would require storing `was_common_denom: Option<u32>` alongside the
    // expanded fields and re-emitting the compact layout when set.
    ///
    /// `version` and `minimum_version` are always written as 0.
    /// Writer version is always emitted as `0` (we don't claim any
    /// extensions beyond the base ISO 21496-1 spec).
    pub fn to_bytes(&self) -> std::vec::Vec<u8> {
        let channel_count = if self.is_multichannel { 3usize } else { 1usize };
        let mut buf = std::vec::Vec::with_capacity(6 + 16 + channel_count * 40);
        buf.push(0u8); // version
        buf.extend_from_slice(&0u16.to_be_bytes()); // minimum_version
        buf.extend_from_slice(&0u16.to_be_bytes()); // writer_version (always 0)
        let flags = (u8::from(self.is_multichannel) << 7)
            | (u8::from(self.use_base_colour_space) << 6)
            | (u8::from(self.backward_direction) << 2);
        buf.push(flags);
        buf.extend_from_slice(&self.base_hdr_headroom_n.to_be_bytes());
        buf.extend_from_slice(&self.base_hdr_headroom_d.to_be_bytes());
        buf.extend_from_slice(&self.alternate_hdr_headroom_n.to_be_bytes());
        buf.extend_from_slice(&self.alternate_hdr_headroom_d.to_be_bytes());
        for ch in self.channels.iter().take(channel_count) {
            buf.extend_from_slice(&ch.gain_map_min_n.to_be_bytes());
            buf.extend_from_slice(&ch.gain_map_min_d.to_be_bytes());
            buf.extend_from_slice(&ch.gain_map_max_n.to_be_bytes());
            buf.extend_from_slice(&ch.gain_map_max_d.to_be_bytes());
            buf.extend_from_slice(&ch.gamma_n.to_be_bytes());
            buf.extend_from_slice(&ch.gamma_d.to_be_bytes());
            buf.extend_from_slice(&ch.base_offset_n.to_be_bytes());
            buf.extend_from_slice(&ch.base_offset_d.to_be_bytes());
            buf.extend_from_slice(&ch.alternate_offset_n.to_be_bytes());
            buf.extend_from_slice(&ch.alternate_offset_d.to_be_bytes());
        }
        buf
    }
}

// ─── zencodec conversions ────────────────────────────────────────────

impl TryFrom<&GainMapChannel> for zencodec::gainmap::GainMapComponent {
    type Error = Error;

    fn try_from(ch: &GainMapChannel) -> std::result::Result<Self, Self::Error> {
        use core::num::NonZeroU32;
        use zencodec::gainmap::{SignedFraction, UnsignedFraction};
        let min = SignedFraction::new(
            ch.gain_map_min_n,
            NonZeroU32::new(ch.gain_map_min_d).ok_or(Error::InvalidData("zero gain_map_min_d"))?,
        );
        let max = SignedFraction::new(
            ch.gain_map_max_n,
            NonZeroU32::new(ch.gain_map_max_d).ok_or(Error::InvalidData("zero gain_map_max_d"))?,
        );
        let gamma = UnsignedFraction::new(
            ch.gamma_n,
            NonZeroU32::new(ch.gamma_d).ok_or(Error::InvalidData("zero gamma_d"))?,
        );
        let base_offset = SignedFraction::new(
            ch.base_offset_n,
            NonZeroU32::new(ch.base_offset_d).ok_or(Error::InvalidData("zero base_offset_d"))?,
        );
        let alternate_offset = SignedFraction::new(
            ch.alternate_offset_n,
            NonZeroU32::new(ch.alternate_offset_d)
                .ok_or(Error::InvalidData("zero alternate_offset_d"))?,
        );
        Self::new(min, max, gamma, base_offset, alternate_offset)
            .ok_or(Error::InvalidData("invalid gain map channel parameters"))
    }
}

impl TryFrom<&GainMapMetadata> for zencodec::gainmap::GainMapMetadata {
    type Error = Error;

    fn try_from(md: &GainMapMetadata) -> std::result::Result<Self, Self::Error> {
        use core::num::NonZeroU32;
        use zencodec::gainmap::{
            GainMapChannels, GainMapColorSpace, GainMapComponent, UnsignedFraction,
        };
        let channels = if md.is_multichannel {
            GainMapChannels::PerChannel([
                GainMapComponent::try_from(&md.channels[0])?,
                GainMapComponent::try_from(&md.channels[1])?,
                GainMapComponent::try_from(&md.channels[2])?,
            ])
        } else {
            GainMapChannels::Shared(GainMapComponent::try_from(&md.channels[0])?)
        };
        let base_h = UnsignedFraction::new(
            md.base_hdr_headroom_n,
            NonZeroU32::new(md.base_hdr_headroom_d)
                .ok_or(Error::InvalidData("zero base_hdr_headroom_d"))?,
        );
        let alt_h = UnsignedFraction::new(
            md.alternate_hdr_headroom_n,
            NonZeroU32::new(md.alternate_hdr_headroom_d)
                .ok_or(Error::InvalidData("zero alternate_hdr_headroom_d"))?,
        );
        let space = if md.use_base_colour_space {
            GainMapColorSpace::Base
        } else {
            GainMapColorSpace::Alternate
        };
        let meta = Self::new(channels, base_h, alt_h, space)
            .ok_or(Error::InvalidData("invalid gain map metadata"))?;
        meta.with_backward_direction(md.backward_direction)
            .ok_or(Error::InvalidData("inconsistent gain map direction"))
    }
}

impl From<&zencodec::gainmap::GainMapComponent> for GainMapChannel {
    fn from(ch: &zencodec::gainmap::GainMapComponent) -> Self {
        let min = ch.min_gain_stops();
        let max = ch.max_gain_stops();
        let gamma = ch.gamma();
        let base_off = ch.base_offset();
        let alt_off = ch.alternate_offset();
        Self {
            gain_map_min_n: min.numerator,
            gain_map_min_d: min.denominator.get(),
            gain_map_max_n: max.numerator,
            gain_map_max_d: max.denominator.get(),
            gamma_n: gamma.numerator,
            gamma_d: gamma.denominator.get(),
            base_offset_n: base_off.numerator,
            base_offset_d: base_off.denominator.get(),
            alternate_offset_n: alt_off.numerator,
            alternate_offset_d: alt_off.denominator.get(),
        }
    }
}

impl From<&zencodec::gainmap::GainMapMetadata> for GainMapMetadata {
    fn from(p: &zencodec::gainmap::GainMapMetadata) -> Self {
        use zencodec::gainmap::{GainMapColorSpace, GainMapDirection};
        let headroom_base = p.base_hdr_headroom();
        let headroom_alt = p.alternate_hdr_headroom();
        let chs = p.channels();
        Self {
            is_multichannel: chs.is_multichannel(),
            use_base_colour_space: matches!(p.application_space(), GainMapColorSpace::Base),
            backward_direction: p
                .backward_direction()
                .unwrap_or_else(|| matches!(p.direction(), Some(GainMapDirection::Reverse))),
            base_hdr_headroom_n: headroom_base.numerator,
            base_hdr_headroom_d: headroom_base.denominator.get(),
            alternate_hdr_headroom_n: headroom_alt.numerator,
            alternate_hdr_headroom_d: headroom_alt.denominator.get(),
            channels: [
                GainMapChannel::from(&chs.channel(0)),
                GainMapChannel::from(&chs.channel(1)),
                GainMapChannel::from(&chs.channel(2)),
            ],
        }
    }
}

/// Gain map information extracted from an AVIF container.
///
/// Bundles the ISO 21496-1 metadata, the raw AV1-encoded gain map image data,
/// and the alternate rendition's color information into a single type.
///
/// The `gain_map_data` field contains an AV1 bitstream that can be decoded
/// with any AV1 decoder (e.g., rav1d) to obtain the gain map pixel values.
///
/// # Example
///
/// ```no_run
/// let bytes = std::fs::read("hdr.avif").unwrap();
/// let parser = zenavif_parse::AvifParser::from_bytes(&bytes).unwrap();
/// if let Some(Ok(gm)) = parser.gain_map() {
///     println!("Gain map: {} bytes", gm.gain_map_data.len());
///     println!("Multichannel: {}", gm.metadata.is_multichannel);
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AvifGainMap {
    /// ISO 21496-1 gain map metadata (parsed from the `tmap` item payload).
    pub metadata: GainMapMetadata,
    /// Raw AV1 bitstream of the gain map image. Decode with an AV1 decoder
    /// to obtain the gain map pixel values.
    pub gain_map_data: std::vec::Vec<u8>,
    /// Color information for the alternate (typically HDR) rendition,
    /// from the `tmap` item's `colr` property.
    pub alt_color_info: Option<ColorInformation>,
}

/// Depth auxiliary image extracted from an AVIF container.
///
/// AVIF supports auxiliary images via `auxl` item references with `auxC` type
/// properties, following the HEIF (ISO 23008-12) auxiliary image mechanism.
/// Depth maps use the auxiliary type URN
/// `urn:mpeg:mpegB:cicp:systems:auxiliary:depth` (MPEG-B Part 23) or the
/// legacy HEVC-style `urn:mpeg:hevc:2015:auxid:2`.
///
/// The `data` field contains a raw AV1 bitstream that can be decoded with
/// any AV1 decoder to obtain the depth image pixel values (typically
/// monochrome 8-bit or 10-bit).
///
/// # Example
///
/// ```no_run
/// let bytes = std::fs::read("portrait.avif").unwrap();
/// let parser = zenavif_parse::AvifParser::from_bytes(&bytes).unwrap();
/// if let Some(Ok(dm)) = parser.depth_map() {
///     println!("Depth map: {}x{}, {} bytes AV1 data", dm.width, dm.height, dm.data.len());
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AvifDepthMap {
    /// Raw AV1 bitstream of the depth auxiliary image. Decode with an AV1
    /// decoder to obtain grayscale depth pixel values.
    pub data: std::vec::Vec<u8>,
    /// Width of the depth image in pixels (from `ispe` property).
    pub width: u32,
    /// Height of the depth image in pixels (from `ispe` property).
    pub height: u32,
    /// AV1 codec configuration for the depth item (from `av1C` property).
    pub av1_config: Option<AV1Config>,
    /// Color information for the depth item (from `colr` property), if present.
    pub color_info: Option<ColorInformation>,
}

/// Operating point selector from the `a1op` property box.
///
/// Selects which AV1 operating point to decode for multi-operating-point images.
/// See AVIF § 4.3.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperatingPointSelector {
    /// Operating point index (0..31)
    pub op_index: u8,
}

/// Layer selector from the `lsel` property box.
///
/// Selects which spatial layer to render for layered/progressive images.
/// See HEIF (ISO 23008-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerSelector {
    /// Layer ID to render (0-3), or 0xFFFF for all layers (progressive)
    pub layer_id: u16,
}

/// AV1 layered image indexing from the `a1lx` property box.
///
/// Provides byte sizes for the first 3 layers so decoders can seek
/// to a specific layer without parsing the full bitstream.
/// See AVIF § 4.3.6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AV1LayeredImageIndexing {
    /// Byte sizes of layers 0, 1, 2. The last layer's size is implicit
    /// (total item size minus the sum of these three).
    pub layer_sizes: [u32; 3],
}

/// Options for parsing AVIF files
///
/// Prefer using [`DecodeConfig::lenient()`] with [`AvifParser`] instead.
#[derive(Debug, Clone, Copy)]
#[derive(Default)]
pub struct ParseOptions {
    /// Enable lenient parsing mode
    ///
    /// When true, non-critical validation errors (like non-zero flags in boxes
    /// that expect zero flags) will be ignored instead of returning errors.
    /// This allows parsing of slightly malformed but otherwise valid AVIF files.
    ///
    /// Default: false (strict validation)
    pub lenient: bool,
}

/// Configuration for parsing AVIF files with resource limits and validation options
///
/// Provides fine-grained control over resource consumption during AVIF parsing,
/// allowing defensive parsing against malicious or malformed files.
///
/// Resource limits are checked **before** allocations occur, preventing out-of-memory
/// conditions from malicious files that claim unrealistic dimensions or counts.
///
/// # Examples
///
/// ```rust
/// use zenavif_parse::DecodeConfig;
///
/// // Default limits (suitable for most apps)
/// let config = DecodeConfig::default();
///
/// // Strict limits for untrusted input
/// let config = DecodeConfig::default()
///     .with_peak_memory_limit(100_000_000)  // 100MB
///     .with_total_megapixels_limit(64)       // 64MP max
///     .with_max_animation_frames(100);       // 100 frames
///
/// // No limits (backwards compatible with read_avif)
/// let config = DecodeConfig::unlimited();
/// ```
#[derive(Debug, Clone)]
pub struct DecodeConfig {
    /// Maximum peak heap memory usage in bytes.
    /// Default: 1GB (1,000,000,000 bytes)
    pub peak_memory_limit: Option<u64>,

    /// Maximum total megapixels for grid images.
    /// Default: 512 megapixels
    pub total_megapixels_limit: Option<u32>,

    /// Maximum number of animation frames.
    /// Default: 10,000 frames
    pub max_animation_frames: Option<u32>,

    /// Maximum number of grid tiles.
    /// Default: 1,000 tiles
    pub max_grid_tiles: Option<u32>,

    /// Enable lenient parsing mode.
    /// Default: false (strict validation)
    pub lenient: bool,
}

impl Default for DecodeConfig {
    fn default() -> Self {
        Self {
            peak_memory_limit: Some(1_000_000_000),
            total_megapixels_limit: Some(512),
            max_animation_frames: Some(10_000),
            max_grid_tiles: Some(1_000),
            lenient: false,
        }
    }
}

impl DecodeConfig {
    /// Create a configuration with no resource limits.
    ///
    /// Equivalent to the behavior of `read_avif()` before resource limits were added.
    pub fn unlimited() -> Self {
        Self {
            peak_memory_limit: None,
            total_megapixels_limit: None,
            max_animation_frames: None,
            max_grid_tiles: None,
            lenient: false,
        }
    }

    /// Set the peak memory limit in bytes
    pub fn with_peak_memory_limit(mut self, bytes: u64) -> Self {
        self.peak_memory_limit = Some(bytes);
        self
    }

    /// Set the total megapixels limit for grid images
    pub fn with_total_megapixels_limit(mut self, megapixels: u32) -> Self {
        self.total_megapixels_limit = Some(megapixels);
        self
    }

    /// Set the maximum animation frame count
    pub fn with_max_animation_frames(mut self, frames: u32) -> Self {
        self.max_animation_frames = Some(frames);
        self
    }

    /// Set the maximum grid tile count
    pub fn with_max_grid_tiles(mut self, tiles: u32) -> Self {
        self.max_grid_tiles = Some(tiles);
        self
    }

    /// Enable lenient parsing mode
    pub fn lenient(mut self, lenient: bool) -> Self {
        self.lenient = lenient;
        self
    }
}

/// Grid configuration for tiled/grid-based AVIF images
#[derive(Debug, Clone, PartialEq)]
/// Grid image configuration
///
/// For tiled/grid AVIF images, this describes the grid layout.
/// Grid images are composed of multiple AV1 image items (tiles) arranged in a rectangular grid.
///
/// ## Grid Layout Determination
///
/// Grid layout can be specified in two ways:
/// 1. **Explicit ImageGrid property box** - contains rows, columns, and output dimensions
/// 2. **Calculated from ispe properties** - when no ImageGrid box exists, dimensions are
///    calculated by dividing the grid item's dimensions by a tile's dimensions
///
/// ## Output Dimensions
///
/// - `output_width` and `output_height` may be 0, indicating the decoder should calculate
///   them from the tile dimensions
/// - When non-zero, they specify the exact output dimensions of the composed image
pub struct GridConfig {
    /// Number of tile rows (1-256)
    pub rows: u8,
    /// Number of tile columns (1-256)
    pub columns: u8,
    /// Output width in pixels (0 = calculate from tiles)
    pub output_width: u32,
    /// Output height in pixels (0 = calculate from tiles)
    pub output_height: u32,
}

/// Spatial transform step applied to an image item (`clap` -> `irot` -> `imir`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ItemTransform {
    /// Clean aperture crop, if any.
    pub clean_aperture: Option<CleanAperture>,
    /// Rotation (`irot`), if any.
    pub rotation: Option<ImageRotation>,
    /// Mirroring (`imir`), if any.
    pub mirror: Option<ImageMirror>,
}

impl From<InternalItemTransform> for ItemTransform {
    fn from(tx: InternalItemTransform) -> Self {
        Self {
            clean_aperture: tx.clean_aperture,
            rotation: tx.rotation,
            mirror: tx.mirror,
        }
    }
}

/// Parsed `ImageOverlay` (`iovl`) derived-item descriptor (ISO 23008-12 § 6.6.2.4).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImageOverlay {
    /// 16-bit RGBA canvas fill color `[R, G, B, A]` (`0..=65535`).
    pub canvas_fill_value: [u16; 4],
    /// Output canvas width in pixels.
    pub output_width: u32,
    /// Output canvas height in pixels.
    pub output_height: u32,
    /// Signed `(horizontal_offset, vertical_offset)` for each layer in `dimg` order.
    pub layer_offsets: std::vec::Vec<(i32, i32)>,
}

fn to_public_transforms(src: &[InternalItemTransform]) -> std::vec::Vec<ItemTransform> {
    src.iter().copied().map(ItemTransform::from).collect()
}

/// Frame information for animated AVIF
#[cfg(feature = "eager")]
#[deprecated(since = "1.5.0", note = "Use `AvifParser::frame()` which returns `FrameRef` instead")]
#[derive(Debug)]
pub struct AnimationFrame {
    /// AV1 bitstream data for this frame
    pub data: TryVec<u8>,
    /// Duration in milliseconds (0 if unknown)
    pub duration_ms: u32,
}

/// Animation configuration for animated AVIF (avis brand)
#[cfg(feature = "eager")]
#[deprecated(since = "1.5.0", note = "Use `AvifParser::animation_info()` and `AvifParser::frames()` instead")]
#[derive(Debug)]
#[allow(deprecated)]
pub struct AnimationConfig {
    /// EXIF TIFF bytes belonging to the color track.
    pub exif: Option<std::vec::Vec<u8>>,
    /// XMP XML bytes belonging to the color track.
    pub xmp: Option<std::vec::Vec<u8>>,
    /// Total number of playbacks (0 = infinite)
    pub loop_count: u64,
    /// Static HDR metadata from the color track.
    pub hdr: AnimationHdrMetadata,
    /// Spatial properties of the color sample entry, not the poster.
    pub spatial: AnimationSpatialMetadata,
    /// All frames in the animation
    pub frames: TryVec<AnimationFrame>,
}

// Internal structures for animation parsing

#[derive(Debug)]
struct MovieHeader {
    _timescale: u32,
    _duration: u64,
}

#[derive(Debug)]
struct MediaHeader {
    timescale: u32,
    _duration: u64,
}

#[derive(Debug)]
struct TimeToSampleEntry {
    sample_count: u32,
    sample_delta: u32,
}

#[derive(Debug)]
struct SampleToChunkEntry {
    first_chunk: u32,
    samples_per_chunk: u32,
    _sample_description_index: u32,
}

/// Per-sample byte sizes from the `stsz` box.
///
/// A constant-size table (`sample_size != 0`) stores only `(size, count)`, so
/// it is represented without materializing `count` copies — a malformed ~12-byte
/// `stsz` could otherwise declare `count = 64M` and force a 256 MB allocation
/// from nothing (the box-size cross-check that bounds the variable branch does
/// not apply to the constant branch). Sizes are synthesized on access instead.
#[derive(Debug)]
enum SampleSizes {
    /// Every sample has the same size.
    Constant { size: u32, count: usize },
    /// Explicit per-sample sizes (length-bounded by the box bytes).
    Variable(TryVec<u32>),
}

impl SampleSizes {
    /// Number of samples in the table.
    fn len(&self) -> usize {
        match self {
            SampleSizes::Constant { count, .. } => *count,
            SampleSizes::Variable(v) => v.len(),
        }
    }

    /// Size in bytes of sample `i`, or `None` if `i` is out of range.
    fn get(&self, i: usize) -> Option<u32> {
        match self {
            SampleSizes::Constant { size, count } => (i < *count).then_some(*size),
            SampleSizes::Variable(v) => v.get(i).copied(),
        }
    }
}

#[derive(Debug)]
struct SampleTable {
    time_to_sample: TryVec<TimeToSampleEntry>,
    sample_sizes: SampleSizes,
    /// Precomputed byte offset for each sample, derived from
    /// sample_to_chunk + chunk_offsets + sample_sizes during parsing.
    sample_offsets: TryVec<u64>,
    /// Optional 1-based sync-sample indices from `stss`. When `None`, every
    /// sample is a sync frame per ISO/IEC 14496-12 § 8.6.2.
    sync_samples: Option<TryVec<u32>>,
}

impl SampleTable {
    #[inline]
    fn is_sync_sample(&self, index: usize) -> bool {
        let Some(ref sync) = self.sync_samples else {
            return true;
        };
        let Ok(sample_num) = u32::try_from(index.saturating_add(1)) else {
            return false;
        };
        sync.contains(&sample_num)
    }
}

/// A track reference entry (e.g., auxl, cdsc) parsed from a `tref` sub-box.
#[derive(Debug)]
struct TrackReference {
    reference_type: FourCC,
    track_ids: TryVec<u32>,
}

/// Static HDR metadata from an animation color track's sample description.
/// Kept separately from the poster item, which may describe a different image.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AnimationHdrMetadata {
    pub content_light_level: Option<ContentLightLevel>,
    pub mastering_display: Option<MasteringDisplayColourVolume>,
    pub content_colour_volume: Option<ContentColourVolume>,
    pub ambient_viewing: Option<AmbientViewingEnvironment>,
}

/// Spatial properties of an animation color sample entry, independent of
/// the poster. Coordinates refer to the untransformed coded image; apply
/// clean aperture, counter-clockwise rotation, then mirroring.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AnimationSpatialMetadata {
    pub rotation: Option<ImageRotation>,
    pub mirror: Option<ImageMirror>,
    pub clean_aperture: Option<CleanAperture>,
    pub pixel_aspect_ratio: Option<PixelAspectRatio>,
}

/// Codec properties extracted from a `stsd` VisualSampleEntry.
#[derive(Debug, Clone, Default)]
struct TrackCodecConfig {
    width: u16,
    height: u16,
    av1_config: Option<AV1Config>,
    color_info: Option<ColorInformation>,
    nclx_color_info: Option<ColorInformation>,
    hdr: AnimationHdrMetadata,
    spatial: AnimationSpatialMetadata,
}

#[derive(Debug, Default)]
struct TrackSidecars {
    exif: Option<ItemExtents>,
    xmp: Option<ItemExtents>,
    idat: Option<TryVec<u8>>,
}

/// Parsed data from a single track box (`trak`).
#[derive(Debug)]
struct ParsedTrack {
    track_id: u32,
    handler_type: FourCC,
    media_timescale: u32,
    sample_table: SampleTable,
    references: TryVec<TrackReference>,
    loop_count: u64,
    codec_config: TrackCodecConfig,
    sidecars: TrackSidecars,
}

/// Paired color + optional alpha animation data after track association.
struct ParsedAnimationData {
    color_timescale: u32,
    color_sample_table: SampleTable,
    alpha_timescale: Option<u32>,
    alpha_sample_table: Option<SampleTable>,
    loop_count: u64,
    color_codec_config: TrackCodecConfig,
    premultiplied_alpha: bool,
    sidecars: TrackSidecars,
}

#[cfg(feature = "eager")]
#[deprecated(since = "1.5.0", note = "Use `AvifParser` for zero-copy parsing instead")]
#[derive(Debug, Default)]
#[allow(deprecated)]
pub struct AvifData {
    /// AV1 data for the color channels.
    ///
    /// The collected data indicated by the `pitm` box, See ISO 14496-12:2015 § 8.11.4
    pub primary_item: TryVec<u8>,
    /// AV1 data for alpha channel.
    ///
    /// Associated alpha channel for the primary item, if any
    pub alpha_item: Option<TryVec<u8>>,
    /// If true, divide RGB values by the alpha value.
    ///
    /// See `prem` in MIAF § 7.3.5.2
    pub premultiplied_alpha: bool,

    /// Grid configuration for tiled images.
    ///
    /// If present, the image is a grid and `grid_tiles` contains the tile data.
    /// Grid layout is determined either from an explicit ImageGrid property box or
    /// calculated from ispe (Image Spatial Extents) properties.
    ///
    /// ## Example
    ///
    /// ```no_run
    /// #[allow(deprecated)]
    /// use std::fs::File;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// #[allow(deprecated)]
    /// let data = zenavif_parse::read_avif(&mut File::open("image.avif")?)?;
    ///
    /// if let Some(grid) = data.grid_config {
    ///     println!("Grid: {}×{} tiles", grid.rows, grid.columns);
    ///     println!("Output: {}×{}", grid.output_width, grid.output_height);
    ///     println!("Tile count: {}", data.grid_tiles.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub grid_config: Option<GridConfig>,

    /// AV1 payloads for grid image tiles.
    ///
    /// Empty for non-grid images. For grid images, contains one entry per tile.
    ///
    /// **Tile ordering:** Tiles are guaranteed to be in the correct order for grid assembly,
    /// sorted by their dimgIdx (reference index). This is row-major order: tiles in the first
    /// row from left to right, then the second row, etc.
    pub grid_tiles: TryVec<TryVec<u8>>,

    /// Animation configuration (for animated AVIF with avis brand)
    ///
    /// When present, primary_item contains the first frame
    pub animation: Option<AnimationConfig>,

    /// AV1 codec configuration from the container's `av1C` property.
    pub av1_config: Option<AV1Config>,

    /// Preferred colour information (ICC when both ICC and nclx are present).
    pub color_info: Option<ColorInformation>,
    /// Independent nclx parameters, retained even when color_info is ICC.
    pub nclx_color_info: Option<ColorInformation>,

    /// Image rotation from the container's `irot` property.
    pub rotation: Option<ImageRotation>,

    /// Image mirror from the container's `imir` property.
    pub mirror: Option<ImageMirror>,

    /// Clean aperture (crop) from the container's `clap` property.
    pub clean_aperture: Option<CleanAperture>,

    /// Pixel aspect ratio from the container's `pasp` property.
    pub pixel_aspect_ratio: Option<PixelAspectRatio>,

    /// Content light level from the container's `clli` property.
    pub content_light_level: Option<ContentLightLevel>,

    /// Mastering display colour volume from the container's `mdcv` property.
    pub mastering_display: Option<MasteringDisplayColourVolume>,

    /// Content colour volume from the container's `cclv` property.
    pub content_colour_volume: Option<ContentColourVolume>,

    /// Ambient viewing environment from the container's `amve` property.
    pub ambient_viewing: Option<AmbientViewingEnvironment>,

    /// Operating point selector from the container's `a1op` property.
    pub operating_point: Option<OperatingPointSelector>,

    /// Layer selector from the container's `lsel` property.
    pub layer_selector: Option<LayerSelector>,

    /// AV1 layered image indexing from the container's `a1lx` property.
    pub layered_image_indexing: Option<AV1LayeredImageIndexing>,

    /// EXIF metadata from a `cdsc`-linked `Exif` item.
    ///
    /// Raw EXIF data (TIFF header onwards), with the 4-byte AVIF offset prefix stripped.
    pub exif: Option<TryVec<u8>>,

    /// XMP metadata from a `cdsc`-linked `mime` item.
    ///
    /// Raw XMP/XML data as UTF-8.
    pub xmp: Option<TryVec<u8>>,

    /// Gain map metadata from a `tmap` derived image item.
    pub gain_map_metadata: Option<GainMapMetadata>,

    /// AV1-encoded gain map image data.
    pub gain_map_item: Option<TryVec<u8>>,

    /// Color information for the alternate (HDR) rendition from the `tmap` item.
    pub gain_map_color_info: Option<ColorInformation>,

    /// Depth auxiliary image data, if present.
    pub depth_item: Option<TryVec<u8>>,

    /// Width of the depth auxiliary image (from `ispe`).
    pub depth_width: u32,

    /// Height of the depth auxiliary image (from `ispe`).
    pub depth_height: u32,

    /// AV1 codec configuration for the depth auxiliary item.
    pub depth_av1_config: Option<AV1Config>,

    /// Color information for the depth auxiliary item.
    pub depth_color_info: Option<ColorInformation>,

    /// Major brand from the `ftyp` box (e.g., `*b"avif"` or `*b"avis"`).
    pub major_brand: [u8; 4],

    /// Compatible brands from the `ftyp` box.
    pub compatible_brands: std::vec::Vec<[u8; 4]>,
}

#[cfg(feature = "eager")]
#[allow(deprecated)]
impl AvifData {
    /// Get the full gain map bundle, if present.
    ///
    /// Consumes the gain map metadata and data from this `AvifData` and returns
    /// an [`AvifGainMap`]. Returns `None` if no gain map metadata or data is present.
    pub fn gain_map(&self) -> Option<AvifGainMap> {
        let metadata = self.gain_map_metadata.as_ref()?.clone();
        let gain_map_data = self.gain_map_item.as_ref()?.to_vec();
        Some(AvifGainMap {
            metadata,
            gain_map_data,
            alt_color_info: self.gain_map_color_info.clone(),
        })
    }

    /// Get the depth auxiliary image bundle, if present.
    ///
    /// Returns [`AvifDepthMap`] with the raw AV1 depth data, dimensions,
    /// and codec/color info. Returns `None` if no depth auxiliary is present.
    pub fn depth_map(&self) -> Option<AvifDepthMap> {
        let data = self.depth_item.as_ref()?.to_vec();
        Some(AvifDepthMap {
            data,
            width: self.depth_width,
            height: self.depth_height,
            av1_config: self.depth_av1_config.clone(),
            color_info: self.depth_color_info.clone(),
        })
    }
}

// # Memory Usage
//
// This implementation loads all image data into owned vectors (`TryVec<u8>`), which has
// memory implications depending on the file type:
//
// - **Static images**: Single copy of compressed data (~5-50KB typical)
//   - `primary_item`: compressed AV1 data
//   - `alpha_item`: compressed alpha data (if present)
//
// - **Grid images**: All tiles loaded (~100KB-2MB for large grids)
//   - `grid_tiles`: one compressed tile per grid cell
//
// - **Animated images**: All frames loaded eagerly (⚠️ HIGH MEMORY)
//   - Internal mdat boxes: ~500KB for 95-frame video
//   - Extracted frames: ~500KB duplicated in `animation.frames[].data`
//   - **Total: ~2× file size in memory**
//
// For large animated files, consider using a streaming approach or processing frames
// individually rather than loading the entire `AvifData` structure.

#[cfg(feature = "eager")]
#[allow(deprecated)]
impl AvifData {
    #[deprecated(since = "1.5.0", note = "Use `AvifParser::from_reader()` instead")]
    pub fn from_reader<R: Read>(reader: &mut R) -> Result<Self> {
        read_avif(reader)
    }

    /// Parses AV1 data to get basic properties of the opaque channel
    pub fn primary_item_metadata(&self) -> Result<AV1Metadata> {
        AV1Metadata::parse_av1_bitstream(&self.primary_item)
    }

    /// Parses AV1 data to get basic properties about the alpha channel, if any
    pub fn alpha_item_metadata(&self) -> Result<Option<AV1Metadata>> {
        self.alpha_item.as_deref().map(AV1Metadata::parse_av1_bitstream).transpose()
    }
}

/// Chroma subsampling configuration for AV1/AVIF.
///
/// `(false, false)` = 4:4:4 (no subsampling).
/// `(true, true)` = 4:2:0 (both axes subsampled).
/// `(true, false)` = 4:2:2 (horizontal only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChromaSubsampling {
    /// Whether the horizontal (X) axis is subsampled.
    pub horizontal: bool,
    /// Whether the vertical (Y) axis is subsampled.
    pub vertical: bool,
}

impl ChromaSubsampling {
    /// 4:4:4 — no chroma subsampling.
    pub const NONE: Self = Self { horizontal: false, vertical: false };
    /// 4:2:0 — both axes subsampled.
    pub const YUV420: Self = Self { horizontal: true, vertical: true };
    /// 4:2:2 — horizontal subsampling only.
    pub const YUV422: Self = Self { horizontal: true, vertical: false };
}

impl From<(bool, bool)> for ChromaSubsampling {
    fn from((h, v): (bool, bool)) -> Self {
        Self { horizontal: h, vertical: v }
    }
}

impl From<ChromaSubsampling> for (bool, bool) {
    fn from(cs: ChromaSubsampling) -> Self {
        (cs.horizontal, cs.vertical)
    }
}

/// AV1 sequence header metadata parsed from an OBU bitstream.
///
/// See [`AvifParser::primary_metadata()`] and [`AV1Metadata::parse_av1_bitstream()`].
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct AV1Metadata {
    /// Should be true for non-animated AVIF
    pub still_picture: bool,
    pub max_frame_width: NonZeroU32,
    pub max_frame_height: NonZeroU32,
    /// 8, 10, or 12
    pub bit_depth: u8,
    /// 0, 1 or 2 for the level of complexity
    pub seq_profile: u8,
    /// Chroma subsampling. Use named fields (`horizontal`, `vertical`) or
    /// constants like [`ChromaSubsampling::YUV420`].
    pub chroma_subsampling: ChromaSubsampling,
    pub monochrome: bool,
    /// CICP color primaries signaled by the AV1 sequence header.
    pub color_primaries: u8,
    /// CICP transfer characteristics signaled by the AV1 sequence header.
    pub transfer_characteristics: u8,
    /// CICP matrix coefficients signaled by the AV1 sequence header.
    pub matrix_coefficients: u8,
    /// Full-range flag signaled by the AV1 sequence header.
    pub full_range: bool,
    /// AV1 base quantizer index (0-255) from the first frame header.
    /// `None` if the frame header could not be parsed.
    /// 0 = lossless candidate, 255 = worst quality.
    pub base_q_idx: Option<u8>,
    /// Whether the encoding is lossless (all quantization parameters are zero
    /// and chroma is not subsampled).
    /// `None` if the frame header could not be parsed.
    pub lossless: Option<bool>,
}

impl AV1Metadata {
    /// Parses raw AV1 bitstream (sequence header + optional frame header).
    ///
    /// Extracts sequence-level metadata and attempts to parse the first frame
    /// header for quantization/lossless detection.
    ///
    /// This is for the bare image payload from an encoder, not an AVIF/HEIF file.
    /// To parse AVIF files, see [`AvifParser::from_reader()`].
    #[inline(never)]
    pub fn parse_av1_bitstream(obu_bitstream: &[u8]) -> Result<Self> {
        let (h, frame_quant) = obu::parse_obu_with_frame_info(obu_bitstream)?;
        let no_chroma_subsampling = !h.color.chroma_subsampling.horizontal
            && !h.color.chroma_subsampling.vertical;
        Ok(Self {
            still_picture: h.still_picture,
            max_frame_width: h.max_frame_width,
            max_frame_height: h.max_frame_height,
            bit_depth: h.color.bit_depth,
            seq_profile: h.seq_profile,
            chroma_subsampling: h.color.chroma_subsampling,
            monochrome: h.color.monochrome,
            color_primaries: h.color.color_primaries,
            transfer_characteristics: h.color.transfer_characteristics,
            matrix_coefficients: h.color.matrix_coefficients,
            full_range: h.color.color_range != 0,
            base_q_idx: frame_quant.map(|fq| fq.base_q_idx),
            lossless: frame_quant.map(|fq| fq.coded_lossless && no_chroma_subsampling),
        })
    }

    /// Parse AV1 Sequence Header metadata from a leading bitstream prefix (e.g.
    /// the first 64 bytes of an AV1 item), stopping as soon as the Sequence
    /// Header OBU is decoded without reading subsequent Frame OBUs.
    ///
    /// Leaves `base_q_idx` and `lossless` as `None` because frame headers are
    /// not inspected.
    pub fn parse_sequence_header_prefix(obu_prefix: &[u8]) -> Result<Self> {
        let h = obu::parse_sequence_header_prefix(obu_prefix)?;
        Ok(Self {
            still_picture: h.still_picture,
            max_frame_width: h.max_frame_width,
            max_frame_height: h.max_frame_height,
            bit_depth: h.color.bit_depth,
            seq_profile: h.seq_profile,
            chroma_subsampling: h.color.chroma_subsampling,
            monochrome: h.color.monochrome,
            color_primaries: h.color.color_primaries,
            transfer_characteristics: h.color.transfer_characteristics,
            matrix_coefficients: h.color.matrix_coefficients,
            full_range: h.color.color_range != 0,
            base_q_idx: None,
            lossless: None,
        })
    }
}

/// Exact frame timing in the animation's media timescale. No conversion to
/// milliseconds or floating-point seconds is performed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnimationFrameTiming {
    /// Media ticks per second.
    pub timescale: u32,
    /// Presentation timestamp, in media ticks.
    pub pts_in_timescales: u64,
    /// Sample duration, in media ticks.
    pub duration_in_timescales: u32,
}

/// A single frame from an animated AVIF, with zero-copy when possible.
///
/// The `data` field is `Cow::Borrowed` when the frame lives in a single
/// contiguous mdat extent, and `Cow::Owned` when extents must be concatenated.
pub struct FrameRef<'a> {
    pub data: Cow<'a, [u8]>,
    /// Alpha channel data for this frame, if the animation has a separate alpha track.
    pub alpha_data: Option<Cow<'a, [u8]>>,
    /// Legacy whole milliseconds, truncated and saturated to `u32::MAX`.
    /// Use [`AvifParser::frame_timing`] for exact media ticks.
    pub duration_ms: u32,
}

/// Byte range of a media data box within the file.
struct MdatBounds {
    offset: u64,
    length: u64,
}

/// Zero-copy AVIF parser backed by a borrowed or owned byte buffer.
///
/// `AvifParser` records byte offsets during parsing but does **not** copy
/// mdat payload data. Data access methods return `Cow<[u8]>` — borrowed
/// when the item is a single contiguous extent, owned when extents must
/// be concatenated.
///
/// # Constructors
///
/// | Method | Lifetime | Zero-copy? |
/// |--------|----------|------------|
/// | [`from_bytes`](Self::from_bytes) | `'data` | Yes — borrows the slice |
/// | [`from_owned`](Self::from_owned) | `'static` | Within the owned buffer |
/// | [`from_reader`](Self::from_reader) | `'static` | Reads all, then owned |
///
/// # Example
///
/// ```no_run
/// use zenavif_parse::AvifParser;
///
/// let bytes = std::fs::read("image.avif")?;
/// let parser = AvifParser::from_bytes(&bytes)?;
/// let primary = parser.primary_data()?; // Cow::Borrowed for single-extent
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct AvifParser<'data> {
    raw: Cow<'data, [u8]>,
    mdat_bounds: TryVec<MdatBounds>,
    idat: Option<TryVec<u8>>,
    primary: ItemExtents,
    alpha: Option<ItemExtents>,
    alpha_aux_present: bool,
    grid_config: Option<GridConfig>,
    tiles: TryVec<ItemExtents>,
    tile_layerings: TryVec<ItemLayering>,
    overlay_config: Option<ImageOverlay>,
    overlay_layers: TryVec<ParserOverlayLayer>,
    animation_data: Option<AnimationParserData>,
    premultiplied_alpha: bool,
    spatial_extents: Option<ImageSpatialExtents>,
    av1_config: Option<AV1Config>,
    color_info: Option<ColorInformation>,
    nclx_color_info: Option<ColorInformation>,
    rotation: Option<ImageRotation>,
    mirror: Option<ImageMirror>,
    clean_aperture: Option<CleanAperture>,
    pre_transforms: std::vec::Vec<ItemTransform>,
    pixel_aspect_ratio: Option<PixelAspectRatio>,
    content_light_level: Option<ContentLightLevel>,
    mastering_display: Option<MasteringDisplayColourVolume>,
    content_colour_volume: Option<ContentColourVolume>,
    ambient_viewing: Option<AmbientViewingEnvironment>,
    operating_point: Option<OperatingPointSelector>,
    layer_selector: Option<LayerSelector>,
    layered_image_indexing: Option<AV1LayeredImageIndexing>,
    exif_item: Option<ItemExtents>,
    xmp_item: Option<ItemExtents>,
    gain_map_metadata: Option<GainMapMetadata>,
    gain_map: Option<ItemExtents>,
    gain_map_color_info: Option<ColorInformation>,
    depth_item: Option<ItemExtents>,
    depth_width: u32,
    depth_height: u32,
    depth_av1_config: Option<AV1Config>,
    depth_color_info: Option<ColorInformation>,
    major_brand: [u8; 4],
    compatible_brands: std::vec::Vec<[u8; 4]>,
}

struct ParserOverlayLayer {
    primary: ItemExtents,
    alpha: Option<ItemExtents>,
    premultiplied_alpha: bool,
    grid_config: Option<GridConfig>,
    tiles: TryVec<ItemExtents>,
    alpha_tiles: TryVec<ItemExtents>,
    tile_layerings: TryVec<ItemLayering>,
    spatial_extents: Option<ImageSpatialExtents>,
    av1_config: Option<AV1Config>,
    first_tile_av1_config: Option<AV1Config>,
    color_info: Option<ColorInformation>,
    nclx_color_info: Option<ColorInformation>,
    rotation: Option<ImageRotation>,
    mirror: Option<ImageMirror>,
    clean_aperture: Option<CleanAperture>,
    pre_transforms: std::vec::Vec<ItemTransform>,
    layering: ItemLayering,
}

/// Borrowed handle to a single composited input layer of an `iovl` overlay item.
pub struct OverlayLayerRef<'parser, 'data> {
    parser: &'parser AvifParser<'data>,
    layer: &'parser ParserOverlayLayer,
}

impl<'parser, 'data> OverlayLayerRef<'parser, 'data> {
    /// Coded bitstream of this layer (if not a grid).
    pub fn primary_data(&self) -> Result<Cow<'parser, [u8]>> {
        self.parser.resolve_item(&self.layer.primary)
    }

    /// Auxiliary alpha bitstream of this layer (if single-item alpha is present).
    pub fn alpha_data(&self) -> Option<Result<Cow<'parser, [u8]>>> {
        self.layer.alpha.as_ref().map(|item| self.parser.resolve_item(item))
    }

    /// Whether the layer's color values are premultiplied by its alpha.
    pub fn premultiplied_alpha(&self) -> bool {
        self.layer.premultiplied_alpha
    }

    /// Grid configuration if this overlay layer is itself a `grid` derived item.
    pub fn grid_config(&self) -> Option<&GridConfig> {
        self.layer.grid_config.as_ref()
    }

    /// Number of grid tiles in this overlay layer (`0` if not a grid).
    pub fn grid_tile_count(&self) -> usize {
        self.layer.tiles.len()
    }

    /// Coded bitstream for grid tile `index` when this layer is a grid.
    pub fn tile_data(&self, index: usize) -> Result<Cow<'parser, [u8]>> {
        let item = self
            .layer
            .tiles
            .get(index)
            .ok_or_else(|| at!(Error::InvalidData("overlay tile index out of bounds")))?;
        self.parser.resolve_item(item)
    }

    /// Alpha grid tile `index` when this grid layer has per-tile alpha or an alpha grid.
    pub fn alpha_tile_data(&self, index: usize) -> Option<Result<Cow<'parser, [u8]>>> {
        self.layer
            .alpha_tiles
            .get(index)
            .map(|item| self.parser.resolve_item(item))
    }

    /// Spatial extents (`ispe`), if declared.
    pub fn spatial_extents(&self) -> Option<&ImageSpatialExtents> {
        self.layer.spatial_extents.as_ref()
    }

    /// AV1 codec configuration (`av1C`), if declared.
    pub fn av1_config(&self) -> Option<&AV1Config> {
        self.layer.av1_config.as_ref()
    }

    /// First grid tile's `av1C` codec configuration (for grid overlay layers).
    pub fn tile_av1_config(&self) -> Option<&AV1Config> {
        self.layer.first_tile_av1_config.as_ref()
    }

    /// Preferred color property (ICC > nclx).
    pub fn color_info(&self) -> Option<&ColorInformation> {
        self.layer.color_info.as_ref()
    }

    /// `nclx` color property.
    pub fn nclx_color_info(&self) -> Option<&ColorInformation> {
        self.layer.nclx_color_info.as_ref()
    }

    /// Outer rotation (`irot`), if any.
    pub fn rotation(&self) -> Option<&ImageRotation> {
        self.layer.rotation.as_ref()
    }

    /// Outer mirror (`imir`), if any.
    pub fn mirror(&self) -> Option<&ImageMirror> {
        self.layer.mirror.as_ref()
    }

    /// Outer clean aperture (`clap`), if any.
    pub fn clean_aperture(&self) -> Option<&CleanAperture> {
        self.layer.clean_aperture.as_ref()
    }

    /// Earlier `iden` transform steps preceding the outer transform.
    pub fn pre_transforms(&self) -> &[ItemTransform] {
        &self.layer.pre_transforms
    }

    /// Operating point selector (`a1op`), if any.
    pub fn operating_point(&self) -> Option<&OperatingPointSelector> {
        self.layer.layering.operating_point.as_ref()
    }

    /// Layer selector (`lsel`), if any.
    pub fn layer_selector(&self) -> Option<&LayerSelector> {
        self.layer.layering.layer_selector.as_ref()
    }

    /// Layered image indexing (`a1lx`), if any.
    pub fn layered_image_indexing(&self) -> Option<&AV1LayeredImageIndexing> {
        self.layer.layering.layered_image_indexing.as_ref()
    }

    /// Per-tile `a1op` when this overlay layer is a grid.
    pub fn tile_operating_point(&self, index: usize) -> Option<&OperatingPointSelector> {
        self.layer
            .tile_layerings
            .get(index)?
            .operating_point
            .as_ref()
    }

    /// Per-tile `lsel` when this overlay layer is a grid.
    pub fn tile_layer_selector(&self, index: usize) -> Option<&LayerSelector> {
        self.layer
            .tile_layerings
            .get(index)?
            .layer_selector
            .as_ref()
    }

    /// Per-tile `a1lx` when this overlay layer is a grid.
    pub fn tile_layered_image_indexing(&self, index: usize) -> Option<&AV1LayeredImageIndexing> {
        self.layer
            .tile_layerings
            .get(index)?
            .layered_image_indexing
            .as_ref()
    }
}

struct AnimationParserData {
    media_timescale: u32,
    sample_table: SampleTable,
    #[allow(dead_code)]
    alpha_media_timescale: Option<u32>,
    alpha_sample_table: Option<SampleTable>,
    loop_count: u64,
    codec_config: TrackCodecConfig,
    premultiplied_alpha: bool,
    sidecars: TrackSidecars,
}

/// Animation metadata from [`AvifParser`]
#[derive(Debug, Clone, Copy)]
pub struct AnimationInfo {
    pub frame_count: usize,
    /// Static HDR metadata from the color track, independently of the poster.
    pub hdr: AnimationHdrMetadata,
    /// Spatial properties of the color sample entry, not the poster.
    pub spatial: AnimationSpatialMetadata,
    /// Total number of playbacks (0 = infinite), including the initial play.
    /// Uses 64 bits to preserve finite durations from version-1 track headers.
    pub loop_count: u64,
    /// Whether animation has a separate alpha track.
    pub has_alpha: bool,
    /// Media timescale (ticks per second) for the color track.
    pub timescale: u32,
}

/// Parsed structure from the box-level parse pass (no mdat data).
struct ParsedStructure {
    /// `None` for pure AVIF sequences (`avis` brand) that have only `moov`+`mdat`.
    meta: Option<AvifInternalMeta>,
    mdat_bounds: TryVec<MdatBounds>,
    animation_data: Option<ParsedAnimationData>,
    major_brand: [u8; 4],
    compatible_brands: std::vec::Vec<[u8; 4]>,
}

fn compute_frame_timing(anim: &AnimationParserData, index: usize) -> Result<AnimationFrameTiming> {
    if index >= anim.sample_table.sample_sizes.len() {
        return Err(at!(Error::InvalidData("frame index out of bounds")));
    }
    if anim.media_timescale == 0 {
        return Err(at!(Error::InvalidData("animation has zero media timescale")));
    }
    let mut remaining = index as u64;
    let mut pts = 0u64;
    for entry in &anim.sample_table.time_to_sample {
        let count = u64::from(entry.sample_count);
        let consumed = remaining.min(count);
        // A single run fits u64 (both factors originate from u32).
        pts = pts
            .checked_add(consumed * u64::from(entry.sample_delta))
            .ok_or_else(|| at!(Error::InvalidData("animation timestamp overflow")))?;
        if remaining < count {
            return Ok(AnimationFrameTiming {
                timescale: anim.media_timescale,
                pts_in_timescales: pts,
                duration_in_timescales: entry.sample_delta,
            });
        }
        remaining -= count;
    }
    Err(at!(Error::InvalidData("frame timing not found")))
}

fn calculate_frame_duration_for(st: &SampleTable, timescale: u32, index: usize) -> u32 {
    let mut current_sample: usize = 0;
    for entry in &st.time_to_sample {
        if current_sample.saturating_add(entry.sample_count as usize) > index {
            let duration_ms = if timescale > 0 {
                ((entry.sample_delta as u64) * 1000) / (timescale as u64)
            } else {
                0
            };
            return u32::try_from(duration_ms).unwrap_or(u32::MAX);
        }
        current_sample = current_sample.saturating_add(entry.sample_count as usize);
    }
    0
}

fn calculate_sample_location_for(st: &SampleTable, index: usize) -> Result<(u64, u32)> {
    let offset = *st
        .sample_offsets
        .get(index)
        .ok_or_else(|| at!(Error::InvalidData("sample index out of bounds")))?;
    let size = st
        .sample_sizes
        .get(index)
        .ok_or_else(|| at!(Error::InvalidData("sample index out of bounds")))?;
    Ok((offset, size))
}

/// Owned animation frame sample read on demand by [`SeekableAnimationParser`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OwnedAnimationFrame {
    /// AV1 temporal unit bytes for this frame.
    pub data: std::vec::Vec<u8>,
    /// Optional AV1 alpha temporal unit bytes for this frame.
    pub alpha_data: Option<std::vec::Vec<u8>>,
    /// Frame display duration in milliseconds (`0` if timescale is zero).
    pub duration_ms: u32,
    /// `true` if both color and alpha (when present) are marked as sync frames
    /// (keyframe / all-intra) in `stss` (or if `stss` is absent).
    pub is_sync: bool,
}

/// Streaming, seekable `moov` / `mdat` animation parser over `Read + Seek`.
///
/// Parses only `ftyp` and `moov` boxes on construction (skipping `mdat` via
/// `seek` without reading pixel sample payloads) and reads individual sample
/// payloads on demand in [`Self::read_frame`].
pub struct SeekableAnimationParser<R> {
    reader: R,
    total_len: u64,
    mdat_bounds: TryVec<MdatBounds>,
    animation_data: AnimationParserData,
    peak_memory_limit: Option<u64>,
    major_brand: [u8; 4],
    compatible_brands: std::vec::Vec<[u8; 4]>,
}

fn read_exact_or_eof_seekable<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<bool> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(false);
                }
                return Err(at!(Error::UnexpectedEOF));
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(at!(Error::from(e))),
        }
    }
    Ok(true)
}

fn read_box_payload_seekable<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    len: u64,
    limit: Option<u64>,
) -> Result<std::vec::Vec<u8>> {
    if let Some(cap) = limit
        && len > cap
    {
        return Err(at!(Error::ResourceLimitExceeded(
            "box payload exceeds peak_memory_limit",
        )));
    }
    let size = usize::try_from(len).map_err(|_| at!(Error::OutOfMemory))?;
    reader.seek(SeekFrom::Start(offset)).map_err(|e| at!(Error::from(e)))?;
    let mut buf = std::vec::Vec::new();
    buf.try_reserve_exact(size).map_err(|_| at!(Error::OutOfMemory))?;
    buf.resize(size, 0);
    reader.read_exact(&mut buf).map_err(|e| at!(Error::from(e)))?;
    Ok(buf)
}

impl<R: Read + Seek> SeekableAnimationParser<R> {
    /// Walk top-level boxes via `Seek`, parsing only `ftyp` + `moov` without
    /// reading any `mdat` payloads.
    pub fn new(reader: R, config: &DecodeConfig, stop: &dyn Stop) -> Result<Self> {
        Self::new_with_max_input_bytes(reader, config, None, stop)
    }

    /// Walk top-level boxes via `Seek`, enforcing an optional `max_input_bytes`
    /// limit before scanning boxes and parsing only `ftyp` + `moov` without
    /// reading any `mdat` payloads.
    pub fn new_with_max_input_bytes(
        mut reader: R,
        config: &DecodeConfig,
        max_input_bytes: Option<u64>,
        stop: &dyn Stop,
    ) -> Result<Self> {
        let total_len = reader.seek(SeekFrom::End(0)).map_err(|e| at!(Error::from(e)))?;
        if let Some(limit) = max_input_bytes
            && total_len > limit
        {
            return Err(at!(Error::ResourceLimitExceeded(
                "input size exceeds max_input_bytes",
            )));
        }
        reader.seek(SeekFrom::Start(0)).map_err(|e| at!(Error::from(e)))?;

        let parse_opts = ParseOptions { lenient: config.lenient };
        let mut tracker = ResourceTracker::new(config);
        let mut offset = 0u64;
        let mut major_brand = None;
        let mut compatible_brands = std::vec::Vec::new();
        let mut mdat_bounds = TryVec::new();
        let mut parsed_anim: Option<ParsedAnimationData> = None;

        while offset < total_len {
            stop.check().map_err(|e| at!(Error::from(e)))?;
            reader.seek(SeekFrom::Start(offset)).map_err(|e| at!(Error::from(e)))?;

            let mut hdr = [0u8; 16];
            if !read_exact_or_eof_seekable(&mut reader, &mut hdr[..8])? {
                break;
            }
            let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let hdr_slice = if size32 == 1 {
                reader.read_exact(&mut hdr[8..16]).map_err(|e| at!(Error::from(e)))?;
                &hdr[..16]
            } else {
                &hdr[..8]
            };
            let box_hdr = parse_box_header(hdr_slice, offset, Some(total_len))?;
            let payload_off = box_hdr.payload_offset();
            let payload_len = box_hdr
                .payload_len(Some(total_len))
                .ok_or_else(|| at!(Error::UnexpectedEOF))?;
            let box_end = box_hdr
                .end_offset()
                .ok_or_else(|| at!(Error::UnexpectedEOF))?;
            if box_end > total_len {
                return Err(at!(Error::UnexpectedEOF));
            }

            if major_brand.is_none() {
                if box_hdr.fourcc() != *b"ftyp" {
                    return Err(at!(Error::InvalidData("'ftyp' box must occur first")));
                }
                let ftyp_bytes = read_box_payload_seekable(
                    &mut reader,
                    payload_off,
                    payload_len,
                    Some(64 * 1024),
                )?;
                let mut cur = std::io::Cursor::new(&ftyp_bytes[..]);
                let mut off_r = OffsetReader::new(&mut cur);
                let mut b = BMFFBox {
                    head: RawBoxHeader {
                        name: BoxType::FileTypeBox,
                        size: box_hdr.size(),
                        offset: 0,
                        uuid: None,
                    },
                    content: <_ as Read>::take(&mut off_r as &mut dyn BoxRead, payload_len),
                };
                let ftyp = read_ftyp(&mut b)?;
                if ftyp.major_brand != b"avif" && ftyp.major_brand != b"avis" {
                    return Err(at!(Error::InvalidData("ftyp must be 'avif' or 'avis'")));
                }
                major_brand = Some(ftyp.major_brand.value);
                compatible_brands = ftyp.compatible_brands.iter().map(|c| c.value).collect();
            } else {
                match &box_hdr.fourcc().value {
                    b"moov" => {
                        tracker.reserve(payload_len)?;
                        let moov_bytes = read_box_payload_seekable(
                            &mut reader,
                            payload_off,
                            payload_len,
                            config.peak_memory_limit,
                        )?;
                        {
                            let mut cur = std::io::Cursor::new(&moov_bytes[..]);
                            let mut off_r = OffsetReader::new(&mut cur);
                            let mut b = BMFFBox {
                                head: RawBoxHeader {
                                    name: BoxType::MovieBox,
                                    size: box_hdr.size(),
                                    offset: 0,
                                    uuid: None,
                                },
                                content: <_ as Read>::take(&mut off_r as &mut dyn BoxRead, payload_len),
                            };
                            let tracks = read_moov(&mut b, stop, &parse_opts, Some(&mut tracker))?;
                            let total_track_idat: u64 = tracks
                                .iter()
                                .filter_map(|t| t.sidecars.idat.as_ref())
                                .map(|v| v.len() as u64)
                                .sum();
                            if !tracks.is_empty() {
                                let anim = associate_tracks(tracks)?;
                                let retained_idat = anim
                                    .sidecars
                                    .idat
                                    .as_ref()
                                    .map_or(0u64, |v| v.len() as u64);
                                tracker.release(total_track_idat.saturating_sub(retained_idat));
                                parsed_anim = Some(anim);
                            } else {
                                tracker.release(total_track_idat);
                            }
                        }
                        drop(moov_bytes);
                        tracker.release(payload_len);
                    }
                    b"mdat" if payload_len > 0 => {
                        mdat_bounds
                            .push(MdatBounds {
                                offset: payload_off,
                                length: payload_len,
                            })
                            .map_err(|e| at!(Error::from(e)))?;
                    }
                    _ => {}
                }
            }

            offset = box_end;
            if box_hdr.is_eof_sized() {
                break;
            }
        }
        ensure_mdat_bounds_sorted(&mut mdat_bounds);

        let major_brand = major_brand.ok_or_else(|| at!(Error::InvalidData("'ftyp' box must occur first")))?;
        let anim = parsed_anim
            .ok_or_else(|| at!(Error::InvalidData("not an animated AVIF (moov missing)")))?;
        tracker.validate_animation_frames(anim.color_sample_table.sample_sizes.len() as u32)?;

        let animation_data = AnimationParserData {
            media_timescale: anim.color_timescale,
            sample_table: anim.color_sample_table,
            alpha_media_timescale: anim.alpha_timescale,
            alpha_sample_table: anim.alpha_sample_table,
            loop_count: anim.loop_count,
            codec_config: anim.color_codec_config,
            premultiplied_alpha: anim.premultiplied_alpha,
            sidecars: anim.sidecars,
        };

        Ok(Self {
            reader,
            total_len,
            mdat_bounds,
            animation_data,
            peak_memory_limit: config.peak_memory_limit,
            major_brand,
            compatible_brands,
        })
    }

    /// Major brand (`ftyp`).
    pub fn major_brand(&self) -> &[u8; 4] {
        &self.major_brand
    }

    /// Compatible brands (`ftyp`).
    pub fn compatible_brands(&self) -> &[[u8; 4]] {
        &self.compatible_brands
    }

    /// Animation metadata (`moov`).
    pub fn animation_info(&self) -> AnimationInfo {
        AnimationInfo {
            frame_count: self.animation_data.sample_table.sample_sizes.len(),
            loop_count: self.animation_data.loop_count,
            hdr: self.animation_data.codec_config.hdr,
            spatial: self.animation_data.codec_config.spatial,
            has_alpha: self.animation_data.alpha_sample_table.is_some(),
            timescale: self.animation_data.media_timescale,
        }
    }

    /// Coded `(width, height)` declared by the color track's `stsd` sample entry
    /// (may be `(0, 0)` if omitted in the sample entry).
    pub fn animation_dimensions(&self) -> (u32, u32) {
        (
            u32::from(self.animation_data.codec_config.width),
            u32::from(self.animation_data.codec_config.height),
        )
    }

    /// `av1C` codec config from the animation color sample entry, if present.
    pub fn animation_av1_config(&self) -> Option<&AV1Config> {
        self.animation_data.codec_config.av1_config.as_ref()
    }

    /// Preferred color info (`colr`) from the animation color sample entry.
    pub fn animation_color_info(&self) -> Option<&ColorInformation> {
        self.animation_data.codec_config.color_info.as_ref()
    }

    /// `nclx` color info from the animation color sample entry.
    pub fn animation_nclx_color_info(&self) -> Option<&ColorInformation> {
        self.animation_data.codec_config.nclx_color_info.as_ref()
    }

    /// Whether the animation color track is premultiplied by its alpha track.
    pub fn animation_premultiplied_alpha(&self) -> bool {
        self.animation_data.premultiplied_alpha
    }

    /// Exact timing for frame `index`.
    pub fn frame_timing(&self, index: usize) -> Result<AnimationFrameTiming> {
        compute_frame_timing(&self.animation_data, index)
    }

    /// Whether frame `index` is marked as a sync (keyframe / all-intra) frame.
    pub fn is_sync_frame(&self, index: usize) -> bool {
        if !self.animation_data.sample_table.is_sync_sample(index) {
            return false;
        }
        if let Some(ref alpha_st) = self.animation_data.alpha_sample_table
            && index < alpha_st.sample_sizes.len()
            && !alpha_st.is_sync_sample(index)
        {
            return false;
        }
        true
    }

    fn read_sample_bytes(&mut self, offset: u64, size: u32) -> Result<std::vec::Vec<u8>> {
        let len = u64::from(size);
        let end = offset
            .checked_add(len)
            .ok_or_else(|| at!(Error::InvalidData("sample end overflow")))?;
        if end > self.total_len {
            return Err(at!(Error::UnexpectedEOF));
        }
        if !self.mdat_bounds.is_empty()
            && !self
                .mdat_bounds
                .iter()
                .any(|m| offset >= m.offset && end <= m.offset.saturating_add(m.length))
        {
            return Err(at!(Error::InvalidData("animation sample extent outside mdat")));
        }
        read_box_payload_seekable(&mut self.reader, offset, len, self.peak_memory_limit)
    }

    /// Read frame `index` (color + optional alpha payload) directly from `mdat` via `seek`.
    pub fn read_frame(&mut self, index: usize) -> Result<OwnedAnimationFrame> {
        if index >= self.animation_data.sample_table.sample_sizes.len() {
            return Err(at!(Error::InvalidData("frame index out of bounds")));
        }
        let duration_ms = calculate_frame_duration_for(
            &self.animation_data.sample_table,
            self.animation_data.media_timescale,
            index,
        );
        let (offset, size) =
            calculate_sample_location_for(&self.animation_data.sample_table, index)?;
        let is_sync = self.is_sync_frame(index);
        let data = self.read_sample_bytes(offset, size)?;

        let alpha_data = if let Some(ref alpha_st) = self.animation_data.alpha_sample_table {
            if index < alpha_st.sample_sizes.len() {
                let (a_off, a_size) = calculate_sample_location_for(alpha_st, index)?;
                Some(self.read_sample_bytes(a_off, a_size)?)
            } else {
                warn!("alpha track has fewer frames than color track (index {})", index);
                None
            }
        } else {
            None
        };

        Ok(OwnedAnimationFrame {
            data,
            alpha_data,
            duration_ms,
            is_sync,
        })
    }

    fn read_track_sidecar_item(&mut self, item: &ItemExtents) -> Result<std::vec::Vec<u8>> {
        let total_len = usize::try_from(self.total_len).unwrap_or(usize::MAX);
        let retained_idat_bytes = self
            .animation_data
            .sidecars
            .idat
            .as_ref()
            .map_or(0u64, |v| v.len() as u64);
        let mut total_bytes: u64 = 0;
        for ext in item.extents.iter() {
            let chunk_len = match ext {
                ResolvedExtent::Idat(r) => {
                    AvifParser::resolve_idat_extent_slice(
                        self.animation_data.sidecars.idat.as_deref(),
                        r,
                    )?
                    .len() as u64
                }
                ResolvedExtent::File(r) => {
                    let (start, end) =
                        AvifParser::extent_byte_range_with(total_len, &self.mdat_bounds, r)?;
                    end.saturating_sub(start) as u64
                }
            };
            total_bytes = total_bytes
                .checked_add(chunk_len)
                .ok_or_else(|| at!(Error::InvalidData("animation sidecar size overflow")))?;
        }
        if let Some(cap) = self.peak_memory_limit
            && retained_idat_bytes.saturating_add(total_bytes) > cap
        {
            return Err(at!(Error::ResourceLimitExceeded(
                "animation sidecar exceeds peak_memory_limit",
            )));
        }
        let total_size = usize::try_from(total_bytes).map_err(|_| at!(Error::OutOfMemory))?;
        let mut out = std::vec::Vec::new();
        out.try_reserve_exact(total_size)
            .map_err(|_| at!(Error::OutOfMemory))?;

        for ext in item.extents.iter() {
            match ext {
                ResolvedExtent::Idat(r) => {
                    let slice = AvifParser::resolve_idat_extent_slice(
                        self.animation_data.sidecars.idat.as_deref(),
                        r,
                    )?;
                    out.extend_from_slice(slice);
                }
                ResolvedExtent::File(r) => {
                    let (start, end) =
                        AvifParser::extent_byte_range_with(total_len, &self.mdat_bounds, r)?;
                    let len = end.saturating_sub(start);
                    let prev = out.len();
                    let new_len = prev
                        .checked_add(len)
                        .ok_or_else(|| at!(Error::OutOfMemory))?;
                    out.resize(new_len, 0);
                    self.reader
                        .seek(SeekFrom::Start(start as u64))
                        .map_err(|e| at!(Error::from(e)))?;
                    self.reader
                        .read_exact(&mut out[prev..new_len])
                        .map_err(|e| at!(Error::from(e)))?;
                }
            }
        }
        Ok(out)
    }

    /// Read color-track EXIF (with 4-byte AVIF prefix stripped), if present.
    pub fn animation_exif(&mut self) -> Option<Result<std::vec::Vec<u8>>> {
        let cloned = self.animation_data.sidecars.exif.as_ref()?.clone();
        let retained_idat_bytes = self
            .animation_data
            .sidecars
            .idat
            .as_ref()
            .map_or(0u64, |v| v.len() as u64);
        let limit = self.peak_memory_limit;
        Some(self.read_track_sidecar_item(&cloned).and_then(|raw| {
            let start = AvifParser::exif_payload_start(&raw)?;
            let stripped_len = raw.len().saturating_sub(start);
            if let Some(cap) = limit
                && retained_idat_bytes
                    .saturating_add(raw.len() as u64)
                    .saturating_add(stripped_len as u64)
                    > cap
            {
                return Err(at!(Error::ResourceLimitExceeded(
                    "animation EXIF strip exceeds peak_memory_limit",
                )));
            }
            match AvifParser::strip_exif(Cow::Owned(raw))? {
                Cow::Owned(v) => Ok(v),
                Cow::Borrowed(s) => Ok(s.to_vec()),
            }
        }))
    }

    /// Read color-track XMP, if present.
    pub fn animation_xmp(&mut self) -> Option<Result<std::vec::Vec<u8>>> {
        let cloned = self.animation_data.sidecars.xmp.as_ref()?.clone();
        Some(self.read_track_sidecar_item(&cloned))
    }
}

impl<'data> AvifParser<'data> {
    // ========================================
    // Constructors
    // ========================================

    /// Parse AVIF from a borrowed byte slice (true zero-copy).
    ///
    /// The returned parser borrows `data` — single-extent items will be
    /// returned as `Cow::Borrowed` slices into this buffer.
    pub fn from_bytes(data: &'data [u8]) -> Result<Self> {
        Self::from_bytes_with_config(data, &DecodeConfig::default(), &Unstoppable)
    }

    /// Parse AVIF from a borrowed byte slice with resource limits.
    pub fn from_bytes_with_config(
        data: &'data [u8],
        config: &DecodeConfig,
        stop: &dyn Stop,
    ) -> Result<Self> {
        let parsed = Self::parse_raw(data, config, stop)?;
        Self::build(Cow::Borrowed(data), parsed, config)
    }

    /// Parse AVIF from an owned buffer.
    ///
    /// The returned parser owns the data — single-extent items will still
    /// be returned as `Cow::Borrowed` slices (borrowing from the internal buffer).
    pub fn from_owned(data: std::vec::Vec<u8>) -> Result<AvifParser<'static>> {
        AvifParser::from_owned_with_config(data, &DecodeConfig::default(), &Unstoppable)
    }

    /// Parse AVIF from an owned buffer with resource limits.
    pub fn from_owned_with_config(
        data: std::vec::Vec<u8>,
        config: &DecodeConfig,
        stop: &dyn Stop,
    ) -> Result<AvifParser<'static>> {
        let parsed = AvifParser::parse_raw(&data, config, stop)?;
        AvifParser::build(Cow::Owned(data), parsed, config)
    }

    /// Parse AVIF from a reader (reads all bytes, then parses).
    pub fn from_reader<R: Read + ?Sized>(reader: &mut R) -> Result<AvifParser<'static>> {
        AvifParser::from_reader_with_config(reader, &DecodeConfig::default(), &Unstoppable)
    }

    /// Parse AVIF from a reader with resource limits.
    ///
    /// If `config.peak_memory_limit` is set, reading is capped at that many
    /// bytes to prevent unbounded allocation from an untrusted reader.
    pub fn from_reader_with_config<R: Read + ?Sized>(
        reader: &mut R,
        config: &DecodeConfig,
        stop: &dyn Stop,
    ) -> Result<AvifParser<'static>> {
        let mut reader = reader;
        from_reader_with_config_dyn(&mut reader, config, stop)
    }

    // ========================================
    // Internal: parse pass (records offsets, no mdat copy)
    // ========================================

    /// Parse the AVIF box structure from raw bytes, recording mdat offsets
    /// without copying mdat content.
    fn parse_raw(data: &[u8], config: &DecodeConfig, stop: &dyn Stop) -> Result<ParsedStructure> {
        let parse_opts = ParseOptions { lenient: config.lenient };
        let mut cursor = std::io::Cursor::new(data);
        let mut f = OffsetReader::new(&mut cursor);
        let mut iter = BoxIter::with_max_remaining(&mut f, data.len() as u64);

        // 'ftyp' box must occur first; see ISO 14496-12:2015 § 4.3.1
        let (major_brand, compatible_brands) = if let Some(mut b) = iter.next_box()? {
            if b.head.name == BoxType::FileTypeBox {
                let ftyp = read_ftyp(&mut b)?;
                if ftyp.major_brand != b"avif" && ftyp.major_brand != b"avis" {
                    return Err(at!(Error::InvalidData("ftyp must be 'avif' or 'avis'")));
                }
                let major = ftyp.major_brand.value;
                let compat = ftyp.compatible_brands.iter().map(|b| b.value).collect();
                (major, compat)
            } else {
                return Err(at!(Error::InvalidData("'ftyp' box must occur first")));
            }
        } else {
            return Err(at!(Error::InvalidData("'ftyp' box must occur first")));
        };

        let mut meta = None;
        let mut mdat_bounds = TryVec::new();
        let mut animation_data: Option<ParsedAnimationData> = None;

        while let Some(mut b) = iter.next_box()? {
            stop.check().map_err(|e| at!(Error::from(e)))?;

            match b.head.name {
                BoxType::MetadataBox => {
                    if meta.is_some() {
                        return Err(at!(Error::InvalidData(
                            "There should be zero or one meta boxes per ISO 14496-12:2015 § 8.11.1.1",
                        )));
                    }
                    meta = Some(read_avif_meta(&mut b, &parse_opts)?);
                }
                BoxType::MovieBox => {
                    let tracks = read_moov(&mut b, stop, &parse_opts, None)?;
                    if !tracks.is_empty() {
                        animation_data = Some(associate_tracks(tracks)?);
                    }
                }
                BoxType::MediaDataBox => {
                    if b.bytes_left() > 0 {
                        let offset = b.offset();
                        let length = b.bytes_left();
                        mdat_bounds.push(MdatBounds { offset, length }).map_err(|e| at!(Error::from(e)))?;
                    }
                    // Skip the content — we'll slice into raw later
                    skip_box_content(&mut b)?;
                }
                _ => skip_box_content(&mut b)?,
            }

            check_parser_state(&b.head, &b.content)?;
        }
        ensure_mdat_bounds_sorted(&mut mdat_bounds);

        // meta is required for still images, but pure AVIF sequences (avis brand)
        // can have only moov+mdat with no meta box.
        if meta.is_none() && animation_data.is_none() {
            return Err(at!(Error::InvalidData("missing meta")));
        }

        Ok(ParsedStructure { meta, mdat_bounds, animation_data, major_brand, compatible_brands })
    }

    /// Build an AvifParser from raw bytes + parsed structure.
    fn build(raw: Cow<'data, [u8]>, parsed: ParsedStructure, config: &DecodeConfig) -> Result<Self> {
        let tracker = ResourceTracker::new(config);

        // Store animation metadata if present
        let animation_data = if let Some(anim) = parsed.animation_data {
            tracker.validate_animation_frames(anim.color_sample_table.sample_sizes.len() as u32)?;
            Some(AnimationParserData {
                media_timescale: anim.color_timescale,
                sample_table: anim.color_sample_table,
                alpha_media_timescale: anim.alpha_timescale,
                alpha_sample_table: anim.alpha_sample_table,
                loop_count: anim.loop_count,
                codec_config: anim.color_codec_config,
                premultiplied_alpha: anim.premultiplied_alpha,
                sidecars: anim.sidecars,
            })
        } else {
            None
        };

        // Pure sequence (no meta box): only animation methods will work.
        // Use codec config from the color track's stsd if available.
        let Some(meta) = parsed.meta else {
            let track_config = animation_data.as_ref()
                .map(|a| a.codec_config.clone())
                .unwrap_or_default();
            let premultiplied_alpha = animation_data.as_ref().is_some_and(|a| a.premultiplied_alpha);
            return Ok(Self {
                raw,
                mdat_bounds: parsed.mdat_bounds,
                idat: None,
                primary: ItemExtents::default(),
                alpha: None,
                alpha_aux_present: false,
                grid_config: None,
                tiles: TryVec::new(),
                tile_layerings: TryVec::new(),
                overlay_config: None,
                overlay_layers: TryVec::new(),
                animation_data,
                premultiplied_alpha,
                spatial_extents: None,
                av1_config: track_config.av1_config,
                color_info: track_config.color_info,
                nclx_color_info: track_config.nclx_color_info,
                rotation: track_config.spatial.rotation,
                mirror: track_config.spatial.mirror,
                clean_aperture: track_config.spatial.clean_aperture,
                pre_transforms: std::vec::Vec::new(),
                pixel_aspect_ratio: track_config.spatial.pixel_aspect_ratio,
                content_light_level: track_config.hdr.content_light_level,
                mastering_display: track_config.hdr.mastering_display,
                content_colour_volume: track_config.hdr.content_colour_volume,
                ambient_viewing: track_config.hdr.ambient_viewing,
                operating_point: None,
                layer_selector: None,
                layered_image_indexing: None,
                exif_item: None,
                xmp_item: None,
                gain_map_metadata: None,
                gain_map: None,
                gain_map_color_info: None,
                depth_item: None,
                depth_width: 0,
                depth_height: 0,
                depth_av1_config: None,
                depth_color_info: None,
                major_brand: parsed.major_brand,
                compatible_brands: parsed.compatible_brands,
            });
        };

        let mut mdat_pairs = TryVec::with_capacity(parsed.mdat_bounds.len())
            .map_err(|e| at!(Error::from(e)))?;
        for m in &parsed.mdat_bounds {
            if let Some(end) = m.offset.checked_add(m.length) {
                mdat_pairs
                    .push((m.offset, end))
                    .map_err(|e| at!(Error::from(e)))?;
            }
        }
        mdat_pairs.sort_unstable();
        let idat_len = meta.idat.as_ref().map(|d| d.len() as u64);
        let extracted = extract_meta_items_with_bounds(
            &meta,
            &tracker,
            ExtentBounds {
                mdat_ranges: Some(&mdat_pairs),
                idat_len,
            },
        )?;
        let primary = extracted.primary;
        let alpha = extracted.alpha;
        let premultiplied_alpha = extracted.premultiplied_alpha;
        let depth_item = extracted.depth_item;
        let depth_width = extracted.depth_width;
        let depth_height = extracted.depth_height;
        let depth_av1_config = extracted.depth_av1_config;
        let depth_color_info = extracted.depth_color_info;
        let exif_item = extracted.exif_item;
        let xmp_item = extracted.xmp_item;
        let alpha_aux_present = extracted.alpha_aux_present;

        let (grid_config, tiles, tile_layerings) = if extracted.is_grid {
            let descriptor = if extracted.explicit_grid_prop.is_none() {
                let d = Self::resolve_extents_from_raw(
                    raw.as_ref(),
                    &parsed.mdat_bounds,
                    meta.idat.as_deref(),
                    &primary,
                )?;
                Some(parse_grid_descriptor(&d)?)
            } else {
                None
            };
            let grid_config = resolve_grid_layout(
                extracted.explicit_grid_prop.as_ref(),
                descriptor,
                extracted.spatial_extents,
                extracted.first_tile_spatial_extents,
            )?;
            tracker.validate_total_megapixels(grid_config.output_width, grid_config.output_height)?;
            (Some(grid_config), extracted.tiles, extracted.tile_layerings)
        } else {
            (None, TryVec::new(), TryVec::new())
        };

        let mut spatial_extents = extracted.spatial_extents;
        let (overlay_config, overlay_layers) = if extracted.is_overlay {
            let iovl_bytes = Self::resolve_extents_from_raw(
                raw.as_ref(),
                &parsed.mdat_bounds,
                meta.idat.as_deref(),
                &primary,
            )?;
            let parsed_iovl = parse_iovl_descriptor(&iovl_bytes, extracted.overlay_layers.len())?;
            tracker.validate_total_megapixels(parsed_iovl.output_width, parsed_iovl.output_height)?;
            if spatial_extents.is_none() {
                spatial_extents = Some(ImageSpatialExtents {
                    width: parsed_iovl.output_width,
                    height: parsed_iovl.output_height,
                });
            }
            let overlay_cfg = ImageOverlay {
                canvas_fill_value: parsed_iovl.canvas_fill_value,
                output_width: parsed_iovl.output_width,
                output_height: parsed_iovl.output_height,
                layer_offsets: parsed_iovl.layer_offsets.into_iter().collect(),
            };
            let mut layers = TryVec::new();
            for layer in extracted.overlay_layers {
                let layer_grid = if layer.is_grid {
                    let desc = if layer.explicit_grid_prop.is_none() {
                        let d = Self::resolve_extents_from_raw(
                            raw.as_ref(),
                            &parsed.mdat_bounds,
                            meta.idat.as_deref(),
                            &layer.primary,
                        )?;
                        Some(parse_grid_descriptor(&d)?)
                    } else {
                        None
                    };
                    let gc = resolve_grid_layout(
                        layer.explicit_grid_prop.as_ref(),
                        desc,
                        layer.spatial_extents,
                        layer.first_tile_spatial_extents,
                    )?;
                    let expected = usize::from(gc.rows) * usize::from(gc.columns);
                    if expected == 0 || expected != layer.tiles.len() {
                        return Err(at!(Error::InvalidData(
                            "overlay grid tile count does not match rows * columns",
                        )));
                    }
                    tracker.validate_total_megapixels(gc.output_width, gc.output_height)?;
                    Some(gc)
                } else {
                    None
                };
                layers
                    .push(ParserOverlayLayer {
                        primary: layer.primary,
                        alpha: layer.alpha,
                        premultiplied_alpha: layer.premultiplied_alpha,
                        grid_config: layer_grid,
                        tiles: layer.tiles,
                        alpha_tiles: layer.alpha_tiles,
                        tile_layerings: layer.tile_layerings,
                        spatial_extents: layer.spatial_extents,
                        av1_config: layer.av1_config,
                        first_tile_av1_config: layer.first_tile_av1_config,
                        color_info: layer.color_info,
                        nclx_color_info: layer.nclx_color_info,
                        rotation: layer.rotation,
                        mirror: layer.mirror,
                        clean_aperture: layer.clean_aperture,
                        pre_transforms: to_public_transforms(&layer.pre_transforms),
                        layering: layer.layering,
                    })
                    .map_err(|e| at!(Error::from(e)))?;
            }
            (Some(overlay_cfg), layers)
        } else {
            (None, TryVec::new())
        };

        // Resolve gain map `tmap` payload if present.
        let (gain_map_metadata, gain_map, gain_map_color_info) =
            if let (Some(tmap_extents), Some(gmap_extents)) =
                (extracted.tmap_item, extracted.gain_map)
            {
                let tmap_data = Self::resolve_extents_from_raw(
                    raw.as_ref(),
                    &parsed.mdat_bounds,
                    meta.idat.as_deref(),
                    &tmap_extents,
                )?;
                let metadata = parse_tone_map_image(&tmap_data)?;
                (Some(metadata), Some(gmap_extents), extracted.gain_map_color_info)
            } else {
                (None, None, None)
            };

        let av1_config = extracted.av1_config;
        let color_info = extracted.color_info;
        let nclx_color_info = extracted.nclx_color_info;
        let rotation = extracted.rotation;
        let mirror = extracted.mirror;
        let clean_aperture = extracted.clean_aperture;
        let pre_transforms = to_public_transforms(&extracted.pre_transforms);
        let pixel_aspect_ratio = extracted.pixel_aspect_ratio;
        let content_light_level = extracted.content_light_level;
        let mastering_display = extracted.mastering_display;
        let content_colour_volume = extracted.content_colour_volume;
        let ambient_viewing = extracted.ambient_viewing;
        let operating_point = extracted.operating_point;
        let layer_selector = extracted.layer_selector;
        let layered_image_indexing = extracted.layered_image_indexing;

        // Clone idat
        let idat = if let Some(ref idat_data) = meta.idat {
            let mut cloned = TryVec::new();
            cloned.extend_from_slice(idat_data).map_err(|e| at!(Error::from(e)))?;
            Some(cloned)
        } else {
            None
        };

        Ok(Self {
            raw,
            mdat_bounds: parsed.mdat_bounds,
            idat,
            primary,
            alpha,
            alpha_aux_present,
            grid_config,
            tiles,
            tile_layerings,
            overlay_config,
            overlay_layers,
            animation_data,
            premultiplied_alpha,
            spatial_extents,
            av1_config,
            color_info,
            nclx_color_info,
            rotation,
            mirror,
            clean_aperture,
            pre_transforms,
            pixel_aspect_ratio,
            content_light_level,
            mastering_display,
            content_colour_volume,
            ambient_viewing,
            operating_point,
            layer_selector,
            layered_image_indexing,
            exif_item,
            xmp_item,
            gain_map_metadata,
            gain_map,
            gain_map_color_info,
            depth_item,
            depth_width,
            depth_height,
            depth_av1_config,
            depth_color_info,
            major_brand: parsed.major_brand,
            compatible_brands: parsed.compatible_brands,
        })
    }

    // ========================================
    // Internal helpers
    // ========================================

    /// Resolve flattened file/idat item extents from raw container + idat buffers during `build()`.
    fn resolve_extents_from_raw(
        raw: &[u8],
        mdat_bounds: &[MdatBounds],
        idat: Option<&[u8]>,
        item: &ItemExtents,
    ) -> Result<std::vec::Vec<u8>> {
        let mut data = std::vec::Vec::new();
        for ext in item.extents.iter() {
            let slice = match ext {
                ResolvedExtent::File(extent) => {
                    let (start, end) = Self::extent_byte_range_with(raw.len(), mdat_bounds, extent)?;
                    raw.get(start..end)
                        .ok_or_else(|| at!(Error::InvalidData("extent out of bounds in raw buffer")))?
                }
                ResolvedExtent::Idat(extent) => {
                    let idat_data = idat.ok_or_else(|| {
                        at!(Error::InvalidData("idat box missing for idat extent"))
                    })?;
                    Self::resolve_idat_extent_slice(Some(idat_data), extent)?
                }
            };
            data.extend_from_slice(slice);
        }
        Ok(data)
    }

    /// Resolve an item's data from the raw buffer, returning `Cow::Borrowed`
    /// for single-extent items and `Cow::Owned` for multi-extent items.
    fn resolve_item(&self, item: &ItemExtents) -> Result<Cow<'_, [u8]>> {
        self.resolve_item_with_idat(item, self.idat.as_deref())
    }

    fn resolve_item_with_idat<'a>(&'a self, item: &ItemExtents, idat: Option<&'a [u8]>) -> Result<Cow<'a, [u8]>> {
        if item.extents.len() == 1 {
            return match &item.extents[0] {
                ResolvedExtent::File(extent) => {
                    let (start, end) = self.extent_byte_range(extent)?;
                    let slice = self.raw.as_ref().get(start..end)
                        .ok_or_else(|| at!(Error::InvalidData("extent out of bounds in raw buffer")))?;
                    Ok(Cow::Borrowed(slice))
                }
                ResolvedExtent::Idat(extent) => Self::resolve_idat_extent_slice(idat, extent).map(Cow::Borrowed),
            };
        }

        let mut data = TryVec::new();
        for ext in item.extents.iter() {
            let slice = match ext {
                ResolvedExtent::File(extent) => {
                    let (start, end) = self.extent_byte_range(extent)?;
                    self.raw.as_ref().get(start..end)
                        .ok_or_else(|| at!(Error::InvalidData("extent out of bounds in raw buffer")))?
                }
                ResolvedExtent::Idat(extent) => Self::resolve_idat_extent_slice(idat, extent)?,
            };
            data.extend_from_slice(slice).map_err(|e| at!(Error::from(e)))?;
        }
        Ok(Cow::Owned(data.into_iter().collect()))
    }

    fn resolve_idat_extent_slice<'a>(idat: Option<&'a [u8]>, extent: &ExtentRange) -> Result<&'a [u8]> {
        let idat_data = idat
            .ok_or_else(|| at!(Error::InvalidData("idat box missing for idat extent")))?;
        let start = usize::try_from(extent.start()).map_err(|e| at!(Error::from(e)))?;
        match extent {
            ExtentRange::WithLength(range) => {
                let end = usize::try_from(range.end).map_err(|e| at!(Error::from(e)))?;
                idat_data.get(start..end)
                    .ok_or_else(|| at!(Error::InvalidData("idat extent out of bounds")))
            }
            ExtentRange::ToEnd(_) | ExtentRange::ToEndBounded { max_len: None, .. } => {
                idat_data.get(start..)
                    .ok_or_else(|| at!(Error::InvalidData("idat extent out of bounds")))
            }
            ExtentRange::ToEndBounded { max_len: Some(len), .. } => {
                let len = usize::try_from(*len).map_err(|e| at!(Error::from(e)))?;
                let end = start.checked_add(len).ok_or_else(|| at!(Error::InvalidData("idat extent end overflow")))?;
                idat_data.get(start..end)
                    .ok_or_else(|| at!(Error::InvalidData("idat extent out of bounds")))
            }
        }
    }

    fn find_enclosing_mdat(mdat_bounds: &[MdatBounds], offset: u64) -> Option<(u64, u64)> {
        let idx = mdat_bounds.partition_point(|m| m.offset <= offset);
        let mdat = mdat_bounds.get(idx.checked_sub(1)?)?;
        let end = mdat.offset.checked_add(mdat.length)?;
        (offset >= mdat.offset && offset < end).then_some((mdat.offset, end))
    }

    fn extent_byte_range_with(
        raw_len: usize,
        mdat_bounds: &[MdatBounds],
        extent: &ExtentRange,
    ) -> Result<(usize, usize)> {
        let file_offset = extent.start();
        let start = usize::try_from(file_offset).map_err(|e| at!(Error::from(e)))?;

        match extent {
            ExtentRange::WithLength(range) => {
                let len = range.end.checked_sub(range.start)
                    .ok_or_else(|| at!(Error::InvalidData("extent range start > end")))?;
                let end = start.checked_add(usize::try_from(len).map_err(|e| at!(Error::from(e)))?)
                    .ok_or_else(|| at!(Error::InvalidData("extent end overflow")))?;
                Ok((start, end))
            }
            ExtentRange::ToEnd(_) => {
                if let Some((_m_start, m_end)) = Self::find_enclosing_mdat(mdat_bounds, file_offset) {
                    let end = usize::try_from(m_end).map_err(|e| at!(Error::from(e)))?;
                    return Ok((start, end));
                }
                Ok((start, raw_len))
            }
            ExtentRange::ToEndBounded { source_start, offset, max_len, required_end } => {
                if let Some((_m_start, m_end)) = Self::find_enclosing_mdat(mdat_bounds, *source_start) {
                    if *offset < *source_start || *offset >= m_end || *required_end > m_end {
                        return Err(at!(Error::InvalidData("iloc item_offset extent exceeds referenced item bounds")));
                    }
                    let end = match max_len {
                        Some(req) => {
                            let clamped_end = offset.checked_add(*req)
                                .ok_or_else(|| at!(Error::InvalidData("extent end overflow")))?;
                            if clamped_end > m_end {
                                return Err(at!(Error::InvalidData("iloc item_offset extent exceeds referenced item bounds")));
                            }
                            usize::try_from(clamped_end).map_err(|e| at!(Error::from(e)))?
                        }
                        None => usize::try_from(m_end).map_err(|e| at!(Error::from(e)))?,
                    };
                    return Ok((start, end));
                }
                if *required_end > raw_len as u64 {
                    return Err(at!(Error::InvalidData("iloc item_offset extent exceeds referenced item bounds")));
                }
                let end = match max_len {
                    Some(req) => {
                        let len = usize::try_from(*req).map_err(|e| at!(Error::from(e)))?;
                        start.checked_add(len).ok_or_else(|| at!(Error::InvalidData("extent end overflow")))?
                    }
                    None => raw_len,
                };
                Ok((start, end))
            }
        }
    }

    /// Convert an ExtentRange to a (start, end) byte range within the raw buffer.
    fn extent_byte_range(&self, extent: &ExtentRange) -> Result<(usize, usize)> {
        Self::extent_byte_range_with(self.raw.len(), &self.mdat_bounds, extent)
    }

    /// Resolve idat-based extents.
    #[cfg(test)]
    fn resolve_idat_extents<'a>(idat: Option<&'a [u8]>, extents: &[ExtentRange]) -> Result<Cow<'a, [u8]>> {
        if extents.len() == 1 {
            return Self::resolve_idat_extent_slice(idat, &extents[0]).map(Cow::Borrowed);
        }

        let mut data = TryVec::new();
        for extent in extents {
            let slice = Self::resolve_idat_extent_slice(idat, extent)?;
            data.extend_from_slice(slice).map_err(|e| at!(Error::from(e)))?;
        }
        Ok(Cow::Owned(data.into_iter().collect()))
    }

    /// Get exact timing without decoding or copying frame data. This avoids
    /// rounding sub-millisecond frames to zero or saturating very long frames.
    /// Returns an error for a still image, invalid index, missing timing entry,
    /// zero timescale, or timestamp overflow in a malformed sample table.
    pub fn frame_timing(&self, index: usize) -> Result<AnimationFrameTiming> {
        let anim = self.animation_data.as_ref()
            .ok_or_else(|| at!(Error::InvalidData("not an animated AVIF")))?;
        compute_frame_timing(anim, index)
    }

    /// Resolve a single animation frame from the raw buffer.
    fn resolve_frame(&self, index: usize) -> Result<FrameRef<'_>> {
        let anim = self.animation_data.as_ref()
            .ok_or_else(|| at!(Error::InvalidData("not an animated AVIF")))?;

        if index >= anim.sample_table.sample_sizes.len() {
            return Err(at!(Error::InvalidData("frame index out of bounds")));
        }

        let duration_ms =
            calculate_frame_duration_for(&anim.sample_table, anim.media_timescale, index);
        let (offset, size) = calculate_sample_location_for(&anim.sample_table, index)?;

        let start = usize::try_from(offset).map_err(|e| at!(Error::from(e)))?;
        let end = start.checked_add(size as usize)
            .ok_or_else(|| at!(Error::InvalidData("frame end overflow")))?;

        let raw = self.raw.as_ref();
        let slice = raw.get(start..end)
            .ok_or_else(|| at!(Error::InvalidData("frame not found in raw buffer")))?;

        // Resolve alpha frame if alpha track exists and has this index
        let alpha_data = if let Some(ref alpha_st) = anim.alpha_sample_table {
            if index < alpha_st.sample_sizes.len() {
                let (a_offset, a_size) = calculate_sample_location_for(alpha_st, index)?;
                let a_start = usize::try_from(a_offset).map_err(|e| at!(Error::from(e)))?;
                let a_end = a_start.checked_add(a_size as usize)
                    .ok_or_else(|| at!(Error::InvalidData("alpha frame end overflow")))?;
                let a_slice = raw.get(a_start..a_end)
                    .ok_or_else(|| at!(Error::InvalidData("alpha frame not found in raw buffer")))?;
                Some(Cow::Borrowed(a_slice))
            } else {
                warn!("alpha track has fewer frames than color track (index {})", index);
                None
            }
        } else {
            None
        };

        Ok(FrameRef {
            data: Cow::Borrowed(slice),
            alpha_data,
            duration_ms,
        })
    }

    // ========================================
    // Public data access API (one way each)
    // ========================================

    /// Get primary item data.
    ///
    /// Returns `Cow::Borrowed` for single-extent items, `Cow::Owned` for multi-extent.
    pub fn primary_data(&self) -> Result<Cow<'_, [u8]>> {
        self.resolve_item(&self.primary)
    }

    /// Get alpha item data, if present.
    pub fn alpha_data(&self) -> Option<Result<Cow<'_, [u8]>>> {
        self.alpha.as_ref().map(|item| self.resolve_item(item))
    }

    /// True if ANY item in the container carries an alpha auxiliary-type
    /// property (`auxC` with the CICP alpha URN) — including per-tile alpha
    /// items and alpha grid items that [`Self::alpha_data`] (which resolves
    /// only an `auxl` reference to the primary item) cannot see. Grid decode
    /// paths use this to refuse files whose transparency they cannot honor.
    pub fn has_alpha_aux_items(&self) -> bool {
        self.alpha_aux_present
    }

    /// Get grid tile data by index.
    pub fn tile_data(&self, index: usize) -> Result<Cow<'_, [u8]>> {
        let item = self.tiles.get(index)
            .ok_or_else(|| at!(Error::InvalidData("tile index out of bounds")))?;
        self.resolve_item(item)
    }

    /// Get a single animation frame by index.
    pub fn frame(&self, index: usize) -> Result<FrameRef<'_>> {
        self.resolve_frame(index)
    }

    /// Iterate over all animation frames.
    pub fn frames(&self) -> FrameIterator<'_> {
        let count = self
            .animation_info()
            .map(|info| info.frame_count)
            .unwrap_or(0);
        FrameIterator { parser: self, index: 0, count }
    }

    // ========================================
    // Metadata (no data access)
    // ========================================

    /// nclx parameters of the animation color sample entry, independently of ICC.
    pub fn animation_nclx_color_info(&self) -> Option<&ColorInformation> {
        self.animation_data.as_ref()?.codec_config.nclx_color_info.as_ref()
    }

    /// Color property of the animation color sample entry. A missing track
    /// property never inherits the primary poster item's color property.
    pub fn animation_color_info(&self) -> Option<&ColorInformation> {
        self.animation_data.as_ref()?.codec_config.color_info.as_ref()
    }

    /// Whether the animation color track is premultiplied by its associated
    /// alpha track. Independent of the poster item's `prem` reference.
    pub fn animation_premultiplied_alpha(&self) -> Option<bool> {
        self.animation_data.as_ref().map(|a| a.premultiplied_alpha)
    }

    /// Whether animation frame `index` is marked as a sync frame (`stss`).
    pub fn is_animation_frame_sync(&self, index: usize) -> Option<bool> {
        let anim = self.animation_data.as_ref()?;
        if !anim.sample_table.is_sync_sample(index) {
            return Some(false);
        }
        if let Some(ref alpha_st) = anim.alpha_sample_table
            && index < alpha_st.sample_sizes.len()
            && !alpha_st.is_sync_sample(index)
        {
            return Some(false);
        }
        Some(true)
    }

    /// Coded `(width, height)` from the animation color track's `stsd`, if animated.
    pub fn animation_dimensions(&self) -> Option<(u32, u32)> {
        let cfg = &self.animation_data.as_ref()?.codec_config;
        (cfg.width > 0 && cfg.height > 0).then(|| (u32::from(cfg.width), u32::from(cfg.height)))
    }

    /// Get animation metadata (if animated).
    pub fn animation_info(&self) -> Option<AnimationInfo> {
        self.animation_data.as_ref().map(|data| AnimationInfo {
            frame_count: data.sample_table.sample_sizes.len(),
            loop_count: data.loop_count,
            hdr: data.codec_config.hdr,
            spatial: data.codec_config.spatial,
            has_alpha: data.alpha_sample_table.is_some(),
            timescale: data.media_timescale,
        })
    }

    /// Get grid configuration (if grid image).
    pub fn grid_config(&self) -> Option<&GridConfig> {
        self.grid_config.as_ref()
    }

    /// Get number of grid tiles.
    pub fn grid_tile_count(&self) -> usize {
        self.tiles.len()
    }

    /// Check if alpha channel uses premultiplied alpha.
    pub fn premultiplied_alpha(&self) -> bool {
        self.premultiplied_alpha
    }

    /// Get the primary item's dimensions from its `ispe` property, if present.
    ///
    /// This accessor reports only the dimensions explicitly declared by the
    /// container. It does not parse the AV1 bitstream or fall back to dimensions
    /// found there.
    pub fn spatial_extents(&self) -> Option<&ImageSpatialExtents> {
        self.spatial_extents.as_ref()
    }

    /// Get the AV1 codec configuration for the primary item, if present.
    ///
    /// This is parsed from the `av1C` property box in the container.
    pub fn av1_config(&self) -> Option<&AV1Config> {
        self.av1_config.as_ref()
    }

    /// Get the primary item's nclx property, independently of its ICC profile.
    /// Returns only the Nclx variant, or None if that property is absent.
    pub fn nclx_color_info(&self) -> Option<&ColorInformation> {
        self.nclx_color_info.as_ref()
    }

    /// Preferred color property: ICC when both ICC and nclx are present.
    pub fn color_info(&self) -> Option<&ColorInformation> {
        self.color_info.as_ref()
    }

    /// Get rotation for the primary item, if present.
    pub fn rotation(&self) -> Option<&ImageRotation> {
        self.rotation.as_ref()
    }

    /// Get mirror for the primary item, if present.
    pub fn mirror(&self) -> Option<&ImageMirror> {
        self.mirror.as_ref()
    }

    /// Get clean aperture (crop) for the primary item, if present.
    pub fn clean_aperture(&self) -> Option<&CleanAperture> {
        self.clean_aperture.as_ref()
    }

    /// Get pixel aspect ratio for the primary item, if present.
    pub fn pixel_aspect_ratio(&self) -> Option<&PixelAspectRatio> {
        self.pixel_aspect_ratio.as_ref()
    }

    /// Get content light level info for the primary item, if present.
    pub fn content_light_level(&self) -> Option<&ContentLightLevel> {
        self.content_light_level.as_ref()
    }

    /// Get mastering display colour volume for the primary item, if present.
    pub fn mastering_display(&self) -> Option<&MasteringDisplayColourVolume> {
        self.mastering_display.as_ref()
    }

    /// Get content colour volume for the primary item, if present.
    pub fn content_colour_volume(&self) -> Option<&ContentColourVolume> {
        self.content_colour_volume.as_ref()
    }

    /// Get ambient viewing environment for the primary item, if present.
    pub fn ambient_viewing(&self) -> Option<&AmbientViewingEnvironment> {
        self.ambient_viewing.as_ref()
    }

    /// Get operating point selector for the primary item, if present.
    pub fn operating_point(&self) -> Option<&OperatingPointSelector> {
        self.operating_point.as_ref()
    }

    /// Get layer selector for the primary item, if present.
    pub fn layer_selector(&self) -> Option<&LayerSelector> {
        self.layer_selector.as_ref()
    }

    /// Get AV1 layered image indexing for the primary item, if present.
    pub fn layered_image_indexing(&self) -> Option<&AV1LayeredImageIndexing> {
        self.layered_image_indexing.as_ref()
    }

    /// Operating point selector (`a1op`) for grid tile `index`, if present.
    pub fn tile_operating_point(&self, index: usize) -> Option<&OperatingPointSelector> {
        self.tile_layerings.get(index)?.operating_point.as_ref()
    }

    /// Layer selector (`lsel`) for grid tile `index`, if present.
    pub fn tile_layer_selector(&self, index: usize) -> Option<&LayerSelector> {
        self.tile_layerings.get(index)?.layer_selector.as_ref()
    }

    /// AV1 layered image indexing (`a1lx`) for grid tile `index`, if present.
    pub fn tile_layered_image_indexing(&self, index: usize) -> Option<&AV1LayeredImageIndexing> {
        self.tile_layerings
            .get(index)?
            .layered_image_indexing
            .as_ref()
    }

    /// Earlier `iden` spatial transform steps preceding [`Self::clean_aperture`] /
    /// [`Self::rotation`] / [`Self::mirror`].
    pub fn pre_transforms(&self) -> &[ItemTransform] {
        &self.pre_transforms
    }

    /// `true` when the primary item is (or unwraps to) an `iovl` overlay item.
    pub fn is_overlay(&self) -> bool {
        self.overlay_config.is_some()
    }

    /// Parsed `iovl` overlay configuration, if primary is an `iovl` derived item.
    pub fn overlay_config(&self) -> Option<&ImageOverlay> {
        self.overlay_config.as_ref()
    }

    /// Number of composited input layers in the `iovl` overlay (`0` if not an overlay).
    pub fn overlay_layer_count(&self) -> usize {
        self.overlay_layers.len()
    }

    /// Borrowed handle to `iovl` layer `index` in compositing order.
    pub fn overlay_layer(&self, index: usize) -> Option<OverlayLayerRef<'_, 'data>> {
        self.overlay_layers.get(index).map(|layer| OverlayLayerRef {
            parser: self,
            layer,
        })
    }

    /// Get EXIF metadata for the primary item, if present.
    ///
    /// Returns raw EXIF data (TIFF header onwards), with the 4-byte AVIF offset prefix stripped.
    pub fn exif(&self) -> Option<Result<Cow<'_, [u8]>>> {
        self.exif_item.as_ref().map(|item| Self::strip_exif(self.resolve_item(item)?))
    }

    fn exif_payload_start(raw: &[u8]) -> Result<usize> {
        let prefix = raw
            .get(..4)
            .ok_or_else(|| at!(Error::InvalidData("EXIF item too short")))?;
        let offset = usize::try_from(u32::from_be_bytes(prefix.try_into().unwrap()))
            .map_err(|e| at!(Error::from(e)))?;
        4usize
            .checked_add(offset)
            .filter(|&n| n < raw.len())
            .ok_or_else(|| at!(Error::InvalidData("EXIF offset exceeds item size")))
    }

    fn strip_exif(raw: Cow<'_, [u8]>) -> Result<Cow<'_, [u8]>> {
        let start = Self::exif_payload_start(&raw)?;
        match raw {
            Cow::Borrowed(slice) => Ok(Cow::Borrowed(&slice[start..])),
            Cow::Owned(data) => {
                let payload = &data[start..];
                let mut exact = std::vec::Vec::new();
                exact
                    .try_reserve_exact(payload.len())
                    .map_err(|_| at!(Error::OutOfMemory))?;
                exact.extend_from_slice(payload);
                Ok(Cow::Owned(exact))
            }
        }
    }

    /// EXIF belonging to the color track, independently of the poster.
    /// Returns TIFF bytes after the AVIF offset prefix and any padding.
    pub fn animation_exif(&self) -> Option<Result<Cow<'_, [u8]>>> {
        let sidecars = &self.animation_data.as_ref()?.sidecars;
        sidecars.exif.as_ref().map(|item| Self::strip_exif(
            self.resolve_item_with_idat(item, sidecars.idat.as_deref())?
        ))
    }

    /// XMP belonging to the color track, independently of the poster.
    pub fn animation_xmp(&self) -> Option<Result<Cow<'_, [u8]>>> {
        let sidecars = &self.animation_data.as_ref()?.sidecars;
        sidecars.xmp.as_ref().map(|item|
            self.resolve_item_with_idat(item, sidecars.idat.as_deref()))
    }

    /// Get XMP metadata for the primary item, if present.
    ///
    /// Returns raw XMP/XML data.
    pub fn xmp(&self) -> Option<Result<Cow<'_, [u8]>>> {
        self.xmp_item.as_ref().map(|item| self.resolve_item(item))
    }

    /// Gain map metadata, if a `tmap` derived image item is present.
    ///
    /// Describes how to apply a gain map to reconstruct an HDR rendition
    /// from the SDR base image. See ISO 21496-1.
    pub fn gain_map_metadata(&self) -> Option<&GainMapMetadata> {
        self.gain_map_metadata.as_ref()
    }

    /// Gain map image data (AV1-encoded), if present.
    pub fn gain_map_data(&self) -> Option<Result<Cow<'_, [u8]>>> {
        self.gain_map.as_ref().map(|item| self.resolve_item(item))
    }

    /// Color information for the alternate (typically HDR) rendition.
    ///
    /// This comes from the `tmap` item's `colr` property and describes
    /// the colour space of the tone-mapped output.
    pub fn gain_map_color_info(&self) -> Option<&ColorInformation> {
        self.gain_map_color_info.as_ref()
    }

    /// Get the full gain map bundle, if a `tmap` derived image item is present.
    ///
    /// Returns [`AvifGainMap`] containing metadata, raw AV1 gain map data,
    /// and alternate rendition color info. Returns `None` if no gain map
    /// is present, or `Some(Err(..))` if the gain map data cannot be resolved.
    pub fn gain_map(&self) -> Option<Result<AvifGainMap>> {
        let metadata = self.gain_map_metadata.as_ref()?.clone();
        let data_extents = self.gain_map.as_ref()?;
        let alt_color_info = self.gain_map_color_info.clone();

        Some(self.resolve_item(data_extents).map(|data| AvifGainMap {
            metadata,
            gain_map_data: data.into_owned(),
            alt_color_info,
        }))
    }

    /// Check if a depth auxiliary image is present.
    ///
    /// Returns `true` if the AVIF container has an `auxl`-linked item with
    /// a depth auxiliary type URN.
    pub fn has_depth_map(&self) -> bool {
        self.depth_item.is_some()
    }

    /// Get the raw AV1 bitstream of the depth auxiliary image, if present.
    pub fn depth_map_data(&self) -> Option<Result<Cow<'_, [u8]>>> {
        self.depth_item.as_ref().map(|item| self.resolve_item(item))
    }

    /// Get the full depth map bundle, if a depth auxiliary image is present.
    ///
    /// Returns [`AvifDepthMap`] containing the raw AV1 depth image data,
    /// dimensions, codec config, and color info. Returns `None` if no depth
    /// auxiliary is present, or `Some(Err(..))` if the data cannot be resolved.
    ///
    /// # Example
    ///
    /// ```no_run
    /// let bytes = std::fs::read("portrait.avif").unwrap();
    /// let parser = zenavif_parse::AvifParser::from_bytes(&bytes).unwrap();
    /// if let Some(Ok(dm)) = parser.depth_map() {
    ///     println!("Depth: {}x{}, {} bytes", dm.width, dm.height, dm.data.len());
    /// }
    /// ```
    pub fn depth_map(&self) -> Option<Result<AvifDepthMap>> {
        let data_extents = self.depth_item.as_ref()?;
        let av1_config = self.depth_av1_config.clone();
        let color_info = self.depth_color_info.clone();
        let width = self.depth_width;
        let height = self.depth_height;

        Some(self.resolve_item(data_extents).map(|data| AvifDepthMap {
            data: data.into_owned(),
            width,
            height,
            av1_config,
            color_info,
        }))
    }

    /// Get the major brand from the `ftyp` box (e.g., `*b"avif"` or `*b"avis"`).
    pub fn major_brand(&self) -> &[u8; 4] {
        &self.major_brand
    }

    /// Get the compatible brands from the `ftyp` box.
    pub fn compatible_brands(&self) -> &[[u8; 4]] {
        &self.compatible_brands
    }

    /// Parse AV1 metadata from the primary item.
    pub fn primary_metadata(&self) -> Result<AV1Metadata> {
        let data = self.primary_data()?;
        AV1Metadata::parse_av1_bitstream(&data)
    }

    /// Parse AV1 metadata from the alpha item, if present.
    pub fn alpha_metadata(&self) -> Option<Result<AV1Metadata>> {
        self.alpha.as_ref().map(|item| {
            let data = self.resolve_item(item)?;
            AV1Metadata::parse_av1_bitstream(&data)
        })
    }

    // ========================================
    // Conversion
    // ========================================

    /// Convert to [`AvifData`] (eagerly loads all frames and tiles).
    ///
    /// Provided for migration from the eager API. Prefer using `AvifParser`
    /// methods directly.
    #[cfg(feature = "eager")]
    #[deprecated(since = "1.5.0", note = "Use AvifParser methods directly instead of converting to AvifData")]
    #[allow(deprecated)]
    pub fn to_avif_data(&self) -> Result<AvifData> {
        let primary_data = self.primary_data()?;
        let mut primary_item = TryVec::new();
        primary_item.extend_from_slice(&primary_data).map_err(|e| at!(Error::from(e)))?;

        let alpha_item = match self.alpha_data() {
            Some(Ok(data)) => {
                let mut v = TryVec::new();
                v.extend_from_slice(&data).map_err(|e| at!(Error::from(e)))?;
                Some(v)
            }
            Some(Err(e)) => return Err(e),
            None => None,
        };

        let mut grid_tiles = TryVec::new();
        for i in 0..self.grid_tile_count() {
            let data = self.tile_data(i)?;
            let mut v = TryVec::new();
            v.extend_from_slice(&data).map_err(|e| at!(Error::from(e)))?;
            grid_tiles.push(v).map_err(|e| at!(Error::from(e)))?;
        }

        let animation = if let Some(info) = self.animation_info() {
            let mut frames = TryVec::new();
            for i in 0..info.frame_count {
                let frame_ref = self.frame(i)?;
                let mut data = TryVec::new();
                data.extend_from_slice(&frame_ref.data).map_err(|e| at!(Error::from(e)))?;
                frames.push(AnimationFrame { data, duration_ms: frame_ref.duration_ms }).map_err(|e| at!(Error::from(e)))?;
            }
            Some(AnimationConfig {
                exif: self.animation_exif().transpose()?.map(Cow::into_owned),
                xmp: self.animation_xmp().transpose()?.map(Cow::into_owned),
                loop_count: info.loop_count,
                hdr: info.hdr,
                spatial: info.spatial,
                frames,
            })
        } else {
            None
        };

        Ok(AvifData {
            primary_item,
            alpha_item,
            premultiplied_alpha: self.premultiplied_alpha,
            grid_config: self.grid_config.clone(),
            grid_tiles,
            animation,
            av1_config: self.av1_config.clone(),
            color_info: self.color_info.clone(),
            nclx_color_info: self.nclx_color_info.clone(),
            rotation: self.rotation,
            mirror: self.mirror,
            clean_aperture: self.clean_aperture,
            pixel_aspect_ratio: self.pixel_aspect_ratio,
            content_light_level: self.content_light_level,
            mastering_display: self.mastering_display,
            content_colour_volume: self.content_colour_volume,
            ambient_viewing: self.ambient_viewing,
            operating_point: self.operating_point,
            layer_selector: self.layer_selector,
            layered_image_indexing: self.layered_image_indexing,
            exif: self.exif().and_then(|r| r.ok()).map(|c| {
                let mut v = TryVec::new();
                let _ = v.extend_from_slice(&c);
                v
            }),
            xmp: self.xmp().and_then(|r| r.ok()).map(|c| {
                let mut v = TryVec::new();
                let _ = v.extend_from_slice(&c);
                v
            }),
            gain_map_metadata: self.gain_map_metadata.clone(),
            gain_map_item: self.gain_map_data().and_then(|r| r.ok()).map(|c| {
                let mut v = TryVec::new();
                let _ = v.extend_from_slice(&c);
                v
            }),
            gain_map_color_info: self.gain_map_color_info.clone(),
            depth_item: self.depth_map_data().and_then(|r| r.ok()).map(|c| {
                let mut v = TryVec::new();
                let _ = v.extend_from_slice(&c);
                v
            }),
            depth_width: self.depth_width,
            depth_height: self.depth_height,
            depth_av1_config: self.depth_av1_config.clone(),
            depth_color_info: self.depth_color_info.clone(),
            major_brand: self.major_brand,
            compatible_brands: self.compatible_brands.clone(),
        })
    }
}

/// Iterator over animation frames.
///
/// Created by [`AvifParser::frames()`]. Yields [`FrameRef`] on demand.
pub struct FrameIterator<'a> {
    parser: &'a AvifParser<'a>,
    index: usize,
    count: usize,
}

impl<'a> Iterator for FrameIterator<'a> {
    type Item = Result<FrameRef<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.count {
            return None;
        }
        let result = self.parser.frame(self.index);
        self.index += 1;
        Some(result)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.count.saturating_sub(self.index);
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for FrameIterator<'_> {
    fn len(&self) -> usize {
        self.count.saturating_sub(self.index)
    }
}

// ============================================================================
// Box reader & media data types
// ============================================================================

/// A Media Data Box
/// See ISO 14496-12:2015 § 8.1.1
#[cfg(feature = "eager")]
struct MediaDataBox {
    /// Offset of `data` from the beginning of the file. See `ConstructionMethod::File`
    offset: u64,
    data: TryVec<u8>,
}

#[cfg(feature = "eager")]
impl MediaDataBox {
    /// Check whether the beginning of `extent` is within the bounds of the `MediaDataBox`.
    /// We assume extents to not cross box boundaries. If so, this will cause an error
    /// in `read_extent`.
    fn contains_extent(&self, extent: &ExtentRange) -> bool {
        if self.offset <= extent.start() {
            let start_offset = extent.start() - self.offset;
            let anchor_ok = match extent {
                ExtentRange::ToEndBounded { source_start, .. } => {
                    self.offset <= *source_start
                        && (*source_start - self.offset) < self.data.len().to_u64()
                }
                _ => true,
            };
            anchor_ok && start_offset < self.data.len().to_u64()
        } else {
            false
        }
    }

    /// Slice the range specified by `extent` from `MediaDataBox` or return an error if the range
    /// is not fully contained within `MediaDataBox`.
    fn extent_slice(&self, extent: &ExtentRange) -> Result<&[u8]> {
        let start_offset = extent
            .start()
            .checked_sub(self.offset)
            .ok_or_else(|| at!(Error::InvalidData("mdat does not contain extent")))?;
        let slice = match extent {
            ExtentRange::WithLength(range) => {
                let range_len = range
                    .end
                    .checked_sub(range.start)
                    .ok_or_else(|| at!(Error::InvalidData("range start > end")))?;
                let end = start_offset
                    .checked_add(range_len)
                    .ok_or_else(|| at!(Error::InvalidData("extent end overflow")))?;
                self.data.get(start_offset.try_into().map_err(|e| at!(Error::from(e)))?..end.try_into().map_err(|e| at!(Error::from(e)))?)
            },
            ExtentRange::ToEnd(_) => self.data.get(start_offset.try_into().map_err(|e| at!(Error::from(e)))?..),
            ExtentRange::ToEndBounded { max_len: None, required_end, .. } => {
                let m_end = self.offset.saturating_add(self.data.len().to_u64());
                if *required_end > m_end {
                    None
                } else {
                    self.data.get(start_offset.try_into().map_err(|e| at!(Error::from(e)))?..)
                }
            }
            ExtentRange::ToEndBounded { max_len: Some(len), required_end, .. } => {
                let m_end = self.offset.saturating_add(self.data.len().to_u64());
                if *required_end > m_end {
                    None
                } else {
                    let end = start_offset
                        .checked_add(*len)
                        .ok_or_else(|| at!(Error::InvalidData("extent end overflow")))?;
                    self.data.get(start_offset.try_into().map_err(|e| at!(Error::from(e)))?..end.try_into().map_err(|e| at!(Error::from(e)))?)
                }
            }
        };
        slice.ok_or_else(|| at!(Error::InvalidData("extent crosses box boundary")))
    }
}

/// See ISO 14496-12:2015 § 4.2
trait BoxRead: Read + Offset {}
impl<T: Read + Offset> BoxRead for T {}

// The reader's object lifetime is independent of each nested box borrow.
struct BMFFBox<'a, 'r> {
    head: RawBoxHeader,
    content: Take<&'a mut (dyn BoxRead + 'r)>,
}

impl BMFFBox<'_, '_> {
    fn read_into_try_vec(&mut self) -> std::io::Result<TryVec<u8>> {
        const MAX_PREALLOC: u64 = 256 * 1024 * 1024;
        self.read_into_try_vec_with_prealloc(MAX_PREALLOC)
    }

    fn read_into_try_vec_with_prealloc(&mut self, prealloc_cap: u64) -> std::io::Result<TryVec<u8>> {
        self.read_into_vec_with_prealloc(prealloc_cap).map(Into::into)
    }

    fn read_into_vec_with_prealloc(&mut self, prealloc_cap: u64) -> std::io::Result<std::vec::Vec<u8>> {
        let limit = self.content.limit();
        // For size=0 boxes, size is set to u64::MAX, but after subtracting offset
        // (8 or 16 bytes), the limit will be slightly less. Check for values very
        // close to u64::MAX to detect these cases.
        if limit >= u64::MAX - RawBoxHeader::MIN_LARGE_SIZE {
            let mut vec = std::vec::Vec::new();
            self.content.read_to_end(&mut vec)?;
            return Ok(vec);
        }

        let target_prealloc = usize::try_from(limit.min(prealloc_cap))
            .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
        let mut vec = std::vec::Vec::new();
        vec.try_reserve_exact(target_prealloc)
            .map_err(|_| std::io::ErrorKind::OutOfMemory)?;

        // When `limit <= prealloc_cap`, fill the exact-reserved buffer directly without
        // `read_to_end` doubling past `limit` (important when `limit > 256 MiB`).
        if limit <= prealloc_cap {
            let mut tmp = [0u8; 64 * 1024];
            loop {
                let n = match self.content.read(&mut tmp) {
                    Ok(n) => n,
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                if n == 0 {
                    break;
                }
                let needed = vec
                    .len()
                    .checked_add(n)
                    .ok_or(std::io::ErrorKind::OutOfMemory)?;
                if needed > vec.capacity() {
                    vec.try_reserve_exact(needed - vec.len())
                        .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
                }
                vec.extend_from_slice(&tmp[..n]);
            }
            return Ok(vec);
        }

        // Untracked large-claim fallback (`limit > prealloc_cap`): read without pre-allocating
        // `limit`, growing by bounded steps up to what the stream actually contains.
        self.content.read_to_end(&mut vec)?;
        Ok(vec)
    }
}

#[test]
fn box_read_to_end() {
    let mut bytes = b"1234567890".as_slice();
    let tmp = &mut OffsetReader::new(&mut bytes);
    let mut src = BMFFBox {
        head: RawBoxHeader { name: BoxType::FileTypeBox, size: 5, offset: 0, uuid: None },
        content: <_ as Read>::take(tmp as &mut dyn BoxRead, 5),
    };
    let buf = src.read_into_try_vec().unwrap();
    assert_eq!(buf.len(), 5);
    assert_eq!(buf, b"12345".as_ref());
}

#[test]
fn box_read_to_end_large_claim() {
    // A box claiming huge size but backed by only 10 bytes should still succeed —
    // read_to_end returns what's actually available, pre-allocation is capped.
    let mut bytes = b"1234567890".as_slice();
    let tmp = &mut OffsetReader::new(&mut bytes);
    let mut src = BMFFBox {
        head: RawBoxHeader { name: BoxType::FileTypeBox, size: 5, offset: 0, uuid: None },
        content: <_ as Read>::take(tmp as &mut dyn BoxRead, u64::MAX / 2),
    };
    let buf = src.read_into_try_vec().unwrap();
    assert_eq!(buf.len(), 10);
}

struct BoxIter<'a, 'r> {
    src: &'a mut (dyn BoxRead + 'r),
    /// Upper bound on bytes remaining in the source.
    ///
    /// Used to clamp claimed box sizes so that a malformed header
    /// (e.g. claiming 4 GB when only 26 bytes remain) does not cause
    /// multi-gigabyte allocations based on [`BMFFBox::bytes_left`].
    max_remaining: u64,
}

impl<'r> BoxIter<'_, 'r> {
    /// Create a BoxIter without a known data bound (used by streaming readers).
    #[cfg(feature = "eager")]
    fn new<'a>(src: &'a mut (dyn BoxRead + 'r)) -> BoxIter<'a, 'r> {
        BoxIter { src, max_remaining: u64::MAX }
    }

    fn with_max_remaining<'a>(src: &'a mut (dyn BoxRead + 'r), max_remaining: u64) -> BoxIter<'a, 'r> {
        BoxIter { src, max_remaining }
    }

    fn next_box(&mut self) -> Result<Option<BMFFBox<'_, 'r>>> {
        let r = read_box_header(&mut self.src);
        match r {
            Ok(h) => {
                let claimed = h.size - h.offset;
                // Clamp the Take limit so that allocations based on
                // bytes_left() cannot exceed the actual data available.
                // The header bytes were already consumed from the
                // source, so the budget available for CONTENT is
                // max_remaining minus the header — without this the
                // clamp overshoots by the header size and a size=0
                // (extends-to-EOF) box reports more bytes_left() than
                // the reader can deliver.
                let available = self.max_remaining.saturating_sub(h.offset);
                let clamped = claimed.min(available);
                // Decrease our remaining budget by the clamped content
                // size plus the header bytes already consumed.
                self.max_remaining = self.max_remaining.saturating_sub(clamped.saturating_add(h.offset));
                Ok(Some(BMFFBox {
                    head: h,
                    content: self.src.take(clamped),
                }))
            }
            Err(e) if matches!(e.error(), Error::UnexpectedEOF) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl Read for BMFFBox<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.content.read(buf)
    }
}

impl Offset for BMFFBox<'_, '_> {
    fn offset(&self) -> u64 {
        self.content.get_ref().offset()
    }
}

impl BMFFBox<'_, '_> {
    fn bytes_left(&self) -> u64 {
        self.content.limit()
    }

    const fn get_header(&self) -> &RawBoxHeader {
        &self.head
    }

    fn box_iter(&mut self) -> BoxIter<'_, '_> {
        let remaining = self.bytes_left();
        BoxIter::with_max_remaining(self, remaining)
    }
}

impl Drop for BMFFBox<'_, '_> {
    fn drop(&mut self) {
        if self.content.limit() > 0 {
            let name: FourCC = From::from(self.head.name);
            debug!("Dropping {} bytes in '{}'", self.content.limit(), name);
        }
    }
}

/// Read and parse a box header.
///
/// Call this first to determine the type of a particular mp4 box
/// and its length. Used internally for dispatching to specific
/// parsers for the internal content, or to get the length to
/// skip unknown or uninteresting boxes.
///
/// See ISO 14496-12:2015 § 4.2
fn read_box_header<T: ReadBytesExt>(src: &mut T) -> Result<RawBoxHeader> {
    let size32 = be_u32(src)?;
    let name = BoxType::from(be_u32(src)?);
    let size = match size32 {
        // valid only for top-level box and indicates it's the last box in the file.  usually mdat.
        0 => {
            // Size=0 means box extends to EOF (ISOBMFF spec allows this for last box)
            u64::MAX
        },
        1 => {
            let size64 = be_u64(src)?;
            if size64 < RawBoxHeader::MIN_LARGE_SIZE {
                return Err(at!(Error::InvalidData("malformed wide size")));
            }
            size64
        },
        _ => {
            if u64::from(size32) < RawBoxHeader::MIN_SIZE {
                return Err(at!(Error::InvalidData("malformed size")));
            }
            u64::from(size32)
        },
    };
    let mut offset = match size32 {
        1 => RawBoxHeader::MIN_LARGE_SIZE,
        _ => RawBoxHeader::MIN_SIZE,
    };
    let uuid = if name == BoxType::UuidBox {
        if size >= offset + 16 {
            let mut buffer = [0u8; 16];
            let count = src.read(&mut buffer).map_err(|e| at!(Error::from(e)))?;
            offset += count.to_u64();
            if count == 16 {
                Some(buffer)
            } else {
                debug!("malformed uuid (short read), skipping");
                None
            }
        } else {
            debug!("malformed uuid, skipping");
            None
        }
    } else {
        None
    };
    if offset > size {
        return Err(at!(Error::InvalidData("box header offset exceeds size")));
    }
    Ok(RawBoxHeader { name, size, offset, uuid })
}

/// Parse the extra header fields for a full box.
fn read_fullbox_extra<T: ReadBytesExt>(src: &mut T) -> Result<(u8, u32)> {
    let version = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let flags_a = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let flags_b = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let flags_c = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    Ok((
        version,
        u32::from(flags_a) << 16 | u32::from(flags_b) << 8 | u32::from(flags_c),
    ))
}

// Parse the extra fields for a full box whose flag fields must be zero.
fn read_fullbox_version_no_flags<T: ReadBytesExt>(src: &mut T, options: &ParseOptions) -> Result<u8> {
    let (version, flags) = read_fullbox_extra(src)?;

    if flags != 0 && !options.lenient {
        return Err(at!(Error::Unsupported("expected flags to be 0")));
    }

    Ok(version)
}

/// Skip over the entire contents of a box.
fn skip_box_content(src: &mut BMFFBox<'_, '_>) -> Result<()> {
    // Skip the contents of unknown chunks.
    let to_skip = {
        let header = src.get_header();
        debug!("{header:?} (skipped)");
        if header.size == u64::MAX {
            // ISOBMFF size==0: the box extends to end-of-file (stored
            // as the u64::MAX sentinel; valid for the last top-level
            // box, usually `mdat`). `BoxIter::next_box` clamps the
            // reader to the bytes actually available (the OOM guard),
            // so the sentinel-derived length must not be compared
            // against `bytes_left()` — the remaining bytes ARE the
            // content. Real-world hit: libavif's Apple-style HDR
            // gain-map vectors all carry a size=0 `mdat`
            // (imazen/zenavif#16).
            src.bytes_left()
        } else {
            header
                .size
                .checked_sub(header.offset)
                .ok_or_else(|| at!(Error::InvalidData("header offset > size")))?
        }
    };
    if to_skip != src.bytes_left() {
        return Err(at!(Error::InvalidData("box content size mismatch")));
    }
    skip(src, to_skip)
}

/// Skip over the remain data of a box.
fn skip_box_remain(src: &mut BMFFBox<'_, '_>) -> Result<()> {
    let remain = {
        let header = src.get_header();
        let len = src.bytes_left();
        debug!("remain {len} (skipped) in {header:?}");
        len
    };
    skip(src, remain)
}

struct ResourceTracker<'a> {
    config: &'a DecodeConfig,
    current_memory: u64,
    peak_memory: u64,
}

impl<'a> ResourceTracker<'a> {
    fn new(config: &'a DecodeConfig) -> Self {
        Self {
            config,
            current_memory: 0,
            peak_memory: 0,
        }
    }

    fn reserve(&mut self, bytes: u64) -> Result<()> {
        self.current_memory = self.current_memory.saturating_add(bytes);
        self.peak_memory = self.peak_memory.max(self.current_memory);

        if let Some(limit) = self.config.peak_memory_limit
            && self.peak_memory > limit {
                return Err(at!(Error::ResourceLimitExceeded("peak memory limit exceeded")));
            }

        Ok(())
    }

    fn release(&mut self, bytes: u64) {
        self.current_memory = self.current_memory.saturating_sub(bytes);
    }

    fn validate_total_megapixels(&self, width: u32, height: u32) -> Result<()> {
        if let Some(limit) = self.config.total_megapixels_limit {
            let megapixels = (width as u64)
                .checked_mul(height as u64)
                .ok_or_else(|| at!(Error::InvalidData("dimension overflow")))?
                / 1_000_000;

            if megapixels > limit as u64 {
                return Err(at!(Error::ResourceLimitExceeded("total megapixels limit exceeded")));
            }
        }

        Ok(())
    }

    fn validate_animation_frames(&self, count: u32) -> Result<()> {
        if let Some(limit) = self.config.max_animation_frames
            && count > limit {
                return Err(at!(Error::ResourceLimitExceeded("animation frame count limit exceeded")));
            }

        Ok(())
    }

    fn validate_grid_tiles(&self, count: u32) -> Result<()> {
        if let Some(limit) = self.config.max_grid_tiles
            && count > limit {
                return Err(at!(Error::ResourceLimitExceeded("grid tile count limit exceeded")));
            }

        Ok(())
    }
}

/// Read the contents of an AVIF file with resource limits and cancellation support
///
/// This is the primary parsing function with full control over resource limits
/// and cooperative cancellation via the [`Stop`] trait.
///
/// # Arguments
///
/// * `f` - Reader for the AVIF file
/// * `config` - Resource limits and parsing options
/// * `stop` - Cancellation token (use [`Unstoppable`] if not needed)
#[cfg(feature = "eager")]
#[deprecated(since = "1.5.0", note = "Use `AvifParser::from_reader_with_config()` instead")]
#[allow(deprecated)]
pub fn read_avif_with_config<T: Read + ?Sized>(
    f: &mut T,
    config: &DecodeConfig,
    stop: &dyn Stop,
) -> Result<AvifData> {
    let mut f = f;
    read_avif_with_config_dyn(&mut f, config, stop)
}

#[cfg(feature = "eager")]
#[allow(deprecated)]
#[inline(never)]
fn read_avif_with_config_dyn(
    f: &mut dyn Read,
    config: &DecodeConfig,
    stop: &dyn Stop,
) -> Result<AvifData> {
    let mut tracker = ResourceTracker::new(config);
    let mut f = OffsetReader::new(f);

    let mut iter = BoxIter::new(&mut f);

    // 'ftyp' box must occur first; see ISO 14496-12:2015 § 4.3.1
    let (major_brand, compatible_brands) = if let Some(mut b) = iter.next_box()? {
        if b.head.name == BoxType::FileTypeBox {
            let ftyp = read_ftyp(&mut b)?;
            // Accept both 'avif' (single-frame) and 'avis' (animated) brands
            if ftyp.major_brand != b"avif" && ftyp.major_brand != b"avis" {
                warn!("major_brand: {}", ftyp.major_brand);
                return Err(at!(Error::InvalidData("ftyp must be 'avif' or 'avis'")));
            }
            let major = ftyp.major_brand.value;
            let compat = ftyp.compatible_brands.iter().map(|b| b.value).collect();
            (major, compat)
        } else {
            return Err(at!(Error::InvalidData("'ftyp' box must occur first")));
        }
    } else {
        return Err(at!(Error::InvalidData("'ftyp' box must occur first")));
    };

    let mut meta = None;
    let mut mdats = TryVec::new();
    let mut animation_data: Option<ParsedAnimationData> = None;

    let parse_opts = ParseOptions { lenient: config.lenient };

    while let Some(mut b) = iter.next_box()? {
        stop.check().map_err(|e| at!(Error::from(e)))?;

        match b.head.name {
            BoxType::MetadataBox => {
                if meta.is_some() {
                    return Err(at!(Error::InvalidData("There should be zero or one meta boxes per ISO 14496-12:2015 § 8.11.1.1")));
                }
                meta = Some(read_avif_meta(&mut b, &parse_opts)?);
            },
            BoxType::MovieBox => {
                let tracks = read_moov(&mut b, stop, &parse_opts, Some(&mut tracker))?;
                let total_track_idat: u64 = tracks
                    .iter()
                    .filter_map(|t| t.sidecars.idat.as_ref())
                    .map(|v| v.len() as u64)
                    .sum();
                if !tracks.is_empty() {
                    let anim = associate_tracks(tracks)?;
                    let retained_idat = anim
                        .sidecars
                        .idat
                        .as_ref()
                        .map_or(0u64, |v| v.len() as u64);
                    tracker.release(total_track_idat.saturating_sub(retained_idat));
                    animation_data = Some(anim);
                } else {
                    tracker.release(total_track_idat);
                }
            },
            BoxType::MediaDataBox => {
                if b.bytes_left() > 0 {
                    let offset = b.offset();
                    let size = b.bytes_left();
                    tracker.reserve(size)?;
                    let data = b.read_into_try_vec().map_err(|e| at!(Error::from(e)))?;
                    let actual = data.len() as u64;
                    if actual < size {
                        tracker.release(size - actual);
                    }
                    mdats.push(MediaDataBox { offset, data }).map_err(|e| at!(Error::from(e)))?;
                }
            },
            _ => skip_box_content(&mut b)?,
        }

        check_parser_state(&b.head, &b.content)?;
    }

    ensure_mdats_sorted(&mut mdats);

    // meta is required for still images; pure sequences can have only moov+mdat
    if meta.is_none() && animation_data.is_none() {
        return Err(at!(Error::InvalidData("missing meta")));
    }
    let Some(meta) = meta else {
        // There is no primary item, but the track still owns frames and metadata.
        let mut context = AvifData {
            major_brand,
            compatible_brands,
            ..Default::default()
        };
        if let Some(anim) = animation_data {
            context.premultiplied_alpha = anim.premultiplied_alpha;
            context.av1_config = anim.color_codec_config.av1_config.clone();
            context.color_info = anim.color_codec_config.color_info.clone();
            context.nclx_color_info = anim.color_codec_config.nclx_color_info.clone();
            context.rotation = anim.color_codec_config.spatial.rotation;
            context.mirror = anim.color_codec_config.spatial.mirror;
            context.clean_aperture = anim.color_codec_config.spatial.clean_aperture;
            context.pixel_aspect_ratio = anim.color_codec_config.spatial.pixel_aspect_ratio;
            context.content_light_level = anim.color_codec_config.hdr.content_light_level;
            context.mastering_display = anim.color_codec_config.hdr.mastering_display;
            context.content_colour_volume = anim.color_codec_config.hdr.content_colour_volume;
            context.ambient_viewing = anim.color_codec_config.hdr.ambient_viewing;
            extract_animation(anim, &mut mdats, &mut tracker, &mut context)?;
        }
        return Ok(context);
    };

    let mut mdat_pairs = TryVec::with_capacity(mdats.len()).map_err(|e| at!(Error::from(e)))?;
    for m in &mdats {
        if let Some(end) = m.offset.checked_add(m.data.len().to_u64()) {
            mdat_pairs
                .push((m.offset, end))
                .map_err(|e| at!(Error::from(e)))?;
        }
    }
    mdat_pairs.sort_unstable();
    let idat_len = meta.idat.as_ref().map(|d| d.len() as u64);
    let extracted = extract_meta_items_with_bounds(
        &meta,
        &tracker,
        ExtentBounds {
            mdat_ranges: Some(&mdat_pairs),
            idat_len,
        },
    )?;

    let mut context = AvifData {
        premultiplied_alpha: extracted.premultiplied_alpha,
        av1_config: extracted.av1_config,
        color_info: extracted.color_info,
        nclx_color_info: extracted.nclx_color_info,
        rotation: extracted.rotation,
        mirror: extracted.mirror,
        clean_aperture: extracted.clean_aperture,
        pixel_aspect_ratio: extracted.pixel_aspect_ratio,
        content_light_level: extracted.content_light_level,
        mastering_display: extracted.mastering_display,
        content_colour_volume: extracted.content_colour_volume,
        ambient_viewing: extracted.ambient_viewing,
        operating_point: extracted.operating_point,
        layer_selector: extracted.layer_selector,
        layered_image_indexing: extracted.layered_image_indexing,
        major_brand,
        compatible_brands,
        ..Default::default()
    };

    let mut extractor = ItemDataExtractor::new(&mut mdats, meta.idat.as_ref());

    if extracted.is_overlay {
        return Err(at!(Error::Unsupported(
            "iovl derived overlay items are not supported in deprecated read_avif; use AvifParser",
        )));
    }

    if extracted.is_grid {
        let descriptor = if extracted.explicit_grid_prop.is_none() {
            let mut desc_bytes = TryVec::new();
            extractor.extract_extents(&extracted.primary, &mut desc_bytes, &mut tracker)?;
            let parsed_desc = parse_grid_descriptor(&desc_bytes)?;
            tracker.release(desc_bytes.len() as u64);
            Some(parsed_desc)
        } else {
            None
        };
        let grid_config = resolve_grid_layout(
            extracted.explicit_grid_prop.as_ref(),
            descriptor,
            extracted.spatial_extents,
            extracted.first_tile_spatial_extents,
        )?;
        tracker.validate_total_megapixels(grid_config.output_width, grid_config.output_height)?;

        for (idx, tile_ext) in extracted.tiles.iter().enumerate() {
            if idx % 16 == 0 {
                stop.check().map_err(|e| at!(Error::from(e)))?;
            }
            let mut tile_data = TryVec::new();
            extractor.extract_extents(tile_ext, &mut tile_data, &mut tracker)?;
            context.grid_tiles.push(tile_data).map_err(|e| at!(Error::from(e)))?;
        }
        context.grid_config = Some(grid_config);
    } else {
        extractor.extract_extents(&extracted.primary, &mut context.primary_item, &mut tracker)?;
        if let Some(ref alpha_ext) = extracted.alpha {
            let mut alpha_data = TryVec::new();
            extractor.extract_extents(alpha_ext, &mut alpha_data, &mut tracker)?;
            context.alpha_item = Some(alpha_data);
        }
    }

    if let Some(ref exif_ext) = extracted.exif_item {
        let mut raw = TryVec::new();
        extractor.extract_extents(exif_ext, &mut raw, &mut tracker)?;
        let raw_len = raw.len() as u64;
        if raw.len() > 4 {
            let offset = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
            let start = 4 + offset;
            if start < raw.len() {
                let exif_len = (raw.len() - start) as u64;
                tracker.reserve(exif_len)?;
                let mut exif = TryVec::new();
                exif.extend_from_slice(&raw[start..]).map_err(|e| at!(Error::from(e)))?;
                context.exif = Some(exif);
            }
        }
        drop(raw);
        tracker.release(raw_len);
    }
    if let Some(ref xmp_ext) = extracted.xmp_item {
        let mut xmp = TryVec::new();
        extractor.extract_extents(xmp_ext, &mut xmp, &mut tracker)?;
        context.xmp = Some(xmp);
    }

    if let (Some(ref tmap_ext), Some(ref gm_ext)) = (extracted.tmap_item, extracted.gain_map) {
        let mut tmap_data = TryVec::new();
        extractor.extract_extents(tmap_ext, &mut tmap_data, &mut tracker)?;
        let tmap_len = tmap_data.len() as u64;
        if let Ok(metadata) = parse_tone_map_image(&tmap_data) {
            context.gain_map_metadata = Some(metadata);
        }
        drop(tmap_data);
        tracker.release(tmap_len);
        let mut gmap_data = TryVec::new();
        extractor.extract_extents(gm_ext, &mut gmap_data, &mut tracker)?;
        context.gain_map_item = Some(gmap_data);
        context.gain_map_color_info = extracted.gain_map_color_info;
    }

    if let Some(ref depth_ext) = extracted.depth_item {
        let mut depth_data = TryVec::new();
        extractor.extract_extents(depth_ext, &mut depth_data, &mut tracker)?;
        context.depth_item = Some(depth_data);
        context.depth_width = extracted.depth_width;
        context.depth_height = extracted.depth_height;
        context.depth_av1_config = extracted.depth_av1_config;
        context.depth_color_info = extracted.depth_color_info;
    }

    if let Some(anim) = animation_data {
        extract_animation(anim, &mut mdats, &mut tracker, &mut context)?;
    }

    Ok(context)
}

/// Closure-state struct for resolving an iloc item's data into a `TryVec<u8>` buffer.
///
/// Captures the mutable `mdats` list (we drain from it; mutating in place avoids re-allocation)
/// and the optional `idat` payload. Held briefly across the post-meta extraction phases so each
/// phase doesn't have to thread mdats+idat through its signature.
#[cfg(feature = "eager")]
struct ItemDataExtractor<'a> {
    mdats: &'a mut TryVec<MediaDataBox>,
    idat: Option<&'a TryVec<u8>>,
}

#[inline(never)]
fn ensure_mdat_bounds_sorted(mdat_bounds: &mut [MdatBounds]) {
    if mdat_bounds.windows(2).any(|w| w[0].offset > w[1].offset) {
        mdat_bounds.sort_unstable_by_key(|m| (m.offset, m.length));
    }
}

#[inline(never)]
fn from_reader_with_config_dyn(
    reader: &mut dyn Read,
    config: &DecodeConfig,
    stop: &dyn Stop,
) -> Result<AvifParser<'static>> {
    let buf = if let Some(limit) = config.peak_memory_limit {
        let mut limited = reader.take(limit.saturating_add(1));
        let mut buf = std::vec::Vec::new();
        limited.read_to_end(&mut buf).map_err(|e| at!(Error::from(e)))?;
        if buf.len() as u64 > limit {
            return Err(at!(Error::ResourceLimitExceeded(
                "input exceeds peak_memory_limit",
            )));
        }
        buf
    } else {
        let mut buf = std::vec::Vec::new();
        reader.read_to_end(&mut buf).map_err(|e| at!(Error::from(e)))?;
        buf
    };
    AvifParser::from_owned_with_config(buf, config, stop)
}

#[cfg(feature = "eager")]
#[inline(never)]
fn ensure_mdats_sorted(mdats: &mut [MediaDataBox]) {
    if mdats.windows(2).any(|w| w[0].offset > w[1].offset) {
        mdats.sort_unstable_by_key(|m| m.offset);
    }
}

#[cfg(feature = "eager")]
fn find_enclosing_mdat_idx(mdats: &[MediaDataBox], start: u64) -> Option<usize> {
    mdats.partition_point(|m| m.offset <= start).checked_sub(1)
}

#[cfg(feature = "eager")]
impl<'a> ItemDataExtractor<'a> {
    fn new(mdats: &'a mut TryVec<MediaDataBox>, idat: Option<&'a TryVec<u8>>) -> Self {
        ensure_mdats_sorted(mdats);
        Self { mdats, idat }
    }
}

#[cfg(feature = "eager")]
impl ItemDataExtractor<'_> {
    fn extract_extents(
        &mut self,
        item: &ItemExtents,
        buf: &mut TryVec<u8>,
        tracker: &mut ResourceTracker<'_>,
    ) -> Result<()> {
        for ext in item.extents.iter() {
            match ext {
                ResolvedExtent::File(extent) => self.extract_single_mdat(extent, buf, tracker)?,
                ResolvedExtent::Idat(extent) => self.extract_single_idat(extent, buf, tracker)?,
            }
        }
        Ok(())
    }

    fn extract_single_mdat(
        &mut self,
        extent: &ExtentRange,
        buf: &mut TryVec<u8>,
        tracker: &mut ResourceTracker<'_>,
    ) -> Result<()> {
        if let Some(idx) = find_enclosing_mdat_idx(self.mdats, extent.start()) {
            let mdat = &self.mdats[idx];
            if mdat.contains_extent(extent) {
                let slice = mdat.extent_slice(extent)?;
                tracker.reserve(slice.len() as u64)?;
                buf.extend_from_slice(slice).map_err(|e| at!(Error::from(e)))?;
                return Ok(());
            }
        }
        Err(at!(Error::InvalidData("iloc contains an extent that is not in mdat")))
    }

    fn extract_single_idat(
        &self,
        extent: &ExtentRange,
        buf: &mut TryVec<u8>,
        tracker: &mut ResourceTracker<'_>,
    ) -> Result<()> {
        let idat_data = self.idat.ok_or_else(|| at!(Error::InvalidData("idat box missing for idat extent")))?;
        let slice = match extent {
            ExtentRange::WithLength(range) => {
                let start = usize::try_from(range.start).map_err(|_| at!(Error::InvalidData("extent start too large")))?;
                let end = usize::try_from(range.end).map_err(|_| at!(Error::InvalidData("extent end too large")))?;
                if end > idat_data.len() {
                    return Err(at!(Error::InvalidData("extent exceeds idat size")));
                }
                &idat_data[start..end]
            },
            ExtentRange::ToEnd(range) => {
                let start = usize::try_from(range.start).map_err(|_| at!(Error::InvalidData("extent start too large")))?;
                if start >= idat_data.len() {
                    return Err(at!(Error::InvalidData("extent start exceeds idat size")));
                }
                &idat_data[start..]
            },
            ExtentRange::ToEndBounded { offset, max_len: None, .. } => {
                let start = usize::try_from(*offset).map_err(|_| at!(Error::InvalidData("extent start too large")))?;
                if start >= idat_data.len() {
                    return Err(at!(Error::InvalidData("extent start exceeds idat size")));
                }
                &idat_data[start..]
            },
            ExtentRange::ToEndBounded { offset, max_len: Some(len), .. } => {
                let start = usize::try_from(*offset).map_err(|_| at!(Error::InvalidData("extent start too large")))?;
                let len = usize::try_from(*len).map_err(|_| at!(Error::InvalidData("extent len too large")))?;
                let end = start.checked_add(len).ok_or_else(|| at!(Error::InvalidData("extent end overflow")))?;
                if end > idat_data.len() {
                    return Err(at!(Error::InvalidData("extent exceeds idat size")));
                }
                &idat_data[start..end]
            },
        };
        tracker.reserve(slice.len() as u64)?;
        buf.extend_from_slice(slice).map_err(|_| at!(Error::OutOfMemory))?;
        Ok(())
    }
}

#[cfg(feature = "eager")]
fn resolve_track_sidecar_eager(
    item: &ItemExtents,
    sidecars: &TrackSidecars,
    mdats: &[MediaDataBox],
    tracker: &mut ResourceTracker<'_>,
) -> Result<std::vec::Vec<u8>> {
    let mut bytes = TryVec::new();
    for ext in item.extents.iter() {
        match ext {
            ResolvedExtent::Idat(extent) => {
                let slice = AvifParser::resolve_idat_extent_slice(sidecars.idat.as_deref(), extent)?;
                tracker.reserve(slice.len() as u64)?;
                bytes.extend_from_slice(slice).map_err(|e| at!(Error::from(e)))?;
            }
            ResolvedExtent::File(extent) => {
                let mdat = find_enclosing_mdat_idx(mdats, extent.start())
                    .and_then(|idx| mdats.get(idx))
                    .filter(|mdat| mdat.contains_extent(extent))
                    .ok_or_else(|| at!(Error::InvalidData("track metadata extent outside mdat")))?;
                let slice = mdat.extent_slice(extent)?;
                tracker.reserve(slice.len() as u64)?;
                bytes.extend_from_slice(slice).map_err(|e| at!(Error::from(e)))?;
            }
        }
    }
    Ok(bytes.into_iter().collect())
}

/// Decode the animation sample table into per-frame buffers + duration. Sample-size count is
/// validated against the resource budget before extracting; per-frame extraction errors are
/// logged but do not fail the parse (the still-image branch may still be valid).
#[cfg(feature = "eager")]
#[allow(deprecated)]
fn extract_animation(
    anim: ParsedAnimationData,
    mdats: &mut TryVec<MediaDataBox>,
    tracker: &mut ResourceTracker,
    context: &mut AvifData,
) -> Result<()> {
    ensure_mdats_sorted(mdats);
    let frame_count = anim.color_sample_table.sample_sizes.len() as u32;
    tracker.validate_animation_frames(frame_count)?;

    log::debug!("Animation: extracting frames (media_timescale={})", anim.color_timescale);
    match extract_animation_frames(&anim.color_sample_table, anim.color_timescale, mdats, tracker) {
        Ok(frames) => {
            if !frames.is_empty() {
                log::debug!("Animation: extracted {} frames", frames.len());
                context.animation = Some(AnimationConfig {
                    exif: anim.sidecars.exif.as_ref().map(|item| {
                        let raw = resolve_track_sidecar_eager(item, &anim.sidecars, mdats, tracker)?;
                        let raw_len = raw.len() as u64;
                        let stripped = match AvifParser::strip_exif(Cow::Borrowed(raw.as_slice())) {
                            Ok(slice) => {
                                tracker.reserve(slice.len() as u64)?;
                                let mut exact = std::vec::Vec::new();
                                exact
                                    .try_reserve_exact(slice.len())
                                    .map_err(|_| at!(Error::OutOfMemory))?;
                                exact.extend_from_slice(&slice);
                                Ok(exact)
                            }
                            Err(e) => Err(e),
                        };
                        drop(raw);
                        tracker.release(raw_len);
                        stripped
                    }).transpose()?,
                    xmp: anim.sidecars.xmp.as_ref().map(|item|
                        resolve_track_sidecar_eager(item, &anim.sidecars, mdats, tracker)
                    ).transpose()?,
                    loop_count: anim.loop_count,
                    hdr: anim.color_codec_config.hdr,
                    spatial: anim.color_codec_config.spatial,
                    frames,
                });
            }
        }
        Err(e)
            if matches!(e.error(), Error::ResourceLimitExceeded(_) | Error::OutOfMemory)
                || (context.primary_item.is_empty() && context.grid_config.is_none()) =>
        {
            return Err(e);
        }
        Err(e) => {
            log::warn!("Animation: failed to extract frames: {}", e);
        }
    }
    Ok(())
}

/// Read the contents of an AVIF file with custom parsing options
///
/// Uses unlimited resource limits for backwards compatibility.
///
/// # Arguments
///
/// * `f` - Reader for the AVIF file
/// * `options` - Parsing options (e.g., lenient mode)
#[cfg(feature = "eager")]
#[deprecated(since = "1.5.0", note = "Use `AvifParser::from_reader_with_config()` with `DecodeConfig::lenient()` instead")]
#[allow(deprecated)]
pub fn read_avif_with_options<T: Read + ?Sized>(f: &mut T, options: &ParseOptions) -> Result<AvifData> {
    let config = DecodeConfig::unlimited().lenient(options.lenient);
    read_avif_with_config(f, &config, &Unstoppable)
}

/// Read the contents of an AVIF file
///
/// Metadata is accumulated and returned in [`AvifData`] struct.
/// Uses strict validation and unlimited resource limits by default.
///
/// For resource limits, use [`read_avif_with_config`].
/// For lenient parsing, use [`read_avif_with_options`].
#[cfg(feature = "eager")]
#[deprecated(since = "1.5.0", note = "Use `AvifParser::from_reader()` instead")]
#[allow(deprecated)]
pub fn read_avif<T: Read + ?Sized>(f: &mut T) -> Result<AvifData> {
    read_avif_with_options(f, &ParseOptions::default())
}

/// Parse a Movie Header box (mvhd)
/// See ISO/IEC 14496-12:2015 § 8.2.2
fn read_mvhd(src: &mut BMFFBox<'_, '_>) -> Result<MovieHeader> {
    let version = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let _flags = [src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?];

    let (timescale, duration) = if version == 1 {
        let _creation_time = be_u64(src)?;
        let _modification_time = be_u64(src)?;
        let timescale = be_u32(src)?;
        let duration = be_u64(src)?;
        (timescale, duration)
    } else {
        let _creation_time = be_u32(src)?;
        let _modification_time = be_u32(src)?;
        let timescale = be_u32(src)?;
        let duration = be_u32(src)?;
        (timescale, duration as u64)
    };

    // Skip rest of mvhd (rate, volume, matrix, etc.)
    skip_box_remain(src)?;

    Ok(MovieHeader { _timescale: timescale, _duration: duration })
}

/// Parse a Media Header box (mdhd)
/// See ISO/IEC 14496-12:2015 § 8.4.2
fn read_mdhd(src: &mut BMFFBox<'_, '_>) -> Result<MediaHeader> {
    let version = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let _flags = [src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?];

    let (timescale, duration) = if version == 1 {
        let _creation_time = be_u64(src)?;
        let _modification_time = be_u64(src)?;
        let timescale = be_u32(src)?;
        let duration = be_u64(src)?;
        (timescale, duration)
    } else {
        let _creation_time = be_u32(src)?;
        let _modification_time = be_u32(src)?;
        let timescale = be_u32(src)?;
        let duration = be_u32(src)?;
        (timescale, duration as u64)
    };

    // Skip language and pre_defined
    skip_box_remain(src)?;

    Ok(MediaHeader { timescale, _duration: duration })
}

/// Parse Time To Sample box (stts)
/// See ISO/IEC 14496-12:2015 § 8.6.1.2
fn read_stts(src: &mut BMFFBox<'_, '_>) -> Result<TryVec<TimeToSampleEntry>> {
    let _version = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let _flags = [src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?];
    let entry_count = be_u32(src)?;
    // Each entry: sample_count (4) + sample_delta (4) = 8 bytes
    if (entry_count as u64) * 8 > src.bytes_left() {
        return Err(at!(Error::InvalidData(
            "stts entry_count exceeds remaining box bytes",
        )));
    }

    let mut entries = TryVec::new();
    for _ in 0..entry_count {
        entries.push(TimeToSampleEntry {
            sample_count: be_u32(src)?,
            sample_delta: be_u32(src)?,
        }).map_err(|e| at!(Error::from(e)))?;
    }

    Ok(entries)
}

/// Parse Sample To Chunk box (stsc)
/// See ISO/IEC 14496-12:2015 § 8.7.4
fn read_stsc(src: &mut BMFFBox<'_, '_>) -> Result<TryVec<SampleToChunkEntry>> {
    let _version = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let _flags = [src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?];
    let entry_count = be_u32(src)?;
    // Each entry: first_chunk (4) + samples_per_chunk (4) + sample_desc_index (4) = 12 bytes
    if (entry_count as u64) * 12 > src.bytes_left() {
        return Err(at!(Error::InvalidData(
            "stsc entry_count exceeds remaining box bytes",
        )));
    }

    let mut entries = TryVec::new();
    for _ in 0..entry_count {
        entries.push(SampleToChunkEntry {
            first_chunk: be_u32(src)?,
            samples_per_chunk: be_u32(src)?,
            _sample_description_index: be_u32(src)?,
        }).map_err(|e| at!(Error::from(e)))?;
    }

    Ok(entries)
}

/// Parse Sample Size box (stsz)
/// See ISO/IEC 14496-12:2015 § 8.7.3
fn read_stsz(src: &mut BMFFBox<'_, '_>) -> Result<SampleSizes> {
    let _version = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let _flags = [src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?];
    let sample_size = be_u32(src)?;
    let sample_count = be_u32(src)?;

    // Cap sample_count to avoid multi-GB allocations from malformed data.
    // 64M is a generous upper bound for real AVIF files.
    const MAX_SAMPLE_COUNT: u32 = 64 * 1024 * 1024;
    if sample_count > MAX_SAMPLE_COUNT {
        return Err(at!(Error::InvalidData("stsz sample_count exceeds maximum")));
    }

    if sample_size == 0 {
        // Variable sizes: each entry is 4 box bytes, so the box size bounds the
        // count — read each one.
        if (sample_count as u64) * 4 > src.bytes_left() {
            return Err(at!(Error::InvalidData(
                "stsz sample_count exceeds remaining box bytes",
            )));
        }
        let mut sizes = TryVec::new();
        for _ in 0..sample_count {
            sizes.push(be_u32(src)?).map_err(|e| at!(Error::from(e)))?;
        }
        Ok(SampleSizes::Variable(sizes))
    } else {
        // Constant size for all samples: store (size, count) directly instead
        // of materializing `count` copies, so a tiny box (8 bytes of payload)
        // cannot amplify into a 256 MB allocation.
        Ok(SampleSizes::Constant {
            size: sample_size,
            count: sample_count as usize,
        })
    }
}

/// Parse Chunk Offset box (stco or co64)
/// See ISO/IEC 14496-12:2015 § 8.7.5
fn read_chunk_offsets(src: &mut BMFFBox<'_, '_>, is_64bit: bool) -> Result<TryVec<u64>> {
    let _version = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let _flags = [src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?];
    let entry_count = be_u32(src)?;
    let bytes_per_entry: u64 = if is_64bit { 8 } else { 4 };
    if (entry_count as u64) * bytes_per_entry > src.bytes_left() {
        return Err(at!(Error::InvalidData(
            "chunk offset entry_count exceeds remaining box bytes",
        )));
    }

    let mut offsets = TryVec::new();
    for _ in 0..entry_count {
        let offset = if is_64bit {
            be_u64(src)?
        } else {
            be_u32(src)? as u64
        };
        offsets.push(offset).map_err(|e| at!(Error::from(e)))?;
    }

    Ok(offsets)
}

/// Parse Sample Description box (stsd) to extract codec config from VisualSampleEntry.
/// See ISO/IEC 14496-12:2015 § 8.5.2
///
/// For AVIF sequences, the VisualSampleEntry is `av01` which contains sub-boxes
/// like `av1C` (codec config) and `colr` (color info), similar to ipco properties.
fn read_stsd(src: &mut BMFFBox<'_, '_>) -> Result<TrackCodecConfig> {
    let _version = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let _flags = [src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?];
    let entry_count = be_u32(src)?;

    let mut config = TrackCodecConfig::default();

    // Parse first entry only (AVIF tracks have one sample description)
    let mut iter = src.box_iter();
    for _ in 0..entry_count {
        let Some(mut entry_box) = iter.next_box()? else {
            break;
        };

        // Check if this is an av01 VisualSampleEntry
        if entry_box.head.name != BoxType::AV1SampleEntry {
            skip_box_remain(&mut entry_box)?;
            continue;
        }

        // Skip VisualSampleEntry header up to width/height (24 bytes):
        //   reserved[6] + data_ref_index[2] + pre_defined[2] + reserved[2] + pre_defined[12]
        // Then width[2] + height[2], then remaining 50 bytes.
        const VISUAL_SAMPLE_ENTRY_SIZE: u64 = 78;
        if entry_box.bytes_left() < VISUAL_SAMPLE_ENTRY_SIZE {
            skip_box_remain(&mut entry_box)?;
            continue;
        }
        skip(&mut entry_box, 24)?;
        let width = be_u16(&mut entry_box)?;
        let height = be_u16(&mut entry_box)?;
        if config.width == 0 && width > 0 && height > 0 {
            config.width = width;
            config.height = height;
        }
        skip(&mut entry_box, 50)?;

        // Parse sub-boxes within the VisualSampleEntry for av1C and colr
        let mut sub_iter = entry_box.box_iter();
        while let Some(mut sub_box) = sub_iter.next_box()? {
            match sub_box.head.name {
                BoxType::AV1CodecConfigurationBox => {
                    config.av1_config = Some(read_av1c(&mut sub_box)?);
                }
                BoxType::ImageRotationBox => { config.spatial.rotation = Some(read_irot(&mut sub_box)?); }
                BoxType::ImageMirrorBox => { config.spatial.mirror = Some(read_imir(&mut sub_box)?); }
                BoxType::CleanApertureBox => { config.spatial.clean_aperture = Some(read_clap(&mut sub_box)?); }
                BoxType::PixelAspectRatioBox => { config.spatial.pixel_aspect_ratio = Some(read_pasp(&mut sub_box)?); }
                BoxType::ContentLightLevelBox => { config.hdr.content_light_level = Some(read_clli(&mut sub_box)?); }
                BoxType::MasteringDisplayColourVolumeBox => { config.hdr.mastering_display = Some(read_mdcv(&mut sub_box)?); }
                BoxType::ContentColourVolumeBox => { config.hdr.content_colour_volume = Some(read_cclv(&mut sub_box)?); }
                BoxType::AmbientViewingEnvironmentBox => { config.hdr.ambient_viewing = Some(read_amve(&mut sub_box)?); }
                BoxType::ColorInformationBox => {
                    if let Ok(colr) = read_colr(&mut sub_box) {
                        retain_color_property(&mut config.color_info, &mut config.nclx_color_info, colr);
                    } else {
                        skip_box_remain(&mut sub_box)?;
                    }
                }
                _ => {
                    skip_box_remain(&mut sub_box)?;
                }
            }
        }

        // Only need the first av01 entry
        if config.av1_config.is_some() {
            break;
        }
    }

    // Drain the rest of the box (remaining sample entries, padding): the
    // parent `stbl` iterator has already charged the whole `stsd` against
    // its budget, so unconsumed tail bytes would otherwise be parsed as
    // the next `stbl` sibling (imazen/zenavif#62).
    skip_box_remain(src)?;

    Ok(config)
}

/// Parse Sample Table box (stbl)
/// See ISO/IEC 14496-12:2015 § 8.5
fn read_stbl(
    src: &mut BMFFBox<'_, '_>,
    stop: &dyn Stop,
) -> Result<(SampleTable, TrackCodecConfig)> {
    let mut time_to_sample = TryVec::new();
    let mut sample_to_chunk = TryVec::new();
    let mut sample_sizes = SampleSizes::Variable(TryVec::new());
    let mut chunk_offsets = TryVec::new();
    let mut sync_samples = None;
    let mut codec_config = TrackCodecConfig::default();

    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        match b.head.name {
            BoxType::SampleDescriptionBox => {
                codec_config = read_stsd(&mut b)?;
            }
            BoxType::TimeToSampleBox => {
                time_to_sample = read_stts(&mut b)?;
            }
            BoxType::SyncSampleBox => {
                sync_samples = Some(read_stss(&mut b)?);
            }
            BoxType::SampleToChunkBox => {
                sample_to_chunk = read_stsc(&mut b)?;
            }
            BoxType::SampleSizeBox => {
                sample_sizes = read_stsz(&mut b)?;
            }
            BoxType::ChunkOffsetBox => {
                chunk_offsets = read_chunk_offsets(&mut b, false)?;
            }
            BoxType::ChunkLargeOffsetBox => {
                chunk_offsets = read_chunk_offsets(&mut b, true)?;
            }
            _ => {
                skip_box_remain(&mut b)?;
            }
        }
    }

    // Precompute per-sample byte offsets from sample_to_chunk + chunk_offsets + sample_sizes.
    // This flattens the ISOBMFF indirection into a simple array for O(1) frame lookup.
    let sample_offsets =
        precompute_sample_offsets(&sample_to_chunk, &chunk_offsets, &sample_sizes, stop)?;

    Ok((SampleTable {
        time_to_sample,
        sample_sizes,
        sample_offsets,
        sync_samples,
    }, codec_config))
}

fn read_stss(src: &mut BMFFBox<'_, '_>) -> Result<TryVec<u32>> {
    let (_version, _flags) = read_fullbox_extra(src)?;
    let entry_count = be_u32(src)?;
    if u64::from(entry_count) * 4 > src.bytes_left() {
        return Err(at!(Error::InvalidData("stss entry count exceeds box size")));
    }
    let mut sync_samples = TryVec::with_capacity((entry_count as usize).min(4096))
        .map_err(|e| at!(Error::from(e)))?;
    for _ in 0..entry_count {
        sync_samples.push(be_u32(src)?).map_err(|e| at!(Error::from(e)))?;
    }
    Ok(sync_samples)
}

/// Flatten sample_to_chunk + chunk_offsets + sample_sizes into per-sample byte offsets.
///
/// Returns `Err(at!(Error::InvalidData))` on offset overflow — a malicious or malformed
/// `co64` chunk_offset close to `u64::MAX` combined with a non-zero sample_size
/// would otherwise wrap and reposition AV1 frame starts at attacker-chosen offsets.
/// (Audit H2, 2026-05-06.)
fn precompute_sample_offsets(
    sample_to_chunk: &TryVec<SampleToChunkEntry>,
    chunk_offsets: &TryVec<u64>,
    sample_sizes: &SampleSizes,
    stop: &dyn Stop,
) -> Result<TryVec<u64>> {
    let mut sample_offsets = TryVec::new();
    let mut sample_idx = 0usize;
    for (i, entry) in sample_to_chunk.iter().enumerate() {
        let next_first_chunk = sample_to_chunk
            .get(i + 1)
            .map(|e| e.first_chunk)
            .unwrap_or(u32::MAX);

        for chunk_no in entry.first_chunk..next_first_chunk {
            if chunk_no == 0 {
                break;
            }
            let co_idx = (chunk_no - 1) as usize;
            let chunk_offset = match chunk_offsets.get(co_idx) {
                Some(&o) => o,
                None => break,
            };

            let mut offset = chunk_offset;
            for _ in 0..entry.samples_per_chunk {
                if sample_idx >= sample_sizes.len() {
                    break;
                }
                // Cooperative cancellation: poll every 64k samples. The table is
                // already bounded by the stsz/stco caps, but this keeps worst-case
                // cancel latency low under the default limits.
                if sample_idx.is_multiple_of(1 << 16) {
                    stop.check().map_err(|e| at!(Error::from(e)))?;
                }
                sample_offsets.push(offset).map_err(|e| at!(Error::from(e)))?;
                let sample_size = sample_sizes.get(sample_idx)
                    .ok_or_else(|| at!(Error::InvalidData("sample index mismatch")))?;
                offset = offset.checked_add(sample_size as u64)
                    .ok_or_else(|| at!(Error::InvalidData("sample offset overflow")))?;
                sample_idx += 1;
            }
        }
    }
    Ok(sample_offsets)
}

/// Parse Track Header box (tkhd)
/// See ISO/IEC 14496-12:2015 § 8.3.2
fn read_tkhd(src: &mut BMFFBox<'_, '_>) -> Result<(u32, u64)> {
    let version = src.read_u8().map_err(|e| at!(Error::from(e)))?;
    let _flags = [src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?, src.read_u8().map_err(|e| at!(Error::from(e)))?];

    let header = if version == 1 {
        let _creation_time = be_u64(src)?;
        let _modification_time = be_u64(src)?;
        let track_id = be_u32(src)?;
        let _reserved = be_u32(src)?;
        let duration = be_u64(src)?;
        (track_id, duration)
    } else {
        let _creation_time = be_u32(src)?;
        let _modification_time = be_u32(src)?;
        let track_id = be_u32(src)?;
        let _reserved = be_u32(src)?;
        let duration = be_u32(src)?;
        (track_id, if duration == u32::MAX { u64::MAX } else { u64::from(duration) })
    };

    // Skip rest (reserved, layer, alternate_group, volume, matrix, width, height)
    skip_box_remain(src)?;
    Ok(header)
}

/// Parse Track Reference box (tref)
/// See ISO/IEC 14496-12:2015 § 8.3.3
///
/// Contains sub-boxes typed by FourCC (e.g., `auxl`, `cdsc`), each with a list of track IDs.
fn read_tref(src: &mut BMFFBox<'_, '_>) -> Result<TryVec<TrackReference>> {
    let mut refs = TryVec::new();
    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        let reference_type = FourCC::from(u32::from(b.head.name));
        let bytes_left = b.bytes_left();
        if bytes_left < 4 || bytes_left % 4 != 0 {
            skip_box_remain(&mut b)?;
            continue;
        }
        let count = bytes_left / 4;
        let mut track_ids = TryVec::new();
        for _ in 0..count {
            track_ids.push(be_u32(&mut b)?).map_err(|e| at!(Error::from(e)))?;
        }
        refs.push(TrackReference { reference_type, track_ids }).map_err(|e| at!(Error::from(e)))?;
    }
    Ok(refs)
}

/// Parse repetition and the duration of one edit-list cycle, in movie ticks.
fn read_elst(src: &mut BMFFBox<'_, '_>) -> Result<(bool, u64)> {
    let (version, flags) = read_fullbox_extra(src)?;
    if version > 1 {
        return Err(at!(Error::InvalidData("unsupported edit list version")));
    }
    let entry_count = be_u32(src)?;
    let mut duration = 0u64;
    for _ in 0..entry_count {
        let segment = if version == 1 { be_u64(src)? } else { u64::from(be_u32(src)?) };
        duration = duration.checked_add(segment)
            .ok_or_else(|| at!(Error::InvalidData("edit list duration overflow")))?;
        // media_time (signed, same width as duration), then media_rate.
        skip(src, if version == 1 { 12 } else { 8 })?;
    }
    skip_box_remain(src)?;
    Ok((flags & 1 != 0, duration))
}

fn repetition_play_count(track_duration: u64, edit: Option<(bool, u64)>) -> Result<u64> {
    let Some((true, cycle)) = edit else { return Ok(1); };
    if cycle == 0 {
        return Err(at!(Error::InvalidData("repeating edit list has zero duration")));
    }
    if track_duration == u64::MAX { return Ok(0); }
    // The last playback can be truncated by the track presentation duration.
    let count = track_duration.div_ceil(cycle);
    if count == 0 {
        return Err(at!(Error::InvalidData("repeating track has zero duration")));
    }
    Ok(count)
}

/// Parse animation from moov box.
/// Returns all parsed tracks.
fn read_moov(
    src: &mut BMFFBox<'_, '_>,
    stop: &dyn Stop,
    options: &ParseOptions,
    mut tracker: Option<&mut ResourceTracker<'_>>,
) -> Result<TryVec<ParsedTrack>> {
    let mut tracks = TryVec::new();

    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        match b.head.name {
            BoxType::MovieHeaderBox => {
                let _mvhd = read_mvhd(&mut b)?;
            }
            BoxType::TrackBox => {
                if let Some(track) = read_trak(&mut b, stop, options, tracker.as_deref_mut())? {
                    tracks.push(track).map_err(|e| at!(Error::from(e)))?;
                }
            }
            _ => {
                skip_box_remain(&mut b)?;
            }
        }
    }

    Ok(tracks)
}

/// Parse track box (trak).
/// Returns a ParsedTrack if this track has a valid sample table.
fn read_trak(
    src: &mut BMFFBox<'_, '_>,
    stop: &dyn Stop,
    options: &ParseOptions,
    mut tracker: Option<&mut ResourceTracker<'_>>,
) -> Result<Option<ParsedTrack>> {
    let mut sidecars = None;
    let mut track_id = 0u32;
    let mut references = TryVec::new();
    let mut track_duration = 0u64;
    let mut edit = None;
    let mut mdia_result: Option<(FourCC, u32, SampleTable, TrackCodecConfig)> = None;

    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        stop.check().map_err(|e| at!(Error::from(e)))?;
        match b.head.name {
            BoxType::MetadataBox => {
                if sidecars.is_some() {
                    return Err(at!(Error::InvalidData("duplicate track meta box")));
                }
                let meta = read_avif_meta_scoped_tracked(&mut b, options, false, tracker.as_deref_mut())?;
                let mut result = TrackSidecars::default();
                for info in &meta.item_infos {
                    if info.item_type == b"Exif" && result.exif.is_none() {
                        result.exif = Some(get_item_extents(&meta, info.item_id)?);
                    } else if info.is_xmp && result.xmp.is_none() {
                        result.xmp = Some(get_item_extents(&meta, info.item_id)?);
                    }
                }
                result.idat = meta.idat;
                sidecars = Some(result);
            }
            BoxType::TrackHeaderBox => {
                (track_id, track_duration) = read_tkhd(&mut b)?;
            }
            BoxType::TrackReferenceBox => {
                references = read_tref(&mut b)?;
            }
            BoxType::EditBox => {
                // Parse edts to find elst
                let mut edts_iter = b.box_iter();
                while let Some(mut eb) = edts_iter.next_box()? {
                    if eb.head.name == BoxType::EditListBox {
                        edit = Some(read_elst(&mut eb)?);
                    } else {
                        skip_box_remain(&mut eb)?;
                    }
                }
            }
            BoxType::MediaBox => {
                mdia_result = read_mdia(&mut b, stop)?;
            }
            _ => {
                skip_box_remain(&mut b)?;
            }
        }
    }

    if let Some((handler_type, media_timescale, sample_table, codec_config)) = mdia_result {
        Ok(Some(ParsedTrack {
            track_id,
            handler_type,
            media_timescale,
            sample_table,
            references,
            loop_count: repetition_play_count(track_duration, edit)?,
            codec_config,
            sidecars: sidecars.unwrap_or_default(),
        }))
    } else {
        if let Some(t) = tracker
            && let Some(idat_bytes) = sidecars.as_ref().and_then(|s| s.idat.as_ref())
        {
            t.release(idat_bytes.len() as u64);
        }
        Ok(None)
    }
}

/// Parse media box (mdia).
/// Returns (handler_type, media_timescale, sample_table, codec_config) if valid.
fn read_mdia(
    src: &mut BMFFBox<'_, '_>,
    stop: &dyn Stop,
) -> Result<Option<(FourCC, u32, SampleTable, TrackCodecConfig)>> {
    let mut media_timescale = 1000; // default
    let mut handler_type = FourCC::default();
    let mut stbl_result: Option<(SampleTable, TrackCodecConfig)> = None;

    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        match b.head.name {
            BoxType::MediaHeaderBox => {
                let mdhd = read_mdhd(&mut b)?;
                media_timescale = mdhd.timescale;
            }
            BoxType::HandlerBox => {
                let hdlr = read_hdlr(&mut b)?;
                handler_type = hdlr.handler_type;
            }
            BoxType::MediaInformationBox => {
                stbl_result = read_minf(&mut b, stop)?;
            }
            _ => {
                skip_box_remain(&mut b)?;
            }
        }
    }

    if let Some((stbl, codec_config)) = stbl_result {
        Ok(Some((handler_type, media_timescale, stbl, codec_config)))
    } else {
        Ok(None)
    }
}

/// Associate parsed tracks into color + optional alpha animation data.
///
/// - Color track: first with handler `pict` (fallback: first track with a sample table)
/// - Alpha track: handler `auxv` with `tref/auxl` referencing color's track_id
/// - Audio tracks (handler `soun`) are skipped
fn associate_tracks(tracks: TryVec<ParsedTrack>) -> Result<ParsedAnimationData> {
    // Find color track: first with handler_type == "pict"
    let color_idx = tracks
        .iter()
        .position(|t| t.handler_type == b"pict")
        .or_else(|| {
            // Fallback: first track that isn't audio
            tracks.iter().position(|t| t.handler_type != b"soun")
        })
        .ok_or_else(|| at!(Error::InvalidData("no color track found in moov")))?;

    let color_track = tracks.get(color_idx)
        .ok_or_else(|| at!(Error::InvalidData("color track index out of bounds")))?;
    let color_track_id = color_track.track_id;

    // Find alpha track: handler_type == "auxv" or "pict" with tref/auxl referencing color track.
    // Never the color track itself: a track whose auxl names its own ID was
    // picked as both and removed twice below (a panic on a 250-byte input,
    // fuzz/regression/crash-associate-tracks-self-auxl).
    let alpha_idx = tracks.iter().enumerate().position(|(i, t)| {
        i != color_idx
            && matches!(&t.handler_type.value, b"auxv" | b"pict")
            && t.references.iter().any(|r| {
                r.reference_type == b"auxl"
                    && r.track_ids.iter().any(|&id| id == color_track_id)
            })
    });

    if let Some(ai) = alpha_idx {
        let alpha_track = tracks.get(ai)
            .ok_or_else(|| at!(Error::InvalidData("alpha track index out of bounds")))?;
        let color_track = tracks.get(color_idx)
            .ok_or_else(|| at!(Error::InvalidData("color track index out of bounds")))?;
        let alpha_frames = alpha_track.sample_table.sample_sizes.len();
        let color_frames = color_track.sample_table.sample_sizes.len();
        if alpha_frames != color_frames {
            warn!(
                "alpha track has {} frames but color track has {} frames",
                alpha_frames, color_frames
            );
        }
    }

    // Destructure — we need to consume the vec
    // Convert to a std vec so we can remove by index
    let mut tracks_vec: std::vec::Vec<ParsedTrack> = tracks.into_iter().collect();

    // Remove alpha first if it has a higher index to avoid shifting
    let (color_track, alpha_track) = if let Some(ai) = alpha_idx {
        if ai > color_idx {
            let alpha = tracks_vec.remove(ai);
            let color = tracks_vec.remove(color_idx);
            (color, Some(alpha))
        } else {
            let color = tracks_vec.remove(color_idx);
            let alpha = tracks_vec.remove(ai);
            (color, Some(alpha))
        }
    } else {
        let color = tracks_vec.remove(color_idx);
        (color, None)
    };

    let premultiplied_alpha = alpha_track.as_ref().is_some_and(|alpha| {
        color_track.references.iter().any(|reference| reference.reference_type == b"prem"
            && reference.track_ids.iter().any(|&id| id == alpha.track_id))
    });

    let (alpha_timescale, alpha_sample_table) = match alpha_track {
        Some(t) => (Some(t.media_timescale), Some(t.sample_table)),
        None => (None, None),
    };

    Ok(ParsedAnimationData {
        sidecars: color_track.sidecars,
        color_timescale: color_track.media_timescale,
        color_codec_config: color_track.codec_config,
        color_sample_table: color_track.sample_table,
        alpha_timescale,
        alpha_sample_table,
        loop_count: color_track.loop_count,
        premultiplied_alpha,
    })
}

/// Parse media information box (minf)
fn read_minf(
    src: &mut BMFFBox<'_, '_>,
    stop: &dyn Stop,
) -> Result<Option<(SampleTable, TrackCodecConfig)>> {
    let mut stbl = None;
    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        if b.head.name == BoxType::SampleTableBox {
            // Keep the first stbl, but keep walking: an early return leaves
            // the rest of `minf` unconsumed and the parent `mdia` iterator
            // parses the tail as its next sibling (imazen/zenavif#62).
            if stbl.is_none() {
                stbl = Some(read_stbl(&mut b, stop)?);
            } else {
                skip_box_remain(&mut b)?;
            }
        } else {
            skip_box_remain(&mut b)?;
        }
    }
    Ok(stbl)
}

/// Extract animation frames using sample table
#[cfg(feature = "eager")]
#[allow(deprecated)]
fn extract_animation_frames(
    sample_table: &SampleTable,
    media_timescale: u32,
    mdats: &mut [MediaDataBox],
    tracker: &mut ResourceTracker<'_>,
) -> Result<TryVec<AnimationFrame>> {
    ensure_mdats_sorted(mdats);
    let sample_count = sample_table.sample_sizes.len();
    let frame_count_u32 = u32::try_from(sample_count)
        .map_err(|_| at!(Error::ResourceLimitExceeded("animation frame count limit exceeded")))?;
    tracker.validate_animation_frames(frame_count_u32)?;
    let mut frames = TryVec::new();

    // Advance lazily through `stts` runs per sample without materializing
    // `entry.sample_count` durations into a side vector.
    let mut stts_iter = sample_table.time_to_sample.iter();
    let mut stts_remaining = 0u32;
    let mut stts_delta = 0u32;

    // Extract each frame using precomputed sample offsets
    for i in 0..sample_count {
        let sample_offset = *sample_table.sample_offsets.get(i)
            .ok_or_else(|| at!(Error::InvalidData("sample offset index out of bounds")))?;
        let sample_size = sample_table.sample_sizes.get(i)
            .ok_or_else(|| at!(Error::InvalidData("sample size index out of bounds")))?;
        while stts_remaining == 0 {
            if let Some(entry) = stts_iter.next() {
                stts_remaining = entry.sample_count;
                stts_delta = entry.sample_delta;
            } else {
                stts_delta = 0;
                break;
            }
        }
        let duration_ms = if stts_remaining > 0 {
            stts_remaining -= 1;
            if media_timescale > 0 {
                let raw_ms = ((stts_delta as u64) * 1000) / (media_timescale as u64);
                u32::try_from(raw_ms).unwrap_or(u32::MAX)
            } else {
                0
            }
        } else {
            0
        };

        let mut frame_data = TryVec::new();
        let mut found = false;

        let end = sample_offset
            .checked_add(sample_size as u64)
            .ok_or_else(|| at!(Error::InvalidData("sample offset overflow")))?;

        let range = ExtentRange::WithLength(Range {
            start: sample_offset,
            end,
        });
        if let Some(idx) = find_enclosing_mdat_idx(mdats, sample_offset) {
            let mdat = &mut mdats[idx];
            if mdat.contains_extent(&range) {
                let slice = mdat.extent_slice(&range)?;
                tracker.reserve(slice.len() as u64)?;
                frame_data.extend_from_slice(slice).map_err(|e| at!(Error::from(e)))?;
                found = true;
            }
        }

        if !found {
            log::warn!("Animation frame {} not found in mdat", i);
        }

        frames.push(AnimationFrame {
            data: frame_data,
            duration_ms,
        }).map_err(|e| at!(Error::from(e)))?;
    }

    Ok(frames)
}

/// Parse an ftyp box.
/// See ISO 14496-12:2015 § 4.3
fn read_ftyp(src: &mut BMFFBox<'_, '_>) -> Result<FileTypeBox> {
    let major = be_u32(src)?;
    let minor = be_u32(src)?;
    let bytes_left = src.bytes_left();
    if !bytes_left.is_multiple_of(4) {
        return Err(at!(Error::InvalidData("invalid ftyp size")));
    }
    // Is a brand_count of zero valid?
    let brand_count = bytes_left / 4;
    let mut brands = TryVec::with_capacity(brand_count.try_into().map_err(|e| at!(Error::from(e)))?).map_err(|e| at!(Error::from(e)))?;
    for _ in 0..brand_count {
        brands.push(be_u32(src)?.into()).map_err(|e| at!(Error::from(e)))?;
    }
    Ok(FileTypeBox {
        major_brand: From::from(major),
        minor_version: minor,
        compatible_brands: brands,
    })
}

#[cfg_attr(debug_assertions, track_caller)]
fn check_parser_state<T>(header: &RawBoxHeader, left: &Take<T>) -> Result<()> {
    let limit = left.limit();
    // Allow fully consumed boxes, or size=0 boxes (where original size was u64::MAX)
    if limit == 0 || header.size == u64::MAX {
        Ok(())
    } else {
        Err(at!(Error::InvalidData("unread box content or bad parser sync")))
    }
}

/// Skip a number of bytes that we don't care to parse.
fn skip<T: Read>(src: &mut T, bytes: u64) -> Result<()> {
    std::io::copy(&mut src.take(bytes), &mut std::io::sink()).map_err(|e| at!(Error::from(e)))?;
    Ok(())
}

fn be_u16<T: ReadBytesExt>(src: &mut T) -> Result<u16> {
    src.read_u16::<byteorder::BigEndian>().map_err(|e| at!(Error::from(e)))
}

fn be_u32<T: ReadBytesExt>(src: &mut T) -> Result<u32> {
    src.read_u32::<byteorder::BigEndian>().map_err(|e| at!(Error::from(e)))
}

fn be_i32<T: ReadBytesExt>(src: &mut T) -> Result<i32> {
    src.read_i32::<byteorder::BigEndian>().map_err(|e| at!(Error::from(e)))
}

fn be_u64<T: ReadBytesExt>(src: &mut T) -> Result<u64> {
    src.read_u64::<byteorder::BigEndian>().map_err(|e| at!(Error::from(e)))
}

#[cfg(test)]
mod sample_offset_overflow_tests {

    /// ISOBMFF size==0 means "extends to end of file" (valid for the
    /// last top-level box, usually `mdat`). The OOM clamp in
    /// `BoxIter::next_box` bounds the reader to the real remaining
    /// bytes; `skip_box_content` must not compare the u64::MAX
    /// sentinel against that clamp (imazen/zenavif#16 — all of
    /// libavif's Apple-style HDR gain-map vectors carry size=0 mdat).
    #[test]
    fn skip_box_content_accepts_size_zero_extends_to_eof() {
        // 'free' box: size=16, 8 payload bytes; then 'mdat' with
        // size32=0 (extends to EOF) and 5 payload bytes.
        let mut bytes = std::vec::Vec::new();
        bytes.extend_from_slice(&16u32.to_be_bytes());
        bytes.extend_from_slice(b"free");
        bytes.extend_from_slice(&[0u8; 8]);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(b"mdat");
        bytes.extend_from_slice(&[1, 2, 3, 4, 5]);

        let mut cursor = std::io::Cursor::new(bytes.as_slice());
        let total = bytes.len() as u64;
        let mut tracked = super::OffsetReader::new(&mut cursor);
        let mut iter = super::BoxIter::with_max_remaining(&mut tracked, total);

        let mut free = iter.next_box().expect("iter").expect("free box");
        super::skip_box_content(&mut free).expect("skip sized box");
        drop(free);

        let mut mdat = iter.next_box().expect("iter").expect("mdat box");
        assert_eq!(mdat.bytes_left(), 5, "clamped to the real remainder");
        super::skip_box_content(&mut mdat)
            .expect("size=0 (extends-to-EOF) box must skip cleanly");
        assert_eq!(mdat.bytes_left(), 0);
    }

    use super::*;

    fn s2c(first_chunk: u32, samples_per_chunk: u32) -> SampleToChunkEntry {
        SampleToChunkEntry {
            first_chunk,
            samples_per_chunk,
            _sample_description_index: 1,
        }
    }

    /// Audit H2: a co64 chunk offset near u64::MAX combined with a non-zero
    /// sample size used to wrap, repositioning subsequent samples at attacker-
    /// chosen low offsets. We now reject with InvalidData.
    #[test]
    fn malicious_co64_offset_plus_size_overflow_is_rejected() {
        let mut s2c_v = TryVec::new();
        s2c_v.push(s2c(1, 2)).unwrap(); // 1 chunk, 2 samples per chunk
        let mut chunk_offsets = TryVec::new();
        chunk_offsets.push(u64::MAX - 5).unwrap(); // co64 near top
        let mut sample_sizes = TryVec::new();
        sample_sizes.push(10u32).unwrap(); // first sample @ MAX-5, MAX-5+10 wraps
        sample_sizes.push(1u32).unwrap();

        let result =
            precompute_sample_offsets(&s2c_v, &chunk_offsets, &SampleSizes::Variable(sample_sizes), &Unstoppable);
        // Unwrap the `At<Error>` location wrapper to match on the inner `Error`.
        match result.map_err(|e| e.decompose().0) {
            Err(Error::InvalidData(msg)) => {
                assert_eq!(msg, "sample offset overflow");
            }
            other => panic!("expected InvalidData(sample offset overflow), got {:?}", other),
        }
    }

    /// Audit H3: same overflow class in eager `extract_animation_frames`'s
    /// `sample_offset + sample_size as u64`. We only verify the arithmetic
    /// behaviour here; the call site is now `checked_add` and exercises the
    /// same Error::InvalidData path.
    #[cfg(feature = "eager")]
    #[test]
    fn extract_animation_frames_rejects_offset_size_overflow() {
        let mut sample_offsets = TryVec::new();
        sample_offsets.push(u64::MAX - 5).unwrap();
        let mut sample_sizes = TryVec::new();
        sample_sizes.push(10u32).unwrap(); // MAX-5 + 10 wraps
        let sample_table = SampleTable {
            time_to_sample: TryVec::new(),
            sample_sizes: SampleSizes::Variable(sample_sizes),
            sample_offsets,
            sync_samples: None,
        };
        let mut mdats: [MediaDataBox; 0] = [];
        let cfg = DecodeConfig::unlimited();
        let mut tracker = ResourceTracker::new(&cfg);
        let result = extract_animation_frames(&sample_table, 1, &mut mdats[..], &mut tracker);
        // Unwrap the `At<Error>` location wrapper to match on the inner `Error`.
        match result.map_err(|e| e.decompose().0) {
            Err(Error::InvalidData(msg)) => assert_eq!(msg, "sample offset overflow"),
            other => panic!("expected InvalidData(sample offset overflow), got {:?}", other),
        }
    }

    /// Sanity: a non-malicious table still computes offsets correctly.
    #[test]
    fn benign_offsets_compute_correctly() {
        let mut s2c_v = TryVec::new();
        s2c_v.push(s2c(1, 3)).unwrap();
        let mut chunk_offsets = TryVec::new();
        chunk_offsets.push(1000u64).unwrap();
        let mut sample_sizes = TryVec::new();
        sample_sizes.push(10u32).unwrap();
        sample_sizes.push(20u32).unwrap();
        sample_sizes.push(30u32).unwrap();

        let offsets =
            precompute_sample_offsets(&s2c_v, &chunk_offsets, &SampleSizes::Variable(sample_sizes), &Unstoppable)
                .unwrap();
        assert_eq!(offsets.len(), 3);
        assert_eq!(*offsets.first().unwrap(), 1000);
        assert_eq!(*offsets.get(1).unwrap(), 1010);
        assert_eq!(*offsets.get(2).unwrap(), 1030);
    }

    /// #8: a constant-size stsz declaring a huge sample count must NOT
    /// materialize one entry per sample (a ~12-byte box could otherwise force a
    /// 256 MB allocation). The constant variant stores only (size, count) and
    /// synthesizes sizes on access.
    #[test]
    fn constant_sample_sizes_do_not_allocate_per_sample() {
        let sizes = SampleSizes::Constant {
            size: 1,
            count: 64 * 1024 * 1024, // 64M — would be 256 MB if materialized
        };
        assert_eq!(sizes.len(), 64 * 1024 * 1024);
        assert_eq!(sizes.get(0), Some(1));
        assert_eq!(sizes.get(64 * 1024 * 1024 - 1), Some(1));
        assert_eq!(sizes.get(64 * 1024 * 1024), None);
    }
}

#[cfg(test)]
mod repetition_tests {
    use super::repetition_play_count;

    #[test]
    fn finite_repetition_uses_track_presentation_duration() {
        assert_eq!(repetition_play_count(1800, Some((true, 600))).unwrap(), 3);
        assert_eq!(repetition_play_count(1500, Some((true, 600))).unwrap(), 3);
        assert_eq!(repetition_play_count(u64::MAX, Some((true, 600))).unwrap(), 0);
        assert_eq!(repetition_play_count(600, Some((false, 600))).unwrap(), 1);
        assert_eq!(repetition_play_count(600, None).unwrap(), 1);
        assert!(repetition_play_count(600, Some((true, 0))).is_err());
        assert!(repetition_play_count(0, Some((true, 600))).is_err());
        assert_eq!(repetition_play_count(u64::MAX - 1, Some((true, 1))).unwrap(), u64::MAX - 1);
        assert_eq!(repetition_play_count(u64::from(u32::MAX) + 1, Some((true, 1))).unwrap(), 4_294_967_296);
    }
}

#[cfg(test)]
mod sidecar_extent_tests {
    use super::*;

    #[test]
    // `4..3` is deliberately reversed: the resolver must reject it.
    #[allow(clippy::reversed_empty_ranges)]
    fn idat_extents_check_bounds_and_preserve_order() {
        let raw = b"abcdefgh";
        let ordered = [ExtentRange::WithLength(4..6), ExtentRange::WithLength(1..3)];
        assert_eq!(AvifParser::resolve_idat_extents(Some(raw), &ordered).unwrap().as_ref(), b"efbc");
        for bad in [ExtentRange::WithLength(7..9), ExtentRange::WithLength(4..3), ExtentRange::ToEnd(u64::MAX..)] {
            assert!(AvifParser::resolve_idat_extents(Some(raw), &[bad]).is_err());
        }
        assert!(AvifParser::resolve_idat_extents(None, &ordered).is_err());
        assert_eq!(AvifParser::resolve_idat_extents(Some(raw), &[ExtentRange::ToEnd(6..)]).unwrap().as_ref(), b"gh");
    }

    #[cfg(feature = "eager")]
    #[test]
    fn eager_track_metadata_resolves_all_extents_without_poster_idat() {
        let mut bytes = TryVec::new();
        bytes.extend_from_slice(b"abcdefgh").unwrap();
        let sidecars = TrackSidecars { idat: Some(bytes), ..TrackSidecars::default() };
        let mut extents = TryVec::new();
        extents.push(ResolvedExtent::Idat(ExtentRange::WithLength(4..6))).unwrap();
        extents.push(ResolvedExtent::Idat(ExtentRange::WithLength(1..3))).unwrap();
        let item = ItemExtents { extents: extents.as_slice().into(), ..ItemExtents::default() };
        let cfg = DecodeConfig::unlimited();
        let mut tracker = ResourceTracker::new(&cfg);
        assert_eq!(resolve_track_sidecar_eager(&item, &sidecars, &[], &mut tracker).unwrap(), b"efbc");
        let mut bytes = TryVec::new(); bytes.extend_from_slice(b"abcdefgh").unwrap();
        let mdat = MediaDataBox { offset: 100, data: bytes };
        let mut extents = TryVec::new();
        extents.push(ResolvedExtent::File(ExtentRange::WithLength(104..106))).unwrap();
        extents.push(ResolvedExtent::File(ExtentRange::ToEnd(106..))).unwrap();
        let item = ItemExtents { extents: extents.as_slice().into(), ..ItemExtents::default() };
        assert_eq!(resolve_track_sidecar_eager(&item, &sidecars, &[mdat], &mut tracker).unwrap(), b"efgh");
        assert!(resolve_track_sidecar_eager(&item, &sidecars, &[], &mut tracker).is_err());
    }

    #[cfg(feature = "eager")]
    #[test]
    fn eager_item_data_extractor_handles_20000_mdats_via_binary_search() {
        let mdat_count = 20_000u64;
        let mut mdats = TryVec::new();
        for i in 0..mdat_count {
            let mut data = TryVec::new();
            data.extend_from_slice(&[(i & 0xFF) as u8, 0xAA, 0xBB, 0xCC])
                .unwrap();
            mdats
                .push(MediaDataBox {
                    offset: 1_000 + i * 16,
                    data,
                })
                .unwrap();
        }
        // Reverse order to also verify `ItemDataExtractor::new` sorts cleanly.
        mdats.reverse();
        let cfg = DecodeConfig::unlimited();
        let mut tracker = ResourceTracker::new(&cfg);
        let mut extractor = ItemDataExtractor::new(&mut mdats, None);
        for probe in [0u64, 9_999, 15_432, 19_999] {
            let off = 1_000 + probe * 16;
            let mut out = TryVec::new();
            extractor
                .extract_single_mdat(&ExtentRange::WithLength(off + 1..off + 4), &mut out, &mut tracker)
                .unwrap();
            assert_eq!(out.as_slice(), &[0xAA, 0xBB, 0xCC]);

            let mut whole = TryVec::new();
            extractor
                .extract_single_mdat(&ExtentRange::ToEnd(off..), &mut whole, &mut tracker)
                .unwrap();
            assert_eq!(whole.as_slice(), &[(probe & 0xFF) as u8, 0xAA, 0xBB, 0xCC]);
        }
        let mut missing = TryVec::new();
        assert!(
            extractor
                .extract_single_mdat(&ExtentRange::WithLength(500..502), &mut missing, &mut tracker)
                .is_err()
        );
    }

    #[cfg(feature = "eager")]
    #[test]
    fn eager_shared_full_mdat_extent_does_not_drain_backing_mdat() {
        let mut data = TryVec::new();
        data.extend_from_slice(b"shared-av1-tile-payload").unwrap();
        let mut mdats = TryVec::new();
        mdats.push(MediaDataBox { offset: 256, data }).unwrap();

        let cfg = DecodeConfig::unlimited();
        let mut tracker = ResourceTracker::new(&cfg);
        let full_extent = ExtentRange::WithLength(256..256 + b"shared-av1-tile-payload".len() as u64);
        let mut extractor = ItemDataExtractor::new(&mut mdats, None);
        let mut tile0 = TryVec::new();
        let mut tile1 = TryVec::new();
        extractor.extract_single_mdat(&full_extent, &mut tile0, &mut tracker).unwrap();
        extractor.extract_single_mdat(&full_extent, &mut tile1, &mut tracker).unwrap();
        assert_eq!(tile0.as_slice(), b"shared-av1-tile-payload");
        assert_eq!(tile1.as_slice(), b"shared-av1-tile-payload");

        let to_end = ExtentRange::ToEnd(256..);
        let mut tile2 = TryVec::new();
        let mut tile3 = TryVec::new();
        extractor.extract_single_mdat(&to_end, &mut tile2, &mut tracker).unwrap();
        extractor.extract_single_mdat(&to_end, &mut tile3, &mut tracker).unwrap();
        assert_eq!(tile2.as_slice(), b"shared-av1-tile-payload");
        assert_eq!(tile3.as_slice(), b"shared-av1-tile-payload");
    }

    #[cfg(feature = "eager")]
    #[allow(deprecated)]
    #[test]
    fn eager_read_avif_decodes_grid_with_shared_full_mdat_extent() {
        let orig = include_bytes!("../tests/colors-animated-8bpc.avif");
        let parsed = AvifParser::from_bytes(orig).unwrap();
        let tile = parsed.primary_data().unwrap().into_owned();
        let tile_len = tile.len() as u32;

        // Build a minimal 1x2 grid AVIF where BOTH tile items (2 and 3) reference the exact
        // same full `mdat` extent.
        let mut idat_body = [0u8; 8];
        idat_body[0] = 0; // version
        idat_body[1] = 0; // flags (16-bit)
        idat_body[2] = 0; // rows_minus_one = 0 (1 row)
        idat_body[3] = 1; // cols_minus_one = 1 (2 cols)
        idat_body[4..6].copy_from_slice(&300u16.to_be_bytes());
        idat_body[6..8].copy_from_slice(&150u16.to_be_bytes());

        fn mk_box(tag: &[u8; 4], body: &[u8]) -> std::vec::Vec<u8> {
            let mut v = ((8 + body.len()) as u32).to_be_bytes().to_vec();
            v.extend_from_slice(tag);
            v.extend_from_slice(body);
            v
        }
        fn mk_full(tag: &[u8; 4], ver: u8, flags: u32, body: &[u8]) -> std::vec::Vec<u8> {
            let mut b = std::vec::Vec::with_capacity(4 + body.len());
            b.push(ver);
            b.extend_from_slice(&flags.to_be_bytes()[1..4]);
            b.extend_from_slice(body);
            mk_box(tag, &b)
        }
        let ftyp = mk_box(b"ftyp", b"avif\0\0\0\0avifmiaf");
        let hdlr = mk_full(b"hdlr", 0, 0, &[0, 0, 0, 0, b'p', b'i', b'c', b't', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let pitm = mk_full(b"pitm", 0, 0, &1u16.to_be_bytes());
        let infe1 = mk_full(b"infe", 2, 0, &[0, 1, 0, 0, b'g', b'r', b'i', b'd', 0]);
        let infe2 = mk_full(b"infe", 2, 0, &[0, 2, 0, 0, b'a', b'v', b'0', b'1', 0]);
        let infe3 = mk_full(b"infe", 2, 0, &[0, 3, 0, 0, b'a', b'v', b'0', b'1', 0]);
        let mut iinf_body = 3u16.to_be_bytes().to_vec();
        iinf_body.extend_from_slice(&infe1);
        iinf_body.extend_from_slice(&infe2);
        iinf_body.extend_from_slice(&infe3);
        let iinf = mk_full(b"iinf", 0, 0, &iinf_body);
        let dimg = mk_box(b"dimg", &[0, 1, 0, 2, 0, 2, 0, 3]);
        let iref = mk_full(b"iref", 0, 0, &dimg);
        let ispe_out = mk_full(b"ispe", 0, 0, &[&300u32.to_be_bytes()[..], &150u32.to_be_bytes()[..]].concat());
        let ispe_tile = mk_full(b"ispe", 0, 0, &[&150u32.to_be_bytes()[..], &150u32.to_be_bytes()[..]].concat());
        let av1c_box = mk_box(b"av1C", &[0x81, 0x04, 0x0C, 0x00]);
        let ipco = mk_box(b"ipco", &[ispe_out, ispe_tile, av1c_box].concat());
        let ipma = mk_full(b"ipma", 0, 0, &[0, 0, 0, 3, 0, 1, 1, 1, 0, 2, 2, 2, 0x83, 0, 3, 2, 2, 0x83]);
        let iprp = mk_box(b"iprp", &[ipco, ipma].concat());
        let idat = mk_box(b"idat", &idat_body);

        // Compute mdat payload offset cleanly: ftyp + meta(iloc fixed size 42 + 12 = 54) + 8
        let mk_iloc = |mdat_off: u32| {
            let mut body = std::vec::Vec::new();
            body.push(0x44); // offset_size=4, length_size=4
            body.push(0x00); // base_offset=0
            body.extend_from_slice(&3u16.to_be_bytes());
            // item 1 (idat)
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&1u16.to_be_bytes()); // construction_method = 1 (idat)
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&0u32.to_be_bytes());
            body.extend_from_slice(&(idat_body.len() as u32).to_be_bytes());
            // item 2 & 3 (both full mdat!)
            for id in [2u16, 3u16] {
                body.extend_from_slice(&id.to_be_bytes());
                body.extend_from_slice(&0u16.to_be_bytes());
                body.extend_from_slice(&0u16.to_be_bytes());
                body.extend_from_slice(&1u16.to_be_bytes());
                body.extend_from_slice(&mdat_off.to_be_bytes());
                body.extend_from_slice(&tile_len.to_be_bytes());
            }
            mk_full(b"iloc", 1, 0, &body)
        };
        let dummy_meta = mk_full(b"meta", 0, 0, &[hdlr.as_slice(), &pitm, &iinf, &iref, &mk_iloc(0), &iprp, &idat].concat());
        let mdat_off = (ftyp.len() + dummy_meta.len() + 8) as u32;
        let meta = mk_full(b"meta", 0, 0, &[hdlr.as_slice(), &pitm, &iinf, &iref, &mk_iloc(mdat_off), &iprp, &idat].concat());
        let mdat = mk_box(b"mdat", &tile);
        let avif = [ftyp, meta, mdat].concat();

        let eager = read_avif(&mut avif.as_slice()).expect("eager read_avif must not drain shared mdat");
        assert_eq!(eager.grid_tiles.len(), 2);
        assert_eq!(eager.grid_tiles[0].as_slice(), tile.as_slice());
        assert_eq!(eager.grid_tiles[1].as_slice(), tile.as_slice());

        // A shared full-mdat grid keeps `mdat` + `2` tile copies live simultaneously
        // (`3 * tile_len`), so a limit smaller than `3 * tile_len` MUST fail cleanly while
        // `3 * tile_len + 8` succeeds!
        let tight_fail = DecodeConfig::unlimited().with_peak_memory_limit(u64::from(tile_len) * 3 - 1);
        let err = read_avif_with_config(&mut avif.as_slice(), &tight_fail, &Unstoppable)
            .expect_err("eager shared-mdat grid must charge retained mdat + tile copies against peak_memory_limit");
        assert!(matches!(err.error(), Error::ResourceLimitExceeded(_)));

        let tight_ok = DecodeConfig::unlimited().with_peak_memory_limit(u64::from(tile_len) * 3 + 8);
        let ok = read_avif_with_config(&mut avif.as_slice(), &tight_ok, &Unstoppable)
            .expect("3 * tile_len + idat descriptor fits peak_memory_limit");
        assert_eq!(ok.grid_tiles.len(), 2);
    }

    #[cfg(feature = "eager")]
    #[allow(deprecated)]
    #[test]
    fn eager_pure_moov_animation_propagates_peak_memory_limit() {
        // Pure `moov`+`mdat` animation (no `meta` box): `read_avif_with_config` must
        // propagate `ResourceLimitExceeded` instead of logging and returning `Ok(None)`.
        let orig = include_bytes!("../tests/colors-animated-8bpc.avif");
        let parsed = AvifParser::from_bytes(orig).unwrap();
        let info = parsed.animation_info().unwrap();
        let frame_count = info.frame_count;
        let mut total_frame_bytes = 0u64;
        for i in 0..frame_count {
            total_frame_bytes += parsed.frame(i).unwrap().data.len() as u64;
        }

        // Replace any top-level `meta` box with a same-sized `free` box so `stco` offsets remain intact
        // while producing a pure `moov`+`mdat` stream.
        let mut pure_moov = orig.to_vec();
        let mut pos = 0usize;
        let mut mdat_payload_len = 0u64;
        let mut replaced_meta = false;
        while pos + 8 <= pure_moov.len() {
            let size = u32::from_be_bytes(pure_moov[pos..pos + 4].try_into().unwrap()) as usize;
            assert!(size >= 8 && pos + size <= pure_moov.len());
            let tag = &pure_moov[pos + 4..pos + 8];
            if tag == b"meta" {
                pure_moov[pos + 4..pos + 8].copy_from_slice(b"free");
                pure_moov[pos + 8..pos + size].fill(0);
                replaced_meta = true;
            } else if tag == b"mdat" {
                mdat_payload_len += (size - 8) as u64;
            }
            pos += size;
        }
        assert!(replaced_meta, "expected a top-level meta box to neutralize");
        assert!(total_frame_bytes > 0 && mdat_payload_len > 0);

        // `mdat` alone fits, while `mdat` + extracted animation frames exceeds this cap.
        let tight_limit = mdat_payload_len + total_frame_bytes - 1;
        let cfg_fail = DecodeConfig::unlimited().with_peak_memory_limit(tight_limit);
        let err = read_avif_with_config(&mut pure_moov.as_slice(), &cfg_fail, &Unstoppable)
            .expect_err("pure moov animation exceeding peak_memory_limit must fail, not return Ok");
        assert!(matches!(err.error(), Error::ResourceLimitExceeded(_)));

        // Also verify `extract_animation` directly with shared-mdat multi-frame overage.
        let mut mdat_data = TryVec::new();
        mdat_data.extend_from_slice(&[0xAAu8; 64]).unwrap();
        let mut mdats = TryVec::new();
        mdats.push(MediaDataBox { offset: 100, data: mdat_data }).unwrap();
        let mut sample_sizes = TryVec::new();
        let mut sample_offsets = TryVec::new();
        for _ in 0..4 {
            sample_sizes.push(64).unwrap();
            sample_offsets.push(100).unwrap();
        }
        let sample_table = SampleTable {
            time_to_sample: TryVec::new(),
            sample_sizes: SampleSizes::Variable(sample_sizes),
            sample_offsets,
            sync_samples: None,
        };
        let anim = ParsedAnimationData {
            color_timescale: 1000,
            color_sample_table: sample_table,
            alpha_timescale: None,
            alpha_sample_table: None,
            loop_count: 0,
            color_codec_config: TrackCodecConfig::default(),
            premultiplied_alpha: false,
            sidecars: TrackSidecars::default(),
        };

        // `mdat` (64 B) + 4 frame copies (256 B) = 320 B. Limit = 200 B must return Err!
        let cfg_fail_direct = DecodeConfig::unlimited().with_peak_memory_limit(200);
        let mut tracker = ResourceTracker::new(&cfg_fail_direct);
        tracker.reserve(64).unwrap();
        let mut context = AvifData::default();
        let err = extract_animation(anim, &mut mdats, &mut tracker, &mut context)
            .expect_err("pure moov animation exceeding peak_memory_limit must fail, not return Ok(None)");
        assert!(matches!(err.error(), Error::ResourceLimitExceeded(_)));
        assert!(context.animation.is_none());
    }

    #[cfg(feature = "eager")]
    #[allow(deprecated)]
    #[test]
    fn eager_animation_exif_strip_and_xmp_enforce_exact_peak_memory() {
        // Animation with an EXIF item (4-byte offset + 100-byte zero prefix + 12-byte TIFF = 116 B)
        // + 40-byte XMP item (`mdat` = 220 B).
        // Peak occurs while `raw` (116 B) + `stripped` (12 B) coexist (220 + 64 + 116 + 12 = 412 B),
        // and then `raw` is released before XMP (220 + 64 + 12 + 40 = 336 B).
        let mut mdat_bytes = TryVec::new();
        mdat_bytes.extend_from_slice(&[0u8; 64]).unwrap(); // frame 0 at 100..164
        mdat_bytes.extend_from_slice(&100u32.to_be_bytes()).unwrap(); // exif offset=100 at 164..280
        mdat_bytes.extend_from_slice(&[0x11u8; 100]).unwrap();
        mdat_bytes.extend_from_slice(b"MM\x00*\x00\x00\x00\x08\x00\x00\x00\x00").unwrap(); // 12 B TIFF (268..280)
        mdat_bytes.extend_from_slice(&[0x22u8; 40]).unwrap(); // XMP at 280..320
        assert_eq!(mdat_bytes.len(), 220);

        let build_anim = || {
            let mut mdat_data = TryVec::new();
            mdat_data.extend_from_slice(&mdat_bytes).unwrap();
            let mut mdats = TryVec::new();
            mdats.push(MediaDataBox { offset: 100, data: mdat_data }).unwrap();
            let mut sample_sizes = TryVec::new();
            let mut sample_offsets = TryVec::new();
            sample_sizes.push(64).unwrap();
            sample_offsets.push(100).unwrap();
            let sample_table = SampleTable {
                time_to_sample: TryVec::new(),
                sample_sizes: SampleSizes::Variable(sample_sizes),
                sample_offsets,
                sync_samples: None,
            };

            let mut exif_ext = TryVec::new();
            exif_ext
                .push(meta_graph::ResolvedExtent::File(ExtentRange::WithLength(164..280)))
                .unwrap();
            let mut xmp_ext = TryVec::new();
            xmp_ext
                .push(meta_graph::ResolvedExtent::File(ExtentRange::WithLength(280..320)))
                .unwrap();
            let sidecars = TrackSidecars {
                exif: Some(ItemExtents {
                    extents: exif_ext.as_slice().into(),
                    ..ItemExtents::default()
                }),
                xmp: Some(ItemExtents {
                    extents: xmp_ext.as_slice().into(),
                    ..ItemExtents::default()
                }),
                ..TrackSidecars::default()
            };

            let anim = ParsedAnimationData {
                color_timescale: 1000,
                color_sample_table: sample_table,
                alpha_timescale: None,
                alpha_sample_table: None,
                loop_count: 0,
                color_codec_config: TrackCodecConfig::default(),
                premultiplied_alpha: false,
                sidecars,
            };
            (anim, mdats)
        };

        // At 411 B, raw_exif(116) + stripped_exif(12) must reject BEFORE allocating stripped_exif!
        let cfg_fail = DecodeConfig::unlimited().with_peak_memory_limit(411);
        let (anim1, mut mdats1) = build_anim();
        let mut tracker1 = ResourceTracker::new(&cfg_fail);
        tracker1.reserve(220).unwrap();
        let mut ctx1 = AvifData::default();
        let err = extract_animation(anim1, &mut mdats1, &mut tracker1, &mut ctx1)
            .expect_err("raw_exif + stripped_exif coexistence must fail at 411 B");
        assert!(matches!(err.error(), Error::ResourceLimitExceeded(_)));

        // At 412 B, exact peak succeeds and produces exact-capacity stripped EXIF (no retained raw capacity).
        let cfg_ok = DecodeConfig::unlimited().with_peak_memory_limit(412);
        let (anim2, mut mdats2) = build_anim();
        let mut tracker2 = ResourceTracker::new(&cfg_ok);
        tracker2.reserve(220).unwrap();
        let mut ctx2 = AvifData::default();
        extract_animation(anim2, &mut mdats2, &mut tracker2, &mut ctx2)
            .expect("412 B fits exact peak and releases raw_exif before XMP");
        let anim_out = ctx2.animation.unwrap();
        assert_eq!(anim_out.exif.as_ref().unwrap().len(), 12);
        assert_eq!(anim_out.exif.as_ref().unwrap().capacity(), 12);
        assert_eq!(anim_out.xmp.as_ref().unwrap().len(), 40);

        // Also verify `AvifParser::strip_exif(Cow::Owned(..))` sheds leading prefix capacity.
        let stripped_owned = AvifParser::strip_exif(Cow::Owned(mdat_bytes[64..180].to_vec()))
            .unwrap()
            .into_owned();
        assert_eq!(stripped_owned.len(), 12);
        assert_eq!(stripped_owned.capacity(), 12);
    }

    #[cfg(feature = "eager")]
    #[allow(deprecated)]
    #[test]
    fn eager_oversized_stts_run_does_not_bypass_limits_or_oom() {
        let mut mdat_data = TryVec::new();
        mdat_data.extend_from_slice(&[0x5Au8; 64]).unwrap();
        let mut mdats = TryVec::new();
        mdats.push(MediaDataBox { offset: 100, data: mdat_data }).unwrap();
        let mut sample_sizes = TryVec::new();
        let mut sample_offsets = TryVec::new();
        for _ in 0..4 {
            sample_sizes.push(64).unwrap();
            sample_offsets.push(100).unwrap();
        }
        let mut stts = TryVec::new();
        stts.push(TimeToSampleEntry { sample_count: 0, sample_delta: 999 }).unwrap();
        stts.push(TimeToSampleEntry { sample_count: u32::MAX, sample_delta: 33 }).unwrap();
        let sample_table = SampleTable {
            time_to_sample: stts,
            sample_sizes: SampleSizes::Variable(sample_sizes),
            sample_offsets,
            sync_samples: None,
        };

        // `max_animation_frames(2)` must reject in O(1) without expanding u32::MAX entries.
        let cfg_frames = DecodeConfig::unlimited().with_max_animation_frames(2);
        let mut tracker_frames = ResourceTracker::new(&cfg_frames);
        let err_frames = extract_animation_frames(&sample_table, 1000, &mut mdats, &mut tracker_frames)
            .expect_err("oversized stts run must not bypass max_animation_frames");
        assert!(matches!(err_frames.error(), Error::ResourceLimitExceeded(_)));

        // Tight `peak_memory_limit` also rejects immediately in O(1) without expanding stts.
        let cfg_mem = DecodeConfig::unlimited().with_peak_memory_limit(199);
        let mut tracker_mem = ResourceTracker::new(&cfg_mem);
        tracker_mem.reserve(64).unwrap();
        let err_mem = extract_animation_frames(&sample_table, 1000, &mut mdats, &mut tracker_mem)
            .expect_err("oversized stts run must enforce peak_memory_limit");
        assert!(matches!(err_mem.error(), Error::ResourceLimitExceeded(_)));

        // Sufficient budget extracts all 4 frames with `duration_ms == 33` in O(1) extra memory.
        let cfg_ok = DecodeConfig::unlimited().with_peak_memory_limit(64 + 4 * 64);
        let mut tracker_ok = ResourceTracker::new(&cfg_ok);
        tracker_ok.reserve(64).unwrap();
        let frames = extract_animation_frames(&sample_table, 1000, &mut mdats, &mut tracker_ok).unwrap();
        assert_eq!(frames.len(), 4);
        assert!(frames.iter().all(|f| f.duration_ms == 33 && f.data.len() == 64));
    }

    #[test]
    fn seekable_animation_exif_enforces_combined_live_limit() {
        let orig = include_bytes!("../tests/colors-animated-8bpc.avif").to_vec();
        let parsed = AvifParser::from_bytes(&orig).unwrap();
        let mdat_off = parsed.mdat_bounds[0].offset;
        let mdat_len = parsed.mdat_bounds[0].length;
        assert!(mdat_len >= 200, "test fixture mdat too small: {mdat_len}");

        // Overwrite the first 200 bytes inside the existing `mdat` payload with a 2-extent
        // AVIF EXIF payload: 120-byte extent (4-byte offset=100 + 116 padding bytes)
        // followed by 80-byte extent (TIFF bytes), total `raw_len = 200`, `stripped_len = 96`,
        // combined live peak = `296` (each extent alone <= 120 B!).
        let mut buf = orig;
        let off = mdat_off as usize;
        buf[off..off + 4].copy_from_slice(&100u32.to_be_bytes());
        buf[off + 4..off + 104].fill(0x11);
        buf[off + 104..off + 200].fill(0x5A);

        let mut exif_ext = TryVec::new();
        exif_ext
            .push(meta_graph::ResolvedExtent::File(ExtentRange::WithLength(
                mdat_off..mdat_off + 120,
            )))
            .unwrap();
        exif_ext
            .push(meta_graph::ResolvedExtent::File(ExtentRange::WithLength(
                mdat_off + 120..mdat_off + 200,
            )))
            .unwrap();
        let exif_item = ItemExtents {
            extents: exif_ext.as_slice().into(),
            ..ItemExtents::default()
        };

        let unlimited = DecodeConfig::unlimited();
        // 199 B rejects combined 2-extent assembly (even though individual chunks are 120 B & 80 B).
        let mut s_assemble =
            SeekableAnimationParser::new(std::io::Cursor::new(buf.as_slice()), &unlimited, &Unstoppable)
                .unwrap();
        s_assemble.peak_memory_limit = Some(199);
        s_assemble.animation_data.sidecars.exif = Some(exif_item.clone());
        let err_assemble = s_assemble.animation_exif().unwrap().unwrap_err();
        assert!(matches!(err_assemble.error(), Error::ResourceLimitExceeded(_)));

        // 295 B fits `raw` (200 B), but MUST reject before `strip_exif` allocates `stripped` (96 B).
        let mut s_strip =
            SeekableAnimationParser::new(std::io::Cursor::new(buf.as_slice()), &unlimited, &Unstoppable)
                .unwrap();
        s_strip.peak_memory_limit = Some(295);
        s_strip.animation_data.sidecars.exif = Some(exif_item.clone());
        let err_strip = s_strip.animation_exif().unwrap().unwrap_err();
        assert!(matches!(err_strip.error(), Error::ResourceLimitExceeded(_)));

        // 296 B fits `raw + stripped` cleanly and returns exact stripped TIFF payload.
        let mut s_ok =
            SeekableAnimationParser::new(std::io::Cursor::new(buf.as_slice()), &unlimited, &Unstoppable)
                .unwrap();
        s_ok.peak_memory_limit = Some(296);
        s_ok.animation_data.sidecars.exif = Some(exif_item);
        let tiff = s_ok.animation_exif().unwrap().unwrap();
        assert_eq!(tiff.len(), 96);
        assert!(tiff.iter().all(|&b| b == 0x5A));
    }

    #[test]
    fn seekable_animation_exif_includes_retained_idat_in_live_limit() {
        use fallible_collections::TryClone as _;

        let orig = include_bytes!("../tests/colors-animated-8bpc.avif");
        let unlimited = DecodeConfig::unlimited();

        // 100 KiB retained `idat` holding a 100 KiB EXIF item whose TIFF payload is 40 KiB
        // (4-byte offset = 60 KiB - 4 + 40 KiB TIFF):
        // live memory during assembly = 100 + 100 = 200 KiB;
        // live memory during `strip_exif` = 100 + 100 + 40 = 240 KiB.
        const KIB: usize = 1024;
        let idat_len = 100 * KIB;
        let prefix_len = 60 * KIB - 4;
        let tiff_len = 40 * KIB;
        let mut idat_buf = TryVec::new();
        idat_buf.reserve(idat_len).unwrap();
        idat_buf.extend_from_slice(&u32::try_from(prefix_len).unwrap().to_be_bytes()).unwrap();
        idat_buf.resize_with(4 + prefix_len, || 0x22).unwrap();
        idat_buf.resize_with(idat_len, || 0x7E).unwrap();

        let mut exif_ext = TryVec::new();
        exif_ext
            .push(meta_graph::ResolvedExtent::Idat(ExtentRange::WithLength(
                0..idat_len as u64,
            )))
            .unwrap();
        let exif_item = ItemExtents {
            extents: exif_ext.as_slice().into(),
            ..ItemExtents::default()
        };

        // 150 KiB MUST reject (`idat` 100 KiB + `raw` 100 KiB = 200 KiB > 150 KiB).
        let mut s_150 =
            SeekableAnimationParser::new(std::io::Cursor::new(&orig[..]), &unlimited, &Unstoppable)
                .unwrap();
        s_150.animation_data.sidecars.idat = Some(idat_buf.try_clone().unwrap());
        s_150.animation_data.sidecars.exif = Some(exif_item.clone());
        s_150.peak_memory_limit = Some((150 * KIB) as u64);
        assert!(matches!(
            s_150.animation_exif().unwrap().unwrap_err().error(),
            Error::ResourceLimitExceeded(_)
        ));

        // 239 KiB fits assembly (`200 KiB`), MUST reject `strip_exif` (`240 KiB > 239 KiB`).
        let mut s_239 =
            SeekableAnimationParser::new(std::io::Cursor::new(&orig[..]), &unlimited, &Unstoppable)
                .unwrap();
        s_239.animation_data.sidecars.idat = Some(idat_buf.try_clone().unwrap());
        s_239.animation_data.sidecars.exif = Some(exif_item.clone());
        s_239.peak_memory_limit = Some((239 * KIB) as u64);
        assert!(matches!(
            s_239.animation_exif().unwrap().unwrap_err().error(),
            Error::ResourceLimitExceeded(_)
        ));

        // 240 KiB fits all three buffers (`idat` + `raw` + `stripped`) cleanly.
        let mut s_240 =
            SeekableAnimationParser::new(std::io::Cursor::new(&orig[..]), &unlimited, &Unstoppable)
                .unwrap();
        s_240.animation_data.sidecars.idat = Some(idat_buf);
        s_240.animation_data.sidecars.exif = Some(exif_item);
        s_240.peak_memory_limit = Some((240 * KIB) as u64);
        let tiff = s_240.animation_exif().unwrap().unwrap();
        assert_eq!(tiff.len(), tiff_len);
        assert!(tiff.iter().all(|&b| b == 0x7E));
    }

    #[test]
    fn seekable_animation_constructor_charges_moov_plus_idat_peak() {
        const KIB: usize = 1024;
        let orig = include_bytes!("../tests/colors-animated-8bpc.avif");

        // Locate top-level `moov` and its first `trak` box in the fixture.
        let mut pos = 0usize;
        let mut moov_start = 0usize;
        let mut moov_end = 0usize;
        while pos + 8 <= orig.len() {
            let sz = u32::from_be_bytes(orig[pos..pos + 4].try_into().unwrap()) as usize;
            if &orig[pos + 4..pos + 8] == b"moov" {
                moov_start = pos;
                moov_end = pos + sz;
                break;
            }
            pos += sz;
        }
        assert!(moov_end > moov_start);

        let mut moov_payload = orig[moov_start + 8..moov_end].to_vec();
        // Append a synthetic track `meta` box containing `hdlr("pict")`, `iinf`, and a 100 KiB `idat`,
        // plus a `free` pad so total `moov` payload is ~120 KiB while retaining original `trak`.
        let idat_payload_len = 100 * KIB;
        let idat_box = {
            let mut v = std::vec::Vec::with_capacity(8 + idat_payload_len);
            v.extend_from_slice(&u32::try_from(8 + idat_payload_len).unwrap().to_be_bytes());
            v.extend_from_slice(b"idat");
            v.resize(8 + idat_payload_len, 0x5Au8);
            v
        };
        let hdlr_box = {
            let payload: [u8; 25] = [
                0, 0, 0, 0, // version + flags
                0, 0, 0, 0, // pre_defined
                b'p', b'i', b'c', b't', // handler_type
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // reserved
                0, // empty name
            ];
            let mut v = std::vec::Vec::new();
            v.extend_from_slice(&u32::try_from(8 + payload.len()).unwrap().to_be_bytes());
            v.extend_from_slice(b"hdlr");
            v.extend_from_slice(&payload);
            v
        };
        let iinf_box = {
            let payload = [0u8, 0, 0, 0, 0, 0]; // version=0, flags=0, entry_count=0
            let mut v = std::vec::Vec::new();
            v.extend_from_slice(&u32::try_from(8 + payload.len()).unwrap().to_be_bytes());
            v.extend_from_slice(b"iinf");
            v.extend_from_slice(&payload);
            v
        };
        let iloc_box = {
            let payload = [0u8, 0, 0, 0, 0, 0, 0, 0]; // version=0, flags=0, sizes=0, item_count=0
            let mut v = std::vec::Vec::new();
            v.extend_from_slice(&u32::try_from(8 + payload.len()).unwrap().to_be_bytes());
            v.extend_from_slice(b"iloc");
            v.extend_from_slice(&payload);
            v
        };
        let track_meta_box = {
            let inner_len = 4 + hdlr_box.len() + iinf_box.len() + iloc_box.len() + idat_box.len();
            let mut v = std::vec::Vec::with_capacity(8 + inner_len);
            v.extend_from_slice(&u32::try_from(8 + inner_len).unwrap().to_be_bytes());
            v.extend_from_slice(b"meta");
            v.extend_from_slice(&[0u8; 4]); // FullBox header
            v.extend_from_slice(&hdlr_box);
            v.extend_from_slice(&iinf_box);
            v.extend_from_slice(&iloc_box);
            v.extend_from_slice(&idat_box);
            v
        };

        // Splice `track_meta_box` + `free` box inside the existing `trak` box so `moov` payload
        // reaches 120 KiB while holding a 100 KiB `idat`.
        let mut inner_pos = 0usize;
        let mut trak_start = 0usize;
        let mut trak_end = 0usize;
        while inner_pos + 8 <= moov_payload.len() {
            let sz = u32::from_be_bytes(moov_payload[inner_pos..inner_pos + 4].try_into().unwrap())
                as usize;
            if &moov_payload[inner_pos + 4..inner_pos + 8] == b"trak" {
                trak_start = inner_pos;
                trak_end = inner_pos + sz;
                break;
            }
            inner_pos += sz;
        }
        assert!(trak_end > trak_start);

        let target_moov_payload_len = 120 * KIB;
        let extra_pad_len = target_moov_payload_len - moov_payload.len() - track_meta_box.len();
        assert!(extra_pad_len >= 8);
        let free_pad = {
            let mut v = std::vec::Vec::with_capacity(extra_pad_len);
            v.extend_from_slice(&u32::try_from(extra_pad_len).unwrap().to_be_bytes());
            v.extend_from_slice(b"free");
            v.resize(extra_pad_len, 0);
            v
        };

        let mut new_trak = moov_payload[trak_start..trak_end].to_vec();
        new_trak.extend_from_slice(&track_meta_box);
        new_trak.extend_from_slice(&free_pad);
        let new_trak_len = u32::try_from(new_trak.len()).unwrap();
        new_trak[..4].copy_from_slice(&new_trak_len.to_be_bytes());

        let mut new_moov_payload = std::vec::Vec::with_capacity(target_moov_payload_len);
        new_moov_payload.extend_from_slice(&moov_payload[..trak_start]);
        new_moov_payload.extend_from_slice(&new_trak);
        new_moov_payload.extend_from_slice(&moov_payload[trak_end..]);
        moov_payload = new_moov_payload;
        assert_eq!(moov_payload.len(), target_moov_payload_len);

        let mut avif = std::vec::Vec::new();
        avif.extend_from_slice(&orig[..moov_start]);
        avif.extend_from_slice(&u32::try_from(8 + moov_payload.len()).unwrap().to_be_bytes());
        avif.extend_from_slice(b"moov");
        avif.extend_from_slice(&moov_payload);
        // Append trailing mdat after moov (keeping it before any original meta is irrelevant for SeekableAnimationParser).
        avif.extend_from_slice(&orig[moov_end..]);

        // Live peak during `SeekableAnimationParser::new` is `120 KiB (moov) + 100 KiB (idat) = 220 KiB`:
        // 150 KiB and 219 KiB MUST reject (`ResourceLimitExceeded`), while 220 KiB MUST succeed.
        for limit in [150 * KIB, 219 * KIB] {
            let cfg_fail = DecodeConfig::unlimited().with_peak_memory_limit(limit as u64);
            let err = match SeekableAnimationParser::new(
                std::io::Cursor::new(&avif[..]),
                &cfg_fail,
                &Unstoppable,
            ) {
                Ok(_) => panic!("expected moov + idat peak to reject at {limit} bytes"),
                Err(e) => e,
            };
            assert!(matches!(err.error(), Error::ResourceLimitExceeded(_)));
        }

        let cfg_ok =
            DecodeConfig::unlimited().with_peak_memory_limit((220 * KIB) as u64);
        let parsed_ok =
            SeekableAnimationParser::new(std::io::Cursor::new(&avif[..]), &cfg_ok, &Unstoppable)
                .expect("220 KiB fits moov (120 KiB) + idat (100 KiB)");
        let idat_retained = parsed_ok.animation_data.sidecars.idat.unwrap();
        assert_eq!(idat_retained.len(), idat_payload_len);
    }

    #[test]
    fn read_into_try_vec_with_exact_cap_never_doubles_past_limit() {
        // Simulates `idat` exceeding an arbitrary smaller prealloc threshold: passing the full
        // `limit` as `prealloc_cap` reserves `exact == len` without `read_to_end`'s 2x doubling.
        let payload = vec![0xA5u8; 1024];
        let mut slice = payload.as_slice();
        let tmp = &mut OffsetReader::new(&mut slice);
        let mut src = BMFFBox {
            head: RawBoxHeader { name: BoxType::ItemDataBox, size: 1024, offset: 0, uuid: None },
            content: <_ as Read>::take(tmp as &mut dyn BoxRead, 1024),
        };
        let buf = src.read_into_vec_with_prealloc(1024).unwrap();
        assert_eq!(buf.len(), 1024);
        assert_eq!(buf.capacity(), 1024);
    }

    #[test]
    fn read_into_vec_with_prealloc_retries_eintr() {
        struct InterruptedReader<'a> {
            data: &'a [u8],
            pos: usize,
            reads: usize,
        }
        impl Read for InterruptedReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                if self.reads % 2 == 1 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "transient eintr",
                    ));
                }
                let rem = &self.data[self.pos..];
                let n = rem.len().min(buf.len()).min(128);
                buf[..n].copy_from_slice(&rem[..n]);
                self.pos += n;
                Ok(n)
            }
        }
        let payload: std::vec::Vec<u8> = (0..1024).map(|i| (i & 0xFF) as u8).collect();
        let mut inner = InterruptedReader { data: &payload, pos: 0, reads: 0 };
        let tmp = &mut OffsetReader::new(&mut inner);
        let mut src = BMFFBox {
            head: RawBoxHeader { name: BoxType::ItemDataBox, size: 1024, offset: 0, uuid: None },
            content: <_ as Read>::take(tmp as &mut dyn BoxRead, 1024),
        };
        let out = src.read_into_vec_with_prealloc(1024).unwrap();
        assert_eq!(out, payload);
        assert_eq!(out.capacity(), 1024);
    }

    #[test]
    fn seekable_animation_releases_idat_when_track_without_sample_table_returns_none() {
        const KIB: usize = 1024;
        let orig = include_bytes!("../tests/colors-animated-8bpc.avif");

        // Locate top-level `moov` and extract its existing `trak` box.
        let mut pos = 0usize;
        let mut moov_start = 0usize;
        let mut moov_end = 0usize;
        while pos + 8 <= orig.len() {
            let sz = u32::from_be_bytes(orig[pos..pos + 4].try_into().unwrap()) as usize;
            if &orig[pos + 4..pos + 8] == b"moov" {
                moov_start = pos;
                moov_end = pos + sz;
                break;
            }
            pos += sz;
        }
        let orig_moov = &orig[moov_start + 8..moov_end];
        let mut inner_pos = 0usize;
        let mut trak_start = 0usize;
        let mut trak_end = 0usize;
        while inner_pos + 8 <= orig_moov.len() {
            let sz =
                u32::from_be_bytes(orig_moov[inner_pos..inner_pos + 4].try_into().unwrap())
                    as usize;
            if &orig_moov[inner_pos + 4..inner_pos + 8] == b"trak" {
                trak_start = inner_pos;
                trak_end = inner_pos + sz;
                break;
            }
            inner_pos += sz;
        }
        let orig_trak = &orig_moov[trak_start..trak_end];

        let make_track_meta = |idat_len: usize| -> std::vec::Vec<u8> {
            let mut idat_box = std::vec::Vec::with_capacity(8 + idat_len);
            idat_box.extend_from_slice(&u32::try_from(8 + idat_len).unwrap().to_be_bytes());
            idat_box.extend_from_slice(b"idat");
            idat_box.resize(8 + idat_len, 0x3Cu8);

            let hdlr_payload: [u8; 25] = [
                0, 0, 0, 0, 0, 0, 0, 0, b'p', b'i', b'c', b't', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0,
            ];
            let mut hdlr = std::vec::Vec::new();
            hdlr.extend_from_slice(&u32::try_from(8 + hdlr_payload.len()).unwrap().to_be_bytes());
            hdlr.extend_from_slice(b"hdlr");
            hdlr.extend_from_slice(&hdlr_payload);

            let mut iinf = std::vec::Vec::new();
            iinf.extend_from_slice(&14u32.to_be_bytes());
            iinf.extend_from_slice(b"iinf");
            iinf.extend_from_slice(&[0u8; 6]);

            let mut iloc = std::vec::Vec::new();
            iloc.extend_from_slice(&16u32.to_be_bytes());
            iloc.extend_from_slice(b"iloc");
            iloc.extend_from_slice(&[0u8; 8]);

            let inner_len = 4 + hdlr.len() + iinf.len() + iloc.len() + idat_box.len();
            let mut meta = std::vec::Vec::with_capacity(8 + inner_len);
            meta.extend_from_slice(&u32::try_from(8 + inner_len).unwrap().to_be_bytes());
            meta.extend_from_slice(b"meta");
            meta.extend_from_slice(&[0u8; 4]);
            meta.extend_from_slice(&hdlr);
            meta.extend_from_slice(&iinf);
            meta.extend_from_slice(&iloc);
            meta.extend_from_slice(&idat_box);
            meta
        };

        // Track 1: `meta` with 100 KiB `idat` and NO `mdia`/`stbl` -> `read_trak` returns `Ok(None)`
        // and MUST release its 100 KiB `idat` reservation before Track 2 is parsed.
        let trak1_meta = make_track_meta(100 * KIB);
        let mut trak1 = std::vec::Vec::with_capacity(8 + trak1_meta.len());
        trak1.extend_from_slice(&u32::try_from(8 + trak1_meta.len()).unwrap().to_be_bytes());
        trak1.extend_from_slice(b"trak");
        trak1.extend_from_slice(&trak1_meta);

        // Track 2: original valid track + `meta` with 100 KiB `idat`.
        let trak2_meta = make_track_meta(100 * KIB);
        let mut trak2 = std::vec::Vec::with_capacity(orig_trak.len() + trak2_meta.len());
        trak2.extend_from_slice(orig_trak);
        trak2.extend_from_slice(&trak2_meta);
        let trak2_len = u32::try_from(trak2.len()).unwrap();
        trak2[..4].copy_from_slice(&trak2_len.to_be_bytes());

        let mut moov_payload = std::vec::Vec::new();
        moov_payload.extend_from_slice(&orig_moov[..trak_start]);
        moov_payload.extend_from_slice(&trak1);
        moov_payload.extend_from_slice(&trak2);
        moov_payload.extend_from_slice(&orig_moov[trak_end..]);
        let moov_len = moov_payload.len() as u64;

        let mut avif = std::vec::Vec::new();
        avif.extend_from_slice(&orig[..moov_start]);
        avif.extend_from_slice(&u32::try_from(8 + moov_payload.len()).unwrap().to_be_bytes());
        avif.extend_from_slice(b"moov");
        avif.extend_from_slice(&moov_payload);
        avif.extend_from_slice(&orig[moov_end..]);

        // Peak with proper Track 1 release is `moov_len + 100 KiB` (NOT `moov_len + 200 KiB`).
        let cap_exact = moov_len + (100 * KIB) as u64;
        let cfg_ok = DecodeConfig::unlimited().with_peak_memory_limit(cap_exact);
        SeekableAnimationParser::new(std::io::Cursor::new(&avif[..]), &cfg_ok, &Unstoppable)
            .expect("released track-1 idat must allow track-2 idat within moov + 100 KiB");

        let cfg_fail = DecodeConfig::unlimited().with_peak_memory_limit(cap_exact - 1);
        let err = match SeekableAnimationParser::new(
            std::io::Cursor::new(&avif[..]),
            &cfg_fail,
            &Unstoppable,
        ) {
            Ok(_) => panic!("expected moov + 100 KiB - 1 to reject"),
            Err(e) => e,
        };
        assert!(matches!(err.error(), Error::ResourceLimitExceeded(_)));
    }

    #[test]
    fn missing_optional_sidecar_iloc_skips_exif_and_xmp_gracefully() {
        let orig = include_bytes!("../tests/colors-animated-8bpc-alpha-exif-xmp.avif");
        let parsed = AvifParser::from_bytes(orig).unwrap();
        assert!(parsed.exif().is_some());
        assert!(parsed.xmp().is_some());

        let meta_start = orig.windows(4).position(|w| w == b"meta").unwrap();
        let iloc_rel = orig[meta_start..].windows(4).position(|w| w == b"iloc").unwrap();
        let iloc_box_start = meta_start + iloc_rel - 4;
        let iloc_box_len =
            u32::from_be_bytes(orig[iloc_box_start..iloc_box_start + 4].try_into().unwrap())
                as usize;

        // Parse iloc entry item_ids in meta and reassign Exif/XMP item_ids inside iloc
        // so iref/iinf still describe those optional sidecars, but iloc omits them.
        let mut mutated = orig.to_vec();
        let meta = read_avif_meta_scoped_from_slice(&orig[meta_start - 4..]);
        let mut sidecar_ids = std::vec::Vec::new();
        for iref in &meta.item_references {
            if iref.to_item_id == meta.primary_item_id
                && iref.item_type == b"cdsc"
                && let Some(info) = meta
                    .item_infos
                    .iter()
                    .find(|i| i.item_id == iref.from_item_id)
                && (info.item_type == b"Exif" || info.is_xmp)
            {
                sidecar_ids.push(iref.from_item_id as u16);
            }
        }
        assert_eq!(sidecar_ids.len(), 2, "expected Exif and XMP cdsc items");

        // Walk iloc items directly and replace matching item_ids.
        let iloc = &mut mutated[iloc_box_start + 8..iloc_box_start + iloc_box_len];
        let version = iloc[0];
        let offset_size = (iloc[4] >> 4) as usize;
        let length_size = (iloc[4] & 0x0f) as usize;
        let base_offset_size = (iloc[5] >> 4) as usize;
        let index_size = if version == 1 || version == 2 {
            (iloc[5] & 0x0f) as usize
        } else {
            0
        };
        let mut pos = 6usize;
        let item_count = if version < 2 {
            let c = u16::from_be_bytes([iloc[pos], iloc[pos + 1]]) as usize;
            pos += 2;
            c
        } else {
            let c = u32::from_be_bytes(iloc[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            c
        };
        for idx in 0..item_count {
            let id_len = if version < 2 { 2 } else { 4 };
            let item_id = if id_len == 2 {
                u16::from_be_bytes([iloc[pos], iloc[pos + 1]]) as u32
            } else {
                u32::from_be_bytes(iloc[pos..pos + 4].try_into().unwrap())
            };
            if sidecar_ids.contains(&(item_id as u16)) {
                let replacement = 0x7FF0u32 + idx as u32;
                if id_len == 2 {
                    iloc[pos..pos + 2].copy_from_slice(&(replacement as u16).to_be_bytes());
                } else {
                    iloc[pos..pos + 4].copy_from_slice(&replacement.to_be_bytes());
                }
            }
            pos += id_len;
            if version == 1 || version == 2 {
                pos += 2;
            }
            pos += 2 + base_offset_size;
            let extent_count = u16::from_be_bytes([iloc[pos], iloc[pos + 1]]) as usize;
            pos += 2;
            pos += extent_count * (index_size + offset_size + length_size);
        }

        let parser = AvifParser::from_bytes(&mutated).unwrap();
        assert!(parser.exif().is_none());
        assert!(parser.xmp().is_none());
        assert!(!parser.primary_data().unwrap().is_empty());

        let ftyp_start = orig.windows(4).position(|w| w == b"ftyp").unwrap() - 4;
        let ftyp_len =
            u32::from_be_bytes(orig[ftyp_start..ftyp_start + 4].try_into().unwrap()) as usize;
        let meta_box_start = meta_start - 4;
        let meta_box_len =
            u32::from_be_bytes(orig[meta_box_start..meta_box_start + 4].try_into().unwrap())
                as usize;
        let sparse = crate::SparseAvifMeta::parse(
            &mutated[ftyp_start + 8..ftyp_start + ftyp_len],
            &mutated[meta_box_start + 8..meta_box_start + meta_box_len],
            meta_box_start as u64,
            &crate::DecodeConfig::default(),
            &enough::Unstoppable,
        )
        .unwrap();
        assert!(sparse.exif_extents().is_none());
        assert!(sparse.xmp_extents().is_none());

        #[cfg(feature = "eager")]
        #[allow(deprecated)]
        {
            let mut reader = &mutated[..];
            let eager = crate::read_avif(&mut reader).unwrap();
            assert!(eager.exif.is_none());
            assert!(eager.xmp.is_none());
            assert!(!eager.primary_item.is_empty());
        }
    }

    fn read_avif_meta_scoped_from_slice(meta_box: &[u8]) -> crate::meta_graph::AvifInternalMeta {
        let len = u32::from_be_bytes(meta_box[0..4].try_into().unwrap()) as usize;
        let mut payload = &meta_box[8..len];
        let mut reader = OffsetReader::new(&mut payload);
        let payload_len = (len - 8) as u64;
        let mut bmff = BMFFBox {
            head: RawBoxHeader {
                name: BoxType::MetadataBox,
                size: len as u64,
                offset: 8,
                uuid: None,
            },
            content: <_ as Read>::take(&mut reader as &mut dyn BoxRead, payload_len),
        };
        meta_graph::read_avif_meta_scoped(&mut bmff, &ParseOptions::default(), false).unwrap()
    }

    #[test]
    fn buffered_multi_mdat_open_ended_extent_lookup_uses_binary_search() {
        let mut mdats = std::vec::Vec::with_capacity(20_000);
        for i in 0..20_000u64 {
            mdats.push(MdatBounds {
                offset: i * 100 + 8,
                length: 64,
            });
        }
        let anchor = 19_999 * 100 + 8;
        let to_end = ExtentRange::ToEnd((anchor + 10)..);
        assert_eq!(
            AvifParser::extent_byte_range_with(2_100_000, &mdats, &to_end).unwrap(),
            ((anchor + 10) as usize, (anchor + 64) as usize)
        );
        let bounded = ExtentRange::ToEndBounded {
            source_start: anchor,
            offset: anchor + 12,
            max_len: Some(20),
            required_end: anchor + 32,
        };
        assert_eq!(
            AvifParser::extent_byte_range_with(2_100_000, &mdats, &bounded).unwrap(),
            ((anchor + 12) as usize, (anchor + 32) as usize)
        );
        let escaped = ExtentRange::ToEndBounded {
            source_start: anchor,
            offset: anchor + 12,
            max_len: Some(53),
            required_end: anchor + 65,
        };
        assert!(AvifParser::extent_byte_range_with(2_100_000, &mdats, &escaped).is_err());

        // Real buffered multi-mdat AVIF (`ToEnd` extent in mdat #1 followed by mdat #2)
        // matches single-mdat primary data cleanly.
        let sample = include_bytes!("../tests/colors-animated-8bpc.avif");
        let parsed_ref = AvifParser::from_bytes(sample).unwrap();
        let expected_primary = parsed_ref.primary_data().unwrap().into_owned();

        let mk_box = |fourcc: &[u8; 4], payload: &[u8]| -> std::vec::Vec<u8> {
            let mut out = std::vec::Vec::with_capacity(8 + payload.len());
            out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            out.extend_from_slice(fourcc);
            out.extend_from_slice(payload);
            out
        };
        let mk_full = |fourcc: &[u8; 4], v: u8, payload: &[u8]| -> std::vec::Vec<u8> {
            let mut p = std::vec::Vec::with_capacity(4 + payload.len());
            p.push(v);
            p.extend_from_slice(&[0u8; 3]);
            p.extend_from_slice(payload);
            mk_box(fourcc, &p)
        };
        let ftyp = mk_box(b"ftyp", b"avif\0\0\0\0avifmif1");
        let hdlr = mk_full(
            b"hdlr",
            0,
            &[0, 0, 0, 0, b'p', b'i', b'c', b't', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        let pitm = mk_full(b"pitm", 0, &1u16.to_be_bytes());
        let infe = mk_full(b"infe", 2, &[0, 1, 0, 0, b'a', b'v', b'0', b'1', 0]);
        let iinf = mk_full(b"iinf", 0, &[&[0u8, 1][..], infe.as_slice()].concat());
        let av1c = parsed_ref.av1_config().unwrap();
        let ispe = mk_full(b"ispe", 0, &[0, 0, 0, 150, 0, 0, 0, 150]);
        let av1c_box = mk_box(
            b"av1C",
            &[
                0x81,
                (av1c.profile << 5) | av1c.level,
                (u8::from(av1c.bit_depth > 8) << 6) | 0x0C,
                0x00,
            ],
        );
        let ipco = mk_box(b"ipco", &[ispe, av1c_box].concat());
        let ipma = mk_full(b"ipma", 0, &[0, 0, 0, 1, 0, 1, 2, 0x01, 0x82]);
        let iprp = mk_box(b"iprp", &[ipco, ipma].concat());
        let build_meta = |mdat1_payload_off: u32| {
            // length_size = 0 (ToEnd!) pointing at mdat #1 payload
            let mut iloc_p = std::vec![0x40, 0x00, 0, 1];
            iloc_p.extend_from_slice(&1u16.to_be_bytes());
            iloc_p.extend_from_slice(&0u16.to_be_bytes());
            iloc_p.extend_from_slice(&0u16.to_be_bytes());
            iloc_p.extend_from_slice(&1u16.to_be_bytes());
            iloc_p.extend_from_slice(&mdat1_payload_off.to_be_bytes());
            let iloc = mk_full(b"iloc", 1, &iloc_p);
            mk_full(b"meta", 0, &[hdlr.clone(), pitm.clone(), iloc, iinf.clone(), iprp.clone()].concat())
        };
        let mdat0 = mk_box(b"mdat", b"FIRST_MDAT_NOISE");
        let mdat1_off = (ftyp.len() + build_meta(0).len() + mdat0.len() + 8) as u32;
        let mut avif = std::vec::Vec::new();
        avif.extend_from_slice(&ftyp);
        avif.extend_from_slice(&build_meta(mdat1_off));
        avif.extend_from_slice(&mdat0);
        avif.extend_from_slice(&mk_box(b"mdat", &expected_primary));
        avif.extend_from_slice(&mk_box(b"mdat", b"TRAILING_MDAT_NOISE"));

        let multi = AvifParser::from_bytes(&avif).unwrap();
        assert_eq!(multi.primary_data().unwrap().as_ref(), expected_primary.as_slice());
    }
}
