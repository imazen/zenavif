//! [`AvifStreamingDecoder`] — strip emission for the three streaming shapes
//! (grid tile-row stitching, on-demand YUV strip conversion, and pre-baked
//! full-buffer strips) behind [`zencodec::decode::StreamingDecode`].
//!
//! Not re-exported from `crate`: [`AvifStreamingDecoder`] reaches callers
//! only as `<AvifDecodeJob as DecodeJob>::StreamDec`.

use whereat::{At, ResultAtExt as _, at};
use zencodec::{CodecError, ImageInfo};
use zenpixels::{PixelBuf, PixelFormat, PixelView};

use crate::error::Error;

/// Why the two `expect`s below cannot fire.
///
/// `strip_buffer` is populated by `get_or_insert_with` immediately above each
/// use, and `decoder` is checked with `is_some()` immediately above its use.
/// Both are re-looked-up rather than held because the first borrow must end
/// before `self.y_offset` / `self.stitch_tiles` can be touched — the
/// re-lookup is a borrow-checker accommodation, not a state check, so there
/// is no reachable `None` to turn into an error.
const STRIP_BUFFER_JUST_SET: &str =
    "strip_buffer was populated by get_or_insert_with immediately above";
const GRID_DECODER_JUST_CHECKED: &str =
    "grid decoder presence was checked by is_some() immediately above";

/// Streaming AVIF decoder with real tile-row streaming for grid images.
///
/// For grid (tiled) images, each [`next_batch`](zencodec::decode::StreamingDecode::next_batch)
/// call decodes one tile-row of AV1 tiles, color-converts them, and stitches
/// them into a strip. Peak memory is proportional to one tile-row instead of
/// the full image.
///
/// For non-grid 8-bit color images, the decoded YUV frame is held in memory
/// and converted strip-by-strip on demand. This eliminates the full RGB
/// allocation and keeps the working set in L2 cache.
///
/// For non-grid 16-bit or monochrome images, falls back to full-frame
/// conversion and emits fixed-height strips.
pub struct AvifStreamingDecoder {
    pub(super) info: ImageInfo,
    pub(super) y_offset: u32,
    pub(super) output_width: u32,
    pub(super) output_height: u32,
    /// Grid path: managed decoder for tile-row streaming.
    pub(super) decoder: Option<crate::ManagedAvifDecoder>,
    /// The job's control, polled to cancel grid decoding.
    pub(super) pulse: zencodec::SharedPulse,
    pub(super) grid_rows: u32,
    pub(super) grid_cols: u32,
    pub(super) current_grid_row: u32,
    pub(super) grid_coded_y: u32,
    pub(super) grid_coded_height: u32,
    pub(super) grid_clap: Option<crate::clap::CleanApertureCrop>,
    pub(super) expected_tile: Option<(u32, u32, PixelFormat)>,
    /// Pixel descriptor with CICP metadata for strip buffers.
    pub(super) strip_descriptor: PixelFormat,
    /// Reusable strip buffer for the current tile-row or strip conversion.
    pub(super) strip_buffer: Option<PixelBuf>,
    /// Non-grid strip conversion: holds decoded YUV frames, converts on demand.
    pub(super) strip_converter: Option<crate::strip_convert::StripConverter>,
    /// Optimal strip height for the strip converter path.
    pub(super) strip_height: u32,
    /// Descriptive HDR metadata shared by the borrowed strips.
    pub(super) strip_hdr: zenpixels::HdrMetadata,
    pub(super) strip_origin: zenpixels::ColorOrigin,
    /// Bake path (`OrientationHint::bakes()`): the fully-decoded, orientation-
    /// baked buffer. Orientation is not strip-local (transposes need the whole
    /// image), so the bake path materializes upright once and emits it in
    /// fixed-height strips. `None` on the preserve path (the default), where the
    /// grid / strip-converter fields drive low-memory streaming unchanged.
    pub(super) baked: Option<PixelBuf>,
    /// The reduction `preferred` asked for, when it differs from
    /// `strip_descriptor` (zenavif#36). `None` means the native strip is what
    /// the caller wanted (or nothing they asked for could be produced), and
    /// strips are emitted with no conversion at all — the pre-#36 behaviour,
    /// unchanged.
    ///
    /// Chosen once at construction by
    /// [`negotiate_strip_descriptor`](super::negotiate::negotiate_strip_descriptor)
    /// so that the format announced to the caller and the format every strip
    /// is actually written in cannot drift apart.
    pub(super) output_descriptor: Option<PixelFormat>,
    /// Destination for the converted strip when `output_descriptor` is set.
    /// Separate from `strip_buffer` because the converter still writes the
    /// native format into that one.
    pub(super) output_buffer: Option<PixelBuf>,
}

impl AvifStreamingDecoder {
    /// Stitch decoded tiles horizontally into `self.strip_buffer`.
    fn stitch_tiles(
        &mut self,
        tiles: &[PixelBuf],
        local_y0: u32,
        strip_h: u32,
    ) -> crate::error::Result<()> {
        let win_x = self.grid_clap.map_or(0, |c| c.x);
        let strip = crate::decoder_managed::grid::stitch_tile_row_window(
            tiles,
            win_x,
            self.output_width,
            local_y0,
            strip_h,
            &self.strip_descriptor,
        )?;
        self.strip_buffer = Some(strip);
        Ok(())
    }

    /// Hand out the strip sitting in `strip_buffer`, applying the negotiated
    /// reduction and re-attaching the colour context.
    ///
    /// All three strip sources (bake, grid tile-row, on-demand YUV) funnel
    /// through here so a format decision cannot be applied to two of them and
    /// forgotten on the third — which is exactly the shape of zenavif#35/#36.
    fn emit(&mut self, y: u32) -> Result<Option<(u32, PixelView<'_>)>, At<Error>> {
        if let Some(target) = &self.output_descriptor {
            let native = self.strip_buffer.take().expect(STRIP_BUFFER_JUST_SET);
            // Keep the native scratch for the next strip; only its contents
            // are consumed by the conversion.
            let dims = (native.width(), native.height());
            let native_desc = native.format().clone();
            let converted = super::negotiate::apply_strip_reduction(native, target.clone())
                .ok_or_else(|| {
                    at!(Error::Decode {
                        code: -1,
                        msg: "negotiated strip conversion failed after its plan was probed",
                    })
                })?;
            self.strip_buffer = Some(
                PixelBuf::new(dims.0, dims.1, native_desc).map_err(|_| at!(Error::OutOfMemory))?,
            );
            self.output_buffer = Some(converted);
            let slice = self
                .output_buffer
                .as_ref()
                .expect("output_buffer was just set")
                .as_view()
                .with_origin(&self.strip_origin)
                .with_hdr(self.strip_hdr.clone());
            return Ok(Some((y, slice)));
        }
        let slice = self
            .strip_buffer
            .as_ref()
            .expect(STRIP_BUFFER_JUST_SET)
            .as_view()
            .with_origin(&self.strip_origin)
            .with_hdr(self.strip_hdr.clone());
        Ok(Some((y, slice)))
    }
}

impl zencodec::decode::StreamingDecode for AvifStreamingDecoder {
    type Error = At<CodecError>;

    fn next_batch(&mut self) -> Result<Option<(u32, PixelView<'_>)>, At<CodecError>> {
        self.next_batch_inner().map_err(zencodec::CodecError::of)
    }

    fn info(&self) -> &ImageInfo {
        &self.info
    }
}

impl AvifStreamingDecoder {
    fn next_batch_inner(&mut self) -> Result<Option<(u32, PixelView<'_>)>, At<Error>> {
        if self.y_offset >= self.output_height {
            return Ok(None);
        }

        // Bake path: emit fixed-height strips copied from the pre-baked,
        // orientation-corrected full buffer.
        if let Some(ref baked) = self.baked {
            let remaining = self.output_height - self.y_offset;
            let h = self.strip_height.min(remaining);
            if h == 0 {
                return Ok(None);
            }
            let width = self.output_width;
            if self.strip_buffer.as_ref().is_none_or(|b| b.height() != h) {
                self.strip_buffer = Some(
                    PixelBuf::new(width, h, self.strip_descriptor.clone())
                        .map_err(|_| at!(Error::OutOfMemory))?,
                );
            }
            let strip_buf = self.strip_buffer.as_mut().expect(STRIP_BUFFER_JUST_SET);
            {
                let baked_slice = baked.as_view();
                let mut sm = strip_buf.as_view_mut();
                for row in 0..h {
                    sm.row_mut(row)
                        .copy_from_slice(baked_slice.row(self.y_offset + row));
                }
            }
            let y = self.y_offset;
            self.y_offset += h;
            return self.emit(y);
        }

        if self.decoder.is_some() {
            // Grid path: decode one tile-row per call, advancing past any
            // tile rows cropped out by `clap`.
            loop {
                if self.current_grid_row >= self.grid_rows {
                    if self.y_offset < self.output_height {
                        return Err(at!(Error::Malformed(
                            "grid tiles do not cover the declared output dimensions"
                        )));
                    }
                    return Ok(None);
                }

                let tiles = self
                    .decoder
                    .as_mut()
                    .expect(GRID_DECODER_JUST_CHECKED)
                    .decode_tile_row(
                        self.current_grid_row as usize,
                        self.grid_cols as usize,
                        &self.pulse,
                    )?;

                let coded_w = self
                    .grid_clap
                    .map_or(self.output_width as usize, |c| (c.x + c.width) as usize);
                crate::decoder_managed::grid::validate_grid_row_coverage(
                    &tiles,
                    &mut self.expected_tile,
                    self.grid_rows as usize,
                    self.grid_cols as usize,
                    coded_w,
                    self.grid_coded_height as usize,
                )?;

                let tile_h = tiles[0].height();
                let row_h = tile_h.min(self.grid_coded_height.saturating_sub(self.grid_coded_y));
                self.current_grid_row += 1;
                if row_h == 0 {
                    return Ok(None);
                }
                let row_y0 = self.grid_coded_y;
                let row_y1 = row_y0 + row_h;
                self.grid_coded_y = row_y1;

                let (crop_y0, crop_y1) = self
                    .grid_clap
                    .map_or((0, self.output_height), |c| (c.y, c.y + c.height));
                let ov_y0 = row_y0.max(crop_y0);
                let ov_y1 = row_y1.min(crop_y1);
                if ov_y0 >= ov_y1 {
                    continue;
                }
                let local_y0 = ov_y0 - row_y0;
                let strip_h = ov_y1 - ov_y0;
                self.stitch_tiles(&tiles, local_y0, strip_h)?;

                let y = self.y_offset;
                self.y_offset += strip_h;
                return self.emit(y);
            }
        }

        // Non-grid: convert strip from decoded YUV frames on demand.
        if let Some(ref mut converter) = self.strip_converter {
            let remaining = self.output_height - self.y_offset;
            let h = self.strip_height.min(remaining);
            if h == 0 {
                return Ok(None);
            }

            // Ensure strip buffer exists with the right dimensions
            let width = self.output_width;
            if self.strip_buffer.as_ref().is_none_or(|b| b.height() != h) {
                self.strip_buffer = Some(
                    PixelBuf::new(width, h, self.strip_descriptor.clone())
                        .map_err(|_| at!(Error::OutOfMemory))?,
                );
            }
            let strip_buf = self.strip_buffer.as_mut().expect(STRIP_BUFFER_JUST_SET);

            converter
                .convert_strip(self.y_offset as usize, h as usize, strip_buf)
                .at()?;

            let y = self.y_offset;
            self.y_offset += h;
            return self.emit(y);
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_stitch_tiles_rejects_mismatched_tile_formats() {
        let mut dec = AvifStreamingDecoder {
            info: ImageInfo::new(8, 4, zencodec::ImageFormat::Avif),
            y_offset: 0,
            output_width: 8,
            output_height: 4,
            decoder: None,
            pulse: zencodec::SharedPulse::default(),
            grid_rows: 1,
            grid_cols: 2,
            current_grid_row: 0,
            grid_coded_y: 0,
            grid_coded_height: 4,
            grid_clap: None,
            expected_tile: None,
            strip_descriptor: PixelFormat::RGB16_SRGB,
            strip_buffer: None,
            strip_converter: None,
            strip_height: 4,
            strip_hdr: zenpixels::HdrMetadata::default(),
            strip_origin: zenpixels::ColorOrigin::default(),
            baked: None,
            output_descriptor: None,
            output_buffer: None,
        };
        let tile16 = PixelBuf::new(4, 4, PixelFormat::RGB16_SRGB).unwrap();
        let tile8 = PixelBuf::new(4, 4, PixelFormat::RGB8_SRGB).unwrap();
        let err = dec
            .stitch_tiles(&[tile16, tile8], 0, 4)
            .expect_err("mixed 16-bit and 8-bit tiles must error instead of panicking");
        assert!(
            matches!(err.error(), Error::Malformed(_)),
            "expected Malformed error, got {err}"
        );
    }
}
