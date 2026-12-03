//! The decoder handle itself: construction, the rav1d frame-decode
//! plumbing, and the whole-image entry points.
//!
//! `decode_frame` handles independent still-image items and relays caller
//! cancellation to rav1d. The retained decoder also serves animation frames.

use crate::config::DecoderConfig;
use crate::error::{Error, Result, error_from_rav1d};
use crate::image::ImageInfo;
use enough::Stop;
use rav1d_safe::{Decoder as Rav1dDecoder, Frame, Settings};
use whereat::at;
use zenpixels::PixelBuffer;

pub(super) struct ManagedRav1d {
    decoder: Rav1dDecoder,
    reusable: bool,
}

struct InvalidateOnUnwind<'a>(Option<&'a mut bool>);

impl Drop for InvalidateOnUnwind<'_> {
    fn drop(&mut self) {
        if let Some(reusable) = self.0.take() {
            *reusable = false;
        }
    }
}

impl ManagedRav1d {
    pub(super) fn with_decoder<T>(
        &mut self,
        stop: &(impl Stop + ?Sized),
        decode: impl FnOnce(&mut Rav1dDecoder) -> Result<T>,
    ) -> Result<T> {
        if !self.reusable {
            return Err(at!(Error::InvalidState(
                "rav1d decoder panicked; create a new AVIF decoder".into()
            )));
        }

        crate::cancel::with_relayed_stop(stop, |token| {
            // rav1d may have advanced the stream when it panicked. Keep the
            // handle inaccessible after an unwind and let its usual Drop own
            // teardown. Calling reset here would need a panic-recovery contract.
            let mut invalidate = InvalidateOnUnwind(Some(&mut self.reusable));
            let relayed = token.is_some();
            if relayed {
                self.decoder.set_stop(token);
            }
            let out = decode(&mut self.decoder);
            if relayed {
                self.decoder.set_stop(None);
            }
            invalidate.0 = None;
            out
        })
    }
}

/// Managed decoder wrapper - 100% safe!
///
/// If a decode unwinds in the retained primary rav1d context, subsequent
/// decodes through that context return [`Error::InvalidState`]. Create a new
/// decoder to continue.
pub struct ManagedAvifDecoder {
    pub(super) decoder: ManagedRav1d,
    // TODO(whereat): every `self.parser.<m>(...)` (and the `AvifParser::from_owned_with_config`
    // constructor) is currently consumed via `.map_err(|e| at!(Error::from(e)))?`. That is
    // correct today: zenavif-parse (0.6.x) returns a *bare* `Error`, so `at!` is what starts
    // the trace. When zenavif-parse begins returning `At<Error>` (the planned >=0.6.3
    // trace-carrying release), switch those boundaries to `.map_err_at(Error::from)?` so the
    // parser-side trace is preserved instead of discarded and re-started here. This mirrors the
    // way ravif consumes the same parser. Sites, by sibling module:
    //   from_owned_with_config + primary_data + alpha_data (decoder, sink, aom),
    //   primary_metadata (metadata), frame (animation), tile_data (grid, sink, aom).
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
    /// Which AV1 kernel serves item decodes ([`DecoderConfig::decode_backend`]).
    /// Full decode caps (limits/stop/alloc) are re-threaded per item decode.
    /// (Only read by the `zenav1-aom` routing; the rav1d path bakes its caps
    /// into `Settings` at construction.)
    #[cfg_attr(not(feature = "zenav1-aom"), allow(dead_code))]
    pub(super) decode_backend: crate::DecodeBackend,
    /// Retained caps for the aom-backed item decodes.
    #[cfg_attr(not(feature = "zenav1-aom"), allow(dead_code))]
    pub(super) frame_size_limit: u32,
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

        let mut settings = Settings::default();
        settings.threads = config.threads;
        settings.apply_grain = config.apply_grain;
        settings.frame_size_limit = config.frame_size_limit;

        let decoder = Rav1dDecoder::with_settings(settings).map_err(|e| {
            e.map_error(|re| error_from_rav1d(re, "Failed to create decoder"))
                .at()
        })?;

        // Validate dimensions against frame_size_limit before any decode work
        if config.frame_size_limit > 0 {
            let (width, height) = if animation && parser.animation_info().is_some() {
                let frame = parser.frame(0).map_err(|e| e.map_error(Error::Parse))?;
                let meta = zenavif_parse::AV1Metadata::parse_av1_bitstream(&frame.data)
                    .map_err(|e| e.map_error(Error::Parse))?;
                (meta.max_frame_width.get(), meta.max_frame_height.get())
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
            decoder: ManagedRav1d {
                decoder,
                reusable: true,
            },
            parser,
            prefer_8bit: config.prefer_8bit,
            native_gray: false,
            alloc_pref: config.alloc_pref,
            decode_backend: config.decode_backend,
            frame_size_limit: config.frame_size_limit,
        })
    }

    /// Decode a single AV1 frame, handling progressive/multi-layer streams transparently.
    ///
    /// If the decoder buffers data internally (returns `Ok(None)`), flushes to retrieve
    /// the composed frame. Always flushes afterward to reset state, so sequential calls
    /// (e.g. primary then alpha) work without the caller needing to manage decoder state.
    ///
    /// Takes `decoder` explicitly to avoid borrowing `self` (which would conflict
    /// with borrows of `self.parser` for data access).
    ///
    /// Installs the caller's relayed stop token for this decode. On ordinary
    /// return the token is cleared before the decoder is used again.
    pub(super) fn decode_frame(
        decoder: &mut ManagedRav1d,
        data: &[u8],
        context: &'static str,
        stop: &(impl Stop + ?Sized),
    ) -> Result<Frame> {
        decoder.with_decoder(stop, |decoder| {
            Self::decode_frame_inner(decoder, data, context)
        })
    }

    /// The decode itself, with no cancellation plumbing — see [`Self::decode_frame`].
    fn decode_frame_inner(
        decoder: &mut Rav1dDecoder,
        data: &[u8],
        context: &'static str,
    ) -> Result<Frame> {
        // Send data and try to get a frame immediately
        let frame = match decoder.decode(data) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                // Progressive/multi-layer: flush to get the composed frame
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
        // Reset decoder state so the next decode_frame call starts clean
        // (e.g. primary → alpha without cross-contamination)
        let _ = decoder.flush();
        Ok(frame)
    }

    /// Decode the primary image and optionally alpha channel
    pub fn decode(&mut self, stop: &(impl Stop + ?Sized)) -> Result<PixelBuffer> {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        #[cfg(feature = "zenav1-aom")]
        if self.decode_backend == crate::DecodeBackend::Zenav1Aom {
            return self.decode_full_aom(stop).map(|(pixels, _info)| pixels);
        }

        // Check if this is a grid image (tiled/multi-frame)
        if self.parser.grid_config().is_some() {
            return self.decode_grid(stop);
        }

        let primary_data = self
            .parser
            .primary_data()
            .map_err(|e| e.map_error(Error::Parse))?;
        let primary_frame = Self::decode_frame(
            &mut self.decoder,
            &primary_data,
            "Failed to decode primary frame",
            stop,
        )?;

        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        let alpha_frame = if let Some(alpha_result) = self.parser.alpha_data() {
            let alpha_data = alpha_result.map_err(|e| e.map_error(Error::Parse))?;
            Some(Self::decode_frame(
                &mut self.decoder,
                &alpha_data,
                "Failed to decode alpha frame",
                stop,
            )?)
        } else {
            None
        };

        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        let (pixels, _info) = self.convert_to_image(primary_frame, alpha_frame, stop)?;
        Ok(pixels)
    }

    /// Decode the primary image and return both pixels and metadata.
    pub fn decode_full(&mut self, stop: &(impl Stop + ?Sized)) -> Result<(PixelBuffer, ImageInfo)> {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        #[cfg(feature = "zenav1-aom")]
        if self.decode_backend == crate::DecodeBackend::Zenav1Aom {
            return self.decode_full_aom(stop);
        }

        if self.parser.grid_config().is_some() {
            let pixels = self.decode_grid(stop)?;
            let info = self.probe_info()?;
            return Ok((pixels, info));
        }

        let primary_data = self
            .parser
            .primary_data()
            .map_err(|e| e.map_error(Error::Parse))?;
        let primary_frame = Self::decode_frame(
            &mut self.decoder,
            &primary_data,
            "Failed to decode primary frame",
            stop,
        )?;

        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        let alpha_frame = if let Some(alpha_result) = self.parser.alpha_data() {
            let alpha_data = alpha_result.map_err(|e| e.map_error(Error::Parse))?;
            Some(Self::decode_frame(
                &mut self.decoder,
                &alpha_data,
                "Failed to decode alpha frame",
                stop,
            )?)
        } else {
            None
        };

        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;

        self.convert_to_image(primary_frame, alpha_frame, stop)
    }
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
                .decoder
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
}
