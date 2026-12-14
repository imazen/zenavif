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
    totals: Mutex<Vec<Total>>,
    finished_outcomes: Mutex<Vec<Outcome>>,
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

    fn cancel_now(&self) {
        self.state.cancel_after_checks.store(0, Ordering::Relaxed);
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

    fn totals(&self) -> Vec<Total> {
        self.state.totals.lock().unwrap().clone()
    }

    fn finished_outcomes(&self) -> Vec<Outcome> {
        self.state.finished_outcomes.lock().unwrap().clone()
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
    fn finish(self: Box<Self>, outcome: Outcome) -> Result<(), PlanError> {
        self.state.finished_outcomes.lock().unwrap().push(outcome);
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
        self.state.totals.lock().unwrap().push(total);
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

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_sessions_do_not_retain_per_call_pulse() {
    use zenavif::media::{Av1EncodeSettings, Av1VideoDecoder, Av1VideoEncoder};
    use zencodec::NoPulse;
    use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat};
    use zencodec::time::{TimeBase, Timestamp};
    use zencodec_media::frame::{
        ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, PlaneRole,
        Presentation,
    };
    use zencodec_media::session::{Receive, SendStatus, VideoDecoder, VideoEncoder};
    use zenpixels::sample::{ChromaSiting, ChromaSubsampling, SampleEncoding};
    use zenpixels::{Cicp, SampleType};

    let tb = TimeBase::MILLIS;
    let color = Cicp::new(1, 1, 1, false);
    let s = Av1EncodeSettings::new(64, 64)
        .with_bit_depth(8)
        .with_subsampling(ChromaSubsampling::Yuv420)
        .with_siting(ChromaSiting::Left)
        .with_color(color)
        .with_speed(8)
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
    let interp = FrameInterpretation::new(FrameGeometry::full(64, 64), layout.clone())
        .with_color(ColorClaim::new(None, Some(color), None));
    let make_frame = |pts: i64| {
        let y: Vec<u8> = (0..64 * 64)
            .map(|idx| (((idx * 7) + pts as usize * 13) & 0xff) as u8)
            .collect();
        let u = vec![128u8; 32 * 32];
        let v = vec![128u8; 32 * 32];
        let planes = vec![
            PlaneBuf::from_samples(y, 64, 64, layout.planes()[0]).unwrap(),
            PlaneBuf::from_samples(u, 32, 32, layout.planes()[1]).unwrap(),
            PlaneBuf::from_samples(v, 32, 32, layout.planes()[2]).unwrap(),
        ];
        Frame::new(
            Arc::new(OwnedPlanes::new(planes)),
            Arc::new(interp.clone()),
            FrameTiming::at(Timestamp::new(pts, tb)).with_duration_ticks(1),
            Presentation::default(),
        )
    };

    // Encoder: call 1 with pulse1, cancel pulse1 after return, call 2 with fresh pulse2.
    let mut enc_session = Av1VideoEncoder::new(s, tb).unwrap();
    let call1 = TrackingPulse::new();
    assert_eq!(
        enc_session.send(&make_frame(0), Some(&call1)).unwrap(),
        SendStatus::Accepted
    );
    call1.cancel_now();

    let call2 = TrackingPulse::new();
    assert_eq!(
        enc_session.send(&make_frame(1), Some(&call2)).unwrap(),
        SendStatus::Accepted
    );
    enc_session.end_input(Some(&call2)).unwrap();
    let mut packets = Vec::new();
    loop {
        match enc_session.receive(Some(&call2)).unwrap() {
            Receive::Ready(p) => packets.push(p),
            Receive::EndOfStream => break,
            Receive::NeedInput => panic!("unexpected NeedInput after end_input"),
            _ => {}
        }
    }
    assert_eq!(packets.len(), 2);
    assert!(call2.advances() > 0);

    // Decoder: call 1 with dec_call1, cancel dec_call1 after return, then reset + call 2 with fresh dec_call2 (and None).
    let mut dec_session = Av1VideoDecoder::new().unwrap();
    let dec_call1 = TrackingPulse::new();
    dec_session
        .configure(enc_session.output_config().unwrap(), Some(&dec_call1))
        .unwrap();
    let mut pkt0 = packets[0].clone();
    assert_eq!(
        dec_session.send(&mut pkt0, Some(&dec_call1)).unwrap(),
        SendStatus::Accepted
    );
    dec_call1.cancel_now();

    let dec_call2 = TrackingPulse::new();
    dec_session.reset(Some(&dec_call2)).unwrap();
    for mut p in packets {
        assert_eq!(
            dec_session.send(&mut p, Some(&dec_call2)).unwrap(),
            SendStatus::Accepted
        );
    }
    dec_session.end_input(None).unwrap();
    let mut decoded = 0usize;
    loop {
        match dec_session.receive(Some(&NoPulse)).unwrap() {
            Receive::Ready(_) => decoded += 1,
            Receive::EndOfStream => break,
            Receive::NeedInput => panic!("unexpected NeedInput after end_input"),
            _ => {}
        }
    }
    assert_eq!(decoded, 2);
    assert!(dec_call2.advances() > 0 || dec_call2.set_total_calls() > 0);
}

#[cfg(feature = "encode")]
fn build_sync_animation_and_still_obu() -> (Vec<u8>, Vec<u8>) {
    use zenavif::{Av1Backend, AvifCustomParams, AvifEncoderConfig, EncodeChromaSubsampling};
    use zencodec::encode::{EncodeJob as _, EncodeParams, Encoder as _, EncoderConfig as _};
    use zenpixels::{PixelView, formats};

    let (w, h) = (64u32, 64u32);
    let make_avif = |bias: usize| {
        let rgb: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let x = (i as usize + bias) % w as usize;
                [(x * 7) as u8, ((i as usize * 11) % 251) as u8, 120]
            })
            .collect();
        let pixels = PixelView::from_bytes(&rgb, w, h, &formats::RGB8_SRGB).unwrap();
        let cfg = EncodeParams::new()
            .with_custom(
                AvifCustomParams::new()
                    .with_backend(Av1Backend::Zenravif)
                    .with_chroma_subsampling(EncodeChromaSubsampling::Yuv420),
            )
            .apply(AvifEncoderConfig::new())
            .unwrap()
            .with_effort_u32(8);
        cfg.job()
            .encoder()
            .unwrap()
            .encode(pixels)
            .unwrap()
            .data()
            .to_vec()
    };
    let avif0 = make_avif(0);
    let avif1 = make_avif(17);
    let p0 = zenavif_parse::AvifParser::from_bytes(&avif0).unwrap();
    let p1 = zenavif_parse::AvifParser::from_bytes(&avif1).unwrap();
    let obu0 = p0.primary_data().unwrap().into_owned();
    let obu1 = p1.primary_data().unwrap().into_owned();
    let box_av1c = zenavif_serialize::Av1CBox::default();

    let mut anim = zenavif_serialize::animated::AnimatedImage::new();
    anim.set_timescale(1000);
    anim.set_color_config(box_av1c);
    let frames = [
        zenavif_serialize::animated::AnimFrame::new(&obu0, 100).with_sync(true),
        zenavif_serialize::animated::AnimFrame::new(&obu1, 100).with_sync(true),
    ];
    let anim_bytes = anim.serialize(w, h, &frames, &obu0, None);

    let mut grid = zenavif_serialize::grid::GridImage::new();
    grid.set_color_config(zenavif_serialize::Av1CBox::default());
    let tiles = [
        obu0.as_slice(),
        obu1.as_slice(),
        obu0.as_slice(),
        obu1.as_slice(),
    ];
    let grid_bytes = grid
        .serialize(2, 2, w * 2, h * 2, w, h, &tiles, None)
        .unwrap();
    (anim_bytes, grid_bytes)
}

#[cfg(feature = "encode")]
#[test]
fn rav1d_animation_does_not_retain_per_call_pulse() {
    use zencodec::decode::AnimationFrameDecoder as _;

    let (anim_bytes, _) = build_sync_animation_and_still_obu();
    let mut anim = AvifDecoderConfig::new()
        .job()
        .animation_frame_decoder(Cow::Borrowed(&anim_bytes), &[])
        .unwrap();

    let frame0_pulse = TrackingPulse::new();
    assert!(
        anim.render_next_frame(Some(&frame0_pulse))
            .unwrap()
            .is_some()
    );
    assert!(frame0_pulse.advances() > 0 || frame0_pulse.set_total_calls() > 0);
    frame0_pulse.cancel_now();

    assert!(
        anim.render_next_frame(None).unwrap().is_some(),
        "next frame with None must not poll stale previous frame pulse"
    );
    assert!(anim.render_next_frame(None).unwrap().is_none());
}

#[cfg(all(feature = "encode", feature = "zenav1-aom"))]
#[test]
fn aom_seekable_animation_honors_per_frame_stop_with_job_pulse() {
    use std::io::Cursor;
    use zenavif::{DecodeBackend, DecoderConfig};
    use zencodec::decode::AnimationFrameDecoder as _;

    let (anim_bytes, _) = build_sync_animation_and_still_obu();
    let job_pulse = TrackingPulse::new();
    let mut cfg = AvifDecoderConfig::new();
    *cfg.inner_mut() = DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom);
    let mut anim = cfg
        .job()
        .with_pulse(job_pulse.shared())
        .animation_frame_decoder_from_reader(Cursor::new(anim_bytes), &[])
        .unwrap();

    // Cancel after 1 outer check so the independent per-frame stop cancels inside the AOM kernel.
    let frame_stop = TrackingPulse::cancel_after_checks(1);
    let err = anim
        .render_next_frame(Some(&frame_stop))
        .map(|_| ())
        .expect_err("per-frame stop must cancel AOM seekable frame even with job pulse");
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
    assert!(
        frame_stop.checks() >= 2,
        "per-frame stop must be polled inside AOM decode kernel (checks={})",
        frame_stop.checks()
    );
}

#[cfg(all(feature = "encode", feature = "zenav1-aom"))]
#[test]
fn aom_buffered_animation_and_grid_report_pulse_progress() {
    use zenavif::{DecodeBackend, DecoderConfig};
    use zencodec::decode::{DecodeRowSink, SinkError};
    use zenpixels::{PixelBuf, PixelFormat, PixelViewMut};

    struct NoopRowSink(Option<PixelBuf>);
    impl DecodeRowSink for NoopRowSink {
        fn begin(
            &mut self,
            width: u32,
            height: u32,
            descriptor: PixelFormat,
        ) -> std::result::Result<(), SinkError> {
            self.0 = Some(PixelBuf::new(width, height.min(64), descriptor).unwrap());
            Ok(())
        }
        fn provide_next_buffer(
            &mut self,
            strip: zencodec::decode::RowStrip,
            descriptor: &PixelFormat,
        ) -> std::result::Result<PixelViewMut<'_>, SinkError> {
            if self
                .0
                .as_ref()
                .is_none_or(|b| b.width() != strip.width || b.height() < strip.height)
            {
                self.0 =
                    Some(PixelBuf::new(strip.width, strip.height, descriptor.clone()).unwrap());
            }
            Ok(self.0.as_mut().unwrap().as_view_mut())
        }
        fn finish(&mut self) -> std::result::Result<(), SinkError> {
            Ok(())
        }
    }

    let (anim_bytes, grid_bytes) = build_sync_animation_and_still_obu();
    let mut cfg = AvifDecoderConfig::new();
    *cfg.inner_mut() = DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom);

    // 1. Buffered AOM animation reports progress during construction.
    let anim_tracker = TrackingPulse::new();
    let _anim = cfg
        .clone()
        .job()
        .with_pulse(anim_tracker.shared())
        .animation_frame_decoder(Cow::Borrowed(&anim_bytes), &[])
        .unwrap();
    assert!(
        anim_tracker.advances() > 0,
        "AOM buffered animation must report progress during decode_all_frames_aom"
    );

    // 2. AOM grid full decode reports non-zero progress.
    let grid_tracker = TrackingPulse::new();
    let grid_out = cfg
        .clone()
        .job()
        .with_pulse(grid_tracker.shared())
        .decoder(Cow::Borrowed(&grid_bytes), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!((grid_out.width(), grid_out.height()), (128, 128));
    assert!(
        grid_tracker.advances() > 0,
        "AOM grid decode must report non-zero progress"
    );

    // 3. AOM grid row sink (`decode_grid_to_sink_with_frame_info_pulse`) reports non-zero progress.
    let sink_tracker = TrackingPulse::new();
    let mut sink = NoopRowSink(None);
    let info = cfg
        .job()
        .with_pulse(sink_tracker.shared())
        .push_decoder(Cow::Borrowed(&grid_bytes), &mut sink, &[])
        .unwrap();
    assert_eq!((info.width, info.height), (128, 128));
    assert!(
        sink_tracker.advances() > 0,
        "AOM grid sink decode must report non-zero progress"
    );
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_encoder_cancellation_is_atomic_and_retryable() {
    use zenavif::media::{Av1EncodeSettings, Av1VideoBackend, Av1VideoEncoder};
    use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat};
    use zencodec::time::{TimeBase, Timestamp};
    use zencodec_media::frame::{
        ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, PlaneRole,
        Presentation,
    };
    use zencodec_media::session::{Receive, SendStatus, SessionError, VideoEncoder};
    use zenpixels::sample::{ChromaSiting, ChromaSubsampling, SampleEncoding};
    use zenpixels::{Cicp, SampleType};

    let tb = TimeBase::MILLIS;
    let color = Cicp::new(1, 1, 1, false);
    let base_settings = Av1EncodeSettings::new(64, 64)
        .with_bit_depth(8)
        .with_subsampling(ChromaSubsampling::Yuv420)
        .with_siting(ChromaSiting::Left)
        .with_color(color)
        .with_speed(8)
        .with_quantizer(100)
        .with_key_frame_interval(1)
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
    let interp = FrameInterpretation::new(FrameGeometry::full(64, 64), layout.clone())
        .with_color(ColorClaim::new(None, Some(color), None));
    let make_frame = |pts: i64| {
        let y: Vec<u8> = (0..64 * 64)
            .map(|idx| (((idx * 7) + pts as usize * 13) & 0xff) as u8)
            .collect();
        let planes = vec![
            PlaneBuf::from_samples(y, 64, 64, layout.planes()[0]).unwrap(),
            PlaneBuf::from_samples(vec![128u8; 32 * 32], 32, 32, layout.planes()[1]).unwrap(),
            PlaneBuf::from_samples(vec![128u8; 32 * 32], 32, 32, layout.planes()[2]).unwrap(),
        ];
        Frame::new(
            Arc::new(OwnedPlanes::new(planes)),
            Arc::new(interp.clone()),
            FrameTiming::at(Timestamp::new(pts, tb)).with_duration_ticks(1),
            Presentation::default(),
        )
    };

    // 1a. SVT: cancelling on advance(1) leaves no committed timestamp without matching result.
    let mut svt = Av1VideoEncoder::new(
        base_settings
            .clone()
            .with_backend(Av1VideoBackend::Zenav1Svt),
        tb,
    )
    .unwrap();
    let cancel_on_advance = TrackingPulse::cancel_after_advances(1);
    let f0 = make_frame(0);
    let f1 = make_frame(1);
    let f2 = make_frame(2);
    assert_eq!(
        svt.send(&f0, Some(&cancel_on_advance)).unwrap(),
        SendStatus::Accepted
    );
    assert!(matches!(
        svt.send(&f1, Some(&cancel_on_advance)),
        Err(SessionError::Cancelled(_))
    ));
    assert_eq!(svt.send(&f1, None).unwrap(), SendStatus::Accepted);

    // 1b. SVT: mid-encode check cancellation leaves session state untouched for clean retry of f2.
    let cancel_in_svt = TrackingPulse::cancel_after_checks(3);
    assert!(matches!(
        svt.send(&f2, Some(&cancel_in_svt)),
        Err(SessionError::Cancelled(_))
    ));
    assert_eq!(svt.send(&f2, None).unwrap(), SendStatus::Accepted);
    svt.end_input(None).unwrap();
    let mut svt_pts = Vec::new();
    while let Receive::Ready(pkt) = svt.receive(None).unwrap() {
        svt_pts.push(pkt.pts().unwrap().ticks());
    }
    assert_eq!(svt_pts, vec![0, 1, 2]);

    // 2. zenrav1e: cancelling send never submits a frame without its timing; retrying
    //    submits both frames and receives matching timestamps cleanly.
    let rav_settings = Av1EncodeSettings::new(64, 64)
        .with_bit_depth(8)
        .with_subsampling(ChromaSubsampling::Yuv420)
        .with_siting(ChromaSiting::Left)
        .with_color(color)
        .with_speed(8)
        .with_quantizer(100)
        .with_key_frame_interval(120)
        .with_threads(1);
    let mut rav = Av1VideoEncoder::new(rav_settings, tb).unwrap();
    let cancel_send = TrackingPulse::cancel_after_checks(1);
    assert!(matches!(
        rav.send(&f0, Some(&cancel_send)),
        Err(SessionError::Cancelled(_))
    ));
    assert_eq!(rav.send(&f0, None).unwrap(), SendStatus::Accepted);
    assert_eq!(rav.send(&f1, None).unwrap(), SendStatus::Accepted);
    rav.end_input(None).unwrap();
    let mut rav_pts = Vec::new();
    loop {
        match rav.receive(None).unwrap() {
            Receive::Ready(pkt) => rav_pts.push(pkt.pts().unwrap().ticks()),
            Receive::EndOfStream => break,
            Receive::NeedInput => panic!("unexpected NeedInput after end_input"),
            _ => {}
        }
    }
    assert_eq!(rav_pts, vec![0, 1]);
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_sessions_preserve_owned_stop_alongside_with_pulse() {
    use zenavif::media::{Av1EncodeSettings, Av1VideoBackend, Av1VideoDecoder, Av1VideoEncoder};
    use zencodec::NoPulse;
    use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat};
    use zencodec::time::{TimeBase, Timestamp};
    use zencodec_media::frame::{
        ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, PlaneRole,
        Presentation,
    };
    use zencodec_media::session::{Receive, SendStatus, SessionError, VideoDecoder, VideoEncoder};
    use zenpixels::sample::{ChromaSiting, ChromaSubsampling, SampleEncoding};
    use zenpixels::{Cicp, SampleType};

    struct StopAfterChecks {
        checks: AtomicUsize,
        trip_after: usize,
    }
    impl StopAfterChecks {
        fn new(trip_after: usize) -> Arc<Self> {
            Arc::new(Self {
                checks: AtomicUsize::new(0),
                trip_after,
            })
        }
        fn checks(&self) -> usize {
            self.checks.load(Ordering::Relaxed)
        }
    }
    impl Stop for StopAfterChecks {
        fn check(&self) -> Result<(), StopReason> {
            if self.checks.fetch_add(1, Ordering::Relaxed) + 1 > self.trip_after {
                Err(StopReason::TimedOut)
            } else {
                Ok(())
            }
        }
    }

    let tb = TimeBase::MILLIS;
    let color = Cicp::new(1, 1, 1, false);
    let s = Av1EncodeSettings::new(128, 128)
        .with_bit_depth(8)
        .with_subsampling(ChromaSubsampling::Yuv420)
        .with_siting(ChromaSiting::Left)
        .with_color(color)
        .with_speed(8)
        .with_quantizer(100)
        .with_key_frame_interval(1)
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
    let interp = FrameInterpretation::new(FrameGeometry::full(128, 128), layout.clone())
        .with_color(ColorClaim::new(None, Some(color), None));
    let y: Vec<u8> = (0..128 * 128).map(|i| ((i * 11) & 0xff) as u8).collect();
    let planes = vec![
        PlaneBuf::from_samples(y, 128, 128, layout.planes()[0]).unwrap(),
        PlaneBuf::from_samples(vec![128u8; 64 * 64], 64, 64, layout.planes()[1]).unwrap(),
        PlaneBuf::from_samples(vec![128u8; 64 * 64], 64, 64, layout.planes()[2]).unwrap(),
    ];
    let frame = Frame::new(
        Arc::new(OwnedPlanes::new(planes)),
        Arc::new(interp),
        FrameTiming::at(Timestamp::new(0, tb)).with_duration_ticks(1),
        Presentation::default(),
    );

    // Prepare valid encoded packet first.
    let mut source = Av1VideoEncoder::new(s.clone(), tb).unwrap();
    assert_eq!(source.send(&frame, None).unwrap(), SendStatus::Accepted);
    source.end_input(None).unwrap();
    let pkt = match source.receive(None).unwrap() {
        Receive::Ready(p) => p,
        other => panic!("unexpected {other:?}"),
    };
    let dec_cfg = source.output_config().unwrap().clone();

    // Test both builder orderings on Av1VideoEncoder (zenrav1e) + call pulse:
    // trigger owned_stop inside the encoder via session_pulse::advance(1), so it
    // only trips inside receive() even though call_pulse stays uncancelled.
    #[derive(Clone)]
    struct TriggerFlagOnAdvance {
        flag: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Stop for TriggerFlagOnAdvance {
        fn check(&self) -> Result<(), StopReason> {
            Ok(())
        }
    }
    impl Report for TriggerFlagOnAdvance {
        fn advance(&self, n: u64) {
            if n > 0 {
                self.flag.store(true, Ordering::Release);
            }
        }
    }
    impl ChildPulse for TriggerFlagOnAdvance {
        fn finish(self: Box<Self>, _: Outcome) -> Result<(), PlanError> {
            Ok(())
        }
    }
    impl Pulse for TriggerFlagOnAdvance {
        fn split(
            &self,
            _: Execution,
            parts: &[PhaseSpec<'_>],
        ) -> Result<Vec<Child<'_>>, PlanError> {
            PhaseSpec::validate_split(parts)?;
            Ok(parts.iter().map(|_| Child::new(self.clone())).collect())
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }
    struct FlagStop(Arc<std::sync::atomic::AtomicBool>);
    impl Stop for FlagStop {
        fn check(&self) -> Result<(), StopReason> {
            if self.0.load(Ordering::Acquire) {
                Err(StopReason::TimedOut)
            } else {
                Ok(())
            }
        }
    }

    for stop_first in [false, true] {
        let triggered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let owned_stop: Arc<dyn Stop> = Arc::new(FlagStop(Arc::clone(&triggered)));
        let session_pulse = SharedPulse::new(TriggerFlagOnAdvance {
            flag: Arc::clone(&triggered),
        });
        let call_pulse = TrackingPulse::new();
        let mut enc_s = Av1VideoEncoder::new(s.clone(), tb).unwrap();
        enc_s = if stop_first {
            enc_s.with_stop(owned_stop).with_pulse(session_pulse)
        } else {
            enc_s.with_pulse(session_pulse).with_stop(owned_stop)
        };
        assert_eq!(
            enc_s.send(&frame, Some(&call_pulse)).unwrap(),
            SendStatus::Accepted
        );
        enc_s.end_input(Some(&NoPulse)).unwrap();
        assert!(matches!(
            enc_s.receive(Some(&call_pulse)),
            Err(SessionError::Cancelled(_))
        ));
        assert!(
            triggered.load(Ordering::Acquire),
            "owned_stop must trip via session_pulse advance inside encoder (stop_first={stop_first})"
        );
        // After call returns, owned_stop remains installed and tripped.
        assert!(matches!(
            enc_s.receive(Some(&TrackingPulse::new())),
            Err(SessionError::Cancelled(StopReason::TimedOut))
        ));
    }

    // SVT encoder with both with_stop and with_pulse + call pulse.
    let svt_stop = StopAfterChecks::new(2);
    let svt_pulse = TrackingPulse::new();
    let svt_call = TrackingPulse::new();
    let mut svt_enc = Av1VideoEncoder::new(s.with_backend(Av1VideoBackend::Zenav1Svt), tb)
        .unwrap()
        .with_pulse(svt_pulse.shared())
        .with_stop(Arc::clone(&svt_stop) as Arc<dyn Stop>);
    assert!(matches!(
        svt_enc.send(&frame, Some(&svt_call)),
        Err(SessionError::Cancelled(StopReason::TimedOut))
    ));
    assert!(svt_stop.checks() > 2);

    // Decoder with both with_stop and with_pulse + call pulse (both builder orders).
    for stop_first in [false, true] {
        let triggered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dec_stop: Arc<dyn Stop> = Arc::new(FlagStop(Arc::clone(&triggered)));
        let dec_pulse = SharedPulse::new(TriggerFlagOnAdvance {
            flag: Arc::clone(&triggered),
        });
        let call_pulse = TrackingPulse::new();
        let mut settings = rav1d_safe::Settings::default();
        settings.threads = 1;
        let mut dec = Av1VideoDecoder::with_settings(settings).unwrap();
        dec = if stop_first {
            dec.with_stop(dec_stop).with_pulse(dec_pulse)
        } else {
            dec.with_pulse(dec_pulse).with_stop(dec_stop)
        };
        dec.configure(&dec_cfg, Some(&call_pulse)).unwrap();
        let mut p = pkt.clone();
        // On a 128x128 frame at threads=1, rav1d decodes inside send_packet (or receive
        // on delayed paths); either way dec_pulse's advance triggers dec_stop mid-decode.
        let mut cancelled = matches!(
            dec.send(&mut p, Some(&call_pulse)),
            Err(SessionError::Cancelled(_))
        );
        if !cancelled {
            dec.end_input(Some(&NoPulse)).unwrap();
            cancelled = matches!(
                dec.receive(Some(&call_pulse)),
                Err(SessionError::Cancelled(_))
            );
        }
        assert!(
            cancelled,
            "owned_stop must cancel inside rav1d (stop_first={stop_first})"
        );
        assert!(
            triggered.load(Ordering::Acquire),
            "owned_stop must trip via dec_pulse advance inside rav1d (stop_first={stop_first})"
        );
        assert!(matches!(
            dec.receive(None),
            Err(SessionError::Cancelled(StopReason::TimedOut))
        ));
    }
}

#[cfg(feature = "encode")]
#[test]
fn stable_pulse_identity_preserves_cumulative_total_across_frames() {
    use zencodec::decode::AnimationFrameDecoder as _;

    let (anim_bytes, _) = build_sync_animation_and_still_obu();
    let job_pulse = TrackingPulse::new();
    let mut anim = AvifDecoderConfig::new()
        .job()
        .with_pulse(job_pulse.shared())
        .animation_frame_decoder(Cow::Borrowed(&anim_bytes), &[])
        .unwrap();

    let per_frame_stop = TrackingPulse::new();
    assert!(
        anim.render_next_frame(Some(&per_frame_stop))
            .unwrap()
            .is_some()
    );
    let totals_after_f0 = job_pulse.totals();
    let last_f0 = totals_after_f0
        .last()
        .copied()
        .expect("rav1d should report frame 0 total");

    // Second frame with None must preserve the cumulative total (must not drop back to 0/reset).
    assert!(anim.render_next_frame(None).unwrap().is_some());
    let totals_after_f1 = job_pulse.totals();
    assert!(totals_after_f1.len() > totals_after_f0.len());
    for t in &totals_after_f1[totals_after_f0.len()..] {
        if let (Total::Exact(a) | Total::Estimated(a), Total::Exact(b) | Total::Estimated(b)) =
            (last_f0, *t)
        {
            assert!(b >= a, "total reset {a} -> {b}");
        }
    }
}

#[cfg(feature = "encode")]
#[test]
fn rav1d_animation_relays_non_shareable_frame_pulse_with_job_pulse() {
    use zencodec::decode::AnimationFrameDecoder as _;

    struct NonShareableStopPulse {
        checks: AtomicUsize,
        cancel_after: usize,
    }
    impl Stop for NonShareableStopPulse {
        fn check(&self) -> Result<(), StopReason> {
            if self.checks.fetch_add(1, Ordering::Relaxed) + 1 > self.cancel_after {
                Err(StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }
    impl Report for NonShareableStopPulse {
        fn advance(&self, _: u64) {}
    }
    impl Pulse for NonShareableStopPulse {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Err(PlanError::NotShareable)
        }
    }

    let (anim_bytes, _) = build_sync_animation_and_still_obu();
    let job_pulse = TrackingPulse::new();
    let mut anim = AvifDecoderConfig::new()
        .job()
        .with_pulse(job_pulse.shared())
        .animation_frame_decoder(Cow::Borrowed(&anim_bytes), &[])
        .unwrap();

    // Wait up to 2 boundary checks, then trigger cancellation while rav1d kernel runs.
    let frame_pulse = NonShareableStopPulse {
        checks: AtomicUsize::new(0),
        cancel_after: 1,
    };
    // Run with a slight background cancel trigger or immediate check after entry check 1.
    let err = anim
        .render_next_frame(Some(&frame_pulse))
        .map(|_| ())
        .expect_err("non-shareable frame pulse must cancel even when job pulse is present");
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
    assert!(
        frame_pulse.checks.load(Ordering::Relaxed) > 1,
        "non-shareable per-frame stop must be relayed inside rav1d decode kernel"
    );
}

#[cfg(all(feature = "encode", feature = "zenav1-aom"))]
#[test]
fn aom_batch_pulse_finishes_cancelled_phases_with_outcome_cancelled() {
    use zenavif::{DecodeBackend, DecoderConfig};

    let (_, grid_bytes) = build_sync_animation_and_still_obu();
    let mut cfg = AvifDecoderConfig::new();
    *cfg.inner_mut() = DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom);

    let cancel = TrackingPulse::cancel_after_checks(4);
    let err = cfg
        .job()
        .with_pulse(cancel.shared())
        .decoder(Cow::Borrowed(grid_bytes.as_slice()), &[])
        .unwrap()
        .decode()
        .unwrap_err();
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
    let outcomes = cancel.finished_outcomes();
    assert!(
        outcomes.contains(&Outcome::Cancelled),
        "expected Outcome::Cancelled in finished phases, got {outcomes:?}"
    );
    assert!(
        !outcomes.contains(&Outcome::Failed),
        "cancelled AomBatchPulse phase must not finish as Failed: {outcomes:?}"
    );
}
