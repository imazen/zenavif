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
            Err(SessionError::Cancelled(StopReason::TimedOut))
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
fn buffered_rav1d_grid_keeps_monotonically_consistent_total() {
    let (_, grid_bytes) = build_sync_animation_and_still_obu();
    let job_pulse = TrackingPulse::new();
    let decoded = AvifDecoderConfig::new()
        .job()
        .with_pulse(job_pulse.shared())
        .decoder(Cow::Borrowed(grid_bytes.as_slice()), &[])
        .unwrap()
        .decode()
        .unwrap();
    assert_eq!(decoded.info().width, 128);
    assert_eq!(decoded.info().height, 128);

    let totals = job_pulse.totals();
    assert!(!totals.is_empty(), "buffered rav1d grid must report totals");
    let mut prev: Option<u64> = None;
    for t in &totals {
        if let Total::Exact(n) | Total::Estimated(n) = *t {
            if let Some(p) = prev {
                assert!(
                    n >= p,
                    "rav1d cumulative total must not reset per grid tile ({p} -> {n}): {totals:?}"
                );
            }
            prev = Some(n);
        }
    }
}

#[cfg(all(feature = "encode", feature = "zenav1-aom"))]
#[test]
fn aom_buffered_animation_conversion_honors_job_and_frame_cancellation() {
    use zenavif::{DecodeBackend, DecoderConfig};
    use zencodec::decode::AnimationFrameDecoder as _;

    let (anim_bytes, _) = build_sync_animation_and_still_obu();
    let mut cfg = AvifDecoderConfig::new();
    *cfg.inner_mut() = DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom);

    // Cancel after entry check + pre-conversion check so cancellation is caught
    // specifically during AOM pixel conversion (after frame decode already ran
    // during construction).
    let job_pulse = TrackingPulse::new();
    let mut anim = cfg
        .job()
        .with_pulse(job_pulse.shared())
        .animation_frame_decoder(Cow::Borrowed(&anim_bytes), &[])
        .unwrap();
    let frame_pulse = TrackingPulse::cancel_after_checks(2);
    let err = anim
        .render_next_frame(Some(&frame_pulse))
        .map(|_| ())
        .expect_err("shareable frame pulse must cancel during AOM pixel conversion");
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
    assert!(
        frame_pulse.checks() > 2,
        "pixel conversion must poll frame pulse instead of an inert stop (checks={})",
        frame_pulse.checks()
    );
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_zenrav1e_kernel_cancel_is_terminal_and_never_skips_frame() {
    use zenavif::media::{Av1EncodeSettings, Av1SessionError, Av1VideoBackend, Av1VideoEncoder};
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
    let color = Cicp::new(1, 13, 6, false);
    let s = Av1EncodeSettings::new(128, 128)
        .with_backend(Av1VideoBackend::Zenrav1e)
        .with_bit_depth(8)
        .with_subsampling(ChromaSubsampling::Yuv420)
        .with_siting(ChromaSiting::Left)
        .with_speed(10)
        .with_quantizer(100)
        .with_color(color)
        .with_threads(1);
    let enc_fmt = SampleEncoding::new(SampleType::U8, 8, 0).unwrap();
    let fmt = |role: PlaneRole| {
        let mut pf = PlaneFormat::new(role, enc_fmt.storage())
            .try_with_packing(enc_fmt.to_bit_packing().unwrap())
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
    let interp = Arc::new(
        FrameInterpretation::new(FrameGeometry::full(128, 128), layout.clone())
            .with_color(ColorClaim::new(None, Some(color), None)),
    );
    let make_frame = |pts_ticks: i64| {
        let y: Vec<u8> = (0..128 * 128)
            .map(|i| ((i as i64 * 11 + pts_ticks * 17) & 0xff) as u8)
            .collect();
        let planes = vec![
            PlaneBuf::from_samples(y, 128, 128, layout.planes()[0]).unwrap(),
            PlaneBuf::from_samples(vec![128u8; 64 * 64], 64, 64, layout.planes()[1]).unwrap(),
            PlaneBuf::from_samples(vec![128u8; 64 * 64], 64, 64, layout.planes()[2]).unwrap(),
        ];
        Frame::new(
            Arc::new(OwnedPlanes::new(planes)),
            Arc::clone(&interp),
            FrameTiming::at(Timestamp::new(pts_ticks, tb)).with_duration_ticks(1),
            Presentation::default(),
        )
    };

    let mut enc = Av1VideoEncoder::new(s, tb).unwrap();
    assert_eq!(
        enc.send(&make_frame(0), None).unwrap(),
        SendStatus::Accepted
    );
    assert_eq!(
        enc.send(&make_frame(1), None).unwrap(),
        SendStatus::Accepted
    );
    enc.end_input(None).unwrap();

    // Cancel inside zenrav1e's encode_frame via advance(1) during receive().
    let cancel_in_kernel = TrackingPulse::cancel_after_advances(1);
    assert!(matches!(
        enc.receive(Some(&cancel_in_kernel)),
        Err(SessionError::Cancelled(StopReason::Cancelled))
    ));

    // Retrying with a fresh uncancelled pulse must fail loudly as terminal rather
    // than silently skipping frame 0 or mismatching frame 1's queued timestamp.
    let retry_err = enc.receive(Some(&TrackingPulse::new())).unwrap_err();
    assert!(
        matches!(retry_err, SessionError::Codec(Av1SessionError::Encode(_))),
        "expected terminal Encode error after kernel cancel, got {retry_err:?}"
    );
    assert!(matches!(
        enc.send(&make_frame(2), None),
        Err(SessionError::Codec(Av1SessionError::Encode(_)))
    ));
    let _ = Receive::<zencodec_media::packet::Packet>::NeedInput;
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_decoder_send_cancellation_preserves_packet_and_av1c_prefix_for_retry() {
    use zenavif::media::{Av1EncodeSettings, Av1VideoBackend, Av1VideoDecoder, Av1VideoEncoder};
    use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat};
    use zencodec::time::{TimeBase, Timestamp};
    use zencodec_media::frame::{
        ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, PlaneRole,
        Presentation,
    };
    use zencodec_media::session::{
        CodecConfig, Receive, SendStatus, SessionError, VideoDecoder, VideoEncoder,
    };
    use zencodec_media::track::CodecId;
    use zenpixels::sample::{ChromaSiting, ChromaSubsampling, SampleEncoding};
    use zenpixels::{Cicp, SampleType};

    // Strip any inline sequence-header OBU and place av1C in CodecConfig.private so
    // decoding packet 0 strictly depends on preserving `this.prefix`.
    let tb = TimeBase::MILLIS;
    let color = Cicp::new(1, 13, 6, false);
    let s = Av1EncodeSettings::new(64, 64)
        .with_backend(Av1VideoBackend::Zenrav1e)
        .with_bit_depth(8)
        .with_subsampling(ChromaSubsampling::Yuv420)
        .with_siting(ChromaSiting::Left)
        .with_speed(10)
        .with_quantizer(100)
        .with_color(color)
        .with_threads(1);
    let enc_fmt = SampleEncoding::new(SampleType::U8, 8, 0).unwrap();
    let fmt = |role: PlaneRole| {
        let mut pf = PlaneFormat::new(role, enc_fmt.storage())
            .try_with_packing(enc_fmt.to_bit_packing().unwrap())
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
    let interp = Arc::new(
        FrameInterpretation::new(FrameGeometry::full(64, 64), layout.clone())
            .with_color(ColorClaim::new(None, Some(color), None)),
    );
    let planes = vec![
        PlaneBuf::from_samples(vec![100u8; 64 * 64], 64, 64, layout.planes()[0]).unwrap(),
        PlaneBuf::from_samples(vec![128u8; 32 * 32], 32, 32, layout.planes()[1]).unwrap(),
        PlaneBuf::from_samples(vec![128u8; 32 * 32], 32, 32, layout.planes()[2]).unwrap(),
    ];
    let frame = Frame::new(
        Arc::new(OwnedPlanes::new(planes)),
        interp,
        FrameTiming::at(Timestamp::new(0, tb)).with_duration_ticks(1),
        Presentation::default(),
    );
    let mut enc = Av1VideoEncoder::new(s, tb).unwrap();
    assert_eq!(enc.send(&frame, None).unwrap(), SendStatus::Accepted);
    enc.end_input(None).unwrap();
    let pkt = match enc.receive(None).unwrap() {
        Receive::Ready(p) => p,
        other => panic!("unexpected {other:?}"),
    };
    let raw_obus = pkt.bytes().to_vec();
    // Extract sequence header OBU into av1C configOBUs and keep only the frame OBU in packet!
    let mut seq_obu = Vec::new();
    let mut non_seq_obus = Vec::new();
    let mut pos = 0usize;
    while pos < raw_obus.len() {
        let hdr = raw_obus[pos];
        let obu_type = (hdr >> 3) & 0x0f;
        let has_ext = hdr & 0x04 != 0;
        let has_size = hdr & 0x02 != 0;
        assert!(has_size);
        let mut cur = pos + 1 + usize::from(has_ext);
        let mut size = 0usize;
        let mut shift = 0u32;
        loop {
            let b = raw_obus[cur];
            cur += 1;
            size |= usize::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        let end = cur + size;
        if obu_type == 1 {
            seq_obu.extend_from_slice(&raw_obus[pos..end]);
        } else if obu_type != 2 {
            non_seq_obus.extend_from_slice(&raw_obus[pos..end]);
        }
        pos = end;
    }
    assert!(!seq_obu.is_empty() && !non_seq_obus.is_empty());
    let mut av1c = vec![0x81, 0x04, 0x0c, 0x00];
    av1c.extend_from_slice(&seq_obu);
    let cfg = CodecConfig::new(CodecId::Av1, tb).with_private(Arc::from(av1c));

    // Trigger TimedOut only from `Pulse::set_total`, which rav1d invokes inside
    // `dec.send_packet(&mut p)` strictly AFTER `packet.take()` and `prefix.take()`.
    #[derive(Clone)]
    struct SetTotalTimedOutPulse {
        armed: Arc<std::sync::atomic::AtomicBool>,
        saw_set_total: Arc<std::sync::atomic::AtomicBool>,
        tripped: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Stop for SetTotalTimedOutPulse {
        fn check(&self) -> Result<(), StopReason> {
            if self.armed.load(Ordering::Acquire) && self.tripped.load(Ordering::Acquire) {
                Err(StopReason::TimedOut)
            } else {
                Ok(())
            }
        }
    }
    impl Report for SetTotalTimedOutPulse {
        fn advance(&self, _: u64) {}
    }
    impl Pulse for SetTotalTimedOutPulse {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            self.saw_set_total.store(true, Ordering::Release);
            if self.armed.load(Ordering::Acquire) {
                self.tripped.store(true, Ordering::Release);
            }
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let saw_set_total = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tripped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pulse = SetTotalTimedOutPulse {
        armed: Arc::clone(&armed),
        saw_set_total: Arc::clone(&saw_set_total),
        tripped: Arc::clone(&tripped),
    };
    let mut settings = rav1d_safe::Settings::default();
    settings.threads = 1;
    let mut dec = Av1VideoDecoder::with_settings(settings)
        .unwrap()
        .with_pulse(SharedPulse::new(pulse));
    dec.configure(&cfg, None).unwrap();

    let mut packet = zencodec_media::packet::Packet::from_vec(non_seq_obus.clone())
        .unwrap()
        .with_pts(Timestamp::new(0, tb))
        .with_duration_ticks(1);
    let send_err = dec.send(&mut packet, None).unwrap_err();
    assert!(
        saw_set_total.load(Ordering::Acquire),
        "rav1d must enter send_packet and call set_total after packet.take()"
    );
    assert!(matches!(
        send_err,
        SessionError::Cancelled(StopReason::TimedOut)
    ));
    assert!(
        !packet.is_taken(),
        "cancelled send must restore packet payload"
    );
    assert_eq!(packet.bytes(), non_seq_obus.as_slice());

    // Disarming stop without calling reset() must still refuse further calls on the damaged stream.
    armed.store(false, Ordering::Release);
    tripped.store(false, Ordering::Release);
    let retry_err = dec.send(&mut packet, None).unwrap_err();
    assert!(
        matches!(retry_err, SessionError::Codec(_)),
        "damaged rav1d stream after kernel cancellation must refuse send until reset(), got {retry_err:?}"
    );
    assert!(
        !packet.is_taken(),
        "refused send while needs_reset is set must leave packet untouched"
    );

    // After reset(), retrying the same restored packet must succeed with preserved av1C prefix.
    dec.reset(None).unwrap();
    assert_eq!(dec.send(&mut packet, None).unwrap(), SendStatus::Accepted);
    dec.end_input(None).unwrap();
    match dec.receive(None).unwrap() {
        Receive::Ready(f) => {
            assert_eq!(f.interpretation().geometry.coded_width, 64);
            assert_eq!(f.interpretation().geometry.coded_height, 64);
        }
        other => panic!("expected decoded frame after reset retry, got {other:?}"),
    }
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_sessions_preserve_timed_out_reason_from_codec_kernels() {
    use zenavif::media::{Av1EncodeSettings, Av1VideoBackend, Av1VideoDecoder, Av1VideoEncoder};
    use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat};
    use zencodec::time::{TimeBase, Timestamp};
    use zencodec_media::frame::{
        ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, PlaneRole,
        Presentation,
    };
    use zencodec_media::session::{Receive, SendStatus, SessionError, VideoDecoder, VideoEncoder};
    use zenpixels::sample::{ChromaSiting, ChromaSubsampling, SampleEncoding};
    use zenpixels::{Cicp, SampleType};

    #[derive(Clone)]
    struct TimedOutPulse {
        checks: Arc<AtomicUsize>,
        advances: Arc<AtomicU64>,
        cancel_after_advances: u64,
        allow_share: bool,
        sync: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }
    impl Stop for TimedOutPulse {
        fn check(&self) -> Result<(), StopReason> {
            self.checks.fetch_add(1, Ordering::Relaxed);
            if self.advances.load(Ordering::Relaxed) >= self.cancel_after_advances {
                let (lock, cv) = &*self.sync;
                let mut observed = lock.lock().unwrap();
                *observed = true;
                cv.notify_all();
                Err(StopReason::TimedOut)
            } else {
                Ok(())
            }
        }
    }
    impl Report for TimedOutPulse {
        fn advance(&self, n: u64) {
            let prev = self.advances.fetch_add(n, Ordering::Relaxed);
            if !self.allow_share && prev + n >= self.cancel_after_advances {
                // Wait deterministically for the relay watcher thread to observe
                // the TimedOut transition while zenrav1e is still in-kernel.
                let (lock, cv) = &*self.sync;
                let guard = lock.lock().unwrap();
                let (after, _) = cv
                    .wait_timeout_while(guard, std::time::Duration::from_secs(2), |done| !*done)
                    .unwrap();
                assert!(
                    *after,
                    "relay watcher did not poll TimedOutPulse after advance"
                );
            }
        }
    }
    impl ChildPulse for TimedOutPulse {
        fn finish(self: Box<Self>, _: Outcome) -> Result<(), PlanError> {
            Ok(())
        }
    }
    impl Pulse for TimedOutPulse {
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
            if self.allow_share {
                Ok(SharedPulse::new(self.clone()))
            } else {
                Err(PlanError::NotShareable)
            }
        }
    }

    let tb = TimeBase::MILLIS;
    let color = Cicp::new(1, 13, 6, false);
    let s = Av1EncodeSettings::new(128, 128)
        .with_backend(Av1VideoBackend::Zenrav1e)
        .with_bit_depth(8)
        .with_subsampling(ChromaSubsampling::Yuv420)
        .with_siting(ChromaSiting::Left)
        .with_speed(10)
        .with_quantizer(100)
        .with_color(color)
        .with_threads(1);
    let enc_fmt = SampleEncoding::new(SampleType::U8, 8, 0).unwrap();
    let fmt = |role: PlaneRole| {
        let mut pf = PlaneFormat::new(role, enc_fmt.storage())
            .try_with_packing(enc_fmt.to_bit_packing().unwrap())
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
    let interp = Arc::new(
        FrameInterpretation::new(FrameGeometry::full(128, 128), layout.clone())
            .with_color(ColorClaim::new(None, Some(color), None)),
    );
    let y: Vec<u8> = (0..128 * 128).map(|i| ((i * 11) & 0xff) as u8).collect();
    let frame = Frame::new(
        Arc::new(OwnedPlanes::new(vec![
            PlaneBuf::from_samples(y, 128, 128, layout.planes()[0]).unwrap(),
            PlaneBuf::from_samples(vec![128u8; 64 * 64], 64, 64, layout.planes()[1]).unwrap(),
            PlaneBuf::from_samples(vec![128u8; 64 * 64], 64, 64, layout.planes()[2]).unwrap(),
        ])),
        interp,
        FrameTiming::at(Timestamp::new(0, tb)).with_duration_ticks(1),
        Presentation::default(),
    );

    // 1. Produce a valid 128x128 stream for decoder testing below.
    let mut source = Av1VideoEncoder::new(s.clone(), tb).unwrap();
    assert_eq!(source.send(&frame, None).unwrap(), SendStatus::Accepted);
    source.end_input(None).unwrap();
    let pkt = match source.receive(None).unwrap() {
        Receive::Ready(p) => p,
        other => panic!("unexpected {other:?}"),
    };
    let dec_cfg = source.output_config().unwrap().clone();

    // 2a. Shareable call_pulse cancelling mid-kernel in zenrav1e preserves TimedOut.
    {
        let mut enc = Av1VideoEncoder::new(s.clone(), tb).unwrap();
        assert_eq!(enc.send(&frame, None).unwrap(), SendStatus::Accepted);
        enc.end_input(None).unwrap();
        let p = TimedOutPulse {
            checks: Arc::new(AtomicUsize::new(0)),
            advances: Arc::new(AtomicU64::new(0)),
            cancel_after_advances: 1,
            allow_share: true,
            sync: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
        };
        let res = enc.receive(Some(&p));
        assert!(
            matches!(res, Err(SessionError::Cancelled(StopReason::TimedOut))),
            "expected Cancelled(TimedOut) for zenrav1e (allow_share=true), got {res:?}"
        );
    }

    // 2b. Non-shareable call_pulse relayed via with_relayed_stop + SessionControl
    // also preserves StopReason::TimedOut inside zenrav1e.
    {
        let gate = Arc::new((Mutex::new((false, false)), std::sync::Condvar::new()));
        #[derive(Clone)]
        struct SessionGatePulse {
            gate: Arc<(Mutex<(bool, bool)>, std::sync::Condvar)>,
        }
        impl Stop for SessionGatePulse {
            fn check(&self) -> Result<(), StopReason> {
                Ok(())
            }
        }
        impl Report for SessionGatePulse {
            fn advance(&self, n: u64) {
                if n > 0 {
                    let (lock, cv) = &*self.gate;
                    let mut g = lock.lock().unwrap();
                    g.0 = true;
                    cv.notify_all();
                    let (after, _) = cv
                        .wait_timeout_while(g, std::time::Duration::from_secs(2), |s| !s.1)
                        .unwrap();
                    assert!(after.1, "relay watcher did not observe TimedOut in kernel");
                }
            }
        }
        impl ChildPulse for SessionGatePulse {
            fn finish(self: Box<Self>, _: Outcome) -> Result<(), PlanError> {
                Ok(())
            }
        }
        impl Pulse for SessionGatePulse {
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
        struct NonShareableTimedOut {
            gate: Arc<(Mutex<(bool, bool)>, std::sync::Condvar)>,
        }
        impl Stop for NonShareableTimedOut {
            fn check(&self) -> Result<(), StopReason> {
                let (lock, cv) = &*self.gate;
                let mut g = lock.lock().unwrap();
                if g.0 {
                    g.1 = true;
                    cv.notify_all();
                    Err(StopReason::TimedOut)
                } else {
                    Ok(())
                }
            }
        }
        impl Report for NonShareableTimedOut {
            fn advance(&self, _: u64) {}
        }
        impl Pulse for NonShareableTimedOut {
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

        let mut enc = Av1VideoEncoder::new(s, tb)
            .unwrap()
            .with_pulse(SharedPulse::new(SessionGatePulse {
                gate: Arc::clone(&gate),
            }));
        assert_eq!(enc.send(&frame, None).unwrap(), SendStatus::Accepted);
        enc.end_input(None).unwrap();
        let res = enc.receive(Some(&NonShareableTimedOut { gate }));
        assert!(
            matches!(res, Err(SessionError::Cancelled(StopReason::TimedOut))),
            "expected Cancelled(TimedOut) for zenrav1e (relayed), got {res:?}"
        );
    }

    // 3. rav1d kernel cancel via TimedOutPulse preserves StopReason::TimedOut.
    let mut settings = rav1d_safe::Settings::default();
    settings.threads = 1;
    let mut dec = Av1VideoDecoder::with_settings(settings).unwrap();
    dec.configure(&dec_cfg, None).unwrap();
    let mut pkt_copy = pkt;
    let dp = TimedOutPulse {
        checks: Arc::new(AtomicUsize::new(0)),
        advances: Arc::new(AtomicU64::new(0)),
        cancel_after_advances: 1,
        allow_share: true,
        sync: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
    };
    let dec_res = dec.send(&mut pkt_copy, Some(&dp));
    assert!(
        matches!(dec_res, Err(SessionError::Cancelled(StopReason::TimedOut))),
        "expected Cancelled(TimedOut) for rav1d, got {dec_res:?}"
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

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_decoder_frame_threaded_send_timed_out_survives_to_receive() {
    use std::sync::atomic::AtomicBool;
    use zenavif::media::{Av1EncodeSettings, Av1VideoBackend, Av1VideoDecoder, Av1VideoEncoder};
    use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat};
    use zencodec::time::{TimeBase, Timestamp};
    use zencodec_media::frame::{
        ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, PlaneRole,
        Presentation,
    };
    use zencodec_media::session::{Receive, SendStatus, SessionError, VideoDecoder, VideoEncoder};
    use zenpixels::sample::{ChromaSiting, ChromaSubsampling, SampleEncoding};
    use zenpixels::{Cicp, SampleType};

    let (w, h) = (128u32, 128u32);
    let tb = TimeBase::MILLIS;
    let color = Cicp::new(1, 1, 1, false);
    let s = Av1EncodeSettings::new(w, h)
        .with_bit_depth(8)
        .with_subsampling(ChromaSubsampling::Yuv420)
        .with_siting(ChromaSiting::Left)
        .with_color(color)
        .with_backend(Av1VideoBackend::Zenrav1e)
        .with_speed(8)
        .with_quantizer(100)
        .with_key_frame_interval(1)
        .with_threads(1);
    let mut enc = Av1VideoEncoder::new(s, tb).unwrap();
    let cfg = enc.output_config().unwrap().clone();
    let enc8 = SampleEncoding::new(SampleType::U8, 8, 0).unwrap();
    let fmt = |role: PlaneRole| {
        let mut pf = PlaneFormat::new(role, enc8.storage())
            .try_with_packing(enc8.to_bit_packing().unwrap())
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
    let interp = FrameInterpretation::new(FrameGeometry::full(w, h), layout.clone())
        .with_color(ColorClaim::new(None, Some(color), None));
    let y: Vec<u8> = (0..(w * h) as usize)
        .map(|i| ((i * 11) & 0xff) as u8)
        .collect();
    let planes = vec![
        PlaneBuf::from_samples(y, w, h, layout.planes()[0]).unwrap(),
        PlaneBuf::from_samples(
            vec![128u8; ((w / 2) * (h / 2)) as usize],
            w / 2,
            h / 2,
            layout.planes()[1],
        )
        .unwrap(),
        PlaneBuf::from_samples(
            vec![128u8; ((w / 2) * (h / 2)) as usize],
            w / 2,
            h / 2,
            layout.planes()[2],
        )
        .unwrap(),
    ];
    let frame = Frame::new(
        Arc::new(OwnedPlanes::new(planes)),
        Arc::new(interp),
        FrameTiming::at(Timestamp::new(0, tb)).with_duration_ticks(1),
        Presentation::default(),
    );
    assert_eq!(enc.send(&frame, None).unwrap(), SendStatus::Accepted);
    enc.end_input(None).unwrap();
    let pkt = loop {
        match enc.receive(None).unwrap() {
            Receive::Ready(p) => break p,
            Receive::NeedInput | Receive::Progress { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    };

    let pkt0 = pkt.clone();
    let mut pkt1 = pkt.clone().with_pts(Timestamp::new(1, tb));
    let mut pkt2 = pkt.with_pts(Timestamp::new(2, tb));

    // One-shot TimedOut pulse: parks fc[0] in `advance()` until `send(&mut pkt2)` reaches
    // its pre-submit check on `main_tid` (`in_pkt2 == true` && `pkt2_main_checks == 2`), then
    // wakes worker 0 right before `rav1d_submit_frame(&mut pkt2)` blocks waiting on `fc[0]`.
    // Worker 0 delivers `TimedOut` once inside `fc[0]`, `send(pkt2)` observes `fc[0]` finished
    // and returns `Accepted`, and `receive(Some(&fresh))` surfaces `Cancelled(TimedOut)`.
    let main_tid = std::thread::current().id();
    let in_pkt2 = Arc::new(AtomicBool::new(false));
    let pkt2_main_checks = Arc::new(AtomicUsize::new(0));
    type ArmSync = Arc<(Mutex<bool>, std::sync::Condvar)>;
    let arm_sync: ArmSync = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    #[derive(Clone)]
    struct OneShotWorkerTimeout {
        main_tid: std::thread::ThreadId,
        in_pkt2: Arc<AtomicBool>,
        pkt2_main_checks: Arc<AtomicUsize>,
        arm_sync: ArmSync,
        delivered: Arc<AtomicBool>,
    }
    impl Stop for OneShotWorkerTimeout {
        fn check(&self) -> Result<(), StopReason> {
            if std::thread::current().id() == self.main_tid {
                if self.in_pkt2.load(Ordering::Acquire) {
                    let n = self.pkt2_main_checks.fetch_add(1, Ordering::AcqRel) + 1;
                    if n == 2 {
                        let (lock, cv) = &*self.arm_sync;
                        let mut g = lock.lock().unwrap();
                        *g = true;
                        cv.notify_all();
                    }
                }
                return Ok(());
            }
            if *self.arm_sync.0.lock().unwrap() && !self.delivered.swap(true, Ordering::AcqRel) {
                return Err(StopReason::TimedOut);
            }
            Ok(())
        }
    }
    impl Report for OneShotWorkerTimeout {
        fn advance(&self, _: u64) {
            let (lock, cv) = &*self.arm_sync;
            let g = lock.lock().unwrap();
            if *g {
                return;
            }
            let (after, _) = cv
                .wait_timeout_while(g, std::time::Duration::from_secs(2), |armed| !*armed)
                .unwrap();
            assert!(*after, "pkt2 never armed OneShotWorkerTimeout");
        }
    }
    impl Pulse for OneShotWorkerTimeout {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    let delivered = Arc::new(AtomicBool::new(false));
    let one_shot = OneShotWorkerTimeout {
        main_tid,
        in_pkt2: Arc::clone(&in_pkt2),
        pkt2_main_checks,
        arm_sync: Arc::clone(&arm_sync),
        delivered: Arc::clone(&delivered),
    };
    let mut settings = rav1d_safe::Settings::default();
    settings.threads = 2;
    settings.max_frame_delay = 2;
    let mut dec = Av1VideoDecoder::with_settings(settings)
        .unwrap()
        .with_pulse(SharedPulse::new(one_shot));
    dec.configure(&cfg, None).unwrap();

    let mut pkt0_copy = pkt0;
    assert_eq!(
        dec.send(&mut pkt0_copy, None).unwrap(),
        SendStatus::Accepted,
        "frame-threaded rav1d send with max_frame_delay=2 must return Accepted"
    );
    assert_eq!(
        dec.send(&mut pkt1, None).unwrap(),
        SendStatus::Accepted,
        "second frame-threaded send must fill fc[1]"
    );
    // Sending pkt2 arms `OneShotWorkerTimeout` right before `send_packet` and waits
    // synchronously inside `rav1d_submit_frame` until `fc[0]` finishes with its latched `TimedOut`.
    in_pkt2.store(true, Ordering::Release);
    let third_res = dec.send(&mut pkt2, None);
    assert!(
        delivered.load(Ordering::Acquire),
        "expected fc[0] worker to consume OneShotWorkerTimeout before pkt2 submit finished"
    );
    let fresh = TrackingPulse::new();
    let err = match third_res {
        Ok(SendStatus::Accepted | SendStatus::ReceivePending) => dec
            .receive(Some(&fresh))
            .expect_err("frame-threaded TimedOut from send must surface in receive"),
        Ok(other) => panic!("unexpected SendStatus {other:?}"),
        Err(e) => e,
    };
    assert!(
        matches!(err, SessionError::Cancelled(StopReason::TimedOut)),
        "expected Cancelled(TimedOut) across send->receive boundary, got {err:?}"
    );
}

#[cfg(all(feature = "media", feature = "media-encode"))]
fn encode_test_av1_packet_and_cfg(
    w: u32,
    h: u32,
) -> (
    zencodec_media::session::CodecConfig,
    zencodec_media::packet::Packet,
    zencodec::time::TimeBase,
) {
    use zenavif::media::{Av1EncodeSettings, Av1VideoBackend, Av1VideoEncoder};
    use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat};
    use zencodec::time::{TimeBase, Timestamp};
    use zencodec_media::frame::{
        ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, PlaneRole,
        Presentation,
    };
    use zencodec_media::session::{Receive, SendStatus, VideoEncoder};
    use zenpixels::sample::{ChromaSiting, ChromaSubsampling, SampleEncoding};
    use zenpixels::{Cicp, SampleType};

    let tb = TimeBase::MILLIS;
    let color = Cicp::new(1, 1, 1, false);
    let s = Av1EncodeSettings::new(w, h)
        .with_bit_depth(8)
        .with_subsampling(ChromaSubsampling::Yuv420)
        .with_siting(ChromaSiting::Left)
        .with_color(color)
        .with_backend(Av1VideoBackend::Zenrav1e)
        .with_speed(8)
        .with_quantizer(100)
        .with_key_frame_interval(1)
        .with_threads(1);
    let mut enc = Av1VideoEncoder::new(s, tb).unwrap();
    let cfg = enc.output_config().unwrap().clone();
    let enc8 = SampleEncoding::new(SampleType::U8, 8, 0).unwrap();
    let fmt = |role: PlaneRole| {
        let mut pf = PlaneFormat::new(role, enc8.storage())
            .try_with_packing(enc8.to_bit_packing().unwrap())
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
    let interp = FrameInterpretation::new(FrameGeometry::full(w, h), layout.clone())
        .with_color(ColorClaim::new(None, Some(color), None));
    let y: Vec<u8> = (0..(w * h) as usize)
        .map(|i| ((i * 11) & 0xff) as u8)
        .collect();
    let planes = vec![
        PlaneBuf::from_samples(y, w, h, layout.planes()[0]).unwrap(),
        PlaneBuf::from_samples(
            vec![128u8; ((w / 2) * (h / 2)) as usize],
            w / 2,
            h / 2,
            layout.planes()[1],
        )
        .unwrap(),
        PlaneBuf::from_samples(
            vec![128u8; ((w / 2) * (h / 2)) as usize],
            w / 2,
            h / 2,
            layout.planes()[2],
        )
        .unwrap(),
    ];
    let frame = Frame::new(
        Arc::new(OwnedPlanes::new(planes)),
        Arc::new(interp),
        FrameTiming::at(Timestamp::new(0, tb)).with_duration_ticks(1),
        Presentation::default(),
    );
    assert_eq!(enc.send(&frame, None).unwrap(), SendStatus::Accepted);
    enc.end_input(None).unwrap();
    let pkt = loop {
        match enc.receive(None).unwrap() {
            Receive::Ready(p) => break p,
            Receive::NeedInput | Receive::Progress { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    (cfg, pkt, tb)
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_decoder_send_none_restores_packet_on_session_owned_cancel() {
    use std::sync::atomic::AtomicBool;
    use zenavif::media::Av1VideoDecoder;
    use zencodec_media::session::{Receive, SendStatus, SessionError, VideoDecoder};

    let (cfg, mut pkt, _) = encode_test_av1_packet_and_cfg(256, 256);
    let orig_bytes = pkt.bytes().to_vec();

    // Session-owned pulse that trips with TimedOut on the first SB-row progress check inside
    // synchronous single-threaded rav1d decode (`threads = 1`), then stops tripping after reset.
    #[derive(Clone)]
    struct KernelTimeoutOnce {
        armed: Arc<AtomicBool>,
        tripped: Arc<AtomicBool>,
    }
    impl Stop for KernelTimeoutOnce {
        fn check(&self) -> Result<(), StopReason> {
            if self.armed.load(Ordering::Acquire) && !self.tripped.swap(true, Ordering::AcqRel) {
                return Err(StopReason::TimedOut);
            }
            Ok(())
        }
    }
    impl Report for KernelTimeoutOnce {
        fn advance(&self, _: u64) {
            self.armed.store(true, Ordering::Release);
        }
    }
    impl Pulse for KernelTimeoutOnce {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    let mut settings = rav1d_safe::Settings::default();
    settings.threads = 1;
    let mut dec = Av1VideoDecoder::with_settings(settings)
        .unwrap()
        .with_pulse(SharedPulse::new(KernelTimeoutOnce {
            armed: Arc::new(AtomicBool::new(false)),
            tripped: Arc::new(AtomicBool::new(false)),
        }));
    dec.configure(&cfg, None).unwrap();

    let err = dec
        .send(&mut pkt, None)
        .expect_err("expected synchronous in-kernel TimedOut during send(None)");
    assert!(
        matches!(err, SessionError::Cancelled(StopReason::TimedOut)),
        "got {err:?}"
    );
    assert!(
        !pkt.is_taken(),
        "packet must be restored on in-kernel cancel"
    );
    assert_eq!(pkt.bytes(), orig_bytes.as_slice());

    // Without reset(), further send() must refuse (`needs_reset = true`) and preserve `pkt`.
    let mut pkt_probe = pkt.clone();
    assert!(dec.send(&mut pkt_probe, None).is_err());
    assert_eq!(pkt_probe.bytes(), orig_bytes.as_slice());

    dec.reset(None).unwrap();
    assert_eq!(dec.send(&mut pkt, None).unwrap(), SendStatus::Accepted);
    dec.end_input(None).unwrap();
    let got_frame = loop {
        match dec.receive(None).unwrap() {
            Receive::Ready(_) => break true,
            Receive::NeedInput | Receive::Progress { .. } => {}
            Receive::EndOfStream => break false,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(
        got_frame,
        "decoded frame must succeed after reset and retry"
    );
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_decoder_stale_call_stop_rejected_after_guard_drops() {
    use std::sync::Condvar;
    use std::sync::atomic::AtomicBool;
    use zenavif::media::Av1VideoDecoder;
    use zencodec_media::session::{Receive, SendStatus, VideoDecoder};

    let (cfg, mut pkt0, tb) = encode_test_av1_packet_and_cfg(256, 256);
    let mut pkt1 = pkt0.clone().with_pts(zencodec::time::Timestamp::new(1, tb));

    // (call1_installed, worker_in_check, call1_exited, worker_returned_err)
    type SyncState = Arc<(Mutex<(bool, bool, bool, bool)>, Condvar)>;
    let sync: SyncState = Arc::new((Mutex::new((false, false, false, false)), Condvar::new()));
    let main_tid = std::thread::current().id();

    #[derive(Clone)]
    struct ReportOnlyGatePulse {
        sync: SyncState,
        total_calls: Arc<AtomicUsize>,
    }
    impl Stop for ReportOnlyGatePulse {
        fn check(&self) -> Result<(), StopReason> {
            Ok(())
        }
        fn may_stop(&self) -> bool {
            false
        }
    }
    impl Report for ReportOnlyGatePulse {
        fn advance(&self, _: u64) {
            let (lock, cv) = &*self.sync;
            let guard = lock.lock().unwrap();
            if guard.0 {
                return;
            }
            let (after, _) = cv
                .wait_timeout_while(guard, std::time::Duration::from_secs(2), |s| !s.0)
                .unwrap();
            assert!(after.0, "call1 never became active");
        }
    }
    impl Pulse for ReportOnlyGatePulse {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            // Call 1 is pkt0; Call 2 is pkt1 inside `dec.send(&mut pkt1, Some(&call1))`
            // AFTER `SessionView` (wrapping `call1`) is installed on `dec`.
            if self.total_calls.fetch_add(1, Ordering::AcqRel) + 1 == 2 {
                let (lock, cv) = &*self.sync;
                let mut g = lock.lock().unwrap();
                if !g.0 {
                    g.0 = true;
                    cv.notify_all();
                    let (after, _) = cv
                        .wait_timeout_while(g, std::time::Duration::from_secs(2), |s| !s.1)
                        .unwrap();
                    assert!(after.1, "worker never entered call1 check");
                }
            }
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    #[derive(Clone)]
    struct StaleWorkerParkPulse {
        sync: SyncState,
        main_tid: std::thread::ThreadId,
        parked_once: Arc<AtomicBool>,
    }
    impl Stop for StaleWorkerParkPulse {
        fn check(&self) -> Result<(), StopReason> {
            if std::thread::current().id() == self.main_tid {
                return Ok(());
            }
            if !self.parked_once.swap(true, Ordering::AcqRel) {
                let (lock, cv) = &*self.sync;
                let mut g = lock.lock().unwrap();
                g.1 = true;
                cv.notify_all();
                let (mut after, _) = cv
                    .wait_timeout_while(g, std::time::Duration::from_secs(2), |s| !s.2)
                    .unwrap();
                assert!(after.2, "call1 never exited while worker parked");
                after.3 = true;
                cv.notify_all();
                return Err(StopReason::TimedOut);
            }
            Ok(())
        }
    }
    impl Report for StaleWorkerParkPulse {
        fn advance(&self, _: u64) {}
    }
    impl Pulse for StaleWorkerParkPulse {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    let mut settings = rav1d_safe::Settings::default();
    settings.threads = 2;
    settings.max_frame_delay = 2;
    let mut dec = Av1VideoDecoder::with_settings(settings)
        .unwrap()
        .with_pulse(SharedPulse::new(ReportOnlyGatePulse {
            sync: Arc::clone(&sync),
            total_calls: Arc::new(AtomicUsize::new(0)),
        }));
    dec.configure(&cfg, None).unwrap();
    assert_eq!(dec.send(&mut pkt0, None).unwrap(), SendStatus::Accepted);

    let call1 = StaleWorkerParkPulse {
        sync: Arc::clone(&sync),
        main_tid,
        parked_once: Arc::new(AtomicBool::new(false)),
    };
    assert_eq!(
        dec.send(&mut pkt1, Some(&call1)).unwrap(),
        SendStatus::Accepted
    );

    {
        let (lock, cv) = &*sync;
        let mut g = lock.lock().unwrap();
        g.2 = true;
        cv.notify_all();
        let (after, _) = cv
            .wait_timeout_while(g, std::time::Duration::from_secs(2), |s| !s.3)
            .unwrap();
        assert!(
            after.3,
            "stale worker never returned TimedOut after call1 exited"
        );
    }

    dec.end_input(None).unwrap();
    let mut ready_count = 0usize;
    loop {
        match dec.receive(None).unwrap() {
            Receive::Ready(_) => ready_count += 1,
            Receive::NeedInput | Receive::Progress { .. } => {}
            Receive::EndOfStream => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(
        ready_count, 2,
        "stale call1 TimedOut must be ignored by rav1d"
    );
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_decoder_stale_replaced_pulse_timeout_never_masks_later_cancel() {
    use std::sync::Condvar;
    use std::sync::atomic::AtomicBool;
    use zenavif::media::Av1VideoDecoder;
    use zencodec_media::session::{Receive, SendStatus, SessionError, VideoDecoder};

    let (cfg, mut pkt0, tb) = encode_test_av1_packet_and_cfg(256, 256);
    let mut pkt1 = pkt0.clone().with_pts(zencodec::time::Timestamp::new(1, tb));
    let mut pkt2 = pkt0.clone().with_pts(zencodec::time::Timestamp::new(2, tb));
    let mut pkt3 = pkt0.clone().with_pts(zencodec::time::Timestamp::new(3, tb));
    let mut pkt4 = pkt0.clone().with_pts(zencodec::time::Timestamp::new(4, tb));
    let mut pkt5 = pkt0.clone().with_pts(zencodec::time::Timestamp::new(5, tb));

    // Exercise the temporary `RecordingPulse` path (NO `SessionControl`).
    // Call 0 (`pkt0`) installs `HoldAdvancePulse` so worker 0 parks in `advance()` after SB row 0.
    // Call 1 (`pkt1`) installs `StaleTimeoutCallPulse`, signals `call1_installed`, waits until
    // worker 0 enters `StaleTimeoutCallPulse::check()`, then exits Call 1 (replacing RecordingPulse
    // with `None` and bumping rav1d's `pulse_gen`). Worker 0 wakes, returns `Err(TimedOut)` into the
    // orphaned `Arc<AtomicU8>`, and rav1d ignores the stale generation. Call 2 then triggers a real
    // `Cancelled` stop and must surface `Cancelled`, never the orphaned `TimedOut`.
    type SyncState = Arc<(Mutex<(bool, bool, bool, bool)>, Condvar)>;
    let sync: SyncState = Arc::new((Mutex::new((false, false, false, false)), Condvar::new()));
    let main_tid = std::thread::current().id();

    #[derive(Clone)]
    struct HoldAdvancePulse {
        sync: SyncState,
    }
    impl Stop for HoldAdvancePulse {
        fn check(&self) -> Result<(), StopReason> {
            Ok(())
        }
    }
    impl Report for HoldAdvancePulse {
        fn advance(&self, _: u64) {
            let (lock, cv) = &*self.sync;
            let guard = lock.lock().unwrap();
            if guard.0 {
                return;
            }
            let (after, _) = cv
                .wait_timeout_while(guard, std::time::Duration::from_secs(2), |s| !s.0)
                .unwrap();
            assert!(after.0, "call1 RecordingPulse never became active");
        }
    }
    impl Pulse for HoldAdvancePulse {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    #[derive(Clone)]
    struct StaleTimeoutCallPulse {
        sync: SyncState,
        main_tid: std::thread::ThreadId,
        parked_once: Arc<AtomicBool>,
    }
    impl Stop for StaleTimeoutCallPulse {
        fn check(&self) -> Result<(), StopReason> {
            if std::thread::current().id() == self.main_tid {
                return Ok(());
            }
            if !self.parked_once.swap(true, Ordering::AcqRel) {
                let (lock, cv) = &*self.sync;
                let mut g = lock.lock().unwrap();
                g.1 = true;
                cv.notify_all();
                let (mut after, _) = cv
                    .wait_timeout_while(g, std::time::Duration::from_secs(2), |s| !s.2)
                    .unwrap();
                assert!(after.2, "call1 RecordingPulse never exited");
                after.3 = true;
                cv.notify_all();
                return Err(StopReason::TimedOut);
            }
            Ok(())
        }
    }
    impl Report for StaleTimeoutCallPulse {
        fn advance(&self, _: u64) {}
    }
    impl Pulse for StaleTimeoutCallPulse {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            let (lock, cv) = &*self.sync;
            let mut g = lock.lock().unwrap();
            if !g.0 {
                g.0 = true;
                cv.notify_all();
                let (after, _) = cv
                    .wait_timeout_while(g, std::time::Duration::from_secs(2), |s| !s.1)
                    .unwrap();
                assert!(after.1, "worker never entered StaleTimeoutCallPulse::check");
            }
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    let mut settings = rav1d_safe::Settings::default();
    settings.threads = 2;
    settings.max_frame_delay = 2;
    let mut dec = Av1VideoDecoder::with_settings(settings).unwrap();
    dec.configure(&cfg, None).unwrap();

    let hold = HoldAdvancePulse {
        sync: Arc::clone(&sync),
    };
    assert_eq!(
        dec.send(&mut pkt0, Some(&hold)).unwrap(),
        SendStatus::Accepted
    );

    let stale = StaleTimeoutCallPulse {
        sync: Arc::clone(&sync),
        main_tid,
        parked_once: Arc::new(AtomicBool::new(false)),
    };
    assert_eq!(
        dec.send(&mut pkt1, Some(&stale)).unwrap(),
        SendStatus::Accepted
    );

    {
        let (lock, cv) = &*sync;
        let mut g = lock.lock().unwrap();
        g.2 = true;
        cv.notify_all();
        let (after, _) = cv
            .wait_timeout_while(g, std::time::Duration::from_secs(2), |s| !s.3)
            .unwrap();
        assert!(after.3, "worker never returned TimedOut after call1 exited");
    }

    // Send pkt2 on the same un-reset stream: with max_frame_delay=2, rav1d_submit_frame
    // synchronously waits for fc[0] (pkt0) to finish, proving worker 0 finished past
    // check() and rav1d rejected Call 1's stale generation.
    assert_eq!(dec.send(&mut pkt2, None).unwrap(), SendStatus::Accepted);
    let first_frame = loop {
        match dec.receive(None).unwrap() {
            Receive::Ready(f) => break f,
            Receive::NeedInput | Receive::Progress { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    assert_eq!(first_frame.interpretation().geometry.coded_width, 256);

    // Without calling `dec.reset()`, synchronize a worker inside `rav1d` so Call 2 stays
    // installed on `dec` until the worker polls cancellation:
    //  - `pkt3` goes to `fc[1]` and parks in `HoldAdvance2::advance()` waiting on `call2_live`.
    //    Draining `receive(None)` collects `pkt1`.
    //  - `pkt4` goes to `fc[0]`, leaving `next == 1` (`fc[1]`). Draining `receive(None)` collects `pkt2`.
    //  - `send(&mut pkt5, Some(&cancel_call2))` installs `cancel_call2`, wakes `HoldAdvance2`
    //    on main_tid check #2, and blocks in `rav1d_submit_frame` waiting on `fc[1]` while
    //    `cancel_call2` stays live, so `pkt3` MUST poll and latch `StopReason::Cancelled`.
    let call2_live: Arc<(Mutex<bool>, Condvar)> = Arc::new((Mutex::new(false), Condvar::new()));
    let worker_cancelled = Arc::new(AtomicBool::new(false));

    #[derive(Clone)]
    struct HoldAdvance2 {
        call2_live: Arc<(Mutex<bool>, Condvar)>,
    }
    impl Stop for HoldAdvance2 {
        fn check(&self) -> Result<(), StopReason> {
            Ok(())
        }
    }
    impl Report for HoldAdvance2 {
        fn advance(&self, _: u64) {
            let (lock, cv) = &*self.call2_live;
            let guard = lock.lock().unwrap();
            if *guard {
                return;
            }
            let (after, _) = cv
                .wait_timeout_while(guard, std::time::Duration::from_secs(2), |ready| !*ready)
                .unwrap();
            assert!(*after, "Call 2 cancel_call2 never became active");
        }
    }
    impl Pulse for HoldAdvance2 {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    #[derive(Clone)]
    struct WorkerCancelPulse {
        main_tid: std::thread::ThreadId,
        main_checks: Arc<AtomicUsize>,
        call2_live: Arc<(Mutex<bool>, Condvar)>,
        worker_cancelled: Arc<AtomicBool>,
    }
    impl Stop for WorkerCancelPulse {
        fn check(&self) -> Result<(), StopReason> {
            if std::thread::current().id() == self.main_tid {
                if self.main_checks.fetch_add(1, Ordering::AcqRel) + 1 == 2 {
                    let (lock, cv) = &*self.call2_live;
                    let mut g = lock.lock().unwrap();
                    *g = true;
                    cv.notify_all();
                }
                return Ok(());
            }
            self.worker_cancelled.store(true, Ordering::Release);
            Err(StopReason::Cancelled)
        }
    }
    impl Report for WorkerCancelPulse {
        fn advance(&self, _: u64) {}
    }
    impl Pulse for WorkerCancelPulse {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    assert_eq!(
        dec.send(
            &mut pkt3,
            Some(&HoldAdvance2 {
                call2_live: Arc::clone(&call2_live),
            })
        )
        .unwrap(),
        SendStatus::Accepted
    );
    assert!(matches!(dec.receive(None).unwrap(), Receive::Ready(_)));

    assert_eq!(dec.send(&mut pkt4, None).unwrap(), SendStatus::Accepted);
    assert!(matches!(dec.receive(None).unwrap(), Receive::Ready(_)));

    let cancel_call2 = WorkerCancelPulse {
        main_tid,
        main_checks: Arc::new(AtomicUsize::new(0)),
        call2_live: Arc::clone(&call2_live),
        worker_cancelled: Arc::clone(&worker_cancelled),
    };
    let send5 = dec.send(&mut pkt5, Some(&cancel_call2));
    assert!(
        worker_cancelled.load(Ordering::Acquire),
        "worker must observe Call 2 cancellation while send(&mut pkt5) holds pulse active"
    );
    let res = match send5 {
        Ok(SendStatus::Accepted | SendStatus::ReceivePending) => (|| {
            dec.end_input(Some(&cancel_call2))?;
            loop {
                match dec.receive(Some(&cancel_call2))? {
                    Receive::Ready(_) | Receive::NeedInput | Receive::Progress { .. } => {}
                    Receive::EndOfStream => break Ok(()),
                    _ => {}
                }
            }
        })(),
        Ok(other) => panic!("unexpected {other:?}"),
        Err(e) => Err(e),
    };
    assert!(
        matches!(res, Err(SessionError::Cancelled(StopReason::Cancelled))),
        "expected genuine Cancelled (never stale TimedOut), got {res:?}"
    );
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_decoder_send_call_pulse_timeout_preserved_for_receive_none() {
    use std::sync::Condvar;
    use std::sync::atomic::AtomicBool;
    use zenavif::media::Av1VideoDecoder;
    use zencodec_media::session::{SendStatus, SessionError, VideoDecoder};

    let (cfg, mut pkt0, tb) = encode_test_av1_packet_and_cfg(256, 256);
    let mut pkt1 = pkt0.clone().with_pts(zencodec::time::Timestamp::new(1, tb));
    let mut pkt2 = pkt0.clone().with_pts(zencodec::time::Timestamp::new(2, tb));

    type SyncState = Arc<(Mutex<bool>, Condvar)>;
    let call_live: SyncState = Arc::new((Mutex::new(false), Condvar::new()));
    let main_tid = std::thread::current().id();
    let delivered = Arc::new(AtomicBool::new(false));

    // Installed on Call 0 (`pkt0`): worker 0 completes SB row 0 and pauses in `advance`
    // until `pkt2` installs its `call_pulse`.
    #[derive(Clone)]
    struct HoldAdvancePulse {
        call_live: SyncState,
    }
    impl Stop for HoldAdvancePulse {
        fn check(&self) -> Result<(), StopReason> {
            Ok(())
        }
    }
    impl Report for HoldAdvancePulse {
        fn advance(&self, _: u64) {
            let (lock, cv) = &*self.call_live;
            let guard = lock.lock().unwrap();
            if *guard {
                return;
            }
            let (after, _) = cv
                .wait_timeout_while(guard, std::time::Duration::from_secs(2), |ready| !*ready)
                .unwrap();
            assert!(*after, "pkt2 call pulse never became active");
        }
    }
    impl Pulse for HoldAdvancePulse {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    // One-shot TimedOut per-call pulse for `send(&mut pkt2)`: check #2 (post-install on main_tid)
    // wakes worker 0; worker 0 (thread != main_tid) receives Err(TimedOut) ONCE while `send`
    // waits on `fc[0]` in `rav1d_submit_frame`. `Guard::drop` must snapshot `TimedOut` after
    // bumping `pulse_gen` so `receive(None)` returns `Cancelled(TimedOut)`.
    #[derive(Clone)]
    struct OneShotCallTimeoutPulse {
        call_live: SyncState,
        main_tid: std::thread::ThreadId,
        main_checks: Arc<AtomicUsize>,
        delivered: Arc<AtomicBool>,
    }
    impl Stop for OneShotCallTimeoutPulse {
        fn check(&self) -> Result<(), StopReason> {
            if std::thread::current().id() == self.main_tid {
                let n = self.main_checks.fetch_add(1, Ordering::AcqRel) + 1;
                if n == 2 {
                    let (lock, cv) = &*self.call_live;
                    let mut g = lock.lock().unwrap();
                    *g = true;
                    cv.notify_all();
                }
                return Ok(());
            }
            self.delivered.store(true, Ordering::Release);
            Err(StopReason::TimedOut)
        }
    }
    impl Report for OneShotCallTimeoutPulse {
        fn advance(&self, _: u64) {}
    }
    impl Pulse for OneShotCallTimeoutPulse {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    let mut settings = rav1d_safe::Settings::default();
    settings.threads = 2;
    settings.max_frame_delay = 2;
    let mut dec = Av1VideoDecoder::with_settings(settings).unwrap();
    dec.configure(&cfg, None).unwrap();

    assert_eq!(
        dec.send(
            &mut pkt0,
            Some(&HoldAdvancePulse {
                call_live: Arc::clone(&call_live),
            })
        )
        .unwrap(),
        SendStatus::Accepted
    );
    assert_eq!(dec.send(&mut pkt1, None).unwrap(), SendStatus::Accepted);

    let call_pulse = OneShotCallTimeoutPulse {
        call_live: Arc::clone(&call_live),
        main_tid,
        main_checks: Arc::new(AtomicUsize::new(0)),
        delivered: Arc::clone(&delivered),
    };
    let send2 = dec.send(&mut pkt2, Some(&call_pulse));
    assert!(
        delivered.load(Ordering::Acquire),
        "expected fc[0] worker to consume OneShotCallTimeoutPulse while send(pkt2) waited"
    );
    let err = match send2 {
        Ok(SendStatus::Accepted | SendStatus::ReceivePending) => dec.receive(None).expect_err(
            "snapshot from Guard::drop must preserve call-view TimedOut for receive(None)",
        ),
        Ok(other) => panic!("unexpected {other:?}"),
        Err(e) => e,
    };
    assert!(
        matches!(err, SessionError::Cancelled(StopReason::TimedOut)),
        "expected Cancelled(TimedOut), got {err:?}"
    );
}

#[cfg(all(feature = "media", feature = "media-encode"))]
#[test]
fn media_decoder_owned_oneshot_timeout_survives_concurrent_view_swap() {
    use std::sync::Condvar;
    use std::sync::atomic::AtomicBool;
    use zenavif::media::Av1VideoDecoder;
    use zencodec_media::session::{Receive, SendStatus, SessionError, VideoDecoder};

    let (cfg, pkt0, _) = encode_test_av1_packet_and_cfg(256, 256);
    let mut pkt0_first = pkt0.clone();
    let mut pkt0_retry = pkt0;

    // (worker_in_check, swap_done, worker_returned_timeout)
    type SyncState = Arc<(Mutex<(bool, bool, bool)>, Condvar)>;
    let sync: SyncState = Arc::new((Mutex::new((false, false, false)), Condvar::new()));
    let main_tid = std::thread::current().id();
    let tripped = Arc::new(AtomicBool::new(false));

    #[derive(Clone)]
    struct OwnedOneShotSwapRacePulse {
        sync: SyncState,
        main_tid: std::thread::ThreadId,
        tripped: Arc<AtomicBool>,
    }
    impl Stop for OwnedOneShotSwapRacePulse {
        fn check(&self) -> Result<(), StopReason> {
            if std::thread::current().id() == self.main_tid {
                return Ok(());
            }
            if !self.tripped.swap(true, Ordering::AcqRel) {
                let (lock, cv) = &*self.sync;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                let (mut after, _) = cv
                    .wait_timeout_while(g, std::time::Duration::from_secs(2), |s| !s.1)
                    .unwrap();
                assert!(after.1, "concurrent view swap never finished");
                after.2 = true;
                cv.notify_all();
                return Err(StopReason::TimedOut);
            }
            Ok(())
        }
    }
    impl Report for OwnedOneShotSwapRacePulse {
        fn advance(&self, _: u64) {}
    }
    impl Pulse for OwnedOneShotSwapRacePulse {
        fn split(&self, _: Execution, _: &[PhaseSpec<'_>]) -> Result<Vec<Child<'_>>, PlanError> {
            Err(PlanError::NotShareable)
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    let mut settings = rav1d_safe::Settings::default();
    settings.threads = 2;
    settings.max_frame_delay = 2;
    let mut dec = Av1VideoDecoder::with_settings(settings)
        .unwrap()
        .with_pulse(SharedPulse::new(OwnedOneShotSwapRacePulse {
            sync: Arc::clone(&sync),
            main_tid,
            tripped: Arc::clone(&tripped),
        }));
    dec.configure(&cfg, None).unwrap();
    assert_eq!(
        dec.send(&mut pkt0_first, None).unwrap(),
        SendStatus::Accepted
    );

    {
        let (lock, cv) = &*sync;
        let g = lock.lock().unwrap();
        let (after, _) = cv
            .wait_timeout_while(g, std::time::Duration::from_secs(2), |s| !s.0)
            .unwrap();
        assert!(after.0, "worker never entered owned one-shot check()");
    }

    // Swap session view G0 -> G1 -> G2 while worker 0 is paused inside check().
    let harmless_call = TrackingPulse::new();
    let _ = harmless_call.check();
    dec.configure(&cfg, Some(&harmless_call)).unwrap();

    {
        let (lock, cv) = &*sync;
        let mut g = lock.lock().unwrap();
        g.1 = true;
        cv.notify_all();
        let (after, _) = cv
            .wait_timeout_while(g, std::time::Duration::from_secs(2), |s| !s.2)
            .unwrap();
        assert!(
            after.2,
            "worker never returned TimedOut after concurrent swap"
        );
    }

    // SessionControlInner::session_latched_stop must still surface TimedOut on G2.
    let err_end = dec
        .end_input(None)
        .expect_err("latched session one-shot TimedOut must surface across concurrent view swap");
    assert!(
        matches!(err_end, SessionError::Cancelled(StopReason::TimedOut)),
        "expected Cancelled(TimedOut) on end_input, got {err_end:?}"
    );
    let err_recv = dec
        .receive(None)
        .expect_err("latched session one-shot TimedOut must surface on receive");
    assert!(
        matches!(err_recv, SessionError::Cancelled(StopReason::TimedOut)),
        "expected Cancelled(TimedOut) on receive, got {err_recv:?}"
    );

    // reset() ignores pre-reset session_latched_stop when the live one-shot now returns Ok(()),
    // clears the latch, and allows decoding a fresh stream cleanly.
    dec.reset(None).unwrap();
    assert_eq!(
        dec.send(&mut pkt0_retry, None).unwrap(),
        SendStatus::Accepted
    );
    dec.end_input(None).unwrap();
    let got_frame = loop {
        match dec.receive(None).unwrap() {
            Receive::Ready(_) => break true,
            Receive::NeedInput | Receive::Progress { .. } => {}
            Receive::EndOfStream => break false,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(
        got_frame,
        "reset must clear session_latched_stop and allow retry"
    );
}

#[cfg(all(feature = "encode", feature = "zenav1-aom"))]
#[test]
fn aom_streaming_grid_and_strip_alpha_cancel_in_kernel() {
    use std::sync::atomic::AtomicBool;
    use zenavif::{Av1Backend, AvifCustomParams, AvifEncoderConfig, DecodeBackend, DecoderConfig};
    use zencodec::decode::StreamingDecode as _;
    use zencodec::encode::{EncodeJob as _, EncodeParams, Encoder as _, EncoderConfig as _};
    use zenpixels::{PixelView, formats};

    #[derive(Clone)]
    struct CancelAfterFirstAdvancePulse {
        advances: Arc<AtomicU64>,
        checks_after_advance: Arc<AtomicUsize>,
        trip_after_checks: usize,
        in_kernel_check: Arc<AtomicBool>,
    }
    impl Stop for CancelAfterFirstAdvancePulse {
        fn check(&self) -> Result<(), StopReason> {
            if self.advances.load(Ordering::Acquire) == 1 {
                let n = self.checks_after_advance.fetch_add(1, Ordering::AcqRel) + 1;
                if n >= self.trip_after_checks {
                    self.in_kernel_check.store(true, Ordering::Release);
                    return Err(StopReason::Cancelled);
                }
            }
            Ok(())
        }
    }
    impl Report for CancelAfterFirstAdvancePulse {
        fn advance(&self, n: u64) {
            self.advances.fetch_add(n, Ordering::AcqRel);
        }
    }
    impl ChildPulse for CancelAfterFirstAdvancePulse {
        fn finish(self: Box<Self>, _: Outcome) -> Result<(), PlanError> {
            Ok(())
        }
    }
    impl Pulse for CancelAfterFirstAdvancePulse {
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

    // (a) AOM streaming grid (`streaming.rs` -> `grid.rs:194` where per-tile pulse is `None`).
    // After tile 0 calls `advance(1)`, arm ONLY while `advances == 1` (not >= 1) and trip
    // at check #6 (strictly past the 5 wrapper checks before tile 1 enters `aom_decode`),
    // ensuring cancellation fires inside tile 1's AOM kernel before tile 1 can advance.
    let (_, grid_bytes) = build_sync_animation_and_still_obu();
    let mut cfg = AvifDecoderConfig::new();
    *cfg.inner_mut() = DecoderConfig::new().decode_backend(DecodeBackend::Zenav1Aom);
    let grid_pulse = CancelAfterFirstAdvancePulse {
        advances: Arc::new(AtomicU64::new(0)),
        checks_after_advance: Arc::new(AtomicUsize::new(0)),
        trip_after_checks: 6,
        in_kernel_check: Arc::new(AtomicBool::new(false)),
    };
    let mut stream = cfg
        .clone()
        .job()
        .with_pulse(SharedPulse::new(grid_pulse.clone()))
        .streaming_decoder(Cow::Borrowed(grid_bytes.as_slice()), &[])
        .unwrap();
    let err = loop {
        match stream.next_strip() {
            Ok(Some(_)) => {}
            Ok(None) => panic!("expected AOM streaming grid cancellation inside tile 1 kernel"),
            Err(e) => break e,
        }
    };
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
    assert!(
        grid_pulse.in_kernel_check.load(Ordering::Acquire),
        "AOM streaming grid tile must receive active stop inside tile 1 AOM kernel"
    );
    assert_eq!(
        grid_pulse.advances.load(Ordering::Acquire),
        1,
        "tile 1 must cancel inside AOM kernel before advancing tile 1 progress"
    );
    assert_eq!(
        grid_pulse.checks_after_advance.load(Ordering::Acquire),
        6,
        "expected cancellation at check #6 inside tile 1 AOM kernel, got {}",
        grid_pulse.checks_after_advance.load(Ordering::Acquire)
    );

    // (b) AOM strip converter still+alpha (`decode_job.rs` -> `sink.rs:386` where alpha_pulse is `None`).
    // Wait strictly until primary AOM's final `"output"` phase finishes (post-crop), then skip
    // the 3 wrapper boundary checks (`sink.rs`, `frame_backend.rs` x2) so check >= 4 trips
    // inside AOM's alpha kernel decode.
    struct AlphaPhasePulseState {
        primary_output_finished: AtomicBool,
        checks_after_output: AtomicUsize,
        in_kernel_check: AtomicBool,
    }
    #[derive(Clone)]
    struct AlphaPhasePulse {
        state: Arc<AlphaPhasePulseState>,
        phase_name: Option<String>,
    }
    impl Stop for AlphaPhasePulse {
        fn check(&self) -> Result<(), StopReason> {
            if self.state.primary_output_finished.load(Ordering::Acquire) {
                let n = self
                    .state
                    .checks_after_output
                    .fetch_add(1, Ordering::AcqRel)
                    + 1;
                if n >= 6 {
                    self.state.in_kernel_check.store(true, Ordering::Release);
                    return Err(StopReason::Cancelled);
                }
            }
            Ok(())
        }
    }
    impl Report for AlphaPhasePulse {
        fn advance(&self, _: u64) {}
    }
    impl ChildPulse for AlphaPhasePulse {
        fn finish(self: Box<Self>, outcome: Outcome) -> Result<(), PlanError> {
            if outcome == Outcome::Succeeded && self.phase_name.as_deref() == Some("output") {
                self.state
                    .primary_output_finished
                    .store(true, Ordering::Release);
            }
            Ok(())
        }
    }
    impl Pulse for AlphaPhasePulse {
        fn split(
            &self,
            _: Execution,
            parts: &[PhaseSpec<'_>],
        ) -> Result<Vec<Child<'_>>, PlanError> {
            PhaseSpec::validate_split(parts)?;
            Ok(parts
                .iter()
                .map(|spec| {
                    Child::new(AlphaPhasePulse {
                        state: Arc::clone(&self.state),
                        phase_name: Some(spec.name.to_owned()),
                    })
                })
                .collect())
        }
        fn set_total(&self, _: Total) -> Result<(), PlanError> {
            Ok(())
        }
        fn share(&self) -> Result<SharedPulse, PlanError> {
            Ok(SharedPulse::new(self.clone()))
        }
    }

    let (w, h) = (128u32, 128u32);
    let rgba: Vec<u8> = (0..w * h)
        .flat_map(|i| [((i * 5) & 0xff) as u8, 120, 200, ((i * 3) & 0xff) as u8])
        .collect();
    let pixels = PixelView::from_bytes(&rgba, w, h, &formats::RGBA8_SRGB).unwrap();
    let enc_cfg = EncodeParams::new()
        .with_custom(AvifCustomParams::new().with_backend(Av1Backend::Zenravif))
        .apply(AvifEncoderConfig::new())
        .unwrap()
        .with_effort_u32(10);
    let alpha_avif = enc_cfg
        .job()
        .encoder()
        .unwrap()
        .encode(pixels)
        .unwrap()
        .into_vec();

    let alpha_state = Arc::new(AlphaPhasePulseState {
        primary_output_finished: AtomicBool::new(false),
        checks_after_output: AtomicUsize::new(0),
        in_kernel_check: AtomicBool::new(false),
    });
    let alpha_pulse = AlphaPhasePulse {
        state: Arc::clone(&alpha_state),
        phase_name: None,
    };
    let err = cfg
        .job()
        .with_pulse(SharedPulse::new(alpha_pulse))
        .streaming_decoder(Cow::Borrowed(alpha_avif.as_slice()), &[])
        .map(|_| ())
        .expect_err("expected AOM strip alpha decode cancellation inside AOM kernel");
    assert_eq!(
        err.error_category(),
        Some(ErrorCategory::Stopped(StopReason::Cancelled))
    );
    assert!(
        alpha_state.primary_output_finished.load(Ordering::Acquire),
        "primary AOM output phase must finish before alpha kernel cancellation triggers"
    );
    assert!(
        alpha_state.in_kernel_check.load(Ordering::Acquire),
        "AOM strip alpha decode must receive active stop inside AOM kernel"
    );
    assert_eq!(
        alpha_state.checks_after_output.load(Ordering::Acquire),
        6,
        "expected cancellation at check #6 inside AOM alpha kernel, got {}",
        alpha_state.checks_after_output.load(Ordering::Acquire)
    );
}
