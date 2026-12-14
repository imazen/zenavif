//! The decoder handle itself: construction, the rav1d frame-decode
//! plumbing, and the whole-image entry points.
//!
//! `decode_frame` handles independent still-image items and relays caller
//! cancellation to rav1d. The retained decoder also serves animation frames.

use super::frame_backend::{Av1FrameBackend, DecodedAv1Frame};
use super::frame_convert::{ContainerProps, FrameConvertOpts, FrameSupplements};
use super::metadata::MetadataSource;
use crate::config::DecoderConfig;
use crate::error::{Error, Result, error_from_rav1d};
use crate::image::ImageInfo;
use enough::Stop;
use rav1d_safe::{Decoder as Rav1dDecoder, Frame};
use whereat::at;
use zenpixels::PixelBuf;

pub(crate) struct ManagedRav1d {
    decoder: Rav1dDecoder,
    reusable: bool,
}

struct InvalidateOnUnwind<'a>(Option<&'a mut bool>);

impl InvalidateOnUnwind<'_> {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for InvalidateOnUnwind<'_> {
    fn drop(&mut self) {
        if let Some(reusable) = self.0.take() {
            *reusable = false;
        }
    }
}

impl ManagedRav1d {
    pub(super) fn new(decoder: Rav1dDecoder) -> Self {
        Self {
            decoder,
            reusable: true,
        }
    }

    pub(super) fn clear_pulse(&mut self) {
        self.decoder.set_pulse(None);
    }

    pub(super) fn with_decoder_pulse<T>(
        &mut self,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
        decode: impl FnOnce(&mut Rav1dDecoder) -> Result<T>,
    ) -> Result<T> {
        if !self.reusable {
            return Err(at!(Error::InvalidState(
                "rav1d decoder panicked; create a new AVIF decoder".into()
            )));
        }

        if let Some(p) = pulse {
            if !stop.may_stop() {
                let invalidate = InvalidateOnUnwind(Some(&mut self.reusable));
                // Keep `SharedPulse` installed across calls within one decode so
                // rav1d-safe preserves cumulative progress across primary+alpha or
                // grid tiles; callers clear once via `clear_pulse`.
                self.decoder.set_pulse(Some(p.clone()));
                let out = decode(&mut self.decoder);
                invalidate.disarm();
                return out;
            }
            return crate::cancel::with_relayed_stop(stop, |token| {
                use zencodec::how_far::Pulse as _;
                struct ArcStop(std::sync::Arc<dyn Stop>);
                impl Stop for ArcStop {
                    fn check(&self) -> std::result::Result<(), enough::StopReason> {
                        self.0.check()
                    }
                    fn may_stop(&self) -> bool {
                        self.0.may_stop()
                    }
                }
                let invalidate = InvalidateOnUnwind(Some(&mut self.reusable));
                if let Some(tok) = token {
                    let combined = zencodec::how_far::WithStop::new(p, ArcStop(tok))
                        .share()
                        .unwrap_or_else(|_| p.clone());
                    self.decoder.set_pulse(Some(combined));
                } else {
                    self.decoder.set_pulse(Some(p.clone()));
                }
                let out = decode(&mut self.decoder);
                self.decoder.set_pulse(Some(p.clone()));
                invalidate.disarm();
                out
            });
        }
        // Unconditionally clear any prior pulse when this call passes `None`
        // so a later frame never inherits a previous call's pulse.
        self.decoder.set_pulse(None);

        crate::cancel::with_relayed_stop(stop, |token| {
            // rav1d may have advanced the stream when it panicked. Keep the
            // handle inaccessible after an unwind and let its usual Drop own
            // teardown. Calling reset here would need a panic-recovery contract.
            let invalidate = InvalidateOnUnwind(Some(&mut self.reusable));
            let relayed = token.is_some();
            if relayed {
                self.decoder.set_stop(token);
            }
            let out = decode(&mut self.decoder);
            if relayed {
                self.decoder.set_stop(None);
            }
            invalidate.disarm();
            out
        })
    }

    pub(super) fn with_decoder<T>(
        &mut self,
        stop: &(impl Stop + ?Sized),
        decode: impl FnOnce(&mut Rav1dDecoder) -> Result<T>,
    ) -> Result<T> {
        self.with_decoder_pulse(None, stop, decode)
    }

    #[allow(dead_code)]
    pub(super) fn decode_frame(
        &mut self,
        data: &[u8],
        context: &'static str,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Frame> {
        self.decode_frame_with_pulse(data, context, None, stop)
    }

    pub(super) fn decode_frame_with_pulse(
        &mut self,
        data: &[u8],
        context: &'static str,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Frame> {
        self.with_decoder_pulse(pulse, stop, |decoder| {
            decode_rav1d_frame_inner(decoder, data, context)
        })
    }

    #[allow(dead_code)]
    pub(super) fn decode_layered_frame(
        &mut self,
        data: &[u8],
        target_layer: Option<u8>,
        visible_spatial_ids: &[u8],
        context: &'static str,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Frame> {
        self.decode_layered_frame_with_pulse(
            data,
            target_layer,
            visible_spatial_ids,
            context,
            None,
            stop,
        )
    }

    pub(super) fn decode_layered_frame_with_pulse(
        &mut self,
        data: &[u8],
        target_layer: Option<u8>,
        visible_spatial_ids: &[u8],
        context: &'static str,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Frame> {
        self.with_decoder_pulse(pulse, stop, |decoder| {
            decode_rav1d_layered_inner(decoder, data, target_layer, visible_spatial_ids, context)
        })
    }
}

/// Managed decoder wrapper - 100% safe!
///
/// If a decode unwinds in the retained primary rav1d context, subsequent
/// decodes through that context return [`Error::InvalidState`]. Create a new
/// decoder to continue.
pub struct ManagedAvifDecoder {
    pub(super) backend: Av1FrameBackend,
    pub(super) parser: zenavif_parse::AvifParser<'static>,
    pub(super) prefer_8bit: bool,
    /// When true, alpha-free monochrome images decode to native Gray8 /
    /// Gray16 buffers (1 channel) instead of expanding to RGB. Off by
    /// default — opted in by the zencodec adapter's format negotiation
    /// (imazen/zenavif#5).
    pub(super) native_gray: bool,
    /// Allocation-fallibility preference for zenavif's own decode buffers.
    /// Threaded from [`DecoderConfig::alloc_pref`](crate::DecoderConfig) so the
    /// big untrusted-sized output / grid / crop buffers and the per-row scratch
    /// honor `Fallible` / `Infallible` overrides. `CodecDefault` keeps each
    /// site's own default.
    pub(super) alloc_pref: crate::alloc_util::AllocPref,
    /// Retained rav1d decoder settings (used by `decode_animation` when the
    /// primary backend is `Zenav1Aom` and by `AnimationDecoder`).
    pub(super) threads: u32,
    pub(super) apply_grain: bool,
    pub(super) frame_size_limit: u32,
    pub(super) apply_clean_aperture: bool,
    pub(super) max_memory_bytes: Option<u64>,
}

impl ManagedAvifDecoder {
    /// Create new decoder with AVIF data and configuration
    pub fn new(data: &[u8], config: &DecoderConfig) -> Result<Self> {
        Self::new_for_source(data, config, false)
    }

    /// Apply configured frame limits to the color track when a sequence exists.
    pub(crate) fn new_for_animation(data: &[u8], config: &DecoderConfig) -> Result<Self> {
        Self::new_for_source(data, config, true)
    }

    fn new_for_source(data: &[u8], config: &DecoderConfig, animation: bool) -> Result<Self> {
        // Zero-copy AvifParser — primary/alpha data returned as Cow::Borrowed.
        //
        // STRICT container validation, deliberately. `DecodeConfig::default()`
        // is strict; this call site must not re-enable `lenient(true)`. This is
        // the decoder `imageflow`'s `create_avif` reaches through
        // `AvifDecoderConfig::new()`, so the strictness is user-visible.
        //
        // History, so it is not re-broken: this line used to read
        // `DecodeConfig::default().lenient(true)`, justified by the comment
        // "Use lenient parsing to handle files with non-critical validation
        // issues". Commit 0a6606a replaced that comment with a note about
        // zero-copy parsing but kept the `.lenient(true)`, so the reason was
        // gone while the behaviour stayed. What it silently bought was four
        // downgraded container conformance checks — non-zero reserved flags,
        // and three `essential`-flag rules, the worst of which lets an item
        // carrying an *unknown property marked essential* decode with nothing
        // but a log line, even though such an item is by definition unusable.
        //
        // Measured before removing it: of the 227 AVIF files in this repo's
        // corpus, exactly two needed anything from leniency, and both are now
        // handled precisely inside zenavif-parse (`read_pixi` for the extended
        // `pixi` form, and the mislabelled-essential warning for a supported
        // property). See `tests/parser_leniency_scope.rs`.
        let mut parse_config = zenavif_parse::DecodeConfig::default();
        // Forward resource limits to the parser when configured.
        if let Some(mem) = config.parser_peak_memory_limit {
            parse_config = parse_config.with_peak_memory_limit(mem);
        }
        if let Some(mp) = config.parser_total_megapixels_limit {
            parse_config = parse_config.with_total_megapixels_limit(mp);
        }
        if let Some(frames) = config.parser_max_animation_frames {
            parse_config = parse_config.with_max_animation_frames(frames);
        }
        let parser = zenavif_parse::AvifParser::from_owned_with_config(
            data.to_vec(),
            &parse_config,
            &enough::Unstoppable,
        )
        .map_err(|e| e.map_error(Error::Parse))?;

        let backend = Av1FrameBackend::new_for_managed(config)?;

        // Validate dimensions against frame_size_limit before any decode work
        if config.frame_size_limit > 0 {
            let (width, height) = if animation && parser.animation_info().is_some() {
                let frame = parser.frame(0).map_err(|e| e.map_error(Error::Parse))?;
                let meta = zenavif_parse::AV1Metadata::parse_av1_bitstream(&frame.data)
                    .map_err(|e| e.map_error(Error::Parse))?;
                (meta.max_frame_width.get(), meta.max_frame_height.get())
            } else if let Some(ovl) = parser.overlay_config() {
                (ovl.output_width, ovl.output_height)
            } else if let Some(grid) = parser.grid_config() {
                (grid.output_width, grid.output_height)
            } else if let Ok(meta) = parser.primary_metadata() {
                (meta.max_frame_width.get(), meta.max_frame_height.get())
            } else {
                (0, 0) // unknown dimensions, skip check
            };
            let total_pixels = width.saturating_mul(height);
            if total_pixels > config.frame_size_limit {
                return Err(at!(Error::ImageTooLarge { width, height }));
            }
        }

        Ok(Self {
            backend,
            parser,
            prefer_8bit: config.prefer_8bit,
            native_gray: false,
            alloc_pref: config.alloc_pref,
            threads: config.threads,
            apply_grain: config.apply_grain,
            frame_size_limit: config.frame_size_limit,
            apply_clean_aperture: config.apply_clean_aperture,
            max_memory_bytes: config.max_memory_bytes,
        })
    }

    pub(crate) fn grid_tile_count(&self) -> usize {
        self.parser.grid_tile_count()
    }

    pub(crate) fn max_memory_bytes(&self) -> Option<u64> {
        self.max_memory_bytes
    }

    pub(super) fn convert_opts(&self) -> FrameConvertOpts {
        FrameConvertOpts {
            prefer_8bit: self.prefer_8bit,
            native_gray: self.native_gray,
            apply_clean_aperture: self.apply_clean_aperture,
            alloc_pref: self.alloc_pref,
        }
    }

    pub(super) fn supplements_for(&self, source: MetadataSource) -> Result<FrameSupplements> {
        Ok(FrameSupplements {
            exif: self.exif_for(source),
            xmp: self.xmp_for(source)?,
            gain_map: self.extract_gain_map(),
            depth_map: self.extract_depth_map(),
        })
    }

    pub(super) fn supplements_lenient_xmp(&self, source: MetadataSource) -> FrameSupplements {
        let xmp = match source {
            MetadataSource::Primary => self.parser.xmp(),
            MetadataSource::Animation => self.parser.animation_xmp(),
        };
        FrameSupplements {
            exif: self.exif_for(source),
            xmp: xmp.and_then(|r| r.ok()).map(|v| v.into_owned()),
            gain_map: self.extract_gain_map(),
            depth_map: self.extract_depth_map(),
        }
    }

    pub(super) fn convert_tile_frame(
        &self,
        tile: DecodedAv1Frame,
        stop: &(impl Stop + ?Sized),
    ) -> Result<PixelBuf> {
        let props = ContainerProps::from_parser(&self.parser, MetadataSource::Primary);
        let mut tile_opts = self.convert_opts();
        // Container `clap` applies to the stitched grid canvas, not each tile.
        tile_opts.apply_clean_aperture = false;
        let (pixels, _info) = Av1FrameBackend::convert_to_image(
            tile,
            None,
            props,
            FrameSupplements::default(),
            tile_opts,
            stop,
        )?;
        Ok(pixels)
    }

    pub(super) fn convert_backend_frame_from(
        &self,
        primary: DecodedAv1Frame,
        alpha: Option<DecodedAv1Frame>,
        source: MetadataSource,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(PixelBuf, ImageInfo)> {
        let props = ContainerProps::from_parser(&self.parser, source);
        let sup = self.supplements_for(source)?;
        let mut opts = self.convert_opts();
        if matches!(source, MetadataSource::Animation) {
            opts.apply_clean_aperture = false;
        }
        Av1FrameBackend::convert_to_image(primary, alpha, props, sup, opts, stop)
    }

    pub(crate) fn clear_decoder_pulse(&mut self) {
        self.backend.clear_pulse();
    }

    /// Decode the primary image and optionally alpha channel
    pub fn decode(&mut self, stop: &(impl Stop + ?Sized)) -> Result<PixelBuf> {
        self.decode_full(stop).map(|(pixels, _info)| pixels)
    }

    /// Decode the primary image and return both pixels and metadata.
    pub fn decode_full(&mut self, stop: &(impl Stop + ?Sized)) -> Result<(PixelBuf, ImageInfo)> {
        self.decode_full_with_pulse(None, stop)
    }

    pub(crate) fn decode_full_with_pulse(
        &mut self,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(PixelBuf, ImageInfo)> {
        let conv_stop = crate::cancel::Stops(pulse, Some(stop));
        conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        if self.parser.is_overlay() {
            return self.decode_overlay_with_pulse(pulse, stop);
        }

        if self.parser.grid_config().is_some() {
            let mut info = self.probe_info()?;
            let mut pixels = self.decode_grid_with_pulse(pulse, stop)?;
            if !self.parser.pre_transforms().is_empty() || self.apply_clean_aperture {
                crate::overlay::check_iovl_transform_budget(
                    pixels.width(),
                    pixels.height(),
                    pixels.format().layout().bytes_per_pixel() as u64,
                    Some(info.chroma_sampling),
                    self.parser.pre_transforms(),
                    self.parser.clean_aperture().copied(),
                    None,
                    None,
                    self.apply_clean_aperture,
                    0,
                    self.max_memory_bytes,
                )?;
            }
            if !self.parser.pre_transforms().is_empty() {
                pixels = crate::overlay::apply_pre_transforms(
                    pixels,
                    self.parser.pre_transforms(),
                    Some(info.chroma_sampling),
                    self.apply_clean_aperture,
                    self.alloc_pref,
                    &conv_stop,
                )?;
            }
            if self.apply_clean_aperture
                && let Some(clap) = self.parser.clean_aperture().copied()
            {
                let crop = crate::clap::CleanApertureCrop::resolve(
                    pixels.width(),
                    pixels.height(),
                    clap,
                    Some(info.chroma_sampling),
                )?;
                pixels = crop.apply(pixels, self.alloc_pref, &conv_stop)?;
            }
            info.width = pixels.width();
            info.height = pixels.height();
            return Ok((pixels, info));
        }

        let sel = crate::layer_select::LayerSelection::from_parser_primary(&self.parser)?;
        let decoded: Result<(DecodedAv1Frame, Option<DecodedAv1Frame>)> = (|| {
            let primary_data = self
                .parser
                .primary_data()
                .map_err(|e| e.map_error(Error::Parse))?;
            let alpha_data = self
                .parser
                .alpha_data()
                .transpose()
                .map_err(|e| e.map_error(Error::Parse))?;
            if self.backend.is_single_frame() {
                let count = 1 + usize::from(alpha_data.is_some());
                let mut batch = super::frame_backend::AomBatchPulse::new(
                    pulse.map(|p| p.as_pulse()),
                    count,
                    "item",
                );
                let primary_frame = batch.next_item(|p| {
                    self.backend.decode_frame_with_selection_borrowed_pulse(
                        &primary_data,
                        sel,
                        "Failed to decode primary frame",
                        p,
                        &conv_stop,
                    )
                })?;
                conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                let alpha_frame = match alpha_data {
                    Some(a_data) => Some(batch.next_item(|p| {
                        self.backend.decode_frame_with_borrowed_pulse(
                            &a_data,
                            "Failed to decode alpha frame",
                            p,
                            &conv_stop,
                        )
                    })?),
                    None => None,
                };
                return Ok((primary_frame, alpha_frame));
            }
            let primary_frame = self.backend.decode_frame_with_selection_pulse(
                &primary_data,
                sel,
                "Failed to decode primary frame",
                pulse,
                stop,
            )?;

            conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

            let alpha_frame = if let Some(alpha_data) = alpha_data {
                Some(self.backend.decode_frame_with_pulse(
                    &alpha_data,
                    "Failed to decode alpha frame",
                    pulse,
                    stop,
                )?)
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

        if self.parser.pre_transforms().is_empty() {
            return self.convert_backend_frame_from(
                primary_frame,
                alpha_frame,
                MetadataSource::Primary,
                &conv_stop,
            );
        }

        let props = ContainerProps::from_parser(&self.parser, MetadataSource::Primary);
        let sup = self.supplements_for(MetadataSource::Primary)?;
        let mut opts = self.convert_opts();
        // Defer outer `clap` until all inner `pre_transforms` have run.
        opts.apply_clean_aperture = false;
        let (mut pixels, mut info) = Av1FrameBackend::convert_to_image(
            primary_frame,
            alpha_frame,
            props,
            sup,
            opts,
            &conv_stop,
        )?;
        pixels = crate::overlay::apply_pre_transforms(
            pixels,
            self.parser.pre_transforms(),
            Some(info.chroma_sampling),
            self.apply_clean_aperture,
            self.alloc_pref,
            &conv_stop,
        )?;
        if self.apply_clean_aperture
            && let Some(clap) = self.parser.clean_aperture().copied()
        {
            let crop = crate::clap::CleanApertureCrop::resolve(
                pixels.width(),
                pixels.height(),
                clap,
                Some(info.chroma_sampling),
            )?;
            pixels = crop.apply(pixels, self.alloc_pref, &conv_stop)?;
        }
        info.width = pixels.width();
        info.height = pixels.height();
        Ok((pixels, info))
    }

    fn decode_overlay_with_pulse(
        &mut self,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(PixelBuf, ImageInfo)> {
        let res = self.decode_overlay_inner(pulse, stop);
        if pulse.is_some() {
            self.backend.clear_pulse();
        }
        res
    }

    fn decode_overlay_inner(
        &mut self,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(PixelBuf, ImageInfo)> {
        use crate::pixel::PixelBufExt as _;

        let overlay = self
            .parser
            .overlay_config()
            .ok_or_else(|| at!(Error::Malformed("missing iovl overlay config")))?
            .clone();
        if self.parser.alpha_data().is_some() {
            return Err(at!(Error::Unsupported(
                "iovl overlay item with auxiliary alpha on the iovl itself is not supported",
            )));
        }

        let mut info = self.probe_info()?;
        let layer_count = self.parser.overlay_layer_count();
        let mut initial_has_alpha = false;
        let mut initial_output_16 = info.bit_depth > 8;
        for idx in 0..layer_count {
            let layer = self
                .parser
                .overlay_layer(idx)
                .ok_or_else(|| at!(Error::Malformed("overlay layer index out of bounds")))?;
            if layer.alpha_data().is_some() {
                initial_has_alpha = true;
            }
            if layer
                .av1_config()
                .or_else(|| layer.tile_av1_config())
                .is_some_and(|c| c.bit_depth > 8)
            {
                initial_output_16 = true;
            }
        }
        let hint = crate::convert::descriptor_with_cicp(&zenpixels::PixelFormat::RGB8_SRGB, &info);
        let mut canvas = crate::overlay::IovlCanvas::new(
            overlay.clone(),
            layer_count,
            Some(&hint),
            initial_has_alpha,
            initial_output_16,
            self.prefer_8bit,
            self.alloc_pref,
            self.max_memory_bytes,
        )?;
        crate::overlay::check_iovl_transform_budget(
            overlay.output_width,
            overlay.output_height,
            canvas.dst_bpp() as u64,
            Some(crate::image::ChromaSampling::Cs444),
            self.parser.pre_transforms(),
            self.parser.clean_aperture().copied(),
            None,
            None,
            self.apply_clean_aperture,
            0,
            self.max_memory_bytes,
        )?;

        let props_fallback = ContainerProps::from_parser(&self.parser, MetadataSource::Primary);
        let base_opts = FrameConvertOpts {
            prefer_8bit: self.prefer_8bit,
            native_gray: false,
            apply_clean_aperture: false,
            alloc_pref: self.alloc_pref,
        };

        let conv_stop = crate::cancel::Stops(pulse, Some(stop));
        let is_single_frame = self.backend.is_single_frame();
        let mut layer_batch = super::frame_backend::AomBatchPulse::new(
            is_single_frame
                .then_some(pulse)
                .flatten()
                .map(|p| p.as_pulse()),
            layer_count,
            "layer",
        );

        for idx in 0..layer_count {
            conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
            let layer = self
                .parser
                .overlay_layer(idx)
                .ok_or_else(|| at!(Error::Malformed("overlay layer index out of bounds")))?;

            if let Some(grid) = layer.grid_config() {
                if layer.alpha_data().is_some() || layer.alpha_tile_data(0).is_some() {
                    return Err(at!(Error::Unsupported(
                        "grid overlay layer with alpha auxiliary items is not supported",
                    )));
                }
                let tile_count = super::grid::check_grid_tile_count(
                    grid.rows as usize,
                    grid.columns as usize,
                    layer.grid_tile_count(),
                )?;
                for t in 0..tile_count {
                    let _ =
                        crate::layer_select::LayerSelection::from_parser_overlay_tile(&layer, t)?;
                }
            } else {
                let _ = crate::layer_select::LayerSelection::from_parser_overlay_layer(&layer)?;
            }

            let raw_dims = layer
                .grid_config()
                .filter(|g| g.output_width > 0 && g.output_height > 0)
                .map(|g| (g.output_width, g.output_height))
                .or_else(|| layer.spatial_extents().map(|s| (s.width, s.height)));
            if crate::overlay::check_iovl_layer_preflight(
                &overlay,
                idx,
                raw_dims,
                layer
                    .grid_config()
                    .map(|g| (u32::from(g.rows), u32::from(g.columns))),
                layer.av1_config().or_else(|| layer.tile_av1_config()),
                layer.pre_transforms(),
                layer.clean_aperture().copied(),
                layer.rotation(),
                layer.mirror(),
                self.apply_clean_aperture,
                layer.alpha_data().is_some(),
                info.bit_depth,
                self.prefer_8bit,
                canvas.byte_len(),
                self.max_memory_bytes,
            )? {
                layer_batch.skip_one();
                continue;
            }

            let layer_props = ContainerProps::from_overlay_layer(&layer, props_fallback);

            let (layer_px, layer_chroma) = if let Some(grid) = layer.grid_config().cloned() {
                let rows = grid.rows as usize;
                let cols = grid.columns as usize;
                let tile_count =
                    super::grid::check_grid_tile_count(rows, cols, layer.grid_tile_count())?;
                let mut stitcher = super::grid::GridOverlayStitcher::new(
                    rows,
                    cols,
                    grid.output_width as usize,
                    grid.output_height as usize,
                    self.alloc_pref,
                    self.max_memory_bytes,
                    canvas.byte_len(),
                );
                let mut decode_tiles =
                    |mut tile_batch: super::frame_backend::AomBatchPulse<'_>| -> Result<()> {
                        for t in 0..tile_count {
                            conv_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                            let tile_data =
                                layer.tile_data(t).map_err(|e| e.map_error(Error::Parse))?;
                            let tile_sel =
                                crate::layer_select::LayerSelection::from_parser_overlay_tile(
                                    &layer, t,
                                )?;
                            let frame = if is_single_frame {
                                tile_batch.next_item(|p| {
                                    self.backend.decode_frame_with_selection_borrowed_pulse(
                                        &tile_data,
                                        tile_sel,
                                        "Failed to decode overlay grid tile",
                                        p,
                                        &conv_stop,
                                    )
                                })?
                            } else {
                                self.backend.decode_frame_with_selection_pulse(
                                    &tile_data,
                                    tile_sel,
                                    "Failed to decode overlay grid tile",
                                    pulse,
                                    stop,
                                )?
                            };
                            let (tile_w, tile_h, tile_bd, _) = frame.dims_depth_mono();
                            stitcher.precheck_decoded_tile(
                                tile_w,
                                tile_h,
                                tile_bd,
                                self.prefer_8bit,
                            )?;
                            let (tile_px, tile_info) = Av1FrameBackend::convert_to_image(
                                frame,
                                None,
                                layer_props,
                                FrameSupplements::default(),
                                base_opts,
                                &conv_stop,
                            )?;
                            stitcher.push_tile(tile_px, tile_info.chroma_sampling)?;
                        }
                        Ok(())
                    };
                if is_single_frame {
                    layer_batch.next_sub_batch(tile_count, "tile", decode_tiles)?;
                } else {
                    decode_tiles(super::frame_backend::AomBatchPulse::None)?;
                }
                stitcher.finish()?
            } else {
                let sel = crate::layer_select::LayerSelection::from_parser_overlay_layer(&layer)?;
                let data = layer
                    .primary_data()
                    .map_err(|e| e.map_error(Error::Parse))?;
                let alpha_res = layer.alpha_data();
                let item_count = 1 + usize::from(alpha_res.is_some());
                let (p_frame, a_frame) = if is_single_frame {
                    layer_batch.next_sub_batch(item_count, "item", |mut item_batch| {
                        let p_frame = item_batch.next_item(|p| {
                            self.backend.decode_frame_with_selection_borrowed_pulse(
                                &data,
                                sel,
                                "Failed to decode overlay layer",
                                p,
                                &conv_stop,
                            )
                        })?;
                        let a_frame = if let Some(a_res) = alpha_res {
                            let a_data = a_res.map_err(|e| e.map_error(Error::Parse))?;
                            Some(item_batch.next_item(|p| {
                                self.backend.decode_frame_with_borrowed_pulse(
                                    &a_data,
                                    "Failed to decode overlay layer alpha",
                                    p,
                                    &conv_stop,
                                )
                            })?)
                        } else {
                            None
                        };
                        Ok((p_frame, a_frame))
                    })?
                } else {
                    let p_frame = self.backend.decode_frame_with_selection_pulse(
                        &data,
                        sel,
                        "Failed to decode overlay layer",
                        pulse,
                        stop,
                    )?;
                    let a_frame = if let Some(a_res) = alpha_res {
                        let a_data = a_res.map_err(|e| e.map_error(Error::Parse))?;
                        Some(self.backend.decode_frame_with_pulse(
                            &a_data,
                            "Failed to decode overlay layer alpha",
                            pulse,
                            stop,
                        )?)
                    } else {
                        None
                    };
                    (p_frame, a_frame)
                };
                let (p_w, p_h, p_bd, _) = p_frame.dims_depth_mono();
                crate::overlay::check_iovl_decoded_frame_budget(
                    p_w,
                    p_h,
                    p_bd,
                    a_frame.is_some(),
                    self.prefer_8bit,
                    canvas.byte_len(),
                    self.max_memory_bytes,
                )?;
                let (px, l_info) = Av1FrameBackend::convert_to_image(
                    p_frame,
                    a_frame,
                    layer_props,
                    FrameSupplements::default(),
                    base_opts,
                    &conv_stop,
                )?;
                (px, l_info.chroma_sampling)
            };

            let uncropped_layer_bytes = u64::from(layer_px.width())
                .saturating_mul(u64::from(layer_px.height()))
                .saturating_mul(layer_px.format().layout().bytes_per_pixel() as u64);
            crate::overlay::check_iovl_memory_budget(
                self.max_memory_bytes,
                canvas.byte_len().saturating_add(uncropped_layer_bytes),
            )?;
            crate::overlay::check_iovl_transform_budget(
                layer_px.width(),
                layer_px.height(),
                layer_px.format().layout().bytes_per_pixel() as u64,
                Some(layer_chroma),
                layer.pre_transforms(),
                layer.clean_aperture().copied(),
                layer.rotation(),
                layer.mirror(),
                self.apply_clean_aperture,
                canvas.byte_len(),
                self.max_memory_bytes,
            )?;

            let layer_px = crate::overlay::apply_pre_transforms(
                layer_px,
                layer.pre_transforms(),
                Some(layer_chroma),
                self.apply_clean_aperture,
                self.alloc_pref,
                &conv_stop,
            )?;
            let layer_px = crate::overlay::apply_outer_transform(
                layer_px,
                layer.clean_aperture().copied(),
                layer.rotation().copied(),
                layer.mirror().copied(),
                Some(layer_chroma),
                self.apply_clean_aperture,
                self.alloc_pref,
                &conv_stop,
            )?;
            let actual_layer_bytes = u64::from(layer_px.width())
                .saturating_mul(u64::from(layer_px.height()))
                .saturating_mul(layer_px.format().layout().bytes_per_pixel() as u64);
            crate::overlay::check_iovl_memory_budget(
                self.max_memory_bytes,
                canvas.byte_len().saturating_add(actual_layer_bytes),
            )?;
            canvas.composite_layer(idx, &layer_px, self.max_memory_bytes, &conv_stop)?;
        }

        let mut pixels = canvas.into_pixel_buf()?;
        crate::overlay::check_iovl_transform_budget(
            pixels.width(),
            pixels.height(),
            pixels.format().layout().bytes_per_pixel() as u64,
            Some(crate::image::ChromaSampling::Cs444),
            self.parser.pre_transforms(),
            self.parser.clean_aperture().copied(),
            None,
            None,
            self.apply_clean_aperture,
            0,
            self.max_memory_bytes,
        )?;
        if !self.parser.pre_transforms().is_empty() {
            pixels = crate::overlay::apply_pre_transforms(
                pixels,
                self.parser.pre_transforms(),
                None,
                self.apply_clean_aperture,
                self.alloc_pref,
                &conv_stop,
            )?;
        }
        if self.apply_clean_aperture
            && let Some(clap) = self.parser.clean_aperture().copied()
        {
            let crop = crate::clap::CleanApertureCrop::resolve(
                pixels.width(),
                pixels.height(),
                clap,
                None,
            )?;
            pixels = crop.apply(pixels, self.alloc_pref, &conv_stop)?;
        }
        info.width = pixels.width();
        info.height = pixels.height();
        info.has_alpha = pixels.format().layout().order().has_alpha_slot();
        let desc = crate::convert::descriptor_with_cicp(pixels.format(), &info);
        Ok((pixels.retag(desc), info))
    }
}

/// Decode a single AV1 temporal unit with `all_layers = true` (or custom `operating_point`)
/// and pick the requested spatial layer frame by matching its AV1 `spatial_id`.
fn decode_rav1d_layered_inner(
    decoder: &mut Rav1dDecoder,
    data: &[u8],
    target_layer: Option<u8>,
    visible_spatial_ids: &[u8],
    context: &'static str,
) -> Result<Frame> {
    let mut frames = Vec::new();
    match decoder.decode(data) {
        Ok(Some(f)) => frames.push(f),
        Ok(None) => {}
        Err(e) => return Err(e.map_error(|re| error_from_rav1d(re, context)).at()),
    }
    match decoder.flush() {
        Ok(mut tail) => frames.append(&mut tail),
        Err(e) => {
            return Err(e
                .map_error(|re| error_from_rav1d(re, "Failed to flush layered decoder"))
                .at());
        }
    }
    if frames.is_empty() {
        return Err(at!(Error::Decode {
            code: -1,
            msg: context,
        }));
    }
    let Some(target) = target_layer else {
        return Ok(frames.pop().expect("checked non-empty"));
    };
    if frames.len() == visible_spatial_ids.len() {
        if let Some((frame, _)) = frames
            .into_iter()
            .zip(visible_spatial_ids.iter().copied())
            .rfind(|&(_, sid)| sid == target)
        {
            return Ok(frame);
        }
        return Err(at!(Error::Decode {
            code: -1,
            msg: "lsel target spatial layer not present in decoded frames",
        }));
    }
    if let Some(pos) = visible_spatial_ids.iter().rposition(|&sid| sid == target)
        && pos < frames.len()
    {
        return Ok(frames.swap_remove(pos));
    }
    Err(at!(Error::Decode {
        code: -1,
        msg: "lsel target spatial layer not present in decoded frames",
    }))
}

/// Decode a single AV1 frame on a `Rav1dDecoder`, handling progressive/multi-layer
/// streams transparently and flushing afterward so sequential calls stay clean.
fn decode_rav1d_frame_inner(
    decoder: &mut Rav1dDecoder,
    data: &[u8],
    context: &'static str,
) -> Result<Frame> {
    let frame = match decoder.decode(data) {
        Ok(Some(frame)) => frame,
        Ok(None) => {
            let frames = decoder.flush().map_err(|e| {
                e.map_error(|re| error_from_rav1d(re, "Failed to flush decoder"))
                    .at()
            })?;
            frames.into_iter().last().ok_or_else(|| {
                at!(Error::Decode {
                    code: -1,
                    msg: context,
                })
            })?
        }
        Err(e) => {
            return Err(e.map_error(|re| error_from_rav1d(re, context)).at());
        }
    };
    let _ = decoder.flush();
    Ok(frame)
}

#[cfg(all(test, panic = "unwind"))]
mod tests {
    use super::*;
    use almost_enough::StopSource;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn managed_decoder_refuses_reuse_after_rav1d_unwinds() {
        let data = include_bytes!("../../tests/vectors/zenavif/mono_5x3_8b_full.avif");
        let mut managed = ManagedAvifDecoder::new(data, &DecoderConfig::new().threads(1)).unwrap();
        let primary = managed.parser.primary_data().unwrap();
        let stop = StopSource::new();

        let panic = catch_unwind(AssertUnwindSafe(|| {
            managed
                .backend
                .rav1d_mut()
                .expect("rav1d backend")
                .with_decoder(&stop, |decoder| -> Result<()> {
                    assert!(decoder.decode(&primary).unwrap().is_some());
                    stop.cancel();
                    panic!("rav1d panicked after decoding an item");
                })
        }))
        .unwrap_err();
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"rav1d panicked after decoding an item")
        );

        assert!(matches!(
            managed.decode(&enough::Unstoppable).unwrap_err().error(),
            Error::InvalidState(_)
        ));
    }

    #[test]
    fn decode_rav1d_layered_selects_by_spatial_id_not_output_index() {
        // Synthesize a 2-layer AV1 temporal unit with non-consecutive spatial IDs [1, 2]
        // (no spatial_id 0): Layer 1 is 5x3 (mono_5x3_8b_full), Layer 2 is 5x3 with
        // modified pixel payload or same dimensions; `lsel = 1` must match spatial_id 1
        // (frames[0]), NOT output index 1 (frames[1] = spatial_id 2).
        let base = include_bytes!("../../tests/vectors/zenavif/mono_5x3_8b_full.avif");
        let parser = zenavif_parse::AvifParser::from_bytes(base).unwrap();
        let primary = parser.primary_data().unwrap();
        // primary is TD(0..2) + SeqHdr(2..9) + Frame(9..44)
        let td_seq = &primary[..9];
        let frame_raw = &primary[9..];
        let b0 = frame_raw[0];
        assert_eq!((b0 >> 3) & 0x0F, 6);
        assert_eq!(b0 & 0x04, 0);

        let mut tu = Vec::new();
        tu.extend_from_slice(td_seq);
        // Frame with spatial_id = 1 (extension byte = 1 << 3 = 0x08)
        tu.push(b0 | 0x04);
        tu.push(0x08);
        tu.extend_from_slice(&frame_raw[1..]);
        // Frame with spatial_id = 2 (extension byte = 2 << 3 = 0x10)
        tu.push(b0 | 0x04);
        tu.push(0x10);
        tu.extend_from_slice(&frame_raw[1..]);

        let mut settings = rav1d_safe::Settings::default();
        settings.threads = 1;
        settings.all_layers = true;
        let mut decoder = Rav1dDecoder::with_settings(settings).unwrap();
        let picked =
            decode_rav1d_layered_inner(&mut decoder, &tu, Some(1), &[1, 2], "layered test")
                .unwrap();
        assert_eq!((picked.width(), picked.height()), (5, 3));

        // Requesting spatial_id 0 (absent from [1, 2]) must fail rather than returning sid=1.
        let mut settings2 = rav1d_safe::Settings::default();
        settings2.threads = 1;
        settings2.all_layers = true;
        let mut decoder2 = Rav1dDecoder::with_settings(settings2).unwrap();
        assert!(
            decode_rav1d_layered_inner(&mut decoder2, &tu, Some(0), &[1, 2], "missing sid")
                .is_err()
        );
    }
}
