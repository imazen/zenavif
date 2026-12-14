//! Grid (tiled) AVIF decode and canvas assembly.
//!
//! A container `grid` item is a set of independently-coded AV1 stills laid
//! out in a rows x columns canvas — unrelated to AV1 bitstream tiles, which
//! the decoder handles internally. Tiles are decoded, converted, then
//! byte-stitched; `stitch_tile_images` is shared with the aom backend.

use super::ManagedAvifDecoder;
use crate::error::{Error, Result};
use enough::Stop;
use whereat::at;
use zenpixels::{PixelBuf, PixelFormat, PixelViewMut};

impl ManagedAvifDecoder {
    /// Decode a grid-based AVIF (tiled image)
    pub(super) fn decode_grid(&mut self, stop: &(impl Stop + ?Sized)) -> Result<PixelBuf> {
        let grid_config = self
            .parser
            .grid_config()
            .ok_or_else(|| {
                at!(Error::Decode {
                    code: -1,
                    msg: "Expected grid config but found none",
                })
            })?
            .clone();

        self.reject_grid_alpha()?;

        let rows = grid_config.rows as usize;
        let cols = grid_config.columns as usize;
        let tile_count = check_grid_tile_count(rows, cols, self.parser.grid_tile_count())?;

        // Decode and convert one tile at a time so each tile's decoded YUV
        // planes are released before decoding the next tile.
        let mut tile_images = Vec::with_capacity(tile_count);
        let mut expected_tile_dims: Option<(u32, u32)> = None;
        let mut accumulated_tiles_bytes = 0u64;
        for i in 0..tile_count {
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

            let tile_data = self
                .parser
                .tile_data(i)
                .map_err(|e| e.map_error(Error::Parse))?;
            let sel = crate::layer_select::LayerSelection::from_parser_tile(&self.parser, i)?;
            let frame = self.backend.decode_frame_with_selection(
                &tile_data,
                sel,
                "Failed to decode grid tile",
                stop,
            )?;
            let (tile_w, tile_h, tile_bd, tile_mono) = frame.dims_depth_mono();
            precheck_decoded_grid_tile(
                &mut expected_tile_dims,
                rows,
                cols,
                grid_config.output_width as usize,
                grid_config.output_height as usize,
                tile_w,
                tile_h,
                tile_bd,
                tile_mono,
                self.prefer_8bit,
                self.native_gray,
                accumulated_tiles_bytes,
                self.max_memory_bytes,
            )?;
            let img = self.convert_tile_frame(frame, stop)?;
            accumulated_tiles_bytes = accumulated_tiles_bytes.saturating_add(
                u64::from(img.width())
                    .saturating_mul(u64::from(img.height()))
                    .saturating_mul(img.format().layout().bytes_per_pixel() as u64),
            );
            tile_images.push(img);
        }

        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        let tile_width = tile_images[0].width() as usize;
        let tile_height = tile_images[0].height() as usize;
        let output_width = if grid_config.output_width > 0 {
            grid_config.output_width as usize
        } else {
            tile_width * cols
        };
        let output_height = if grid_config.output_height > 0 {
            grid_config.output_height as usize
        } else {
            tile_height * rows
        };

        self.stitch_tile_images(tile_images, cols, output_width, output_height)
    }

    /// Grid alpha (per-tile `auxl` alpha items or an alpha grid item) is not
    /// stitched yet. Decoding the color grid alone would silently return
    /// opaque pixels for a file that carries transparency — refuse instead.
    pub(crate) fn reject_grid_alpha(&self) -> Result<()> {
        if self.parser.alpha_data().is_some() || self.parser.has_alpha_aux_items() {
            return Err(at!(Error::Unsupported(
                "grid AVIF with alpha auxiliary items: alpha-grid stitching is \
                 not implemented, and decoding only the color grid would \
                 silently drop transparency"
            )));
        }
        Ok(())
    }

    /// Byte-stitch converted tile images into the grid canvas
    /// (format-agnostic; shared by the rav1d and aom grid paths).
    pub(super) fn stitch_tile_images(
        &self,
        tile_images: Vec<PixelBuf>,
        cols: usize,
        output_width: usize,
        output_height: usize,
    ) -> Result<PixelBuf> {
        stitch_tile_images(
            tile_images,
            cols,
            output_width,
            output_height,
            self.alloc_pref,
        )
    }

    /// Decode one tile-row of a grid image, returning converted pixel buffers.
    ///
    /// Each tile is decoded from AV1 and color-converted before the next,
    /// so peak memory is one raw Frame + one converted PixelBuf per tile.
    #[allow(dead_code)]
    pub(crate) fn decode_tile_row(
        &mut self,
        grid_row: usize,
        cols: usize,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Vec<PixelBuf>> {
        self.reject_grid_alpha()?;
        let mut row_tiles = Vec::with_capacity(cols);
        for col in 0..cols {
            let tile_idx = grid_row * cols + col;
            let tile_data = self
                .parser
                .tile_data(tile_idx)
                .map_err(|e| e.map_error(Error::Parse))?;
            let sel =
                crate::layer_select::LayerSelection::from_parser_tile(&self.parser, tile_idx)?;
            let frame = self.backend.decode_frame_with_selection(
                &tile_data,
                sel,
                "Failed to decode grid tile",
                stop,
            )?;
            let pixels = self.convert_tile_frame(frame, stop)?;
            row_tiles.push(pixels);
        }
        Ok(row_tiles)
    }
}

/// Validate a decoded tile set against the declared grid geometry and return
/// the single authoritative tile size.
///
/// HEIF/MIAF grids require uniform input-image sizes; placement is computed
/// from the validated tile-0 size, never from each tile's own decoded dims —
/// a crafted grid with one differently-sized tile would otherwise be silently
/// misplaced over earlier tiles or leave zero-filled holes (sweep issue #40).
/// Tiles must also cover the declared output canvas; larger coverage is the
/// spec-legal right/bottom-edge crop, clipped per row by the caller.
/// Shared canvas assembly for managed, AOM and legacy assembly decoding.
pub(crate) fn stitch_tile_images(
    tile_images: Vec<PixelBuf>,
    cols: usize,
    output_width: usize,
    output_height: usize,
    alloc_pref: crate::alloc_util::AllocPref,
) -> Result<PixelBuf> {
    if tile_images.is_empty() || cols == 0 || !tile_images.len().is_multiple_of(cols) {
        return Err(at!(Error::Malformed("invalid grid tile layout")));
    }
    let descriptor = tile_images[0].format();
    let bpp = descriptor.layout().bytes_per_pixel();
    let (tile_w, tile_h) =
        validate_tile_uniformity(&tile_images, cols, output_width, output_height)?;
    let alloc_size = output_width
        .checked_mul(output_height)
        .and_then(|n| n.checked_mul(bpp))
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    // Full grid-stitch canvas, sized from the (untrusted) grid output
    // dimensions → fallible by default.
    let data = crate::alloc_util::alloc_zeroed::<u8>(alloc_pref, true, alloc_size)?;
    let mut output = PixelBuf::from_bytes(
        data,
        output_width as u32,
        output_height as u32,
        descriptor.clone(),
    )
    .map_err(|_| {
        at!(Error::Decode {
            code: -1,
            msg: "failed to create output buffer for grid stitch",
        })
    })?;

    for (tile_idx, tile) in tile_images.iter().enumerate() {
        let row = tile_idx / cols;
        let col = tile_idx % cols;
        let dst_x = col * tile_w;
        let dst_y = row * tile_h;
        stitch_tile_into_buffer(
            tile,
            &mut output,
            dst_x,
            dst_y,
            output_width,
            output_height,
            bpp,
        );
    }

    Ok(output)
}

/// Incremental grid stitcher for `iovl` overlay grid layers.
///
/// Blits each decoded tile directly into the stitched layer buffer and drops
/// the tile before decoding the next, keeping peak memory at
/// `canvas + stitched_layer + 1 tile` instead of `canvas + all tiles + stitched_layer`,
/// and checks that peak against `max_memory_bytes` before allocating.
pub(crate) struct GridOverlayStitcher {
    rows: usize,
    cols: usize,
    declared_out_w: usize,
    declared_out_h: usize,
    alloc_pref: crate::alloc_util::AllocPref,
    max_memory_bytes: Option<u64>,
    canvas_bytes: u64,
    expected_tile: Option<(u32, u32, PixelFormat)>,
    tile_w: usize,
    tile_h: usize,
    out_w: usize,
    out_h: usize,
    output: Option<PixelBuf>,
    first_chroma: crate::image::ChromaSampling,
    tile_idx: usize,
}

impl GridOverlayStitcher {
    pub(crate) fn new(
        rows: usize,
        cols: usize,
        declared_out_w: usize,
        declared_out_h: usize,
        alloc_pref: crate::alloc_util::AllocPref,
        max_memory_bytes: Option<u64>,
        canvas_bytes: u64,
    ) -> Self {
        Self {
            rows,
            cols,
            declared_out_w,
            declared_out_h,
            alloc_pref,
            max_memory_bytes,
            canvas_bytes,
            expected_tile: None,
            tile_w: 0,
            tile_h: 0,
            out_w: 0,
            out_h: 0,
            output: None,
            first_chroma: crate::image::ChromaSampling::Cs420,
            tile_idx: 0,
        }
    }

    /// Validate decoded AV1 tile dimensions, grid coverage, uniformity, and
    /// `max_memory_bytes` BEFORE converting YUV planes to an RGB(A) `PixelBuf`.
    pub(crate) fn precheck_decoded_tile(
        &self,
        tile_w: u32,
        tile_h: u32,
        bit_depth: u8,
        prefer_8bit: bool,
    ) -> Result<()> {
        let tile_w_us = tile_w as usize;
        let tile_h_us = tile_h as usize;
        if tile_w_us == 0 || tile_h_us == 0 {
            return Err(at!(Error::Malformed("grid tile has zero dimensions")));
        }
        let bpp_8 = 3u64;
        let bpp_16 = 6u64;
        let out_bpp = if bit_depth > 8 && !prefer_8bit {
            bpp_16
        } else {
            bpp_8
        };
        let conv_peak_bpp = if bit_depth > 8 {
            if prefer_8bit { bpp_16 + bpp_8 } else { bpp_16 }
        } else {
            bpp_8
        };
        let tile_conv_peak = u64::from(tile_w)
            .saturating_mul(u64::from(tile_h))
            .saturating_mul(conv_peak_bpp);
        let tile_out_bytes = u64::from(tile_w)
            .saturating_mul(u64::from(tile_h))
            .saturating_mul(out_bpp);

        if let Some((exp_w, exp_h, _)) = &self.expected_tile {
            if tile_w != *exp_w || tile_h != *exp_h {
                return Err(at!(Error::Malformed(
                    "Grid tiles have different dimensions"
                )));
            }
            let existing_out_bytes = self.output.as_ref().map_or(0, |o| {
                u64::from(o.width())
                    .saturating_mul(u64::from(o.height()))
                    .saturating_mul(o.format().layout().bytes_per_pixel() as u64)
            });
            return crate::overlay::check_iovl_memory_budget(
                self.max_memory_bytes,
                self.canvas_bytes
                    .saturating_add(existing_out_bytes)
                    .saturating_add(tile_conv_peak),
            );
        }

        let out_w = if self.declared_out_w > 0 {
            self.declared_out_w
        } else {
            tile_w_us
                .checked_mul(self.cols)
                .ok_or_else(|| at!(Error::OutOfMemory))?
        };
        let out_h = if self.declared_out_h > 0 {
            self.declared_out_h
        } else {
            tile_h_us
                .checked_mul(self.rows)
                .ok_or_else(|| at!(Error::OutOfMemory))?
        };
        if tile_w_us.checked_mul(self.cols).is_none_or(|w| w < out_w)
            || tile_h_us.checked_mul(self.rows).is_none_or(|h| h < out_h)
        {
            return Err(at!(Error::Malformed(
                "grid tiles do not cover the declared output dimensions"
            )));
        }

        crate::overlay::check_iovl_memory_budget(
            self.max_memory_bytes,
            self.canvas_bytes.saturating_add(tile_conv_peak),
        )?;

        if !(self.rows == 1 && self.cols == 1 && out_w == tile_w_us && out_h == tile_h_us) {
            let alloc_size = (out_w as u64)
                .checked_mul(out_h as u64)
                .and_then(|n| n.checked_mul(out_bpp))
                .ok_or_else(|| at!(Error::OutOfMemory))?;
            crate::overlay::check_iovl_memory_budget(
                self.max_memory_bytes,
                self.canvas_bytes
                    .saturating_add(tile_out_bytes)
                    .saturating_add(alloc_size),
            )?;
        }
        Ok(())
    }

    pub(crate) fn push_tile(
        &mut self,
        tile_px: PixelBuf,
        chroma: crate::image::ChromaSampling,
    ) -> Result<()> {
        check_grid_tile_uniformity(&mut self.expected_tile, &tile_px)?;
        if self.output.is_none() {
            self.first_chroma = chroma;
            let tile_w = tile_px.width() as usize;
            let tile_h = tile_px.height() as usize;
            let out_w = if self.declared_out_w > 0 {
                self.declared_out_w
            } else {
                tile_w.saturating_mul(self.cols)
            };
            let out_h = if self.declared_out_h > 0 {
                self.declared_out_h
            } else {
                tile_h.saturating_mul(self.rows)
            };
            if tile_w.saturating_mul(self.cols) < out_w || tile_h.saturating_mul(self.rows) < out_h
            {
                return Err(at!(Error::Malformed(
                    "grid tiles do not cover the declared output dimensions"
                )));
            }
            self.tile_w = tile_w;
            self.tile_h = tile_h;
            self.out_w = out_w;
            self.out_h = out_h;

            let descriptor = tile_px.format();
            let bpp = descriptor.layout().bytes_per_pixel();
            let tile_bytes = (tile_w as u64)
                .saturating_mul(tile_h as u64)
                .saturating_mul(bpp as u64);

            if self.rows == 1 && self.cols == 1 && out_w == tile_w && out_h == tile_h {
                crate::overlay::check_iovl_memory_budget(
                    self.max_memory_bytes,
                    self.canvas_bytes.saturating_add(tile_bytes),
                )?;
                self.output = Some(tile_px);
                self.tile_idx += 1;
                return Ok(());
            }

            let alloc_size = out_w
                .checked_mul(out_h)
                .and_then(|n| n.checked_mul(bpp))
                .ok_or_else(|| at!(Error::OutOfMemory))?;
            crate::overlay::check_iovl_memory_budget(
                self.max_memory_bytes,
                self.canvas_bytes
                    .saturating_add(tile_bytes)
                    .saturating_add(alloc_size as u64),
            )?;
            let data = crate::alloc_util::alloc_zeroed::<u8>(self.alloc_pref, true, alloc_size)?;
            let output = PixelBuf::from_bytes(data, out_w as u32, out_h as u32, descriptor.clone())
                .map_err(|_| {
                    at!(Error::Decode {
                        code: -1,
                        msg: "failed to create output buffer for grid stitch",
                    })
                })?;
            self.output = Some(output);
        }

        let row = self.tile_idx / self.cols;
        let col = self.tile_idx % self.cols;
        let output = self.output.as_mut().expect("output initialized on tile 0");
        let bpp = output.format().layout().bytes_per_pixel();
        stitch_tile_into_buffer(
            &tile_px,
            output,
            col * self.tile_w,
            row * self.tile_h,
            self.out_w,
            self.out_h,
            bpp,
        );
        self.tile_idx += 1;
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<(PixelBuf, crate::image::ChromaSampling)> {
        let expected = self.rows.saturating_mul(self.cols);
        if self.tile_idx != expected {
            return Err(at!(Error::Malformed(
                "Tile count doesn't match grid dimensions"
            )));
        }
        let output = self
            .output
            .ok_or_else(|| at!(Error::Malformed("invalid grid tile layout")))?;
        Ok((output, self.first_chroma))
    }
}

/// Allocate a zero-filled `(output_width, output_height)` grid canvas and
/// stitch only a sparse subset of decoded `(row, col, tile)` entries.
pub(crate) fn stitch_sparse_grid_tiles(
    decoded_tiles: &[(usize, usize, PixelBuf)],
    tile_w: usize,
    tile_h: usize,
    output_width: usize,
    output_height: usize,
    fallback_descriptor: &PixelFormat,
    alloc_pref: crate::alloc_util::AllocPref,
) -> Result<PixelBuf> {
    let descriptor = decoded_tiles
        .first()
        .map(|(_, _, t)| t.format())
        .unwrap_or(fallback_descriptor);
    let bpp = descriptor.layout().bytes_per_pixel();
    let alloc_size = output_width
        .checked_mul(output_height)
        .and_then(|n| n.checked_mul(bpp))
        .ok_or_else(|| at!(Error::OutOfMemory))?;
    let data = crate::alloc_util::alloc_zeroed::<u8>(alloc_pref, true, alloc_size)?;
    let mut output = PixelBuf::from_bytes(
        data,
        output_width as u32,
        output_height as u32,
        descriptor.clone(),
    )
    .map_err(|_| {
        at!(Error::Decode {
            code: -1,
            msg: "failed to create output buffer for grid stitch",
        })
    })?;

    for (row, col, tile) in decoded_tiles {
        let dst_x = col * tile_w;
        let dst_y = row * tile_h;
        stitch_tile_into_buffer(
            tile,
            &mut output,
            dst_x,
            dst_y,
            output_width,
            output_height,
            bpp,
        );
    }

    Ok(output)
}

/// Verify every decoded grid tile has uniform dimensions and pixel format.
pub(crate) fn check_grid_tile_uniformity(
    expected: &mut Option<(u32, u32, PixelFormat)>,
    tile: &PixelBuf,
) -> Result<()> {
    match expected {
        None => {
            *expected = Some((tile.width(), tile.height(), tile.format().clone()));
            Ok(())
        }
        Some((w, h, fmt)) => {
            if tile.width() != *w || tile.height() != *h {
                return Err(at!(Error::Malformed(
                    "grid tiles decoded to non-uniform dimensions"
                )));
            }
            if tile.format() != fmt {
                return Err(at!(Error::Malformed(
                    "grid tiles decoded to non-uniform pixel formats"
                )));
            }
            Ok(())
        }
    }
}

/// Stitch one horizontal row of decoded grid tiles into an already-allocated view.
pub(crate) fn stitch_tile_row_into_view(
    tiles: &[PixelBuf],
    dst: &mut PixelViewMut<'_>,
    output_width: usize,
    strip_h: usize,
    bpp: usize,
) {
    for py in 0..strip_h {
        let dst_row = dst.row_mut(py as u32);
        let mut x_offset = 0usize;
        for tile in tiles {
            let tile_w = tile.width() as usize;
            let actual_w = tile_w.min(output_width.saturating_sub(x_offset));
            // Guard the source row by each tile's own height: tiles in a grid
            // row may decode to different heights and `strip_h` comes from the
            // first tile, so a shorter tile would make `tile.row(py)` panic.
            // Off-canvas (actual_w == 0) or too-short tiles contribute nothing;
            // still advance `x_offset` so later tiles in the row line up.
            if actual_w != 0 && (py as u32) < tile.height() {
                let tile_slice = tile.as_view();
                let src = tile_slice.row(py as u32);
                let copy_bytes = actual_w * bpp;
                let dst_start = x_offset * bpp;
                dst_row[dst_start..dst_start + copy_bytes].copy_from_slice(&src[..copy_bytes]);
            }
            x_offset += tile_w;
        }
    }
}

/// Validate decoded AV1 tile dimensions, grid coverage, uniformity, and
/// `max_memory_bytes` BEFORE converting YUV planes to an RGB(A) `PixelBuf`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn precheck_decoded_grid_tile(
    expected_tile_dims: &mut Option<(u32, u32)>,
    rows: usize,
    cols: usize,
    declared_out_w: usize,
    declared_out_h: usize,
    tile_w: u32,
    tile_h: u32,
    bit_depth: u8,
    is_monochrome: bool,
    prefer_8bit: bool,
    native_gray: bool,
    accumulated_tiles_bytes: u64,
    max_memory_bytes: Option<u64>,
) -> Result<()> {
    let tile_w_us = tile_w as usize;
    let tile_h_us = tile_h as usize;
    if tile_w_us == 0 || tile_h_us == 0 {
        return Err(at!(Error::Malformed("grid tile has zero dimensions")));
    }
    if let Some(&(exp_w, exp_h)) = expected_tile_dims.as_ref() {
        if tile_w != exp_w || tile_h != exp_h {
            return Err(at!(Error::Malformed(
                "Grid tiles have different dimensions"
            )));
        }
    } else {
        let out_w = if declared_out_w > 0 {
            declared_out_w
        } else {
            tile_w_us
                .checked_mul(cols)
                .ok_or_else(|| at!(Error::OutOfMemory))?
        };
        let out_h = if declared_out_h > 0 {
            declared_out_h
        } else {
            tile_h_us
                .checked_mul(rows)
                .ok_or_else(|| at!(Error::OutOfMemory))?
        };
        if tile_w_us.checked_mul(cols).is_none_or(|w| w < out_w)
            || tile_h_us.checked_mul(rows).is_none_or(|h| h < out_h)
        {
            return Err(at!(Error::Malformed(
                "grid tiles do not cover the declared output dimensions"
            )));
        }
        *expected_tile_dims = Some((tile_w, tile_h));
    }

    let channels = if is_monochrome && native_gray {
        1u64
    } else {
        3u64
    };
    let bpp_8 = channels;
    let bpp_16 = channels * 2;
    let out_bpp = if bit_depth > 8 && !prefer_8bit {
        bpp_16
    } else {
        bpp_8
    };
    let conv_peak_bpp = if bit_depth > 8 {
        if prefer_8bit { bpp_16 + bpp_8 } else { bpp_16 }
    } else {
        bpp_8
    };
    let tile_conv_peak = u64::from(tile_w)
        .saturating_mul(u64::from(tile_h))
        .saturating_mul(conv_peak_bpp);

    if let Some(limit) = max_memory_bytes {
        let peak = accumulated_tiles_bytes.saturating_add(tile_conv_peak);
        if peak > limit {
            return Err(at!(Error::ResourceLimit(format!(
                "grid tile conversion requires {peak} bytes, exceeding max_memory_bytes {limit}"
            ))));
        }
        let tile_count = (rows as u64).saturating_mul(cols as u64);
        let tile_out_bytes = u64::from(tile_w)
            .saturating_mul(u64::from(tile_h))
            .saturating_mul(out_bpp);
        let out_w = if declared_out_w > 0 {
            declared_out_w as u64
        } else {
            u64::from(tile_w).saturating_mul(cols as u64)
        };
        let out_h = if declared_out_h > 0 {
            declared_out_h as u64
        } else {
            u64::from(tile_h).saturating_mul(rows as u64)
        };
        let stitched_bytes = out_w.saturating_mul(out_h).saturating_mul(out_bpp);
        let stitch_peak = tile_count
            .saturating_mul(tile_out_bytes)
            .saturating_add(stitched_bytes);
        if stitch_peak > limit {
            return Err(at!(Error::ResourceLimit(format!(
                "grid stitch requires {stitch_peak} bytes, exceeding max_memory_bytes {limit}"
            ))));
        }
    }
    Ok(())
}

/// Validate that `rows * cols` is non-zero and matches `tile_count` (`dimg` entries).
pub(crate) fn check_grid_tile_count(rows: usize, cols: usize, tile_count: usize) -> Result<usize> {
    let expected = rows
        .checked_mul(cols)
        .ok_or_else(|| at!(Error::Malformed("grid dimensions overflow")))?;
    if expected == 0 || tile_count != expected {
        return Err(at!(Error::Malformed(
            "Tile count doesn't match grid dimensions"
        )));
    }
    Ok(expected)
}

/// Validate one decoded tile-row against the grid's running `(w, h, format)`
/// expectation and verify full canvas coverage (`tile_w * cols >= output_width`,
/// `tile_h * rows >= output_height`).
pub(crate) fn validate_grid_row_coverage(
    row_tiles: &[PixelBuf],
    expected_tile: &mut Option<(u32, u32, PixelFormat)>,
    rows: usize,
    cols: usize,
    output_width: usize,
    output_height: usize,
) -> Result<()> {
    if row_tiles.is_empty() || row_tiles.len() != cols {
        return Err(at!(Error::Malformed(
            "Tile count doesn't match grid dimensions"
        )));
    }
    for tile in row_tiles {
        check_grid_tile_uniformity(expected_tile, tile)?;
    }
    let &(tile_w, tile_h, _) = expected_tile.as_ref().expect("row_tiles is non-empty");
    if (tile_w as usize).saturating_mul(cols) < output_width
        || (tile_h as usize).saturating_mul(rows) < output_height
    {
        return Err(at!(Error::Malformed(
            "grid tiles do not cover the declared output dimensions"
        )));
    }
    Ok(())
}

/// Stitch a slice of optionally-decoded tiles (at horizontal column offset `start_col`)
/// directly into a view representing coded canvas window
/// `[window_x .. window_x + window_w) x [local_y0 .. local_y0 + strip_h)`.
///
/// Un-decoded (`None`) tiles leave the destination untouched (caller zero-fills
/// when culling via `crop_hint`).
#[expect(clippy::too_many_arguments, reason = "internal grid-row blitter")]
pub(crate) fn stitch_tile_row_window_into_view(
    tiles: &[Option<PixelBuf>],
    start_col: usize,
    tile_w: usize,
    dst: &mut PixelViewMut<'_>,
    window_x: usize,
    window_w: usize,
    local_y0: usize,
    strip_h: usize,
    bpp: usize,
) {
    let win_x1 = window_x + window_w;
    for (col_off, maybe_tile) in tiles.iter().enumerate() {
        let Some(tile) = maybe_tile.as_ref() else {
            continue;
        };
        let col = start_col + col_off;
        let tile_x0 = col * tile_w;
        let tile_x1 = tile_x0 + tile.width() as usize;
        let copy_x0 = tile_x0.max(window_x);
        let copy_x1 = tile_x1.min(win_x1);
        if copy_x0 >= copy_x1 {
            continue;
        }
        let src_x = copy_x0 - tile_x0;
        let dst_x = copy_x0 - window_x;
        let copy_bytes = (copy_x1 - copy_x0) * bpp;
        let dst_start = dst_x * bpp;
        let src_start = src_x * bpp;
        let tile_view = tile.as_view();
        let tile_h = tile.height();
        for dy in 0..strip_h {
            let src_y = (local_y0 + dy) as u32;
            if src_y < tile_h {
                let src_row = tile_view.row(src_y);
                let dst_row = dst.row_mut(dy as u32);
                dst_row[dst_start..dst_start + copy_bytes]
                    .copy_from_slice(&src_row[src_start..src_start + copy_bytes]);
            }
        }
    }
}

/// Stitch one horizontal row of decoded grid tiles into a freshly allocated strip buffer.
#[cfg(test)]
pub(crate) fn stitch_tile_row(
    tiles: &[PixelBuf],
    output_width: u32,
    strip_h: u32,
    strip_desc: &PixelFormat,
) -> Result<PixelBuf> {
    stitch_tile_row_window(tiles, 0, output_width, 0, strip_h, strip_desc)
}

/// Stitch a cropped horizontal+vertical window of a decoded grid tile-row.
pub(crate) fn stitch_tile_row_window(
    tiles: &[PixelBuf],
    window_x: u32,
    window_w: u32,
    local_y0: u32,
    strip_h: u32,
    strip_desc: &PixelFormat,
) -> Result<PixelBuf> {
    let Some(first) = tiles.first() else {
        return Err(at!(Error::Malformed("grid row has no tiles")));
    };
    let first_fmt = first.format();
    let first_w = first.width();
    let first_h = first.height();
    if first_fmt.layout() != strip_desc.layout() {
        return Err(at!(Error::Malformed(
            "grid tile pixel layout does not match strip format"
        )));
    }
    for tile in tiles {
        if tile.width() != first_w || tile.height() != first_h || tile.format() != first_fmt {
            return Err(at!(Error::Malformed(
                "grid tiles decoded to non-uniform dimensions or formats"
            )));
        }
    }
    if (first_w as usize).saturating_mul(tiles.len()) < (window_x as usize) + (window_w as usize) {
        return Err(at!(Error::Malformed(
            "grid tiles do not cover the declared output dimensions"
        )));
    }
    let bpp = strip_desc.layout().bytes_per_pixel();
    let mut strip = PixelBuf::new(window_w, strip_h, strip_desc.clone())
        .map_err(|_| at!(Error::OutOfMemory))?;
    {
        let mut sm = strip.as_view_mut();
        let win_x1 = window_x as usize + window_w as usize;
        let tile_w = first_w as usize;
        for (col, tile) in tiles.iter().enumerate() {
            let tile_x0 = col * tile_w;
            let tile_x1 = tile_x0 + tile_w;
            let copy_x0 = tile_x0.max(window_x as usize);
            let copy_x1 = tile_x1.min(win_x1);
            if copy_x0 >= copy_x1 {
                continue;
            }
            let src_x = copy_x0 - tile_x0;
            let dst_x = copy_x0 - window_x as usize;
            let copy_bytes = (copy_x1 - copy_x0) * bpp;
            let dst_start = dst_x * bpp;
            let src_start = src_x * bpp;
            let tile_view = tile.as_view();
            let tile_h = tile.height();
            for dy in 0..strip_h as usize {
                let src_y = local_y0 as usize + dy;
                if (src_y as u32) < tile_h {
                    let src_row = tile_view.row(src_y as u32);
                    let dst_row = sm.row_mut(dy as u32);
                    dst_row[dst_start..dst_start + copy_bytes]
                        .copy_from_slice(&src_row[src_start..src_start + copy_bytes]);
                }
            }
        }
    }
    Ok(strip)
}

fn validate_tile_uniformity(
    tile_images: &[PixelBuf],
    cols: usize,
    output_width: usize,
    output_height: usize,
) -> Result<(usize, usize)> {
    let descriptor = tile_images[0].format();
    let tile_w = tile_images[0].width() as usize;
    let tile_h = tile_images[0].height() as usize;
    for tile in tile_images {
        if tile.width() as usize != tile_w
            || tile.height() as usize != tile_h
            || tile.format() != descriptor
        {
            return Err(at!(Error::Malformed(
                "grid tiles decoded to non-uniform dimensions or formats"
            )));
        }
    }
    let rows = tile_images.len() / cols;
    if tile_w.saturating_mul(cols) < output_width || tile_h.saturating_mul(rows) < output_height {
        return Err(at!(Error::Malformed(
            "grid tiles do not cover the declared output dimensions"
        )));
    }
    Ok((tile_w, tile_h))
}

/// Copy one tile's pixels into the stitched grid output buffer.
///
/// Uses `saturating_sub` for the available width/height so a malformed AVIF
/// whose declared `output_width`/`output_height` are smaller than the actual
/// tile placement (`dst_x`/`dst_y`) does not trigger a usize underflow panic.
/// Tiles that fall entirely outside the declared output area are silently
/// skipped (zero-length copy range).
fn stitch_tile_into_buffer(
    tile: &PixelBuf,
    output: &mut PixelBuf,
    dst_x: usize,
    dst_y: usize,
    output_width: usize,
    output_height: usize,
    bpp: usize,
) {
    let tile_w = tile.width() as usize;
    let tile_h = tile.height() as usize;

    // Saturating arithmetic: if the tile's destination origin lies outside the
    // declared output dimensions, avail_* is 0 and we skip the copy entirely.
    // Bailing out also avoids indexing the destination row at `dst_x * bpp`
    // when `dst_x >= output_width` (which would still panic even though
    // copy_bytes is 0, because the slice index range start is out of bounds).
    let avail_h = output_height.saturating_sub(dst_y);
    let avail_w = output_width.saturating_sub(dst_x);
    if avail_h == 0 || avail_w == 0 {
        return;
    }

    let tile_slice = tile.as_view();
    let mut out_slice = output.as_view_mut();
    for y in 0..tile_h.min(avail_h) {
        let src = tile_slice.row(y as u32);
        let copy_w = tile_w.min(avail_w);
        let copy_bytes = copy_w * bpp;
        let dst_row = out_slice.row_mut((dst_y + y) as u32);
        let dst_start = dst_x * bpp;
        dst_row[dst_start..dst_start + copy_bytes].copy_from_slice(&src[..copy_bytes]);
    }
}

#[cfg(test)]
mod stitch_tests {
    use super::*;
    use zenpixels::PixelFormat;

    fn make_buffer(w: u32, h: u32, fill: u8) -> PixelBuf {
        let descriptor = PixelFormat::RGBA8_SRGB;
        let bpp = descriptor.layout().bytes_per_pixel();
        let data = vec![fill; (w as usize) * (h as usize) * bpp];
        PixelBuf::from_bytes(data, w, h, descriptor).expect("buffer alloc")
    }

    /// Regression test for the H1 finding: a crafted AVIF where a grid tile's
    /// destination origin (dst_x/dst_y) exceeds the declared output dimensions
    /// must not panic with a usize underflow. Before the fix, computing
    /// `output_height - dst_y` underflowed and panicked.
    #[test]
    fn stitch_does_not_panic_when_tile_origin_exceeds_output() {
        let tile = make_buffer(64, 64, 0xAB);
        let mut output = make_buffer(32, 32, 0);
        // dst_y > output_height — would underflow without saturating_sub.
        stitch_tile_into_buffer(&tile, &mut output, 0, 64, 32, 32, 4);
        // Output buffer untouched, no panic.
        assert_eq!(output.as_view().row(0)[0], 0);
    }

    #[test]
    fn stitch_does_not_panic_when_tile_x_exceeds_output() {
        let tile = make_buffer(64, 64, 0xCD);
        let mut output = make_buffer(32, 32, 0);
        // dst_x > output_width — would underflow without saturating_sub.
        stitch_tile_into_buffer(&tile, &mut output, 64, 0, 32, 32, 4);
        assert_eq!(output.as_view().row(0)[0], 0);
    }

    /// A tile whose origin is exactly at the output edge contributes nothing
    /// (avail_* == 0) but must not panic.
    #[test]
    fn stitch_zero_avail_at_exact_edge() {
        let tile = make_buffer(16, 16, 0xEE);
        let mut output = make_buffer(32, 32, 0);
        stitch_tile_into_buffer(&tile, &mut output, 32, 0, 32, 32, 4);
        stitch_tile_into_buffer(&tile, &mut output, 0, 32, 32, 32, 4);
        assert_eq!(output.as_view().row(0)[0], 0);
    }

    /// A tile set with one differently-sized tile must be rejected — placing
    /// it by its own dims (the pre-#40 behavior) silently scrambled the
    /// canvas.
    #[test]
    fn uniformity_rejects_mismatched_tile() {
        let tiles = vec![
            make_buffer(64, 64, 1),
            make_buffer(64, 64, 2),
            make_buffer(32, 32, 3),
            make_buffer(64, 64, 4),
        ];
        assert!(validate_tile_uniformity(&tiles, 2, 128, 128).is_err());
    }

    /// Tiles smaller than the declared canvas coverage must be rejected —
    /// zero-filled holes are not a decode result.
    #[test]
    fn uniformity_rejects_undersized_coverage() {
        let tiles = vec![make_buffer(32, 32, 1), make_buffer(32, 32, 2)];
        // 2 cols x 1 row of 32px tiles cannot cover a declared 128x32 canvas.
        assert!(validate_tile_uniformity(&tiles, 2, 128, 32).is_err());
    }

    /// The spec-legal shape passes: uniform tiles whose coverage equals or
    /// exceeds the output (right/bottom crop).
    #[test]
    fn uniformity_accepts_uniform_tiles_with_edge_crop() {
        let tiles = vec![
            make_buffer(64, 64, 1),
            make_buffer(64, 64, 2),
            make_buffer(64, 64, 3),
            make_buffer(64, 64, 4),
        ];
        // Declared output 100x100 < 128x128 coverage: legal edge crop.
        let (w, h) = validate_tile_uniformity(&tiles, 2, 100, 100).expect("legal grid");
        assert_eq!((w, h), (64, 64));
    }

    /// Sanity check: a normally-placed tile still gets copied.
    #[test]
    fn stitch_copies_within_bounds() {
        let tile = make_buffer(8, 8, 0x42);
        let mut output = make_buffer(16, 16, 0);
        stitch_tile_into_buffer(&tile, &mut output, 0, 0, 16, 16, 4);
        // First row, first pixel byte should now be 0x42.
        assert_eq!(output.as_view().row(0)[0], 0x42);
    }

    #[test]
    fn stitch_tile_row_rejects_mismatched_tile_formats() {
        let tile16 = PixelBuf::new(4, 4, PixelFormat::RGB16_SRGB).unwrap();
        let tile8 = PixelBuf::new(4, 4, PixelFormat::RGB8_SRGB).unwrap();
        let err = stitch_tile_row(&[tile16, tile8], 8, 4, &PixelFormat::RGB16_SRGB)
            .expect_err("mixed 16-bit and 8-bit tiles must error instead of panicking");
        assert!(
            matches!(err.error(), Error::Malformed(_)),
            "expected Malformed error, got {err}"
        );
    }

    #[test]
    fn check_grid_tile_uniformity_rejects_mismatched_formats() {
        let tile16 = PixelBuf::new(4, 4, PixelFormat::RGB16_SRGB).unwrap();
        let tile8 = PixelBuf::new(4, 4, PixelFormat::RGB8_SRGB).unwrap();
        let mut expected = None;
        check_grid_tile_uniformity(&mut expected, &tile16).unwrap();
        let err = check_grid_tile_uniformity(&mut expected, &tile8)
            .expect_err("mixed tile formats must be rejected");
        assert!(
            matches!(err.error(), Error::Malformed(_)),
            "expected Malformed error, got {err}"
        );
    }
}
