//! Admission and AV1 coding of zencodec gain-map inputs.

use std::borrow::Cow;

#[cfg(feature = "encode-ravif")]
use whereat::ResultAtExt as _;
use whereat::at;
use zenavif_parse::{AV1Metadata, AvifParser};
use zencodec::gainmap::{DecodedGainMap, GainMapInfo, GainMapSource};
use zencodec::{ImageFormat, ResourceLimits, SharedPulse};
#[cfg(feature = "encode-ravif")]
use zenpixels::{SampleEncoding, SampleType};

use crate::{EncoderConfig, Error, Result};

pub(super) enum GainMapInput {
    Pixels(DecodedGainMap),
    Encoded {
        av1: Vec<u8>,
        info: AV1Metadata,
        metadata: GainMapInfo,
        source_len: usize,
    },
}

impl GainMapInput {
    pub(super) fn pixels(map: DecodedGainMap) -> Result<Self> {
        let map = DecodedGainMap::try_new(map.pixels, map.metadata)
            .map_err(|e| at!(Error::InvalidParameters(format!("invalid gain map: {e}"))))?;
        validate_metadata(&map.metadata)?;
        Ok(Self::Pixels(map))
    }

    pub(super) fn encoded(
        map: GainMapSource,
        limits: &ResourceLimits,
        pulse: Option<&SharedPulse>,
    ) -> Result<Self> {
        if map.format != ImageFormat::Avif || map.depth != 0 {
            return Err(at!(Error::InvalidParameters(
                "gain-map source must be AVIF at nesting depth zero".into()
            )));
        }
        validate_metadata(&map.metadata)?;
        let source_len = map.data.len();
        let stop: &dyn enough::Stop = pulse.map_or(&enough::Unstoppable, |pulse| pulse);
        stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
        let (av1, info) = encoded_payload(map.data, limits, stop)?;
        Ok(Self::Encoded {
            av1,
            info,
            metadata: map.metadata,
            source_len,
        })
    }

    pub(super) fn attach(
        self,
        config: EncoderConfig,
        limits: &ResourceLimits,
        pulse: Option<&SharedPulse>,
    ) -> Result<EncoderConfig> {
        let stop: &dyn enough::Stop = match pulse {
            Some(pulse) => pulse,
            None => &enough::Unstoppable,
        };
        stop.check()
            .map_err(|reason| at!(Error::Cancelled(reason)))?;
        let (av1, metadata, info) = match self {
            Self::Pixels(map) => {
                let av1 = encode_pixels(&map, &config, limits, pulse)?;
                let info = inspect(&av1)?;
                (av1, map.metadata, info)
            }
            Self::Encoded {
                av1,
                info,
                metadata,
                source_len,
            } => {
                check_input_size(limits, source_len)?;
                validate_frame(&av1, &info, limits, stop)?;
                (av1, metadata, info)
            }
        };
        limits
            .check_output_size(av1.len() as u64)
            .map_err(|e| at!(Error::ResourceLimit(e.to_string())))?;
        let params = zenavif_parse::GainMapMetadata::from(&metadata.params).to_bytes();
        stop.check()
            .map_err(|reason| at!(Error::Cancelled(reason)))?;
        let mut config = config.with_gain_map(
            av1,
            info.max_frame_width.get(),
            info.max_frame_height.get(),
            info.bit_depth,
            params,
        );
        // Replace both carriers together, including authoritative absence.
        config.gain_map_alt_colr = metadata.alternate_cicp.map(|c| {
            (
                c.color_primaries,
                c.transfer_characteristics,
                c.matrix_coefficients,
                c.full_range,
            )
        });
        config.gain_map_alt_icc = metadata.alternate_icc.as_deref().map(<[u8]>::to_vec);
        Ok(config)
    }
}

fn validate_metadata(info: &GainMapInfo) -> Result<()> {
    if !info.params.is_valid() {
        return Err(at!(Error::InvalidParameters(
            "invalid gain-map parameters".into()
        )));
    }
    if info.alternate_icc.as_deref().is_some_and(|icc| {
        !matches!(
            zenpixels::IccColorSpace::from_icc(icc),
            Some(zenpixels::IccColorSpace::Rgb | zenpixels::IccColorSpace::Gray)
        )
    }) {
        return Err(at!(Error::InvalidParameters(
            "invalid gain-map alternate ICC".into()
        )));
    }
    Ok(())
}

fn inspect(av1: &[u8]) -> Result<AV1Metadata> {
    AV1Metadata::parse_av1_bitstream(av1).map_err(|e| {
        e.map_error(|error| Error::InvalidParameters(format!("invalid gain-map AV1: {error}")))
    })
}

fn check_geometry(limits: &ResourceLimits, w: u32, h: u32, bpp: u64) -> Result<()> {
    limits.check_dimensions(w, h).map_err(|_| {
        at!(Error::ImageTooLarge {
            width: w,
            height: h
        })
    })?;
    limits
        .check_memory(
            u64::from(w)
                .saturating_mul(u64::from(h))
                .saturating_mul(bpp),
        )
        .map_err(|e| at!(Error::ResourceLimit(e.to_string())))
}

fn check_input_size(limits: &ResourceLimits, len: usize) -> Result<()> {
    limits
        .check_input_size(len as u64)
        .map_err(|e| at!(Error::ResourceLimit(e.to_string())))
}

fn encoded_payload(
    data: Vec<u8>,
    limits: &ResourceLimits,
    stop: &dyn enough::Stop,
) -> Result<(Vec<u8>, AV1Metadata)> {
    check_input_size(limits, data.len())?;
    let (av1, info) = if data.get(4..8) == Some(b"ftyp") {
        let mut config = zenavif_parse::DecodeConfig::default();
        if let Some(memory) = limits.max_memory_bytes {
            config = config.with_peak_memory_limit(memory);
        }
        let parsed = AvifParser::from_bytes_with_config(&data, &config, stop)
            .map_err(|e| e.map_error(Error::Parse))?;
        if parsed.animation_info().is_some()
            || parsed.grid_config().is_some()
            || parsed.alpha_data().is_some()
            || parsed.gain_map_data().is_some()
            || parsed.rotation().is_some()
            || parsed.mirror().is_some()
            || parsed.clean_aperture().is_some()
            || parsed
                .pixel_aspect_ratio()
                .is_some_and(|ratio| ratio.h_spacing != ratio.v_spacing)
        {
            return Err(at!(Error::InvalidParameters(
                "a wrapped gain map must be a single AVIF image without alpha, transforms or a nested gain map".into()
            )));
        }
        let dimensions = parsed.spatial_extents().map(|e| (e.width, e.height));
        let payload = parsed
            .primary_data()
            .map_err(|e| e.map_error(Error::Parse))?;
        let info = inspect(&payload)?;
        if dimensions
            .is_some_and(|dims| dims != (info.max_frame_width.get(), info.max_frame_height.get()))
        {
            return Err(at!(Error::InvalidParameters(
                "gain-map AVIF dimensions disagree with its AV1 payload".into()
            )));
        }
        if !info.monochrome
            && info.matrix_coefficients == 2
            && let Some(zenavif_parse::ColorInformation::Nclx {
                matrix_coefficients,
                ..
            }) = parsed.nclx_color_info()
            && !matches!(
                u8::try_from(*matrix_coefficients),
                Ok(2 | crate::cicp_resolve::AVIF_DEFAULT_MC)
            )
        {
            return Err(at!(Error::InvalidParameters(
                "wrapped gain-map matrix must be representable in the carried AV1 payload".into()
            )));
        }
        (own_payload(payload)?, info)
    } else {
        let info = inspect(&data)?;
        (data, info)
    };

    let (w, h) = (info.max_frame_width.get(), info.max_frame_height.get());
    check_geometry(limits, w, h, 6)?;
    Ok((av1, info))
}

fn own_payload(payload: Cow<'_, [u8]>) -> Result<Vec<u8>> {
    match payload {
        Cow::Owned(bytes) => Ok(bytes),
        Cow::Borrowed(bytes) => {
            let mut av1 = Vec::new();
            av1.try_reserve_exact(bytes.len())
                .map_err(|_| at!(Error::OutOfMemory))?;
            av1.extend_from_slice(bytes);
            Ok(av1)
        }
    }
}

fn validate_frame(
    av1: &[u8],
    info: &AV1Metadata,
    limits: &ResourceLimits,
    stop: &dyn enough::Stop,
) -> Result<()> {
    let (w, h) = (info.max_frame_width.get(), info.max_frame_height.get());
    check_geometry(limits, w, h, 6)?;
    if let Some(estimate) = crate::heuristics::estimate_decode(w, h, 6) {
        limits
            .check_memory(estimate.peak_memory_bytes)
            .map_err(|e| at!(Error::ResourceLimit(e.to_string())))?;
    }
    // Sequence headers alone do not prove that there is a complete, decodable
    // image. Validate the frame without changing any of the carried AV1 bytes.
    let config = crate::DecoderConfig::new()
        .frame_size_limit((u64::from(w) * u64::from(h)).min(u64::from(u32::MAX)) as u32);
    let frame = crate::decode_av1::decode_av1_obu_yuv_with(
        av1,
        crate::DecodeBackend::Rav1dSafe,
        &config,
        stop,
    )?;
    if (frame.width, frame.height, frame.bit_depth, frame.monochrome)
        != (
            w as usize,
            h as usize,
            i32::from(info.bit_depth),
            info.monochrome,
        )
    {
        return Err(at!(Error::InvalidParameters(
            "gain-map frame disagrees with its AV1 sequence header".into()
        )));
    }
    Ok(())
}

#[cfg(feature = "encode-ravif")]
fn encode_pixels(
    map: &DecodedGainMap,
    config: &EncoderConfig,
    limits: &ResourceLimits,
    pulse: Option<&SharedPulse>,
) -> Result<Vec<u8>> {
    use ravif::{
        BitDepth, ColorPrimaries, MatrixCoefficients, PixelRange, TransferCharacteristics,
    };

    let view = map.pixels.as_view();
    let (w, h) = (view.width(), view.height());
    let layout = view.format().layout();
    check_geometry(limits, w, h, layout.bytes_per_pixel() as u64)?;
    check_input_size(limits, view.bands().map(|band| band.as_bytes().len()).sum())?;

    let depth = map.metadata.bit_depth.min(12);
    let ravif_depth = match depth {
        8 => BitDepth::Eight,
        10 => BitDepth::Ten,
        _ => BitDepth::Twelve,
    };
    let threads = super::threads::policy_to_threads(limits.threading());
    let aux_config = EncoderConfig::new()
        .speed(config.speed)
        .threads(if threads == 0 {
            config.threads
        } else {
            Some(threads as usize)
        });
    let (pin, _) = super::threads::fit_encode_threads_to_memory(
        limits,
        &aux_config,
        w,
        h,
        layout.bytes_per_pixel() as u8,
    )?;
    let stop = match pulse {
        Some(pulse) => almost_enough::StopToken::new(pulse.clone()),
        None => almost_enough::StopToken::new(enough::Unstoppable),
    };
    let encoder = ravif::Encoder::new()
        .with_quality(90.0)
        .with_speed(aux_config.speed_effective())
        .with_num_threads(pin.or(aux_config.threads))
        .with_bit_depth(ravif_depth)
        .with_chroma_subsampling(ravif::ChromaSubsampling::Yuv444)
        .with_color_primaries(ColorPrimaries::Unspecified)
        .with_transfer_characteristics(TransferCharacteristics::Unspecified)
        .with_stop(stop);

    let sample = layout.sample();
    let (bits, shift) = match layout.packing() {
        zenpixels::BitPacking::Full => (sample.bits(), 0),
        zenpixels::BitPacking::Lsb { bits } => (bits.get(), 0),
        zenpixels::BitPacking::Msb { bits } => (bits.get(), sample.bits() - bits.get()),
        zenpixels::BitPacking::Shifted { bits, shift } => (bits.get(), shift.get()),
        _ => {
            return Err(at!(Error::InvalidParameters(
                "gain-map samples must be integer codes".into()
            )));
        }
    };
    let encoding = SampleEncoding::new(sample, bits, shift)
        .map_err(|e| at!(Error::InvalidParameters(e.to_string())))?;
    let (w, h) = (w as usize, h as usize);
    let encoded = if map.channels() == 1 {
        let codes = (0..view.height()).flat_map(|y| {
            view.row(y)
                .chunks_exact(layout.sample().byte_size())
                .map(move |bytes| map_code(bytes, encoding, depth))
        });
        encoder.encode_gray_codes(w, h, codes)
    } else {
        // AV1 identity stores the RGB axes as G, B, R. The map is an
        // untagged control signal, so no transfer function or matrix is applied.
        let planes = (0..view.height()).flat_map(|y| {
            let word = layout.sample().byte_size();
            view.row(y).chunks_exact(3 * word).map(move |rgb| {
                let r = map_code(&rgb[..word], encoding, depth);
                let g = map_code(&rgb[word..2 * word], encoding, depth);
                let b = map_code(&rgb[2 * word..], encoding, depth);
                [g, b, r]
            })
        });
        let mc = MatrixCoefficients::Identity;
        let range = PixelRange::Full;
        match depth {
            8 => encoder.encode_raw_planes_8_bit(
                w,
                h,
                planes.map(|p| p.map(|c| c as u8)),
                None::<[u8; 0]>,
                range,
                mc,
            ),
            10 => encoder.encode_raw_planes_10_bit(w, h, planes, None::<[u16; 0]>, range, mc),
            _ => encoder.encode_raw_planes_12_bit(w, h, planes, None::<[u16; 0]>, range, mc),
        }
    }
    .map_err_at(crate::encoder::error_from_ravif)
    .at_crate(crate::at_crate_info())?;
    let parsed =
        AvifParser::from_bytes(&encoded.avif_file).map_err(|e| e.map_error(Error::Parse))?;
    own_payload(
        parsed
            .primary_data()
            .map_err(|e| e.map_error(Error::Parse))?,
    )
}

#[cfg(not(feature = "encode-ravif"))]
fn encode_pixels(
    _map: &DecodedGainMap,
    _config: &EncoderConfig,
    _limits: &ResourceLimits,
    _pulse: Option<&SharedPulse>,
) -> Result<Vec<u8>> {
    Err(at!(Error::Unsupported(
        "gain-map pixel encoding requires the `encode-ravif` cargo feature",
    )))
}

#[cfg(feature = "encode-ravif")]
fn map_code(bytes: &[u8], encoding: SampleEncoding, depth: u8) -> u16 {
    let word = if encoding.storage() == SampleType::U8 {
        u32::from(bytes[0])
    } else {
        u32::from(u16::from_ne_bytes([bytes[0], bytes[1]]))
    };
    let input_max = (1 << encoding.code_bits()) - 1;
    let output_max = (1 << depth) - 1;
    let code = (word >> encoding.bit_shift()) & input_max;
    ((code * output_max + input_max / 2) / input_max) as u16
}
