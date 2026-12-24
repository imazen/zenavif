//! [`AvifDecodeJob`] — the per-operation decode job: limits/policy lowering
//! into a native [`crate::DecoderConfig`], the input-size and decode-limit
//! checks, probe / output-info, and construction of each decoder flavour
//! (buffered, streaming, animation, row-sink).

use std::borrow::Cow;
use std::sync::Arc;

use enough::Stop;
use whereat::{At, at};
use zencodec::{CodecError, ImageInfo, ImageSequence, ResourceLimits};
use zenpixels::PixelFormat;

use super::anim_decoder::{AvifAnimationFrameDecoder, codec_loop_count};
use super::color::{
    attach_source_color_context, hdr_for_source, icc_allows_native_gray, native_source_color,
    set_cicp_on_pixels, spec_for_source,
};
use super::decode_config::AvifDecoderConfig;
use super::decoder::AvifDecoder;
use super::gain_map::{estimate_gain_map_decode, prepare_gain_map_config, reconstruct_hdr_pixels};
use super::info::{apply_decode_policy, apply_decode_policy_to_native, convert_native_info};
use super::negotiate::{
    apply_strip_reduction, negotiate_format, negotiate_strip_descriptor, wants_gray_output,
};
use super::orientation::{
    apply_reported_orientation, bake_orientation, intrinsic_orientation,
    reported_dims_and_orientation, will_auto_orient,
};
use super::streaming::AvifStreamingDecoder;
use super::threads::policy_to_threads;
use crate::error::Error;

/// Per-operation AVIF decode job.
pub struct AvifDecodeJob {
    pub(super) config: AvifDecoderConfig,
    /// Cancellation and progress control, retained for the decoders.
    pub(super) pulse: Option<zencodec::SharedPulse>,
    pub(super) limits: ResourceLimits,
    pub(super) start_frame_index: u32,
    // This hint is advisory. AVIF currently decodes the full canvas.
    pub(super) crop_hint: Option<zenpixels::PixelRect>,
    pub(super) policy: Option<zencodec::decode::DecodePolicy>,
    /// When true, attach gain map and depth map data to `DecodeOutput` extras.
    /// Default: false. Metadata (supplements, `GainMapPresence`) is always
    /// populated regardless of this flag.
    pub(super) extract_gain_map: bool,
    /// Gain-map rendition intent (zencodec 0.1.21). `Components` decodes
    /// the gain-map AV1 payload into a
    /// [`zencodec::decode::DecodedGainMap`]; `ReconstructHdr` additionally
    /// applies it (`zenpixels-convert::gainmap`) producing linear f32 HDR pixels — see
    /// `with_gain_map_render`. Default `BaseOnly`.
    pub(super) gain_map_render: zencodec::decode::GainMapRender,
    /// How to handle the image's stored orientation (`irot`/`imir`).
    /// Default [`OrientationHint::Preserve`](zencodec::OrientationHint::Preserve).
    pub(super) orientation: zencodec::OrientationHint,
}

impl AvifDecodeJob {
    pub(super) fn effective_config(&self) -> crate::DecoderConfig {
        let mut cfg = self.config.inner.clone();
        if let Some(max_pixels) = self.limits.max_pixels {
            cfg = cfg.frame_size_limit(max_pixels.min(u32::MAX as u64) as u32);
        }
        // Apply threading policy from ResourceLimits.
        // Skip Parallel — it means "use the ambient pool", so keep the codec's
        // own default (which is 1 thread to avoid the rav1d-safe DisjointMut
        // race condition).
        if !matches!(self.limits.threading(), zencodec::ThreadingPolicy::Parallel) {
            let threads = policy_to_threads(self.limits.threading());
            cfg = cfg.threads(threads);
        }
        // Forward resource limits to the container parser and overlay compositing.
        if let Some(mem) = self.limits.max_memory_bytes {
            cfg.parser_peak_memory_limit = Some(mem);
            cfg.max_memory_bytes = Some(mem);
        }
        if let Some(px) = self.limits.max_pixels {
            // Convert pixels to megapixels (round up to avoid zero).
            let mp = px.div_ceil(1_000_000).min(u32::MAX as u64) as u32;
            cfg.parser_total_megapixels_limit = Some(mp);
        }
        if let Some(frames) = self.limits.max_frames {
            cfg.parser_max_animation_frames = Some(frames);
        }
        // Honor the allocation-fallibility preference for zenavif's own decode
        // buffers (output / grid / crop / per-row scratch). `CodecDefault` (the
        // default) keeps each site's own default fallibility. The AV1 frame/tile
        // buffers are owned by `rav1d-safe` and are not affected.
        cfg.alloc_pref = self.limits.prefer_fallible_allocations.into();
        cfg.max_input_bytes = self.limits.max_input_bytes;
        cfg
    }

    /// Enable extraction of gain map and depth map data into `DecodeOutput`
    /// extras.
    ///
    /// When enabled, both the encoded `GainMapSource` and the
    /// `DecodedGainMap` are attached as decode extras.
    /// Depth maps (when available) are attached as
    /// [`AvifDepthMap`](crate::AvifDepthMap). Default: **false**.
    ///
    /// `ImageInfo` metadata (`supplements`, `GainMapPresence`) is always
    /// populated from container probe data regardless of this flag.
    #[must_use]
    pub fn with_extract_gain_map(mut self, extract: bool) -> Self {
        self.extract_gain_map = extract;
        self
    }

    /// Random-access streaming animation frame decoder from `Read + Seek`:
    /// parses only `ftyp` + `moov` up front without buffering `mdat` payloads
    /// and reads each frame's sample bytes on demand.
    pub fn animation_frame_decoder_from_reader<
        R: std::io::Read + std::io::Seek + Send + 'static,
    >(
        self,
        reader: R,
        preferred: &[PixelFormat],
    ) -> Result<AvifAnimationFrameDecoder, At<CodecError>> {
        self.animation_frame_decoder_from_reader_inner(reader, preferred)
            .map_err(zencodec::CodecError::of)
    }

    /// Check input data size against limits.
    fn check_input_size(&self, data: &[u8]) -> Result<(), At<Error>> {
        self.limits
            .check_input_size(data.len() as u64)
            .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;
        Ok(())
    }

    /// Check decoded image dimensions and estimated memory against limits.
    pub(super) fn check_decode_limits(
        &self,
        info: &crate::image::ImageInfo,
    ) -> Result<(), At<Error>> {
        self.check_streaming_decode_limits(info, false, None)
    }

    /// Check decoded image dimensions and estimated memory against limits for
    /// streaming / push decode (honoring `prefer_8bit` and per-row grid strips
    /// when not materializing a full-frame bake).
    pub(super) fn check_streaming_decode_limits(
        &self,
        info: &crate::image::ImageInfo,
        prefer_8bit: bool,
        grid_rows: Option<u8>,
    ) -> Result<(), At<Error>> {
        self.limits
            .check_dimensions(info.width, info.height)
            .map_err(|_| {
                at!(Error::ImageTooLarge {
                    width: info.width,
                    height: info.height,
                })
            })?;
        // Estimate output memory: width * est_height * max_bpp (4 for RGBA8, 8 for RGBA16)
        let effective_16 = info.bit_depth > 8 && !prefer_8bit;
        let bpp: u64 = if effective_16 {
            if info.has_alpha { 8 } else { 6 }
        } else if info.has_alpha {
            4
        } else {
            3
        };
        let est_height = match grid_rows {
            Some(rows) => u64::from(info.height).div_ceil(u64::from(rows.max(1))),
            None => u64::from(info.height),
        };
        let estimated_mem = u64::from(info.width)
            .saturating_mul(est_height)
            .saturating_mul(bpp);
        self.limits
            .check_memory(estimated_mem)
            .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;
        Ok(())
    }
}

impl<'a> zencodec::decode::DecodeJob<'a> for AvifDecodeJob {
    type Error = At<CodecError>;
    type Dec = AvifDecoder<'a>;
    type StreamDec = AvifStreamingDecoder;
    type AnimationFrameDec = AvifAnimationFrameDecoder;

    fn wrap_sink_error(err: zencodec::decode::SinkError) -> Self::Error {
        CodecError::of(crate::error::map_io_error(err))
    }

    fn with_pulse(mut self, pulse: zencodec::SharedPulse) -> Self {
        self.pulse = Some(pulse);
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    fn with_start_frame_index(mut self, index: u32) -> Self {
        self.start_frame_index = index;
        self
    }

    fn try_set_policy(
        &mut self,
        policy: zencodec::decode::DecodePolicy,
    ) -> Result<(), zencodec::UnsupportedOperation> {
        use zencodec::decode::DecodePolicy;
        let mut admitted = DecodePolicy::none();
        admitted.allow_icc = policy.allow_icc;
        admitted.allow_exif = policy.allow_exif;
        admitted.allow_xmp = policy.allow_xmp;
        admitted.allow_progressive = policy.allow_progressive;
        admitted.allow_animation = policy.allow_animation;
        if policy.allow_truncated == Some(false) {
            admitted.allow_truncated = Some(false);
        }
        if policy.strict == Some(true) {
            admitted.strict = Some(true);
        }
        if admitted != policy {
            return Err(zencodec::UnsupportedOperation::DecodePolicy);
        }
        self.policy = Some(policy);
        Ok(())
    }

    /// `ReconstructHdr` applies the gain map to the SDR base via
    /// `zenpixels-convert::gainmap` (`DecodeCapabilities::reconstructs_hdr()` is `true`):
    /// the output is linear f32 RGBA (1.0 = SDR white / 203 nits) in the
    /// base image's primaries, MaxCLL/MaxFALL measured from the
    /// reconstructed pixels, and the gain-map components still surfaced
    /// for transcode use. Files without a gain map decode as honest SDR.
    /// Alpha-carrying or >8-bit bases are refused loudly — use
    /// [`zencodec::gainmap::GainMapRender::Components`] and apply downstream for those.
    fn with_gain_map_render(mut self, render: zencodec::decode::GainMapRender) -> Self {
        self.gain_map_render = render;
        self
    }

    fn with_extract_gain_map(self, extract: bool) -> Self {
        AvifDecodeJob::with_extract_gain_map(self, extract)
    }

    fn with_crop_hint(mut self, crop: zenpixels::PixelRect) -> Self {
        self.crop_hint = Some(crop);
        self
    }

    fn with_orientation(mut self, hint: zencodec::OrientationHint) -> Self {
        self.orientation = hint;
        self.config.orientation = hint;
        self
    }

    fn probe(&self, data: &[u8]) -> Result<ImageInfo, At<CodecError>> {
        self.probe_inner_with(data, false)
            .map_err(zencodec::CodecError::of)
    }

    fn probe_full(&self, data: &[u8]) -> Result<ImageInfo, At<CodecError>> {
        self.probe_inner_with(data, true)
            .map_err(zencodec::CodecError::of)
    }

    fn output_info(&self, data: &[u8]) -> Result<zencodec::decode::OutputInfo, At<CodecError>> {
        self.output_info_inner(data)
            .map_err(zencodec::CodecError::of)
    }

    /// Every box, item, item extent, animation sample and property, with what
    /// this job's decode does with it. See `codec/inventory.rs`.
    #[cfg(feature = "inventory")]
    fn inventory(&self, data: &[u8]) -> Result<zencodec::inventory::Inventory, At<CodecError>> {
        self.inventory_inner(data)
    }

    fn push_decoder(
        self,
        data: Cow<'a, [u8]>,
        sink: &mut dyn zencodec::decode::DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<zencodec::decode::OutputInfo, At<CodecError>> {
        // Bake path: orientation isn't row-local, so a true row-streamed sink
        // would emit pixels in stored orientation. Route through a full decode
        // (which bakes the buffer upright and reports display dims) and copy the
        // baked rows to the sink. `Preserve` (default) keeps the native, low-
        // memory streaming sink unchanged.
        //
        // `copy_decode_to_sink` is generic over `Self`, so it already returns
        // `Self::Error` (= `At<CodecError>`) via `wrap_sink_error`. The non-bake
        // path wraps the native `At<Error>` once at this boundary.
        //
        // `ReconstructHdr` takes the same route, for the same reason: applying
        // a gain map is whole-image (the map is sampled at an image-to-map
        // scale ratio), so it is not strip-local either. Routing it through
        // the buffered decode makes the row sink agree with the other two
        // paths *by construction* — including the refusal, since
        // `reconstruct_hdr_pixels` rejects 10/12-bit and alpha-carrying bases.
        //
        // zenavif#38: `push_decoder_inner` had no gain-map arm at all. It
        // neither reconstructed nor refused — it returned `Ok` with the SDR
        // base while buffered and streaming both returned `Unsupported`. An
        // error is recoverable; a wrong rendition reported as success is not
        // detectable by the caller at all.
        if will_auto_orient(self.orientation)
            || matches!(
                self.gain_map_render,
                zencodec::decode::GainMapRender::ReconstructHdr { .. }
            )
        {
            return zencodec::helpers::copy_decode_to_sink(
                self,
                data,
                sink,
                preferred,
                Self::wrap_sink_error,
            );
        }
        self.push_decoder_inner(data, sink, preferred)
            .map_err(zencodec::CodecError::of)
    }

    fn decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<AvifDecoder<'a>, At<CodecError>> {
        self.decoder_inner(data, preferred)
            .map_err(zencodec::CodecError::of)
    }

    fn streaming_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<AvifStreamingDecoder, At<CodecError>> {
        self.streaming_decoder_inner(data, preferred)
            .map_err(zencodec::CodecError::of)
    }

    fn animation_frame_decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<AvifAnimationFrameDecoder, At<CodecError>> {
        self.animation_frame_decoder_inner(data, preferred)
            .map_err(zencodec::CodecError::of)
    }

    /// Incremental (sans-I/O) decode via `zencodec-coroutine`: walks top-level
    /// ISOBMFF box headers, parses `ftyp` + `meta`, reports header readiness
    /// before reading `mdat` pixel payloads, and fetches only the exact item
    /// or grid tile byte ranges needed for the decode.
    fn dyn_incremental_decoder(
        self,
        preferred: &[PixelFormat],
    ) -> Result<Box<zencodec::decode::DynIncrementalDecoder>, zencodec::decode::BoxedError> {
        Ok(zencodec::decode::erase_incremental(
            super::incremental::AvifIncremental::try_new(self, preferred)?,
        ))
    }

    /// Controlled incremental decode: suspends at an interpretation boundary
    /// with `InterpretationState::Final` before reading `mdat` pixel payloads,
    /// decoding AV1 frames, or touching the row sink.
    fn dyn_controlled_decoder(
        self,
        preferred: &[PixelFormat],
        storage: zencodec::storage::StorageBudget,
    ) -> Result<Box<zencodec::decode::DynControlledDecoder>, zencodec::decode::BoxedError> {
        super::controlled::start(self, preferred, storage)
    }

    /// Random-access pull decode from a seekable source (`DynReadAt`): reads
    /// only top-level box headers, `ftyp`, `meta`, and the exact item / tile
    /// ranges needed for the decode.
    fn push_decoder_from_source(
        self,
        source: &mut dyn zencodec::source::DynReadAt,
        sink: &mut dyn zencodec::decode::DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<zencodec::decode::OutputInfo, zencodec::decode::BoxedError> {
        super::seekable::push_decoder_from_source(self, source, sink, preferred)
    }
}

impl AvifDecodeJob {
    /// Build a discovery-first parser config for probing (Model A):
    /// drops decode-stage geometry and raster memory limits while retaining
    /// container-parse options, `max_input_bytes`, and (for `probe_full`)
    /// `max_frames` scan bounds.
    fn probe_config(&self, enforce_max_frames: bool) -> crate::DecoderConfig {
        let mut cfg = self.config.inner.clone();
        cfg = cfg.frame_size_limit(0);
        cfg.parser_peak_memory_limit = None;
        cfg.max_memory_bytes = None;
        cfg.parser_total_megapixels_limit = None;
        cfg.parser_max_animation_frames = if enforce_max_frames {
            self.limits.max_frames
        } else {
            None
        };
        cfg.alloc_pref = self.limits.prefer_fallible_allocations.into();
        cfg.max_input_bytes = self.limits.max_input_bytes;
        cfg
    }

    /// `probe`/`probe_full` report metadata for the same entity the probe
    /// describes: an animated file (poster + sequence) reports the colour
    /// **track's** EXIF/XMP/colour/HDR, matching `animation_frame_decoder`,
    /// while `Decode::decode` reports the poster (primary item's) metadata.
    /// That split is deliberate: the probe describes the sequence, the
    /// still decode describes the poster (imazen/zenavif#64).
    ///
    /// Discovery-first (Model A): honors caller cancellation (`Stop`),
    /// `max_input_bytes`, `DecodePolicy` metadata suppression, and (for
    /// `probe_full`) `max_frames` scan bounds without rejecting valid
    /// oversized image dimensions or future decode-buffer memory caps.
    fn probe_inner_with(
        &self,
        data: &[u8],
        enforce_max_frames: bool,
    ) -> Result<ImageInfo, At<Error>> {
        if let Some(ref pulse) = self.pulse {
            enough::Stop::check(pulse).map_err(|e| at!(Error::Cancelled(e)))?;
        }
        self.check_input_size(data)?;
        let decoder = crate::ManagedAvifDecoder::new_for_animation(
            data,
            &self.probe_config(enforce_max_frames),
        )?;
        if enforce_max_frames && let Some(anim) = decoder.animation_info() {
            self.limits
                .check_frames(u32::try_from(anim.frame_count).unwrap_or(u32::MAX))
                .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;
        }
        let mut native_info = if decoder.animation_info().is_some() {
            decoder.probe_animation_info()?
        } else {
            decoder.probe_info()?
        };
        apply_decode_policy_to_native(&mut native_info, self.policy.as_ref());
        if decoder.animation_info().is_some() && self.config.inner.apply_clean_aperture {
            super::animation_spatial::AnimationCrop::resolve(&mut native_info)?;
        }
        // `convert_native_info` reports the Preserve view (stored dims +
        // intrinsic tag); rewrite to display dims + Identity on the bake path.
        let mut info = apply_reported_orientation(
            convert_native_info(&native_info),
            &native_info,
            self.orientation,
        );
        // Detect animation from the container's track structure.
        if let Some(anim) = decoder.animation_info() {
            info = info.with_sequence(ImageSequence::Animation {
                frame_count: Some(anim.frame_count as u32),
                loop_count: Some(codec_loop_count(anim.loop_count)?),
                random_access: true,
            });
        }
        if let Ok(probe) = crate::detect::probe(data) {
            info = info.with_source_encoding_details(probe);
        }
        if let Some(ref policy) = self.policy {
            apply_decode_policy(&mut info, policy);
        }
        Ok(info)
    }

    #[cfg(feature = "inventory")]
    fn inventory_inner(
        &self,
        data: &[u8],
    ) -> Result<zencodec::inventory::Inventory, At<CodecError>> {
        use super::inventory::{GainMapUse, Options};
        self.limits
            .check_input_size(data.len() as u64)
            .map_err(|e| {
                use zencodec::errors::CategorizedError;
                at!(CodecError::from_parts(
                    Some("zenavif"),
                    e.category(),
                    Box::new(e)
                ))
            })?;
        // The container parser configurations: probe/probe_full parse with
        // the same limits-adjusted configuration the decoders use
        // (`effective_config`; imazen/zenavif#65). `decode_parse_config`
        // stays spelled separately so the inventory can keep modelling the
        // two passes independently.
        let parse_config_of = |cfg: &crate::DecoderConfig| {
            let mut pc = zenavif_parse::DecodeConfig::default();
            if let Some(mem) = cfg.parser_peak_memory_limit {
                pc = pc.with_peak_memory_limit(mem);
            }
            if let Some(mp) = cfg.parser_total_megapixels_limit {
                pc = pc.with_total_megapixels_limit(mp);
            }
            if let Some(frames) = cfg.parser_max_animation_frames {
                pc = pc.with_max_animation_frames(frames);
            }
            pc
        };
        let parse_config = parse_config_of(&self.effective_config());
        let limited = self.limits.max_pixels.is_some()
            || self.limits.max_memory_bytes.is_some()
            || self.limits.max_frames.is_some();
        let decode_parse_config = limited.then(|| parse_config_of(&self.effective_config()));
        let policy = self.policy.as_ref();
        // codec/decoder.rs: ReconstructHdr applies the gain map; Components
        // and `extract_gain_map` hand it to the caller.
        let gain_map = match self.gain_map_render {
            zencodec::decode::GainMapRender::ReconstructHdr { .. } => GainMapUse::Reconstruct,
            zencodec::decode::GainMapRender::Components => GainMapUse::Surface,
            _ if self.extract_gain_map => GainMapUse::Surface,
            _ => GainMapUse::Describe,
        };
        let opts = Options {
            gain_map,
            keep_icc: policy.is_none_or(|p| p.resolve_icc(true)),
            keep_exif: policy.is_none_or(|p| p.resolve_exif(true)),
            keep_xmp: policy.is_none_or(|p| p.resolve_xmp(true)),
            parse_config,
            decode_parse_config,
            max_pixels: self.limits.max_pixels,
            allow_animation: policy.is_none_or(|p| p.resolve_animation(true)),
        };
        let stop: &dyn enough::Stop = match self.pulse {
            Some(ref p) => p,
            None => &enough::Unstoppable,
        };
        super::inventory::inventory(data, &opts, stop).map_err(CodecError::of)
    }

    fn output_info_inner(&self, data: &[u8]) -> Result<zencodec::decode::OutputInfo, At<Error>> {
        self.check_input_size(data)?;
        let decoder = crate::ManagedAvifDecoder::new(data, &self.effective_config())?;
        let native_info = decoder.probe_info()?;
        let mut desc = if native_info.bit_depth > 8 {
            if native_info.has_alpha {
                PixelFormat::RGBA16_SRGB
            } else {
                PixelFormat::RGB16_SRGB
            }
        } else if native_info.has_alpha {
            PixelFormat::RGBA8_SRGB
        } else {
            PixelFormat::RGB8_SRGB
        };
        // Transfer and primaries from CICP, by the rule the decode itself
        // applies, so the prediction matches the buffers.
        desc = crate::convert::descriptor_with_cicp(&desc, &native_info);
        // Report the post-orientation output dims + what the decoder bakes:
        // `Correct` bakes the intrinsic orientation (output = display dims,
        // `orientation_applied` = intrinsic); `Preserve` bakes nothing
        // (output = stored dims, `orientation_applied` = Identity, caller orients).
        let (w, h, _) = reported_dims_and_orientation(&native_info, self.orientation);
        let orientation_applied = if will_auto_orient(self.orientation) {
            intrinsic_orientation(&native_info)
        } else {
            zencodec::Orientation::Identity
        };
        Ok(zencodec::decode::OutputInfo::full_decode(w, h, desc)
            .with_orientation_applied(orientation_applied))
    }

    fn decoder_inner<'a>(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<AvifDecoder<'a>, At<Error>> {
        self.check_input_size(&data)?;
        let cfg = self.effective_config();
        Ok(AvifDecoder {
            config: cfg,
            pulse: self.pulse,
            data,
            preferred: preferred.to_vec(),
            limits: self.limits,
            policy: self.policy,
            extract_gain_map: self.extract_gain_map,
            gain_map_render: self.gain_map_render,
            orientation: self.orientation,
        })
    }

    fn streaming_decoder_inner<'a>(
        mut self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<AvifStreamingDecoder, At<Error>> {
        self.check_input_size(&data)?;
        let cfg = self.effective_config();
        let pulse = self.pulse.take().unwrap_or_default();

        let mut decoder = crate::ManagedAvifDecoder::new(&data, &cfg)?;
        let native_info = decoder.probe_info()?;
        let reconstructing = matches!(
            self.gain_map_render,
            zencodec::decode::GainMapRender::ReconstructHdr { .. }
        ) && native_info.gain_map.is_some();
        let streaming_grid_rows = if !reconstructing
            && !will_auto_orient(self.orientation)
            && !decoder.is_overlay()
            && decoder.pre_transforms().is_empty()
            && decoder.is_grid()
        {
            decoder.grid_config().map(|g| g.rows)
        } else {
            None
        };
        self.check_streaming_decode_limits(&native_info, cfg.prefer_8bit, streaming_grid_rows)?;

        // Native grayscale opt-in (zenavif#5) — mirrors the buffered
        // decode: alpha-free monochrome, not reconstructing, not a grid
        // (the grid branch below stitches RGB tiles), gray negotiated.
        // The monochrome strip path runs through full conversion +
        // `StripConverter::new_from_pixels`, which carries the gray
        // descriptor into the emitted strips.
        let mono_source = native_info.monochrome && !native_info.has_alpha;
        if mono_source
            && !reconstructing
            && !decoder.is_grid()
            && icc_allows_native_gray(&native_info)
            && wants_gray_output(preferred)
        {
            decoder.set_native_gray(true);
        }

        // ReconstructHdr path: gain-map application is whole-image (the
        // map is sampled at an image-to-map scale ratio), so decode the
        // full buffer, reconstruct, then emit fixed-height strips —
        // same shape as the orientation-bake path below. Files without
        // a gain map fall through to honest SDR streaming.
        if let zencodec::decode::GainMapRender::ReconstructHdr { target_headroom } =
            self.gain_map_render
            && native_info.gain_map.is_some()
        {
            let will_bake_orientation = super::orientation::will_auto_orient(self.orientation)
                && !super::orientation::intrinsic_orientation(&native_info).is_identity();
            if let Some(ref gm) = native_info.gain_map
                && estimate_gain_map_decode(&gm.gain_map_data, cfg.decode_backend).is_ok()
            {
                let base_pixels =
                    u64::from(native_info.width).saturating_mul(u64::from(native_info.height));
                let bpp: u64 = if native_info.bit_depth > 8 {
                    if native_info.has_alpha { 8 } else { 6 }
                } else if native_info.has_alpha {
                    4
                } else {
                    3
                };
                prepare_gain_map_config(
                    gm,
                    base_pixels,
                    base_pixels.saturating_mul(bpp),
                    0,
                    will_bake_orientation,
                    &self.limits,
                    &cfg,
                )?;
            }
            let (pixels, mut native_info) =
                decoder.decode_full_with_pulse(Some(&pulse), &enough::Unstoppable)?;
            apply_decode_policy_to_native(&mut native_info, self.policy.as_ref());
            let pixels = set_cicp_on_pixels(pixels, &native_info);
            let pixels = attach_source_color_context(pixels, &native_info);
            let will_bake_orientation = super::orientation::will_auto_orient(self.orientation)
                && !super::orientation::intrinsic_orientation(&native_info).is_identity();
            let (hdr, (max_cll, max_fall), _gm_buf) = reconstruct_hdr_pixels(
                pixels,
                &native_info,
                target_headroom,
                &cfg,
                &self.limits,
                will_bake_orientation,
                &pulse,
            )?;
            let (baked, _orientation, w, h) =
                bake_orientation(hdr, &native_info, self.orientation)?;
            let strip_descriptor = baked.format().clone();
            let mut info = apply_reported_orientation(
                convert_native_info(&native_info),
                &native_info,
                self.orientation,
            );
            // Measured envelope of the reconstructed pixels (zencodec
            // contract: MaxCLL/MaxFALL are measured; mastering display
            // passes through unchanged).
            info = info.with_content_light_level(zenpixels::hdr::ContentLightLevel::new(
                max_cll, max_fall,
            ));
            let strip_height = 64u32.min(h.max(1));
            return Ok(AvifStreamingDecoder {
                info,
                y_offset: 0,
                output_width: w,
                output_height: h,
                decoder: None,
                pulse,
                grid_rows: 0,
                grid_cols: 0,
                current_grid_row: 0,
                grid_coded_y: 0,
                grid_coded_width: 0,
                grid_coded_height: 0,
                grid_clap: None,
                expected_tile: None,
                strip_descriptor: strip_descriptor.clone(),
                strip_buffer: None,
                strip_converter: None,
                strip_height,
                strip_hdr: baked.hdr(),
                strip_origin: baked.origin().clone(),
                baked: Some(baked),
                // The bake paths materialise the whole image and have already
                // run `negotiate_format` (HDR reconstruct) or produce a
                // rendition negotiation does not apply to; their strips are
                // slices of a finished buffer.
                output_descriptor: None,
                output_buffer: None,
            });
        }

        // Bake path: orientation is not strip-local (transposes need the whole
        // image), so decode + bake the full buffer once and emit it in
        // fixed-height strips. Mirrors `Decode::decode`'s buffer pipeline. The
        // preserve path (default) falls through to the low-memory grid / strip-
        // converter streaming below, unchanged.
        if will_auto_orient(self.orientation)
            || decoder.is_overlay()
            || !decoder.pre_transforms().is_empty()
        {
            let (pixels, mut native_info) =
                decoder.decode_full_with_pulse(Some(&pulse), &enough::Unstoppable)?;
            apply_decode_policy_to_native(&mut native_info, self.policy.as_ref());
            let pixels = set_cicp_on_pixels(pixels, &native_info);
            let pixels = attach_source_color_context(pixels, &native_info);
            let mono_source = native_info.monochrome && !native_info.has_alpha;
            super::seekable::check_negotiate_memory_limit(
                &self.limits,
                &pixels,
                preferred,
                mono_source,
            )?;
            let pixels = negotiate_format(pixels, preferred, mono_source);
            let (baked, _orientation, w, h) = {
                if will_auto_orient(self.orientation)
                    && !intrinsic_orientation(&native_info).is_identity()
                {
                    let cur_bytes = u64::from(pixels.width())
                        .saturating_mul(u64::from(pixels.height()))
                        .saturating_mul(pixels.format().layout().bytes_per_pixel() as u64);
                    self.limits
                        .check_memory(cur_bytes.saturating_mul(2))
                        .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;
                }
                bake_orientation(pixels, &native_info, self.orientation)?
            };
            let strip_descriptor = baked.format().clone();
            let info = apply_reported_orientation(
                convert_native_info(&native_info),
                &native_info,
                self.orientation,
            );
            // Emit in cache-friendly fixed-height strips (or the whole image if
            // it's short). The baked buffer is contiguous, so a strip is just a
            // row-range view re-copied into a small buffer.
            let strip_height = 64u32.min(h.max(1));
            return Ok(AvifStreamingDecoder {
                info,
                y_offset: 0,
                output_width: w,
                output_height: h,
                decoder: None,
                pulse,
                grid_rows: 0,
                grid_cols: 0,
                current_grid_row: 0,
                grid_coded_y: 0,
                grid_coded_width: 0,
                grid_coded_height: 0,
                grid_clap: None,
                expected_tile: None,
                strip_descriptor: strip_descriptor.clone(),
                strip_buffer: None,
                strip_converter: None,
                strip_height,
                strip_hdr: baked.hdr(),
                strip_origin: baked.origin().clone(),
                baked: Some(baked),
                // The bake paths materialise the whole image and have already
                // run `negotiate_format` (HDR reconstruct) or produce a
                // rendition negotiation does not apply to; their strips are
                // slices of a finished buffer.
                output_descriptor: None,
                output_buffer: None,
            });
        }

        let info = convert_native_info(&native_info);

        if decoder.is_grid() {
            decoder.reject_grid_alpha()?;
            let grid = decoder.grid_config().ok_or_else(|| {
                at!(Error::Decode {
                    code: -1,
                    msg: "grid_config missing after is_grid()",
                })
            })?;
            crate::decoder_managed::grid::check_grid_tile_count(
                usize::from(grid.rows),
                usize::from(grid.columns),
                decoder.grid_tile_count(),
            )?;
            let (output_width, output_height, grid_clap) =
                crate::clap::CleanApertureCrop::resolve_dims(
                    grid.output_width,
                    grid.output_height,
                    native_info.clean_aperture,
                    native_info.chroma_sampling,
                    self.effective_config().apply_clean_aperture,
                )?;

            let effective_16 = native_info.bit_depth > 8 && !self.effective_config().prefer_8bit;
            let base_desc = if effective_16 {
                if native_info.has_alpha {
                    PixelFormat::RGBA16_SRGB
                } else {
                    PixelFormat::RGB16_SRGB
                }
            } else if native_info.has_alpha {
                PixelFormat::RGBA8_SRGB
            } else {
                PixelFormat::RGB8_SRGB
            };

            // Apply CICP metadata to descriptor. No format negotiation for
            // the grid path — tiles produce native format and we stitch raw bytes.
            let mut native_info = native_info;
            apply_decode_policy_to_native(&mut native_info, self.policy.as_ref());
            let strip_descriptor = spec_for_source(base_desc, &native_source_color(&native_info));

            return Ok(AvifStreamingDecoder {
                info,
                y_offset: 0,
                output_width,
                output_height,
                decoder: Some(decoder),
                pulse,
                grid_rows: grid.rows as u32,
                grid_cols: grid.columns as u32,
                current_grid_row: 0,
                grid_coded_y: 0,
                grid_coded_width: grid.output_width,
                grid_coded_height: grid.output_height,
                grid_clap,
                expected_tile: None,
                strip_descriptor: strip_descriptor.clone(),
                strip_buffer: None,
                strip_converter: None,
                strip_height: 0,
                strip_hdr: hdr_for_source(&native_source_color(&native_info)),
                strip_origin: native_source_color(&native_info).color_origin(),
                baked: None,
                // The grid path stitches native-format tiles; the reduction
                // `preferred` asked for is applied to each stitched strip
                // (zenavif#36 — it used to be dropped entirely here).
                output_descriptor: negotiate_strip_descriptor(&strip_descriptor, preferred),
                output_buffer: None,
            });
        }

        // Non-grid: decode YUV, set up strip converter for on-demand conversion.
        // Use the frame-era info the converter returns (not the probe-era
        // one): the buffered path attaches its context from decode_full's
        // info, and strips must describe pixels identically.
        let (converter, mut frame_native) =
            decoder.decode_to_strip_converter_with_pulse(Some(&pulse), &enough::Unstoppable)?;
        apply_decode_policy_to_native(&mut frame_native, self.policy.as_ref());
        // Already carries the container's CICP: `decode_to_strip_converter`
        // stamps the descriptor it mints (zenavif#37). Re-deriving it here
        // from probe-era info would be wrong — the comment below on
        // `frame_native` is the same trap.
        let desc = spec_for_source(converter.descriptor(), &native_source_color(&frame_native));
        let w = converter.display_width() as u32;
        let h = converter.display_height() as u32;
        let strip_h = converter.optimal_strip_height() as u32;

        Ok(AvifStreamingDecoder {
            info,
            y_offset: 0,
            output_width: w,
            output_height: h,
            decoder: None,
            pulse,
            grid_rows: 0,
            grid_cols: 0,
            current_grid_row: 0,
            grid_coded_y: 0,
            grid_coded_width: 0,
            grid_coded_height: 0,
            grid_clap: None,
            expected_tile: None,
            strip_descriptor: desc.clone(),
            strip_buffer: None,
            strip_converter: Some(converter),
            strip_height: strip_h,
            strip_hdr: hdr_for_source(&native_source_color(&frame_native)),
            strip_origin: native_source_color(&frame_native).color_origin(),
            baked: None,
            output_descriptor: negotiate_strip_descriptor(&desc, preferred),
            output_buffer: None,
        })
    }

    fn animation_frame_decoder_inner<'a>(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<AvifAnimationFrameDecoder, At<Error>> {
        // Reject animation when policy disallows it.
        if let Some(ref policy) = self.policy
            && !policy.resolve_animation(true)
        {
            return Err(at!(Error::UnsupportedOperation(
                zencodec::UnsupportedOperation::AnimationDecode,
            )));
        }
        if let Some(pulse) = &self.pulse {
            pulse.check().map_err(|e| at!(Error::Cancelled(e)))?;
        }
        self.check_input_size(&data)?;
        let cfg = self.effective_config();

        // Probe metadata before creating animation decoder (both parse the container,
        // but ManagedAvifDecoder gives us the native ImageInfo for conversion).
        let probe_dec = crate::ManagedAvifDecoder::new_for_animation(&data, &cfg)?;
        let mut native_info = probe_dec.probe_animation_info()?;
        self.check_decode_limits(&native_info)?;
        let crop = if cfg.apply_clean_aperture {
            super::animation_spatial::AnimationCrop::resolve(&mut native_info)?
        } else {
            None
        };
        drop(probe_dec);

        let anim_dec = crate::AnimationDecoder::new_with_pulse(
            &data,
            &cfg,
            self.pulse.as_ref(),
            self.pulse
                .as_ref()
                .map_or(&enough::Unstoppable as &dyn enough::Stop, |p| p),
        )?;
        let probe = crate::detect::probe(&data).ok();
        self.finish_animation_frame_decoder(anim_dec, native_info, crop, probe, &cfg, preferred)
    }

    fn animation_frame_decoder_from_reader_inner<
        R: std::io::Read + std::io::Seek + Send + 'static,
    >(
        self,
        reader: R,
        preferred: &[PixelFormat],
    ) -> Result<AvifAnimationFrameDecoder, At<Error>> {
        if let Some(ref policy) = self.policy
            && !policy.resolve_animation(true)
        {
            return Err(at!(Error::UnsupportedOperation(
                zencodec::UnsupportedOperation::AnimationDecode,
            )));
        }
        if let Some(pulse) = &self.pulse {
            pulse.check().map_err(|e| at!(Error::Cancelled(e)))?;
        }
        let cfg = self.effective_config();
        let mut anim_dec = crate::AnimationDecoder::from_reader(reader, &cfg)?;
        let mut native_info = anim_dec.probe_animation_info()?;
        self.check_decode_limits(&native_info)?;
        let crop = if cfg.apply_clean_aperture {
            super::animation_spatial::AnimationCrop::resolve(&mut native_info)?
        } else {
            None
        };
        self.finish_animation_frame_decoder(anim_dec, native_info, crop, None, &cfg, preferred)
    }

    fn finish_animation_frame_decoder(
        self,
        anim_dec: crate::AnimationDecoder,
        native_info: crate::image::ImageInfo,
        crop: Option<super::animation_spatial::AnimationCrop>,
        probe: Option<crate::detect::AvifProbe>,
        cfg: &crate::DecoderConfig,
        preferred: &[PixelFormat],
    ) -> Result<AvifAnimationFrameDecoder, At<Error>> {
        let anim_info = anim_dec.info().clone();

        // `convert_native_info` reports the Preserve view (stored dims +
        // intrinsic tag); the bake path rewrites the canvas to display dims +
        // Identity, matching the per-frame buffers `render_next_frame` bakes.
        let mut base_info = apply_reported_orientation(
            convert_native_info(&native_info),
            &native_info,
            self.orientation,
        )
        .with_sequence(ImageSequence::Animation {
            frame_count: Some(anim_info.frame_count as u32),
            loop_count: Some(codec_loop_count(anim_info.loop_count)?),
            random_access: true,
        });
        if let Some(probe) = probe {
            base_info = base_info.with_source_encoding_details(probe);
        }
        if let Some(ref policy) = self.policy {
            apply_decode_policy(&mut base_info, policy);
        }

        // Resolve the orientation to bake into each frame: the intrinsic
        // transform on the bake path, `Identity` (no-op) on the preserve path.
        let bake_to = if will_auto_orient(self.orientation) {
            intrinsic_orientation(&native_info)
        } else {
            zencodec::Orientation::Identity
        };

        Ok(AvifAnimationFrameDecoder {
            anim_decoder: anim_dec,
            frames_decoded: 0,
            job_control: crate::cancel::SessionControl::new(self.pulse, None),
            job_session_view: None,
            failed: false,
            start_frame_index: self.start_frame_index,
            info: Arc::new(base_info),
            total_frames: anim_info.frame_count as u32,
            loop_count: codec_loop_count(anim_info.loop_count)?,
            preferred: preferred.to_vec(),
            current_frame: None,
            limits: self.limits,
            bake_to,
            crop,
            alloc_pref: cfg.alloc_pref,
        })
    }

    fn push_decoder_inner(
        self,
        data: Cow<'_, [u8]>,
        sink: &mut dyn zencodec::decode::DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<zencodec::decode::OutputInfo, At<Error>> {
        self.check_input_size(&data)?;
        let cfg = self.effective_config();
        let mut decoder = crate::ManagedAvifDecoder::new(&data, &cfg)?;
        let mut probe_info = decoder.probe_info()?;
        apply_decode_policy_to_native(&mut probe_info, self.policy.as_ref());
        let reconstructing = matches!(
            self.gain_map_render,
            zencodec::decode::GainMapRender::ReconstructHdr { .. }
        ) && probe_info.gain_map.is_some();
        let push_grid_rows = if !reconstructing
            && !decoder.is_overlay()
            && decoder.pre_transforms().is_empty()
            && decoder.is_grid()
        {
            decoder.grid_config().map(|g| g.rows)
        } else {
            None
        };
        self.check_streaming_decode_limits(&probe_info, cfg.prefer_8bit, push_grid_rows)?;

        // Native grayscale opt-in (zenavif#5, gap closed in zenavif#35) —
        // the SAME gate as the buffered (`AvifDecoder::decode`) and streaming
        // (`streaming_decoder_inner`) paths, so all three honour a Gray
        // preference identically: alpha-free monochrome, not reconstructing,
        // not a grid (the grid sink stitches RGB tiles), ICC-compatible.
        // Without this the row sink dropped `preferred` on the floor and
        // always expanded mono to RGB, at 3x the bytes and a descriptor no
        // other path emitted.
        let mono_source = probe_info.monochrome && !probe_info.has_alpha;
        if mono_source
            && !reconstructing
            && !decoder.is_grid()
            && icc_allows_native_gray(&probe_info)
            && wants_gray_output(preferred)
        {
            decoder.set_native_gray(true);
        }

        // Report the descriptor the sink was ACTUALLY handed rather than
        // re-deriving one from bit depth + alpha. The re-derived guess was the
        // second half of zenavif#35: it could not describe a gray output, and
        // any future format decision inside `decode_to_sink` would silently
        // desync `OutputInfo` from the pixels again. Recording makes the two
        // incapable of disagreeing.
        //
        // The same wrapper now also carries the CICP stamp (#37) and the
        // `preferred` reduction (#36) — deliberately in one place, because
        // the descriptor it announces to the caller's sink and the descriptor
        // it reports in `OutputInfo` are then literally the same value.
        let mut recorder = NegotiatingSink {
            inner: sink,
            preferred,
            source_color: native_source_color(&probe_info),
            max_memory_bytes: self.limits.max_memory_bytes,
            direct_grid_sink: false,
            retained_raster_bytes: 0,
            resolved: None,
            scratch: None,
            pending: None,
            budget_err: None,
        };
        let policy = self.policy;
        let res = decoder.decode_to_sink_with_frame_info_pulse(
            self.pulse.as_ref(),
            &enough::Unstoppable,
            &mut recorder,
            |rec, info, direct_grid_sink, retained_raster_bytes| {
                let mut filtered = info.clone();
                apply_decode_policy_to_native(&mut filtered, policy.as_ref());
                rec.source_color = native_source_color(&filtered);
                rec.direct_grid_sink = direct_grid_sink;
                rec.retained_raster_bytes = retained_raster_bytes;
            },
            |rec, live_strip| {
                // Drop the caller-side single-image strip buffer BEFORE
                // `flush_pending` allocates `converted`, preventing a 3-buffer
                // simultaneous peak (`strip_pixels + staged + converted`).
                if rec.pending.is_some() {
                    *live_strip = None;
                }
                rec.flush_pending().map_err(|e| {
                    rec.budget_err
                        .take()
                        .unwrap_or_else(|| crate::error::map_io_error(e))
                })
            },
        );
        if let Some(err) = recorder.budget_err.take() {
            return Err(err);
        }
        let native_info = res?;
        let recorded = recorder
            .resolved
            .map(|(native, target)| target.unwrap_or(native));

        // Fallback only for a decode that emitted no strips at all (so the
        // sink was never told a format): keep the historical derivation.
        let effective_16 = native_info.bit_depth > 8 && !cfg.prefer_8bit;
        let desc = recorded.unwrap_or(if effective_16 {
            if native_info.has_alpha {
                PixelFormat::RGBA16_SRGB
            } else {
                PixelFormat::RGB16_SRGB
            }
        } else if native_info.has_alpha {
            PixelFormat::RGBA8_SRGB
        } else {
            PixelFormat::RGB8_SRGB
        });
        Ok(zencodec::decode::OutputInfo::full_decode(
            native_info.width,
            native_info.height,
            desc,
        ))
    }
}

/// Wrapping [`DecodeRowSink`](zencodec::decode::DecodeRowSink) that makes the
/// row-sink path describe and negotiate its output like the other two.
///
/// It does three things the bare sink could not, all of which have to happen
/// together or the descriptor and the pixels drift apart:
///
/// * **records** the format actually handed downstream, so `push_decoder`
///   reports it instead of re-deriving a guess (zenavif#35);
/// * **stamps** the container's CICP onto that format, so PQ pixels are not
///   handed over labelled `transfer: Unknown` (zenavif#37);
/// * **applies** the `preferred` reduction per strip, so a caller asking for
///   `Rgb8` is not silently handed `Rgb16` or `Rgba8` (zenavif#36).
///
/// When no reduction is negotiated the codec still writes *directly* into the
/// caller's buffer — the stamp changes only the description, never the bytes
/// per pixel — so the low-memory, zero-copy property of the sink path is
/// preserved for the common case. A strip is only staged through `scratch`
/// when a real conversion was asked for and is available.
struct NegotiatingSink<'s> {
    inner: &'s mut dyn zencodec::decode::DecodeRowSink,
    preferred: &'s [PixelFormat],
    source_color: zencodec::SourceColor,
    max_memory_bytes: Option<u64>,
    direct_grid_sink: bool,
    retained_raster_bytes: u64,
    /// `(stamped native, negotiated target)`, decided from the first
    /// descriptor the codec announces. `None` until then.
    resolved: Option<(PixelFormat, Option<PixelFormat>)>,
    /// Native-format staging buffer, only allocated on the converting path.
    scratch: Option<zenpixels::PixelBuf>,
    /// Geometry of the strip currently staged in `scratch`, awaiting
    /// conversion into the caller's sink.
    pending: Option<zencodec::decode::RowStrip>,
    /// Preserved `ResourceLimit` error when strip staging/reduction exceeds `max_memory_bytes`.
    budget_err: Option<At<Error>>,
}

impl NegotiatingSink<'_> {
    /// Decide the output format once, from the codec's native descriptor
    /// (which already carries the container's CICP — `decode_to_sink` stamps
    /// every descriptor it announces).
    fn resolve(&mut self, native: PixelFormat) -> (PixelFormat, Option<PixelFormat>) {
        if let Some(r) = &self.resolved {
            return r.clone();
        }
        let native = if self.source_color.icc_profile.is_some() {
            spec_for_source(native, &self.source_color)
        } else {
            native
        };
        let target = negotiate_strip_descriptor(&native, self.preferred);
        let r = (native, target);
        self.resolved = Some(r.clone());
        r
    }

    /// The format the caller's sink sees.
    fn out_descriptor(&mut self, native: PixelFormat) -> PixelFormat {
        let (stamped, target) = self.resolve(native);
        target.unwrap_or(stamped)
    }

    /// Convert the staged strip and hand it to the caller's sink.
    fn flush_pending(&mut self) -> Result<(), zencodec::decode::SinkError> {
        let Some(strip) = self.pending.take() else {
            return Ok(());
        };
        let Some(staged) = self.scratch.take() else {
            return Ok(());
        };
        let Some((_stamped, Some(target))) = &self.resolved else {
            return Ok(());
        };
        if let Some(limit) = self.max_memory_bytes {
            let cur_bytes = u64::from(staged.width())
                .saturating_mul(u64::from(staged.height()))
                .saturating_mul(staged.format().layout().bytes_per_pixel() as u64);
            let dst_bytes = u64::from(staged.width())
                .saturating_mul(u64::from(staged.height()))
                .saturating_mul(target.layout().bytes_per_pixel() as u64);
            let req = self
                .retained_raster_bytes
                .saturating_add(cur_bytes)
                .saturating_add(dst_bytes);
            if req > limit {
                self.budget_err = Some(at!(Error::ResourceLimit(format!(
                    "push_decoder strip conversion requires {req} bytes, exceeding max_memory_bytes {limit}"
                ))));
                return Err(zencodec::decode::SinkError::from(
                    "max_memory_bytes exceeded during strip conversion",
                ));
            }
        }
        let converted = apply_strip_reduction(staged, target.clone()).ok_or_else(|| {
            zencodec::decode::SinkError::from(
                "negotiated strip conversion failed after its plan was probed",
            )
        })?;
        let src = converted.as_view();
        let meta = zencodec::decode::RowMetadata::from_view(&src);
        let mut dst = self.inner.provide_buffer_with_metadata(
            zencodec::decode::BatchMeta::final_rows(strip.y),
            strip.dimensions(),
            target,
            &meta,
        )?;
        let row_bytes = strip.width as usize * target.layout().bytes_per_pixel();
        for row in 0..strip.height {
            dst.row_mut(row)[..row_bytes].copy_from_slice(&src.row(row)[..row_bytes]);
        }
        Ok(())
    }
}

impl zencodec::decode::DecodeRowSink for NegotiatingSink<'_> {
    fn begin(
        &mut self,
        width: u32,
        height: u32,
        descriptor: PixelFormat,
    ) -> Result<(), zencodec::decode::SinkError> {
        let out = self.out_descriptor(descriptor);
        self.inner.begin(width, height, out)
    }

    fn provide_next_buffer(
        &mut self,
        strip: zencodec::decode::RowStrip,
        descriptor: &PixelFormat,
    ) -> Result<zenpixels::PixelViewMut<'_>, zencodec::decode::SinkError> {
        // `begin` is skipped when a decode produces no strips, and the grid
        // sink calls it lazily; resolve from whichever arrives first.
        let (stamped, target) = self.resolve(descriptor.clone());
        self.flush_pending()?;
        match target {
            // No reduction: the codec writes straight into the caller's
            // buffer, exactly as before — only the announced descriptor
            // gained its CICP.
            None => {
                let mut meta = zencodec::decode::RowMetadata::default();
                meta.origin = Some(self.source_color.color_origin());
                meta.hdr = hdr_for_source(&self.source_color);
                self.inner.provide_buffer_with_metadata(
                    zencodec::decode::BatchMeta::final_rows(strip.y),
                    strip.dimensions(),
                    &stamped,
                    &meta,
                )
            }
            // Reduction: stage the strip in the native format, convert on the
            // next call (or at `finish`).
            Some(_) => {
                if let Some(limit) = self.max_memory_bytes {
                    let scratch_bytes = u64::from(strip.width)
                        .saturating_mul(u64::from(strip.height))
                        .saturating_mul(stamped.layout().bytes_per_pixel() as u64);
                    // On the non-direct-grid strip path, `decode_to_sink_with_frame_info`
                    // holds `strip_pixels` (`scratch_bytes`) alongside any full-raster
                    // `FromPixels` buffer (`retained_raster_bytes`) while copying into `self.scratch`.
                    let req = if self.direct_grid_sink {
                        scratch_bytes
                    } else {
                        self.retained_raster_bytes
                            .saturating_add(scratch_bytes.saturating_mul(2))
                    };
                    if req > limit {
                        self.budget_err = Some(at!(Error::ResourceLimit(format!(
                            "push_decoder strip staging requires {req} bytes, exceeding max_memory_bytes {limit}"
                        ))));
                        return Err(zencodec::decode::SinkError::from(
                            "max_memory_bytes exceeded during strip staging",
                        ));
                    }
                }
                self.pending = Some(strip);
                self.scratch = Some(
                    zenpixels::PixelBuf::new(strip.width, strip.height, stamped)
                        .map_err(|e| {
                            e.at()
                                .at_crate(crate::at_crate_info())
                                .at_str("could not allocate strip staging buffer")
                        })?
                        .with_origin(self.source_color.color_origin())
                        .with_hdr(hdr_for_source(&self.source_color)),
                );
                Ok(self
                    .scratch
                    .as_mut()
                    .expect("scratch was just set")
                    .as_view_mut())
            }
        }
    }

    fn finish(&mut self) -> Result<(), zencodec::decode::SinkError> {
        self.flush_pending()?;
        self.inner.finish()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sink_error_preserves_trace_and_classification() {
        use zencodec::decode::{AnimationFrameDecoder, DecodeJob};
        use zencodec::errors::{CodecIoKind, ErrorCategory};

        let wrappers = [
            super::AvifDecodeJob::wrap_sink_error,
            super::AvifAnimationFrameDecoder::wrap_sink_error,
        ];
        for (wrap, file) in wrappers
            .into_iter()
            .zip(["decode_job.rs", "anim_decoder.rs"])
        {
            let upstream =
                zenpixels::PixelView::from_bytes(&[], 2, 2, &zenpixels::formats::RGB8_SRGB)
                    .unwrap_err()
                    .at()
                    .at_str("sink loan");
            let message = upstream.to_string();
            let origin = upstream.crate_info().unwrap();
            assert_eq!(origin.name(), "zenpixels");
            let locations: Vec<_> = upstream.frames().map(|f| f.location()).collect();
            let mapped = wrap(Box::new(upstream));
            assert_eq!(
                mapped.error().category(),
                ErrorCategory::Io(CodecIoKind::opaque())
            );
            let detail = mapped
                .error()
                .detail()
                .unwrap()
                .downcast_ref::<crate::Error>();
            assert!(matches!(detail, Some(crate::Error::Io(msg)) if msg == &message));
            assert!(std::ptr::eq(mapped.crate_info().unwrap(), origin));
            assert_eq!(mapped.frame_count(), locations.len() + 1);
            assert!(
                mapped
                    .frames()
                    .take(locations.len())
                    .map(|f| f.location())
                    .eq(locations)
            );
            assert!(mapped.contexts().any(|c| c.as_text() == Some("sink loan")));
            let boundary = mapped.frames().last().unwrap();
            assert!(boundary.location().unwrap().file().ends_with(file));
            assert!(
                boundary
                    .contexts()
                    .any(|c| c.as_crate_info().is_some_and(|i| i.name() == "zenavif"))
            );
        }
    }

    #[test]
    fn opaque_sink_error_preserves_cause() {
        use zencodec::decode::DecodeJob;

        let mapped =
            super::AvifDecodeJob::wrap_sink_error(std::io::Error::other("flush failed").into());
        assert_eq!(mapped.crate_info().unwrap().name(), "zenavif");
        assert_eq!(
            mapped.frames().next().unwrap().location().unwrap().file(),
            file!()
        );
        let cause = mapped.contexts().find_map(|c| c.as_error()).unwrap();
        let io = cause
            .source()
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap();
        assert_eq!(io.to_string(), "flush failed");

        let traced = whereat::at(std::io::Error::other("write failed")).at_str("output");
        let mapped = super::AvifDecodeJob::wrap_sink_error(Box::new(traced));
        assert_eq!(mapped.frame_count(), 2);
        assert!(mapped.contexts().any(|c| c.as_text() == Some("output")));
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    use super::*;
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    use crate::codec::encode_config::AvifEncoderConfig;
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    use rgb::Rgb;

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn four_layer_decode_flow() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};

        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200
            };
            8 * 8
        ];
        let img = imgref::ImgVec::new(pixels, 8, 8);
        let encoded = AvifEncoderConfig::new()
            .with_quality(80.0)
            .encode_rgb8(img.as_ref())
            .unwrap();

        let config = AvifDecoderConfig::new();
        let decoded = config
            .job()
            .decoder(Cow::Borrowed(encoded.data()), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!(decoded.width(), 8);
        assert_eq!(decoded.height(), 8);
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn decode_max_input_bytes_rejects() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};

        // First encode a valid image
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200,
            };
            32 * 32
        ];
        let img = imgref::ImgVec::new(pixels, 32, 32);
        let encoded = AvifEncoderConfig::new()
            .with_quality(80.0)
            .encode_rgb8(img.as_ref())
            .unwrap();
        assert!(encoded.data().len() > 100);

        // Decode with max_input_bytes=100 should fail
        let config = AvifDecoderConfig::new();
        let limits = ResourceLimits::none().with_max_input_bytes(100);
        let result = config
            .job()
            .with_limits(limits)
            .decoder(Cow::Borrowed(encoded.data()), &[])
            .and_then(|dec| dec.decode());
        assert!(
            result.is_err(),
            "decode should fail with max_input_bytes=100"
        );
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn decode_max_width_rejects() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};

        // Encode a 32x32 image
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200,
            };
            32 * 32
        ];
        let img = imgref::ImgVec::new(pixels, 32, 32);
        let encoded = AvifEncoderConfig::new()
            .with_quality(80.0)
            .encode_rgb8(img.as_ref())
            .unwrap();

        // Decode with max_width=10 should fail for a 32-wide image
        let config = AvifDecoderConfig::new();
        let limits = ResourceLimits::none()
            .with_max_width(10)
            .with_max_height(10);
        let result = config
            .job()
            .with_limits(limits)
            .decoder(Cow::Borrowed(encoded.data()), &[])
            .and_then(|dec| dec.decode());
        assert!(
            result.is_err(),
            "decode should fail with max_width=10 for 32px image"
        );
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn decode_max_memory_rejects() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};

        // Encode a 32x32 image
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200,
            };
            32 * 32
        ];
        let img = imgref::ImgVec::new(pixels, 32, 32);
        let encoded = AvifEncoderConfig::new()
            .with_quality(80.0)
            .encode_rgb8(img.as_ref())
            .unwrap();

        // 100 bytes of memory is not enough to decode a 32x32 image
        let config = AvifDecoderConfig::new();
        let limits = ResourceLimits::none().with_max_memory(100);
        let result = config
            .job()
            .with_limits(limits)
            .decoder(Cow::Borrowed(encoded.data()), &[])
            .and_then(|dec| dec.decode());
        assert!(
            result.is_err(),
            "decode should fail with max_memory_bytes=100"
        );
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn decode_push_decoder_checks_input_size() {
        use zencodec::decode::{DecodeJob, DecodeRowSink, DecoderConfig, SinkError};
        use zenpixels::PixelViewMut;

        struct DiscardSink {
            buf: Vec<u8>,
        }
        impl DecodeRowSink for DiscardSink {
            fn provide_next_buffer(
                &mut self,
                strip: zencodec::decode::RowStrip,
                descriptor: &PixelFormat,
            ) -> Result<PixelViewMut<'_>, SinkError> {
                let bpp = descriptor.layout().bytes_per_pixel();
                let stride = strip.width as usize * bpp;
                let needed = strip.height as usize * stride;
                self.buf.resize(needed, 0);
                Ok(PixelViewMut::new(
                    &mut self.buf,
                    strip.width,
                    strip.height,
                    stride,
                    descriptor.clone(),
                )
                .expect("buffer sized correctly"))
            }
        }

        // Encode a valid image
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200,
            };
            32 * 32
        ];
        let img = imgref::ImgVec::new(pixels, 32, 32);
        let encoded = AvifEncoderConfig::new()
            .with_quality(80.0)
            .encode_rgb8(img.as_ref())
            .unwrap();

        // push_decoder with max_input_bytes=100 should fail
        let config = AvifDecoderConfig::new();
        let limits = ResourceLimits::none().with_max_input_bytes(100);
        let mut sink = DiscardSink { buf: Vec::new() };
        let result = config.job().with_limits(limits).push_decoder(
            Cow::Borrowed(encoded.data()),
            &mut sink,
            &[],
        );
        assert!(
            result.is_err(),
            "push_decoder should fail with max_input_bytes=100"
        );
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn decode_streaming_checks_input_size() {
        use zencodec::decode::{DecodeJob, DecoderConfig};

        // Encode a valid image
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200,
            };
            32 * 32
        ];
        let img = imgref::ImgVec::new(pixels, 32, 32);
        let encoded = AvifEncoderConfig::new()
            .with_quality(80.0)
            .encode_rgb8(img.as_ref())
            .unwrap();

        // streaming_decoder with max_input_bytes=100 should fail
        let config = AvifDecoderConfig::new();
        let limits = ResourceLimits::none().with_max_input_bytes(100);
        let result = config
            .job()
            .with_limits(limits)
            .streaming_decoder(Cow::Borrowed(encoded.data()), &[]);
        assert!(
            result.is_err(),
            "streaming_decoder should fail with max_input_bytes=100"
        );
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn decode_memory_limit_produces_resource_limit_error() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};

        // Encode a valid image
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200,
            };
            32 * 32
        ];
        let img = imgref::ImgVec::new(pixels, 32, 32);
        let encoded = AvifEncoderConfig::new()
            .with_quality(80.0)
            .encode_rgb8(img.as_ref())
            .unwrap();

        // Set max_memory to 1 byte — decode should fail with ResourceLimit, not Encode
        let config = AvifDecoderConfig::new();
        let limits = ResourceLimits::none().with_max_memory(1);
        let decoder = config
            .job()
            .with_limits(limits)
            .decoder(Cow::Borrowed(encoded.data()), &[]);
        // The limit may be checked at decoder() or decode() stage
        let result = match decoder {
            Err(e) => Err(e),
            Ok(dec) => dec.decode().map(|_| ()),
        };
        assert!(result.is_err(), "expected error from memory limit");
        let err = result.err().unwrap();
        // Pattern B (envelope): the coarse category is read off `At<CodecError>`
        // directly (native `Error::ResourceLimit` maps to `Resource(Limits(Memory))`),
        // and the native detail stays reachable via downcast — faithful to the
        // original `matches!(.., Error::ResourceLimit(_))` intent.
        assert_eq!(
            err.error().category(),
            zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
                zencodec::errors::LimitKind::Memory
            )),
            "expected a memory Resource(Limits) category, got: {err}"
        );
        assert!(
            matches!(
                err.error().detail().and_then(|d| d.downcast_ref::<Error>()),
                Some(Error::ResourceLimit(_))
            ),
            "envelope must carry the native Error::ResourceLimit detail, got: {err}"
        );
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn decode_input_size_limit_produces_resource_limit_error() {
        use zencodec::decode::{DecodeJob, DecoderConfig};

        // Encode a valid image
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200,
            };
            32 * 32
        ];
        let img = imgref::ImgVec::new(pixels, 32, 32);
        let encoded = AvifEncoderConfig::new()
            .with_quality(80.0)
            .encode_rgb8(img.as_ref())
            .unwrap();

        // Set max_input_bytes to 1 — decode should fail with ResourceLimit, not Encode
        let config = AvifDecoderConfig::new();
        let limits = ResourceLimits::none().with_max_input_bytes(1);
        let result = config
            .job()
            .with_limits(limits)
            .decoder(Cow::Borrowed(encoded.data()), &[]);
        assert!(result.is_err(), "expected error from memory limit");
        let err = result.err().unwrap();
        // Pattern B (envelope): the coarse category is read off `At<CodecError>`
        // directly (native `Error::ResourceLimit` maps to `Resource(Limits(Memory))`),
        // and the native detail stays reachable via downcast — faithful to the
        // original `matches!(.., Error::ResourceLimit(_))` intent.
        assert_eq!(
            err.error().category(),
            zencodec::ErrorCategory::Resource(zencodec::errors::ResourceError::Limits(
                zencodec::errors::LimitKind::Memory
            )),
            "expected a memory Resource(Limits) category, got: {err}"
        );
        assert!(
            matches!(
                err.error().detail().and_then(|d| d.downcast_ref::<Error>()),
                Some(Error::ResourceLimit(_))
            ),
            "envelope must carry the native Error::ResourceLimit detail, got: {err}"
        );
    }

    #[test]
    fn try_set_policy_admits_supported_and_rejects_unsupported_fields() {
        use super::AvifDecoderConfig;
        use zencodec::UnsupportedOperation;
        use zencodec::decode::{DecodeJob as _, DecodePolicy, DecoderConfig as _};

        let mut job = AvifDecoderConfig::new().job();
        assert_eq!(job.try_set_policy(DecodePolicy::none()), Ok(()));
        assert_eq!(
            job.try_set_policy(DecodePolicy::untrusted_minimal()),
            Ok(())
        );
        assert_eq!(
            job.try_set_policy(DecodePolicy::untrusted_minimal().with_allow_icc(true)),
            Ok(())
        );
        let retained = job.policy;
        assert_eq!(
            job.try_set_policy(DecodePolicy::none().with_allow_truncated(true)),
            Err(UnsupportedOperation::DecodePolicy)
        );
        assert_eq!(
            job.try_set_policy(DecodePolicy::none().with_strict(false)),
            Err(UnsupportedOperation::DecodePolicy)
        );
        assert_eq!(job.policy, retained, "rejected policy must not mutate job");
    }

    #[cfg(feature = "encode")]
    #[test]
    fn issue_123_allow_icc_discard_all_and_model_a_probes() {
        use super::AvifDecoderConfig;
        use crate::AvifEncoderConfig;
        use std::sync::Arc;
        use zencodec::decode::{
            Decode as _, DecodeJob as _, DecodePolicy, DecoderConfig as _, StreamingDecode as _,
        };
        use zencodec::encode::{EncodeJob as _, Encoder as _, EncoderConfig as _};
        use zencodec::{
            CodecErrorExt as _, ErrorCategory, Metadata, MetadataPolicy, UnsupportedOperation,
        };
        use zenpixels::{
            AlphaMode, ColorSpace, PixelFormat, PixelView, RenderingIntent, SampleLayout,
        };

        let p3_icc = zenpixels_convert::icc_profiles::DISPLAY_P3_V4;
        let pixels = vec![180u8; 32 * 24 * 3];

        // Encode a 32x24 Display P3 AVIF carrying an explicit P3 ICC profile.
        let p3_spec = PixelFormat::new(
            SampleLayout::RGB8,
            ColorSpace::icc(
                Arc::from(p3_icc),
                3,
                AlphaMode::None,
                RenderingIntent::default(),
            ),
        )
        .unwrap();
        let p3_view = PixelView::from_bytes(&pixels, 32, 24, &p3_spec).unwrap();
        let p3_avif = AvifEncoderConfig::new()
            .with_quality(80.0)
            .job()
            .with_unfiltered_metadata(Metadata::none().with_icc(p3_icc.to_vec()))
            .encoder()
            .unwrap()
            .encode(p3_view.clone())
            .unwrap()
            .into_vec();

        // 1. allow_icc=false and untrusted_minimal() must NOT expose ICC bytes on
        //    ImageInfo OR on the active pixel descriptor (decode + streaming).
        for policy in [
            DecodePolicy::none().with_allow_icc(false),
            DecodePolicy::untrusted_minimal(),
        ] {
            let decoded = AvifDecoderConfig::new()
                .job()
                .try_with_policy(policy)
                .unwrap()
                .decoder(Cow::Borrowed(&p3_avif), &[])
                .unwrap()
                .decode()
                .unwrap();
            assert!(
                decoded.info().source_color.icc_profile.is_none(),
                "ImageInfo must drop ICC under {policy:?}"
            );
            assert!(
                !matches!(decoded.pixels().format().color(), ColorSpace::Icc { .. }),
                "active pixel descriptor must not leak ICC under {policy:?}: {:?}",
                decoded.pixels().format().color()
            );

            let mut stream = AvifDecoderConfig::new()
                .job()
                .try_with_policy(policy)
                .unwrap()
                .streaming_decoder(Cow::Borrowed(&p3_avif), &[])
                .unwrap();
            let (_y, batch) = stream.next_batch().unwrap().expect("first strip");
            assert!(
                !matches!(batch.format().color(), ColorSpace::Icc { .. }),
                "streaming strip descriptor must not leak ICC under {policy:?}: {:?}",
                batch.format().color()
            );
        }

        // 2. Checked DISCARD_ALL must fail closed on unconverted Display P3 samples
        //    (both ColorSpace::Icc(P3) and ColorSpace::DISPLAY_P3) instead of
        //    silently relabeling them as sRGB primaries=1.
        let discard = MetadataPolicy::Custom(zencodec::advanced::MetadataFields::DISCARD_ALL);
        for spec in [
            p3_spec,
            PixelFormat::new(SampleLayout::RGB8, ColorSpace::DISPLAY_P3).unwrap(),
        ] {
            let view = PixelView::from_bytes(&pixels, 32, 24, &spec).unwrap();
            let job = AvifEncoderConfig::new()
                .with_quality(80.0)
                .job()
                .try_with_metadata_policy(Metadata::none().with_icc(p3_icc.to_vec()), discard)
                .unwrap();
            let err = job
                .encoder()
                .unwrap()
                .encode(view)
                .expect_err("checked DISCARD_ALL must refuse relabeling Display P3 as sRGB");
            assert_eq!(
                err.unsupported_operation(),
                Some(&UnsupportedOperation::MetadataRetention),
                "expected MetadataRetention refusal, got: {err}"
            );
        }

        // sRGB pixels under checked DISCARD_ALL succeed cleanly without ICC.
        let srgb_fmt = PixelFormat::RGB8_SRGB;
        let srgb_view = PixelView::from_bytes(&pixels, 32, 24, &srgb_fmt).unwrap();
        let srgb_discard = AvifEncoderConfig::new()
            .with_quality(80.0)
            .job()
            .try_with_metadata_policy(Metadata::none().with_icc(p3_icc.to_vec()), discard)
            .unwrap()
            .encoder()
            .unwrap()
            .encode(srgb_view)
            .expect("sRGB under DISCARD_ALL must succeed")
            .into_vec();
        let probed_srgb = AvifDecoderConfig::new()
            .probe_header(&srgb_discard)
            .unwrap();
        assert!(probed_srgb.source_color.icc_profile.is_none());

        // 3. Inherent AvifDecoderConfig::with_limits preserves standalone limits.
        for lim in [
            ResourceLimits::none().with_max_width(16),
            ResourceLimits::none().with_max_height(16),
            ResourceLimits::none().with_max_input_bytes(16),
            ResourceLimits::none().with_max_memory(1),
        ] {
            assert!(
                AvifDecoderConfig::new()
                    .with_limits(lim)
                    .decode(&p3_avif)
                    .is_err(),
                "AvifDecoderConfig::with_limits({lim:?}).decode must reject"
            );
        }

        // 4. Model A probes: fail on Stop and max_input_bytes, succeed over
        //    declared decode geometry and decode-buffer max_memory.
        struct PreCancelled;
        impl enough::Stop for PreCancelled {
            fn check(&self) -> Result<(), enough::StopReason> {
                Err(enough::StopReason::Cancelled)
            }
        }
        let cancelled = zencodec::SharedPulse::new(zencodec::how_far::StopOnly::new(PreCancelled));
        let stop_err = AvifDecoderConfig::new()
            .job()
            .with_pulse(cancelled.clone())
            .probe(&p3_avif)
            .expect_err("pre-cancelled probe must fail");
        assert_eq!(
            stop_err.error().category(),
            ErrorCategory::Stopped(enough::StopReason::Cancelled),
        );
        let stop_full_err = AvifDecoderConfig::new()
            .job()
            .with_pulse(cancelled)
            .probe_full(&p3_avif)
            .expect_err("pre-cancelled probe_full must fail");
        assert_eq!(
            stop_full_err.error().category(),
            ErrorCategory::Stopped(enough::StopReason::Cancelled),
        );

        assert!(
            AvifDecoderConfig::new()
                .job()
                .with_limits(ResourceLimits::none().with_max_input_bytes(16))
                .probe(&p3_avif)
                .is_err(),
            "probe must enforce max_input_bytes"
        );

        let tight_decode = ResourceLimits::none()
            .with_max_width(8)
            .with_max_height(8)
            .with_max_pixels(16)
            .with_max_memory(1);
        let discovered = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_decode)
            .probe(&p3_avif)
            .expect("Model A probe must succeed over decode geometry/raster limits");
        assert_eq!((discovered.width, discovered.height), (32, 24));
        let discovered_full = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_decode)
            .probe_full(&p3_avif)
            .expect("Model A probe_full must succeed over decode geometry/raster limits");
        assert_eq!((discovered_full.width, discovered_full.height), (32, 24));
    }
}
