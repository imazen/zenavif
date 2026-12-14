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
    #[allow(dead_code)]
    pub(super) fn decode_grid(&mut self, stop: &(impl Stop + ?Sized)) -> Result<PixelBuf> {
        self.decode_grid_with_pulse(None, stop)
    }

    pub(super) fn decode_grid_with_pulse(
        &mut self,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<PixelBuf> {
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

        // Decode, convert, and blit one tile at a time directly into the stitched
        // canvas so peak memory stays `stitched + 1 tile` instead of retaining all tiles.
        let mut stitcher = GridOverlayStitcher::new(
            rows,
            cols,
            grid_config.output_width as usize,
            grid_config.output_height as usize,
            self.alloc_pref,
            self.max_memory_bytes,
            0,
        )
        .with_native_gray(self.native_gray);

        let conv_stop = crate::cancel::Stops(pulse, Some(stop));
        let is_single_frame = self.backend.is_single_frame();
        let mut tile_batch = super::frame_backend::AomBatchPulse::new(
            is_single_frame
                .then_some(pulse)
                .flatten()
                .map(|p| p.as_pulse()),
            tile_count,
            "tile",
        );
        let loop_res: Result<()> = (|| {
            for i in 0..tile_count {
                conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

                let tile_data = self
                    .parser
                    .tile_data(i)
                    .map_err(|e| e.map_error(Error::Parse))?;
                let sel = crate::layer_select::LayerSelection::from_parser_tile(&self.parser, i)?;
                let frame = if is_single_frame {
                    tile_batch.next_item(|p| {
                        self.backend.decode_frame_with_selection_borrowed_pulse(
                            &tile_data,
                            sel,
                            "Failed to decode grid tile",
                            p,
                            &conv_stop,
                        )
                    })?
                } else {
                    self.backend.decode_frame_with_selection_pulse(
                        &tile_data,
                        sel,
                        "Failed to decode grid tile",
                        pulse,
                        stop,
                    )?
                };
                let (tile_w, tile_h, tile_bd, tile_mono) = frame.dims_depth_mono();
                stitcher.precheck_decoded_tile_with_mono(
                    tile_w,
                    tile_h,
                    tile_bd,
                    tile_mono,
                    self.prefer_8bit,
                )?;
                let img = self.convert_tile_frame(frame, &conv_stop)?;
                stitcher.push_tile(img, crate::image::ChromaSampling::Cs420)?;
            }
            Ok(())
        })();
        if pulse.is_some() {
            self.backend.clear_pulse();
        }
        loop_res?;

        conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        let (stitched, _) = stitcher.finish()?;
        Ok(stitched)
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

    /// Decode one tile-row of a grid image, converting and blitting one tile at a time
    /// directly into `stitcher` so peak memory stays `strip + 1 tile`.
    #[allow(dead_code)]
    pub(crate) fn decode_tile_row_into_strip_stitcher(
        &mut self,
        grid_row: usize,
        cols: usize,
        stitcher: &mut GridRowStripStitcher,
        expected_tile: &mut Option<(u32, u32, PixelFormat)>,
        strip_desc: &PixelFormat,
        stop: &(impl Stop + ?Sized),
    ) -> Result<()> {
        self.decode_tile_row_into_strip_stitcher_with_pulse(
            grid_row,
            cols,
            stitcher,
            expected_tile,
            strip_desc,
            None,
            stop,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal streaming grid row helper"
    )]
    pub(crate) fn decode_tile_row_into_strip_stitcher_with_pulse(
        &mut self,
        grid_row: usize,
        cols: usize,
        stitcher: &mut GridRowStripStitcher,
        expected_tile: &mut Option<(u32, u32, PixelFormat)>,
        strip_desc: &PixelFormat,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<()> {
        self.reject_grid_alpha()?;
        let is_single_frame = self.backend.is_single_frame();
        let total_tiles = self
            .parser
            .grid_config()
            .map(|g| usize::from(g.rows).saturating_mul(usize::from(g.columns)))
            .unwrap_or(cols);
        let conv_stop = crate::cancel::Stops(pulse, Some(stop));
        for col in 0..cols {
            conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
            let tile_idx = grid_row * cols + col;
            let tile_data = self
                .parser
                .tile_data(tile_idx)
                .map_err(|e| e.map_error(Error::Parse))?;
            let sel =
                crate::layer_select::LayerSelection::from_parser_tile(&self.parser, tile_idx)?;
            let frame = if is_single_frame {
                if let Some(p) = pulse
                    && grid_row == 0
                    && col == 0
                {
                    let _ = p
                        .as_pulse()
                        .set_total(zencodec::how_far::Total::Estimated(total_tiles as u64));
                }
                let f = self.backend.decode_frame_with_selection_pulse(
                    &tile_data,
                    sel,
                    "Failed to decode grid tile",
                    None,
                    &conv_stop,
                )?;
                if let Some(p) = pulse {
                    zencodec::how_far::Report::advance(p.as_pulse(), 1);
                }
                f
            } else {
                self.backend.decode_frame_with_selection_pulse(
                    &tile_data,
                    sel,
                    "Failed to decode grid tile",
                    pulse,
                    stop,
                )?
            };
            let (tw, th, tbd, tmono) = frame.dims_depth_mono();
            stitcher.precheck_decoded_tile(tw, th, tbd, tmono, self.prefer_8bit)?;
            let pixels = self.convert_tile_frame(frame, &conv_stop)?;
            stitcher.push_tile_at(col, pixels, expected_tile, |_| strip_desc.clone())?;
        }
        Ok(())
    }
}

/// Incremental grid stitcher for standalone grids and `iovl` overlay grid layers.
///
/// Blits each decoded tile directly into the stitched buffer and drops
/// the tile before decoding the next, keeping peak memory at
/// `canvas + stitched_layer + 1 tile` instead of `canvas + all tiles + stitched_layer`,
/// and checks that peak against `max_memory_bytes` before allocating.
pub(crate) struct GridOverlayStitcher {
    rows: usize,
    cols: usize,
    declared_out_w: usize,
    declared_out_h: usize,
    native_gray: bool,
    required_tile_dims: Option<(u32, u32)>,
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

fn check_stitcher_memory_budget(
    max_memory_bytes: Option<u64>,
    canvas_bytes: u64,
    bytes: u64,
) -> Result<()> {
    if canvas_bytes > 0 {
        crate::overlay::check_iovl_memory_budget(max_memory_bytes, bytes)
    } else if let Some(limit) = max_memory_bytes
        && bytes > limit
    {
        Err(at!(Error::ResourceLimit(format!(
            "grid stitch requires {bytes} bytes, exceeding max_memory_bytes {limit}"
        ))))
    } else {
        Ok(())
    }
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
            native_gray: false,
            required_tile_dims: None,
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

    pub(crate) fn with_native_gray(mut self, native_gray: bool) -> Self {
        self.native_gray = native_gray;
        self
    }

    pub(crate) fn with_required_tile_dims(mut self, tile_w: u32, tile_h: u32) -> Self {
        self.required_tile_dims = Some((tile_w, tile_h));
        self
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
        self.precheck_decoded_tile_with_mono(tile_w, tile_h, bit_depth, false, prefer_8bit)
    }

    /// Validate decoded AV1 tile dimensions, grid coverage, uniformity, and
    /// `max_memory_bytes` BEFORE converting YUV planes to an RGB(A)/Gray `PixelBuf`.
    pub(crate) fn precheck_decoded_tile_with_mono(
        &self,
        tile_w: u32,
        tile_h: u32,
        bit_depth: u8,
        is_monochrome: bool,
        prefer_8bit: bool,
    ) -> Result<()> {
        let tile_w_us = tile_w as usize;
        let tile_h_us = tile_h as usize;
        if tile_w_us == 0 || tile_h_us == 0 {
            return Err(at!(Error::Malformed("grid tile has zero dimensions")));
        }
        if let Some((req_w, req_h)) = self.required_tile_dims
            && (tile_w != req_w || tile_h != req_h)
        {
            return Err(at!(Error::Malformed(
                "grid tiles decoded to non-uniform dimensions"
            )));
        }
        let channels = if is_monochrome && self.native_gray {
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
            return check_stitcher_memory_budget(
                self.max_memory_bytes,
                self.canvas_bytes,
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

        check_stitcher_memory_budget(
            self.max_memory_bytes,
            self.canvas_bytes,
            self.canvas_bytes.saturating_add(tile_conv_peak),
        )?;

        if !(self.rows == 1
            && self.cols == 1
            && out_w == tile_w_us
            && out_h == tile_h_us
            && self.required_tile_dims.is_none())
        {
            let alloc_size = (out_w as u64)
                .checked_mul(out_h as u64)
                .and_then(|n| n.checked_mul(out_bpp))
                .ok_or_else(|| at!(Error::OutOfMemory))?;
            check_stitcher_memory_budget(
                self.max_memory_bytes,
                self.canvas_bytes,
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
        let row = self.tile_idx / self.cols;
        let col = self.tile_idx % self.cols;
        self.push_tile_at(row, col, tile_px, chroma)
    }

    pub(crate) fn push_tile_at(
        &mut self,
        row: usize,
        col: usize,
        tile_px: PixelBuf,
        chroma: crate::image::ChromaSampling,
    ) -> Result<()> {
        check_grid_tile_uniformity(&mut self.expected_tile, &tile_px)?;
        if let Some((req_w, req_h)) = self.required_tile_dims
            && (tile_px.width() != req_w || tile_px.height() != req_h)
        {
            return Err(at!(Error::Malformed(
                "grid tiles decoded to non-uniform dimensions"
            )));
        }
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

            if self.rows == 1
                && self.cols == 1
                && out_w == tile_w
                && out_h == tile_h
                && self.required_tile_dims.is_none()
            {
                check_stitcher_memory_budget(
                    self.max_memory_bytes,
                    self.canvas_bytes,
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
            check_stitcher_memory_budget(
                self.max_memory_bytes,
                self.canvas_bytes,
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

    pub(crate) fn finish_sparse(self, fallback_descriptor: &PixelFormat) -> Result<PixelBuf> {
        if let Some(output) = self.output {
            return Ok(output);
        }
        let bpp = fallback_descriptor.layout().bytes_per_pixel();
        let alloc_size = self
            .declared_out_w
            .checked_mul(self.declared_out_h)
            .and_then(|n| n.checked_mul(bpp))
            .ok_or_else(|| at!(Error::OutOfMemory))?;
        check_stitcher_memory_budget(
            self.max_memory_bytes,
            self.canvas_bytes,
            self.canvas_bytes.saturating_add(alloc_size as u64),
        )?;
        let data = crate::alloc_util::alloc_zeroed::<u8>(self.alloc_pref, true, alloc_size)?;
        PixelBuf::from_bytes(
            data,
            self.declared_out_w as u32,
            self.declared_out_h as u32,
            fallback_descriptor.clone(),
        )
        .map_err(|_| {
            at!(Error::Decode {
                code: -1,
                msg: "failed to create output buffer for grid stitch",
            })
        })
    }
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

#[expect(clippy::too_many_arguments, reason = "internal grid-tile blitter")]
pub(crate) fn blit_tile_into_strip_view(
    tile: &PixelBuf,
    col: usize,
    tile_w: usize,
    dst: &mut PixelViewMut<'_>,
    window_x: usize,
    window_w: usize,
    local_y0: usize,
    strip_h: usize,
    bpp: usize,
) {
    let win_x1 = window_x + window_w;
    let tile_x0 = col * tile_w;
    let tile_x1 = tile_x0 + tile.width() as usize;
    let copy_x0 = tile_x0.max(window_x);
    let copy_x1 = tile_x1.min(win_x1);
    if copy_x0 >= copy_x1 {
        return;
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

pub(crate) struct TileRowBudgetSpec {
    pub(crate) tile_w: u32,
    pub(crate) tile_h: u32,
    pub(crate) bit_depth: u8,
    pub(crate) is_monochrome: bool,
    pub(crate) native_gray: bool,
    pub(crate) prefer_8bit: bool,
    pub(crate) strip_w: u32,
    pub(crate) strip_h: u32,
    pub(crate) strip_bpp: Option<u64>,
}

/// Check `max_memory_bytes` for one grid tile in a strip row, modeling sequential peaks:
/// - Before the row strip exists (`col == 0`): Peak 1 = `conv_bytes` (including 16->8 transient),
///   Peak 2 = `tile_out_bytes + strip_bytes` (once 16-bit intermediate has been dropped).
/// - Once the row strip exists (`col > 0`): `strip_bytes + conv_bytes` simultaneously live,
///   using the allocated strip's actual `strip_bpp`.
pub(crate) fn check_tile_row_strip_budget(
    max_memory_bytes: Option<u64>,
    spec: TileRowBudgetSpec,
) -> Result<()> {
    let ch = if spec.is_monochrome && spec.native_gray {
        1u64
    } else {
        3
    };
    let conv_bpp = if spec.bit_depth > 8 {
        if spec.prefer_8bit { ch * 3 } else { ch * 2 }
    } else {
        ch
    };
    let tile_out_bpp = if spec.bit_depth > 8 && !spec.prefer_8bit {
        ch * 2
    } else {
        ch
    };
    let conv_bytes = u64::from(spec.tile_w)
        .saturating_mul(u64::from(spec.tile_h))
        .saturating_mul(conv_bpp);
    let tile_out_bytes = u64::from(spec.tile_w)
        .saturating_mul(u64::from(spec.tile_h))
        .saturating_mul(tile_out_bpp);
    let strip_bpp = spec.strip_bpp.unwrap_or(tile_out_bpp);
    let strip_bytes = u64::from(spec.strip_w)
        .saturating_mul(u64::from(spec.strip_h))
        .saturating_mul(strip_bpp);
    let required = if spec.strip_bpp.is_some() {
        strip_bytes.saturating_add(conv_bytes)
    } else {
        conv_bytes.max(tile_out_bytes.saturating_add(strip_bytes))
    };
    check_stitcher_memory_budget(max_memory_bytes, 0, required)
}

/// Incremental per-row strip stitcher for streaming / seekable / coroutine grids.
///
/// Decodes, converts, and blits one tile at a time directly into the output row
/// strip and drops each tile before the next, keeping peak memory at
/// `strip + 1 tile` instead of `row_tiles + strip`.
pub(crate) struct GridRowStripStitcher {
    grid_rows: usize,
    cols: usize,
    coded_w: u32,
    coded_h: u32,
    coded_y_offset: u32,
    crop_y0: u32,
    crop_y1: u32,
    win_x: u32,
    out_w: u32,
    required_tile_dims: Option<(u32, u32)>,
    max_memory_bytes: Option<u64>,
    native_gray: bool,
    first_tile_h: Option<u32>,
    tile_w: Option<u32>,
    local_y0: u32,
    strip_h: u32,
    next_coded_y: u32,
    row_empty: bool,
    strip: Option<PixelBuf>,
}

impl GridRowStripStitcher {
    #[expect(clippy::too_many_arguments, reason = "row strip configuration")]
    pub(crate) fn new(
        grid_rows: usize,
        cols: usize,
        coded_w: u32,
        coded_h: u32,
        coded_y_offset: u32,
        crop_y0: u32,
        crop_y1: u32,
        win_x: u32,
        out_w: u32,
        max_memory_bytes: Option<u64>,
    ) -> Self {
        Self {
            grid_rows,
            cols,
            coded_w,
            coded_h,
            coded_y_offset,
            crop_y0,
            crop_y1,
            win_x,
            out_w,
            required_tile_dims: None,
            max_memory_bytes,
            native_gray: false,
            first_tile_h: None,
            tile_w: None,
            local_y0: 0,
            strip_h: 0,
            next_coded_y: coded_y_offset,
            row_empty: false,
            strip: None,
        }
    }

    pub(crate) fn with_native_gray(mut self, native_gray: bool) -> Self {
        self.native_gray = native_gray;
        self
    }

    pub(crate) fn with_required_tile_dims(mut self, tile_w: u32, tile_h: u32) -> Self {
        self.required_tile_dims = Some((tile_w, tile_h));
        self
    }

    pub(crate) fn precheck_decoded_tile(
        &self,
        tile_w: u32,
        tile_h: u32,
        bit_depth: u8,
        is_monochrome: bool,
        prefer_8bit: bool,
    ) -> Result<()> {
        if tile_w == 0 || tile_h == 0 {
            return Err(at!(Error::Malformed("grid tile has zero dimensions")));
        }
        if let Some((req_w, req_h)) = self.required_tile_dims
            && (tile_w != req_w || tile_h != req_h)
        {
            return Err(at!(Error::Malformed(
                "grid tiles decoded to non-uniform dimensions"
            )));
        }
        if self.first_tile_h.is_none()
            && ((tile_w as usize).saturating_mul(self.cols) < self.coded_w as usize
                || (tile_h as usize).saturating_mul(self.grid_rows) < self.coded_h as usize)
        {
            return Err(at!(Error::Malformed(
                "grid tiles do not cover the declared output dimensions"
            )));
        }
        let (strip_w, strip_h, strip_bpp) = match &self.strip {
            Some(s) => (
                s.width(),
                s.height(),
                Some(s.format().layout().bytes_per_pixel() as u64),
            ),
            None => {
                let row_h = tile_h.min(self.coded_h.saturating_sub(self.coded_y_offset));
                let row_y0 = self.coded_y_offset;
                let row_y1 = row_y0.saturating_add(row_h);
                let ov_y0 = row_y0.max(self.crop_y0);
                let ov_y1 = row_y1.min(self.crop_y1);
                let sh = if row_h == 0 || ov_y0 >= ov_y1 {
                    0
                } else {
                    ov_y1 - ov_y0
                };
                (self.out_w, sh, None)
            }
        };
        check_tile_row_strip_budget(
            self.max_memory_bytes,
            TileRowBudgetSpec {
                tile_w,
                tile_h,
                bit_depth,
                is_monochrome,
                native_gray: self.native_gray,
                prefer_8bit,
                strip_w,
                strip_h,
                strip_bpp,
            },
        )
    }

    pub(crate) fn push_tile_at(
        &mut self,
        col: usize,
        tile: PixelBuf,
        expected_tile: &mut Option<(u32, u32, PixelFormat)>,
        make_strip_desc: impl FnOnce(&PixelFormat) -> PixelFormat,
    ) -> Result<()> {
        check_grid_tile_uniformity(expected_tile, &tile)?;
        if let Some((req_w, req_h)) = self.required_tile_dims
            && (tile.width() != req_w || tile.height() != req_h)
        {
            return Err(at!(Error::Malformed(
                "grid tiles decoded to non-uniform dimensions"
            )));
        }
        if self.first_tile_h.is_none() {
            if (tile.width() as usize).saturating_mul(self.cols) < self.coded_w as usize
                || (tile.height() as usize).saturating_mul(self.grid_rows) < self.coded_h as usize
            {
                return Err(at!(Error::Malformed(
                    "grid tiles do not cover the declared output dimensions"
                )));
            }
            let strip_desc = make_strip_desc(tile.format());
            if tile.format().layout() != strip_desc.layout() {
                return Err(at!(Error::Malformed(
                    "grid tile pixel layout does not match strip format"
                )));
            }
            let tile_h = tile.height();
            let row_h = tile_h.min(self.coded_h.saturating_sub(self.coded_y_offset));
            let row_y0 = self.coded_y_offset;
            let row_y1 = row_y0.saturating_add(row_h);
            self.first_tile_h = Some(tile_h);
            self.tile_w = Some(tile.width());
            self.next_coded_y = row_y1;
            if row_h == 0 {
                self.row_empty = true;
                return Ok(());
            }
            let ov_y0 = row_y0.max(self.crop_y0);
            let ov_y1 = row_y1.min(self.crop_y1);
            if ov_y0 < ov_y1 {
                let local_y0 = ov_y0 - row_y0;
                let strip_h = ov_y1 - ov_y0;
                self.local_y0 = local_y0;
                self.strip_h = strip_h;
                let tile_bytes = u64::from(tile.width())
                    .saturating_mul(u64::from(tile.height()))
                    .saturating_mul(tile.format().layout().bytes_per_pixel() as u64);
                let strip_bytes = u64::from(self.out_w)
                    .saturating_mul(u64::from(strip_h))
                    .saturating_mul(strip_desc.layout().bytes_per_pixel() as u64);
                check_stitcher_memory_budget(
                    self.max_memory_bytes,
                    0,
                    tile_bytes.saturating_add(strip_bytes),
                )?;
                let strip = PixelBuf::new(self.out_w, strip_h, strip_desc)
                    .map_err(|_| at!(Error::OutOfMemory))?;
                self.strip = Some(strip);
            }
        }
        if let Some(ref mut strip) = self.strip {
            let tile_w = self.tile_w.expect("tile_w initialized with strip") as usize;
            let bpp = strip.format().layout().bytes_per_pixel();
            let mut sm = strip.as_view_mut();
            blit_tile_into_strip_view(
                &tile,
                col,
                tile_w,
                &mut sm,
                self.win_x as usize,
                self.out_w as usize,
                self.local_y0 as usize,
                self.strip_h as usize,
                bpp,
            );
        }
        Ok(())
    }

    pub(crate) fn row_empty(&self) -> bool {
        self.row_empty
    }

    pub(crate) fn take_strip(self) -> (u32, Option<PixelBuf>) {
        (self.next_coded_y, self.strip)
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
#[cfg(test)]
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

#[cfg(test)]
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

    #[test]
    fn ten_bit_prefer_8bit_row_strip_separates_conversion_peak_from_strip_alloc() {
        // 1x1 10-bit RGB tile (100x100) decoded with `prefer_8bit = true`:
        // - Peak 1 (16-to-8 conversion): 100*100 * (6 + 3) = 90,000 B
        // - Peak 2 (8-bit tile + 8-bit strip): 30,000 + 30,000 = 60,000 B
        // Sequential max = 90,000 B (whereas conv_peak + strip would be 120,000 B).
        let mut stitcher =
            GridRowStripStitcher::new(1, 1, 100, 100, 0, 0, 100, 0, 100, Some(90_000));
        stitcher
            .precheck_decoded_tile(100, 100, 10, false, true)
            .expect("90,000 B fits both sequential Peak 1 (90,000) and Peak 2 (60,000)");
        let tile8 = PixelBuf::new(100, 100, PixelFormat::RGB8_SRGB).unwrap();
        let mut expected = None;
        stitcher
            .push_tile_at(0, tile8, &mut expected, |_| PixelFormat::RGB8_SRGB)
            .expect("push_tile_at with 8-bit tile + 8-bit strip = 60,000 B must succeed");
        let (_, strip) = stitcher.take_strip();
        assert!(strip.is_some());

        let under = GridRowStripStitcher::new(1, 1, 100, 100, 0, 0, 100, 0, 100, Some(89_999));
        assert!(
            under
                .precheck_decoded_tile(100, 100, 10, false, true)
                .is_err()
        );
    }

    #[test]
    fn mixed_depth_tile_budget_charges_allocated_16bit_strip_bpp() {
        // 1x3 grid: 300x100 strip allocated for 16-bit tile 0 (300*100*6 = 180,000 B).
        // Tile 0 (100x100 RGB16 = 60,000 B) fits within 269,999 B (180,000 + 60,000 = 240,000 B).
        // Tile 1 arrives as an oversized 8-bit tile (300*100 RGB8 = 90,000 B):
        // real simultaneous memory is 180,000 + 90,000 = 270,000 B (not 90,000 + 90,000).
        let mut stitcher =
            GridRowStripStitcher::new(1, 3, 300, 100, 0, 0, 100, 0, 300, Some(269_999));
        let tile16 = PixelBuf::new(100, 100, PixelFormat::RGB16_SRGB).unwrap();
        let mut expected = None;
        stitcher
            .push_tile_at(0, tile16, &mut expected, |_| PixelFormat::RGB16_SRGB)
            .expect("tile 0 (240,000 B total) fits within 269,999 B");
        let err = stitcher
            .precheck_decoded_tile(300, 100, 8, false, false)
            .expect_err(
                "oversized 8-bit tile 1 must charge the 16-bit strip (180,000 + 90,000 > 269,999)",
            );
        assert!(matches!(err.error(), Error::ResourceLimit(_)));

        let mut ok_stitcher =
            GridRowStripStitcher::new(1, 3, 300, 100, 0, 0, 100, 0, 300, Some(270_000));
        let tile16_ok = PixelBuf::new(100, 100, PixelFormat::RGB16_SRGB).unwrap();
        let mut expected_ok = None;
        ok_stitcher
            .push_tile_at(0, tile16_ok, &mut expected_ok, |_| PixelFormat::RGB16_SRGB)
            .unwrap();
        ok_stitcher
            .precheck_decoded_tile(300, 100, 8, false, false)
            .expect("270,000 B exact budget fits 180,000 B 16-bit strip + 90,000 B 8-bit tile");
    }
}
