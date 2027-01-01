//! [`AvifEncoder`] — the single-image encoder: config assembly, the pre-flight
//! limit checks + memory-budget thread pin, descriptor to CICP / bit-depth
//! propagation, the per-pixel-format encode helpers, and the
//! [`zencodec::encode::Encoder`] boundary.

use std::sync::Arc;

use rgb::{Rgb, Rgba};
use whereat::{At, at};
use zencodec::encode::EncodeOutput;
use zencodec::{CodecError, ImageFormat, ResourceLimits};
use zenpixels::{PixelFormat, PixelView};

use super::threads::fit_encode_threads_to_memory;
use crate::error::Error;

#[cfg(test)]
mod tests;

/// Single-image AVIF encoder.
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
pub struct AvifEncoder {
    pub(super) controls: super::operating_point::EncodeControls,
    pub(super) planned_orientation: Option<zencodec::encode::OrientationPlan>,
    pub(super) declaration: Option<zencodec::encode::EncodeDeclaration>,
    pub(super) config: crate::EncoderConfig,
    /// The job's control. The native encoders poll it for cancellation only.
    pub(super) pulse: Option<zencodec::SharedPulse>,
    pub(super) exif: Option<Arc<[u8]>>,
    pub(super) icc_profile: Option<Arc<[u8]>>,
    pub(super) xmp: Option<Arc<[u8]>>,
    pub(super) limits: ResourceLimits,
    /// CICP resolved by [`resolve_color_emit`] in `encoder()` (caller-supplied
    /// CICP, possibly derived from an ICC). When set, it is the authority — the
    /// pixel-descriptor color in `apply_descriptor_color` only fills axes this
    /// leaves *unspecified*, so a caller's CICP is never clobbered.
    pub(super) caller_cicp: Option<zencodec::Cicp>,
    pub(super) required_metadata: Option<zencodec::Metadata>,
    pub(super) discard_icc: bool,
    pub(super) discard_cicp: bool,
    /// Record of a memory-budget thread reduction made by `checked_config`
    /// (reductions are never silent). Attached to the [`EncodeOutput`] as a
    /// `String` extra in `make_output`.
    pub(super) threads_note: Option<String>,
    /// Applied to the pixels before encoding; the file says orientation 1.
    pub(super) orientation: zencodec::Orientation,
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl AvifEncoder {
    fn validate_declared(
        &self,
        width: u32,
        height: u32,
        descriptor: PixelFormat,
    ) -> Result<(), At<CodecError>> {
        if let Some(declaration) = &self.declaration
            && (width != declaration.width
                || height != declaration.height
                || descriptor != declaration.pixel_format)
        {
            return Err(super::declared::refusal(
                zencodec::encode::EncodePlanError::Changed,
            ));
        }
        Ok(())
    }

    fn build_config(&self) -> crate::EncoderConfig {
        let mut cfg = self.config.clone();
        if let Some(ref exif) = self.exif {
            cfg = cfg.exif(exif.to_vec());
        }
        if let Some(ref icc) = self.icc_profile {
            cfg = cfg.icc_profile(icc.to_vec());
        }
        if let Some(ref xmp) = self.xmp {
            cfg = cfg.xmp(xmp.to_vec());
        }
        cfg
    }

    /// Pre-flight resource checks + memory-adaptive thread fit, returning the
    /// final native config for this encode (any budget-driven thread pin
    /// applied on top of [`build_config`](Self::build_config)).
    ///
    /// Checks, in order: dimension caps; the raw input-buffer size against
    /// `max_memory_bytes` (cheap floor, kept from the pre-calibrated era);
    /// then the CALIBRATED thread-aware peak estimate at the fitted thread
    /// count via [`fit_encode_threads_to_memory`] — which reduces the thread
    /// count to fit the budget and errors only when even the single-threaded
    /// estimate does not fit. Any reduction is recorded in
    /// [`threads_note`](Self::threads_note) (surfaced by `make_output`).
    fn checked_config(
        &mut self,
        w: usize,
        h: usize,
        bpp: u64,
    ) -> Result<crate::EncoderConfig, At<Error>> {
        self.limits
            .check_dimensions(w as u32, h as u32)
            .map_err(|_| {
                at!(Error::ImageTooLarge {
                    width: w as u32,
                    height: h as u32,
                })
            })?;
        let estimated_mem = w as u64 * h as u64 * bpp;
        self.limits
            .check_memory(estimated_mem)
            .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;
        let (pin, note) = fit_encode_threads_to_memory(
            &self.limits,
            &self.config,
            w as u32,
            h as u32,
            bpp as u8,
        )?;
        self.threads_note = note;
        let mut cfg = self.build_config();
        if let Some(n) = pin {
            cfg = cfg.threads(Some(n));
        }
        Ok(cfg)
    }

    fn make_output(&self, data: Vec<u8>) -> Result<EncodeOutput, At<Error>> {
        self.limits
            .check_output_size(data.len() as u64)
            .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;
        if let Some(meta) = &self.required_metadata {
            let parse_error = |e: At<zenavif_parse::Error>| e.map_error(Error::Parse);
            let parsed = zenavif_parse::AvifParser::from_bytes(&data).map_err(parse_error)?;
            let icc = parsed.color_info().and_then(|colr| match colr {
                zenavif_parse::ColorInformation::IccProfile(icc) => Some(icc.as_slice()),
                _ => None,
            });
            let cicp = parsed.nclx_color_info().and_then(|colr| match colr {
                zenavif_parse::ColorInformation::Nclx {
                    color_primaries,
                    transfer_characteristics,
                    matrix_coefficients,
                    full_range,
                } => Some(zencodec::Cicp::new(
                    u8::try_from(*color_primaries).ok()?,
                    u8::try_from(*transfer_characteristics).ok()?,
                    u8::try_from(*matrix_coefficients).ok()?,
                    *full_range,
                )),
                _ => None,
            });
            let cll = parsed.content_light_level().map(|cll| {
                zenpixels::ContentLightLevel::new(
                    cll.max_content_light_level,
                    cll.max_pic_average_light_level,
                )
            });
            if parsed.exif().transpose().map_err(parse_error)?.as_deref() != meta.exif.as_deref()
                || parsed.xmp().transpose().map_err(parse_error)?.as_deref() != meta.xmp.as_deref()
                || super::orientation::avif_to_orientation(parsed.rotation(), parsed.mirror())
                    != meta.orientation
                || icc != meta.icc_profile.as_deref()
                || meta.cicp.is_some_and(|required| cicp != Some(required))
                || cll != meta.content_light_level
            {
                return Err(at!(Error::UnsupportedOperation(
                    zencodec::UnsupportedOperation::MetadataRetention
                )));
            }
        }
        let mut out = EncodeOutput::new(data, ImageFormat::Avif);
        if let Some(ref note) = self.threads_note {
            // Reductions are never silent: readable by the caller via
            // `output.extras::<String>()` (no zenavif-specific type — this
            // crate adds no public API for it).
            out = out.with_extras(note.clone());
        }
        Ok(out)
    }

    /// An owned cancellation view for the native encoder threads; the shared
    /// pulse itself stays with this encoder.
    fn stop_token(&self) -> almost_enough::StopToken {
        match &self.pulse {
            Some(p) => almost_enough::StopToken::new(p.clone()),
            None => almost_enough::StopToken::new(enough::Unstoppable),
        }
    }

    /// Fill in CICP color axes from the pixel descriptor for the axes a
    /// caller-supplied CICP left *unspecified*. A `Metadata`-set CICP (resolved
    /// in `encoder()` into [`caller_cicp`](Self::caller_cicp) and already lowered
    /// onto the config) is the authority and is never overwritten here — fixing
    /// the prior bug where the descriptor unconditionally clobbered the caller's
    /// primaries/transfer (and never set a matching matrix). For HDR transfers
    /// (PQ/HLG), also switches to 10-bit encoding depth.
    fn apply_descriptor_color(&mut self, desc: &PixelFormat) -> Result<(), At<Error>> {
        use zenpixels::{Primaries, Transfer};

        let transfer = desc.transfer().unwrap_or(zenpixels::Transfer::Unknown);
        let primaries = desc.primaries().unwrap_or(zenpixels::Primaries::Unknown);
        let active_icc_arc = match &desc.color() {
            zenpixels::ColorSpace::Icc { profile, .. } => Some(Arc::clone(profile)),
            _ => None,
        };
        let active_icc = active_icc_arc.as_deref();
        let derived_from_active_icc = active_icc.and_then(super::color::derived_cicp_from_icc);

        // f32 input that isn't PQ/HLG is stored as 8-bit sRGB
        // (`linear_to_srgb_u8`), so the file's transfer is sRGB whatever the
        // input's was.
        let stored_srgb = desc.layout().sample() == zenpixels::SampleType::F32
            && !matches!(transfer, Transfer::Pq | Transfer::Hlg(_));
        if let Some(required) = &self.required_metadata {
            let refusal = || {
                at!(Error::UnsupportedOperation(
                    zencodec::UnsupportedOperation::MetadataRetention
                ))
            };
            // Checked discard policies must never silently relabel unconverted
            // wide-gamut / HDR / non-sRGB ICC pixels as sRGB (primaries=1) or
            // re-emit a discarded ICC profile.
            let is_default_srgb_cicp = |c: zencodec::Cicp| {
                c.color_primaries == 1 && (c.transfer_characteristics == 13 || stored_srgb)
            };
            if let Some(icc) = active_icc {
                if self.discard_icc {
                    match derived_from_active_icc {
                        Some(c) if is_default_srgb_cicp(c) => {}
                        Some(_) if !self.discard_cicp => {}
                        _ => {
                            let _ = icc;
                            return Err(refusal());
                        }
                    }
                }
            } else if self.discard_cicp {
                let non_srgb_primaries =
                    !matches!(primaries, Primaries::Bt709 | Primaries::Unknown);
                let non_srgb_transfer = !stored_srgb
                    && !matches!(
                        transfer,
                        Transfer::Srgb | Transfer::Linear | Transfer::Unknown
                    );
                if (non_srgb_primaries || non_srgb_transfer) && self.icc_profile.is_none() {
                    return Err(refusal());
                }
            }
            let stored = desc.color().to_cicp_lossy().map(|c| {
                let tc = if stored_srgb {
                    13
                } else {
                    c.transfer_characteristics
                };
                zencodec::Cicp::new(c.color_primaries, tc, 0, true)
            });
            if let Some(c) = required.cicp
                && (stored_srgb && c.transfer_characteristics != 13
                    || stored.is_some_and(|current| {
                        (current.color_primaries, current.transfer_characteristics)
                            != (c.color_primaries, c.transfer_characteristics)
                    }))
            {
                return Err(refusal());
            }
            if let Some(icc) = required.icc_profile.as_deref() {
                let same_active_profile = !stored_srgb
                    && matches!(
                        &desc.color(),
                        zenpixels::ColorSpace::Icc { profile, .. } if profile.as_ref() == icc
                    );
                if !same_active_profile
                    && (stored.is_none() || super::color::derived_cicp_from_icc(icc) != stored)
                {
                    return Err(refusal());
                }
            }
        }

        // Which axes did the caller's CICP already pin? An axis is "specified"
        // only if caller_cicp is present AND the code point is not the H.273
        // unspecified/reserved sentinel (primaries/transfer: 0 reserved, 2
        // unspecified). Matrix 0 is Identity — a real value, not unspecified.
        // A caller's "linear" described the f32 input, not the stored sRGB:
        // move it to sRGB, and re-derive a profile that was synthesized from
        // it (a caller's own ICC can't be re-derived and is kept).
        if stored_srgb
            && let Some(c) = self.caller_cicp
            && c.transfer_characteristics == 8
        {
            let fixed =
                zencodec::Cicp::new(c.color_primaries, 13, c.matrix_coefficients, c.full_range);
            let synthesized = super::encode_job::resolve_avif_color(Some(c), None, None)?.icc;
            if self.icc_profile.is_some() && self.icc_profile == synthesized {
                self.icc_profile =
                    super::encode_job::resolve_avif_color(Some(fixed), None, None)?.icc;
            }
            self.caller_cicp = Some(fixed);
            self.config = self.config.clone().transfer_characteristics(13);
        }
        let caller = self.caller_cicp;
        let cp_specified = caller.is_some_and(|c| !matches!(c.color_primaries, 0 | 2));
        let tc_specified = caller.is_some_and(|c| !matches!(c.transfer_characteristics, 0 | 2));

        // If the pixel descriptor carries an active ICC profile with no
        // equivalent CICP derivation, preserve it as the container ICC carrier
        // when the caller left both axes unspecified (including explicit 2/2),
        // and default unpinned axes to unspecified (2/2) whenever the output
        // carries that unmapped profile rather than leaving default sRGB 1/13.
        let unmapped_active_icc =
            active_icc_arc.is_some() && derived_from_active_icc.is_none() && !stored_srgb;
        if unmapped_active_icc && let Some(ref icc_arc) = active_icc_arc {
            if self.discard_icc {
                return Err(at!(Error::UnsupportedOperation(
                    zencodec::UnsupportedOperation::MetadataRetention
                )));
            }
            if self.icc_profile.is_none() && !cp_specified && !tc_specified {
                self.icc_profile = Some(Arc::clone(icc_arc));
                if let Some(ref mut req) = self.required_metadata
                    && req.icc_profile.is_none()
                {
                    req.icc_profile = Some(Arc::clone(icc_arc));
                }
            }
        }
        let unmapped_icc_present = unmapped_active_icc && self.icc_profile.is_some();

        // Map transfer function to CICP transfer_characteristics
        let tc = match desc.transfer() {
            _ if stored_srgb => Some(13),
            Some(Transfer::Pq) => Some(16u8),
            Some(Transfer::Hlg(_)) => Some(18),
            Some(Transfer::Bt709) => Some(1),
            Some(Transfer::Srgb) => Some(13),
            Some(Transfer::Linear) => Some(8),
            Some(Transfer::Unknown) if active_icc.is_none() => Some(2),
            _ if unmapped_icc_present => Some(2),
            _ => derived_from_active_icc.map(|c| c.transfer_characteristics),
        };

        // Map color primaries to CICP color_primaries
        let cp = match desc.primaries() {
            Some(Primaries::Bt2020) => Some(9u8),
            Some(Primaries::DisplayP3) => Some(12),
            Some(Primaries::Bt709) => Some(1),
            Some(Primaries::Unknown) if active_icc.is_none() => Some(2),
            _ if unmapped_icc_present => Some(2),
            _ => derived_from_active_icc.map(|c| c.color_primaries),
        };

        // Fill only the unspecified axes from the descriptor, so the caller's
        // CICP wins on the axes it pinned.
        if let Some(tc_val) = tc
            && !tc_specified
        {
            self.config = self.config.clone().transfer_characteristics(tc_val);
        }
        if let Some(cp_val) = cp
            && !cp_specified
        {
            self.config = self.config.clone().color_primaries(cp_val);
        }

        // The descriptor describes RGB input pixels. Its identity matrix is
        // not a request for identity-coded AV1: the backend chooses the matrix
        // of its RGB-to-YUV conversion. Keep any explicit native config value.

        super::operating_point::apply_still_format_defaults(&mut self.config, desc);
        Ok(())
    }

    /// Convert f32 RGB pixels to u16 and encode via the 16-bit path.
    /// Used for HDR (PQ/HLG) f32 data that would be corrupted by linear_to_srgb_u8().
    fn encode_f32_as_u16_rgb(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let cfg = self.checked_config(w, h, 6)?; // 6 bytes per u16 RGB pixel
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        let rgb = try_collect_vec(raw.as_chunks::<12>().0.iter().map(|c| {
            let r = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            let g = f32::from_le_bytes([c[4], c[5], c[6], c[7]]);
            let b = f32::from_le_bytes([c[8], c[9], c[10], c[11]]);
            Rgb {
                r: (r.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16,
                g: (g.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16,
                b: (b.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16,
            }
        }))?;
        let img = imgref::ImgVec::new(rgb, w, h);
        let result =
            crate::encoder::encode_rgb16_with_pulse(img.as_ref(), &cfg, stop, self.pulse.as_ref())?;
        self.make_output(result.avif_file)
    }

    /// Convert f32 RGBA pixels to u16 and encode via the 16-bit path.
    /// Used for HDR (PQ/HLG) f32 data that would be corrupted by linear_to_srgb_u8().
    fn encode_f32_as_u16_rgba(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let cfg = self.checked_config(w, h, 8)?; // 8 bytes per u16 RGBA pixel
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        let rgba = try_collect_vec(raw.as_chunks::<16>().0.iter().map(|c| {
            let r = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            let g = f32::from_le_bytes([c[4], c[5], c[6], c[7]]);
            let b = f32::from_le_bytes([c[8], c[9], c[10], c[11]]);
            let a = f32::from_le_bytes([c[12], c[13], c[14], c[15]]);
            Rgba {
                r: (r.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16,
                g: (g.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16,
                b: (b.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16,
                a: (a.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16,
            }
        }))?;
        let img = imgref::ImgVec::new(rgba, w, h);
        let result = crate::encoder::encode_rgba16_with_pulse(
            img.as_ref(),
            &cfg,
            stop,
            self.pulse.as_ref(),
        )?;
        self.make_output(result.avif_file)
    }

    // ── Per-format encode helpers ──────────────────────────────────────

    fn do_encode_rgb8(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let cfg = self.checked_config(w, h, 3)?;
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        let rgb: &[Rgb<u8>] = bytemuck::cast_slice(&raw);
        let img = imgref::Img::new(rgb, w, h);
        let result = crate::encoder::encode_rgb8_with_pulse(img, &cfg, stop, self.pulse.as_ref())?;
        self.make_output(result.avif_file)
    }

    fn do_encode_rgba8(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let cfg = self.checked_config(w, h, 4)?;
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        let rgba: &[Rgba<u8>] = bytemuck::cast_slice(&raw);
        let img = imgref::Img::new(rgba, w, h);
        let result = crate::encoder::encode_rgba8_with_pulse(img, &cfg, stop, self.pulse.as_ref())?;
        self.make_output(result.avif_file)
    }

    fn do_encode_gray8(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let cfg = self.checked_config(w, h, 1)?;
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        #[cfg(feature = "encode-mono")]
        {
            // True monochrome AV1 (Cs400): luma-only bitstream, no chroma
            // RDO — measured 2-3x faster at output-byte parity vs the RGB
            // expansion (imazen/zenavif#6).
            let img = imgref::ImgRef::new(&raw, w, h);
            let result =
                crate::encoder::encode_gray8_with_pulse(img, &cfg, stop, self.pulse.as_ref())?;
            self.make_output(result.avif_file)
        }
        #[cfg(not(feature = "encode-mono"))]
        {
            // Gray → RGB for encoding. RGB→YCbCr of R=G=B is exactly
            // neutral chroma, so this is pixel-safe — just slower (chroma
            // RDO still runs). The `encode-mono` feature routes through
            // zenravif's Cs400 path instead.
            let rgb = try_collect_vec(raw.iter().map(|&g| Rgb { r: g, g, b: g }))?;
            let img = imgref::ImgVec::new(rgb, w, h);
            let result = crate::encoder::encode_rgb8_with_pulse(
                img.as_ref(),
                &cfg,
                stop,
                self.pulse.as_ref(),
            )?;
            self.make_output(result.avif_file)
        }
    }

    #[cfg(feature = "encode-mono")]
    fn do_encode_gray16(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        let (w, h) = (pixels.width() as usize, pixels.height() as usize);
        let cfg = self.checked_config(w, h, 2)?;
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        let samples = try_collect_vec(
            raw.as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_ne_bytes),
        )?;
        let img = imgref::ImgRef::new(samples.as_slice(), w, h);
        let result =
            crate::encoder::encode_gray16_with_pulse(img, &cfg, stop, self.pulse.as_ref())?;
        self.make_output(result.avif_file)
    }

    fn do_encode_rgb_f32(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        use linear_srgb::default::linear_to_srgb_u8;
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let cfg = self.checked_config(w, h, 12)?;
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        let rgb = try_collect_vec(raw.as_chunks::<12>().0.iter().map(|c| {
            let r = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            let g = f32::from_le_bytes([c[4], c[5], c[6], c[7]]);
            let b = f32::from_le_bytes([c[8], c[9], c[10], c[11]]);
            Rgb {
                r: linear_to_srgb_u8(r.clamp(0.0, 1.0)),
                g: linear_to_srgb_u8(g.clamp(0.0, 1.0)),
                b: linear_to_srgb_u8(b.clamp(0.0, 1.0)),
            }
        }))?;
        let img = imgref::ImgVec::new(rgb, w, h);
        let result =
            crate::encoder::encode_rgb8_with_pulse(img.as_ref(), &cfg, stop, self.pulse.as_ref())?;
        self.make_output(result.avif_file)
    }

    fn do_encode_rgba_f32(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        use linear_srgb::default::linear_to_srgb_u8;
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let cfg = self.checked_config(w, h, 16)?;
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        let rgba = try_collect_vec(raw.as_chunks::<16>().0.iter().map(|c| {
            let r = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            let g = f32::from_le_bytes([c[4], c[5], c[6], c[7]]);
            let b = f32::from_le_bytes([c[8], c[9], c[10], c[11]]);
            let a = f32::from_le_bytes([c[12], c[13], c[14], c[15]]);
            Rgba {
                r: linear_to_srgb_u8(r.clamp(0.0, 1.0)),
                g: linear_to_srgb_u8(g.clamp(0.0, 1.0)),
                b: linear_to_srgb_u8(b.clamp(0.0, 1.0)),
                a: (a.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
            }
        }))?;
        let img = imgref::ImgVec::new(rgba, w, h);
        let result =
            crate::encoder::encode_rgba8_with_pulse(img.as_ref(), &cfg, stop, self.pulse.as_ref())?;
        self.make_output(result.avif_file)
    }

    fn do_encode_gray_f32(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        use linear_srgb::default::linear_to_srgb_u8;
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let cfg = self.checked_config(w, h, 4)?;
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        let rgb = try_collect_vec(raw.as_chunks::<4>().0.iter().map(|c| {
            let v = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            let s = linear_to_srgb_u8(v.clamp(0.0, 1.0));
            Rgb { r: s, g: s, b: s }
        }))?;
        let img = imgref::ImgVec::new(rgb, w, h);
        let result =
            crate::encoder::encode_rgb8_with_pulse(img.as_ref(), &cfg, stop, self.pulse.as_ref())?;
        self.make_output(result.avif_file)
    }

    fn do_encode_rgb16(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let cfg = self.checked_config(w, h, 6)?;
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        let rgb: &[Rgb<u16>] = bytemuck::cast_slice(&raw);
        let img = imgref::Img::new(rgb, w, h);
        let result = crate::encoder::encode_rgb16_with_pulse(img, &cfg, stop, self.pulse.as_ref())?;
        self.make_output(result.avif_file)
    }

    fn do_encode_rgba16(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        let cfg = self.checked_config(w, h, 8)?;
        let stop = self.stop_token();
        let raw = encoder_input_bytes(&pixels, &stop)?;
        let rgba: &[Rgba<u16>] = bytemuck::cast_slice(&raw);
        let img = imgref::Img::new(rgba, w, h);
        let result =
            crate::encoder::encode_rgba16_with_pulse(img, &cfg, stop, self.pulse.as_ref())?;
        self.make_output(result.avif_file)
    }
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl AvifEncoder {
    /// Validate and lock a declared whole-raster encode plan before encoding.
    pub fn begin_declared(
        &mut self,
        declaration: &zencodec::encode::EncodeDeclaration,
    ) -> Result<zencodec::encode::EncodePlan, At<CodecError>> {
        if self.declaration.is_some() {
            return Err(super::declared::refusal(
                zencodec::encode::EncodePlanError::Changed,
            ));
        }
        if !super::declared::color_supported(&self.config)
            || self.icc_profile.is_some()
            || self.caller_cicp.is_some_and(|c| c != zencodec::Cicp::SRGB)
        {
            return Err(super::declared::refusal(
                zencodec::UnsupportedOperation::EncodePlanning,
            ));
        }
        let plan = super::declared::plan(
            declaration,
            self.planned_orientation,
            self.orientation,
            &self.limits,
        )?;
        self.declaration = Some(
            zencodec::encode::EncodeDeclaration::new(
                declaration.width,
                declaration.height,
                declaration.pixel_format.clone(),
            )
            .with_access(declaration.access),
        );
        Ok(plan)
    }
}

/// Row-pushing AVIF encoder backed by whole-raster buffering before AV1 encode.
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
pub struct AvifRowEncoder {
    encoder: AvifEncoder,
    plan: zencodec::encode::EncodePlan,
    declaration: zencodec::encode::EncodeDeclaration,
    rows_pushed: u32,
    bytes: Vec<u8>,
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl AvifRowEncoder {
    pub(super) fn new(
        mut encoder: AvifEncoder,
        declaration: &zencodec::encode::EncodeDeclaration,
    ) -> Result<Self, At<CodecError>> {
        let plan = encoder.begin_declared(declaration)?;
        let row_bytes = (declaration.width as usize)
            .checked_mul(declaration.pixel_format.layout().bytes_per_pixel())
            .ok_or_else(|| Error::InvalidParameters("row byte count overflow".into()))?;
        let total_bytes = row_bytes
            .checked_mul(declaration.height as usize)
            .ok_or_else(|| Error::InvalidParameters("raster byte count overflow".into()))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(total_bytes)
            .map_err(|_| at!(Error::OutOfMemory))
            .map_err(CodecError::of)?;
        Ok(Self {
            encoder,
            plan,
            declaration: zencodec::encode::EncodeDeclaration::new(
                declaration.width,
                declaration.height,
                declaration.pixel_format.clone(),
            )
            .with_access(declaration.access),
            rows_pushed: 0,
            bytes,
        })
    }
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl zencodec::encode::RowEncoder for AvifRowEncoder {
    type Error = At<CodecError>;

    fn reject(op: zencodec::UnsupportedOperation) -> Self::Error {
        Error::UnsupportedOperation(op).into()
    }

    fn plan(&self) -> &zencodec::encode::EncodePlan {
        &self.plan
    }

    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), Self::Error> {
        if rows.width() != self.declaration.width || rows.format() != &self.declaration.pixel_format
        {
            return Err(super::declared::refusal(
                zencodec::encode::EncodePlanError::Changed,
            ));
        }
        let next = self
            .rows_pushed
            .checked_add(rows.height())
            .ok_or_else(|| super::declared::refusal(zencodec::encode::EncodePlanError::Changed))?;
        if next > self.declaration.height {
            return Err(super::declared::refusal(
                zencodec::encode::EncodePlanError::Changed,
            ));
        }
        let bpp = self.declaration.pixel_format.layout().bytes_per_pixel();
        let row_bytes = self.declaration.width as usize * bpp;
        for band in rows.bands() {
            let stride = band.stride_bytes();
            let src = band.as_bytes();
            for y in 0..band.height() as usize {
                self.bytes
                    .extend_from_slice(&src[y * stride..y * stride + row_bytes]);
            }
        }
        self.rows_pushed = next;
        Ok(())
    }

    fn finish(self) -> Result<EncodeOutput, Self::Error> {
        use zencodec::encode::Encoder as _;
        if self.rows_pushed != self.declaration.height {
            return Err(super::declared::refusal(
                zencodec::encode::EncodePlanError::Changed,
            ));
        }
        let bpp = self.declaration.pixel_format.layout().bytes_per_pixel();
        let stride = self.declaration.width as usize * bpp;
        let view = PixelView::new(
            &self.bytes,
            self.declaration.width,
            self.declaration.height,
            stride,
            &self.declaration.pixel_format,
        )
        .map_err(|e| {
            CodecError::of(
                e.map_error(|_| Error::InvalidParameters("buffered AVIF raster invalid".into()))
                    .at()
                    .at_crate(crate::at_crate_info()),
            )
        })?;
        self.encoder.encode(view)
    }

    fn finish_output(
        self,
    ) -> Result<zencodec::output_patch::OutputFinish<EncodeOutput>, Self::Error> {
        Ok(zencodec::output_patch::OutputFinish::forward(
            self.finish()?,
        ))
    }
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl zencodec::encode::Encoder for AvifEncoder {
    type Error = At<CodecError>;

    fn reject(op: zencodec::UnsupportedOperation) -> At<CodecError> {
        // Bare native error exiting the trait boundary: `.into()` routes through
        // `From<Error> for At<CodecError>`, locating + enveloping in one step.
        Error::UnsupportedOperation(op).into()
    }

    fn encode(self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<CodecError>> {
        self.validate_declared(pixels.width(), pixels.height(), pixels.format().clone())?;
        self.encode_inner(pixels).map_err(zencodec::CodecError::of)
    }
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl AvifEncoder {
    fn encode_inner(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<Error>> {
        use zenpixels::SampleLayout;

        if self.orientation != zencodec::Orientation::Identity {
            let upright = zenpixels_convert::orient::apply_orientation(&pixels, self.orientation)
                .map_err(|_| at!(Error::OutOfMemory))?;
            self.orientation = zencodec::Orientation::Identity;
            return self.encode_inner(upright.as_view());
        }

        // Propagate HDR color metadata from pixel descriptor to encoder config
        let desc = pixels.format();
        // Color first: it is backend-independent and the backend query reads it.
        self.apply_descriptor_color(desc)?;
        if self.config.backend_is_automatic() {
            let image = zencodec::estimate::ImageCharacteristics::new(
                pixels.width(),
                pixels.height(),
                desc.clone(),
            );
            self.config = super::operating_point::resolve_backend_for_image_with_effort(
                &self.config,
                self.controls.effort,
                &image,
            )
            .into_owned();
        }
        let effective_has_alpha = desc.layout().order().has_alpha_slot()
            && !(desc.layout() == SampleLayout::BGRA8
                && desc.color().alpha() == zenpixels::AlphaMode::Opaque);
        self.controls.apply(
            &mut self.config,
            pixels.width(),
            pixels.height(),
            u64::from(pixels.width()) * u64::from(pixels.height()),
            effective_has_alpha,
        )?;

        // For f32 pixels with HDR transfer (PQ/HLG), convert to u16 and use 16-bit
        // path to preserve HDR data. The default f32 path uses linear_to_srgb_u8()
        // which would silently destroy HDR values.
        let is_hdr_transfer = matches!(
            desc.transfer().unwrap_or(zenpixels::Transfer::Unknown),
            zenpixels::Transfer::Pq | zenpixels::Transfer::Hlg(_)
        );

        match desc.layout() {
            SampleLayout::RGBF32 if is_hdr_transfer => {
                return self.encode_f32_as_u16_rgb(pixels);
            }
            SampleLayout::RGBAF32 if is_hdr_transfer => {
                return self.encode_f32_as_u16_rgba(pixels);
            }
            _ => {}
        }

        match desc.layout() {
            SampleLayout::RGB8 => self.do_encode_rgb8(pixels),
            SampleLayout::RGBA8 => self.do_encode_rgba8(pixels),
            SampleLayout::GRAY8 => self.do_encode_gray8(pixels),
            #[cfg(feature = "encode-mono")]
            SampleLayout::GRAY16 => self.do_encode_gray16(pixels),
            SampleLayout::RGB16 => self.do_encode_rgb16(pixels),
            SampleLayout::RGBA16 => self.do_encode_rgba16(pixels),
            SampleLayout::RGBF32 => self.do_encode_rgb_f32(pixels),
            SampleLayout::RGBAF32 => self.do_encode_rgba_f32(pixels),
            SampleLayout::GRAYF32 => self.do_encode_gray_f32(pixels),
            SampleLayout::BGRA8 => {
                // Validate alpha association before swizzling: reject
                // premultiplied/undefined alpha, strip logically opaque BGRA8
                // to RGB8 (ignoring unverified byte 3), and preserve straight
                // alpha via single-pass BGRA → RGBA swizzle.
                match desc.color().alpha() {
                    zenpixels::AlphaMode::Premultiplied | zenpixels::AlphaMode::Undefined => {
                        return Err(at!(Error::UnsupportedOperation(
                            zencodec::UnsupportedOperation::PixelFormat,
                        )));
                    }
                    zenpixels::AlphaMode::Opaque => {
                        let w = pixels.width() as usize;
                        let h = pixels.height() as usize;
                        let cfg = self.checked_config(w, h, 3)?;
                        let stop = self.stop_token();
                        let rgb = convert_4bpp_to_rgb8(&pixels, true, &stop)?;
                        let img = imgref::ImgVec::new(rgb, w, h);
                        let result = crate::encoder::encode_rgb8_with_pulse(
                            img.as_ref(),
                            &cfg,
                            stop,
                            self.pulse.as_ref(),
                        )?;
                        return self.make_output(result.avif_file);
                    }
                    _ => {}
                }
                let w = pixels.width() as usize;
                let h = pixels.height() as usize;
                let cfg = self.checked_config(w, h, 4)?;
                let stop = self.stop_token();
                let rgba = convert_4bpp_to_rgba8(&pixels, &stop)?;
                let img = imgref::ImgVec::new(rgba, w, h);
                let result = crate::encoder::encode_rgba8_with_pulse(
                    img.as_ref(),
                    &cfg,
                    stop,
                    self.pulse.as_ref(),
                )?;
                self.make_output(result.avif_file)
            }
            SampleLayout::RGBX8 => {
                // Byte 3 is padding — strip to 3-channel RGB in one SIMD pass.
                let w = pixels.width() as usize;
                let h = pixels.height() as usize;
                let cfg = self.checked_config(w, h, 3)?;
                let stop = self.stop_token();
                let rgb = convert_4bpp_to_rgb8(&pixels, false, &stop)?;
                let img = imgref::ImgVec::new(rgb, w, h);
                let result = crate::encoder::encode_rgb8_with_pulse(
                    img.as_ref(),
                    &cfg,
                    stop,
                    self.pulse.as_ref(),
                )?;
                self.make_output(result.avif_file)
            }
            SampleLayout::BGRX8 => {
                // BGRA layout with padding byte — swap B↔R and strip to RGB in one SIMD pass.
                let w = pixels.width() as usize;
                let h = pixels.height() as usize;
                let cfg = self.checked_config(w, h, 3)?;
                let stop = self.stop_token();
                let rgb = convert_4bpp_to_rgb8(&pixels, true, &stop)?;
                let img = imgref::ImgVec::new(rgb, w, h);
                let result = crate::encoder::encode_rgb8_with_pulse(
                    img.as_ref(),
                    &cfg,
                    stop,
                    self.pulse.as_ref(),
                )?;
                self.make_output(result.avif_file)
            }
            _ => Err(at!(Error::UnsupportedOperation(
                zencodec::UnsupportedOperation::PixelFormat,
            ))),
        }
    }
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
fn encoder_input_bytes<'a>(
    pixels: &PixelView<'a>,
    stop: &almost_enough::StopToken,
) -> Result<std::borrow::Cow<'a, [u8]>, At<Error>> {
    use almost_enough::Stop as _;
    use std::borrow::Cow;
    use zenpixels::{SampleType, SignalRange};

    let format = pixels.format();
    let raw = pixels
        .to_contiguous_bytes()
        .map_err(|_| at!(Error::OutOfMemory))?;
    if format.range() != Some(SignalRange::Narrow) {
        return Ok(raw);
    }
    let sample_bytes = match format.layout().sample() {
        SampleType::U8 => 1,
        SampleType::U16 => 2,
        _ => {
            return Err(at!(Error::Unsupported(
                "narrow-range AVIF input requires integer RGB or grayscale samples"
            )));
        }
    };
    let color_bytes = usize::from(format.layout().order().color_channels()) * sample_bytes;
    let pixel_bytes = format.layout().bytes_per_pixel();
    let mut raw = match raw {
        Cow::Borrowed(bytes) => try_collect_vec(bytes.iter().copied())?,
        Cow::Owned(bytes) => bytes,
    };
    // Native RGB and gray entry points take full-range values. Expand
    // video black and white in the source precision before those entry
    // points choose their output swing. Alpha and padding stay untouched.
    let expand = |code: u32, shift: u32, max: u32| {
        let span = 219 << shift;
        (code.saturating_sub(16 << shift).min(span) * max + span / 2) / span
    };
    for row in raw.chunks_exact_mut(pixels.width() as usize * pixel_bytes) {
        stop.check().map_err(|e| at!(Error::from(e)))?;
        for pixel in row.chunks_exact_mut(pixel_bytes) {
            if sample_bytes == 1 {
                for code in &mut pixel[..color_bytes] {
                    *code = expand(u32::from(*code), 0, 255) as u8;
                }
            } else {
                for code in pixel[..color_bytes].as_chunks_mut::<2>().0 {
                    let value = expand(u32::from(u16::from_ne_bytes(*code)), 8, 65535);
                    *code = (value as u16).to_ne_bytes();
                }
            }
        }
    }
    Ok(Cow::Owned(raw))
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
#[inline]
fn expand_narrow_u8_color_lanes_4bpp(row: &mut [u8]) {
    for px in row.as_chunks_mut::<4>().0 {
        for c in &mut px[..3] {
            let v = u32::from(*c).saturating_sub(16).min(219);
            *c = ((v * 255 + 109) / 219) as u8;
        }
    }
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
fn convert_4bpp_to_rgba8(
    pixels: &PixelView<'_>,
    stop: &almost_enough::StopToken,
) -> Result<Vec<Rgba<u8>>, At<Error>> {
    use almost_enough::Stop as _;
    use zenpixels::SignalRange;

    stop.check().map_err(|e| at!(Error::from(e)))?;
    let w = pixels.width() as usize;
    let h = pixels.height() as usize;
    let count = w.checked_mul(h).ok_or_else(|| at!(Error::OutOfMemory))?;
    let mut out = bytemuck::allocation::try_zeroed_vec::<Rgba<u8>>(count)
        .map_err(|()| at!(Error::OutOfMemory))?;
    if w == 0 || h == 0 {
        return Ok(out);
    }
    let dst: &mut [u8] = bytemuck::cast_slice_mut(&mut out);
    let dst_stride = w * 4;
    let map_err = |_: garb::SizeError| at!(Error::Unsupported("4bpp layout size mismatch"));
    const STRIP_ROWS: usize = 64;

    if pixels.format().range() == Some(SignalRange::Narrow) {
        let mut row_scratch = Vec::new();
        row_scratch
            .try_reserve_exact(dst_stride)
            .map_err(|_| at!(Error::OutOfMemory))?;
        row_scratch.resize(dst_stride, 0);
        for y in 0..h {
            if y.is_multiple_of(STRIP_ROWS) {
                stop.check().map_err(|e| at!(Error::from(e)))?;
            }
            row_scratch.copy_from_slice(&pixels.row(y as u32)[..dst_stride]);
            expand_narrow_u8_color_lanes_4bpp(&mut row_scratch);
            let dst_row = &mut dst[y * dst_stride..(y + 1) * dst_stride];
            garb::bytes::bgra_to_rgba(&row_scratch, dst_row).map_err(map_err)?;
        }
        return Ok(out);
    }

    if let Some((src, src_stride)) = pixels.as_strided() {
        let mut y0 = 0usize;
        while y0 < h {
            stop.check().map_err(|e| at!(Error::from(e)))?;
            let rows = (h - y0).min(STRIP_ROWS);
            garb::bytes::bgra_to_rgba_strided(
                &src[y0 * src_stride..],
                &mut dst[y0 * dst_stride..(y0 + rows) * dst_stride],
                w,
                rows,
                src_stride,
                dst_stride,
            )
            .map_err(map_err)?;
            y0 += rows;
        }
    } else {
        for y in 0..h {
            if y.is_multiple_of(STRIP_ROWS) {
                stop.check().map_err(|e| at!(Error::from(e)))?;
            }
            let src_row = &pixels.row(y as u32)[..dst_stride];
            let dst_row = &mut dst[y * dst_stride..(y + 1) * dst_stride];
            garb::bytes::bgra_to_rgba(src_row, dst_row).map_err(map_err)?;
        }
    }
    Ok(out)
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
fn convert_4bpp_to_rgb8(
    pixels: &PixelView<'_>,
    is_bgra: bool,
    stop: &almost_enough::StopToken,
) -> Result<Vec<Rgb<u8>>, At<Error>> {
    use almost_enough::Stop as _;
    use zenpixels::SignalRange;

    stop.check().map_err(|e| at!(Error::from(e)))?;
    let w = pixels.width() as usize;
    let h = pixels.height() as usize;
    let count = w.checked_mul(h).ok_or_else(|| at!(Error::OutOfMemory))?;
    let mut out = bytemuck::allocation::try_zeroed_vec::<Rgb<u8>>(count)
        .map_err(|()| at!(Error::OutOfMemory))?;
    if w == 0 || h == 0 {
        return Ok(out);
    }
    let dst: &mut [u8] = bytemuck::cast_slice_mut(&mut out);
    let src_row_bytes = w * 4;
    let dst_stride = w * 3;
    let map_err = |_: garb::SizeError| at!(Error::Unsupported("4bpp layout size mismatch"));
    const STRIP_ROWS: usize = 64;

    if pixels.format().range() == Some(SignalRange::Narrow) {
        let mut row_scratch = Vec::new();
        row_scratch
            .try_reserve_exact(src_row_bytes)
            .map_err(|_| at!(Error::OutOfMemory))?;
        row_scratch.resize(src_row_bytes, 0);
        for y in 0..h {
            if y.is_multiple_of(STRIP_ROWS) {
                stop.check().map_err(|e| at!(Error::from(e)))?;
            }
            row_scratch.copy_from_slice(&pixels.row(y as u32)[..src_row_bytes]);
            expand_narrow_u8_color_lanes_4bpp(&mut row_scratch);
            let dst_row = &mut dst[y * dst_stride..(y + 1) * dst_stride];
            if is_bgra {
                garb::bytes::bgra_to_rgb(&row_scratch, dst_row)
            } else {
                garb::bytes::rgba_to_rgb(&row_scratch, dst_row)
            }
            .map_err(map_err)?;
        }
        return Ok(out);
    }
    if let Some((src, src_stride)) = pixels.as_strided() {
        let mut y0 = 0usize;
        while y0 < h {
            stop.check().map_err(|e| at!(Error::from(e)))?;
            let rows = (h - y0).min(STRIP_ROWS);
            let src_strip = &src[y0 * src_stride..];
            let dst_strip = &mut dst[y0 * dst_stride..(y0 + rows) * dst_stride];
            if is_bgra {
                garb::bytes::bgra_to_rgb_strided(
                    src_strip, dst_strip, w, rows, src_stride, dst_stride,
                )
            } else {
                garb::bytes::rgba_to_rgb_strided(
                    src_strip, dst_strip, w, rows, src_stride, dst_stride,
                )
            }
            .map_err(map_err)?;
            y0 += rows;
        }
    } else {
        for y in 0..h {
            if y.is_multiple_of(STRIP_ROWS) {
                stop.check().map_err(|e| at!(Error::from(e)))?;
            }
            let src_row = &pixels.row(y as u32)[..src_row_bytes];
            let dst_row = &mut dst[y * dst_stride..(y + 1) * dst_stride];
            if is_bgra {
                garb::bytes::bgra_to_rgb(src_row, dst_row)
            } else {
                garb::bytes::rgba_to_rgb(src_row, dst_row)
            }
            .map_err(map_err)?;
        }
    }
    Ok(out)
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
fn try_collect_vec<T>(iter: impl ExactSizeIterator<Item = T>) -> Result<Vec<T>, At<Error>> {
    let mut out = Vec::new();
    out.try_reserve_exact(iter.len())
        .map_err(|_| at!(Error::OutOfMemory))?;
    out.extend(iter);
    Ok(out)
}
