//! [`AvifAnimationFrameDecoder`] — lazy per-frame animation decode with
//! frame-count / duration limit enforcement, colour-context attach, format
//! negotiation and per-frame orientation bake.

use std::sync::Arc;

use whereat::{At, ResultAtExt as _, at};
use zencodec::animation::AnimationFrame;
use zencodec::{CodecError, ImageInfo, ResourceLimits};
use zenpixels::{PixelBuf, PixelFormat};

use super::color::attach_color_context_class_gated;
use super::negotiate::negotiate_format;
use crate::error::Error;

/// The shared codec trait has a narrower count than the native AVIF API.
/// Reject unsupported metadata rather than turn a finite animation into an
/// infinite one or report fewer playbacks. Native `AnimationDecoder` retains
/// the full count.
pub(super) fn codec_loop_count(count: u64) -> Result<u32, At<Error>> {
    u32::try_from(count).map_err(|_| at!(Error::Unsupported(
        "animation playback count exceeds the zencodec u32 API; use the native AnimationDecoder",
    )))
}

#[test]
fn codec_loop_count_preserves_finite_and_infinite() {
    for count in [0, 1, 2, u32::MAX] {
        assert_eq!(codec_loop_count(u64::from(count)).unwrap(), count);
    }
    for count in [u64::from(u32::MAX) + 1, u64::MAX - 1] {
        assert!(matches!(
            codec_loop_count(count).unwrap_err().error(),
            Error::Unsupported(_)
        ));
    }
}

// `animated_avif_animation_frame_decoder_roundtrip` names this through `super`.
#[cfg(test)]
use super::decode_config::AvifDecoderConfig;

/// Animation AVIF full-frame decoder.
///
/// Lazily decodes frames on demand and forwards per-call cancellation to the
/// native animation decoder.
pub struct AvifAnimationFrameDecoder {
    pub(super) anim_decoder: crate::AnimationDecoder,
    /// Number of frames decoded so far (including skipped ones).
    pub(super) frames_decoded: u32,
    /// Skip frames before this index. Frames are still decoded to maintain
    /// correct compositing state, but not yielded to the caller.
    pub(super) start_frame_index: u32,
    pub(super) info: Arc<ImageInfo>,
    pub(super) total_frames: u32,
    /// Animation loop count (0 = infinite, n = play n times).
    pub(super) loop_count: u32,
    pub(super) preferred: Vec<PixelFormat>,
    /// Holds the current frame's pixels so `render_next_frame` can return
    /// a borrowing `AnimationFrame<'_>`.
    pub(super) current_frame: Option<PixelBuf>,
    /// Resource limits for frame count and animation duration enforcement.
    pub(super) limits: ResourceLimits,
    /// Orientation to bake into every frame: the intrinsic `irot`/`imir`
    /// transform on the bake path (`OrientationHint::bakes()`), or `Identity`
    /// (no-op) on the preserve path (the default). Applied after format
    /// negotiation, before the frame is yielded.
    pub(super) bake_to: zencodec::Orientation,
    pub(super) crop: Option<super::animation_spatial::AnimationCrop>,
    pub(super) alloc_pref: crate::alloc_util::AllocPref,
    /// The job's persistent control, minting per-session / per-frame `SharedPulse`
    /// views while keeping a monotonic cumulative total across frames.
    pub(super) job_control: Option<crate::cancel::SessionControl>,
    pub(super) job_session_view: Option<zencodec::SharedPulse>,
    pub(super) failed: bool,
}

impl zencodec::decode::AnimationFrameDecoder for AvifAnimationFrameDecoder {
    type Error = At<CodecError>;

    fn wrap_sink_error(err: zencodec::decode::SinkError) -> Self::Error {
        // Bare native error -> envelope via the `From<Error> for At<CodecError>` bridge.
        Error::ResourceLimit(err.to_string()).into()
    }

    fn info(&self) -> &ImageInfo {
        &self.info
    }

    fn frame_count(&self) -> Option<u32> {
        Some(self.total_frames)
    }

    fn loop_count(&self) -> Option<u32> {
        Some(self.loop_count)
    }

    fn render_next_frame(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<AnimationFrame<'_>>, At<CodecError>> {
        if self.failed {
            return Err(CodecError::of(at!(Error::InvalidState(
                "animation decoder failed".into()
            ))));
        }
        // Borrowing output prevents setting state after the successful call.
        // Start poisoned and clear it only immediately before yielding/EOF.
        self.failed = true;
        self.render_next_frame_inner(pulse)
            .map_err(zencodec::CodecError::of)
    }

    fn render_next_frame_to_sink(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
        sink: &mut dyn zencodec::decode::DecodeRowSink,
    ) -> Result<Option<zencodec::decode::OutputInfo>, Self::Error> {
        zencodec::helpers::copy_frame_to_sink(self, pulse, sink)
    }
}

impl AvifAnimationFrameDecoder {
    /// Complete static HDR metadata from the animation color track, in native
    /// AVIF units. Includes AMVE and CCLV, which the shared codec ImageInfo
    /// currently cannot represent. Independent of the poster item's metadata.
    pub fn hdr_metadata(&self) -> crate::AnimationHdrMetadata {
        self.anim_decoder.info().hdr
    }

    /// Original track spatial metadata. Codec output applies the clean
    /// aperture; rotation/mirroring follow the selected orientation policy.
    pub fn spatial_metadata(&self) -> crate::AnimationSpatialMetadata {
        self.anim_decoder.info().spatial
    }

    /// Exact source timing without advancing playback. Shared zencodec frames
    /// retain the same rational duration; this method additionally exposes
    /// the native media ticks and presentation timestamp.
    /// The index addresses source frames, including any skipped frames.
    pub fn frame_timing(
        &self,
        index: usize,
    ) -> Result<crate::AnimationFrameTiming, At<CodecError>> {
        self.anim_decoder
            .frame_timing(index)
            .map_err(CodecError::of)
    }

    fn render_next_frame_inner(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<Option<AnimationFrame<'_>>, At<Error>> {
        use enough::Stop as _;
        use zencodec::how_far::ProgressExt as _;

        self.current_frame = None;
        loop {
            if let Some(ref jc) = self.job_control {
                jc.check_session_stops()
                    .map_err(|e| at!(Error::Cancelled(e)))?;
            }
            if let Some(p) = pulse {
                p.check().map_err(|e| at!(Error::Cancelled(e)))?;
            }
            if self.frames_decoded == self.total_frames {
                self.failed = false;
                self.anim_decoder.clear_pulse();
                return Ok(None);
            }
            let count = self
                .frames_decoded
                .checked_add(1)
                .ok_or_else(|| at!(Error::InvalidState("animation frame count overflow".into())))?;
            self.limits
                .check_frames(count)
                .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;
            self.limits
                .check_total_pixels(
                    u64::from(self.info.width)
                        .saturating_mul(u64::from(self.info.height))
                        .saturating_mul(u64::from(count)),
                )
                .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;
            let frame = if let Some(ref jc) = self.job_control {
                let anim_dec = &mut self.anim_decoder;
                let job_session_view = &mut self.job_session_view;
                jc.with_call_view(pulse, |view| {
                    if let Some((call_view, _)) = view {
                        *job_session_view = None;
                        struct ClearView<'a>(&'a mut crate::AnimationDecoder);
                        impl Drop for ClearView<'_> {
                            fn drop(&mut self) {
                                self.0.clear_pulse();
                            }
                        }
                        let guard = ClearView(anim_dec);
                        guard
                            .0
                            .next_frame_with_pulse(Some(&call_view), &enough::Unstoppable)
                            .at()
                    } else {
                        let session_view =
                            job_session_view.get_or_insert_with(|| jc.mint_session_view().0);
                        anim_dec
                            .next_frame_with_pulse(Some(session_view), &enough::Unstoppable)
                            .at()
                    }
                })?
            } else {
                struct ClearFramePulse<'a>(&'a mut crate::AnimationDecoder, bool);
                impl Drop for ClearFramePulse<'_> {
                    fn drop(&mut self) {
                        if self.1 {
                            self.0.clear_pulse();
                        }
                    }
                }
                let frame_pulse_owned = pulse
                    .filter(|p| p.live().is_some() || p.may_stop())
                    .and_then(|p| {
                        p.share().ok().map(|sp| {
                            if p.live().is_none() {
                                zencodec::SharedPulse::new(zencodec::how_far::StopOnly::new(sp))
                            } else {
                                sp
                            }
                        })
                    });
                let stops = crate::cancel::Stops::<enough::Unstoppable, dyn zencodec::Pulse>(
                    None,
                    if frame_pulse_owned.is_none() {
                        pulse
                    } else {
                        None
                    },
                );
                let clear_guard =
                    ClearFramePulse(&mut self.anim_decoder, frame_pulse_owned.is_some());
                clear_guard
                    .0
                    .next_frame_with_pulse(frame_pulse_owned.as_ref(), &stops)
                    .at()?
            };
            let Some(frame) = frame else {
                return Err(at!(Error::InvalidState(
                    "animation ended before its declared frame count".into()
                )));
            };
            let frame_index = self.frames_decoded;
            self.frames_decoded = count;

            // Enforce max_frames limit (counts all decoded frames, including skipped).
            self.limits
                .check_frames(self.frames_decoded)
                .map_err(|e| at!(Error::ResourceLimit(format!("{e}"))))?;

            // Use the exact cumulative endpoint, including skipped frames.
            // Summing truncated milliseconds loses every sub-ms frame and
            // undercounts very long frames. Cross-multiply in u128 so neither
            // rounding nor a u64 tick-to-millisecond conversion can overflow.
            if let Some(max_ms) = self.limits.max_animation_ms {
                let end_ticks = u128::from(frame.timing.pts_in_timescales)
                    + u128::from(frame.timing.duration_in_timescales);
                if end_ticks * 1000 > u128::from(max_ms) * u128::from(frame.timing.timescale) {
                    return Err(at!(Error::ResourceLimit(format!(
                        "animation duration exceeds {max_ms} milliseconds",
                    ))));
                }
            }

            // Skip frames before the requested start index. We must still
            // decode them to maintain correct compositing state, but we
            // don't yield them to the caller.
            if frame_index < self.start_frame_index {
                continue;
            }

            // Animation frames stay on the RGB path (native-gray opt-in is
            // still-image only); no gray claims here.
            let crop_stop = crate::cancel::Stops(
                self.job_control.as_ref().map(|jc| jc as &dyn enough::Stop),
                pulse,
            );
            let pixels = match self.crop {
                Some(crop) => crop.apply(frame.pixels, self.alloc_pref, &crop_stop)?,
                None => frame.pixels,
            };
            let pixels = attach_color_context_class_gated(pixels, &self.info.source_color);
            let pixels = negotiate_format(pixels, &self.preferred, false);
            // Bake orientation into the frame on the bake path; `Identity` is a
            // no-op (preserve path keeps stored-orientation pixels unchanged).
            let pixels = if self.bake_to.is_identity() {
                pixels
            } else {
                crop_stop.check().map_err(|e| at!(Error::Cancelled(e)))?;
                crate::pixel::orient(&pixels, self.bake_to)?
            };
            let idx = frame_index;
            let duration = zencodec::animation::FrameDuration::new(
                u64::from(frame.timing.duration_in_timescales),
                frame.timing.timescale,
            )
            .map_err(|_| at!(Error::InvalidState("animation clock is zero".into())))?;
            self.current_frame = Some(pixels);
            self.failed = false;
            let slice = self.current_frame.as_ref().unwrap().as_view();
            return Ok(Some(AnimationFrame::with_duration(slice, duration, idx)));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn avif_animation_frame_decoder_implements_trait() {
        // AvifAnimationFrameDecoder implements AnimationFrameDecoder which includes loop_count()
        fn _assert_trait<T: zencodec::decode::AnimationFrameDecoder>() {}
        _assert_trait::<super::AvifAnimationFrameDecoder>();
    }

    #[test]
    fn animated_avif_animation_frame_decoder_roundtrip() {
        use super::AvifDecoderConfig;
        use std::borrow::Cow;
        use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};

        // This fixture lives in the codec-corpus repo, which CI does not
        // clone. Per the no-graceful-skips policy the skip decision belongs
        // to the CALLER: environments without the corpus declare it via
        // ZENAVIF_NO_CODEC_CORPUS=1 (set in ci.yml); everywhere else a
        // missing file is a loud failure, never a silent pass. (The old
        // `../codec-corpus` + exists()-return silently no-oped everywhere:
        // the corpus checkout lives one level further up.)
        if std::env::var_os("ZENAVIF_NO_CODEC_CORPUS").is_some() {
            return;
        }
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let rel = "codec-corpus/avif-conformance/valid/2.avif";
        let path = [manifest.join("..").join(rel), manifest.join("../..").join(rel)]
            .into_iter()
            .find(|p| p.exists())
            .unwrap_or_else(|| {
                panic!(
                    "codec-corpus fixture {rel} not found beside {} (clone                      imazen/codec-corpus at ~/work/, or set                      ZENAVIF_NO_CODEC_CORPUS=1 to declare it absent)",
                    manifest.display()
                )
            });
        let data = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));

        let config = AvifDecoderConfig::new();
        let mut decoder = config
            .job()
            .animation_frame_decoder(Cow::Borrowed(&data), &[])
            .expect("animation_frame_decoder should succeed for animated AVIF");

        // Verify metadata
        let info = decoder.info();
        assert!(info.is_animation(), "should be detected as animation");
        assert!(
            info.width > 0 && info.height > 0,
            "dimensions must be nonzero"
        );

        // frame_count and loop_count should be populated
        let frame_count = decoder.frame_count();
        assert!(
            frame_count.is_some(),
            "frame_count should be Some for animated AVIF"
        );
        let total = frame_count.unwrap();
        assert!(
            total >= 2,
            "animated AVIF should have at least 2 frames, got {total}"
        );

        let loop_count = decoder.loop_count();
        assert!(
            loop_count.is_some(),
            "loop_count should be Some for animated AVIF"
        );

        // Decode all frames
        let mut frames_decoded = 0u32;
        loop {
            match decoder.render_next_frame(None) {
                Ok(Some(frame)) => {
                    assert_eq!(frame.frame_index(), frames_decoded);
                    let pixels = frame.pixels();
                    assert!(
                        pixels.width() > 0 && pixels.height() > 0,
                        "frame {} pixels should have nonzero dimensions",
                        frames_decoded
                    );
                    frames_decoded += 1;
                }
                Ok(None) => break,
                Err(e) => panic!("render_next_frame failed at frame {frames_decoded}: {e}"),
            }
        }

        assert_eq!(
            frames_decoded, total,
            "should decode exactly {total} frames, got {frames_decoded}"
        );
    }

    #[cfg(any(feature = "encode-svt-only", feature = "encode-ravif"))]
    #[test]
    fn rav1d_animation_relays_non_shareable_frame_pulse_deterministically() {
        use super::{Arc, AvifDecoderConfig};
        use enough::Stop as _;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        use zencodec::CodecErrorExt as _;
        use zencodec::decode::{AnimationFrameDecoder as _, DecodeJob as _, DecoderConfig as _};
        use zencodec::encode::{AnimationFrameEncoder as _, EncodeJob as _, EncoderConfig as _};
        use zencodec::how_far::{
            Child, ChildPulse, Execution, Outcome, PhaseSpec, PlanError, Pulse, Report,
            SharedPulse, Total,
        };

        // Build a minimal 2-frame animation deterministically without needing external files.
        let rgb: Vec<u8> = (0..64 * 64)
            .flat_map(|i| [(i % 251) as u8, ((i * 3) % 251) as u8, 40])
            .collect();
        let pv =
            zenpixels::PixelView::from_bytes(&rgb, 64, 64, &zenpixels::formats::RGB8_SRGB).unwrap();
        let mut anim_enc = crate::AvifEncoderConfig::new()
            .with_effort_u32(10)
            .job()
            .animation_frame_encoder()
            .unwrap();
        anim_enc
            .push_frame(
                pv.clone(),
                zencodec::animation::FrameDuration::from_millis(40),
                None,
            )
            .unwrap();
        anim_enc
            .push_frame(
                pv.clone(),
                zencodec::animation::FrameDuration::from_millis(40),
                None,
            )
            .unwrap();
        let anim_bytes = anim_enc.finish(None).unwrap().into_vec();

        struct NonShareableFramePulse {
            arm: Arc<AtomicBool>,
        }
        impl enough::Stop for NonShareableFramePulse {
            fn check(&self) -> Result<(), enough::StopReason> {
                if self.arm.load(Ordering::Acquire) {
                    Err(enough::StopReason::Cancelled)
                } else {
                    Ok(())
                }
            }
        }
        impl Report for NonShareableFramePulse {
            fn advance(&self, _: u64) {}
        }
        impl Pulse for NonShareableFramePulse {
            fn split(
                &self,
                _: Execution,
                _: &[PhaseSpec<'_>],
            ) -> Result<Vec<Child<'_>>, PlanError> {
                Err(PlanError::NotShareable)
            }
            fn set_total(&self, _: Total) -> Result<(), PlanError> {
                Ok(())
            }
            fn share(&self) -> Result<SharedPulse, PlanError> {
                Err(PlanError::NotShareable)
            }
        }

        #[derive(Clone)]
        struct RelayObservingJobPulse {
            arm: Arc<AtomicBool>,
            observed_control: Arc<Mutex<Option<crate::cancel::SessionControl>>>,
        }
        impl enough::Stop for RelayObservingJobPulse {
            fn check(&self) -> Result<(), enough::StopReason> {
                Ok(())
            }
        }
        impl Report for RelayObservingJobPulse {
            fn advance(&self, _: u64) {}
        }
        impl ChildPulse for RelayObservingJobPulse {
            fn finish(self: Box<Self>, _: Outcome) -> Result<(), PlanError> {
                Ok(())
            }
        }
        impl Pulse for RelayObservingJobPulse {
            fn split(
                &self,
                _: Execution,
                parts: &[PhaseSpec<'_>],
            ) -> Result<Vec<Child<'_>>, PlanError> {
                PhaseSpec::validate_split(parts)?;
                Ok(parts.iter().map(|_| Child::new(self.clone())).collect())
            }
            fn set_total(&self, _: Total) -> Result<(), PlanError> {
                // Arm non-shareable frame stop inside rav1d kernel, then spin on the
                // installed call view's SharedPulse until watcher_relay.signal has
                // published Err(Cancelled) into RelayStop (0% timing race).
                self.arm.store(true, Ordering::Release);
                let call_view = self
                    .observed_control
                    .lock()
                    .unwrap()
                    .as_ref()
                    .expect("job_control installed")
                    .last_call_view()
                    .expect("call view installed");
                let deadline = Instant::now() + Duration::from_secs(2);
                while call_view.check().is_ok() {
                    assert!(
                        Instant::now() < deadline,
                        "with_relayed_stop watcher did not publish cancellation to RelayStop within 2s"
                    );
                    std::thread::yield_now();
                }
                Ok(())
            }
            fn share(&self) -> Result<SharedPulse, PlanError> {
                Ok(SharedPulse::new(self.clone()))
            }
        }

        let arm = Arc::new(AtomicBool::new(false));
        let observed_control = Arc::new(Mutex::new(None));
        let job_pulse = SharedPulse::new(RelayObservingJobPulse {
            arm: Arc::clone(&arm),
            observed_control: Arc::clone(&observed_control),
        });
        let mut anim = AvifDecoderConfig::new()
            .job()
            .with_pulse(job_pulse)
            .animation_frame_decoder(std::borrow::Cow::Borrowed(&anim_bytes), &[])
            .unwrap();
        *observed_control.lock().unwrap() = Some(
            anim.job_control
                .as_ref()
                .expect("job_control present")
                .clone(),
        );

        let frame_pulse = NonShareableFramePulse { arm };
        let err = anim
            .render_next_frame(Some(&frame_pulse))
            .map(|_| ())
            .expect_err("relayed non-shareable frame stop must cancel inside rav1d kernel");
        assert_eq!(
            err.error_category(),
            Some(zencodec::ErrorCategory::Stopped(
                enough::StopReason::Cancelled
            ))
        );
    }
}
