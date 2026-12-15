//! Enum-to-enum CICP mapping between rav1d-safe's managed types, zenavif's
//! own [`crate::image`] types, and the conversion kernels' range type.
//!
//! Pure translation: no decoder state, no I/O, no math.

use crate::cicp_resolve::{self, ResolvedMatrix};
use crate::error::Result;
use crate::image::{
    ChromaSampling, ColorPrimaries, ColorRange, MatrixCoefficients, TransferCharacteristics,
};
use crate::yuv_convert::YuvRange;
use rav1d_safe::{ColorRange as Rav1dColorRange, PixelLayout};

/// Convert rav1d-safe ColorRange to zenavif
pub(crate) fn convert_color_range(range: Rav1dColorRange) -> ColorRange {
    match range {
        Rav1dColorRange::Limited => ColorRange::Limited,
        Rav1dColorRange::Full => ColorRange::Full,
    }
}

// The former `to_yuv_matrix` / `to_our_yuv_matrix` blind converters
// (`_ => Bt601` on identity/CL/ICtCp/unspecified — silent chroma
// corruption, imazen/zenavif#15) are replaced by
// `crate::cicp_resolve::resolve`, which resolves H.273 code points
// honestly (identity passthrough, hint for unspecified, derivation for
// MC=12/13, loud errors for unimplemented math).

/// Convert zenavif ColorRange to our YuvRange
pub(crate) fn to_our_yuv_range(cr: ColorRange) -> YuvRange {
    match cr {
        ColorRange::Limited => YuvRange::Limited,
        ColorRange::Full => YuvRange::Full,
    }
}

/// Convert rav1d-safe PixelLayout to zenavif ChromaSampling
pub(crate) fn convert_chroma_sampling(layout: PixelLayout) -> ChromaSampling {
    match layout {
        PixelLayout::I400 => ChromaSampling::Monochrome,
        PixelLayout::I420 => ChromaSampling::Cs420,
        PixelLayout::I422 => ChromaSampling::Cs422,
        PixelLayout::I444 => ChromaSampling::Cs444,
    }
}

/// Container `colr` precedence: `nclx` overrides bitstream primaries/transfer,
/// and any ICC profile is forwarded verbatim.
pub(crate) fn color_fields_from_container(
    nclx: Option<&zenavif_parse::ColorInformation>,
    colr: Option<&zenavif_parse::ColorInformation>,
    fallback_primaries: ColorPrimaries,
    fallback_transfer: TransferCharacteristics,
) -> (ColorPrimaries, TransferCharacteristics, Option<Vec<u8>>) {
    let (primaries, transfer) = match nclx {
        Some(zenavif_parse::ColorInformation::Nclx {
            color_primaries,
            transfer_characteristics,
            ..
        }) => (
            ColorPrimaries(*color_primaries as u8),
            TransferCharacteristics(*transfer_characteristics as u8),
        ),
        _ => (fallback_primaries, fallback_transfer),
    };
    let icc = match colr {
        Some(zenavif_parse::ColorInformation::IccProfile(icc)) => Some(icc.clone()),
        _ => None,
    };
    (primaries, transfer, icc)
}

/// Resolve the H.273 matrix for conversion using container `nclx` as the hint
/// when the bitstream matrix is unspecified/reserved.
pub(crate) fn resolved_matrix_from_nclx(
    matrix_coefficients: MatrixCoefficients,
    color_primaries: ColorPrimaries,
    nclx: Option<&zenavif_parse::ColorInformation>,
) -> Result<ResolvedMatrix> {
    let hint = match nclx {
        Some(zenavif_parse::ColorInformation::Nclx {
            matrix_coefficients,
            ..
        }) if cicp_resolve::is_resolvable_hint(*matrix_coefficients as u8) => {
            Some(*matrix_coefficients as u8)
        }
        _ => Some(cicp_resolve::AVIF_DEFAULT_MC),
    };
    cicp_resolve::resolve(matrix_coefficients.0, color_primaries.0, hint)
}
