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
            u8::try_from(*color_primaries).map_or(ColorPrimaries::UNKNOWN, ColorPrimaries),
            u8::try_from(*transfer_characteristics)
                .map_or(TransferCharacteristics::UNKNOWN, TransferCharacteristics),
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
        }) => u8::try_from(*matrix_coefficients)
            .ok()
            .filter(|&mc| cicp_resolve::is_resolvable_hint(mc))
            .or(Some(cicp_resolve::AVIF_DEFAULT_MC)),
        _ => Some(cicp_resolve::AVIF_DEFAULT_MC),
    };
    cicp_resolve::resolve(matrix_coefficients.0, color_primaries.0, hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nclx_u16_overflow_does_not_truncate_to_identity_or_known_codes() {
        let nclx_identity_wrap = zenavif_parse::ColorInformation::Nclx {
            color_primaries: 0x0101,
            transfer_characteristics: 0x010D,
            matrix_coefficients: 0x0100,
            full_range: false,
        };
        let resolved = resolved_matrix_from_nclx(
            MatrixCoefficients::UNKNOWN,
            ColorPrimaries::BT709,
            Some(&nclx_identity_wrap),
        )
        .unwrap();
        assert_eq!(resolved, ResolvedMatrix::Bt601);

        let nclx_bt709_wrap = zenavif_parse::ColorInformation::Nclx {
            color_primaries: 0x0101,
            transfer_characteristics: 0x010D,
            matrix_coefficients: 0x0101,
            full_range: false,
        };
        let resolved_709 = resolved_matrix_from_nclx(
            MatrixCoefficients::UNKNOWN,
            ColorPrimaries::BT709,
            Some(&nclx_bt709_wrap),
        )
        .unwrap();
        assert_eq!(resolved_709, ResolvedMatrix::Bt601);

        let (cp, tc, icc) = color_fields_from_container(
            Some(&nclx_identity_wrap),
            None,
            ColorPrimaries::BT709,
            TransferCharacteristics::SRGB,
        );
        assert_eq!(cp, ColorPrimaries::UNKNOWN);
        assert_eq!(tc, TransferCharacteristics::UNKNOWN);
        assert!(icc.is_none());
    }
}
