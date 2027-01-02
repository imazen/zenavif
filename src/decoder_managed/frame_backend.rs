//! Internal AV1 frame-decode backend abstraction.
//!
//! Unifies frame decoding and frame-to-output conversion across:
//! - [`Av1FrameBackend::Rav1dSafe`] (default pure-Rust safe rav1d-safe)
//! - [`Av1FrameBackend::Zenav1Aom`] (`zenav1-aom` feature)
//! - [`Av1FrameBackend::Rav1dFfi`] (`unsafe-asm` feature)
//!
//! Kept crate-private (`pub(crate)`) with `#![deny(unsafe_code)]`; any FFI
//! calls live inside [`crate::decoder`].

#![deny(unsafe_code)]

use super::decoder::ManagedRav1d;
use super::frame_convert::{
    ContainerProps, FrameConvertOpts, FrameSupplements, convert_rav1d_to_image,
};
use super::sink::rav1d_frame_to_strip_converter;
use crate::DecodeBackend;
use crate::config::DecoderConfig;
use crate::error::{Error, Result, error_from_rav1d};
use crate::image::ImageInfo;
use crate::layer_select::LayerSelection;
use crate::strip_convert::StripConverter;
use enough::Stop;
use rav1d_safe::{Decoder as Rav1dDecoder, Frame, Settings};
use whereat::at;
use zenpixels::PixelBuf;

/// Backend-erased decoded AV1 frame.
#[allow(clippy::large_enum_variant)]
pub(crate) enum DecodedAv1Frame {
    Rav1dSafe(Frame),
    #[cfg(feature = "zenav1-aom")]
    Zenav1Aom(aom_decode::frame::FrameDecode),
}

impl DecodedAv1Frame {
    /// Decoded `(width, height, bit_depth, is_monochrome)` of this frame prior to RGB(A) conversion.
    pub(crate) fn dims_depth_mono(&self) -> (u32, u32, u8, bool) {
        match self {
            Self::Rav1dSafe(f) => (
                f.width(),
                f.height(),
                f.bit_depth(),
                matches!(f.pixel_layout(), rav1d_safe::PixelLayout::I400),
            ),
            #[cfg(feature = "zenav1-aom")]
            Self::Zenav1Aom(fd) => (
                fd.width as u32,
                fd.height as u32,
                fd.bit_depth as u8,
                fd.monochrome,
            ),
        }
    }
}

/// Internal AV1 still-item frame decoder backend.
pub(crate) enum Av1FrameBackend {
    Rav1dSafe {
        rav1d: ManagedRav1d,
        threads: u32,
        apply_grain: bool,
        frame_size_limit: u32,
        alloc_pref: crate::alloc_util::AllocPref,
        max_memory_bytes: Option<u64>,
    },
    #[cfg(feature = "zenav1-aom")]
    Zenav1Aom {
        frame_size_limit: u32,
        alloc_pref: crate::alloc_util::AllocPref,
        max_memory_bytes: Option<u64>,
    },
}

#[cfg(any(feature = "unsafe-asm", feature = "zenav1-aom"))]
fn validate_single_frame_visible_layers(
    sel: LayerSelection,
    visible_spatial_ids: &[u8],
) -> Result<()> {
    if visible_spatial_ids.len() > 1 {
        return Err(at!(Error::Unsupported(
            "multi-layer dependent stream requires safe Rav1dSafe backend"
        )));
    }
    if let Some(target) = sel.target_layer
        && !visible_spatial_ids.contains(&target)
    {
        return Err(at!(Error::Decode {
            code: -1,
            msg: "lsel target spatial layer is not visible in decoded stream",
        }));
    }
    Ok(())
}

/// Separate synchronous FFI frame backend so `DecodedAv1Frame` remains `Send`
/// for async coroutine decoders even when `unsafe-asm` is enabled.
#[cfg(feature = "unsafe-asm")]
pub(crate) struct FfiFrameBackend {
    ffi: crate::decoder::FfiFrameDecoder,
    alloc_pref: crate::alloc_util::AllocPref,
    max_memory_bytes: Option<u64>,
}

#[cfg(feature = "unsafe-asm")]
impl FfiFrameBackend {
    pub(crate) fn decode_frame(
        &mut self,
        data: &[u8],
        stop: &(impl Stop + ?Sized),
    ) -> Result<crate::decoder::FfiDecodedFrame> {
        self.decode_frame_with_selection(data, LayerSelection::default(), stop)
    }

    pub(crate) fn decode_frame_with_selection(
        &mut self,
        data: &[u8],
        sel: LayerSelection,
        stop: &(impl Stop + ?Sized),
    ) -> Result<crate::decoder::FfiDecodedFrame> {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        if sel.op_index > 0 {
            return Err(at!(Error::Unsupported(
                "a1op operating point > 0 requires safe Rav1dSafe backend"
            )));
        }
        let resolved =
            sel.resolve_for_single_frame_decoder(data, self.alloc_pref, self.max_memory_bytes)?;
        validate_single_frame_visible_layers(sel, resolved.visible_spatial_ids.as_slice())?;
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        self.ffi.decode_frame(resolved.bytes.as_slice())
    }

    pub(crate) fn convert_to_image(
        primary: crate::decoder::FfiDecodedFrame,
        alpha: Option<crate::decoder::FfiDecodedFrame>,
        props: ContainerProps<'_>,
        sup: FrameSupplements,
        opts: FrameConvertOpts,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(PixelBuf, ImageInfo)> {
        crate::decoder::convert_ffi_to_image(primary, alpha, props, sup, opts, stop)
    }
}

impl Av1FrameBackend {
    /// Construct a `Rav1dSafe` backend unconditionally.
    pub(crate) fn new_rav1d_only(config: &DecoderConfig) -> Result<Self> {
        let mut settings = Settings::default();
        settings.threads = config.threads;
        settings.apply_grain = config.apply_grain;
        settings.frame_size_limit = config.frame_size_limit;

        let decoder = Rav1dDecoder::with_settings(settings).map_err(|e| {
            e.map_error(|re| error_from_rav1d(re, "Failed to create decoder"))
                .at()
        })?;
        Ok(Self::Rav1dSafe {
            rav1d: ManagedRav1d::new(decoder),
            threads: config.threads,
            apply_grain: config.apply_grain,
            frame_size_limit: config.frame_size_limit,
            alloc_pref: config.alloc_pref,
            max_memory_bytes: config.max_memory_bytes,
        })
    }

    /// Construct the managed container decoder's backend (`Zenav1Aom` if
    /// requested and enabled, otherwise `Rav1dSafe`).
    pub(crate) fn new_for_managed(config: &DecoderConfig) -> Result<Self> {
        #[cfg(feature = "zenav1-aom")]
        if config.decode_backend == DecodeBackend::Zenav1Aom {
            return Ok(Self::Zenav1Aom {
                frame_size_limit: config.frame_size_limit,
                alloc_pref: config.alloc_pref,
                max_memory_bytes: config.max_memory_bytes,
            });
        }
        let _ = DecodeBackend::Rav1dSafe;
        Self::new_rav1d_only(config)
    }

    /// Construct an FFI `FfiFrameBackend`.
    #[cfg(feature = "unsafe-asm")]
    pub(crate) fn new_ffi(config: &DecoderConfig) -> FfiFrameBackend {
        FfiFrameBackend {
            ffi: crate::decoder::FfiFrameDecoder::new(config),
            alloc_pref: config.alloc_pref,
            max_memory_bytes: config.max_memory_bytes,
        }
    }

    pub(crate) fn is_single_frame(&self) -> bool {
        match self {
            Self::Rav1dSafe { .. } => false,
            #[cfg(feature = "zenav1-aom")]
            Self::Zenav1Aom { .. } => true,
        }
    }

    pub(crate) fn alloc_pref_and_budget(&self) -> (crate::alloc_util::AllocPref, Option<u64>) {
        match self {
            Self::Rav1dSafe {
                alloc_pref,
                max_memory_bytes,
                ..
            } => (*alloc_pref, *max_memory_bytes),
            #[cfg(feature = "zenav1-aom")]
            Self::Zenav1Aom {
                alloc_pref,
                max_memory_bytes,
                ..
            } => (*alloc_pref, *max_memory_bytes),
        }
    }

    pub(crate) fn check_selection_supported(&self, _sel: LayerSelection) -> Result<()> {
        match self {
            Self::Rav1dSafe { .. } => Ok(()),
            #[cfg(feature = "zenav1-aom")]
            Self::Zenav1Aom { .. } => {
                if _sel.op_index > 0 {
                    return Err(at!(Error::Unsupported(
                        "a1op operating point > 0 is not supported on Zenav1Aom backend"
                    )));
                }
                Ok(())
            }
        }
    }

    pub(crate) fn clear_pulse(&mut self) {
        if let Some(rav1d) = self.rav1d_mut() {
            rav1d.clear_pulse();
        }
    }

    pub(crate) fn rav1d_mut(&mut self) -> Option<&mut ManagedRav1d> {
        match self {
            Self::Rav1dSafe { rav1d, .. } => Some(rav1d),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    /// Decode a single AV1 still-image payload using this backend with default
    /// operating-point and layer selection.
    #[allow(dead_code)]
    pub(crate) fn decode_frame(
        &mut self,
        data: &[u8],
        context: &'static str,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        self.decode_frame_with_selection_pulse(data, LayerSelection::default(), context, None, stop)
    }

    /// Decode a single AV1 still-image payload with optional `Pulse` progress/cancellation.
    pub(crate) fn decode_frame_with_pulse(
        &mut self,
        data: &[u8],
        context: &'static str,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        self.decode_frame_with_selection_pulse(
            data,
            LayerSelection::default(),
            context,
            pulse,
            stop,
        )
    }

    /// Decode a single AV1 item payload honoring `a1op`/`lsel`/`a1lx` selection.
    #[allow(dead_code)]
    pub(crate) fn decode_frame_with_selection(
        &mut self,
        data: &[u8],
        sel: LayerSelection,
        context: &'static str,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        self.decode_frame_with_selection_pulse(data, sel, context, None, stop)
    }

    /// Decode a single AV1 item payload honoring `a1op`/`lsel`/`a1lx` selection
    /// and optional `Pulse` progress/cancellation.
    pub(crate) fn decode_frame_with_selection_pulse(
        &mut self,
        data: &[u8],
        sel: LayerSelection,
        context: &'static str,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        self.decode_frame_with_selection_pulse_arg(
            data,
            sel,
            context,
            pulse.map(PulseArg::Shared),
            stop,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn decode_frame_with_selection_borrowed_pulse(
        &mut self,
        data: &[u8],
        sel: LayerSelection,
        context: &'static str,
        pulse: Option<&dyn zencodec::Pulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        self.decode_frame_with_selection_pulse_arg(
            data,
            sel,
            context,
            pulse.map(PulseArg::Borrowed),
            stop,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn decode_frame_with_borrowed_pulse(
        &mut self,
        data: &[u8],
        context: &'static str,
        pulse: Option<&dyn zencodec::Pulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        self.decode_frame_with_selection_borrowed_pulse(
            data,
            LayerSelection::default(),
            context,
            pulse,
            stop,
        )
    }

    fn decode_frame_with_selection_pulse_arg(
        &mut self,
        data: &[u8],
        sel: LayerSelection,
        context: &'static str,
        pulse: Option<PulseArg<'_>>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        self.check_selection_supported(sel)?;
        if !self.is_single_frame() && sel.is_default() {
            return self.decode_resolved_frame_with_pulse_arg(data, sel, &[], context, pulse, stop);
        }
        let (alloc_pref, max_memory_bytes) = self.alloc_pref_and_budget();
        let resolved = sel
            .resolve_for_backend_with_storage(
                self.is_single_frame(),
                data,
                alloc_pref,
                max_memory_bytes,
                None,
            )
            .map_err(|e| match e {
                crate::layer_select::LayerResolveError::Native(err) => err,
                crate::layer_select::LayerResolveError::Budget(err) => {
                    at!(Error::ResourceLimit(err.to_string()))
                }
            })?;
        self.decode_resolved_frame_with_pulse_arg(
            resolved.bytes.as_slice(),
            sel,
            resolved.visible_spatial_ids.as_slice(),
            context,
            pulse,
            stop,
        )
    }

    /// Decode an already-resolved (and optionally pruned) AV1 bitstream.
    #[allow(dead_code)]
    pub(crate) fn decode_resolved_frame(
        &mut self,
        data: &[u8],
        sel: LayerSelection,
        visible_spatial_ids: &[u8],
        context: &'static str,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        self.decode_resolved_frame_with_pulse(data, sel, visible_spatial_ids, context, None, stop)
    }

    /// Decode an already-resolved (and optionally pruned) AV1 bitstream with
    /// optional `Pulse` progress/cancellation.
    pub(crate) fn decode_resolved_frame_with_pulse(
        &mut self,
        data: &[u8],
        sel: LayerSelection,
        visible_spatial_ids: &[u8],
        context: &'static str,
        pulse: Option<&zencodec::SharedPulse>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        self.decode_resolved_frame_with_pulse_arg(
            data,
            sel,
            visible_spatial_ids,
            context,
            pulse.map(PulseArg::Shared),
            stop,
        )
    }

    fn decode_resolved_frame_with_pulse_arg(
        &mut self,
        data: &[u8],
        sel: LayerSelection,
        visible_spatial_ids: &[u8],
        context: &'static str,
        pulse: Option<PulseArg<'_>>,
        stop: &(impl Stop + ?Sized),
    ) -> Result<DecodedAv1Frame> {
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        self.check_selection_supported(sel)?;
        match self {
            Self::Rav1dSafe {
                rav1d,
                threads,
                apply_grain,
                frame_size_limit,
                ..
            } => {
                let owned_shared;
                let shared_pulse = match pulse {
                    Some(PulseArg::Shared(s)) => Some(s),
                    Some(PulseArg::Borrowed(b)) => {
                        owned_shared = b.share().ok();
                        owned_shared.as_ref()
                    }
                    None => None,
                };
                if sel.is_default() {
                    return rav1d
                        .decode_frame_with_pulse(data, context, shared_pulse, stop)
                        .map(DecodedAv1Frame::Rav1dSafe);
                }
                let mut settings = Settings::default();
                settings.threads = *threads;
                settings.apply_grain = *apply_grain;
                settings.frame_size_limit = *frame_size_limit;
                settings.operating_point = sel.op_index;
                settings.all_layers = sel.target_layer.is_some();

                let decoder = Rav1dDecoder::with_settings(settings).map_err(|e| {
                    e.map_error(|re| error_from_rav1d(re, "Failed to create layered decoder"))
                        .at()
                })?;
                let mut temp = ManagedRav1d::new(decoder);
                let out = temp.decode_layered_frame_with_pulse(
                    data,
                    sel.target_layer,
                    visible_spatial_ids,
                    context,
                    shared_pulse,
                    stop,
                );
                if shared_pulse.is_some() {
                    temp.clear_pulse();
                }
                out.map(DecodedAv1Frame::Rav1dSafe)
            }
            #[cfg(feature = "zenav1-aom")]
            Self::Zenav1Aom {
                frame_size_limit,
                alloc_pref,
                ..
            } => {
                validate_single_frame_visible_layers(sel, visible_spatial_ids)?;
                super::aom::decode_item_aom_with_pulse(
                    data,
                    *frame_size_limit,
                    *alloc_pref,
                    pulse.map(PulseArg::as_pulse),
                    stop,
                )
                .map(DecodedAv1Frame::Zenav1Aom)
            }
        }
    }

    /// Convert a decoded primary (+ optional alpha) frame into a [`PixelBuf`] and [`ImageInfo`].
    pub(crate) fn convert_to_image(
        primary: DecodedAv1Frame,
        alpha: Option<DecodedAv1Frame>,
        props: ContainerProps<'_>,
        sup: FrameSupplements,
        opts: FrameConvertOpts,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(PixelBuf, ImageInfo)> {
        match (primary, alpha) {
            (DecodedAv1Frame::Rav1dSafe(p), None) => {
                convert_rav1d_to_image(p, None, props, sup, opts, &stop)
            }
            (DecodedAv1Frame::Rav1dSafe(p), Some(DecodedAv1Frame::Rav1dSafe(a))) => {
                convert_rav1d_to_image(p, Some(a), props, sup, opts, &stop)
            }
            #[cfg(feature = "zenav1-aom")]
            (DecodedAv1Frame::Zenav1Aom(p), None) => {
                super::aom::convert_aom_to_image(p, None, props, sup, opts, stop)
            }
            #[cfg(feature = "zenav1-aom")]
            (DecodedAv1Frame::Zenav1Aom(p), Some(DecodedAv1Frame::Zenav1Aom(a))) => {
                super::aom::convert_aom_to_image(p, Some(a), props, sup, opts, stop)
            }
            #[allow(unreachable_patterns)]
            _ => Err(at!(Error::InvalidState(
                "primary and alpha frames decoded with different backends".into(),
            ))),
        }
    }

    /// Build a [`StripConverter`] from a decoded primary (+ optional alpha) frame.
    pub(crate) fn frame_to_strip_converter(
        primary: DecodedAv1Frame,
        alpha: Option<DecodedAv1Frame>,
        props: ContainerProps<'_>,
        sup: FrameSupplements,
        opts: FrameConvertOpts,
        stop: &(impl Stop + ?Sized),
    ) -> Result<(StripConverter, ImageInfo)> {
        match (primary, alpha) {
            (DecodedAv1Frame::Rav1dSafe(p), None) => {
                rav1d_frame_to_strip_converter(p, None, props, sup, opts, stop)
            }
            (DecodedAv1Frame::Rav1dSafe(p), Some(DecodedAv1Frame::Rav1dSafe(a))) => {
                rav1d_frame_to_strip_converter(p, Some(a), props, sup, opts, stop)
            }
            #[cfg(feature = "zenav1-aom")]
            (DecodedAv1Frame::Zenav1Aom(p), None) => {
                super::sink::aom_frame_to_strip_converter(p, None, props, sup, opts, stop)
            }
            #[cfg(feature = "zenav1-aom")]
            (DecodedAv1Frame::Zenav1Aom(p), Some(DecodedAv1Frame::Zenav1Aom(a))) => {
                super::sink::aom_frame_to_strip_converter(p, Some(a), props, sup, opts, stop)
            }
            #[allow(unreachable_patterns)]
            (p, a) => {
                let (pixels, info) = Self::convert_to_image(p, a, props, sup, opts, stop)?;
                Ok((StripConverter::new_from_pixels(pixels), info))
            }
        }
    }
}

impl Drop for Av1FrameBackend {
    fn drop(&mut self) {
        self.clear_pulse();
    }
}

#[derive(Clone, Copy)]
enum PulseArg<'a> {
    Shared(&'a zencodec::SharedPulse),
    Borrowed(&'a dyn zencodec::Pulse),
}

impl<'a> PulseArg<'a> {
    #[cfg_attr(not(feature = "zenav1-aom"), allow(dead_code))]
    fn as_pulse(self) -> &'a dyn zencodec::Pulse {
        match self {
            Self::Shared(s) => s.as_pulse(),
            Self::Borrowed(b) => b,
        }
    }
}

/// Coordinates progress reporting across multiple sequential single-frame AOM
/// decodes (grid tiles, overlay layers, still+alpha, or buffered animation
/// streams) without overwriting the parent pulse's total across items.
#[cfg_attr(not(feature = "zenav1-aom"), allow(dead_code))]
pub(super) enum AomBatchPulse<'a> {
    Single(&'a dyn zencodec::Pulse),
    Children(std::collections::VecDeque<zencodec::how_far::Child<'a>>),
    Fallback(&'a dyn zencodec::Pulse),
    None,
}

#[cfg_attr(not(feature = "zenav1-aom"), allow(dead_code))]
fn aom_batch_outcome<R>(res: &Result<R>) -> zencodec::how_far::Outcome {
    match res {
        Ok(_) => zencodec::how_far::Outcome::Succeeded,
        Err(e) if matches!(e.error(), Error::Cancelled(_)) => zencodec::how_far::Outcome::Cancelled,
        Err(_) => zencodec::how_far::Outcome::Failed,
    }
}

#[cfg_attr(not(feature = "zenav1-aom"), allow(dead_code))]
impl<'a> AomBatchPulse<'a> {
    pub(super) fn new(
        pulse: Option<&'a dyn zencodec::Pulse>,
        count: usize,
        name: &'static str,
    ) -> Self {
        let Some(p) = pulse else {
            return Self::None;
        };
        if count <= 1 {
            return Self::Single(p);
        }
        let specs =
            vec![
                zencodec::how_far::PhaseSpec::new(name, 1, zencodec::how_far::Total::Unknown,);
                count
            ];
        match p.split(zencodec::how_far::Execution::Sequence, &specs) {
            Ok(children) => Self::Children(children.into()),
            Err(_) => Self::Fallback(p),
        }
    }

    pub(super) fn next_item<R>(
        &mut self,
        f: impl FnOnce(Option<&dyn zencodec::Pulse>) -> Result<R>,
    ) -> Result<R> {
        use zencodec::how_far::Report as _;
        match self {
            Self::Single(p) => f(Some(*p)),
            Self::Children(q) => {
                let child = q.pop_front();
                let res = f(child.as_ref().map(|c| c as &dyn zencodec::Pulse));
                if let Some(c) = child {
                    let _ = c.finish(aom_batch_outcome(&res));
                }
                res
            }
            Self::Fallback(p) => {
                let res = f(None);
                if res.is_ok() {
                    p.advance(1);
                }
                res
            }
            Self::None => f(None),
        }
    }

    pub(super) fn skip_one(&mut self) {
        use zencodec::how_far::{Outcome, Report as _};
        match self {
            Self::Children(q) => {
                if let Some(c) = q.pop_front() {
                    let _ = c.finish(Outcome::Succeeded);
                }
            }
            Self::Fallback(p) => p.advance(1),
            Self::Single(_) | Self::None => {}
        }
    }

    pub(super) fn next_sub_batch<R>(
        &mut self,
        count: usize,
        name: &'static str,
        f: impl FnOnce(AomBatchPulse<'_>) -> Result<R>,
    ) -> Result<R> {
        use zencodec::how_far::Report as _;
        match self {
            Self::Single(p) => f(AomBatchPulse::new(Some(*p), count, name)),
            Self::Children(q) => {
                let child = q.pop_front();
                let sub = AomBatchPulse::new(
                    child.as_ref().map(|c| c as &dyn zencodec::Pulse),
                    count,
                    name,
                );
                let res = f(sub);
                if let Some(c) = child {
                    let _ = c.finish(aom_batch_outcome(&res));
                }
                res
            }
            Self::Fallback(p) => {
                let res = f(AomBatchPulse::Fallback(*p));
                if res.is_ok() && count == 0 {
                    p.advance(1);
                }
                res
            }
            Self::None => f(AomBatchPulse::None),
        }
    }
}

#[cfg(all(test, feature = "unsafe-asm"))]
mod ffi_backend_tests {
    use super::*;
    use crate::decoder_managed::frame_convert::{
        ContainerProps, FrameConvertOpts, FrameSupplements,
    };
    use crate::decoder_managed::metadata::MetadataSource;

    #[test]
    fn ffi_frame_backend_decodes_still_vector() {
        let data = include_bytes!("../../tests/vectors/zenavif/mono_5x3_8b_full.avif");
        let parser = zenavif_parse::AvifParser::from_bytes(data).unwrap();
        let primary = parser.primary_data().unwrap();
        let mut backend = Av1FrameBackend::new_ffi(&DecoderConfig::new().threads(1));
        let frame = backend
            .decode_frame(&primary, &enough::Unstoppable)
            .unwrap();
        let props = ContainerProps::from_parser(&parser, MetadataSource::Primary);
        let opts = FrameConvertOpts {
            prefer_8bit: false,
            native_gray: false,
            apply_clean_aperture: true,
            alloc_pref: crate::alloc_util::AllocPref::CodecDefault,
        };
        let (buf, info) = FfiFrameBackend::convert_to_image(
            frame,
            None,
            props,
            FrameSupplements::default(),
            opts,
            &enough::Unstoppable,
        )
        .unwrap();
        assert_eq!(
            (buf.width(), buf.height(), info.width, info.height),
            (5, 3, 5, 3)
        );
    }
}
