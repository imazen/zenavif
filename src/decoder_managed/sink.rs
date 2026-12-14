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
use super::grid::{check_grid_tile_count, stitch_tile_row_into_view, validate_grid_row_coverage};
use super::metadata::MetadataSource;
use crate::error::{Error, Result};
use crate::image::{ChromaSampling, ColorRange, ImageInfo};
use crate::pixel::PixelBufExt as _;
use enough::Stop;
use rav1d_safe::Frame;
use whereat::at;
use zenpixels::{PixelBuf, PixelFormat};

/// Build a [`StripConverter`](crate::strip_convert::StripConverter) from decoded
/// rav1d primary (+ optional alpha) frames.
pub(crate) fn rav1d_frame_to_strip_converter(
    primary_frame: Frame,
    alpha_frame: Option<Frame>,
    props: ContainerProps<'_>,
    sup: FrameSupplements,
    opts: FrameConvertOpts,
    stop: &(impl Stop + ?Sized),
) -> Result<(crate::strip_convert::StripConverter, ImageInfo)> {
    let info = build_rav1d_frame_info(&primary_frame, alpha_frame.is_some(), props, sup);
    let bit_depth = primary_frame.bit_depth();
    let chroma_sampling = info.chroma_sampling;
    let buffer_width = primary_frame.width() as usize;
    let buffer_height = primary_frame.height() as usize;
    let display_width = info.width as usize;
    let display_height = info.height as usize;

    if let Some(ref af) = alpha_frame {
        check_rav1d_alpha_dims(af, display_width, display_height)?;
    }

    let resolved =
        resolved_matrix_from_nclx(info.matrix_coefficients, info.color_primaries, props.nclx)?;
    let can_strip = bit_depth == 8
        && !matches!(chroma_sampling, ChromaSampling::Monochrome)
        && buffer_width == display_width
        && buffer_height == display_height
        // Identity (GBR reorder, no matrix) and SMPTE-240M (no
        // in-house table) take the full-conversion path below.
        && resolved.to_our().is_some();

    let mut strip = None;
    let mut fallback_frames = Some((primary_frame, alpha_frame));
    if can_strip {
        let (primary_frame, alpha_frame) = fallback_frames
            .take()
            .expect("frames present before try_new");
        let alpha_range = alpha_frame
            .as_ref()
            .map(|f| convert_color_range(f.color_info().color_range))
            .unwrap_or(ColorRange::Full);

        // Describe the strips with the container's CICP. These two
        // constants are the *only* place a strip descriptor is minted for
        // the 8-bit path, so stamping here is what makes the streaming and
        // row-sink outputs colour-describe their pixels the same way the
        // buffered decode does (zenavif#37) — the adapter above is too
        // late, it only sees whatever this announced.
        let descriptor = crate::convert::descriptor_with_cicp(
            &if alpha_frame.is_some() {
                PixelFormat::RGBA8_SRGB
            } else {
                PixelFormat::RGB8_SRGB
            },
            &info,
        );

        match crate::strip_convert::StripConverter::try_new(
            primary_frame,
            alpha_frame,
            chroma_sampling,
            to_our_yuv_range(info.color_range),
            resolved
                .to_our()
                .expect("can_strip guarantees an in-house matrix"),
            alpha_range,
            props.premultiplied_alpha,
            display_width,
            display_height,
            buffer_width,
            buffer_height,
            descriptor,
        ) {
            Ok(converter) => strip = Some(converter),
            // `can_strip` and `try_new` disagreed on strip support
            // (defense in depth, zenavif#18): take the full-conversion
            // fallback instead of aborting.
            Err(frames) => fallback_frames = Some(frames),
        }
    }
    let converter = match (strip, fallback_frames) {
        (Some(converter), _) => converter,
        (None, Some((primary_frame, alpha_frame))) => {
            // Fallback: full conversion for 16-bit, monochrome, or
            // cropped images. This arm mints its descriptor separately
            // from the 8-bit one above, so it needs the same CICP stamp —
            // it is the arm every 10/12-bit HDR file takes, i.e. exactly
            // the one zenavif#37 was reported against.
            let sup_fallback = FrameSupplements {
                exif: info.exif.clone(),
                xmp: info.xmp.clone(),
                gain_map: info.gain_map.clone(),
                depth_map: info.depth_map.clone(),
            };
            let (pixels, _) = convert_rav1d_to_image(
                primary_frame,
                alpha_frame,
                props,
                sup_fallback,
                opts,
                stop,
            )?;
            let desc = crate::convert::descriptor_with_cicp(pixels.format(), &info);
            crate::strip_convert::StripConverter::new_from_pixels(pixels.retag(desc))
        }
        (None, None) => unreachable!("frames either converted or handed back"),
    };

    Ok((converter, info))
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
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        let primary_data = self
            .parser
            .primary_data()
            .map_err(|e| e.map_error(Error::Parse))?;
        let primary_frame =
            self.backend
                .decode_frame(&primary_data, "Failed to decode primary frame", stop)?;

        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        let alpha_frame = if let Some(alpha_result) = self.parser.alpha_data() {
            let alpha_data = alpha_result.map_err(|e| e.map_error(Error::Parse))?;
            Some(
                self.backend
                    .decode_frame(&alpha_data, "Failed to decode alpha frame", stop)?,
            )
        } else {
            None
        };

        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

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
            stop,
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
        self.decode_to_sink_with_frame_info(stop, sink, |_, _| {})
    }

    pub(crate) fn decode_to_sink_with_frame_info<S>(
        &mut self,
        stop: &(impl Stop + ?Sized),
        sink: &mut S,
        on_info: impl FnOnce(&mut S, &ImageInfo),
    ) -> Result<ImageInfo>
    where
        S: zencodec::decode::DecodeRowSink + ?Sized,
    {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        if self.backend.is_zenav1_aom() {
            return Err(at!(Error::Unsupported(
                "DecodeBackend::Zenav1Aom does not stream to a row sink yet; use \
                 Rav1dSafe or the whole-image decode entry points"
            )));
        }

        if self.parser.grid_config().is_some() {
            return self.decode_grid_to_sink_with_frame_info(stop, sink, on_info);
        }

        // Single image: strip conversion, then copy rows to sink
        let (mut converter, info) = self.decode_to_strip_converter(stop)?;
        on_info(sink, &info);
        let width = converter.display_width() as u32;
        let height = converter.display_height() as u32;
        let desc = converter.descriptor();
        let strip_h = converter.optimal_strip_height();
        let bpp = desc.layout().bytes_per_pixel();

        sink.begin(width, height, desc.clone())
            .map_err(|e| at!(Error::Io(e.to_string())))?;

        // Reusable strip buffer for conversion
        let mut strip_pixels = PixelBuf::new(width, strip_h as u32, desc.clone())
            .map_err(|_| at!(Error::OutOfMemory))?;

        let mut y_offset = 0usize;
        while y_offset < height as usize {
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

            let h = strip_h.min(height as usize - y_offset);

            // Resize strip buffer for the last (possibly shorter) strip
            if h < strip_h {
                strip_pixels = PixelBuf::new(width, h as u32, desc.clone())
                    .map_err(|_| at!(Error::OutOfMemory))?;
            }

            converter.convert_strip(y_offset, h, &mut strip_pixels)?;

            // Copy converted rows to sink buffer
            let mut sink_buf = sink
                .provide_next_buffer(
                    zencodec::decode::RowStrip::new(y_offset as u32, width, h as u32),
                    &desc,
                )
                .map_err(|e| at!(Error::Io(e.to_string())))?;

            let src = strip_pixels.as_view();
            let row_bytes = width as usize * bpp;
            for row in 0..h {
                let dst_row = sink_buf.row_mut(row as u32);
                let src_row = src.row(row as u32);
                dst_row[..row_bytes].copy_from_slice(&src_row[..row_bytes]);
            }

            y_offset += h;
        }

        sink.finish().map_err(|e| at!(Error::Io(e.to_string())))?;

        Ok(info)
    }

    /// Stream a grid image tile-row by tile-row to a sink.
    fn decode_grid_to_sink_with_frame_info<S>(
        &mut self,
        stop: &(impl Stop + ?Sized),
        sink: &mut S,
        on_info: impl FnOnce(&mut S, &ImageInfo),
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
        on_info(sink, &grid_info);
        let output_width = grid_config.output_width as usize;
        let output_height = grid_config.output_height as usize;

        let mut y_offset = 0u32;
        let mut began = false;
        let mut expected_tile: Option<(u32, u32, PixelFormat)> = None;

        for grid_row in 0..grid_rows {
            stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

            // Decode and convert tiles for this row one at a time.
            // Each tile is decoded then converted before the next, so at most
            // one raw Frame + one converted PixelBuf per tile is live.
            let mut row_tiles: Vec<PixelBuf> = Vec::with_capacity(cols);
            for col in 0..cols {
                let tile_idx = grid_row * cols + col;
                let tile_data = self
                    .parser
                    .tile_data(tile_idx)
                    .map_err(|e| e.map_error(Error::Parse))?;
                let frame =
                    self.backend
                        .decode_frame(&tile_data, "Failed to decode grid tile", stop)?;
                let pixels = self.convert_tile_frame(frame, stop)?;
                row_tiles.push(pixels);
            }

            validate_grid_row_coverage(
                &row_tiles,
                &mut expected_tile,
                grid_rows,
                cols,
                output_width,
                output_height,
            )?;

            // Get descriptor and tile height from the first tile, described
            // with the container's CICP (zenavif#37) — the streaming grid path
            // does the same to its stitched strips.
            let desc = crate::convert::descriptor_with_cicp(row_tiles[0].format(), &grid_info);
            let bpp = desc.layout().bytes_per_pixel();
            let tile_h = row_tiles[0].height() as usize;

            // Last tile-row may be clipped to output dimensions
            let strip_h = tile_h.min(output_height.saturating_sub(y_offset as usize));
            if strip_h == 0 {
                break;
            }

            // Signal begin on the first strip
            if !began {
                sink.begin(output_width as u32, output_height as u32, desc.clone())
                    .map_err(|e| at!(Error::Io(e.to_string())))?;
                began = true;
            }

            // Provide buffer from sink and stitch tiles into it
            let mut sink_buf = sink
                .provide_next_buffer(
                    zencodec::decode::RowStrip::new(y_offset, output_width as u32, strip_h as u32),
                    &desc,
                )
                .map_err(|e| at!(Error::Io(e.to_string())))?;
            stitch_tile_row_into_view(&row_tiles, &mut sink_buf, output_width, strip_h, bpp);

            y_offset += strip_h as u32;
        }

        if began {
            sink.finish().map_err(|e| at!(Error::Io(e.to_string())))?;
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
}
