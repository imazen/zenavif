//! Shared `with_crop_hint` + `clap` + `OrientationHint` grid tile culling.
//!
//! Maps an output-space `crop_hint` rectangle backwards through baked EXIF
//! orientation (`irot`/`imir`) and `clap` offset into pre-transform coded grid
//! coordinates, computes the intersecting `(col, row)` tile rectangle, and
//! keeps un-decoded canvas areas zero-filled while preserving exact full canvas
//! dimensions.

use super::color::spec_for_source;
use super::seekable::finalize_strip;
use crate::clap::CleanApertureCrop;
use crate::convert::descriptor_with_cicp;
use crate::decoder_managed::grid::{check_grid_tile_uniformity, stitch_tile_row_window_into_view};
use crate::error::{Error, Result};
use crate::image::{ChromaSampling, ImageInfo as NativeImageInfo};
use whereat::at;
use zenpixels::{Orientation, PixelBuf, PixelFormat, PixelRect};

/// Resolved grid geometry and coded-space active rectangle before tile sizing.
#[derive(Clone, Copy, Debug)]
pub(super) struct GridCropPlan {
    pub(super) coded_w: u32,
    pub(super) coded_h: u32,
    pub(super) stored_w: u32,
    pub(super) stored_h: u32,
    pub(super) clap_crop: Option<CleanApertureCrop>,
    pub(super) has_any_crop: bool,
    /// Coded-space `[x0..x1) x [y0..y1)` region that needs tile decoding, or
    /// `None` when `crop_hint` has empty intersection with the output canvas.
    pub(super) active_coded_rect: Option<(u32, u32, u32, u32)>,
}

/// Subset of grid tiles `[row_start..row_end) x [col_start..col_end)` covering
/// [`GridCropPlan::active_coded_rect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GridTileSubset {
    pub(super) tile_w: u32,
    pub(super) tile_h: u32,
    pub(super) col_start: usize,
    pub(super) col_end: usize,
    pub(super) row_start: usize,
    pub(super) row_end: usize,
}

/// Map a rectangle `[ox0..ox1) x [oy0..oy1)` from post-orientation output space
/// back into pre-orientation stored space `(stored_w, stored_h)`.
pub(super) fn invert_orientation_rect(
    ox0: u32,
    oy0: u32,
    ox1: u32,
    oy1: u32,
    stored_w: u32,
    stored_h: u32,
    orientation: Orientation,
) -> (u32, u32, u32, u32) {
    match orientation {
        Orientation::Identity => (ox0, oy0, ox1, oy1),
        Orientation::FlipH => (stored_w - ox1, oy0, stored_w - ox0, oy1),
        Orientation::FlipV => (ox0, stored_h - oy1, ox1, stored_h - oy0),
        Orientation::Rotate180 => (
            stored_w - ox1,
            stored_h - oy1,
            stored_w - ox0,
            stored_h - oy0,
        ),
        Orientation::Transpose => (oy0, ox0, oy1, ox1),
        Orientation::Rotate90 => (oy0, stored_h - ox1, oy1, stored_h - ox0),
        Orientation::Rotate270 => (stored_w - oy1, ox0, stored_w - oy0, ox1),
        Orientation::Transverse => (
            stored_w - oy1,
            stored_h - ox1,
            stored_w - oy0,
            stored_h - ox0,
        ),
    }
}

impl GridCropPlan {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        coded_w: u32,
        coded_h: u32,
        clap: Option<zenavif_parse::CleanAperture>,
        chroma: ChromaSampling,
        apply_clean_aperture: bool,
        crop_hint: Option<PixelRect>,
        orientation_applied: Orientation,
        will_bake: bool,
    ) -> Result<Self> {
        Self::new_with_transforms(
            coded_w,
            coded_h,
            &[],
            clap,
            chroma,
            apply_clean_aperture,
            crop_hint,
            orientation_applied,
            will_bake,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_with_transforms(
        coded_w: u32,
        coded_h: u32,
        pre_transforms: &[zenavif_parse::ItemTransform],
        clap: Option<zenavif_parse::CleanAperture>,
        chroma: ChromaSampling,
        apply_clean_aperture: bool,
        crop_hint: Option<PixelRect>,
        orientation_applied: Orientation,
        will_bake: bool,
    ) -> Result<Self> {
        let mut stages: Vec<(u32, u32, u32, u32, Orientation)> =
            Vec::with_capacity(pre_transforms.len());
        let (mut cur_w, mut cur_h) = (coded_w, coded_h);
        let mut has_pre_clap = false;
        for tx in pre_transforms {
            let (cw, ch, tx_clap) = CleanApertureCrop::resolve_dims(
                cur_w,
                cur_h,
                tx.clean_aperture,
                chroma,
                apply_clean_aperture,
            )?;
            if tx_clap.is_some() {
                has_pre_clap = true;
            }
            let cx = tx_clap.map_or(0, |c| c.x);
            let cy = tx_clap.map_or(0, |c| c.y);
            let ori = crate::codec::orientation::avif_to_orientation(
                tx.rotation.as_ref(),
                tx.mirror.as_ref(),
            );
            stages.push((cw, ch, cx, cy, ori));
            (cur_w, cur_h) = ori.output_dimensions(cw, ch);
        }

        let (stored_w, stored_h, clap_crop) =
            CleanApertureCrop::resolve_dims(cur_w, cur_h, clap, chroma, apply_clean_aperture)?;
        let clap_x = clap_crop.map_or(0, |c| c.x);
        let clap_y = clap_crop.map_or(0, |c| c.y);
        let has_any_crop = has_pre_clap || clap_crop.is_some();

        let post_pre_rect = match crop_hint {
            None => Some((clap_x, clap_y, clap_x + stored_w, clap_y + stored_h)),
            Some(rect) => {
                let (out_w, out_h) = if will_bake {
                    orientation_applied.output_dimensions(stored_w, stored_h)
                } else {
                    (stored_w, stored_h)
                };
                let ox0 = rect.x.min(out_w);
                let oy0 = rect.y.min(out_h);
                let ox1 = rect.x.saturating_add(rect.width).min(out_w);
                let oy1 = rect.y.saturating_add(rect.height).min(out_h);
                if ox0 >= ox1 || oy0 >= oy1 {
                    None
                } else {
                    let (sx0, sy0, sx1, sy1) = if will_bake {
                        invert_orientation_rect(
                            ox0,
                            oy0,
                            ox1,
                            oy1,
                            stored_w,
                            stored_h,
                            orientation_applied,
                        )
                    } else {
                        (ox0, oy0, ox1, oy1)
                    };
                    Some((sx0 + clap_x, sy0 + clap_y, sx1 + clap_x, sy1 + clap_y))
                }
            }
        };

        let active_coded_rect = post_pre_rect.map(|(mut rx0, mut ry0, mut rx1, mut ry1)| {
            for &(cw, ch, cx, cy, ori) in stages.iter().rev() {
                (rx0, ry0, rx1, ry1) = invert_orientation_rect(rx0, ry0, rx1, ry1, cw, ch, ori);
                rx0 += cx;
                ry0 += cy;
                rx1 += cx;
                ry1 += cy;
            }
            (rx0, ry0, rx1, ry1)
        });

        Ok(Self {
            coded_w,
            coded_h,
            stored_w,
            stored_h,
            clap_crop,
            has_any_crop,
            active_coded_rect,
        })
    }

    /// Validate full grid coverage and compute the intersecting tile range.
    pub(super) fn tile_subset(
        &self,
        rows: usize,
        cols: usize,
        tile_w: u32,
        tile_h: u32,
    ) -> Result<GridTileSubset> {
        if tile_w == 0
            || tile_h == 0
            || (tile_w as usize).saturating_mul(cols) < self.coded_w as usize
            || (tile_h as usize).saturating_mul(rows) < self.coded_h as usize
        {
            return Err(at!(Error::Malformed(
                "grid tiles do not cover the declared output dimensions"
            )));
        }
        let Some((gx0, gy0, gx1, gy1)) = self.active_coded_rect else {
            return Ok(GridTileSubset {
                tile_w,
                tile_h,
                col_start: 0,
                col_end: 0,
                row_start: 0,
                row_end: 0,
            });
        };
        let col_start = ((gx0 / tile_w) as usize).min(cols);
        let col_end = (gx1.div_ceil(tile_w) as usize).min(cols);
        let row_start = ((gy0 / tile_h) as usize).min(rows);
        let row_end = (gy1.div_ceil(tile_h) as usize).min(rows);
        Ok(GridTileSubset {
            tile_w,
            tile_h,
            col_start,
            col_end,
            row_start,
            row_end,
        })
    }
}

/// Native per-tile / stitched-grid pixel descriptor (before `preferred` reduction)
/// derived from container metadata.
pub(super) fn grid_native_descriptor(
    probe_native: &NativeImageInfo,
    prefer_8bit: bool,
    source_color: &zencodec::decode::SourceColor,
) -> PixelFormat {
    let base = if probe_native.bit_depth > 8 && !prefer_8bit {
        PixelFormat::RGB16_SRGB
    } else {
        PixelFormat::RGB8_SRGB
    };
    let cicp = descriptor_with_cicp(&base, probe_native);
    spec_for_source(cicp, source_color)
}

/// Build one streaming grid row strip for either an un-decoded row (`tiles.is_empty()` -> zeroed)
/// or a sparsely decoded `[col_start..col_end)` slice, applying `clap` horizontal windowing
/// and `finalize_strip`.
#[expect(clippy::too_many_arguments, reason = "shared grid-row culled stitcher")]
pub(super) fn build_culled_grid_row_strip(
    tiles: Vec<PixelBuf>,
    subset: GridTileSubset,
    expected_tile: &mut Option<(u32, u32, PixelFormat)>,
    probe_native: &NativeImageInfo,
    prefer_8bit: bool,
    win_x: u32,
    out_w: u32,
    local_y0: u32,
    strip_h: u32,
    strip_target: Option<&PixelFormat>,
    source_color: &zencodec::decode::SourceColor,
) -> Result<PixelBuf> {
    for tile in &tiles {
        check_grid_tile_uniformity(expected_tile, tile)?;
        if tile.width() != subset.tile_w || tile.height() != subset.tile_h {
            return Err(at!(Error::Malformed(
                "grid tiles decoded to non-uniform dimensions"
            )));
        }
    }
    let native_desc = match tiles.first() {
        Some(t) => spec_for_source(descriptor_with_cicp(t.format(), probe_native), source_color),
        None => grid_native_descriptor(probe_native, prefer_8bit, source_color),
    };
    let bpp = native_desc.layout().bytes_per_pixel();
    let mut strip =
        PixelBuf::new(out_w, strip_h, native_desc).map_err(|_| at!(Error::OutOfMemory))?;
    if !tiles.is_empty() {
        let opt_tiles: Vec<Option<PixelBuf>> = tiles.into_iter().map(Some).collect();
        let mut sm = strip.as_view_mut();
        stitch_tile_row_window_into_view(
            &opt_tiles,
            subset.col_start,
            subset.tile_w as usize,
            &mut sm,
            win_x as usize,
            out_w as usize,
            local_y0 as usize,
            strip_h as usize,
            bpp,
        );
    }
    finalize_strip(strip, strip_target, source_color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zencodec::Orientation;
    use zenpixels::{PixelBuf, PixelFormat};

    /// Exhaustively verify `invert_orientation_rect` against
    /// `zenpixels_convert::apply_orientation` for all 8 orientations on an
    /// asymmetric 7x5 canvas.
    #[test]
    fn invert_orientation_rect_matches_apply_orientation_all_eight() {
        let stored_w = 7u32;
        let stored_h = 5u32;
        let mut src = PixelBuf::new(stored_w, stored_h, PixelFormat::RGBA8_SRGB).unwrap();
        {
            let mut v = src.as_view_mut();
            for y in 0..stored_h {
                for x in 0..stored_w {
                    let row = v.row_mut(y);
                    row[x as usize * 4] = x as u8;
                    row[x as usize * 4 + 1] = y as u8;
                    row[x as usize * 4 + 2] = 0xAA;
                    row[x as usize * 4 + 3] = 0xFF;
                }
            }
        }

        for orientation in [
            Orientation::Identity,
            Orientation::FlipH,
            Orientation::FlipV,
            Orientation::Rotate180,
            Orientation::Transpose,
            Orientation::Rotate90,
            Orientation::Rotate270,
            Orientation::Transverse,
        ] {
            let oriented = crate::pixel::orient(&src, orientation).unwrap();
            let (out_w, out_h) = (oriented.width(), oriented.height());
            let view = oriented.as_view();
            for rect in [
                PixelRect::new(0, 0, 2, 2),
                PixelRect::new(1, 2, 3, 2),
                PixelRect::new(out_w - 2, out_h - 1, 2, 1),
            ] {
                let (sx0, sy0, sx1, sy1) = invert_orientation_rect(
                    rect.x,
                    rect.y,
                    rect.x + rect.width,
                    rect.y + rect.height,
                    stored_w,
                    stored_h,
                    orientation,
                );
                assert_eq!((sx1 - sx0) * (sy1 - sy0), rect.width * rect.height);
                for oy in rect.y..rect.y + rect.height {
                    let row = view.row(oy);
                    for ox in rect.x..rect.x + rect.width {
                        let sx = u32::from(row[ox as usize * 4]);
                        let sy = u32::from(row[ox as usize * 4 + 1]);
                        assert!(
                            (sx0..sx1).contains(&sx) && (sy0..sy1).contains(&sy),
                            "{orientation:?}: pixel ({ox},{oy}) came from ({sx},{sy}), outside ({sx0}..{sx1}, {sy0}..{sy1})"
                        );
                    }
                }
            }
        }
    }
}
