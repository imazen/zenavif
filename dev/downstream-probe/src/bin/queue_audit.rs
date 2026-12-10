//! Measure accepted frames before the AV1 session first promises output.
#![forbid(unsafe_code)]

use std::sync::Arc;

use zenavif::media::{Av1EncodeSettings, Av1VideoEncoder};
use zencodec::NoPulse;
use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat};
use zencodec::sample::{ChromaSiting, ChromaSubsampling as Subsampling, SampleEncoding};
use zencodec::time::{TimeBase, Timestamp};
use zencodec_media::frame::{
    Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, PlaneRole, Presentation,
};
use zencodec_media::session::{Receive, SendStatus, VideoEncoder};

const U8_ENCODING: SampleEncoding = match SampleEncoding::new(zenpixels::SampleType::U8, 8, 0) {
    Ok(encoding) => encoding,
    Err(_) => panic!("valid 8-bit encoding"),
};

fn frame(index: i64) -> Frame {
    let formats = [PlaneRole::Y, PlaneRole::Cb, PlaneRole::Cr].map(|role| {
        let format = PlaneFormat::new(role, U8_ENCODING.storage())
            .try_with_packing(U8_ENCODING.to_bit_packing().unwrap())
            .unwrap();
        if matches!(role, PlaneRole::Cb | PlaneRole::Cr) {
            format.with_chroma_subsampling(Subsampling::Yuv420)
        } else {
            format
        }
    });
    let layout = PlanarLayout::new(&formats, Subsampling::Yuv420, ChromaSiting::Unknown).unwrap();
    let planes = [(32u32, 32u32), (16, 16), (16, 16)]
        .into_iter()
        .zip(formats)
        .map(|((width, height), format)| {
            PlaneBuf::from_samples(
                vec![128u8; width as usize * height as usize],
                width,
                height,
                format,
            )
            .unwrap()
        })
        .collect();
    Frame::new(
        Arc::new(OwnedPlanes::new(planes)),
        Arc::new(FrameInterpretation::new(
            FrameGeometry::full(32, 32),
            layout,
        )),
        FrameTiming::at(Timestamp::new(index * 40, TimeBase::MILLIS)).with_duration_ticks(40),
        Presentation::default(),
    )
}

fn main() {
    println!(
        "speed\tconfigured_max_queued_frames\trdo_lookahead_frames\taccepted_before_first_backpressure\texcess"
    );
    for (speed, cap) in [(10, 1), (10, 3), (6, 2), (6, 64)] {
        let settings = Av1EncodeSettings::new(32, 32)
            .with_speed(speed)
            .with_threads(1)
            .with_output_pull_threshold(cap);
        let mut encoder = Av1VideoEncoder::new(settings, TimeBase::MILLIS).unwrap();
        let mut accepted = 0usize;
        let mut pending = false;
        for index in 0..128 {
            match encoder.send(&frame(index), Some(&NoPulse)).unwrap() {
                SendStatus::Accepted => accepted += 1,
                SendStatus::ReceivePending => {
                    let Receive::Ready(packet) = encoder.receive(Some(&NoPulse)).unwrap() else {
                        panic!("backpressure did not provide output");
                    };
                    assert_eq!(packet.pts(), Some(Timestamp::new(0, TimeBase::MILLIS)));
                    pending = true;
                    break;
                }
                other => panic!("unknown send status: {other:?}"),
            }
        }
        assert!(pending, "no backpressure after 128 accepted frames");
        let lookahead = zenrav1e::prelude::EncoderConfig::with_speed_preset(speed)
            .speed_settings
            .rdo_lookahead_frames;
        println!(
            "{speed}\t{cap}\t{lookahead}\t{accepted}\t{}",
            accepted.saturating_sub(cap)
        );
    }
}
