//! SVT sync-sample animation using the same pixel coding as still images.
use super::*;
use crate::encoder::AnimationInput;
use rgb::{RGB8, RGB16, RGBA8, RGBA16};
use zenavif_serialize::{
    Av1CBox,
    animated::{AnimFrame, AnimatedImage},
};

pub(crate) fn encode_animation_rgb8_with_pulse<F: AnimationInput<RGB8>>(
    frames: &[F],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<crate::EncodedAnimation> {
    encode_frames(
        frames,
        timescale,
        config,
        stop,
        call_stop,
        |f| (f.pixels().width(), f.pixels().height(), f.duration_ticks()),
        false,
        |f, mode, token| encode_rgb8_frame(f.pixels(), config, token, pulse, mode),
    )
}

pub(crate) fn encode_animation_rgba8_with_pulse<F: AnimationInput<RGBA8>>(
    frames: &[F],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<crate::EncodedAnimation> {
    encode_frames(
        frames,
        timescale,
        config,
        stop,
        call_stop,
        |f| (f.pixels().width(), f.pixels().height(), f.duration_ticks()),
        false,
        |f, mode, token| encode_rgba8_frame(f.pixels(), config, token, pulse, mode),
    )
}

pub(crate) fn encode_animation_rgb16_with_pulse<F: AnimationInput<RGB16>>(
    frames: &[F],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<crate::EncodedAnimation> {
    encode_frames(
        frames,
        timescale,
        config,
        stop,
        call_stop,
        |f| (f.pixels().width(), f.pixels().height(), f.duration_ticks()),
        true,
        |f, mode, token| encode_rgb16_frame(f.pixels(), config, token, pulse, mode),
    )
}

pub(crate) fn encode_animation_rgba16_with_pulse<F: AnimationInput<RGBA16>>(
    frames: &[F],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    pulse: Option<&zencodec::SharedPulse>,
) -> Result<crate::EncodedAnimation> {
    encode_frames(
        frames,
        timescale,
        config,
        stop,
        call_stop,
        |f| (f.pixels().width(), f.pixels().height(), f.duration_ticks()),
        true,
        |f, mode, token| encode_rgba16_frame(f.pixels(), config, token, pulse, mode),
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn borrowed_finish_stop_reaches_an_inflight_svt_frame() {
    use std::time::{Duration, Instant};

    let call = almost_enough::StopSource::new();
    let config = EncoderConfig::new().backend(crate::Av1Backend::Zenav1Svt);
    let result = encode_frames(
        &[()],
        1000,
        &config,
        almost_enough::StopToken::new(almost_enough::Unstoppable),
        Some(&call),
        |_| (32, 32, 10),
        false,
        |_, _, token| {
            token.check().unwrap();
            call.cancel();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Err(reason) = token.check() {
                    return Err(at!(Error::from(reason)));
                }
                assert!(
                    Instant::now() < deadline,
                    "SVT frame missed the finish stop"
                );
                std::thread::yield_now();
            }
        },
    );
    assert!(matches!(result, Err(err) if matches!(
        err.error(), Error::Cancelled(enough::StopReason::Cancelled)
    )));
}

/// Animation-only refusals, shared by the encoder, automatic backend
/// resolution and the zencodec receipt so admission never disagrees with
/// execution.
pub(crate) fn svt_animation_gate(config: &EncoderConfig) -> core::result::Result<(), &'static str> {
    if config.gain_map.is_some() {
        return Err("gain maps are supported for still images only");
    }
    if config.bit_depth == crate::EncodeBitDepth::Twelve {
        return Err("12-bit Profile 2 animation is not supported on Zenav1Svt (stills only)");
    }
    crate::backend_router::reject_foreign_zenravif_controls(config)?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal frame driver: owned and borrowed stops are separate contracts"
)]
fn encode_frames<F>(
    frames: &[F],
    timescale: u32,
    config: &EncoderConfig,
    stop: almost_enough::StopToken,
    call_stop: Option<&dyn almost_enough::Stop>,
    layout: impl Fn(&F) -> (usize, usize, u32),
    input_is_16bit: bool,
    encode: impl Fn(&F, FrameMode, almost_enough::StopToken) -> Result<CodedSvtFrame>,
) -> Result<crate::EncodedAnimation> {
    let check_all = || -> Result<()> {
        stop.check().map_err(|e| at!(Error::from(e)))?;
        call_stop.check().map_err(|e| at!(Error::from(e)))
    };
    check_all()?;
    reject_unsupported_config(config, input_is_16bit)?;
    svt_animation_gate(config).map_err(|reason| at!(Error::Unsupported(reason)))?;
    let first = frames
        .first()
        .ok_or_else(|| at!(Error::Encode("animation needs at least one frame".into())))?;
    let (width, height, _) = layout(first);
    if width == 0 || height == 0 || width > u16::MAX as usize || height > u16::MAX as usize {
        return Err(at!(Error::Encode(
            "animation dimensions must be in 1..=65535".into()
        )));
    }
    if frames.len() > u32::MAX as usize {
        return Err(at!(Error::Encode(
            "animation frame count exceeds u32".into()
        )));
    }
    let mut shortest = u32::MAX;
    let mut total_duration_ticks = 0u64;
    for frame in frames {
        check_all()?;
        let (w, h, duration) = layout(frame);
        if (w, h) != (width, height) || duration == 0 {
            return Err(at!(Error::Encode(
                "animation frames need equal dimensions and positive durations".into()
            )));
        }
        shortest = shortest.min(duration);
        total_duration_ticks = total_duration_ticks
            .checked_add(u64::from(duration))
            .ok_or_else(|| at!(Error::Encode("animation duration overflow".into())))?;
    }
    let framerate = f64::from(timescale) / f64::from(shortest);
    let mode = FrameMode::Sequence { framerate };
    let mut coded = Vec::new();
    coded
        .try_reserve_exact(frames.len())
        .map_err(|_| at!(Error::OutOfMemory))?;
    // Relay the borrowed finish token into SVT's owned per-frame token.
    // Keep polling both directly at phase boundaries, including on Wasm.
    crate::cancel::with_relayed_stop(&call_stop, |relay| -> Result<()> {
        let token = match relay {
            Some(relay) => {
                almost_enough::StopToken::new(almost_enough::OrStop::new(stop.clone(), relay))
            }
            None => stop.clone(),
        };
        for frame in frames {
            check_all()?;
            coded.push(encode(frame, mode, token.clone())?);
        }
        Ok(())
    })?;
    check_all()?;
    let first = &coded[0];
    let color_seq = sequence_header(&first.color)?;
    let alpha_seq = first.alpha.as_deref().map(sequence_header).transpose()?;
    let is_444 = !first.monochrome && config.chroma_subsampling == EncodeChromaSubsampling::Yuv444;
    let mut av1_config = Av1CBox::default();
    av1_config.seq_profile = u8::from(is_444);
    av1_config.high_bitdepth = first.bit_depth > 8;
    av1_config.monochrome = first.monochrome;
    av1_config.chroma_subsampling_x = !is_444;
    av1_config.chroma_subsampling_y = !is_444;
    av1_config.seq_level_idx_0 =
        svtav1::pipeline::compute_seq_level_idx(first.width, first.height, framerate);
    let mut mux = AnimatedImage::new();
    mux.set_timescale(timescale)
        .set_color_config(av1_config)
        .set_color_description(
            u16::from(first.color_primaries),
            u16::from(first.transfer_characteristics),
            u16::from(if first.monochrome {
                CICP_UNSPECIFIED
            } else {
                super::coded_matrix_coefficients(config)
            }),
            super::svt_full_range(config),
        );
    mux.set_premultiplied_alpha(
        alpha_seq.is_some() && config.alpha_color_mode == crate::EncodeAlphaMode::Premultiplied,
    );
    if alpha_seq.is_some() {
        let mut alpha_config = Av1CBox::default();
        alpha_config.high_bitdepth = first.bit_depth > 8;
        alpha_config.monochrome = true;
        alpha_config.seq_level_idx_0 = av1_config.seq_level_idx_0;
        mux.set_alpha_config(alpha_config);
    }
    if let Some(icc) = &config.icc_profile {
        mux.set_icc_profile(icc.clone());
    }
    if let Some(exif) = &config.exif {
        mux.set_exif(exif.clone());
    }
    if let Some(xmp) = &config.xmp {
        mux.set_xmp(xmp.clone());
    }
    if let Some(angle) = config.rotation {
        mux.set_rotation(angle);
    }
    if let Some(axis) = config.mirror {
        mux.set_mirror(axis);
    }
    if config.square_pixels {
        mux.set_pixel_aspect_ratio(1, 1);
    }
    if let Some((cll, fall)) = config.content_light_level {
        mux.set_clli(zenavif_serialize::ClliBox::new(cll, fall));
    }
    if let Some(md) = config.mastering_display {
        mux.set_mdcv(zenavif_serialize::MdcvBox::new(
            md.primaries,
            md.white_point,
            md.max_luminance,
            md.min_luminance,
        ));
    }
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(frames.len())
        .map_err(|_| at!(Error::OutOfMemory))?;
    for (pixels, source) in coded.iter().zip(frames) {
        check_all()?;
        let sample =
            AnimFrame::new(without_delimiter(&pixels.color), layout(source).2).with_sync(true);
        samples.push(if let Some(alpha) = &pixels.alpha {
            sample.with_alpha(without_delimiter(alpha))
        } else {
            sample
        });
    }
    check_all()?;
    let avif_file = mux
        .try_serialize(first.width, first.height, &samples, color_seq, alpha_seq)
        .map_err(|e| crate::encoder::map_encode_error(e, "AVIF animation serialization failed"))?;
    check_all()?;
    Ok(crate::EncodedAnimation {
        avif_file,
        frame_count: frames.len(),
        total_duration_ticks,
        timescale,
        total_duration_ms: u64::try_from(
            u128::from(total_duration_ticks) * 1000 / u128::from(timescale),
        )
        .map_err(|_| {
            at!(Error::Encode(
                "animation millisecond duration overflow".into()
            ))
        })?,
    })
}

fn without_delimiter(data: &[u8]) -> &[u8] {
    data.strip_prefix(&[0x12, 0x00]).unwrap_or(data)
}

/// Borrow the complete sequence-header OBU, including its size prefix, for av1C.
fn sequence_header(data: &[u8]) -> Result<&[u8]> {
    let mut pos = 0;
    while let Some(&header) = data.get(pos) {
        let start = pos;
        pos += 1 + usize::from(header & 4 != 0);
        if header & 2 == 0 {
            break;
        }
        let mut size = 0u64;
        let mut complete = false;
        for shift in (0..56).step_by(7) {
            let Some(&byte) = data.get(pos) else {
                break;
            };
            pos += 1;
            let Some(part) = u64::from(byte & 127).checked_shl(shift) else {
                break;
            };
            size |= part;
            if byte & 128 == 0 {
                complete = true;
                break;
            }
        }
        let Some(end) = usize::try_from(size)
            .ok()
            .and_then(|size| pos.checked_add(size))
            .filter(|&end| complete && end <= data.len())
        else {
            break;
        };
        if (header >> 3) & 15 == 1 {
            return Ok(&data[start..end]);
        }
        pos = end;
    }
    Err(at!(Error::Encode(
        "SVT did not emit a valid sequence header".into()
    )))
}
