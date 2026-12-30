//! zenrav1e and rav1d-safe through the `zencodec-media` sessions: lossless frames decode
//! sample-exact through `Av1VideoDecoder`, timing survives, and the session
//! meets the encoder contract.

use std::sync::Arc;

use zenavif::media::{Av1EncodeSettings, Av1SessionError, Av1VideoDecoder, Av1VideoEncoder};
use zencodec::NoPulse;
use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat};
use zencodec::time::{TimeBase, Timestamp};
use zencodec_media::frame::{
    ColorClaim, Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, PlaneRole,
    Presentation,
};
use zencodec_media::packet::{Packet, RandomAccess};
use zencodec_media::session::CodecConfig;
use zencodec_media::session::{
    ProtocolViolation, Receive, SendStatus, SessionError, VideoDecoder, VideoEncoder,
};
use zencodec_media::track::CodecId;
use zencodec_media_testkit::{check_video_decoder_contract, check_video_encoder_contract};
use zenpixels::sample::{ChromaSiting, ChromaSubsampling as Subsampling, SampleEncoding};
use zenpixels::{Cicp, SampleType};

const TB: TimeBase = TimeBase::MILLIS;

const U8_ENCODING: SampleEncoding = match SampleEncoding::new(zenpixels::SampleType::U8, 8, 0) {
    Ok(encoding) => encoding,
    Err(_) => panic!("valid 8-bit encoding"),
};

fn plane_fmt(role: PlaneRole, encoding: SampleEncoding, sub: Subsampling) -> PlaneFormat {
    let mut fmt = PlaneFormat::new(role, encoding.storage())
        .try_with_packing(encoding.to_bit_packing().expect("bit packing"))
        .expect("plane packing");
    if matches!(role, PlaneRole::Cb | PlaneRole::Cr) {
        fmt = fmt.with_chroma_subsampling(sub);
    }
    fmt
}

fn layout(
    sub: Subsampling,
    siting: ChromaSiting,
    encoding: SampleEncoding,
    roles: Vec<PlaneRole>,
) -> Result<PlanarLayout, zencodec::plane::LayoutError> {
    let formats: Vec<PlaneFormat> = roles
        .into_iter()
        .map(|role| plane_fmt(role, encoding, sub))
        .collect();
    PlanarLayout::new(&formats, sub, siting)
}

fn code(frame: usize, component: usize, x: usize, y: usize, bits: u8) -> u16 {
    let max = (1u32 << bits) - 1;
    (((17 * x + 29 * y + 43 * frame + 71 * component) as u32 * 997) % (max + 1)) as u16
}

fn dims(sub: Subsampling, w: u32, h: u32) -> Vec<(usize, usize)> {
    let (w, h) = (w as usize, h as usize);
    match sub {
        Subsampling::Mono => vec![(w, h)],
        Subsampling::Yuv420 => vec![
            (w, h),
            (w.div_ceil(2), h.div_ceil(2)),
            (w.div_ceil(2), h.div_ceil(2)),
        ],
        Subsampling::Yuv422 => vec![(w, h), (w.div_ceil(2), h), (w.div_ceil(2), h)],
        _ => vec![(w, h); 3],
    }
}

fn frame(i: usize, bits: u8, sub: Subsampling, w: u32, h: u32, pts: i64) -> Frame {
    frame_sited(i, bits, sub, ChromaSiting::Unknown, w, h, pts)
}

fn frame_sited(
    i: usize,
    bits: u8,
    sub: Subsampling,
    siting: ChromaSiting,
    w: u32,
    h: u32,
    pts: i64,
) -> Frame {
    frame_with(i, bits, sub, siting, 1, w, h, pts)
}

/// A frame shaped exactly as `s` encodes.
fn frame_for(s: &Av1EncodeSettings, i: usize, pts: i64) -> Frame {
    frame_with(
        i,
        s.bit_depth,
        s.subsampling,
        s.siting,
        s.color.matrix_coefficients,
        s.width,
        s.height,
        pts,
    )
}

/// The planes AV1 carries: G, B, R under the identity matrix.
fn roles(sub: Subsampling, matrix: u8) -> Vec<PlaneRole> {
    match (sub, matrix) {
        (Subsampling::Mono, _) => vec![PlaneRole::Y],
        (_, 0) => vec![PlaneRole::G, PlaneRole::B, PlaneRole::R],
        _ => vec![PlaneRole::Y, PlaneRole::Cb, PlaneRole::Cr],
    }
}

#[allow(clippy::too_many_arguments)]
fn frame_with(
    i: usize,
    bits: u8,
    sub: Subsampling,
    siting: ChromaSiting,
    matrix: u8,
    w: u32,
    h: u32,
    pts: i64,
) -> Frame {
    let enc = if bits == 8 {
        U8_ENCODING
    } else {
        SampleEncoding::new(SampleType::U16, bits, 0).unwrap()
    };
    let pl = layout(sub, siting, enc, roles(sub, matrix)).unwrap();
    let planes: Vec<PlaneBuf> = dims(sub, w, h)
        .into_iter()
        .zip(pl.planes().iter().copied())
        .enumerate()
        .map(|(c, ((pw, ph), fmt))| {
            let codes = (0..ph).flat_map(|y| (0..pw).map(move |x| code(i, c, x, y, bits)));
            if bits == 8 {
                PlaneBuf::from_samples(codes.map(|v| v as u8).collect(), pw as u32, ph as u32, fmt)
                    .unwrap()
            } else {
                PlaneBuf::from_samples(codes.collect(), pw as u32, ph as u32, fmt).unwrap()
            }
        })
        .collect();
    let interp = FrameInterpretation::new(FrameGeometry::full(w, h), pl);
    Frame::new(
        Arc::new(OwnedPlanes::new(planes)),
        Arc::new(interp),
        FrameTiming::at(Timestamp::new(pts, TB)).with_duration_ticks(40),
        Presentation::default(),
    )
}

fn encode(enc: &mut Av1VideoEncoder, frames: &[Frame]) -> Vec<Packet> {
    let mut out = Vec::new();
    for f in frames {
        loop {
            match enc.send(f, Some(&NoPulse)).unwrap() {
                SendStatus::Accepted => break,
                _ => match enc.receive(Some(&NoPulse)).unwrap() {
                    Receive::Ready(p) => out.push(p),
                    other => panic!("ReceivePending, then {other:?}"),
                },
            }
        }
        while let Receive::Ready(p) = enc.receive(Some(&NoPulse)).unwrap() {
            out.push(p);
        }
    }
    enc.end_input(None).unwrap();
    loop {
        match enc.receive(Some(&NoPulse)).unwrap() {
            Receive::Ready(p) => out.push(p),
            Receive::EndOfStream => break,
            other => panic!("drain: {other:?}"),
        }
    }
    out
}

fn decode(enc: &Av1VideoEncoder, packets: &[Packet]) -> Vec<Frame> {
    let mut dec = Av1VideoDecoder::new().unwrap();
    dec.configure(enc.output_config().unwrap(), Some(&NoPulse))
        .unwrap();
    let mut frames = Vec::new();
    for p in packets {
        let mut p = p.clone();
        loop {
            match dec.send(&mut p, Some(&NoPulse)).unwrap() {
                SendStatus::Accepted => break,
                _ => match dec.receive(Some(&NoPulse)).unwrap() {
                    Receive::Ready(f) => frames.push(f),
                    other => panic!("{other:?}"),
                },
            }
        }
        while let Receive::Ready(f) = dec.receive(Some(&NoPulse)).unwrap() {
            frames.push(f);
        }
    }
    dec.end_input(None).unwrap();
    while let Receive::Ready(f) = dec.receive(Some(&NoPulse)).unwrap() {
        frames.push(f);
    }
    frames
}

fn settings(bits: u8, sub: Subsampling, w: u32, h: u32) -> Av1EncodeSettings {
    Av1EncodeSettings::new(w, h)
        .with_bit_depth(bits)
        .with_subsampling(sub)
        .with_color(Cicp::new(
            1,
            13,
            if matches!(sub, Subsampling::Yuv444) {
                0
            } else {
                1
            },
            true,
        ))
        .with_quantizer(0)
        .with_speed(10)
        .with_key_frame_interval(4)
        .with_threads(1)
}

#[test]
fn lossless_frames_decode_sample_exact() {
    let cases = [
        (8, Subsampling::Yuv420, 33, 17),
        (8, Subsampling::Mono, 16, 16),
        (10, Subsampling::Yuv422, 40, 9),
        (10, Subsampling::Yuv444, 7, 13),
        (12, Subsampling::Yuv420, 24, 24),
        (12, Subsampling::Yuv444, 18, 30),
    ];
    for (bits, sub, w, h) in cases {
        let name = format!("{bits}-bit {sub:?} {w}x{h}");
        let pts: Vec<i64> = vec![0, 40, 80, 125, 160, 200, 240];
        let s = settings(bits, sub, w, h);
        let frames: Vec<Frame> = pts
            .iter()
            .enumerate()
            .map(|(i, &t)| frame_for(&s, i, t))
            .collect();
        let mut enc = Av1VideoEncoder::new(s.clone(), TB).unwrap();
        let cfg = enc.output_config().unwrap().clone();
        assert_eq!(
            cfg.private.as_deref().map(|p| p[0]),
            Some(0x81),
            "{name}: av1C marker"
        );
        let packets = encode(&mut enc, &frames);
        assert_eq!(packets.len(), frames.len(), "{name}");
        assert_eq!(packets[0].random_access(), RandomAccess::Yes, "{name}");
        let got_pts: Vec<i64> = packets.iter().map(|p| p.pts().unwrap().ticks()).collect();
        assert_eq!(
            got_pts, pts,
            "{name}: decode order equals presentation order at speed 10"
        );
        assert!(
            packets.iter().all(|p| p.duration_ticks() == Some(40)),
            "{name}"
        );
        let decoded = decode(&enc, &packets);
        assert_eq!(decoded.len(), frames.len(), "{name}");
        for (i, f) in decoded.iter().enumerate() {
            let it = f.interpretation();
            assert_eq!(it.layout.subsampling(), sub, "{name}");
            assert_eq!(
                it.uniform_code_encoding().unwrap().code_bits(),
                bits,
                "{name}"
            );
            assert_eq!(it.color.bitstream, Some(s.color), "{name}");
            // The planes come back as what they were: G, B, R under the
            // identity matrix.
            assert_eq!(
                it.layout.planes(),
                frames[i].interpretation().layout.planes(),
                "{name}"
            );
            assert_eq!(f.timing().pts.unwrap().ticks(), pts[i], "{name}");
            let m = f.map().unwrap();
            for (c, (pw, ph)) in dims(sub, w, h).into_iter().enumerate() {
                let p = m.plane(c).unwrap();
                assert_eq!(
                    p.format().sample_encoding(),
                    it.uniform_code_encoding(),
                    "{name}"
                );
                assert_eq!(
                    (p.width() as usize, p.height() as usize),
                    (pw, ph),
                    "{name}"
                );
                for y in 0..ph {
                    for x in 0..pw {
                        assert_eq!(
                            plane_sample_u16(&p, x as u32, y as u32),
                            Some(code(i, c, x, y, bits)),
                            "{name} f{i} c{c} ({x},{y})"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn the_session_meets_the_encoder_contract() {
    for queue in [1, 3, 64] {
        let frames: Vec<Frame> = (0..9)
            .map(|i| frame(i, 8, Subsampling::Yuv420, 32, 32, i as i64 * 40))
            .collect();
        check_video_encoder_contract(
            || {
                Av1VideoEncoder::new(
                    Av1EncodeSettings::new(32, 32)
                        .with_speed(10)
                        .with_threads(1)
                        .with_output_pull_threshold(queue),
                    TB,
                )
                .unwrap()
            },
            &frames,
        )
        .unwrap_or_else(|e| panic!("queue {queue}: {e:?}"));
    }
}

#[test]
#[allow(deprecated)] // Preserve the legacy soft-threshold compatibility contract.
fn the_default_speed_meets_the_contract_with_a_short_queue() {
    let frames: Vec<Frame> = (0..30)
        .map(|i| frame(i, 8, Subsampling::Yuv420, 32, 32, i as i64 * 40))
        .collect();
    check_video_encoder_contract(
        || {
            Av1VideoEncoder::new(
                Av1EncodeSettings::new(32, 32)
                    .with_threads(1)
                    .with_max_queued_frames(2),
                TB,
            )
            .unwrap()
        },
        &frames,
    )
    .unwrap();
}

#[test]
fn mismatched_input_is_refused() {
    let mut enc = Av1VideoEncoder::new(Av1EncodeSettings::new(32, 32), TB).unwrap();
    let wrong_size = frame(0, 8, Subsampling::Yuv420, 30, 32, 0);
    assert!(matches!(
        enc.send(&wrong_size, Some(&NoPulse)),
        Err(SessionError::Codec(Av1SessionError::InputMismatch))
    ));
    let wrong_depth = frame(0, 10, Subsampling::Yuv420, 32, 32, 0);
    assert!(matches!(
        enc.send(&wrong_depth, Some(&NoPulse)),
        Err(SessionError::Codec(Av1SessionError::InputMismatch))
    ));
    let wrong_sub = frame(0, 8, Subsampling::Yuv444, 32, 32, 0);
    assert!(matches!(
        enc.send(&wrong_sub, Some(&NoPulse)),
        Err(SessionError::Codec(Av1SessionError::InputMismatch))
    ));
    let ok = frame(0, 8, Subsampling::Yuv420, 32, 32, 80);
    assert!(matches!(
        enc.send(&ok, Some(&NoPulse)),
        Ok(SendStatus::Accepted)
    ));
    let earlier = frame(1, 8, Subsampling::Yuv420, 32, 32, 40);
    assert!(matches!(
        enc.send(&earlier, Some(&NoPulse)),
        Err(SessionError::Codec(Av1SessionError::NonMonotonicTimestamp))
    ));
    let mut untimed = ok.timing();
    untimed.pts = None;
    let untimed = ok.represent(untimed, Presentation::default());
    assert!(matches!(
        enc.send(&untimed, Some(&NoPulse)),
        Err(SessionError::Protocol(ProtocolViolation::MissingTimestamp))
    ));
    let same_time = frame(1, 8, Subsampling::Yuv420, 32, 32, 80);
    assert!(matches!(
        enc.send(&same_time, Some(&NoPulse)),
        Err(SessionError::Codec(Av1SessionError::NonMonotonicTimestamp))
    ));
}

/// `ok` with its interpretation edited and new timing.
fn reinterpreted(ok: &Frame, pts: i64, edit: impl FnOnce(&mut FrameInterpretation)) -> Frame {
    let mut it = (**ok.interpretation()).clone();
    edit(&mut it);
    Frame::new(
        Arc::clone(ok.picture()),
        Arc::new(it),
        FrameTiming::at(Timestamp::new(pts, TB)),
        Presentation::default(),
    )
}

fn refused(enc: &mut Av1VideoEncoder, f: &Frame) -> bool {
    matches!(
        enc.send(f, Some(&NoPulse)),
        Err(SessionError::Codec(Av1SessionError::InputMismatch))
    )
}

/// Colour claims, plane roles and the picture itself must agree with the
/// settings: none of these is converted, so each is refused.
#[test]
fn frames_that_would_need_conversion_are_refused() {
    let s = Av1EncodeSettings::new(32, 32);
    let mut enc = Av1VideoEncoder::new(s.clone(), TB).unwrap();
    let ok = frame_for(&s, 0, 0);
    // A full-range claim against limited-range settings.
    let full = reinterpreted(&ok, 40, |it| {
        it.color = ColorClaim::new(None, None, Some(Cicp::new(2, 2, 2, true)));
    });
    assert!(refused(&mut enc, &full), "range");
    // A BT.709 claim against unspecified settings.
    let bt709 = reinterpreted(&ok, 40, |it| {
        it.color = ColorClaim::new(None, None, Some(Cicp::new(1, 1, 1, false)));
    });
    assert!(refused(&mut enc, &bt709), "primaries and matrix");
    // Cb and Cr swapped; G, B, R under a YUV matrix; an alpha plane.
    for roles in [
        vec![PlaneRole::Y, PlaneRole::Cr, PlaneRole::Cb],
        vec![PlaneRole::G, PlaneRole::B, PlaneRole::R],
        vec![PlaneRole::Y, PlaneRole::Cb, PlaneRole::Cr, PlaneRole::Alpha],
    ] {
        if roles[0] == PlaneRole::G {
            // The new validated carrier rejects subsampled RGB at construction.
            assert!(
                layout(
                    Subsampling::Yuv420,
                    ChromaSiting::Unknown,
                    U8_ENCODING,
                    roles
                )
                .is_err()
            );
        } else {
            let wrong = layout(
                Subsampling::Yuv420,
                ChromaSiting::Unknown,
                U8_ENCODING,
                roles.clone(),
            )
            .unwrap();
            let f = reinterpreted(&ok, 40, |it| it.layout = wrong);
            assert!(refused(&mut enc, &f), "{roles:?}");
        }
    }
    // The settings' own claim is accepted, as is an unknown one.
    let same = reinterpreted(&ok, 40, |it| {
        it.color = ColorClaim::new(None, None, Some(Cicp::new(2, 2, 2, false)));
    });
    assert!(matches!(
        enc.send(&same, Some(&NoPulse)),
        Ok(SendStatus::Accepted)
    ));
    assert!(matches!(
        enc.send(&frame_for(&s, 1, 80), Some(&NoPulse)),
        Ok(SendStatus::Accepted)
    ));
    // Pictures that do not hold what the interpretation says: one plane,
    // short chroma, a different sample encoding.
    let interp = ok.interpretation();
    let y_fmt = plane_fmt(PlaneRole::Y, U8_ENCODING, Subsampling::Yuv420);
    let cb_fmt = plane_fmt(PlaneRole::Cb, U8_ENCODING, Subsampling::Yuv420);
    let cr_fmt = plane_fmt(PlaneRole::Cr, U8_ENCODING, Subsampling::Yuv420);
    let luma = PlaneBuf::from_samples(vec![128u8; 32 * 32], 32, 32, y_fmt).unwrap();
    let chroma = |w: u32, h: u32, fmt: PlaneFormat| {
        PlaneBuf::from_samples(vec![128u8; (w * h) as usize], w, h, fmt).unwrap()
    };
    let pictures = [
        OwnedPlanes::new(vec![luma.clone()]),
        OwnedPlanes::new(vec![
            luma.clone(),
            chroma(16, 15, cb_fmt),
            chroma(16, 15, cr_fmt),
        ]),
        OwnedPlanes::new(vec![
            luma.clone(),
            chroma(17, 16, cb_fmt),
            chroma(17, 16, cr_fmt),
        ]),
    ];
    for (n, picture) in pictures.into_iter().enumerate() {
        let f = Frame::new(
            Arc::new(picture),
            Arc::clone(interp),
            FrameTiming::at(Timestamp::new(120 + n as i64, TB)),
            Presentation::default(),
        );
        assert!(refused(&mut enc, &f), "picture {n}");
    }
    // A 10-bit interpretation over MSB-aligned words.
    let s10 = Av1EncodeSettings::new(32, 32).with_bit_depth(10);
    let mut enc10 = Av1VideoEncoder::new(s10.clone(), TB).unwrap();
    let ok10 = frame_for(&s10, 0, 0);
    let msb = SampleEncoding::new(SampleType::U16, 10, 6).unwrap();
    let word = |w: u32, h: u32, role: PlaneRole| {
        PlaneBuf::from_samples(
            vec![512u16 << 6; (w * h) as usize],
            w,
            h,
            plane_fmt(role, msb, Subsampling::Yuv420),
        )
        .unwrap()
    };
    let shifted = Frame::new(
        Arc::new(OwnedPlanes::new(vec![
            word(32, 32, PlaneRole::Y),
            word(16, 16, PlaneRole::Cb),
            word(16, 16, PlaneRole::Cr),
        ])),
        Arc::clone(ok10.interpretation()),
        FrameTiming::at(Timestamp::new(0, TB)),
        Presentation::default(),
    );
    assert!(refused(&mut enc10, &shifted), "bit shift");
    assert!(matches!(
        enc10.send(&ok10, Some(&NoPulse)),
        Ok(SendStatus::Accepted)
    ));
}

/// The tick clock is not a frame rate: the same frames on a millisecond and
/// a 90 kHz clock give the same bitstream.
#[test]
fn the_clock_does_not_change_the_bitstream() {
    let s = Av1EncodeSettings::new(96, 64)
        .with_speed(10)
        .with_threads(1);
    let khz90 = TimeBase::new(1, 90_000).unwrap();
    let run = |clock: TimeBase, step: i64| -> Vec<Vec<u8>> {
        let mut enc = Av1VideoEncoder::new(s.clone(), clock).unwrap();
        let frames: Vec<Frame> = (0..6)
            .map(|i| {
                let f = frame_for(&s, i, 0);
                let mut t = f.timing();
                t.pts = Some(Timestamp::new(i as i64 * step, clock));
                f.represent(t, Presentation::default())
            })
            .collect();
        encode(&mut enc, &frames)
            .iter()
            .map(|p| p.bytes().to_vec())
            .collect()
    };
    assert_eq!(run(TB, 40), run(khz90, 3600));
}

#[test]
fn impossible_settings_are_refused() {
    let bad = |s| Av1VideoEncoder::new(s, TB).unwrap_err();
    assert!(matches!(
        bad(Av1EncodeSettings::new(16, 16).with_bit_depth(9)),
        Av1SessionError::UnsupportedBitDepth(9)
    ));
    assert!(matches!(
        bad(Av1EncodeSettings::new(0, 16)),
        Av1SessionError::Configuration(_)
    ));
    assert!(matches!(
        bad(Av1EncodeSettings::new(16, 16).with_color(Cicp::new(1, 13, 0, true))),
        Av1SessionError::Configuration(_)
    ));
    assert!(matches!(
        bad(Av1EncodeSettings::new(16, 16)
            .with_subsampling(Subsampling::Yuv444)
            .with_siting(ChromaSiting::Left)),
        Av1SessionError::Configuration(_)
    ));
}

#[test]
fn lossy_stream_decodes_in_presentation_order() {
    let pts: Vec<i64> = (0..30).map(|i| i * 40).collect();
    let frames: Vec<Frame> = pts
        .iter()
        .enumerate()
        .map(|(i, &t)| frame(i, 10, Subsampling::Yuv420, 64, 48, t))
        .collect();
    let mut enc = Av1VideoEncoder::new(
        Av1EncodeSettings::new(64, 48)
            .with_bit_depth(10)
            .with_key_frame_interval(12)
            .with_threads(2),
        TB,
    )
    .unwrap();
    let packets = encode(&mut enc, &frames);
    assert_eq!(packets.len(), 30);
    let keys = packets
        .iter()
        .filter(|p| p.random_access() == RandomAccess::Yes)
        .count();
    assert!(
        keys >= 3,
        "a key frame at least every 12 frames, got {keys}"
    );
    let decoded = decode(&enc, &packets);
    let shown: Vec<i64> = decoded
        .iter()
        .map(|f| f.timing().pts.unwrap().ticks())
        .collect();
    assert_eq!(shown, pts);
}

#[test]
fn the_decoder_meets_its_contract_on_encoded_streams() {
    for (bits, sub) in [
        (8, Subsampling::Yuv420),
        (10, Subsampling::Yuv444),
        (12, Subsampling::Mono),
    ] {
        let s = settings(bits, sub, 24, 16).with_quantizer(80);
        let frames: Vec<Frame> = (0..8).map(|i| frame_for(&s, i, i as i64 * 40)).collect();
        let mut enc = Av1VideoEncoder::new(s, TB).unwrap();
        let config: CodecConfig = enc.output_config().unwrap().clone();
        let packets = encode(&mut enc, &frames);
        check_video_decoder_contract(|| Av1VideoDecoder::new().unwrap(), &config, &packets)
            .unwrap_or_else(|e| panic!("{bits}-bit {sub:?}: {e:?}"));
    }
}

fn plane_sample_u16(p: &zenpixels::PlaneView<'_>, x: u32, y: u32) -> Option<u16> {
    match p.format().sample() {
        zenpixels::SampleType::U8 => p
            .row_as::<u8>(y)
            .ok()?
            .get(x as usize)
            .copied()
            .map(u16::from),
        zenpixels::SampleType::U16 => p.row_as::<u16>(y).ok()?.get(x as usize).copied(),
        _ => None,
    }
}

fn planes(f: &Frame) -> Vec<Vec<Option<u16>>> {
    let m = f.map().unwrap();
    (0..m.plane_count())
        .map(|c| {
            let p = m.plane(c).unwrap();
            (0..p.height())
                .flat_map(|y| (0..p.width()).map(move |x| (x, y)))
                .map(|(x, y)| plane_sample_u16(&p, x, y))
                .collect()
        })
        .collect()
}

#[test]
fn reset_decodes_the_same_frames_again_and_old_frames_stay_valid() {
    let frames: Vec<Frame> = (0..6)
        .map(|i| frame(i, 10, Subsampling::Yuv420, 17, 13, i as i64 * 40))
        .collect();
    let mut enc = Av1VideoEncoder::new(
        settings(10, Subsampling::Yuv420, 17, 13).with_quantizer(90),
        TB,
    )
    .unwrap();
    let config = enc.output_config().unwrap().clone();
    let packets = encode(&mut enc, &frames);
    let mut dec = Av1VideoDecoder::new().unwrap();
    let first = decode_with(&mut dec, &config, &packets);
    let before: Vec<_> = first.iter().map(planes).collect();
    dec.reset(None).unwrap();
    let again = decode_with(&mut dec, &config, &packets);
    assert_eq!(before, again.iter().map(planes).collect::<Vec<_>>());
    drop(dec);
    assert_eq!(before, first.iter().map(planes).collect::<Vec<_>>());
}

#[test]
fn packet_context_keeps_the_configuration_at_acceptance() {
    use zencodec_media::track::VideoTrackInfo;

    let s = settings(8, Subsampling::Yuv420, 17, 13);
    let input = frame_for(&s, 0, 40);
    let mut enc = Av1VideoEncoder::new(s.clone(), TB).unwrap();
    let old_color = s.color;
    let config = enc
        .output_config()
        .unwrap()
        .clone()
        .with_video(VideoTrackInfo::new(s.width, s.height).with_color(old_color));
    let packets = encode(&mut enc, std::slice::from_ref(&input));
    assert_eq!(packets.len(), 1);
    for threads in [1, 2] {
        let mut native = rav1d_safe::Settings::default();
        native.threads = threads;
        let mut dec = Av1VideoDecoder::with_settings(native).unwrap();
        dec.configure(&config, Some(&NoPulse)).unwrap();
        let mut packet = packets[0].clone().with_ordinal(7).with_input_offset(1234);
        assert_eq!(
            dec.send(&mut packet, Some(&NoPulse)).unwrap(),
            SendStatus::Accepted
        );
        assert!(packet.is_taken());

        // Change the clock and container evidence while the old picture is
        // still owned by the decoder. This must not reset reference pictures.
        let mut next = config.clone().with_epoch(1);
        next.time_base = TimeBase::hz(90_000).unwrap();
        next.video =
            Some(VideoTrackInfo::new(s.width, s.height).with_color(Cicp::new(9, 16, 9, true)));
        dec.configure(&next, Some(&NoPulse)).unwrap();
        dec.end_input(None).unwrap();
        let Receive::Ready(output) = dec.receive(Some(&NoPulse)).unwrap() else {
            panic!("queued frame was discarded during reconfiguration");
        };
        assert_eq!(output.timing().pts, Some(Timestamp::new(40, TB)));
        assert_eq!(output.interpretation().config_epoch, 0);
        assert_eq!(output.interpretation().color.container, Some(old_color));
        assert_eq!(output.timing().packet_ordinal, Some(7));
        assert_eq!(output.timing().input_offset, Some(1234));
        assert_eq!(planes(&output), planes(&input));
        assert!(matches!(
            dec.receive(Some(&NoPulse)).unwrap(),
            Receive::EndOfStream
        ));
        dec.reset(None).unwrap();
        drop(dec);
        assert_eq!(planes(&output), planes(&input));
        assert_eq!(output.timing().pts, Some(Timestamp::new(40, TB)));
    }
}

#[test]
fn packet_context_keeps_offsets_for_every_presentation_in_one_packet() {
    let s = settings(8, Subsampling::Yuv420, 17, 13);
    let inputs: Vec<_> = (0..3).map(|i| frame_for(&s, i, i as i64 * 40)).collect();
    let mut enc = Av1VideoEncoder::new(s, TB).unwrap();
    let packets = encode(&mut enc, &inputs);
    let bytes = packets.iter().flat_map(|p| p.bytes()).copied().collect();
    let packet = Packet::from_vec(bytes)
        .unwrap()
        .with_ordinal(7)
        .with_input_offset(1234);
    let outputs = decode(&enc, &[packet]);
    assert_eq!(outputs.len(), inputs.len());
    for (output, input) in outputs.iter().zip(&inputs) {
        assert_eq!(planes(output), planes(input));
        assert_eq!(output.timing().packet_ordinal, Some(7));
        assert_eq!(output.timing().input_offset, Some(1234));
    }
}

#[test]
fn packet_context_distinguishes_queued_epochs_with_repeated_ordinals() {
    use zencodec_media::track::VideoTrackInfo;

    let s = settings(10, Subsampling::Yuv420, 17, 13).with_color(Cicp::new(2, 2, 2, true));
    let inputs: Vec<_> = (0..7).map(|i| frame_for(&s, i, i as i64 * 40)).collect();
    let mut enc = Av1VideoEncoder::new(s.clone(), TB).unwrap();
    let packets = encode(&mut enc, &inputs);
    assert_eq!(packets.len(), inputs.len());
    let clocks = [TB, TimeBase::hz(90_000).unwrap()];
    let colors = [Cicp::new(1, 13, 1, true), Cicp::new(9, 16, 9, true)];
    for threads in [1, 4] {
        let mut native = rav1d_safe::Settings::default();
        native.threads = threads;
        native.max_frame_delay = 4;
        let mut dec = Av1VideoDecoder::with_settings(native).unwrap();
        let mut outputs = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            let mut config = enc.output_config().unwrap().clone().with_epoch(i as u32);
            config.time_base = clocks[i % 2];
            config.video = Some(VideoTrackInfo::new(s.width, s.height).with_color(colors[i % 2]));
            dec.configure(&config, Some(&NoPulse)).unwrap();
            let mut packet = packet
                .clone()
                .with_pts(Timestamp::new(i as i64 * 40, config.time_base))
                .with_config_epoch(config.epoch)
                .with_ordinal(7)
                .with_input_offset(1000 + i as u64);
            while dec.send(&mut packet, Some(&NoPulse)).unwrap() != SendStatus::Accepted {
                let Receive::Ready(frame) = dec.receive(Some(&NoPulse)).unwrap() else {
                    panic!("backpressure without output");
                };
                outputs.push(frame);
            }
        }
        let mut unused = enc.output_config().unwrap().clone().with_epoch(99);
        unused.time_base = TimeBase::SECONDS;
        dec.configure(&unused, Some(&NoPulse)).unwrap();
        dec.end_input(None).unwrap();
        loop {
            match dec.receive(Some(&NoPulse)).unwrap() {
                Receive::Ready(frame) => outputs.push(frame),
                Receive::EndOfStream => break,
                other => panic!("ended session failed to drain: {other:?}"),
            }
        }
        assert_eq!(outputs.len(), inputs.len());
        dec.reset(None).unwrap();
        drop(dec);
        for (i, (output, input)) in outputs.iter().zip(&inputs).enumerate() {
            assert_eq!(planes(output), planes(input));
            assert_eq!(output.interpretation().config_epoch, i as u32);
            assert_eq!(output.interpretation().color.bitstream, Some(s.color));
            assert_eq!(output.interpretation().color.container, Some(colors[i % 2]));
            assert_eq!(output.interpretation().color.resolved, Some(colors[i % 2]));
            assert_eq!(
                output.timing().pts,
                Some(Timestamp::new(i as i64 * 40, clocks[i % 2]))
            );
            assert_eq!(output.timing().packet_ordinal, Some(7));
            assert_eq!(output.timing().input_offset, Some(1000 + i as u64));
        }
    }
}

#[test]
fn native_decode_error_keeps_its_type_and_whereat_trace() {
    use std::error::Error;

    fn native<'a>(mut current: &'a (dyn Error + 'static)) -> &'a whereat::At<rav1d_safe::Error> {
        loop {
            if let Some(native) = current.downcast_ref::<whereat::At<rav1d_safe::Error>>() {
                assert_eq!(native.error(), &rav1d_safe::Error::InvalidData);
                assert!(native.frame_count() > 0);
                return native;
            }
            current = current
                .source()
                .expect("native cause was erased by the media adapter");
        }
    }

    let mut dec = Av1VideoDecoder::new().unwrap();
    dec.configure(&CodecConfig::new(CodecId::Av1, TB), Some(&NoPulse))
        .unwrap();
    let mut malformed = Packet::from_vec(vec![0xff]).unwrap();
    let error = dec.send(&mut malformed, Some(&NoPulse)).unwrap_err();
    let locations = native(&error).frame_count();
    // Cloning the public error must not discard the trace either.
    let SessionError::Codec(codec) = error else {
        panic!("expected native codec failure")
    };
    let cloned = codec.clone();
    assert_eq!(native(&cloned).frame_count(), locations);

    let mut erased = zencodec_media::session::erase_video_decoder(Av1VideoDecoder::new().unwrap());
    erased
        .configure(&CodecConfig::new(CodecId::Av1, TB), Some(&NoPulse))
        .unwrap();
    let mut malformed = Packet::from_vec(vec![0xff]).unwrap();
    let erased_error = erased.send(&mut malformed, Some(&NoPulse)).unwrap_err();
    native(&erased_error);
}

#[test]
fn native_picture_limit_refuses_before_a_media_frame_and_keeps_trace() {
    use std::error::Error;
    let settings = settings(10, Subsampling::Yuv420, 17, 13);
    let input = frame_for(&settings, 0, 0);
    let mut encoder = Av1VideoEncoder::new(settings, TB).unwrap();
    let packets = encode(&mut encoder, &[input]);
    for threads in [1, 4] {
        let mut native = rav1d_safe::Settings::default();
        native.threads = threads;
        native.max_picture_bytes = Some(0);
        let mut decoder = Av1VideoDecoder::with_settings(native).unwrap();
        decoder
            .configure(encoder.output_config().unwrap(), Some(&NoPulse))
            .unwrap();
        let mut failure = None;
        for mut packet in packets.iter().cloned() {
            if let Err(error) = decoder.send(&mut packet, Some(&NoPulse)) {
                failure = Some(error);
                break;
            }
            match decoder.receive(Some(&NoPulse)) {
                Err(error) => {
                    failure = Some(error);
                    break;
                }
                Ok(Receive::Ready(_)) => panic!("frame published before native admission"),
                Ok(_) => {}
            }
        }
        let error = failure.unwrap_or_else(|| {
            decoder.end_input(None).unwrap();
            match decoder.receive(Some(&NoPulse)) {
                Err(error) => error,
                Ok(_) => panic!("native picture admission did not refuse"),
            }
        });
        let mut cause: &(dyn Error + 'static) = &error;
        loop {
            if let Some(native) = cause.downcast_ref::<whereat::At<rav1d_safe::Error>>() {
                assert!(
                    matches!(native.error(), rav1d_safe::Error::Other(message) if message == "native picture storage limit exceeded")
                );
                assert!(native.frame_count() > 0);
                break;
            }
            cause = cause.source().expect("native budget trace was erased");
        }
    }
}

fn decode_with(dec: &mut Av1VideoDecoder, config: &CodecConfig, packets: &[Packet]) -> Vec<Frame> {
    dec.configure(config, Some(&NoPulse)).unwrap();
    let mut frames = Vec::new();
    for p in packets {
        let mut p = p.clone();
        while dec.send(&mut p, Some(&NoPulse)).unwrap() != SendStatus::Accepted {
            match dec.receive(Some(&NoPulse)).unwrap() {
                Receive::Ready(f) => frames.push(f),
                other => panic!("{other:?}"),
            }
        }
        while let Receive::Ready(f) = dec.receive(Some(&NoPulse)).unwrap() {
            frames.push(f);
        }
    }
    dec.end_input(None).unwrap();
    while let Receive::Ready(f) = dec.receive(Some(&NoPulse)).unwrap() {
        frames.push(f);
    }
    frames
}

/// Split an AV1 temporal unit into OBUs: (type, bytes of the whole OBU).
fn obus(mut b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let header = b[0];
        let kind = (header >> 3) & 0xF;
        let ext = header & 0x4 != 0;
        assert!(header & 0x2 != 0, "zenrav1e OBUs carry sizes");
        let mut i = 1 + usize::from(ext);
        let (mut size, mut shift) = (0usize, 0);
        loop {
            let byte = b[i];
            i += 1;
            size |= usize::from(byte & 0x7F) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                break;
            }
        }
        out.push((kind, b[..i + size].to_vec()));
        b = &b[i + size..];
    }
    out
}

/// An `av1C` whose `configOBUs` carry the sequence header lets the decoder
/// start on packets stripped of theirs, after `configure` and after `reset`.
#[test]
fn av1c_config_obus_restore_stripped_sequence_headers() {
    const SEQUENCE_HEADER: u8 = 1;
    let frames: Vec<Frame> = (0..6)
        .map(|i| frame(i, 8, Subsampling::Yuv420, 32, 24, i as i64 * 40))
        .collect();
    let mut enc = Av1VideoEncoder::new(settings(8, Subsampling::Yuv420, 32, 24), TB).unwrap();
    let record = enc.output_config().unwrap().clone();
    assert_eq!(
        record.private.as_deref().map(<[u8]>::len),
        Some(4),
        "no configOBUs"
    );
    let packets = encode(&mut enc, &frames);
    let mut seq = None;
    let stripped: Vec<Packet> = packets
        .iter()
        .map(|p| {
            let kept: Vec<u8> = obus(p.bytes())
                .into_iter()
                .filter(|(kind, bytes)| {
                    if *kind == SEQUENCE_HEADER {
                        seq.get_or_insert_with(|| bytes.clone());
                        false
                    } else {
                        true
                    }
                })
                .flat_map(|(_, bytes)| bytes)
                .collect();
            Packet::from_vec(kept).unwrap().with_pts(p.pts().unwrap())
        })
        .collect();
    let seq = seq.expect("zenrav1e writes sequence headers in key frames");
    let mut av1c = record.private.as_deref().unwrap().to_vec();
    av1c.extend_from_slice(&seq);
    let config = CodecConfig::new(CodecId::Av1, TB).with_private(av1c.into());
    let mut dec = Av1VideoDecoder::new().unwrap();
    let want: Vec<_> = decode_with(&mut dec, &record, &packets)
        .iter()
        .map(planes)
        .collect();
    dec.reset(None).unwrap();
    let got = decode_with(&mut dec, &config, &stripped);
    assert_eq!(want, got.iter().map(planes).collect::<Vec<_>>());
    dec.reset(None).unwrap();
    assert_eq!(
        decode_with(&mut dec, &config, &stripped).len(),
        frames.len(),
        "after reset"
    );
    // Without the record the stripped stream does not decode.
    let mut dec = Av1VideoDecoder::new().unwrap();
    dec.configure(&record, Some(&NoPulse)).unwrap();
    let mut first = stripped[0].clone();
    let sent = dec.send(&mut first, Some(&NoPulse));
    let got = sent.is_ok() && matches!(dec.receive(Some(&NoPulse)), Ok(Receive::Ready(_)));
    assert!(!got, "a stream without its sequence header must not decode");
}

/// MSB-first bit reader over an OBU payload.
struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> u8 {
        let v = (self.b[self.pos / 8] >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        v
    }
    fn f(&mut self, n: usize) -> u32 {
        (0..n).fold(0, |acc, _| acc << 1 | u32::from(self.bit()))
    }
}

/// The `av1C`-relevant fields of an AV1 sequence header OBU (spec 5.5),
/// read independently of the encoder: (profile, level, tier, high_bitdepth,
/// twelve_bit, monochrome, subsampling_x, subsampling_y,
/// chroma_sample_position).
fn sequence_header_fields(obu: &[u8]) -> [u32; 9] {
    // OBU header and leb128 size.
    let mut i = 1 + usize::from(obu[0] & 0x4 != 0);
    while obu[i] & 0x80 != 0 {
        i += 1;
    }
    let mut r = Bits {
        b: &obu[i + 1..],
        pos: 0,
    };
    let profile = r.f(3);
    let _still = r.f(1);
    let reduced = r.f(1);
    let mut tier = 0;
    let level = if reduced == 1 {
        r.f(5)
    } else {
        assert_eq!(r.f(1), 0, "timing_info_present is off");
        let initial_display_delay = r.f(1);
        let ops = r.f(5) + 1;
        let mut first_level = 0;
        for op in 0..ops {
            let _idc = r.f(12);
            let lvl = r.f(5);
            let t = if lvl > 7 { r.f(1) } else { 0 };
            if initial_display_delay == 1 && r.f(1) == 1 {
                r.f(4);
            }
            if op == 0 {
                first_level = lvl;
                tier = t;
            }
        }
        first_level
    };
    let wb = r.f(4) as usize + 1;
    let hb = r.f(4) as usize + 1;
    r.f(wb);
    r.f(hb);
    if reduced == 0 && r.f(1) == 1 {
        r.f(7); // frame id lengths
    }
    r.f(3); // 128x128, filter intra, intra edge
    if reduced == 0 {
        r.f(4); // interintra, masked, warped, dual filter
        let order_hint = r.f(1);
        if order_hint == 1 {
            r.f(2); // jnt comp, ref frame mvs
        }
        let force_sct = if r.f(1) == 1 { 2 } else { r.f(1) };
        if force_sct > 0 && r.f(1) == 0 {
            r.f(1);
        }
        if order_hint == 1 {
            r.f(3);
        }
    }
    r.f(3); // superres, cdef, restoration
    let high = r.f(1);
    let twelve = if profile == 2 && high == 1 { r.f(1) } else { 0 };
    let mono = if profile == 1 { 0 } else { r.f(1) };
    let (mut cp, mut tc, mut mc) = (2, 2, 2);
    if r.f(1) == 1 {
        cp = r.f(8);
        tc = r.f(8);
        mc = r.f(8);
    }
    let (sx, sy, mut csp) = if mono == 1 {
        r.f(1);
        (1, 1, 0)
    } else if (cp, tc, mc) == (1, 13, 0) {
        (0, 0, 0)
    } else {
        r.f(1); // colour range
        match profile {
            0 => (1, 1, 0),
            1 => (0, 0, 0),
            _ if twelve == 1 => {
                let sx = r.f(1);
                let sy = if sx == 1 { r.f(1) } else { 0 };
                (sx, sy, 0)
            }
            _ => (1, 0, 0),
        }
    };
    if mono == 0 && sx == 1 && sy == 1 {
        csp = r.f(2);
    }
    [profile, level, tier, high, twelve, mono, sx, sy, csp]
}

/// The `av1C` record agrees with the in-band sequence header on every field
/// ISOBMFF requires (profile, level, tier, depth, monochrome, subsampling,
/// chroma position), the header signals what the settings ask for, and the
/// decoder reports the same siting.
#[test]
fn av1c_matches_the_sequence_header() {
    const SEQUENCE_HEADER: u8 = 1;
    for (bits, sub, siting, matrix) in [
        (8, Subsampling::Yuv420, ChromaSiting::Unknown, 1),
        (8, Subsampling::Yuv420, ChromaSiting::Left, 1),
        (10, Subsampling::Yuv420, ChromaSiting::TopLeft, 1),
        (12, Subsampling::Yuv422, ChromaSiting::Unknown, 1),
        (12, Subsampling::Yuv420, ChromaSiting::Left, 1),
        (8, Subsampling::Mono, ChromaSiting::Unknown, 1),
        (10, Subsampling::Yuv444, ChromaSiting::Unknown, 0),
        (8, Subsampling::Yuv444, ChromaSiting::Unknown, 1),
    ] {
        let name = format!("{bits}-bit {sub:?} {siting:?} mc={matrix}");
        let s = settings(bits, sub, 16, 16)
            .with_siting(siting)
            .with_color(Cicp::new(1, 13, matrix, true));
        let mut enc = Av1VideoEncoder::new(s.clone(), TB).unwrap();
        let record = enc.output_config().unwrap().clone();
        let b = record.private.as_deref().unwrap().to_vec();
        assert_eq!(b.len(), 4, "{name}: no configOBUs");
        assert_eq!(b[0], 0x81, "{name}: marker and version");
        let av1c = [
            u32::from(b[1] >> 5),
            u32::from(b[1] & 0x1F),
            u32::from(b[2] >> 7),
            u32::from(b[2] >> 6 & 1),
            u32::from(b[2] >> 5 & 1),
            u32::from(b[2] >> 4 & 1),
            u32::from(b[2] >> 3 & 1),
            u32::from(b[2] >> 2 & 1),
            u32::from(b[2] & 3),
        ];
        let packets = encode(&mut enc, &[frame_for(&s, 0, 0)]);
        let seq = obus(packets[0].bytes())
            .into_iter()
            .find(|(kind, _)| *kind == SEQUENCE_HEADER)
            .map(|(_, bytes)| bytes)
            .expect("a key frame carries the sequence header");
        let header = sequence_header_fields(&seq);
        assert_eq!(av1c, header, "{name}: av1C vs sequence header");
        let (sx, sy) = match sub {
            Subsampling::Yuv444 => (0, 0),
            Subsampling::Yuv422 => (1, 0),
            _ => (1, 1),
        };
        let csp = match (sub, siting) {
            (Subsampling::Yuv420, ChromaSiting::Left) => 1,
            (Subsampling::Yuv420, ChromaSiting::TopLeft) => 2,
            _ => 0,
        };
        let want_profile = match (sub, bits) {
            (_, 12) => 2,
            (Subsampling::Yuv422, _) => 2,
            (Subsampling::Yuv444, _) => 1,
            _ => 0,
        };
        assert_eq!(header[0], want_profile, "{name}: profile");
        assert_eq!(
            header[3..],
            [
                u32::from(bits > 8),
                u32::from(bits == 12),
                u32::from(matches!(sub, Subsampling::Mono)),
                sx,
                sy,
                csp
            ],
            "{name}: signalled format"
        );
        let mut dec = Av1VideoDecoder::new().unwrap();
        let out = decode_with(&mut dec, &record, &packets);
        assert_eq!(
            out[0].interpretation().layout.siting(),
            siting,
            "{name}: decoded siting"
        );
    }
}

/// zenav1-svt behind the same session.
mod svt {
    use super::*;
    use zenavif::media::Av1VideoBackend;

    /// A smooth moving gradient: content a lossy encode keeps close.
    fn smooth(s: &Av1EncodeSettings, i: usize, pts: i64) -> Frame {
        let max = (1u32 << s.bit_depth) - 1;
        let template = frame_for(s, 0, pts);
        let planes: Vec<PlaneBuf> = dims(s.subsampling, s.width, s.height)
            .into_iter()
            .zip(template.interpretation().layout.planes().iter().copied())
            .enumerate()
            .map(|(c, ((pw, ph), fmt))| {
                let v = move |x: usize, y: usize| {
                    let t = (x * 3 + y * 2 + i * 4 + c * 40) as u32 % 200 + 20;
                    (t * max / 255) as u16
                };
                let codes = (0..ph).flat_map(move |y| (0..pw).map(move |x| v(x, y)));
                if s.bit_depth == 8 {
                    PlaneBuf::from_samples(
                        codes.map(|v| v as u8).collect(),
                        pw as u32,
                        ph as u32,
                        fmt,
                    )
                    .unwrap()
                } else {
                    PlaneBuf::from_samples(codes.collect(), pw as u32, ph as u32, fmt).unwrap()
                }
            })
            .collect();
        Frame::new(
            Arc::new(OwnedPlanes::new(planes)),
            Arc::clone(template.interpretation()),
            FrameTiming::at(Timestamp::new(pts, TB)).with_duration_ticks(40),
            Presentation::default(),
        )
    }

    /// `f`'s planes at wider strides, each padded differently, with garbage
    /// that is out of range at 10 bits. Only the last row of each plane goes
    /// without padding, so these are the exact minimum buffers.
    fn with_padding(f: &Frame, garbage: u16) -> Frame {
        let mapped = f.map().unwrap();
        let planes: Vec<PlaneBuf> = (0..mapped.plane_count())
            .map(|c| {
                let plane = mapped.plane(c).unwrap();
                let (pw, ph) = (plane.width() as usize, plane.height() as usize);
                let stride = pw + 3 + c * 4;
                let needed = (ph - 1) * stride + pw;
                let fmt = plane.format();
                match fmt.sample() {
                    zenpixels::SampleType::U8 => {
                        let mut out = vec![garbage as u8; needed];
                        for y in 0..ph {
                            let row = plane.row_as::<u8>(y as u32).unwrap();
                            out[y * stride..y * stride + pw].copy_from_slice(&row[..pw]);
                        }
                        PlaneBuf::from_samples_strided(
                            out,
                            pw as u32,
                            ph as u32,
                            zenpixels::SampleStride::new(stride),
                            fmt,
                        )
                        .unwrap()
                    }
                    zenpixels::SampleType::U16 => {
                        let mut out = vec![garbage; needed];
                        for y in 0..ph {
                            let row = plane.row_as::<u16>(y as u32).unwrap();
                            out[y * stride..y * stride + pw].copy_from_slice(&row[..pw]);
                        }
                        PlaneBuf::from_samples_strided(
                            out,
                            pw as u32,
                            ph as u32,
                            zenpixels::SampleStride::new(stride),
                            fmt,
                        )
                        .unwrap()
                    }
                    other => panic!("unexpected sample type: {other:?}"),
                }
            })
            .collect();
        Frame::new(
            Arc::new(OwnedPlanes::new(planes)),
            Arc::clone(f.interpretation()),
            f.timing(),
            Presentation::default(),
        )
    }

    /// The session borrows the mapped planes at their strides, so a padded
    /// frame must code to the bytes of the tight one.
    #[test]
    fn padded_planes_code_to_the_bytes_of_tight_ones() {
        for (bits, sub, speed) in [
            (8, Subsampling::Yuv420, 10),
            (8, Subsampling::Yuv444, 10),
            (8, Subsampling::Mono, 10),
            (10, Subsampling::Yuv420, 10),
            (10, Subsampling::Yuv444, 6),
            (10, Subsampling::Mono, 10),
        ] {
            let what = format!("{bits}-bit {sub:?}");
            for (w, h) in [(48, 32), (64, 64), (49, 33)] {
                let s = Av1EncodeSettings::new(w, h)
                    .with_backend(Av1VideoBackend::Zenav1Svt)
                    .with_bit_depth(bits)
                    .with_subsampling(sub)
                    .with_color(Cicp::new(1, 1, 1, false))
                    .with_quantizer(80)
                    .with_speed(speed)
                    .with_key_frame_interval(1)
                    .with_threads(1);
                let tight: Vec<Frame> = (0..3).map(|i| smooth(&s, i, i as i64 * 40)).collect();
                let padded: Vec<Frame> = tight.iter().map(|f| with_padding(f, 0xFFFF)).collect();
                let mut a = Av1VideoEncoder::new(s.clone(), TB).unwrap();
                let mut b = Av1VideoEncoder::new(s, TB).unwrap();
                let (pa, pb) = (encode(&mut a, &tight), encode(&mut b, &padded));
                assert_eq!(pa.len(), 3, "{what}");
                assert_eq!(pa.len(), pb.len(), "{what}");
                for (x, y) in pa.iter().zip(&pb) {
                    assert!(x.bytes() == y.bytes(), "{what} {w}x{h}: stream differs");
                }
            }
        }
    }

    fn psnr(a: &Frame, b: &Frame, bits: u8) -> f64 {
        let (ma, mb) = (a.map().unwrap(), b.map().unwrap());
        let mut worst = f64::INFINITY;
        for c in 0..ma.plane_count() {
            let pa = ma.plane(c).unwrap();
            let pb = mb.plane(c).unwrap();
            let mut se = 0f64;
            for y in 0..pa.height() {
                for x in 0..pa.width() {
                    let d = f64::from(plane_sample_u16(&pa, x, y).unwrap())
                        - f64::from(plane_sample_u16(&pb, x, y).unwrap());
                    se += d * d;
                }
            }
            let mse = se / (pa.width() * pa.height()) as f64;
            let peak = f64::from((1u32 << bits) - 1);
            worst = worst.min(10.0 * (peak * peak / mse.max(1e-9)).log10());
        }
        worst
    }

    fn svt(bits: u8, sub: Subsampling, kfi: u64) -> Av1EncodeSettings {
        Av1EncodeSettings::new(48, 32)
            .with_backend(Av1VideoBackend::Zenav1Svt)
            .with_bit_depth(bits)
            .with_subsampling(sub)
            .with_color(Cicp::new(1, 1, 1, false))
            .with_quantizer(80)
            .with_speed(10)
            .with_key_frame_interval(kfi)
            .with_threads(1)
    }

    #[test]
    fn svt_streams_decode_with_their_timing_and_key_frames() {
        for (bits, sub, kfi) in [
            (8, Subsampling::Yuv420, 1),
            (8, Subsampling::Yuv420, 3),
            (8, Subsampling::Yuv444, 1),
            (8, Subsampling::Mono, 1),
            (8, Subsampling::Mono, 3),
            (10, Subsampling::Yuv420, 1),
            (10, Subsampling::Yuv420, 4),
            (10, Subsampling::Mono, 1),
        ] {
            let name = format!("{bits}-bit {sub:?} kfi {kfi}");
            let s = svt(bits, sub, kfi);
            let pts = [0i64, 40, 80, 125, 160, 200, 240];
            let frames: Vec<Frame> = pts
                .iter()
                .enumerate()
                .map(|(i, &t)| smooth(&s, i, t))
                .collect();
            let mut enc = Av1VideoEncoder::new(s, TB).unwrap();
            let packets = encode(&mut enc, &frames);
            assert_eq!(packets.len(), frames.len(), "{name}");
            let got: Vec<i64> = packets.iter().map(|p| p.pts().unwrap().ticks()).collect();
            assert_eq!(got, pts, "{name}");
            let keys: Vec<bool> = packets
                .iter()
                .map(|p| p.random_access() == RandomAccess::Yes)
                .collect();
            let want: Vec<bool> = (0..frames.len())
                .map(|i| (i as u64).is_multiple_of(kfi))
                .collect();
            assert_eq!(keys, want, "{name}: random-access flags");
            let decoded = decode(&enc, &packets);
            assert_eq!(decoded.len(), frames.len(), "{name}");
            for (i, f) in decoded.iter().enumerate() {
                assert_eq!(f.timing().pts.unwrap().ticks(), pts[i], "{name}");
                assert_eq!(
                    f.presentation().keyframe,
                    want[i],
                    "{name} frame {i}: key frame"
                );
                assert_eq!(f.interpretation().layout.subsampling(), sub, "{name}");
                assert_eq!(
                    f.interpretation()
                        .uniform_code_encoding()
                        .unwrap()
                        .code_bits(),
                    bits,
                    "{name}"
                );
                assert_eq!(
                    f.interpretation().color.bitstream,
                    Some(Cicp::new(1, 1, 1, false)),
                    "{name}: colour"
                );
                let q = psnr(f, &frames[i], bits);
                assert!(q > 30.0, "{name} frame {i}: PSNR {q:.1} dB");
            }
        }
    }

    #[test]
    fn svt_sessions_meet_the_encoder_contract() {
        for queue in [1, 64] {
            let s = svt(8, Subsampling::Yuv420, 1).with_output_pull_threshold(queue);
            let frames: Vec<Frame> = (0..9).map(|i| smooth(&s, i, i as i64 * 40)).collect();
            check_video_encoder_contract(|| Av1VideoEncoder::new(s.clone(), TB).unwrap(), &frames)
                .unwrap_or_else(|e| panic!("queue {queue}: {e:?}"));
        }
    }

    #[test]
    fn svt_av1c_matches_the_sequence_header() {
        const SEQUENCE_HEADER: u8 = 1;
        for (bits, sub, siting, kfi) in [
            (8, Subsampling::Yuv420, ChromaSiting::Left, 1),
            (8, Subsampling::Yuv420, ChromaSiting::Unknown, 1),
            (8, Subsampling::Yuv444, ChromaSiting::Unknown, 1),
            (8, Subsampling::Mono, ChromaSiting::Unknown, 1),
            (10, Subsampling::Yuv420, ChromaSiting::TopLeft, 1),
        ] {
            let name = format!("{bits}-bit {sub:?} {siting:?}");
            let s = svt(bits, sub, kfi).with_siting(siting);
            let mut enc = Av1VideoEncoder::new(s.clone(), TB).unwrap();
            let record = enc.output_config().unwrap().clone();
            let b = record.private.as_deref().unwrap().to_vec();
            let av1c = [
                u32::from(b[1] >> 5),
                u32::from(b[1] & 0x1F),
                u32::from(b[2] >> 7),
                u32::from(b[2] >> 6 & 1),
                u32::from(b[2] >> 5 & 1),
                u32::from(b[2] >> 4 & 1),
                u32::from(b[2] >> 3 & 1),
                u32::from(b[2] >> 2 & 1),
                u32::from(b[2] & 3),
            ];
            let packets = encode(&mut enc, &[smooth(&s, 0, 0)]);
            let seq = obus(packets[0].bytes())
                .into_iter()
                .find(|(kind, _)| *kind == SEQUENCE_HEADER)
                .map(|(_, bytes)| bytes)
                .expect("a key frame carries the sequence header");
            assert_eq!(av1c, sequence_header_fields(&seq), "{name}");
        }
    }

    #[test]
    fn svt_inter_repro26_decodes_and_compresses_vs_all_intra() {
        let s_inter = svt(8, Subsampling::Yuv420, 3);
        let s_intra = svt(8, Subsampling::Yuv420, 1);
        let pts = [0i64, 40, 80, 120, 160, 200, 240];
        let frames: Vec<Frame> = pts
            .iter()
            .enumerate()
            .map(|(i, &t)| smooth(&s_inter, i, t))
            .collect();

        let mut enc_inter = Av1VideoEncoder::new(s_inter, TB).unwrap();
        let pkts_inter = encode(&mut enc_inter, &frames);
        let mut enc_intra = Av1VideoEncoder::new(s_intra, TB).unwrap();
        let pkts_intra = encode(&mut enc_intra, &frames);

        let bytes_inter: usize = pkts_inter.iter().map(|p| p.bytes().len()).sum();
        let bytes_intra: usize = pkts_intra.iter().map(|p| p.bytes().len()).sum();
        assert!(
            bytes_inter < bytes_intra,
            "inter GOP ({bytes_inter} B) should be smaller than all-intra ({bytes_intra} B)"
        );

        let decoded = decode(&enc_inter, &pkts_inter);
        assert_eq!(decoded.len(), frames.len());
        for (i, f) in decoded.iter().enumerate() {
            let q = psnr(f, &frames[i], 8);
            assert!(q > 30.0, "inter frame {i} PSNR {q:.1} dB");
        }
    }

    #[test]
    fn svt_refuses_what_it_cannot_code() {
        let bad = |s: Av1EncodeSettings| Av1VideoEncoder::new(s, TB).unwrap_err();
        for s in [
            svt(8, Subsampling::Yuv422, 1),
            svt(12, Subsampling::Yuv420, 1),
            svt(10, Subsampling::Yuv444, 1),
            svt(8, Subsampling::Yuv444, 3),
            svt(10, Subsampling::Mono, 3),
            svt(10, Subsampling::Yuv420, 3).with_quantizer(0),
            svt(8, Subsampling::Mono, 3).with_quantizer(0),
        ] {
            let what = format!("{s:?}");
            assert!(
                matches!(bad(s), Av1SessionError::Configuration(_)),
                "{what}"
            );
        }
    }
}

#[test]
fn owned_stops_are_polled_inside_the_encoder_backend() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use enough::{Stop, StopReason};
    #[derive(Default)]
    struct Probe(AtomicUsize);
    impl Stop for Probe {
        fn check(&self) -> Result<(), StopReason> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    let owned = Arc::new(Probe::default());
    let s = settings(8, Subsampling::Yuv420, 32, 32);
    let f = frame_for(&s, 0, 0);
    let mut enc = Av1VideoEncoder::new(s, TB)
        .unwrap()
        .with_stop(owned.clone());
    assert!(matches!(
        enc.send(&f, Some(&NoPulse)),
        Ok(SendStatus::Accepted)
    ));
    enc.end_input(None).unwrap();
    let before = owned.0.load(Ordering::Relaxed);
    assert!(matches!(enc.receive(Some(&NoPulse)), Ok(Receive::Ready(_))));
    // The adapter checks before/after pull. More polls prove the owned
    // token reached zenrav1e rather than just the session boundary.
    assert!(owned.0.load(Ordering::Relaxed) - before > 2);

    {
        let owned = Arc::new(Probe::default());
        let s = settings(8, Subsampling::Yuv420, 32, 32)
            .with_backend(zenavif::media::Av1VideoBackend::Zenav1Svt)
            .with_key_frame_interval(1);
        let f = frame_for(&s, 0, 0);
        let mut enc = Av1VideoEncoder::new(s, TB)
            .unwrap()
            .with_stop(owned.clone());
        assert!(matches!(
            enc.send(&f, Some(&NoPulse)),
            Ok(SendStatus::Accepted)
        ));
        // Two checks surround encoding in the adapter; the pipeline must
        // also have polled the supplied owned token.
        assert!(owned.0.load(Ordering::Relaxed) > 2);
    }
}

#[test]
fn an_owned_decoder_stop_cancels_with_an_unstoppable_call_token() {
    use enough::{Stop, StopReason};
    struct Tripped;
    impl Stop for Tripped {
        fn check(&self) -> Result<(), StopReason> {
            Err(StopReason::Cancelled)
        }
    }
    let mut decoder = Av1VideoDecoder::new().unwrap().with_stop(Arc::new(Tripped));
    assert!(matches!(
        decoder.configure(&CodecConfig::new(CodecId::Av1, TB), Some(&NoPulse)),
        Err(SessionError::Cancelled(StopReason::Cancelled))
    ));
}

#[test]
fn absent_call_pulses_keep_owned_stops_active_for_every_session_call() {
    use enough::{Stop, StopReason};
    struct Tripped(StopReason);
    impl Stop for Tripped {
        fn check(&self) -> Result<(), StopReason> {
            Err(self.0)
        }
    }
    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        let owned = Arc::new(Tripped(reason));
        let mut decoder = Av1VideoDecoder::new().unwrap().with_stop(owned.clone());
        let config = CodecConfig::new(CodecId::Av1, TB);
        assert!(matches!(decoder.configure(&config, None),
            Err(SessionError::Cancelled(actual)) if actual == reason));
        let mut packet = Packet::from_vec(vec![0x12, 0]).unwrap();
        let original = packet.bytes().to_vec();
        assert!(matches!(decoder.send(&mut packet, None),
            Err(SessionError::Cancelled(actual)) if actual == reason));
        assert_eq!(packet.bytes(), original);
        assert!(matches!(decoder.receive(None),
            Err(SessionError::Cancelled(actual)) if actual == reason));

        let s = settings(8, Subsampling::Yuv420, 32, 32);
        let input = frame_for(&s, 0, 0);
        let mut encoder = Av1VideoEncoder::new(s, TB).unwrap().with_stop(owned);
        assert!(matches!(encoder.send(&input, None),
            Err(SessionError::Cancelled(actual)) if actual == reason));
        assert!(matches!(encoder.receive(None),
            Err(SessionError::Cancelled(actual)) if actual == reason));
    }
}

#[test]
fn a_stopped_call_pulse_cancels_each_session_call_before_effects() {
    use enough::{Stop, StopReason};
    use zencodec::how_far::StopOnly;
    struct Tripped(StopReason);
    impl Stop for Tripped {
        fn check(&self) -> Result<(), StopReason> {
            Err(self.0)
        }
    }
    let s = settings(8, Subsampling::Yuv420, 32, 32);
    let frames: Vec<_> = (0..2).map(|i| frame_for(&s, i, i as i64 * 40)).collect();
    let mut source = Av1VideoEncoder::new(s.clone(), TB).unwrap();
    let packets = encode(&mut source, &frames);
    let config = source.output_config().unwrap().clone();
    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        let tripped = Tripped(reason);
        let pulse = StopOnly::borrowed(&tripped);

        let mut enc = Av1VideoEncoder::new(s.clone(), TB).unwrap();
        assert!(
            matches!(enc.send(&frames[0], Some(&pulse)), Err(SessionError::Cancelled(r)) if r == reason)
        );
        assert!(
            matches!(enc.receive(Some(&pulse)), Err(SessionError::Cancelled(r)) if r == reason)
        );
        // Nothing was accepted: the same encoder still encodes both frames.
        assert_eq!(encode(&mut enc, &frames).len(), packets.len());

        let mut dec = Av1VideoDecoder::new().unwrap();
        assert!(
            matches!(dec.configure(&config, Some(&pulse)), Err(SessionError::Cancelled(r)) if r == reason)
        );
        dec.configure(&config, Some(&NoPulse)).unwrap();
        let mut first = packets[0].clone();
        assert!(
            matches!(dec.send(&mut first, Some(&pulse)), Err(SessionError::Cancelled(r)) if r == reason)
        );
        // The refused packet keeps its payload; the decoder took nothing.
        assert_eq!(first.bytes(), packets[0].bytes());
        assert!(
            matches!(dec.receive(Some(&pulse)), Err(SessionError::Cancelled(r)) if r == reason)
        );
        assert_eq!(decode_with(&mut dec, &config, &packets).len(), frames.len());
    }
}

#[test]
fn narrow_and_full_hdr_codes_survive_media_and_avif_mux() {
    use std::borrow::Cow;
    use zencodec::decode::{Decode, DecodeJob, DecoderConfig};

    for depth in [10, 12] {
        for (transfer, siting) in [(16, ChromaSiting::Left), (18, ChromaSiting::TopLeft)] {
            for full in [false, true] {
                let color = Cicp::new(9, transfer, 9, full);
                let name = format!(
                    "hdr-{depth}-{transfer}-{}",
                    if full { "full" } else { "narrow" }
                );
                let settings = settings(depth, Subsampling::Yuv420, 33, 19)
                    .with_siting(siting)
                    .with_color(color);
                let mut encoder = Av1VideoEncoder::new(settings.clone(), TB).unwrap();
                let source = frame_for(&settings, 0, 0);
                let packets = encode(&mut encoder, std::slice::from_ref(&source));
                let frames = decode(&encoder, &packets);
                assert_eq!(frames.len(), 1, "{name}");
                let frame = &frames[0];
                assert_eq!(frame.interpretation().layout.siting(), siting, "{name}");
                assert_eq!(
                    frame.interpretation().color.bitstream,
                    Some(color),
                    "{name}"
                );
                assert_eq!(planes(frame), planes(&source), "{name}");

                let mut avif = Vec::new();
                let mut mux = zenavif_serialize::Aviffy::new();
                mux.set_full_color_range(full);
                mux.set_content_light_level(1000, 333);
                mux.set_mastering_display(
                    [(8500, 39850), (6550, 2300), (35400, 14600)],
                    (15635, 16450),
                    10_000_000,
                    50,
                );
                mux.set_rotation(1);
                mux.set_mirror(0);
                mux.write(&mut avif, packets[0].bytes(), None, 33, 19, depth)
                    .unwrap();
                let parsed = zenavif_parse::AvifParser::from_bytes(&avif).unwrap();
                let nclx = parsed.nclx_color_info().expect("muxed nclx");
                assert!(
                    matches!(nclx, zenavif_parse::ColorInformation::Nclx {
                    color_primaries: 9, transfer_characteristics, matrix_coefficients: 9, full_range,
                } if *transfer_characteristics == u16::from(transfer) && *full_range == full),
                    "{name}"
                );
                let decode = |orientation| {
                    zenavif::AvifDecoderConfig::new()
                        .with_orientation(orientation)
                        .job()
                        .decoder(Cow::Borrowed(&avif), &[])
                        .unwrap()
                        .decode()
                        .unwrap()
                };
                let stored = decode(zencodec::OrientationHint::Preserve);
                let baked = decode(zencodec::OrientationHint::Correct);
                assert_eq!(stored.buffer().origin().cicp(), Some(color), "{name}");
                assert_eq!(baked.buffer().origin(), stored.buffer().origin(), "{name}");
                assert_eq!(baked.buffer().hdr(), stored.buffer().hdr(), "{name}");
                assert_eq!(
                    baked.buffer().hdr().content_light_level,
                    Some(zenpixels::ContentLightLevel::new(1000, 333)),
                    "{name}"
                );
                assert_eq!(
                    baked.buffer().hdr().mastering.unwrap().max_luminance,
                    1000.0,
                    "{name}"
                );
                assert_eq!(
                    baked.buffer().format().color().to_cicp_lossy(),
                    Some(Cicp::new(9, transfer, 0, true)),
                    "{name}"
                );
                assert_eq!((baked.width(), baked.height()), (19, 33), "{name}");
                if let Some(dir) = std::env::var_os("ZENAVIF_ZP05_WITNESSES") {
                    std::fs::write(
                        std::path::PathBuf::from(dir).join(format!("{name}.avif")),
                        &avif,
                    )
                    .unwrap();
                }
            }
        }
    }
}

#[test]
fn av1_factories_register_in_codec_set_and_roundtrip_bit_exact() {
    use zenavif::media::{Av1DecodeFactory, Av1EncodeFactory};
    use zencodec::advanced::{NamedFactory, RegistrationId};
    use zencodec::storage::StorageBudget;
    use zencodec::{CodecSet, Pulse as _, ResourceLimits};
    use zencodec_media::registry::{
        VideoDecodeFactory, VideoDecodeNeeds, VideoDecodeRole, VideoEncodeFactory,
        VideoEncodeNeeds, VideoEncodeRole,
    };
    use zencodec_media::resources::JobResources;

    let set = CodecSet::new()
        .with_role::<VideoEncodeRole>(
            [CodecId::Av1],
            NamedFactory::new(
                RegistrationId::new("org.imazen.av1.zenrav1e").unwrap(),
                env!("CARGO_PKG_VERSION"),
                Arc::new(Av1EncodeFactory::new().with_speed(10).with_quantizer(0))
                    as Arc<dyn VideoEncodeFactory>,
            ),
        )
        .unwrap()
        .with_role::<VideoDecodeRole>(
            [CodecId::Av1],
            NamedFactory::new(
                RegistrationId::new("org.imazen.av1.rav1d").unwrap(),
                env!("CARGO_PKG_VERSION"),
                Arc::new(Av1DecodeFactory::new()) as Arc<dyn VideoDecodeFactory>,
            ),
        )
        .unwrap();

    let run = JobResources::new(
        ResourceLimits::none(),
        StorageBudget::new(64 << 20, 1024),
        NoPulse.share().unwrap(),
    );

    let s = settings(8, Subsampling::Yuv420, 32, 32).with_quantizer(0);
    let src = frame_for(&s, 0, 0);

    let enc_factory = set
        .factories::<VideoEncodeRole>(&CodecId::Av1)
        .next()
        .unwrap()
        .factory
        .clone();
    // Continuous 8-frame streaming encode at the exact minimum quoted in-flight bound (5)
    // must emit packets smoothly before end_input without hitting an in-flight bound error.
    let enc_needs = VideoEncodeNeeds::new(CodecId::Av1, Arc::clone(src.interpretation()), TB, 5)
        .with_fidelity(zencodec::encode::Fidelity::Lossless);
    let enc_plan = enc_factory.quote(&enc_needs, &run).unwrap();
    let mut enc = enc_factory.open_send(&enc_plan, &run).unwrap();
    let mut packets = Vec::new();
    for i in 0..8u32 {
        let f = frame_for(&s, i as usize, i64::from(i) * 3000);
        loop {
            match enc.send(&f, None).unwrap() {
                SendStatus::Accepted => break,
                SendStatus::ReceivePending => {
                    if let Receive::Ready(p) = enc.receive(None).unwrap() {
                        packets.push(p);
                    }
                }
                _ => {}
            }
        }
        while let Receive::Ready(p) = enc.receive(None).unwrap() {
            packets.push(p);
        }
    }
    assert!(
        !packets.is_empty(),
        "continuous 8-frame streaming at max_in_flight=5 must emit packets before end_input"
    );
    enc.end_input(None).unwrap();
    loop {
        match enc.receive(None).unwrap() {
            Receive::Ready(p) => packets.push(p),
            Receive::EndOfStream => break,
            Receive::NeedInput => panic!("unexpected NeedInput during flush"),
            _ => {}
        }
    }
    assert_eq!(packets.len(), 8);
    let out_cfg = enc.output_config().unwrap().clone();

    let dec_factory = set
        .factories::<VideoDecodeRole>(&CodecId::Av1)
        .next()
        .unwrap()
        .factory
        .clone();
    // Tighter held-picture cap than AV1's 8 ref slots + 1 caller lease must refuse honestly.
    assert!(
        dec_factory
            .quote(&out_cfg, &VideoDecodeNeeds::new((32, 32), 8), &run)
            .is_err()
    );
    // Narrow accepted_layouts without av1C must be refused; with matching av1C accepted.
    let mut no_av1c_cfg = out_cfg.clone();
    no_av1c_cfg.private = None;
    let mut only_8_420 = VideoDecodeNeeds::new((32, 32), 9);
    only_8_420.accepted_layouts = Arc::from([src.interpretation().layout.clone()]);
    assert!(dec_factory.quote(&no_av1c_cfg, &only_8_420, &run).is_err());
    assert!(dec_factory.quote(&out_cfg, &only_8_420, &run).is_ok());

    // max_held_pictures = 9 allows 8 refs + 1 caller-leased picture at a time.
    let dec_needs = VideoDecodeNeeds::new((32, 32), 9);
    let dec_plan = dec_factory.quote(&out_cfg, &dec_needs, &run).unwrap();
    let mut dec = dec_factory.open_send(&dec_plan, &run).unwrap();
    let mut p_idx = 0usize;
    let mut received_count = 0usize;
    let mut first_frame_planes = None;
    while p_idx < packets.len() {
        let mut p = packets[p_idx].clone();
        match dec.send(&mut p, None).unwrap() {
            SendStatus::Accepted => p_idx += 1,
            SendStatus::ReceivePending => {
                if let Receive::Ready(f) = dec.receive(None).unwrap() {
                    if first_frame_planes.is_none() {
                        first_frame_planes = Some(planes(&f));
                    }
                    received_count += 1;
                    drop(f);
                }
            }
            _ => {}
        }
        while let Receive::Ready(f) = dec.receive(None).unwrap() {
            if first_frame_planes.is_none() {
                first_frame_planes = Some(planes(&f));
            }
            received_count += 1;
            drop(f);
        }
    }
    dec.end_input(None).unwrap();
    loop {
        match dec.receive(None).unwrap() {
            Receive::Ready(f) => {
                if first_frame_planes.is_none() {
                    first_frame_planes = Some(planes(&f));
                }
                received_count += 1;
                drop(f);
            }
            Receive::EndOfStream => break,
            Receive::NeedInput => panic!("unexpected NeedInput during decode flush"),
            _ => {}
        }
    }
    assert_eq!(received_count, 8);
    assert_eq!(first_frame_planes.unwrap(), planes(&src));

    // Retaining 2 caller pictures simultaneously when max_held_pictures = 9 (1 caller lease) fails.
    let mut lease_dec = dec_factory.open_send(&dec_plan, &run).unwrap();
    let mut held_frames = Vec::new();
    let mut hit_lease_limit = false;
    for p in &packets {
        let mut pkt = p.clone();
        let _ = lease_dec.send(&mut pkt, None);
        loop {
            match lease_dec.receive(None) {
                Ok(Receive::Ready(f)) => held_frames.push(f),
                Ok(_) => break,
                Err(_) => {
                    hit_lease_limit = true;
                    break;
                }
            }
        }
        if hit_lease_limit {
            break;
        }
    }
    if !hit_lease_limit {
        let _ = lease_dec.end_input(None);
        loop {
            match lease_dec.receive(None) {
                Ok(Receive::Ready(f)) => held_frames.push(f),
                Ok(Receive::EndOfStream | Receive::NeedInput) => break,
                Ok(_) => {}
                Err(_) => {
                    hit_lease_limit = true;
                    break;
                }
            }
        }
    }
    assert!(
        hit_lease_limit && held_frames.len() == 1,
        "max_held_pictures=9 must cap caller-held pictures at 1"
    );
    drop(held_frames);

    // Oversized decoded frame past admitted maximum_coded_extent must be refused at receive.
    let small_plan = dec_factory
        .quote(&out_cfg, &VideoDecodeNeeds::new((16, 16), 9), &run)
        .unwrap();
    let mut small_dec = dec_factory.open_send(&small_plan, &run).unwrap();
    let mut p0 = packets[0].clone();
    let _ = small_dec.send(&mut p0, None);
    let _ = small_dec.end_input(None);
    assert!(
        small_dec.receive(None).is_err(),
        "32x32 AV1 frame must be refused when admitted maximum_coded_extent is 16x16"
    );

    // Shifted 10-bit layout, width 65536, and max_in_flight_frames < 5 must be refused in quote.
    let shifted_enc = SampleEncoding::new(SampleType::U16, 10, 6).unwrap();
    let shifted_layout = layout(
        Subsampling::Yuv420,
        ChromaSiting::Unknown,
        shifted_enc,
        vec![PlaneRole::Y, PlaneRole::Cb, PlaneRole::Cr],
    )
    .unwrap();
    let shifted_interp = Arc::new(FrameInterpretation::new(
        FrameGeometry::full(32, 32),
        shifted_layout,
    ));
    assert!(
        enc_factory
            .quote(
                &VideoEncodeNeeds::new(CodecId::Av1, shifted_interp, TB, 5),
                &run
            )
            .is_err(),
        "shifted 10-bit layout must be refused in quote"
    );
    let huge_interp = Arc::new(FrameInterpretation::new(
        FrameGeometry::full(65536, 32),
        src.interpretation().layout.clone(),
    ));
    assert!(
        enc_factory
            .quote(
                &VideoEncodeNeeds::new(CodecId::Av1, huge_interp, TB, 5),
                &run
            )
            .is_err(),
        "width 65536 exceeds zenrav1e u16::MAX and must be refused statically in quote"
    );
    assert!(
        enc_factory
            .quote(
                &VideoEncodeNeeds::new(CodecId::Av1, Arc::clone(src.interpretation()), TB, 4),
                &run
            )
            .is_err(),
        "max_in_flight_frames = 4 must be refused for zenrav1e"
    );

    // PR 3B delta #4 regression: 4:4:4 AV1 stream with unspecified bitstream matrix (2) +
    // container matrix 0 (identity/GBR) -> GBR-only accepted_layouts succeeds in BOTH quote
    // and decode, emitting [Green, Blue, Red] plane roles.
    let mut enc444_settings = settings(8, Subsampling::Yuv444, 32, 32);
    enc444_settings.color = Cicp::new(2, 2, 2, true);
    let mut enc444 = Av1VideoEncoder::new(enc444_settings, TB).unwrap();
    let src444 = frame(0, 8, Subsampling::Yuv444, 32, 32, 0);
    let pkts444 = encode(&mut enc444, &[src444]);
    assert_eq!(pkts444.len(), 1);
    let mut cfg444 = enc444.output_config().unwrap().clone();
    cfg444.video = Some(
        zencodec_media::track::VideoTrackInfo::new(32, 32).with_color(Cicp::new(1, 13, 0, true)),
    );
    let enc8 = SampleEncoding::new(SampleType::U8, 8, 0).unwrap();
    let gbr_only_layout = layout(
        Subsampling::Yuv444,
        ChromaSiting::Unknown,
        enc8,
        vec![PlaneRole::G, PlaneRole::B, PlaneRole::R],
    )
    .unwrap();
    let mut gbr_need = VideoDecodeNeeds::new((32, 32), 9);
    gbr_need.accepted_layouts = Arc::from([gbr_only_layout.clone()]);
    let gbr_plan = dec_factory.quote(&cfg444, &gbr_need, &run).unwrap();
    let mut gbr_dec = dec_factory.open_send(&gbr_plan, &run).unwrap();
    let mut gbr_pkt = pkts444[0].clone();
    assert!(matches!(
        gbr_dec.send(&mut gbr_pkt, None).unwrap(),
        SendStatus::Accepted
    ));
    gbr_dec.end_input(None).unwrap();
    let Receive::Ready(gbr_frame) = gbr_dec.receive(None).unwrap() else {
        panic!("expected decoded 4:4:4 GBR frame");
    };
    assert_eq!(gbr_frame.interpretation().layout, gbr_only_layout);
    assert_eq!(
        gbr_frame
            .interpretation()
            .color
            .resolved
            .map(|c| c.matrix_coefficients),
        Some(0)
    );
}
