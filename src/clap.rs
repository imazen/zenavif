//! Clean aperture (`clap`, ISO/IEC 14496-12 §12.1.4 / MIAF §7.3.6.7) validation
//! and pixel cropping.
//!
//! Per MIAF, `clap` is applied **before** `irot` and `imir`.

use crate::alloc_util::{AllocPref, vec_with_capacity};
use crate::error::{Error, Result};
use crate::image::ChromaSampling;
use enough::Stop;
use whereat::at;
use zenavif_parse::CleanAperture;
use zenpixels::PixelBuf;

/// Validated integer crop rectangle derived from an ISOBMFF `clap` box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CleanApertureCrop {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl CleanApertureCrop {
    /// Resolve exact integer crop coordinates from `clap` without rounding.
    ///
    /// When `chroma` is `Some(sampling)` (still images), enforces MIAF chroma
    /// subsampling alignment (even `x` for 4:2:0 / 4:2:2; even `y` for 4:2:0).
    /// When `chroma` is `None` (RGB-space animation adapter), skips subsampling
    /// parity checks.
    pub(crate) fn resolve(
        canvas_width: u32,
        canvas_height: u32,
        clap: CleanAperture,
        chroma: Option<ChromaSampling>,
    ) -> Result<Self> {
        let invalid = || at!(Error::InvalidParameters("invalid clean aperture".into()));
        if clap.width_d == 0 || clap.height_d == 0 || clap.horiz_off_d == 0 || clap.vert_off_d == 0
        {
            return Err(invalid());
        }
        if !clap.width_n.is_multiple_of(clap.width_d)
            || !clap.height_n.is_multiple_of(clap.height_d)
        {
            return Err(at!(Error::Unsupported(
                "fractional clean aperture requires resampling; exact integer clap required"
            )));
        }
        let width = clap.width_n / clap.width_d;
        let height = clap.height_n / clap.height_d;
        if width == 0 || height == 0 || width > canvas_width || height > canvas_height {
            return Err(invalid());
        }

        let origin = |canvas: u32, size: u32, offset_n: i32, offset_d: u32| -> Result<u32> {
            let numerator =
                i128::from(canvas - size) * i128::from(offset_d) + 2 * i128::from(offset_n);
            let denominator = 2 * i128::from(offset_d);
            if numerator < 0 {
                return Err(invalid());
            }
            if numerator % denominator != 0 {
                return Err(at!(Error::Unsupported(
                    "fractional clean aperture origin requires resampling"
                )));
            }
            let value = u32::try_from(numerator / denominator).map_err(|_| invalid())?;
            if value > canvas - size {
                return Err(invalid());
            }
            Ok(value)
        };

        let x = origin(canvas_width, width, clap.horiz_off_n, clap.horiz_off_d)?;
        let y = origin(canvas_height, height, clap.vert_off_n, clap.vert_off_d)?;

        if let Some(sampling) = chroma {
            match sampling {
                ChromaSampling::Cs420 => {
                    if !x.is_multiple_of(2) || !y.is_multiple_of(2) {
                        return Err(at!(Error::InvalidParameters(
                            "4:2:0 clean aperture crop origin must have even coordinates".into(),
                        )));
                    }
                }
                ChromaSampling::Cs422 => {
                    if !x.is_multiple_of(2) {
                        return Err(at!(Error::InvalidParameters(
                            "4:2:2 clean aperture crop x origin must be even".into(),
                        )));
                    }
                }
                ChromaSampling::Cs444 | ChromaSampling::Monochrome => {}
            }
        }

        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }

    /// Resolve an optional `clap` box if `apply` is enabled, returning `(cropped_w, cropped_h, crop)`.
    pub(crate) fn resolve_dims(
        canvas_width: u32,
        canvas_height: u32,
        clap: Option<CleanAperture>,
        chroma: ChromaSampling,
        apply: bool,
    ) -> Result<(u32, u32, Option<Self>)> {
        if !apply {
            return Ok((canvas_width, canvas_height, None));
        }
        let Some(clap) = clap else {
            return Ok((canvas_width, canvas_height, None));
        };
        let crop = Self::resolve(canvas_width, canvas_height, clap, Some(chroma))?;
        Ok((crop.width, crop.height, Some(crop)))
    }

    /// Crop `pixels` to this rectangle.
    pub(crate) fn apply(
        self,
        pixels: PixelBuf,
        alloc_pref: AllocPref,
        stop: &(impl Stop + ?Sized),
    ) -> Result<PixelBuf> {
        if self.width > pixels.width()
            || self.height > pixels.height()
            || self.x > pixels.width() - self.width
            || self.y > pixels.height() - self.height
        {
            return Err(at!(Error::InvalidParameters(
                "decoded frame is smaller than its clean aperture".into(),
            )));
        }
        if self.x == 0
            && self.y == 0
            && self.width == pixels.width()
            && self.height == pixels.height()
        {
            return Ok(pixels);
        }
        let descriptor = pixels.format().clone();
        let bpp = descriptor.layout().bytes_per_pixel();
        let row_bytes = (self.width as usize)
            .checked_mul(bpp)
            .ok_or_else(|| at!(Error::OutOfMemory))?;
        let len = row_bytes
            .checked_mul(self.height as usize)
            .ok_or_else(|| at!(Error::OutOfMemory))?;
        let mut data = vec_with_capacity(alloc_pref, true, len)?;
        let start = (self.x as usize)
            .checked_mul(bpp)
            .ok_or_else(|| at!(Error::OutOfMemory))?;
        let src = pixels.as_view();
        for y in self.y..self.y + self.height {
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
            data.extend_from_slice(&src.row(y)[start..start + row_bytes]);
        }
        PixelBuf::from_bytes(data, self.width, self.height, descriptor).map_err(|_| {
            at!(Error::InvalidParameters(
                "invalid clean aperture output buffer".into(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn miaf_chroma_alignment_checked_for_subsampled_stills() {
        // 16x16 canvas, 8x8 crop centered + offset -> odd x=3, odd y=3
        let odd_xy = CleanAperture {
            width_n: 8,
            width_d: 1,
            height_n: 8,
            height_d: 1,
            horiz_off_n: -1,
            horiz_off_d: 1,
            vert_off_n: -1,
            vert_off_d: 1,
        };
        assert!(CleanApertureCrop::resolve(16, 16, odd_xy, Some(ChromaSampling::Cs420)).is_err());
        assert!(CleanApertureCrop::resolve(16, 16, odd_xy, Some(ChromaSampling::Cs422)).is_err());
        let ok_444 =
            CleanApertureCrop::resolve(16, 16, odd_xy, Some(ChromaSampling::Cs444)).unwrap();
        assert_eq!(
            (ok_444.x, ok_444.y, ok_444.width, ok_444.height),
            (3, 3, 8, 8)
        );
        let ok_mono =
            CleanApertureCrop::resolve(16, 16, odd_xy, Some(ChromaSampling::Monochrome)).unwrap();
        assert_eq!(ok_mono, ok_444);

        // Even x=2, odd y=3: valid for 4:2:2, rejected for 4:2:0
        let even_x_odd_y = CleanAperture {
            horiz_off_n: -2,
            ..odd_xy
        };
        assert!(
            CleanApertureCrop::resolve(16, 16, even_x_odd_y, Some(ChromaSampling::Cs420)).is_err()
        );
        let ok_422 =
            CleanApertureCrop::resolve(16, 16, even_x_odd_y, Some(ChromaSampling::Cs422)).unwrap();
        assert_eq!((ok_422.x, ok_422.y), (2, 3));
    }

    #[test]
    fn resolve_dims_honors_apply_flag() {
        let clap = CleanAperture {
            width_n: 8,
            width_d: 1,
            height_n: 10,
            height_d: 1,
            horiz_off_n: 2,
            horiz_off_d: 1,
            vert_off_n: -6,
            vert_off_d: 1,
        };
        let (w, h, crop) =
            CleanApertureCrop::resolve_dims(12, 34, Some(clap), ChromaSampling::Cs420, true)
                .unwrap();
        assert_eq!((w, h), (8, 10));
        assert_eq!(
            crop,
            Some(CleanApertureCrop {
                x: 4,
                y: 6,
                width: 8,
                height: 10
            })
        );

        let (uw, uh, ucrop) =
            CleanApertureCrop::resolve_dims(12, 34, Some(clap), ChromaSampling::Cs420, false)
                .unwrap();
        assert_eq!((uw, uh, ucrop), (12, 34, None));
    }
}
