//! [`AvifDecoder`] — the buffered single-image decode pipeline (limits,
//! native-gray opt-in, CICP + colour-context attach, HDR reconstruction,
//! format negotiation, orientation bake, gain-map/depth extras) behind the
//! [`zencodec::decode::Decode`] boundary.

use std::borrow::Cow;

use enough::Stop;
use whereat::{At, at};
use zencodec::decode::DecodeOutput;
use zencodec::{CodecError, ResourceLimits};
use zenpixels::PixelFormat;

use super::color::{attach_source_color_context, icc_allows_native_gray, set_cicp_on_pixels};
use super::gain_map::{
    convert_gain_map_info, decode_gain_map_pixels, estimate_gain_map_decode,
    prepare_gain_map_config, reconstruct_hdr_pixels,
};
use super::info::{apply_decode_policy, apply_decode_policy_to_native, convert_native_info};
use super::negotiate::{negotiate_format, wants_gray_output};
use super::orientation::{apply_reported_orientation, bake_orientation};
use crate::error::Error;

/// Single-image AVIF decoder.
pub struct AvifDecoder<'a> {
    pub(super) config: crate::DecoderConfig,
    /// The job's control, polled for cancellation.
    pub(super) pulse: Option<zencodec::SharedPulse>,
    pub(super) data: Cow<'a, [u8]>,
    pub(super) preferred: Vec<PixelFormat>,
    pub(super) limits: ResourceLimits,
    pub(super) policy: Option<zencodec::decode::DecodePolicy>,
    pub(super) extract_gain_map: bool,
    pub(super) gain_map_render: zencodec::decode::GainMapRender,
    /// How to handle the image's stored orientation (`irot`/`imir`).
    /// Default [`OrientationHint::Preserve`](zencodec::OrientationHint::Preserve).
    pub(super) orientation: zencodec::OrientationHint,
}

impl zencodec::decode::Decode for AvifDecoder<'_> {
    type Error = At<CodecError>;

    fn prepare_output(&mut self) -> Result<Option<zenpixels::PixelFormat>, Self::Error> {
        self.prepare_output_inner().map_err(CodecError::of)
    }

    fn decode(self) -> Result<DecodeOutput, At<CodecError>> {
        self.decode_inner().map_err(zencodec::CodecError::of)
    }
}

impl AvifDecoder<'_> {
    fn prepare_output_inner(&self) -> Result<Option<zenpixels::PixelFormat>, At<Error>> {
        use zenavif_parse::ColorInformation;
        use zenpixels::PixelFormat;

        let stop: &dyn Stop = self.pulse.as_ref().map_or(&enough::Unstoppable, |p| p);
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        // Preferred formats can depend on the decoded pixels (for example
        // an RGB-to-gray request). HDR reconstruction also changes the
        // descriptor, so neither case has an early answer here.
        if !self.preferred.is_empty()
            || !matches!(
                self.gain_map_render,
                zencodec::gainmap::GainMapRender::BaseOnly
                    | zencodec::gainmap::GainMapRender::Components
            )
        {
            return Ok(None);
        }
        let mut config = zenavif_parse::DecodeConfig::default();
        if let Some(mem) = self.config.parser_peak_memory_limit {
            config = config.with_peak_memory_limit(mem);
        }
        if let Some(mp) = self.config.parser_total_megapixels_limit {
            config = config.with_total_megapixels_limit(mp);
        }
        if let Some(frames) = self.config.parser_max_animation_frames {
            config = config.with_max_animation_frames(frames);
        }
        let parser = zenavif_parse::AvifParser::from_bytes_with_config(&self.data, &config, stop)
            .map_err(|e| e.map_error(Error::Parse))?;
        if parser.grid_config().is_some()
            || parser.animation_info().is_some()
            || parser.has_alpha_aux_items()
            || parser.alpha_data().is_some()
        {
            return Ok(None);
        }
        let Some(ColorInformation::Nclx {
            color_primaries,
            transfer_characteristics,
            ..
        }) = parser.color_info()
        else {
            return Ok(None);
        };
        let av1 = parser
            .primary_metadata()
            .map_err(|e| e.map_error(Error::Parse))?;
        if av1.monochrome {
            return Ok(None);
        }
        let desc = if av1.bit_depth == 8 || self.config.prefer_8bit {
            PixelFormat::RGB8_SRGB
        } else {
            PixelFormat::RGB16_SRGB
        };
        let color = desc
            .color()
            .clone()
            .with_primaries(
                u8::try_from(*color_primaries)
                    .ok()
                    .and_then(zenpixels::Primaries::from_cicp)
                    .unwrap_or(zenpixels::Primaries::Unknown),
            )
            .with_transfer(
                u8::try_from(*transfer_characteristics)
                    .ok()
                    .and_then(zenpixels::Transfer::from_cicp)
                    .unwrap_or(zenpixels::Transfer::Unknown),
            );
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        Ok(PixelFormat::new(desc.layout(), color).ok())
    }

    fn decode_inner(self) -> Result<DecodeOutput, At<Error>> {
        let stop: &dyn Stop = match &self.pulse {
            Some(p) => p,
            None => &enough::Unstoppable,
        };
        let mut decoder = crate::ManagedAvifDecoder::new(&self.data, &self.config)?;
        let mut native_info = decoder.probe_info()?;
        apply_decode_policy_to_native(&mut native_info, self.policy.as_ref());

        // Check dimensions and memory limits before the expensive pixel decode.
        self.limits
            .check_dimensions(native_info.width, native_info.height)
            .map_err(|_| {
                at!(Error::ImageTooLarge {
                    width: native_info.width,
                    height: native_info.height,
                })
            })?;
        let bpp: u64 = if native_info.bit_depth > 8 {
            if native_info.has_alpha { 8 } else { 6 }
        } else if native_info.has_alpha {
            4
        } else {
            3
        };
        let base_pixels =
            u64::from(native_info.width).saturating_mul(u64::from(native_info.height));
        let estimated_mem = base_pixels * bpp;
        self.limits
            .check_memory(estimated_mem)
            .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;

        let surface_components = match self.gain_map_render {
            zencodec::decode::GainMapRender::BaseOnly => self.extract_gain_map,
            zencodec::decode::GainMapRender::Components
            | zencodec::decode::GainMapRender::ReconstructHdr { .. } => true,
            _ => {
                return Err(at!(Error::InvalidParameters(
                    "unrecognized GainMapRender mode".into()
                )));
            }
        };
        let will_bake_orientation = super::orientation::will_auto_orient(self.orientation)
            && !super::orientation::intrinsic_orientation(&native_info).is_identity();
        if surface_components
            && let Some(ref gm) = native_info.gain_map
            && estimate_gain_map_decode(&gm.gain_map_data, self.config.decode_backend).is_ok()
        {
            prepare_gain_map_config(
                gm,
                base_pixels,
                estimated_mem,
                0,
                will_bake_orientation,
                &self.limits,
                &self.config,
            )?;
        }

        // Native grayscale opt-in (zenavif#5): alpha-free monochrome
        // decodes straight to Gray8/Gray16 (1-2 bytes/pixel) when
        // negotiation selects it. Grid composition stitches RGB tiles and
        // HDR reconstruction needs an RGB base, so both stay expanded
        // (a gray preference is then satisfied post-hoc in
        // `negotiate_format` — exact, since mono RGB is R=G=B).
        let mono_source = native_info.monochrome && !native_info.has_alpha;
        let reconstructing = matches!(
            self.gain_map_render,
            zencodec::decode::GainMapRender::ReconstructHdr { .. }
        ) && native_info.gain_map.is_some();
        if mono_source
            && !reconstructing
            && !decoder.is_grid()
            && icc_allows_native_gray(&native_info)
            && wants_gray_output(&self.preferred)
        {
            decoder.set_native_gray(true);
        }

        let (pixels, mut native_info) =
            decoder.decode_full_with_pulse(self.pulse.as_ref(), &enough::Unstoppable)?;
        apply_decode_policy_to_native(&mut native_info, self.policy.as_ref());

        // Set transfer function and primaries from CICP on the pixel descriptor.
        let pixels = set_cicp_on_pixels(pixels, &native_info);
        // Self-describing pixels: attach the authoritative source color
        // (class-gated). Conversions, orientation, and the load-bearing
        // reduction all propagate it; the HDR reconstruction below
        // replaces the buffer and re-tags it with a linear CICP (no SDR
        // ICC/transfer may carry onto linear f32).
        let pixels = attach_source_color_context(pixels, &native_info);
        // HDR reconstruction (GainMapRender::ReconstructHdr): apply the
        // gain map to the SDR base via zenpixels-convert, BEFORE orientation
        // bake (base and gain map share stored orientation) and before
        // SDR format negotiation (the output is linear f32 RGBA, 1.0 =
        // SDR white / 203 nits). MaxCLL/MaxFALL are MEASURED from the
        // reconstructed pixels per the zencodec contract.
        let mut reconstructed_cll: Option<(u16, u16)> = None;
        let mut reconstructed_gm: Option<zenpixels::PixelBuf> = None;
        let reconstruct_target = match self.gain_map_render {
            zencodec::decode::GainMapRender::ReconstructHdr { target_headroom }
                if native_info.gain_map.is_some() =>
            {
                Some(target_headroom)
            }
            _ => None,
        };
        let pixels = if let Some(target_headroom) = reconstruct_target {
            let will_bake_orientation = super::orientation::will_auto_orient(self.orientation)
                && !super::orientation::intrinsic_orientation(&native_info).is_identity();
            let (hdr, cll, gm_buf) = reconstruct_hdr_pixels(
                pixels,
                &native_info,
                target_headroom,
                &self.config,
                &self.limits,
                will_bake_orientation,
                stop,
            )?;
            reconstructed_cll = Some(cll);
            reconstructed_gm = Some(gm_buf);
            hdr
        } else {
            // BaseOnly / Components — or ReconstructHdr on a file with
            // no gain map, where the base IS the only rendition and an
            // honest SDR output is the correct rendering.
            super::seekable::check_negotiate_memory_limit(
                &self.limits,
                &pixels,
                &self.preferred,
                mono_source,
            )?;
            negotiate_format(pixels, &self.preferred, mono_source)
        };
        // Orientation policy: `Correct` bakes the intrinsic `irot`/`imir`
        // orientation into the pixels and reports display dims + `Identity`;
        // `Preserve` (default) keeps stored orientation and reports the
        // intrinsic tag + stored dims. `convert_native_info` already reports the
        // preserve view, so only the bake path rewrites it.
        let (pixels, _orientation, _w, _h) = {
            if super::orientation::will_auto_orient(self.orientation)
                && !super::orientation::intrinsic_orientation(&native_info).is_identity()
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
        let output_bytes = u64::from(pixels.width())
            .saturating_mul(u64::from(pixels.height()))
            .saturating_mul(pixels.format().layout().bytes_per_pixel() as u64);
        let mut info = apply_reported_orientation(
            convert_native_info(&native_info),
            &native_info,
            self.orientation,
        );
        if let Some(ref policy) = self.policy {
            apply_decode_policy(&mut info, policy);
        }
        if let Some((max_cll, max_fall)) = reconstructed_cll {
            // Measured envelope of the reconstructed pixels — the
            // signaled CLL described the alternate rendition, this
            // describes what we actually produced (zencodec contract:
            // MaxCLL/MaxFALL are measured; mastering display passes
            // through unchanged).
            info = info.with_content_light_level(zenpixels::hdr::ContentLightLevel::new(
                max_cll, max_fall,
            ));
        }
        let mut output = DecodeOutput::new(pixels, info);
        if let Ok(probe) = crate::detect::probe(&self.data) {
            output = output.with_source_encoding_details(probe);
        }
        // Attach gain map / depth map as typed extras only when opted in.
        // Metadata (`ImageInfo.supplements`, `GainMapPresence`) is always
        // populated regardless — only the heavy data blobs are gated.
        if surface_components
            && let Some(gm) = native_info.gain_map
            && let Some(metadata) = convert_gain_map_info(&gm)
        {
            let gm_pixels = if let Some(gm_buf) = reconstructed_gm {
                gm_buf
            } else {
                let gm_cfg = prepare_gain_map_config(
                    &gm,
                    base_pixels,
                    output_bytes,
                    0,
                    false,
                    &self.limits,
                    &self.config,
                )?;
                decode_gain_map_pixels(&gm.gain_map_data, &gm_cfg, stop)?
            };
            let gain = zencodec::decode::DecodedGainMap::try_new(gm_pixels, metadata.clone())
                .map_err(|_| at!(Error::Malformed("invalid gain-map pixels")))?;
            output = output.with_extras(gain);
            let source = zencodec::gainmap::GainMapSource::new(
                gm.gain_map_data,
                zencodec::ImageFormat::Avif,
                metadata,
            );
            output = output.with_extras(source);
        }
        if self.extract_gain_map
            && let Some(dm) = native_info.depth_map
        {
            output = output.with_extras(dm);
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    use super::*;
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    use crate::codec::decode_config::AvifDecoderConfig;
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    use crate::codec::encode_config::AvifEncoderConfig;
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    use imgref::Img;
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    use rgb::Rgb;
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    use zencodec::ImageFormat;

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn decode_roundtrip() {
        let enc = AvifEncoderConfig::new()
            .with_quality(80.0)
            .with_effort_u32(10);
        let pixels = vec![
            Rgb {
                r: 200u8,
                g: 100,
                b: 50
            };
            64
        ];
        let img = Img::new(pixels, 8, 8);
        let encoded = enc.encode_rgb8(img.as_ref()).unwrap();

        let dec = AvifDecoderConfig::new();
        let output = dec.decode(encoded.data()).unwrap();
        assert_eq!(output.info().width, 8);
        assert_eq!(output.info().height, 8);
        assert_eq!(output.info().format, ImageFormat::Avif);
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn single_thread_encode_decode_roundtrip() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        // Encode with SingleThread threading policy
        let pixels: Vec<Rgb<u8>> = vec![
            Rgb {
                r: 100,
                g: 150,
                b: 200,
            };
            16 * 16
        ];
        let img = imgref::ImgVec::new(pixels, 16, 16);
        let config = AvifEncoderConfig::new().with_quality(80.0);
        let limits = ResourceLimits::none().with_threading(zencodec::ThreadingPolicy::Sequential);
        let encoder = config.job().with_limits(limits).encoder().unwrap();
        let encoded = encoder
            .encode(crate::pixel::from_native_imgref(img.as_ref()))
            .unwrap();
        assert!(!encoded.is_empty());

        // Decode with SingleThread threading policy
        let dec_config = AvifDecoderConfig::new();
        let dec_limits =
            ResourceLimits::none().with_threading(zencodec::ThreadingPolicy::Sequential);
        let decoded = dec_config
            .job()
            .with_limits(dec_limits)
            .decoder(Cow::Borrowed(encoded.data()), &[])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!(decoded.info().width, 16);
        assert_eq!(decoded.info().height, 16);
    }
}
