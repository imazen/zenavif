//! Row-streaming decode output.
//!
//! [`ManagedAvifDecoder::decode_to_sink`] is the streaming counterpart to
//! `decode_full`: single images go through a
//! [`StripConverter`](crate::strip_convert::StripConverter), grid images are
//! stitched one tile-row at a time. Both write into buffers the sink hands
//! out, so nothing ever holds a full RGB image.

use super::ManagedAvifDecoder;
use super::cicp_map::{convert_color_range, resolved_matrix_from_nclx, to_our_yuv_range};
use super::frame_backend::Av1FrameBackend;
use super::frame_convert::{
    ContainerProps, FrameConvertOpts, FrameSupplements, build_rav1d_frame_info,
    check_rav1d_alpha_dims, convert_rav1d_to_image,
};
use super::grid::{
    TileRowBudgetSpec, blit_tile_into_strip_view, check_grid_tile_count,
    check_grid_tile_uniformity, check_tile_row_strip_budget,
};
use super::metadata::MetadataSource;
use crate::cicp_resolve::ResolvedMatrix;
use crate::error::{Error, Result};
use crate::image::{ChromaSampling, ColorRange, ImageInfo};
use crate::pixel::PixelBufExt as _;
use enough::Stop;
use rav1d_safe::Frame;
use whereat::at;
use zenpixels::{PixelBuf, PixelFormat};

use crate::strip_convert::{StripConfig, StripConverter, StripFrameSource};

fn build_strip_descriptor(
    bit_depth: u8,
    chroma_sampling: ChromaSampling,
    has_alpha: bool,
    opts: FrameConvertOpts,
    info: &ImageInfo,
) -> PixelFormat {
    let effective_16 = bit_depth > 8 && !opts.prefer_8bit;
    let mono_gray = chroma_sampling == ChromaSampling::Monochrome && opts.native_gray && !has_alpha;
    let base = match (effective_16, mono_gray, has_alpha) {
        (false, true, _) => PixelFormat::GRAY8_SRGB,
        (true, true, _) => PixelFormat::GRAY16_SRGB,
        (false, false, false) => PixelFormat::RGB8_SRGB,
        (false, false, true) => PixelFormat::RGBA8_SRGB,
        (true, false, false) => PixelFormat::RGB16_SRGB,
        (true, false, true) => PixelFormat::RGBA16_SRGB,
    };
    crate::convert::descriptor_with_cicp(&base, info)
}

/// Build a [`StripConverter`] from decoded rav1d primary (+ optional alpha) frames.
pub(crate) fn rav1d_frame_to_strip_converter(
    primary_frame: Frame,
    alpha_frame: Option<Frame>,
    props: ContainerProps<'_>,
    sup: FrameSupplements,
    opts: FrameConvertOpts,
    stop: &(impl Stop + ?Sized),
) -> Result<(StripConverter, ImageInfo)> {
    let mut info = build_rav1d_frame_info(&primary_frame, alpha_frame.is_some(), props, sup);
    let bit_depth = primary_frame.bit_depth();
    let chroma_sampling = info.chroma_sampling;
    let buffer_width = primary_frame.width() as usize;
    let buffer_height = primary_frame.height() as usize;
    let pre_clap_width = info.width as usize;
    let pre_clap_height = info.height as usize;

    if let Some(ref af) = alpha_frame {
        check_rav1d_alpha_dims(af, pre_clap_width, pre_clap_height)?;
    }

    let (cropped_w, cropped_h, clap_crop) = crate::clap::CleanApertureCrop::resolve_dims(
        info.width,
        info.height,
        info.clean_aperture,
        chroma_sampling,
        opts.apply_clean_aperture,
    )?;

    let resolved = if chroma_sampling == ChromaSampling::Monochrome {
        None
    } else {
        Some(resolved_matrix_from_nclx(
            info.matrix_coefficients,
            info.color_primaries,
            props.nclx,
        )?)
    };
    let is_identity = matches!(resolved, Some(ResolvedMatrix::Identity))
        && chroma_sampling != ChromaSampling::Monochrome;
    let can_strip = matches!(bit_depth, 8 | 10 | 12)
        && (chroma_sampling == ChromaSampling::Monochrome
            || resolved.and_then(|r| r.to_our()).is_some()
            || (is_identity && chroma_sampling == ChromaSampling::Cs444));

    let mut strip = None;
    let mut fallback_frames = Some((primary_frame, alpha_frame));
    if can_strip {
        let (primary_frame, alpha_frame) = fallback_frames
            .take()
            .expect("frames present before try_new_from_source");
        let alpha_range = alpha_frame
            .as_ref()
            .map(|f| convert_color_range(f.color_info().color_range))
            .unwrap_or(ColorRange::Full);
        let alpha_bit_depth = alpha_frame
            .as_ref()
            .map(|f| f.bit_depth())
            .unwrap_or(bit_depth);

        info.width = cropped_w;
        info.height = cropped_h;
        let descriptor = build_strip_descriptor(
            bit_depth,
            chroma_sampling,
            alpha_frame.is_some(),
            opts,
            &info,
        );
        let strip_cfg = StripConfig {
            chroma_sampling,
            bit_depth,
            yuv_range: to_our_yuv_range(info.color_range),
            yuv_matrix: resolved
                .and_then(|r| r.to_our())
                .unwrap_or(crate::yuv_convert::YuvMatrix::Bt709),
            is_identity,
            alpha_range,
            alpha_bit_depth,
            premultiplied: props.premultiplied_alpha,
            native_gray: opts.native_gray,
            prefer_8bit: opts.prefer_8bit,
            buffer_width,
            buffer_height,
            pre_clap_width,
            pre_clap_height,
            crop_x: clap_crop.map_or(0, |c| c.x as usize),
            crop_y: clap_crop.map_or(0, |c| c.y as usize),
            display_width: cropped_w as usize,
            display_height: cropped_h as usize,
            alloc_pref: opts.alloc_pref,
        };
        let source = StripFrameSource::Rav1d {
            primary: primary_frame,
            alpha: alpha_frame,
        };
        match StripConverter::try_new_from_source(source, strip_cfg, descriptor) {
            Ok(converter) => strip = Some(converter),
            Err(StripFrameSource::Rav1d { primary, alpha }) => {
                fallback_frames = Some((primary, alpha));
            }
            #[allow(unreachable_patterns)]
            Err(_) => unreachable!("Rav1d variant handed back"),
        }
    }
    let (converter, info) = match (strip, fallback_frames) {
        (Some(converter), _) => (converter, info),
        (None, Some((primary_frame, alpha_frame))) => {
            // Revert pre-clap dims before full-image fallback which resolves clap itself.
            info.width = pre_clap_width as u32;
            info.height = pre_clap_height as u32;
            let sup_fallback = FrameSupplements {
                exif: info.exif.clone(),
                xmp: info.xmp.clone(),
                gain_map: info.gain_map.clone(),
                depth_map: info.depth_map.clone(),
            };
            let (pixels, converted_info) = convert_rav1d_to_image(
                primary_frame,
                alpha_frame,
                props,
                sup_fallback,
                opts,
                &stop,
            )?;
            let desc = crate::convert::descriptor_with_cicp(pixels.format(), &converted_info);
            (
                StripConverter::new_from_pixels(pixels.retag(desc)),
                converted_info,
            )
        }
        (None, None) => unreachable!("frames either converted or handed back"),
    };

    Ok((converter, info))
}

/// Build a [`StripConverter`] from decoded `zenav1-aom` primary (+ optional alpha) frames.
#[cfg(feature = "zenav1-aom")]
pub(crate) fn aom_frame_to_strip_converter(
    primary_frame: aom_decode::frame::FrameDecode,
    alpha_frame: Option<aom_decode::frame::FrameDecode>,
    props: ContainerProps<'_>,
    sup: FrameSupplements,
    opts: FrameConvertOpts,
    stop: &(impl Stop + ?Sized),
) -> Result<(StripConverter, ImageInfo)> {
    let mut info =
        super::aom::build_aom_frame_info(&primary_frame, alpha_frame.is_some(), props, sup)?;
    let bit_depth = info.bit_depth;
    let chroma_sampling = info.chroma_sampling;
    let pre_clap_width = primary_frame.width;
    let pre_clap_height = primary_frame.height;

    if let Some(ref af) = alpha_frame
        && (af.width != pre_clap_width || af.height != pre_clap_height)
    {
        return Err(at!(Error::Unsupported(
            "alpha item dimensions do not match the primary item"
        )));
    }

    let (cropped_w, cropped_h, clap_crop) = crate::clap::CleanApertureCrop::resolve_dims(
        info.width,
        info.height,
        info.clean_aperture,
        chroma_sampling,
        opts.apply_clean_aperture,
    )?;

    let resolved = if chroma_sampling == ChromaSampling::Monochrome {
        None
    } else {
        Some(resolved_matrix_from_nclx(
            info.matrix_coefficients,
            info.color_primaries,
            props.nclx,
        )?)
    };
    let is_identity = matches!(resolved, Some(ResolvedMatrix::Identity))
        && chroma_sampling != ChromaSampling::Monochrome;
    let can_strip = matches!(bit_depth, 8 | 10 | 12)
        && (chroma_sampling == ChromaSampling::Monochrome
            || resolved.and_then(|r| r.to_our()).is_some()
            || (is_identity && chroma_sampling == ChromaSampling::Cs444));

    if can_strip {
        let alpha_range = alpha_frame
            .as_ref()
            .map(|f| {
                if f.full_range {
                    ColorRange::Full
                } else {
                    ColorRange::Limited
                }
            })
            .unwrap_or(ColorRange::Full);
        let alpha_bit_depth = alpha_frame
            .as_ref()
            .map(|f| f.bit_depth as u8)
            .unwrap_or(bit_depth);

        info.width = cropped_w;
        info.height = cropped_h;
        let descriptor = build_strip_descriptor(
            bit_depth,
            chroma_sampling,
            alpha_frame.is_some(),
            opts,
            &info,
        );
        let strip_cfg = StripConfig {
            chroma_sampling,
            bit_depth,
            yuv_range: to_our_yuv_range(info.color_range),
            yuv_matrix: resolved
                .and_then(|r| r.to_our())
                .unwrap_or(crate::yuv_convert::YuvMatrix::Bt709),
            is_identity,
            alpha_range,
            alpha_bit_depth,
            premultiplied: props.premultiplied_alpha,
            native_gray: opts.native_gray,
            prefer_8bit: opts.prefer_8bit,
            buffer_width: pre_clap_width,
            buffer_height: pre_clap_height,
            pre_clap_width,
            pre_clap_height,
            crop_x: clap_crop.map_or(0, |c| c.x as usize),
            crop_y: clap_crop.map_or(0, |c| c.y as usize),
            display_width: cropped_w as usize,
            display_height: cropped_h as usize,
            alloc_pref: opts.alloc_pref,
        };
        let source = StripFrameSource::Aom {
            primary: Box::new(primary_frame),
            alpha: alpha_frame.map(Box::new),
        };
        match StripConverter::try_new_from_source(source, strip_cfg, descriptor) {
            Ok(converter) => return Ok((converter, info)),
            Err(StripFrameSource::Aom { primary, alpha }) => {
                let sup_fallback = FrameSupplements {
                    exif: info.exif.clone(),
                    xmp: info.xmp.clone(),
                    gain_map: info.gain_map.clone(),
                    depth_map: info.depth_map.clone(),
                };
                info.width = pre_clap_width as u32;
                info.height = pre_clap_height as u32;
                let (pixels, converted_info) = super::aom::convert_aom_to_image(
                    *primary,
                    alpha.map(|a| *a),
                    props,
                    sup_fallback,
                    opts,
                    stop,
                )?;
                let desc = crate::convert::descriptor_with_cicp(pixels.format(), &converted_info);
                return Ok((
                    StripConverter::new_from_pixels(pixels.retag(desc)),
                    converted_info,
                ));
            }
            #[allow(unreachable_patterns)]
            Err(_) => unreachable!("Aom variant handed back"),
        }
    }

    let sup_fallback = FrameSupplements {
        exif: info.exif.clone(),
        xmp: info.xmp.clone(),
        gain_map: info.gain_map.clone(),
        depth_map: info.depth_map.clone(),
    };
    let (pixels, converted_info) = super::aom::convert_aom_to_image(
        primary_frame,
        alpha_frame,
        props,
        sup_fallback,
        opts,
        stop,
    )?;
    let desc = crate::convert::descriptor_with_cicp(pixels.format(), &converted_info);
    Ok((
        StripConverter::new_from_pixels(pixels.retag(desc)),
        converted_info,
    ))
}

impl ManagedAvifDecoder {
    /// Decode frames and return a StripConverter for cache-optimal streaming.
    ///
    /// For 8-bit color images, the decoded YUV frames are held in memory and
    /// converted strip-by-strip on demand. For 16-bit or monochrome, falls back
    /// to full-frame conversion (same allocation as `decode_full`).
    ///
    /// Returns `(StripConverter, ImageInfo)`.
    // WIP: will be wired up as the streaming decode entry point
    #[allow(dead_code)]
    pub(crate) fn decode_to_strip_converter(
        &mut self,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(crate::strip_convert::StripConverter, ImageInfo)> {
        self.decode_to_strip_converter_with_pulse(None, stop)
    }

    pub(crate) fn decode_to_strip_converter_with_pulse(
        &mut self,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(crate::strip_convert::StripConverter, ImageInfo)> {
        let conv_stop = crate::cancel::Stops(pulse, Some(stop));
        conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        if self.parser.is_overlay() || !self.parser.pre_transforms().is_empty() {
            let (pixels, info) = self.decode_full_with_pulse(pulse, stop)?;
            return Ok((
                crate::strip_convert::StripConverter::new_from_pixels(pixels),
                info,
            ));
        }

        let sel = crate::layer_select::LayerSelection::from_parser_primary(&self.parser)?;
        let decoded: Result<(
            super::frame_backend::DecodedAv1Frame,
            Option<super::frame_backend::DecodedAv1Frame>,
        )> = (|| {
            let primary_data = self
                .parser
                .primary_data()
                .map_err(|e| e.map_error(Error::Parse))?;
            let primary_frame = self.backend.decode_frame_with_selection_pulse(
                &primary_data,
                sel,
                "Failed to decode primary frame",
                pulse,
                stop,
            )?;

            conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

            let alpha_frame = if let Some(alpha_result) = self.parser.alpha_data() {
                let alpha_data = alpha_result.map_err(|e| e.map_error(Error::Parse))?;
                if self.backend.is_single_frame() {
                    Some(self.backend.decode_frame_with_pulse(
                        &alpha_data,
                        "Failed to decode alpha frame",
                        None,
                        &conv_stop,
                    )?)
                } else {
                    Some(self.backend.decode_frame_with_pulse(
                        &alpha_data,
                        "Failed to decode alpha frame",
                        pulse,
                        stop,
                    )?)
                }
            } else {
                None
            };
            Ok((primary_frame, alpha_frame))
        })();
        if pulse.is_some() {
            self.backend.clear_pulse();
        }
        let (primary_frame, alpha_frame) = decoded?;

        conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        let props = ContainerProps::from_parser(&self.parser, MetadataSource::Primary);
        // Optional XMP is discarded if its extent is unreadable/out-of-bounds,
        // matching probe_info and pre-unification strip conversion.
        let sup = self.supplements_lenient_xmp(MetadataSource::Primary);
        Av1FrameBackend::frame_to_strip_converter(
            primary_frame,
            alpha_frame,
            props,
            sup,
            self.convert_opts(),
            &conv_stop,
        )
    }

    /// Decode with row-level streaming to a sink.
    ///
    /// For grid images, processes one tile-row at a time: decode tiles,
    /// convert to RGB, stitch into the sink buffer, drop frames.
    ///
    /// For single 8-bit color images, the decoded YUV frame is converted
    /// strip-by-strip directly into the sink's buffers. This eliminates the
    /// full RGB allocation and keeps the working set in L2 cache.
    ///
    /// For 16-bit/monochrome images, falls back to full-frame conversion.
    pub fn decode_to_sink(
        &mut self,
        stop: &(impl Stop + ?Sized),
        sink: &mut dyn zencodec::decode::DecodeRowSink,
    ) -> Result<ImageInfo> {
        self.decode_to_sink_with_frame_info(stop, sink, |_, _, _, _| {}, |_, _| Ok(()))
    }

    #[allow(dead_code)]
    pub(crate) fn decode_to_sink_with_frame_info<S>(
        &mut self,
        stop: &(impl Stop + ?Sized),
        sink: &mut S,
        on_info: impl FnOnce(&mut S, &ImageInfo, bool, u64),
        on_row_end: impl FnMut(&mut S, &mut Option<PixelBuf>) -> Result<()>,
    ) -> Result<ImageInfo>
    where
        S: zencodec::decode::DecodeRowSink + ?Sized,
    {
        self.decode_to_sink_with_frame_info_pulse(None, stop, sink, on_info, on_row_end)
    }

    pub(crate) fn decode_to_sink_with_frame_info_pulse<S>(
        &mut self,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
        sink: &mut S,
        on_info: impl FnOnce(&mut S, &ImageInfo, bool, u64),
        mut on_row_end: impl FnMut(&mut S, &mut Option<PixelBuf>) -> Result<()>,
    ) -> Result<ImageInfo>
    where
        S: zencodec::decode::DecodeRowSink + ?Sized,
    {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        if !self.parser.is_overlay()
            && self.parser.pre_transforms().is_empty()
            && self.parser.grid_config().is_some()
        {
            return self
                .decode_grid_to_sink_with_frame_info_pulse(pulse, stop, sink, on_info, on_row_end);
        }

        // Single image (or full-raster fallback such as `iden`-wrapped grid / `iovl`):
        // strip conversion, then copy rows to sink.
        let (mut converter, info) = self.decode_to_strip_converter_with_pulse(pulse, stop)?;
        let retained_raster_bytes = converter.retained_raster_bytes();
        on_info(sink, &info, false, retained_raster_bytes);
        let width = converter.display_width() as u32;
        let height = converter.display_height() as u32;
        let desc = converter.descriptor();
        let strip_h = converter.optimal_strip_height();
        let bpp = desc.layout().bytes_per_pixel();

        sink.begin(width, height, desc.clone())
            .map_err(|e| crate::error::map_io_error(e))?;

        // Reusable strip buffer for conversion (lazily allocated per strip height;
        // dropped before `on_row_end` when `NegotiatingSink` needs conversion headroom).
        let mut strip_pixels: Option<PixelBuf> = None;

        let conv_stop = crate::cancel::Stops(pulse, Some(stop));
        let mut y_offset = 0usize;
        while y_offset < height as usize {
            conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

            let h = strip_h.min(height as usize - y_offset);
            if strip_pixels.as_ref().is_none_or(|b| b.height() != h as u32) {
                // Drop the previous strip before checking/allocating the shorter
                // final strip so the two strip buffers never coexist.
                drop(strip_pixels.take());
                if let Some(limit) = self.max_memory_bytes {
                    let strip_bytes = u64::from(width)
                        .saturating_mul(u64::from(h as u32))
                        .saturating_mul(bpp as u64);
                    let req = retained_raster_bytes.saturating_add(strip_bytes);
                    if req > limit {
                        return Err(at!(Error::ResourceLimit(format!(
                            "push_decoder strip buffer requires {req} bytes, exceeding max_memory_bytes {limit}"
                        ))));
                    }
                }
                strip_pixels = Some(
                    PixelBuf::new(width, h as u32, desc.clone())
                        .map_err(|_| at!(Error::OutOfMemory))?,
                );
            }

            {
                let strip_buf = strip_pixels.as_mut().expect("strip_pixels allocated");
                converter.convert_strip(y_offset, h, strip_buf)?;

                // Copy converted rows to sink buffer
                let mut sink_buf = sink
                    .provide_next_buffer(
                        zencodec::decode::RowStrip::new(y_offset as u32, width, h as u32),
                        &desc,
                    )
                    .map_err(|e| crate::error::map_io_error(e))?;

                let src = strip_buf.as_view();
                let row_bytes = width as usize * bpp;
                for row in 0..h {
                    let dst_row = sink_buf.row_mut(row as u32);
                    let src_row = src.row(row as u32);
                    dst_row[..row_bytes].copy_from_slice(&src_row[..row_bytes]);
                }
            }

            on_row_end(sink, &mut strip_pixels)?;
            y_offset += h;
        }

        sink.finish().map_err(|e| crate::error::map_io_error(e))?;

        Ok(info)
    }

    /// Stream a grid image tile-row by tile-row to a sink.
    fn decode_grid_to_sink_with_frame_info_pulse<S>(
        &mut self,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
        sink: &mut S,
        on_info: impl FnOnce(&mut S, &ImageInfo, bool, u64),
        mut on_row_end: impl FnMut(&mut S, &mut Option<PixelBuf>) -> Result<()>,
    ) -> Result<ImageInfo>
    where
        S: zencodec::decode::DecodeRowSink + ?Sized,
    {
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

        let grid_rows = grid_config.rows as usize;
        let cols = grid_config.columns as usize;
        check_grid_tile_count(grid_rows, cols, self.parser.grid_tile_count())?;

        let grid_info = self.probe_info()?;
        on_info(sink, &grid_info, true, 0);
        let output_width = grid_config.output_width as usize;
        let output_height = grid_config.output_height as usize;
        let (_, _, clap_crop) = crate::clap::CleanApertureCrop::resolve_dims(
            grid_config.output_width,
            grid_config.output_height,
            self.parser.clean_aperture().copied(),
            grid_info.chroma_sampling,
            self.apply_clean_aperture,
        )?;
        let crop_x = clap_crop.map_or(0, |c| c.x as usize);
        let crop_y = clap_crop.map_or(0, |c| c.y as usize);
        let crop_w = clap_crop.map_or(output_width, |c| c.width as usize);
        let crop_h = clap_crop.map_or(output_height, |c| c.height as usize);

        let mut y_offset = 0usize;
        let mut emitted_y = 0u32;
        let mut began = false;
        let mut expected_tile: Option<(u32, u32, PixelFormat)> = None;

        let conv_stop = crate::cancel::Stops(pulse, Some(stop));
        let is_single_frame = self.backend.is_single_frame();
        let tile_count = grid_rows.saturating_mul(cols);
        let mut tile_batch = super::frame_backend::AomBatchPulse::new(
            is_single_frame
                .then_some(pulse)
                .flatten()
                .map(|p| p.as_pulse()),
            tile_count,
            "tile",
        );
        let res: Result<()> = (|| {
            for grid_row in 0..grid_rows {
                conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

                // Decode, convert, and blit one tile at a time directly into the sink
                // buffer so peak memory stays `strip + 1 tile` instead of retaining all tiles.
                let tile0_idx = grid_row * cols;
                let tile0_data = self
                    .parser
                    .tile_data(tile0_idx)
                    .map_err(|e| e.map_error(Error::Parse))?;
                let sel0 =
                    crate::layer_select::LayerSelection::from_parser_tile(&self.parser, tile0_idx)?;
                let frame0 = if is_single_frame {
                    tile_batch.next_item(|p| {
                        self.backend.decode_frame_with_selection_borrowed_pulse(
                            &tile0_data,
                            sel0,
                            "Failed to decode grid tile",
                            p,
                            &conv_stop,
                        )
                    })?
                } else {
                    self.backend.decode_frame_with_selection_pulse(
                        &tile0_data,
                        sel0,
                        "Failed to decode grid tile",
                        pulse,
                        stop,
                    )?
                };
                let (tw0, th0, tbd0, tmono0) = frame0.dims_depth_mono();
                if tw0 == 0 || th0 == 0 {
                    return Err(at!(Error::Malformed("grid tile has zero dimensions")));
                }
                if (tw0 as usize).saturating_mul(cols) < output_width
                    || (th0 as usize).saturating_mul(grid_rows) < output_height
                {
                    return Err(at!(Error::Malformed(
                        "grid tiles do not cover the declared output dimensions"
                    )));
                }
                let row_h = (th0 as usize).min(output_height.saturating_sub(y_offset));
                let row_y0 = y_offset;
                let row_y1 = y_offset + row_h;
                y_offset = row_y1;
                let ov_y0 = row_y0.max(crop_y);
                let ov_y1 = row_y1.min(crop_y + crop_h);
                let overlaps = row_h > 0 && ov_y0 < ov_y1;
                let strip_h = if overlaps { ov_y1 - ov_y0 } else { 0 };
                check_tile_row_strip_budget(
                    self.max_memory_bytes,
                    TileRowBudgetSpec {
                        tile_w: tw0,
                        tile_h: th0,
                        bit_depth: tbd0,
                        is_monochrome: tmono0,
                        native_gray: self.native_gray,
                        prefer_8bit: self.prefer_8bit,
                        strip_w: if overlaps { crop_w as u32 } else { 0 },
                        strip_h: strip_h as u32,
                        strip_bpp: None,
                    },
                )?;

                let pixels0 = self.convert_tile_frame(frame0, &conv_stop)?;
                check_grid_tile_uniformity(&mut expected_tile, &pixels0)?;
                if row_h == 0 {
                    break;
                }
                if !overlaps {
                    drop(pixels0);
                    for col in 1..cols {
                        conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                        let tile_idx = grid_row * cols + col;
                        let tile_data = self
                            .parser
                            .tile_data(tile_idx)
                            .map_err(|e| e.map_error(Error::Parse))?;
                        let sel = crate::layer_select::LayerSelection::from_parser_tile(
                            &self.parser,
                            tile_idx,
                        )?;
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
                        let (tw, th, tbd, tmono) = frame.dims_depth_mono();
                        check_tile_row_strip_budget(
                            self.max_memory_bytes,
                            TileRowBudgetSpec {
                                tile_w: tw,
                                tile_h: th,
                                bit_depth: tbd,
                                is_monochrome: tmono,
                                native_gray: self.native_gray,
                                prefer_8bit: self.prefer_8bit,
                                strip_w: 0,
                                strip_h: 0,
                                strip_bpp: None,
                            },
                        )?;
                        let pixels = self.convert_tile_frame(frame, &conv_stop)?;
                        check_grid_tile_uniformity(&mut expected_tile, &pixels)?;
                    }
                    continue;
                }

                let local_y0 = ov_y0 - row_y0;
                // Get descriptor from the first tile, described with the container's
                // CICP (zenavif#37) — the streaming grid path does the same.
                let desc = crate::convert::descriptor_with_cicp(pixels0.format(), &grid_info);
                let bpp = desc.layout().bytes_per_pixel();
                let tile_w = pixels0.width() as usize;

                // Signal begin on the first overlapping strip.
                if !began {
                    sink.begin(crop_w as u32, crop_h as u32, desc.clone())
                        .map_err(|e| crate::error::map_io_error(e))?;
                    began = true;
                }

                // Provide buffer from sink and blit one tile at a time directly into it.
                let mut sink_buf = sink
                    .provide_next_buffer(
                        zencodec::decode::RowStrip::new(emitted_y, crop_w as u32, strip_h as u32),
                        &desc,
                    )
                    .map_err(|e| crate::error::map_io_error(e))?;
                blit_tile_into_strip_view(
                    &pixels0,
                    0,
                    tile_w,
                    &mut sink_buf,
                    crop_x,
                    crop_w,
                    local_y0,
                    strip_h,
                    bpp,
                );
                drop(pixels0);

                for col in 1..cols {
                    conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                    let tile_idx = grid_row * cols + col;
                    let tile_data = self
                        .parser
                        .tile_data(tile_idx)
                        .map_err(|e| e.map_error(Error::Parse))?;
                    let sel = crate::layer_select::LayerSelection::from_parser_tile(
                        &self.parser,
                        tile_idx,
                    )?;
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
                    let (tw, th, tbd, tmono) = frame.dims_depth_mono();
                    check_tile_row_strip_budget(
                        self.max_memory_bytes,
                        TileRowBudgetSpec {
                            tile_w: tw,
                            tile_h: th,
                            bit_depth: tbd,
                            is_monochrome: tmono,
                            native_gray: self.native_gray,
                            prefer_8bit: self.prefer_8bit,
                            strip_w: crop_w as u32,
                            strip_h: strip_h as u32,
                            strip_bpp: Some(bpp as u64),
                        },
                    )?;
                    let pixels = self.convert_tile_frame(frame, &conv_stop)?;
                    check_grid_tile_uniformity(&mut expected_tile, &pixels)?;
                    blit_tile_into_strip_view(
                        &pixels,
                        col,
                        tile_w,
                        &mut sink_buf,
                        crop_x,
                        crop_w,
                        local_y0,
                        strip_h,
                        bpp,
                    );
                }

                drop(sink_buf);
                on_row_end(sink, &mut None)?;
                emitted_y += strip_h as u32;
            }
            Ok(())
        })();
        if pulse.is_some() {
            self.backend.clear_pulse();
        }
        res?;

        if began {
            sink.finish().map_err(|e| crate::error::map_io_error(e))?;
        }

        self.probe_info()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingRowSink {
        width: u32,
        height: u32,
        rows: u32,
        buf: Option<PixelBuf>,
    }

    impl RecordingRowSink {
        fn new() -> Self {
            Self {
                width: 0,
                height: 0,
                rows: 0,
                buf: None,
            }
        }
    }

    impl zencodec::decode::DecodeRowSink for RecordingRowSink {
        fn begin(
            &mut self,
            width: u32,
            height: u32,
            descriptor: PixelFormat,
        ) -> std::result::Result<(), zencodec::decode::SinkError> {
            self.width = width;
            self.height = height;
            self.buf = Some(
                PixelBuf::new(width, 64.min(height.max(1)), descriptor)
                    .map_err(|e| std::io::Error::other(e.to_string()))?,
            );
            Ok(())
        }

        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> std::result::Result<zenpixels::PixelViewMut<'_>, zencodec::decode::SinkError> {
            self.rows += strip.height;
            let need_realloc = self
                .buf
                .as_ref()
                .is_none_or(|b| b.width() != strip.width || b.height() < strip.height);
            if need_realloc {
                self.buf = Some(
                    PixelBuf::new(strip.width, strip.height, descriptor.clone())
                        .map_err(|e| std::io::Error::other(e.to_string()))?,
                );
            }
            Ok(self.buf.as_mut().expect("buf initialized").as_view_mut())
        }

        fn finish(&mut self) -> std::result::Result<(), zencodec::decode::SinkError> {
            Ok(())
        }
    }

    fn make_xmp_extent_oob(orig: &[u8]) -> Vec<u8> {
        let mut pos = 0usize;
        let (mut ftyp_payload, mut meta_payload, mut meta_offset) = (&[][..], &[][..], 0u64);
        while pos + 8 <= orig.len() {
            let sz = u32::from_be_bytes(orig[pos..pos + 4].try_into().unwrap()) as usize;
            let ty = &orig[pos + 4..pos + 8];
            if ty == b"ftyp" {
                ftyp_payload = &orig[pos + 8..pos + sz];
            } else if ty == b"meta" {
                meta_payload = &orig[pos + 8..pos + sz];
                meta_offset = pos as u64;
            }
            pos += sz;
        }
        let sparse = zenavif_parse::SparseAvifMeta::parse(
            ftyp_payload,
            meta_payload,
            meta_offset,
            &zenavif_parse::DecodeConfig::default(),
            &enough::Unstoppable,
        )
        .unwrap();
        let xmp_ext = sparse.xmp_extents().expect("fixture has XMP");
        let (xmp_off, xmp_len) = match xmp_ext.extents()[0] {
            zenavif_parse::ExtentSource::FileRange { offset, len } => (offset as u32, len as u32),
            _ => panic!("expected FileRange XMP extent"),
        };
        let mut out = orig.to_vec();
        let meta_pos = out.windows(4).position(|w| w == b"meta").unwrap();
        let iloc_rel = out[meta_pos..]
            .windows(4)
            .position(|w| w == b"iloc")
            .unwrap();
        let iloc_start = meta_pos + iloc_rel;
        let pair = [xmp_off.to_be_bytes(), xmp_len.to_be_bytes()].concat();
        let rel = out[iloc_start..]
            .windows(pair.len())
            .position(|w| w == pair.as_slice())
            .expect("find XMP offset+len in iloc");
        let len_pos = iloc_start + rel + 4;
        out[len_pos..len_pos + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        out
    }

    #[test]
    fn oob_optional_xmp_delivers_pixels_on_strip_and_row_sink_paths() {
        // Git-tracked fixture (clean checkout safe).
        let orig =
            std::fs::read("zenavif-parse/tests/colors-animated-8bpc-alpha-exif-xmp.avif").unwrap();
        let mutated = make_xmp_extent_oob(&orig);
        let parser = zenavif_parse::AvifParser::from_bytes(&mutated).unwrap();
        assert!(
            parser.xmp().is_some_and(|r| r.is_err()),
            "mutated XMP extent must fail when read explicitly"
        );

        // 1. ManagedAvifDecoder::decode_to_strip_converter
        let mut dec1 = ManagedAvifDecoder::new(&mutated, &crate::DecoderConfig::default()).unwrap();
        let (mut conv, info) = dec1
            .decode_to_strip_converter(&enough::Unstoppable)
            .unwrap();
        assert!(info.xmp.is_none());
        let strip_h = conv.optimal_strip_height().min(conv.display_height());
        let mut strip = PixelBuf::new(
            conv.display_width() as u32,
            strip_h as u32,
            conv.descriptor(),
        )
        .unwrap();
        conv.convert_strip(0, strip_h, &mut strip).unwrap();

        // 2. ManagedAvifDecoder::decode_to_sink
        let mut dec2 = ManagedAvifDecoder::new(&mutated, &crate::DecoderConfig::default()).unwrap();
        let mut sink = RecordingRowSink::new();
        let sink_info = dec2
            .decode_to_sink(&enough::Unstoppable, &mut sink)
            .unwrap();
        assert!(sink_info.xmp.is_none());
        assert_eq!(sink.rows, sink_info.height);

        // 3. zencodec StreamingDecode
        use zencodec::decode::{DecodeJob as _, DecoderConfig as _, StreamingDecode as _};
        let mut stream = crate::AvifDecoderConfig::new()
            .job()
            .streaming_decoder(std::borrow::Cow::Borrowed(&mutated), &[])
            .unwrap();
        let mut streamed_rows = 0u32;
        while let Some((_y, batch)) = stream.next_batch().unwrap() {
            streamed_rows += batch.height();
        }
        assert_eq!(streamed_rows, sink_info.height);
    }

    fn assert_strip_matches_full(
        data: &[u8],
        backend: crate::DecodeBackend,
        prefer_8bit: bool,
        native_gray: bool,
        apply_clap: bool,
    ) {
        let cfg = crate::DecoderConfig::new()
            .threads(1)
            .decode_backend(backend)
            .prefer_8bit(prefer_8bit)
            .apply_clean_aperture(apply_clap);
        let mut full_dec = ManagedAvifDecoder::new(data, &cfg).unwrap();
        full_dec.set_native_gray(native_gray);
        let (full_px, full_info) = full_dec.decode_full(&enough::Unstoppable).unwrap();

        let mut strip_dec = ManagedAvifDecoder::new(data, &cfg).unwrap();
        strip_dec.set_native_gray(native_gray);
        let (mut conv, strip_info) = strip_dec
            .decode_to_strip_converter(&enough::Unstoppable)
            .unwrap();
        assert!(
            conv.is_true_streaming(),
            "expected true streaming StripConverter for backend={backend:?} prefer_8bit={prefer_8bit} native_gray={native_gray}"
        );
        assert_eq!(
            (strip_info.width, strip_info.height),
            (full_info.width, full_info.height)
        );
        assert_eq!(conv.display_width() as u32, full_px.width());
        assert_eq!(conv.display_height() as u32, full_px.height());
        assert_eq!(conv.descriptor(), *full_px.format());

        let w = conv.display_width();
        let h = conv.display_height();
        let bpp = conv.descriptor().layout().bytes_per_pixel();
        let strip_h = conv.optimal_strip_height().min(h.max(1));
        let mut y = 0usize;
        let full_view = full_px.as_view();
        while y < h {
            let cur_h = strip_h.min(h - y);
            let mut strip = PixelBuf::new(w as u32, cur_h as u32, conv.descriptor()).unwrap();
            conv.convert_strip(y, cur_h, &mut strip).unwrap();
            let s_view = strip.as_view();
            for row in 0..cur_h {
                assert_eq!(
                    &s_view.row(row as u32)[..w * bpp],
                    &full_view.row((y + row) as u32)[..w * bpp],
                    "strip pixel mismatch at y={} backend={backend:?}",
                    y + row
                );
            }
            y += cur_h;
        }
    }

    #[test]
    fn strip_converter_true_streaming_and_parity_mono_and_10bit_clap() {
        let fixtures = [
            "tests/vectors/zenavif/mono_5x3_8b_full.avif",
            "tests/vectors/zenavif/mono_gradient_10b_full.avif",
            "tests/vectors/libavif/kodim03_yuv420_8bpc.avif",
            "tests/vectors/libavif/clap_irot_imir_non_essential.avif",
        ];
        let backends = [
            crate::DecodeBackend::Rav1dSafe,
            #[cfg(feature = "zenav1-aom")]
            crate::DecodeBackend::Zenav1Aom,
        ];
        for path in fixtures {
            let data = std::fs::read(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
            for &backend in &backends {
                for prefer_8bit in [false, true] {
                    for native_gray in [false, true] {
                        for apply_clap in [true, false] {
                            assert_strip_matches_full(
                                &data,
                                backend,
                                prefer_8bit,
                                native_gray,
                                apply_clap,
                            );
                        }
                    }
                }
            }
        }
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn strip_converter_true_streaming_and_parity_10_and_12bit_color_and_alpha() {
        use rgb::Rgba;
        let stop = almost_enough::StopToken::new(enough::Unstoppable);
        let pixels: Vec<Rgba<u16>> = (0..24 * 16)
            .map(|i| {
                let x = (i % 24) as u16;
                let y = (i / 24) as u16;
                Rgba {
                    r: x * 2700,
                    g: y * 4000,
                    b: (x ^ y) * 2000,
                    a: if (x + y).is_multiple_of(5) {
                        32768
                    } else {
                        65535
                    },
                }
            })
            .collect();
        let img = imgref::Img::new(pixels.as_slice(), 24, 16);
        let speed_10 = if cfg!(feature = "encode-ravif") {
            10
        } else {
            6
        };
        let cfg_10 = crate::EncoderConfig::new()
            .quality(85.0)
            .speed(speed_10)
            .bit_depth(crate::EncodeBitDepth::Ten);
        let enc10 = crate::encode_rgba16(img, &cfg_10, stop.clone())
            .unwrap()
            .avif_file;
        for prefer_8bit in [false, true] {
            assert_strip_matches_full(
                &enc10,
                crate::DecodeBackend::Rav1dSafe,
                prefer_8bit,
                false,
                true,
            );
            #[cfg(feature = "zenav1-aom")]
            assert_strip_matches_full(
                &enc10,
                crate::DecodeBackend::Zenav1Aom,
                prefer_8bit,
                false,
                true,
            );
        }

        // Also test 12-bit color in-memory when zenav1-aom-encode is enabled
        #[cfg(feature = "zenav1-aom-encode")]
        {
            use rgb::Rgb;
            let rgb12: Vec<Rgb<u16>> = pixels.iter().map(|p| p.rgb()).collect();
            let img12 = imgref::Img::new(rgb12.as_slice(), 24, 16);
            let cfg_12 = crate::EncoderConfig::new()
                .quality(85.0)
                .speed(8)
                .backend(crate::Av1Backend::Zenav1Aom)
                .bit_depth(crate::EncodeBitDepth::Twelve);
            let enc12 = crate::encode_rgb16(img12, &cfg_12, stop).unwrap().avif_file;
            for prefer_8bit in [false, true] {
                assert_strip_matches_full(
                    &enc12,
                    crate::DecodeBackend::Rav1dSafe,
                    prefer_8bit,
                    false,
                    true,
                );
                #[cfg(feature = "zenav1-aom")]
                assert_strip_matches_full(
                    &enc12,
                    crate::DecodeBackend::Zenav1Aom,
                    prefer_8bit,
                    false,
                    true,
                );
            }
        }
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn strip_converter_true_streaming_and_parity_8_and_10bit_gbr_identity() {
        use rgb::{Rgb, Rgba};
        let stop = almost_enough::StopToken::new(enough::Unstoppable);
        let rgb8_pixels: Vec<Rgb<u8>> = (0..24 * 16)
            .map(|i| {
                let x = (i % 24) as u8;
                let y = (i / 24) as u8;
                Rgb {
                    r: x.wrapping_mul(10),
                    g: y.wrapping_mul(15),
                    b: (x ^ y).wrapping_mul(8),
                }
            })
            .collect();
        let rgba8_pixels: Vec<Rgba<u8>> = rgb8_pixels
            .iter()
            .enumerate()
            .map(|(i, &p)| Rgba {
                r: p.r,
                g: p.g,
                b: p.b,
                a: if i % 5 == 0 { 128 } else { 255 },
            })
            .collect();
        let rgb16_pixels: Vec<Rgb<u16>> = rgb8_pixels
            .iter()
            .map(|&p| Rgb {
                r: u16::from(p.r) * 257,
                g: u16::from(p.g) * 257,
                b: u16::from(p.b) * 257,
            })
            .collect();
        let rgba16_pixels: Vec<Rgba<u16>> = rgba8_pixels
            .iter()
            .map(|&p| Rgba {
                r: u16::from(p.r) * 257,
                g: u16::from(p.g) * 257,
                b: u16::from(p.b) * 257,
                a: u16::from(p.a) * 257,
            })
            .collect();

        let cfg8 = crate::EncoderConfig::new()
            .quality(90.0)
            .speed(10)
            .color_model(crate::EncodeColorModel::Rgb)
            .bit_depth(crate::EncodeBitDepth::Eight);
        let speed_10 = if cfg!(feature = "encode-ravif") {
            10
        } else {
            6
        };
        let cfg10 = crate::EncoderConfig::new()
            .quality(90.0)
            .speed(speed_10)
            .color_model(crate::EncodeColorModel::Rgb)
            .bit_depth(crate::EncodeBitDepth::Ten);

        let samples = [
            crate::encode_rgb8(imgref::Img::new(&rgb8_pixels, 24, 16), &cfg8, stop.clone())
                .unwrap()
                .avif_file,
            crate::encode_rgba8(imgref::Img::new(&rgba8_pixels, 24, 16), &cfg8, stop.clone())
                .unwrap()
                .avif_file,
            crate::encode_rgb16(
                imgref::Img::new(&rgb16_pixels, 24, 16),
                &cfg10,
                stop.clone(),
            )
            .unwrap()
            .avif_file,
            crate::encode_rgba16(imgref::Img::new(&rgba16_pixels, 24, 16), &cfg10, stop)
                .unwrap()
                .avif_file,
        ];

        for avif in &samples {
            for prefer_8bit in [false, true] {
                assert_strip_matches_full(
                    avif,
                    crate::DecodeBackend::Rav1dSafe,
                    prefer_8bit,
                    false,
                    true,
                );
                #[cfg(feature = "zenav1-aom")]
                assert_strip_matches_full(
                    avif,
                    crate::DecodeBackend::Zenav1Aom,
                    prefer_8bit,
                    false,
                    true,
                );
            }
        }
    }

    #[test]
    fn strip_converter_rejects_subsampled_gbr_identity() {
        let data = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif")
            .expect("read kodim03_yuv420_8bpc.avif");
        let cfg = crate::DecoderConfig::new().threads(1);
        let mut dec = ManagedAvifDecoder::new(&data, &cfg).unwrap();
        let primary_data = dec.parser.primary_data().unwrap();
        let primary_frame = dec
            .backend
            .rav1d_mut()
            .unwrap()
            .decode_frame(&primary_data, "test", &enough::Unstoppable)
            .unwrap();
        let nclx = zenavif_parse::ColorInformation::Nclx {
            color_primaries: 1,
            transfer_characteristics: 13,
            matrix_coefficients: 0, // Identity (MC=0)
            full_range: true,
        };
        let props = ContainerProps {
            nclx: Some(&nclx),
            color: Some(&nclx),
            premultiplied_alpha: false,
            spatial: zenavif_parse::AnimationSpatialMetadata::default(),
            content_light_level: None,
            mastering_display: None,
        };
        let opts = FrameConvertOpts {
            prefer_8bit: false,
            native_gray: false,
            apply_clean_aperture: true,
            alloc_pref: crate::alloc_util::AllocPref::CodecDefault,
        };
        // StripConverter::try_new_from_source itself rejects non-4:4:4 identity
        let bad_cfg = StripConfig {
            chroma_sampling: ChromaSampling::Cs420,
            bit_depth: 8,
            yuv_range: crate::yuv_convert::YuvRange::Full,
            yuv_matrix: crate::yuv_convert::YuvMatrix::Bt709,
            is_identity: true,
            alpha_range: ColorRange::Full,
            alpha_bit_depth: 8,
            premultiplied: false,
            native_gray: false,
            prefer_8bit: false,
            buffer_width: primary_frame.width() as usize,
            buffer_height: primary_frame.height() as usize,
            pre_clap_width: primary_frame.width() as usize,
            pre_clap_height: primary_frame.height() as usize,
            crop_x: 0,
            crop_y: 0,
            display_width: primary_frame.width() as usize,
            display_height: primary_frame.height() as usize,
            alloc_pref: crate::alloc_util::AllocPref::CodecDefault,
        };
        let rejected = StripConverter::try_new_from_source(
            StripFrameSource::Rav1d {
                primary: primary_frame,
                alpha: None,
            },
            bad_cfg,
            PixelFormat::RGB8_SRGB,
        );
        let Err(StripFrameSource::Rav1d {
            primary: primary_frame,
            ..
        }) = rejected
        else {
            panic!("expected StripConverter to reject non-4:4:4 identity");
        };
        // Note: kodim03 bitstream signals BT.601 (which overrides nclx MC=0),
        // so test StripConverter's rejection directly via StripConfig above and
        // confirm non-4:4:4 MC=0 bitstream rejection via frame_convert.
        let _ = (props, opts, primary_frame);
    }
}
