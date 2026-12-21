//! [`AvifAnimationFrameEncoder`] and its `BufferedFrame` buffer: frame push
//! and validation, the memory-budget thread fit at finish time, and the
//! dispatch to the native `encode_animation_*` entry points.

use enough::Stop;
use rgb::{Rgb, Rgba};
use whereat::{At, at};
use zencodec::encode::EncodeOutput;
use zencodec::{CodecError, ImageFormat, ResourceLimits};
use zenpixels::PixelView;

use super::threads::fit_encode_threads_to_memory;
use crate::error::Error;

/// Buffered frame for animation encoding.
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
pub(super) enum BufferedFrame {
    Rgb8 {
        pixels: imgref::ImgVec<Rgb<u8>>,
        duration_ticks: u32,
    },
    Rgba8 {
        pixels: imgref::ImgVec<Rgba<u8>>,
        duration_ticks: u32,
    },
    Rgb16 {
        pixels: imgref::ImgVec<Rgb<u16>>,
        duration_ticks: u32,
    },
    Rgba16 {
        pixels: imgref::ImgVec<Rgba<u16>>,
        duration_ticks: u32,
    },
}

impl BufferedFrame {
    fn duration(&self) -> u32 {
        match self {
            Self::Rgb8 { duration_ticks, .. }
            | Self::Rgba8 { duration_ticks, .. }
            | Self::Rgb16 { duration_ticks, .. }
            | Self::Rgba16 { duration_ticks, .. } => *duration_ticks,
        }
    }
    fn duration_mut(&mut self) -> &mut u32 {
        match self {
            Self::Rgb8 { duration_ticks, .. }
            | Self::Rgba8 { duration_ticks, .. }
            | Self::Rgb16 { duration_ticks, .. }
            | Self::Rgba16 { duration_ticks, .. } => duration_ticks,
        }
    }
}

/// Full-frame animation encoder for AVIF.
///
/// Buffers frames and encodes them all on [`finish()`](zencodec::encode::AnimationFrameEncoder::finish).
/// All frames must have the same dimensions and pixel format.
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
pub struct AvifAnimationFrameEncoder {
    pub(super) controls: super::operating_point::EncodeControls,
    pub(super) config: crate::EncoderConfig,
    /// The job's control, polled for cancellation with each call's pulse.
    pub(super) pulse: Option<zencodec::SharedPulse>,
    pub(super) frames: Vec<BufferedFrame>,
    pub(super) pixel_format: Option<zenpixels::SampleLayout>,
    pub(super) canvas_width: Option<u32>,
    pub(super) canvas_height: Option<u32>,
    pub(super) limits: ResourceLimits,
    /// Number of frames pushed so far, for max_frames enforcement.
    pub(super) frame_count: u32,
    pub(super) loop_count: Option<u32>,
    pub(super) timescale: u32,
    pub(super) timing: Option<zencodec::animation::TimingQuantizer>,
    pub(super) retained_bytes: u64,
    pub(super) descriptor: Option<zenpixels::PixelFormat>,
    /// Frame count declared by `begin`, enforced on push and finish.
    pub(super) declared_frames: Option<u32>,
    /// Whether `begin` has been accepted (a second call is an error).
    pub(super) begun: bool,
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl AvifAnimationFrameEncoder {
    /// Account for tightly packed storage of same-sized frames with one layout.
    fn check_buffered_frames(
        &self,
        width: u32,
        height: u32,
        layout: zenpixels::SampleLayout,
        count: u32,
    ) -> Result<u64, At<Error>> {
        let pixels = (u64::from(width) * u64::from(height))
            .checked_mul(u64::from(count))
            .ok_or_else(|| {
                at!(Error::ResourceLimit(
                    "animation pixel count overflow".into()
                ))
            })?;
        let bytes = pixels
            .checked_mul(layout.bytes_per_pixel() as u64)
            .ok_or_else(|| at!(Error::ResourceLimit("animation size overflow".into())))?;
        self.limits
            .check_memory(bytes)
            .map_err(|e| at!(Error::ResourceLimit(e.to_string())))?;
        self.limits
            .check_total_pixels(pixels)
            .map_err(|e| at!(Error::ResourceLimit(e.to_string())))?;
        Ok(bytes)
    }

    /// Append a frame with an exact positive tick duration.
    ///
    /// `timescale` is ticks per second. Mixed clocks are rescaled exactly to
    /// their least common multiple. An unrepresentable u32 clock or sample
    /// duration returns an error before appending the frame. The trait's
    /// `push_frame` method continues to accept milliseconds.
    pub fn push_frame_ticks(
        &mut self,
        pixels: PixelView<'_>,
        duration_ticks: u32,
        timescale: u32,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), At<CodecError>> {
        self.push_frame_ticks_inner(
            pixels,
            duration_ticks,
            timescale,
            pulse.map(|p| p as &dyn Stop),
        )
        .map_err(zencodec::CodecError::of)
    }

    fn push_frame_ticks_inner(
        &mut self,
        pixels: PixelView<'_>,
        duration_ticks: u32,
        timescale: u32,
        stop: Option<&dyn Stop>,
    ) -> Result<(), At<Error>> {
        if let Some(s) = stop {
            s.check().map_err(|e| at!(Error::from(e)))?;
        }
        if let Some(s) = &self.pulse {
            s.check().map_err(|e| at!(Error::from(e)))?;
        }
        let (clock, incoming, factor) = self.timing_parameters(duration_ticks, timescale)?;
        if let Some(max_ms) = self.limits.max_animation_ms {
            let total = self
                .frames
                .iter()
                .map(|f| u128::from(f.duration()) * u128::from(factor))
                .sum::<u128>()
                + u128::from(incoming);
            if total * 1000 > u128::from(max_ms) * u128::from(clock) {
                return Err(at!(Error::ResourceLimit(
                    "animation duration limit exceeded".into()
                )));
            }
        }
        let previous_len = self.frames.len();
        self.push_frame_inner(pixels, incoming, stop)?;
        if factor != 1 {
            for frame in &mut self.frames[..previous_len] {
                *frame.duration_mut() *= factor;
            }
        }
        self.timescale = clock;
        Ok(())
    }

    fn timing_parameters(
        &self,
        duration_ticks: u32,
        timescale: u32,
    ) -> Result<(u32, u32, u32), At<Error>> {
        if timescale == 0 || duration_ticks == 0 {
            return Err(at!(Error::InvalidState(
                "animation timing must be positive".into()
            )));
        }
        let clock = if self.frames.is_empty() {
            timescale
        } else {
            let (mut a, mut b) = (self.timescale, timescale);
            while b != 0 {
                (a, b) = (b, a % b);
            }
            self.timescale.checked_mul(timescale / a).ok_or_else(|| {
                at!(Error::InvalidState(
                    "animation timescale exceeds u32".into()
                ))
            })?
        };
        let incoming = duration_ticks
            .checked_mul(clock / timescale)
            .ok_or_else(|| {
                at!(Error::InvalidState(
                    "animation sample duration exceeds u32".into()
                ))
            })?;
        let factor = if self.frames.is_empty() {
            1
        } else {
            clock / self.timescale
        };
        if factor != 1 {
            for frame in &self.frames {
                frame.duration().checked_mul(factor).ok_or_else(|| {
                    at!(Error::InvalidState(
                        "animation sample duration exceeds u32".into()
                    ))
                })?;
            }
        }
        Ok((clock, incoming, factor))
    }

    /// An owned cancellation view for the native encoder threads; the shared
    /// pulse itself stays with this encoder.
    fn stop_token(&self) -> almost_enough::StopToken {
        match &self.pulse {
            Some(p) => almost_enough::StopToken::new(p.clone()),
            None => almost_enough::StopToken::new(enough::Unstoppable),
        }
    }
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl zencodec::encode::AnimationFrameEncoder for AvifAnimationFrameEncoder {
    type Error = At<CodecError>;

    fn reject(op: zencodec::UnsupportedOperation) -> At<CodecError> {
        // Bare native error exiting the trait boundary: `.into()` routes through
        // `From<Error> for At<CodecError>`, locating + enveloping in one step.
        Error::UnsupportedOperation(op).into()
    }

    fn begin(
        &mut self,
        width: u32,
        height: u32,
        descriptor: zenpixels::PixelFormat,
        frame_count: Option<u32>,
    ) -> Result<zencodec::encode::AnimationOutputTiming, At<CodecError>> {
        self.begin_inner(width, height, descriptor, frame_count)
            .map_err(zencodec::CodecError::of)?;
        Ok(zencodec::encode::AnimationOutputTiming::AT_FINISH)
    }

    fn push_frame(
        &mut self,
        pixels: PixelView<'_>,
        duration: zencodec::animation::FrameDuration,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<zencodec::animation::FrameDuration, At<CodecError>> {
        if self.timing.is_none()
            && u32::try_from(duration.numerator())
                .ok()
                .is_some_and(|ticks| {
                    self.timing_parameters(ticks, duration.denominator())
                        .is_ok()
                })
        {
            self.push_frame_exact(pixels, duration, pulse)?;
            return Ok(duration);
        }
        let mut timing = match &self.timing {
            Some(timing) => timing.clone(),
            None => zencodec::animation::TimingQuantizer::new(
                if self.frames.is_empty() {
                    1000
                } else {
                    self.timescale
                },
                u64::from(u32::MAX),
            )
            .map_err(|_| Self::reject(zencodec::UnsupportedOperation::AnimationTiming))?,
        };
        let encoded = timing
            .quantize(duration)
            .map_err(|_| Self::reject(zencodec::UnsupportedOperation::AnimationTiming))?;
        self.push_frame_exact(pixels, encoded, pulse)?;
        self.timing = Some(timing);
        Ok(encoded)
    }

    fn push_frame_exact(
        &mut self,
        pixels: PixelView<'_>,
        duration: zencodec::animation::FrameDuration,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), At<CodecError>> {
        let ticks = u32::try_from(duration.numerator())
            .map_err(|_| Self::reject(zencodec::UnsupportedOperation::AnimationTiming))?;
        self.timing_parameters(ticks, duration.denominator())
            .map_err(|_| Self::reject(zencodec::UnsupportedOperation::AnimationTiming))?;
        self.push_frame_ticks(pixels, ticks, duration.denominator(), pulse)
    }

    fn finish(self, pulse: Option<&dyn zencodec::Pulse>) -> Result<EncodeOutput, At<CodecError>> {
        self.finish_inner(pulse.map(|p| p as &dyn Stop))
            .map_err(zencodec::CodecError::of)
    }
}

/// Whether a frame of this size and format is one the animation encoder
/// accepts at all (dimensions and the four supported straight-alpha,
/// full-range layouts).
#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
fn frame_format_supported(w: u32, h: u32, desc: &zenpixels::PixelFormat) -> bool {
    w != 0
        && h != 0
        && desc.range().unwrap_or(zenpixels::SignalRange::Full) == zenpixels::SignalRange::Full
        && !matches!(desc.color().alpha(), zenpixels::AlphaMode::Premultiplied)
        && matches!(
            desc.layout(),
            zenpixels::SampleLayout::RGB8
                | zenpixels::SampleLayout::RGBA8
                | zenpixels::SampleLayout::RGB16
                | zenpixels::SampleLayout::RGBA16
        )
}

#[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
impl AvifAnimationFrameEncoder {
    /// Validate the whole declaration before changing anything, so a refused
    /// `begin` leaves the encoder as it was.
    fn begin_inner(
        &mut self,
        width: u32,
        height: u32,
        descriptor: zenpixels::PixelFormat,
        frame_count: Option<u32>,
    ) -> Result<(), At<Error>> {
        if let Some(s) = &self.pulse {
            s.check().map_err(|e| at!(Error::from(e)))?;
        }
        if self.begun {
            return Err(at!(Error::InvalidState(
                "begin was already called for this animation".into()
            )));
        }
        if !self.frames.is_empty() {
            return Err(at!(Error::InvalidState(
                "begin must precede the first frame".into()
            )));
        }
        if frame_count == Some(0) {
            return Err(at!(Error::InvalidParameters(
                "an AVIF animation needs at least one frame".into()
            )));
        }
        if !frame_format_supported(width, height, &descriptor) {
            return Err(at!(Error::UnsupportedOperation(
                zencodec::UnsupportedOperation::PixelFormat
            )));
        }
        if self.canvas_width.is_some_and(|v| v != width)
            || self.canvas_height.is_some_and(|v| v != height)
        {
            return Err(at!(Error::InvalidParameters(
                "declared canvas differs from the job's canvas size".into()
            )));
        }
        self.limits
            .check_dimensions(width, height)
            .map_err(|e| at!(Error::ResourceLimit(e.to_string())))?;
        if let Some(n) = frame_count {
            self.limits
                .check_frames(n)
                .map_err(|e| at!(Error::ResourceLimit(e.to_string())))?;
            self.check_buffered_frames(width, height, descriptor.layout(), n)?;
        }
        self.canvas_width = Some(width);
        self.canvas_height = Some(height);
        self.pixel_format = Some(descriptor.layout());
        self.descriptor = Some(descriptor);
        self.declared_frames = frame_count;
        self.begun = true;
        Ok(())
    }

    fn push_frame_inner(
        &mut self,
        pixels: PixelView<'_>,
        duration_ticks: u32,
        stop: Option<&dyn Stop>,
    ) -> Result<(), At<Error>> {
        if let Some(s) = stop {
            s.check().map_err(|e| at!(Error::from(e)))?;
        }
        if let Some(s) = &self.pulse {
            s.check().map_err(|e| at!(Error::from(e)))?;
        }
        let (w, h) = (pixels.width(), pixels.height());
        let desc = pixels.format();
        let fmt = desc.layout();
        if !frame_format_supported(w, h, desc) {
            return Err(at!(Error::UnsupportedOperation(
                zencodec::UnsupportedOperation::PixelFormat
            )));
        }
        if self.canvas_width.is_some_and(|v| v != w) || self.canvas_height.is_some_and(|v| v != h) {
            return Err(at!(Error::InvalidState(
                "frame dimensions do not match the canvas".into()
            )));
        }
        if self.descriptor.as_ref().is_some_and(|d| d != desc) {
            return Err(at!(Error::InvalidState(
                "animation frames must share precision and color interpretation".into()
            )));
        }
        let count = self
            .frame_count
            .checked_add(1)
            .ok_or_else(|| at!(Error::ResourceLimit("frame count overflow".into())))?;
        if self.declared_frames.is_some_and(|n| count > n) {
            return Err(at!(Error::InvalidState(
                "more frames than begin declared".into()
            )));
        }
        self.limits
            .check_dimensions(w, h)
            .map_err(|e| at!(Error::ResourceLimit(e.to_string())))?;
        self.limits
            .check_frames(count)
            .map_err(|e| at!(Error::ResourceLimit(e.to_string())))?;
        let retained = self.check_buffered_frames(w, h, fmt, count)?;
        let mut config = self.config.clone();
        if self.frames.is_empty() {
            if let zenpixels::ColorSpace::Icc { profile, .. } = &desc.color()
                && config.icc_profile.is_none()
            {
                config.icc_profile = Some(profile.to_vec());
            }
            config.color_primaries = config
                .color_primaries
                .or(desc.primaries().and_then(|p| p.to_cicp()));
            config.transfer_characteristics = config
                .transfer_characteristics
                .or(desc.transfer().and_then(|t| t.to_cicp()));
            if config.icc_profile.is_none()
                && (config.color_primaries.is_none() || config.transfer_characteristics.is_none())
            {
                return Err(at!(Error::InvalidState(
                    "animation color interpretation must be explicit".into()
                )));
            }
        }
        let job = self.pulse.as_ref();
        let u16_at = |p: &[u8], i| u16::from_ne_bytes([p[i], p[i + 1]]);
        let (wu, hu) = (w as usize, h as usize);
        let frame = match fmt {
            zenpixels::SampleLayout::RGB8 => BufferedFrame::Rgb8 {
                pixels: imgref::ImgVec::new(
                    copy_animation_pixels(&pixels, 3, job, stop, |p| Rgb {
                        r: p[0],
                        g: p[1],
                        b: p[2],
                    })?,
                    wu,
                    hu,
                ),
                duration_ticks,
            },
            zenpixels::SampleLayout::RGBA8 => BufferedFrame::Rgba8 {
                pixels: imgref::ImgVec::new(
                    copy_animation_pixels(&pixels, 4, job, stop, |p| Rgba {
                        r: p[0],
                        g: p[1],
                        b: p[2],
                        a: p[3],
                    })?,
                    wu,
                    hu,
                ),
                duration_ticks,
            },
            zenpixels::SampleLayout::RGB16 => BufferedFrame::Rgb16 {
                pixels: imgref::ImgVec::new(
                    copy_animation_pixels(&pixels, 6, job, stop, |p| Rgb {
                        r: u16_at(p, 0),
                        g: u16_at(p, 2),
                        b: u16_at(p, 4),
                    })?,
                    wu,
                    hu,
                ),
                duration_ticks,
            },
            zenpixels::SampleLayout::RGBA16 => BufferedFrame::Rgba16 {
                pixels: imgref::ImgVec::new(
                    copy_animation_pixels(&pixels, 8, job, stop, |p| Rgba {
                        r: u16_at(p, 0),
                        g: u16_at(p, 2),
                        b: u16_at(p, 4),
                        a: u16_at(p, 6),
                    })?,
                    wu,
                    hu,
                ),
                duration_ticks,
            },
            _ => unreachable!(),
        };
        self.frames.try_reserve(1).map_err(|_| {
            at!(Error::ResourceLimit(
                "animation frame allocation failed".into()
            ))
        })?;
        self.frames.push(frame);
        self.canvas_width = Some(w);
        self.canvas_height = Some(h);
        self.frame_count = count;
        self.pixel_format = Some(fmt);
        self.descriptor = Some(desc.clone());
        self.retained_bytes = retained;
        self.config = config;
        Ok(())
    }

    fn finish_inner(mut self, stop: Option<&dyn Stop>) -> Result<EncodeOutput, At<Error>> {
        if let Some(s) = stop {
            s.check().map_err(|e| at!(Error::from(e)))?;
        }
        if let Some(ref s) = self.pulse {
            s.check().map_err(|e| at!(Error::from(e)))?;
        }

        if self.frames.is_empty() {
            return Err(at!(Error::InvalidState("no frames to encode".into())));
        }
        if self.declared_frames.is_some_and(|n| n != self.frame_count) {
            return Err(at!(Error::InvalidState(
                "frame count differs from the count begin declared".into()
            )));
        }

        // Memory-adaptive concurrency: canvas dimensions and pixel format are
        // known once frames exist, so fit the encoder thread count to the
        // memory budget here (the animation-job counterpart of the still
        // path's `checked_config`). The estimate covers the per-frame AV1
        // encoder working set — the dominant cost; the buffered input frames
        // were checked per push against the raw-size limit above. Errors when
        // even the single-threaded estimate does not fit the budget.
        let mut threads_note = None;
        if let (Some(w), Some(h), Some(fmt)) =
            (self.canvas_width, self.canvas_height, self.pixel_format)
        {
            if self.config.backend_is_automatic() {
                // Probe effort on a scratch clone before resolving the backend so
                // pre-resolution speed/preset mutations do not leak into `self.config`.
                let mut probe = self.config.clone();
                if let Some(effort) = self.controls.effort {
                    let _ = super::operating_point::apply_effort_to(
                        &mut probe,
                        effort,
                        Some(
                            u64::from(w)
                                .saturating_mul(u64::from(h))
                                .saturating_mul(u64::from(self.frame_count)),
                        ),
                    );
                }
                let shape = crate::backend_router::AnimationShape {
                    width: w,
                    height: h,
                    input_is_16bit: fmt.sample() == zenpixels::SampleType::U16,
                    input_has_alpha: fmt.order().has_alpha_slot(),
                };
                let backend =
                    crate::backend_router::resolve_animation_backend(&probe, Some(shape)).backend;
                self.config.backend = backend;
                self.config.backend_explicit = true;
            }
            self.controls.apply(
                &mut self.config,
                w,
                h,
                u64::from(w)
                    .saturating_mul(u64::from(h))
                    .saturating_mul(u64::from(self.frame_count)),
                fmt.order().has_alpha_slot(),
            )?;
            let bpp: u8 = match fmt {
                zenpixels::SampleLayout::RGB8 => 3,
                zenpixels::SampleLayout::RGBA8 => 4,
                zenpixels::SampleLayout::RGB16 => 6,
                // Rgba16 (push_frame_inner rejects everything else).
                _ => 8,
            };
            let mut working_limits = self.limits;
            if let Some(max) = working_limits.max_memory_bytes {
                working_limits.max_memory_bytes = Some(max.saturating_sub(self.retained_bytes));
            }
            let (pin, note) =
                fit_encode_threads_to_memory(&working_limits, &self.config, w, h, bpp)?;
            if let Some(n) = pin {
                self.config = self.config.clone().threads(Some(n));
            }
            threads_note = note;
        }

        let stop_token = self.stop_token();

        let mut avif_file = match self.frames[0] {
            BufferedFrame::Rgb8 { .. } => {
                let anim_frames: Vec<crate::TimedAnimationFrame<Rgb<u8>>> = self
                    .frames
                    .into_iter()
                    .map(|f| match f {
                        BufferedFrame::Rgb8 {
                            pixels,
                            duration_ticks,
                        } => crate::TimedAnimationFrame {
                            pixels,
                            duration_ticks,
                        },
                        _ => unreachable!(),
                    })
                    .collect();
                let result = crate::encoder::encode_animation_rgb8_timed_with_pulse(
                    &anim_frames,
                    self.timescale,
                    &self.config,
                    stop_token.clone(),
                    stop,
                    self.pulse.as_ref(),
                )?;
                result.avif_file
            }
            BufferedFrame::Rgba8 { .. } => {
                let anim_frames: Vec<crate::TimedAnimationFrame<Rgba<u8>>> = self
                    .frames
                    .into_iter()
                    .map(|f| match f {
                        BufferedFrame::Rgba8 {
                            pixels,
                            duration_ticks,
                        } => crate::TimedAnimationFrame {
                            pixels,
                            duration_ticks,
                        },
                        _ => unreachable!(),
                    })
                    .collect();
                let result = crate::encoder::encode_animation_rgba8_timed_with_pulse(
                    &anim_frames,
                    self.timescale,
                    &self.config,
                    stop_token.clone(),
                    stop,
                    self.pulse.as_ref(),
                )?;
                result.avif_file
            }
            BufferedFrame::Rgb16 { .. } => {
                let anim_frames: Vec<crate::TimedAnimationFrame<Rgb<u16>>> = self
                    .frames
                    .into_iter()
                    .map(|f| match f {
                        BufferedFrame::Rgb16 {
                            pixels,
                            duration_ticks,
                        } => crate::TimedAnimationFrame {
                            pixels,
                            duration_ticks,
                        },
                        _ => unreachable!(),
                    })
                    .collect();
                let result = crate::encoder::encode_animation_rgb16_timed_with_pulse(
                    &anim_frames,
                    self.timescale,
                    &self.config,
                    stop_token.clone(),
                    stop,
                    self.pulse.as_ref(),
                )?;
                result.avif_file
            }
            BufferedFrame::Rgba16 { .. } => {
                let anim_frames: Vec<crate::TimedAnimationFrame<Rgba<u16>>> = self
                    .frames
                    .into_iter()
                    .map(|f| match f {
                        BufferedFrame::Rgba16 {
                            pixels,
                            duration_ticks,
                        } => crate::TimedAnimationFrame {
                            pixels,
                            duration_ticks,
                        },
                        _ => unreachable!(),
                    })
                    .collect();
                let result = crate::encoder::encode_animation_rgba16_timed_with_pulse(
                    &anim_frames,
                    self.timescale,
                    &self.config,
                    stop_token.clone(),
                    stop,
                    self.pulse.as_ref(),
                )?;
                result.avif_file
            }
        };

        if let Some(count) = self.loop_count {
            super::animation_repetition::set_loop_count(&mut avif_file, count)?;
        }

        self.limits
            .check_output_size(avif_file.len() as u64)
            .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;

        let mut out = EncodeOutput::new(avif_file, ImageFormat::Avif);
        if let Some(note) = threads_note {
            // Reductions are never silent: readable via `extras::<String>()`.
            out = out.with_extras(note);
        }
        Ok(out)
    }
}

fn copy_animation_pixels<T>(
    pixels: &PixelView<'_>,
    bpp: usize,
    job: Option<&zencodec::SharedPulse>,
    call: Option<&dyn Stop>,
    convert: impl Fn(&[u8]) -> T,
) -> Result<Vec<T>, At<Error>> {
    let count = (pixels.width() as usize)
        .checked_mul(pixels.height() as usize)
        .ok_or_else(|| at!(Error::ResourceLimit("frame size overflow".into())))?;
    let mut output = Vec::new();
    output.try_reserve_exact(count).map_err(|_| {
        at!(Error::ResourceLimit(
            "animation pixel allocation failed".into()
        ))
    })?;
    for y in 0..pixels.height() {
        if let Some(stop) = job {
            stop.check().map_err(|e| at!(Error::from(e)))?;
        }
        if let Some(stop) = call {
            stop.check().map_err(|e| at!(Error::from(e)))?;
        }
        output.extend(pixels.row(y).chunks_exact(bpp).map(&convert));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::decode_config::AvifDecoderConfig;
    use crate::codec::encode_config::AvifEncoderConfig;
    use std::borrow::Cow;

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn avif_animation_frame_encoder_implements_trait() {
        fn _assert_trait<T: zencodec::encode::AnimationFrameEncoder + Send + 'static>() {}
        _assert_trait::<super::AvifAnimationFrameEncoder>();
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn zencodec_animation_encode_decode_roundtrip() {
        use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
        use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};

        let config = AvifEncoderConfig::new()
            .with_generic_quality(80.0)
            .with_generic_effort(0);
        let mut enc = config
            .job()
            .with_canvas_size(64, 64)
            .with_loop_count(Some(0))
            .animation_frame_encoder()
            .expect("animation_frame_encoder should succeed");

        // Push 3 solid-color RGB8 frames
        let colors: [Rgb<u8>; 3] = [
            Rgb { r: 255, g: 0, b: 0 },
            Rgb { r: 0, g: 255, b: 0 },
            Rgb { r: 0, g: 0, b: 255 },
        ];
        for color in &colors {
            let pixels: Vec<Rgb<u8>> = vec![*color; 64 * 64];
            let img = imgref::ImgVec::new(pixels, 64, 64);
            let ps = crate::pixel::from_native_imgref(img.as_ref());
            enc.push_frame(
                ps,
                zencodec::animation::FrameDuration::from_millis(100),
                None,
            )
            .unwrap();
        }

        let output = enc.finish(None).expect("animation finish should succeed");
        assert!(!output.is_empty(), "encoded animation should not be empty");

        // Decode via zencodec animation frame decoder
        let dec_config = AvifDecoderConfig::new();
        let mut decoder = dec_config
            .job()
            .animation_frame_decoder(Cow::Borrowed(output.data()), &[])
            .expect("should decode the animated AVIF");

        assert_eq!(decoder.frame_count(), Some(3));
        let mut count = 0u32;
        while let Ok(Some(_frame)) = decoder.render_next_frame(None) {
            count += 1;
        }
        assert_eq!(count, 3, "should decode exactly 3 frames");
    }

    /// The `begin` declaration is a contract (zencodec `AnimationFrameEncoder::begin`):
    /// a zero or mismatched frame count, a second `begin`, a canvas or format
    /// that differs from the frames, and a canvas the job already fixed
    /// differently are all refused; a refused `begin` changes nothing.
    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn begin_declaration_is_enforced() {
        use zencodec::encode::{AnimationFrameEncoder as _, EncodeJob as _, EncoderConfig as _};
        let new_enc = || {
            AvifEncoderConfig::new()
                .with_generic_quality(80.0)
                .with_generic_effort(0)
                .job()
                .with_loop_count(Some(0))
                .animation_frame_encoder()
                .expect("animation_frame_encoder")
        };
        let frame = vec![
            Rgb {
                r: 9u8,
                g: 99,
                b: 199
            };
            16 * 16
        ];
        let img = imgref::ImgVec::new(frame, 16, 16);
        let view = || crate::pixel::from_native_imgref(img.as_ref());
        let desc = view().format().clone();
        let ms = zencodec::animation::FrameDuration::from_millis(40);

        // Zero frames declared: refused, and the encoder is still usable.
        let mut enc = new_enc();
        assert!(enc.begin(16, 16, desc.clone(), Some(0)).is_err());
        assert!(enc.begin(0, 16, desc.clone(), Some(2)).is_err());
        enc.begin(16, 16, desc.clone(), Some(2))
            .expect("valid begin after refusals");
        // A second begin is an error.
        assert!(enc.begin(16, 16, desc.clone(), Some(2)).is_err());
        enc.push_frame(view(), ms, None).unwrap();
        enc.push_frame(view(), ms, None).unwrap();
        // A third frame exceeds the declaration.
        assert!(enc.push_frame(view(), ms, None).is_err());
        enc.finish(None).expect("declared count reached");

        // Finishing short of the declared count is an error.
        let mut enc = new_enc();
        enc.begin(16, 16, desc.clone(), Some(3)).unwrap();
        enc.push_frame(view(), ms, None).unwrap();
        assert!(enc.finish(None).is_err());

        // Frames must match the declared canvas.
        let mut enc = new_enc();
        enc.begin(32, 16, desc.clone(), None).unwrap();
        assert!(enc.push_frame(view(), ms, None).is_err());

        // begin after a frame is a sequencing error.
        let mut enc = new_enc();
        enc.push_frame(view(), ms, None).unwrap();
        assert!(enc.begin(16, 16, desc.clone(), None).is_err());

        // A canvas fixed by the job must agree with the declaration.
        let mut enc = AvifEncoderConfig::new()
            .job()
            .with_canvas_size(16, 16)
            .animation_frame_encoder()
            .unwrap();
        assert!(enc.begin(17, 16, desc.clone(), None).is_err());
        enc.begin(16, 16, desc, None).unwrap();
    }
}
