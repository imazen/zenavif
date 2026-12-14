//! Cross-backend tests verifying `Pulse` progress/cancellation propagation and
//! `DecodeComplexity` wiring across rav1d-safe, zenrav1e, zenav1-svt, and zenav1-aom.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use enough::{Stop, StopReason};
use zenavif::AvifDecoderConfig;
use zencodec::decode::{Decode as _, DecodeJob as _, DecoderConfig as _};
use zencodec::how_far::{
    Child, ChildPulse, Execution, Outcome, PhaseSpec, PlanError, Pulse, Report, Total,
};
use zencodec::{CodecErrorExt as _, ErrorCategory, SharedPulse};

#[derive(Debug, Default)]
struct TrackedState {
    checks: AtomicUsize,
    advances: AtomicU64,
    set_total_calls: AtomicUsize,
    last_total: Mutex<Option<Total>>,
    cancel_after_checks: AtomicUsize,
    cancel_after_advances: AtomicU64,
}

#[derive(Clone, Debug)]
struct TrackingPulse {
    state: Arc<TrackedState>,
}

#[allow(dead_code)]
impl TrackingPulse {
    fn new() -> Self {
        Self {
            state: Arc::new(TrackedState {
                cancel_after_checks: AtomicUsize::new(usize::MAX),
                cancel_after_advances: AtomicU64::new(u64::MAX),
                ..TrackedState::default()
            }),
        }
    }

    fn cancel_after_checks(n: usize) -> Self {
        let p = Self::new();
        p.state.cancel_after_checks.store(n, Ordering::Relaxed);
        p
    }

    fn cancel_after_advances(n: u64) -> Self {
        let p = Self::new();
        p.state.cancel_after_advances.store(n, Ordering::Relaxed);
        p
    }

    fn shared(&self) -> SharedPulse {
        SharedPulse::new(self.clone())
    }

    fn checks(&self) -> usize {
        self.state.checks.load(Ordering::Relaxed)
    }

    fn advances(&self) -> u64 {
        self.state.advances.load(Ordering::Relaxed)
    }

    fn set_total_calls(&self) -> usize {
        self.state.set_total_calls.load(Ordering::Relaxed)
    }

    fn last_total(&self) -> Option<Total> {
        *self.state.last_total.lock().unwrap()
    }
}

impl Stop for TrackingPulse {
    fn check(&self) -> Result<(), StopReason> {
        let n = self.state.checks.fetch_add(1, Ordering::Relaxed) + 1;
        if n > self.state.cancel_after_checks.load(Ordering::Relaxed)
            || self.advances() >= self.state.cancel_after_advances.load(Ordering::Relaxed)
        {
            return Err(StopReason::Cancelled);
        }
        Ok(())
    }
}

impl Report for TrackingPulse {
    fn advance(&self, completed: u64) {
        self.state.advances.fetch_add(completed, Ordering::Relaxed);
    }
}

impl ChildPulse for TrackingPulse {
    fn finish(self: Box<Self>, _outcome: Outcome) -> Result<(), PlanError> {
        Ok(())
    }
}

impl Pulse for TrackingPulse {
    fn split(
        &self,
        _execution: Execution,
        parts: &[PhaseSpec<'_>],
    ) -> Result<Vec<Child<'_>>, PlanError> {
        PhaseSpec::validate_split(parts)?;
        Ok(parts.iter().map(|_| Child::new(self.clone())).collect())
    }

    fn set_total(&self, total: Total) -> Result<(), PlanError> {
        self.state.set_total_calls.fetch_add(1, Ordering::Relaxed);
        *self.state.last_total.lock().unwrap() = Some(total);
        Ok(())
    }

    fn share(&self) -> Result<SharedPulse, PlanError> {
        Ok(SharedPulse::new(self.clone()))
    }
}

#[cfg(feature = "encode")]
fn gradient_rgb8(w: u32, h: u32) -> Vec<u8> {
    (0..w * h)
        .flat_map(|i| {
            let (x, y) = (i % w, i / w);
            [
                ((x * 7 + y * 3) & 0xff) as u8,
                ((y * 11 + x * 5) & 0xff) as u8,
                ((i * 13) & 0xff) as u8,
            ]
        })
        .collect()
}

#[test]
fn rav1d_safe_pulse_reports_progress_and_cancels() {
    let avif = include_bytes!("vectors/libavif/kodim03_yuv420_8bpc.avif");
    let tracker = TrackingPulse::new();

    let output = AvifDecoderConfig::new()
        .job()
        .with_pulse(tracker.shared())
        .decoder(Cow::Borrowed(avif.as_slice()), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert!(output.info().width > 0);
    assert!(
        tracker.advances() > 0 || tracker.set_total_calls() > 0,
        "rav1d-safe should report decode progress to SharedPulse (advances={}, set_total_calls={})",
        tracker.advances(),
        tracker.set_total_calls(),
    );

    // Mid-decode cancellation via rav1d-safe check() / advance().
    let cancel = TrackingPulse::cancel_after_advances(1);
    let err = AvifDecoderConfig::new()
        .job()
        .with_pulse(cancel.shared())
        .decoder(Cow::Borrowed(avif.as_slice()), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
}

#[cfg(feature = "encode")]
#[test]
fn zenrav1e_pulse_reports_progress_and_cancels() {
    use zenavif::{Av1Backend, AvifCustomParams, AvifEncoderConfig, EncodeChromaSubsampling};
    use zencodec::encode::{EncodeJob as _, EncodeParams, Encoder as _, EncoderConfig as _};
    use zenpixels::{PixelView, formats};

    let (w, h) = (128u32, 96u32);
    let rgb = gradient_rgb8(w, h);
    let pixels = PixelView::from_bytes(&rgb, w, h, &formats::RGB8_SRGB).unwrap();

    let mut cfg = AvifEncoderConfig::new();
    *cfg.inner_mut() = cfg.inner().clone().threads(Some(1));
    let cfg = EncodeParams::new()
        .with_custom(
            AvifCustomParams::new()
                .with_backend(Av1Backend::Zenravif)
                .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420),
        )
        .apply(cfg)
        .unwrap()
        .with_effort_u32(6);

    let tracker = TrackingPulse::new();
    let encoded = cfg
        .clone()
        .job()
        .with_pulse(tracker.shared())
        .encoder()
        .unwrap()
        .encode(pixels.clone())
        .unwrap();
    assert!(!encoded.is_empty());
    assert!(
        tracker.advances() > 0,
        "zenrav1e should report superblock/frame progress (advances={}, set_total={:?})",
        tracker.advances(),
        tracker.last_total(),
    );

    let cancel = TrackingPulse::cancel_after_advances(1);
    let err = cfg
        .job()
        .with_pulse(cancel.shared())
        .encoder()
        .unwrap()
        .encode(pixels)
        .unwrap_err();
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
}

#[cfg(feature = "zenav1-svt")]
#[test]
fn svt_pulse_and_decode_complexity_wiring() {
    use zenavif::{Av1Backend, AvifCustomParams, AvifEncoderConfig, EncodeChromaSubsampling};
    use zencodec::encode::{
        DecodeComplexity, EncodeJob as _, EncodeParams, Encoder as _, EncoderConfig as _,
    };
    use zenpixels::{PixelView, formats};

    let (w, h) = (128u32, 96u32);
    let rgb = gradient_rgb8(w, h);
    let pixels = PixelView::from_bytes(&rgb, w, h, &formats::RGB8_SRGB).unwrap();

    let mut cfg = AvifEncoderConfig::new();
    *cfg.inner_mut() = cfg.inner().clone().threads(Some(1));
    let base = EncodeParams::new()
        .with_custom(
            AvifCustomParams::new()
                .with_backend(Av1Backend::Zenav1Svt)
                .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420),
        )
        .apply(cfg)
        .unwrap()
        .with_effort_u32(5);

    let tracker = TrackingPulse::new();
    let normal = base
        .clone()
        .job()
        .with_pulse(tracker.shared())
        .encoder()
        .unwrap()
        .encode(pixels.clone())
        .unwrap();
    assert!(
        tracker.advances() >= 1 && tracker.checks() > 0,
        "SVT encode should step and poll Pulse (advances={}, checks={})",
        tracker.advances(),
        tracker.checks(),
    );

    let fast = base
        .clone()
        .try_with_decode_complexity(DecodeComplexity::Fast)
        .unwrap()
        .encode(pixels.clone())
        .unwrap();
    let fastest = base
        .clone()
        .try_with_decode_complexity(DecodeComplexity::Fastest)
        .unwrap()
        .encode(pixels.clone())
        .unwrap();

    assert_ne!(normal.data(), fast.data());
    assert_ne!(fast.data(), fastest.data());
    assert_ne!(normal.data(), fastest.data());

    for bytes in [normal.data(), fast.data(), fastest.data()] {
        let dec = AvifDecoderConfig::new().decode(bytes).unwrap();
        assert_eq!((dec.info().width, dec.info().height), (w, h));
    }

    let cancel = TrackingPulse::cancel_after_checks(2);
    let err = base
        .job()
        .with_pulse(cancel.shared())
        .encoder()
        .unwrap()
        .encode(pixels)
        .unwrap_err();
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
}

#[cfg(feature = "zenav1-aom-encode")]
#[test]
fn aom_pulse_and_decode_complexity_wiring() {
    use zenavif::{Av1Backend, AvifCustomParams, AvifEncoderConfig, EncodeChromaSubsampling};
    use zencodec::encode::{
        DecodeComplexity, EncodeJob as _, EncodeParams, Encoder as _, EncoderConfig as _,
    };
    use zenpixels::{PixelView, formats};

    let (w, h) = (128u32, 96u32);
    let rgb = gradient_rgb8(w, h);
    let pixels = PixelView::from_bytes(&rgb, w, h, &formats::RGB8_SRGB).unwrap();

    let mut cfg = AvifEncoderConfig::new();
    *cfg.inner_mut() = cfg.inner().clone().threads(Some(1));
    let base = EncodeParams::new()
        .with_custom(
            AvifCustomParams::new()
                .with_backend(Av1Backend::Zenav1Aom)
                .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420),
        )
        .apply(cfg)
        .unwrap()
        .with_effort_u32(3);

    let tracker = TrackingPulse::new();
    let normal = base
        .clone()
        .job()
        .with_pulse(tracker.shared())
        .encoder()
        .unwrap()
        .encode(pixels.clone())
        .unwrap();
    assert!(
        tracker.advances() > 0 || tracker.set_total_calls() > 0,
        "aom-encode should report progress to Pulse (advances={}, set_total={:?})",
        tracker.advances(),
        tracker.last_total(),
    );

    let fast = base
        .clone()
        .try_with_decode_complexity(DecodeComplexity::Fast)
        .unwrap()
        .encode(pixels.clone())
        .unwrap();
    assert_ne!(normal.data(), fast.data());

    let dec = AvifDecoderConfig::new().decode(fast.data()).unwrap();
    assert_eq!((dec.info().width, dec.info().height), (w, h));

    let cancel = TrackingPulse::cancel_after_advances(1);
    let err = base
        .job()
        .with_pulse(cancel.shared())
        .encoder()
        .unwrap()
        .encode(pixels)
        .unwrap_err();
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
}

#[cfg(feature = "zenav1-aom")]
#[test]
fn aom_decode_pulse_reports_and_cancels() {
    use zenavif::{DecodeBackend, DecoderConfig};

    let avif = include_bytes!("vectors/libavif/kodim03_yuv420_8bpc.avif");
    let tracker = TrackingPulse::new();
    let mut dec_cfg = AvifDecoderConfig::new();
    *dec_cfg.inner_mut() = DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom);
    let output = dec_cfg
        .clone()
        .job()
        .with_pulse(tracker.shared())
        .decoder(Cow::Borrowed(avif.as_slice()), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert!(output.info().width > 0);
    assert!(
        tracker.advances() > 0 || tracker.set_total_calls() > 0 || tracker.checks() > 0,
        "aom-decode should report/poll Pulse (advances={}, set_total_calls={}, checks={})",
        tracker.advances(),
        tracker.set_total_calls(),
        tracker.checks(),
    );

    let cancel = TrackingPulse::cancel_after_checks(2);
    let err = dec_cfg
        .job()
        .with_pulse(cancel.shared())
        .decoder(Cow::Borrowed(avif.as_slice()), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_sessions_propagate_pulse_for_rav1d_zenrav1e_and_svt() {
    use zenavif::media::{
        Av1DecodeFactory, Av1EncodeFactory, Av1EncodeSettings, Av1VideoBackend, Av1VideoDecoder,
        Av1VideoEncoder,
    };
    use zencodec::NoPulse;
    use zencodec::ResourceLimits;
    use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat};
    use zencodec::storage::StorageBudget;
    use zencodec::time::{TimeBase, Timestamp};
    use zencodec_media::frame::{
        ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, PlaneRole,
        Presentation,
    };
    use zencodec_media::registry::{
        VideoDecodeFactory, VideoDecodeNeeds, VideoEncodeFactory, VideoEncodeNeeds,
    };
    use zencodec_media::resources::JobResources;
    use zencodec_media::session::{Receive, SendStatus, VideoDecoder, VideoEncoder};
    use zencodec_media::track::CodecId;
    use zenpixels::sample::{ChromaSiting, ChromaSubsampling, SampleEncoding};
    use zenpixels::{Cicp, SampleType};

    let tb = TimeBase::MILLIS;
    let color = Cicp::new(1, 1, 1, false);
    let s = Av1EncodeSettings::new(128, 96)
        .with_bit_depth(8)
        .with_subsampling(ChromaSubsampling::Yuv420)
        .with_siting(ChromaSiting::Left)
        .with_color(color)
        .with_speed(6)
        .with_quantizer(100)
        .with_key_frame_interval(120)
        .with_threads(1);
    let enc = SampleEncoding::new(SampleType::U8, 8, 0).unwrap();
    let fmt = |role: PlaneRole| {
        let mut pf = PlaneFormat::new(role, enc.storage())
            .try_with_packing(enc.to_bit_packing().unwrap())
            .unwrap();
        if matches!(role, PlaneRole::Cb | PlaneRole::Cr) {
            pf = pf.with_chroma_subsampling(ChromaSubsampling::Yuv420);
        }
        pf
    };
    let layout = PlanarLayout::new(
        &[fmt(PlaneRole::Y), fmt(PlaneRole::Cb), fmt(PlaneRole::Cr)],
        ChromaSubsampling::Yuv420,
        ChromaSiting::Left,
    )
    .unwrap();
    let interp = FrameInterpretation::new(FrameGeometry::full(128, 96), layout.clone())
        .with_color(ColorClaim::new(None, Some(color), None));
    let mut y = vec![80u8; 128 * 96];
    for (idx, p) in y.iter_mut().enumerate() {
        *p = ((idx * 7) & 0xff) as u8;
    }
    let u = vec![128u8; 64 * 48];
    let v = vec![128u8; 64 * 48];
    let planes = vec![
        PlaneBuf::from_samples(y, 128, 96, layout.planes()[0]).unwrap(),
        PlaneBuf::from_samples(u, 64, 48, layout.planes()[1]).unwrap(),
        PlaneBuf::from_samples(v, 64, 48, layout.planes()[2]).unwrap(),
    ];
    let frame = Frame::new(
        Arc::new(OwnedPlanes::new(planes)),
        Arc::new(interp.clone()),
        FrameTiming::at(Timestamp::new(0, tb)).with_duration_ticks(1),
        Presentation::default(),
    );

    // 1. Direct Av1VideoEncoder (zenrav1e) with_pulse + Av1VideoDecoder (rav1d-safe) with_pulse.
    let enc_tracker = TrackingPulse::new();
    let mut enc = Av1VideoEncoder::new(s.clone(), tb)
        .unwrap()
        .with_pulse(enc_tracker.shared());
    assert_eq!(
        enc.send(&frame, Some(&NoPulse)).unwrap(),
        SendStatus::Accepted
    );
    enc.end_input(Some(&NoPulse)).unwrap();
    let mut packets = Vec::new();
    loop {
        match enc.receive(Some(&NoPulse)).unwrap() {
            Receive::Ready(p) => packets.push(p),
            Receive::EndOfStream => break,
            Receive::NeedInput => panic!("unexpected NeedInput after end_input"),
            _ => {}
        }
    }
    assert!(!packets.is_empty());
    assert!(
        enc_tracker.advances() > 0,
        "zenrav1e media session should advance Pulse"
    );

    let dec_tracker = TrackingPulse::new();
    let mut dec = Av1VideoDecoder::new()
        .unwrap()
        .with_pulse(dec_tracker.shared());
    dec.configure(enc.output_config().unwrap(), Some(&NoPulse))
        .unwrap();
    for mut p in packets.clone() {
        assert_eq!(
            dec.send(&mut p, Some(&NoPulse)).unwrap(),
            SendStatus::Accepted
        );
    }
    dec.end_input(Some(&NoPulse)).unwrap();
    let mut decoded_frames = 0usize;
    loop {
        match dec.receive(Some(&NoPulse)).unwrap() {
            Receive::Ready(_) => decoded_frames += 1,
            Receive::EndOfStream => break,
            Receive::NeedInput => panic!("unexpected NeedInput after end_input"),
            _ => {}
        }
    }
    assert_eq!(decoded_frames, 1);
    assert!(
        dec_tracker.advances() > 0 || dec_tracker.set_total_calls() > 0,
        "rav1d-safe media session should report progress to Pulse"
    );

    // 2. Direct Av1VideoEncoder (SVT) with_pulse.
    let svt_tracker = TrackingPulse::new();
    let svt_settings = s
        .with_backend(Av1VideoBackend::Zenav1Svt)
        .with_key_frame_interval(1);
    let mut svt_enc = Av1VideoEncoder::new(svt_settings, tb)
        .unwrap()
        .with_pulse(svt_tracker.shared());
    assert_eq!(
        svt_enc.send(&frame, Some(&NoPulse)).unwrap(),
        SendStatus::Accepted
    );
    assert!(svt_tracker.advances() >= 1);

    // 3. Registry factory open (JobResources carries SharedPulse -> with_pulse).
    let enc_factory = Av1EncodeFactory::new().with_speed(8);
    let run_tracker = TrackingPulse::new();
    let run = JobResources::new(
        ResourceLimits::none(),
        StorageBudget::new(64 << 20, 1024),
        run_tracker.shared(),
    );
    let plan = enc_factory
        .quote(
            &VideoEncodeNeeds::new(CodecId::Av1, Arc::new(interp), tb, 5),
            &run,
        )
        .unwrap();
    let mut session = enc_factory.open_send(&plan, &run).unwrap();
    assert_eq!(
        session.send(&frame, Some(&NoPulse)).unwrap(),
        SendStatus::Accepted
    );
    session.end_input(Some(&NoPulse)).unwrap();
    loop {
        match session.receive(Some(&NoPulse)).unwrap() {
            Receive::Ready(_) => {}
            Receive::EndOfStream => break,
            Receive::NeedInput => panic!("unexpected NeedInput during flush"),
            _ => {}
        }
    }
    assert!(run_tracker.advances() > 0);

    let dec_factory = Av1DecodeFactory::new();
    let dec_run_tracker = TrackingPulse::new();
    let dec_run = JobResources::new(
        ResourceLimits::none(),
        StorageBudget::new(64 << 20, 1024),
        dec_run_tracker.shared(),
    );
    let dec_plan = dec_factory
        .quote(
            enc.output_config().unwrap(),
            &VideoDecodeNeeds::new((128, 96), 9),
            &dec_run,
        )
        .unwrap();
    let mut dec_session = dec_factory.open_send(&dec_plan, &dec_run).unwrap();
    for mut p in packets {
        assert_eq!(
            dec_session.send(&mut p, Some(&NoPulse)).unwrap(),
            SendStatus::Accepted
        );
    }
    dec_session.end_input(Some(&NoPulse)).unwrap();
    loop {
        match dec_session.receive(Some(&NoPulse)).unwrap() {
            Receive::Ready(_) => {}
            Receive::EndOfStream => break,
            Receive::NeedInput => panic!("unexpected NeedInput during flush"),
            _ => {}
        }
    }
    assert!(dec_run_tracker.advances() > 0 || dec_run_tracker.set_total_calls() > 0);
}
