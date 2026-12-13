#![cfg(feature = "encode")]

use std::{
    borrow::Cow,
    sync::atomic::{AtomicUsize, Ordering},
};
use zencodec::{
    ResourceLimits,
    animation::FrameDuration,
    decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig},
    encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig},
};
use zenpixels::{PixelBuf, PixelFormat};

// The animation encoder requires both dimensions >= 16. Keep successful
// fixtures odd-sized; invalid dimensions below test canvas admission.
fn pixels(w: u32, h: u32) -> PixelBuf {
    PixelBuf::from_samples(
        vec![80u8; w as usize * h as usize * 3],
        w,
        h,
        PixelFormat::RGB8_SRGB,
    )
    .unwrap()
}

fn config() -> zenavif::AvifEncoderConfig {
    zenavif::AvifEncoderConfig::new().with_effort_u32(10)
}

#[test]
fn rejected_frame_does_not_commit_canvas_format_or_clock() {
    let config = config();
    let mut encoder = config
        .job()
        .with_limits(ResourceLimits::none().with_max_width(17))
        .with_loop_count(Some(2))
        .animation_frame_encoder()
        .unwrap();
    let wide = pixels(18, 17);
    assert!(
        encoder
            .push_frame_exact(
                wide.as_view(),
                FrameDuration::new(1, u32::MAX).unwrap(),
                None
            )
            .is_err()
    );
    let good = pixels(17, 17);
    let first = FrameDuration::new(1001, 30000).unwrap();
    encoder
        .push_frame_exact(good.as_view(), first, None)
        .unwrap();
    let wrong_height = pixels(17, 16);
    assert!(
        encoder
            .push_frame_exact(
                wrong_height.as_view(),
                FrameDuration::new(1, 30001).unwrap(),
                None
            )
            .is_err()
    );
    encoder
        .push_frame_exact(good.as_view(), first, None)
        .unwrap();
    let bytes = encoder.finish(None).unwrap();
    let decoder_config = zenavif::AvifDecoderConfig::new();
    let mut decoder = decoder_config
        .job()
        .animation_frame_decoder(Cow::Borrowed(bytes.data()), &[])
        .unwrap();
    assert_eq!(decoder.loop_count(), Some(2));
    for index in 0..2 {
        let frame = decoder.render_next_frame(None).unwrap().unwrap();
        assert_eq!(frame.frame_index(), index);
        assert_eq!(frame.duration(), first);
        assert_eq!((frame.pixels().width(), frame.pixels().height()), (17, 17));
    }
    assert!(decoder.render_next_frame(None).unwrap().is_none());
}

#[test]
fn buffered_memory_and_duration_limits_count_all_accepted_frames() {
    let input = pixels(17, 17);
    let bytes = 17 * 17 * 3;
    let config = config();
    let mut memory = config
        .clone()
        .job()
        .with_limits(ResourceLimits::none().with_max_memory(bytes * 2))
        .animation_frame_encoder()
        .unwrap();
    for _ in 0..2 {
        memory
            .push_frame(input.as_view(), FrameDuration::from_millis(10), None)
            .unwrap();
    }
    assert!(
        memory
            .push_frame(input.as_view(), FrameDuration::from_millis(10), None)
            .is_err()
    );
    let mut timing = config
        .job()
        .with_limits(ResourceLimits::none().with_max_animation_ms(1))
        .animation_frame_encoder()
        .unwrap();
    let part = FrameDuration::new(1, 3000).unwrap();
    for _ in 0..3 {
        timing
            .push_frame_exact(input.as_view(), part, None)
            .unwrap();
    }
    assert!(
        timing
            .push_frame_exact(input.as_view(), part, None)
            .is_err()
    );
}

#[test]
fn begin_checks_the_aggregate_budget_before_committing() {
    let input = pixels(17, 17);
    let area = 17 * 17;
    let frame_bytes = area * 3;
    // Keep room for native working memory when the valid retry finishes.
    let memory = ResourceLimits::none().with_max_memory(64 * 1024 * 1024);
    let pixels = memory.with_max_total_pixels(area * 2);
    let over_memory = u32::try_from(memory.max_memory_bytes.unwrap() / frame_bytes + 1).unwrap();
    for (limits, declared, expected) in [
        (pixels, 3, pixels.check_total_pixels(area * 3).unwrap_err()),
        (
            memory,
            over_memory,
            memory
                .check_memory(frame_bytes * u64::from(over_memory))
                .unwrap_err(),
        ),
    ] {
        let mut encoder = config()
            .job()
            .with_limits(limits)
            .animation_frame_encoder()
            .unwrap();
        let err = encoder
            .begin(17, 17, PixelFormat::RGB8_SRGB, Some(declared))
            .unwrap_err();
        let native = err
            .error()
            .detail()
            .and_then(|detail| detail.downcast_ref::<zenavif::Error>())
            .unwrap();
        assert!(
            matches!(native, zenavif::Error::ResourceLimit(message) if *message == expected.to_string())
        );
        assert!(encoder.pending_output().is_empty());
        encoder
            .begin(17, 17, PixelFormat::RGB8_SRGB, Some(2))
            .unwrap();
        for _ in 0..2 {
            encoder
                .push_frame(input.as_view(), FrameDuration::from_millis(10), None)
                .unwrap();
        }
        let bytes = encoder.finish(None).unwrap();
        zencodec_testkit::check_animation_durations(
            zenavif::AvifDecoderConfig::new(),
            bytes.data(),
            &[FrameDuration::from_millis(10); 2],
        )
        .unwrap();
    }
}

struct PollLimit(AtomicUsize);
impl enough::Stop for PollLimit {
    fn check(&self) -> Result<(), enough::StopReason> {
        if self.0.fetch_add(1, Ordering::Relaxed) >= 8 {
            Err(enough::StopReason::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[test]
fn borrowed_finish_stop_is_checked_during_native_preparation() {
    let config = config();
    let mut encoder = config.job().animation_frame_encoder().unwrap();
    let input = pixels(128, 256);
    encoder
        .push_frame(input.as_view(), FrameDuration::from_millis(10), None)
        .unwrap();
    let stop = PollLimit(AtomicUsize::new(0));
    let result = encoder.finish(Some(&zencodec::how_far::StopOnly::borrowed(&stop)));
    assert!(
        result.is_err(),
        "finish ignored cancellation after admission"
    );
    assert!(stop.0.load(Ordering::Relaxed) > 8);
}

#[test]
fn animation_decode_keeps_job_stop_and_counts_skipped_pixels() {
    use std::sync::{Arc, atomic::AtomicBool};
    struct Toggle(Arc<AtomicBool>);
    impl enough::Stop for Toggle {
        fn check(&self) -> Result<(), enough::StopReason> {
            if self.0.load(Ordering::Relaxed) {
                Err(enough::StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }
    let input = pixels(17, 17);
    let mut encoder = config().job().animation_frame_encoder().unwrap();
    for _ in 0..3 {
        encoder
            .push_frame(input.as_view(), FrameDuration::from_millis(10), None)
            .unwrap();
    }
    let bytes = encoder.finish(None).unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut decoder = zenavif::AvifDecoderConfig::new()
        .job()
        .with_pulse(zencodec::SharedPulse::new(
            zencodec::how_far::StopOnly::new(Toggle(cancelled.clone())),
        ))
        .animation_frame_decoder(Cow::Borrowed(bytes.data()), &[])
        .unwrap();
    cancelled.store(true, Ordering::Relaxed);
    assert!(
        decoder.render_next_frame(None).is_err(),
        "animation discarded job cancellation"
    );
    cancelled.store(false, Ordering::Relaxed);
    assert!(
        decoder.render_next_frame(None).is_err(),
        "failed decoder resumed after cancellation"
    );
    let mut limited = zenavif::AvifDecoderConfig::new()
        .job()
        .with_limits(ResourceLimits::none().with_max_total_pixels(17 * 17 * 2))
        .with_start_frame_index(2)
        .animation_frame_decoder(Cow::Borrowed(bytes.data()), &[])
        .unwrap();
    assert!(
        limited.render_next_frame(None).is_err(),
        "skips bypassed cumulative pixel budget"
    );
    let mut skipped = zenavif::AvifDecoderConfig::new()
        .job()
        .with_start_frame_index(2)
        .animation_frame_decoder(Cow::Borrowed(bytes.data()), &[])
        .unwrap();
    assert_eq!(
        skipped
            .render_next_frame(None)
            .unwrap()
            .unwrap()
            .frame_index(),
        2
    );
    assert!(skipped.render_next_frame(None).unwrap().is_none());
}

#[test]
fn reported_timing_fallback_is_atomic_and_exact_refusal_is_typed() {
    use zencodec_testkit::ExpectedError;
    let input = pixels(17, 17);
    let wrong_size = pixels(18, 17);
    let config = config();
    let mut encoder = config.job().animation_frame_encoder().unwrap();
    let first = FrameDuration::new(1, 1000).unwrap();
    assert_eq!(
        encoder.push_frame(input.as_view(), first, None).unwrap(),
        first
    );
    // LCM(1000, u32::MAX) cannot fit the container clock. Exact mode refuses;
    // ordinary mode rounds to the existing clock and reports the chosen time.
    let fractional = FrameDuration::new(100_000_000, u32::MAX).unwrap();
    let error = encoder
        .push_frame_exact(input.as_view(), fractional, None)
        .unwrap_err();
    assert!(
        ExpectedError::Unsupported(zencodec::UnsupportedOperation::AnimationTiming).matches(&error)
    );
    assert!(
        encoder
            .push_frame(wrong_size.as_view(), fractional, None)
            .is_err()
    );
    let second = encoder
        .push_frame(input.as_view(), fractional, None)
        .unwrap();
    assert_eq!(second, FrameDuration::from_millis(23));
    let third = encoder
        .push_frame(input.as_view(), fractional, None)
        .unwrap();
    assert_eq!(third, FrameDuration::from_millis(24));
    let output = encoder.finish(None).unwrap();
    zencodec_testkit::check_animation_durations(
        zenavif::AvifDecoderConfig::new(),
        output.data(),
        &[first, second, third],
    )
    .unwrap();
}
