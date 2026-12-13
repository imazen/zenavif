//! zenmp4's demuxer on hand-built files: progressive (moov first and last),
//! fragmented, the media testkit's contract and seek checks, and malformed
//! input. FFmpeg-written files are covered by `scripts/ffmpeg-oracle.sh`.

use core::num::NonZeroU32;
use zencodec::NoPulse;
use zencodec::time::{FrameDuration, TimeBase, Timestamp};
use zencodec_io::SliceCursor;
use zencodec_media::container::{
    DemuxEvent, DemuxStage, Demuxer, Input, InputRequest, SeekMode, SeekScope, SeekTarget,
};
use zencodec_media::limits::MediaLimits;
use zencodec_media::packet::{Packet, RandomAccess};
use zencodec_media::timeline::{EditRate, EditSegment, TrackTiming};
use zencodec_media::track::{CodecId, TrackInfo, TrackKind};
use zencodec_media_testkit::{check_demuxer_contract, check_demuxer_seek};
use zenmp4::Mp4Demuxer;
use zenpixels::Cicp;

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version];
    b.extend_from_slice(&flags.to_be_bytes()[1..]);
    b.extend_from_slice(body);
    bx(kind, &b)
}

fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

const AV1C: [u8; 4] = [0x81, 0x00, 0x0C, 0x00];
const DOPS: [u8; 11] = [0, 2, 0x01, 0x38, 0, 0, 0xBB, 0x80, 0, 0, 0];

fn video_entry() -> Vec<u8> {
    let mut b = vec![0u8; 6];
    b.extend_from_slice(&1u16.to_be_bytes());
    b.extend_from_slice(&[0u8; 16]);
    b.extend_from_slice(&64u16.to_be_bytes());
    b.extend_from_slice(&48u16.to_be_bytes());
    b.extend_from_slice(&[0, 0x48, 0, 0, 0, 0x48, 0, 0, 0, 0, 0, 0, 0, 1]);
    b.extend_from_slice(&[0u8; 32]);
    b.extend_from_slice(&[0, 0x18, 0xFF, 0xFF]);
    b.extend_from_slice(&bx(b"av1C", &AV1C));
    let mut colr = b"nclx".to_vec();
    colr.extend_from_slice(&[0, 9, 0, 16, 0, 9, 0x80]);
    b.extend_from_slice(&bx(b"colr", &colr));
    b.extend_from_slice(&bx(b"pasp", &u32s(&[4, 3])));
    bx(b"av01", &b)
}

fn audio_entry() -> Vec<u8> {
    let mut b = vec![0u8; 6];
    b.extend_from_slice(&1u16.to_be_bytes());
    b.extend_from_slice(&[0u8; 8]);
    b.extend_from_slice(&2u16.to_be_bytes());
    b.extend_from_slice(&16u16.to_be_bytes());
    b.extend_from_slice(&[0u8; 4]);
    b.extend_from_slice(&(48_000u32 << 16).to_be_bytes());
    b.extend_from_slice(&bx(b"dOps", &DOPS));
    bx(b"Opus", &b)
}

fn stsd(entry: Vec<u8>) -> Vec<u8> {
    let mut b = 1u32.to_be_bytes().to_vec();
    b.extend_from_slice(&entry);
    full(b"stsd", 0, 0, &b)
}

fn trak(
    id: u32,
    handler: &[u8; 4],
    timescale: u32,
    entry: Vec<u8>,
    tables: &[Vec<u8>],
    edts: Option<Vec<u8>>,
) -> Vec<u8> {
    let mut tkhd = vec![0u8; 8];
    tkhd.extend_from_slice(&id.to_be_bytes());
    tkhd.extend_from_slice(&[0u8; 72]);
    let mut mdhd = vec![0u8; 8];
    mdhd.extend_from_slice(&timescale.to_be_bytes());
    mdhd.extend_from_slice(&0u32.to_be_bytes());
    mdhd.extend_from_slice(&[0u8; 4]);
    let mut hdlr = vec![0u8; 4];
    hdlr.extend_from_slice(handler);
    hdlr.extend_from_slice(&[0u8; 13]);
    let mut stbl = stsd(entry);
    for t in tables {
        stbl.extend_from_slice(t);
    }
    let minf = bx(b"minf", &bx(b"stbl", &stbl));
    let mdia = bx(
        b"mdia",
        &cat(&[full(b"mdhd", 0, 0, &mdhd), full(b"hdlr", 0, 0, &hdlr), minf]),
    );
    let mut parts = vec![full(b"tkhd", 0, 3, &tkhd)];
    if let Some(e) = edts {
        parts.push(e);
    }
    parts.push(mdia);
    bx(b"trak", &cat(&parts))
}

fn mvhd(timescale: u32) -> Vec<u8> {
    let mut b = vec![0u8; 8];
    b.extend_from_slice(&timescale.to_be_bytes());
    b.extend_from_slice(&[0u8; 84]);
    full(b"mvhd", 0, 0, &b)
}

fn payload(track: u32, i: usize) -> Vec<u8> {
    let len = 5 + (i * 7 + track as usize * 3) % 23;
    (0..len)
        .map(|j| (track as usize * 101 + i * 13 + j) as u8)
        .collect()
}

/// What a test expects of one packet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Want {
    track: u32,
    pts: i64,
    dts: i64,
    duration: u64,
    key: bool,
    ordinal: u64,
    bytes: Vec<u8>,
}

fn got(p: &Packet) -> Want {
    Want {
        track: p.track(),
        pts: p.pts().unwrap().ticks(),
        dts: p.dts().unwrap().ticks(),
        duration: p.duration_ticks().unwrap(),
        key: p.random_access() == RandomAccess::Yes,
        ordinal: p.ordinal().unwrap(),
        bytes: p.bytes().to_vec(),
    }
}

/// A progressive file: video (timescale 1000, 6 samples, B-frame ctts,
/// key frames 1 and 4, an edit list with a leading empty edit) and Opus
/// (timescale 48000, 4 samples, co64), interleaved chunk by chunk.
/// Returns the file and the packets in file order.
fn progressive(moov_first: bool) -> (Vec<u8>, Vec<Want>) {
    // Chunks: V[0,1] A[0,1] V[2,3,4] A[2,3] V[5].
    let layout: [(u32, &[usize]); 5] = [
        (1, &[0, 1]),
        (2, &[0, 1]),
        (1, &[2, 3, 4]),
        (2, &[2, 3]),
        (1, &[5]),
    ];
    let v_dts = [0i64, 40, 80, 120, 160, 200];
    let v_cts = [80i64, 0, 0, 80, 0, 0];
    let v_dur = [40u64; 6];
    let v_key = [true, false, false, true, false, false];
    let a_dur = [960u64, 960, 960, 480];
    let mut mdat_body = Vec::new();
    let mut chunk_offsets: [Vec<u64>; 2] = [vec![], vec![]];
    let mut by_offset = Vec::new();
    // Offsets are relative to mdat body start; fixed up below.
    for (track, samples) in layout {
        chunk_offsets[track as usize - 1].push(mdat_body.len() as u64);
        for &i in samples {
            let p = payload(track, i);
            by_offset.push((mdat_body.len(), track, i));
            mdat_body.extend_from_slice(&p);
        }
    }
    let build_moov = |base: u64| -> Vec<u8> {
        let v_sizes: Vec<u32> = (0..6).map(|i| payload(1, i).len() as u32).collect();
        let a_sizes: Vec<u32> = (0..4).map(|i| payload(2, i).len() as u32).collect();
        let mut stsz_v = vec![0u8; 4];
        stsz_v.extend_from_slice(&6u32.to_be_bytes());
        stsz_v.extend_from_slice(&u32s(&v_sizes));
        let mut stsz_a = vec![0u8; 4];
        stsz_a.extend_from_slice(&4u32.to_be_bytes());
        stsz_a.extend_from_slice(&u32s(&a_sizes));
        let v_off: Vec<u32> = chunk_offsets[0].iter().map(|o| (o + base) as u32).collect();
        let mut stco = (v_off.len() as u32).to_be_bytes().to_vec();
        stco.extend_from_slice(&u32s(&v_off));
        let mut co64 = (chunk_offsets[1].len() as u32).to_be_bytes().to_vec();
        for o in &chunk_offsets[1] {
            co64.extend_from_slice(&(o + base).to_be_bytes());
        }
        let video = trak(
            1,
            b"vide",
            1000,
            video_entry(),
            &[
                full(b"stts", 0, 0, &u32s(&[1, 6, 40])),
                full(b"ctts", 0, 0, &u32s(&[4, 1, 80, 2, 0, 1, 80, 2, 0])),
                full(b"stsc", 0, 0, &u32s(&[3, 1, 2, 1, 2, 3, 1, 3, 1, 1])),
                full(b"stsz", 0, 0, &stsz_v),
                full(b"stco", 0, 0, &stco),
                full(b"stss", 0, 0, &u32s(&[2, 1, 4])),
            ],
            // 500 movie ticks (movie timescale 1000) empty, then media time 80.
            Some(bx(
                b"edts",
                &full(
                    b"elst",
                    0,
                    0,
                    &u32s(&[2, 500, u32::MAX, 0x0001_0000, 240, 80, 0x0001_0000]),
                ),
            )),
        );
        let audio = trak(
            2,
            b"soun",
            48_000,
            audio_entry(),
            &[
                full(b"stts", 0, 0, &u32s(&[2, 3, 960, 1, 480])),
                full(b"stsc", 0, 0, &u32s(&[1, 1, 2, 1])),
                full(b"stsz", 0, 0, &stsz_a),
                full(b"co64", 0, 0, &co64),
            ],
            None,
        );
        bx(b"moov", &cat(&[mvhd(1000), video, audio]))
    };
    let ftyp = bx(b"ftyp", b"isom\0\0\0\0isomav01");
    let mdat_header_len = 8u64;
    let file = if moov_first {
        let moov_len = build_moov(0).len() as u64;
        let base = ftyp.len() as u64 + moov_len + mdat_header_len;
        cat(&[ftyp.clone(), build_moov(base), bx(b"mdat", &mdat_body)])
    } else {
        let base = ftyp.len() as u64 + mdat_header_len;
        cat(&[ftyp.clone(), bx(b"mdat", &mdat_body), build_moov(base)])
    };
    let mut want = Vec::new();
    let mut a_dts = 0i64;
    let mut a_times = Vec::new();
    for d in a_dur {
        a_times.push(a_dts);
        a_dts += d as i64;
    }
    for (_, track, i) in by_offset {
        want.push(if track == 1 {
            Want {
                track: 0,
                pts: v_dts[i] + v_cts[i],
                dts: v_dts[i],
                duration: v_dur[i],
                key: v_key[i],
                ordinal: i as u64,
                bytes: payload(1, i),
            }
        } else {
            Want {
                track: 1,
                pts: a_times[i],
                dts: a_times[i],
                duration: a_dur[i],
                key: true,
                ordinal: i as u64,
                bytes: payload(2, i),
            }
        });
    }
    (file, want)
}

/// A fragmented file: video only (timescale 90000), trex defaults
/// (duration 3000, non-sync), two fragments with tfdt, the first trun with
/// first-sample flags (sync) and per-sample sizes and composition offsets,
/// the second with a tfhd default size.
fn fragmented() -> (Vec<u8>, Vec<Want>) {
    fragmented_with_edts(None)
}

fn fragmented_with_edts(edts: Option<Vec<u8>>) -> (Vec<u8>, Vec<Want>) {
    let ftyp = bx(b"ftyp", b"iso5\0\0\0\0iso5");
    let mut trex = 1u32.to_be_bytes().to_vec();
    trex.extend_from_slice(&u32s(&[1, 3000, 0, 0x0001_0000]));
    let moov = bx(
        b"moov",
        &cat(&[
            mvhd(1000),
            trak(1, b"vide", 90_000, video_entry(), &[], edts),
            bx(b"mvex", &full(b"trex", 0, 0, &trex)),
        ]),
    );
    let mut file = cat(&[ftyp, moov]);
    let mut want = Vec::new();
    // Fragment 1: 3 samples, sizes per sample, cts per sample.
    let sizes1 = [11u32, 7, 9];
    let cts1 = [6000u32, 0, 3000];
    let build =
        |seq: u32, base_dts: u64, trun: Vec<u8>, tfhd_extra: (u32, Vec<u8>), body_len: usize| {
            let mut tfhd = 1u32.to_be_bytes().to_vec();
            tfhd.extend_from_slice(&tfhd_extra.1);
            let traf = bx(
                b"traf",
                &cat(&[
                    full(b"tfhd", 0, 0x02_0000 | tfhd_extra.0, &tfhd),
                    full(b"tfdt", 1, 0, &base_dts.to_be_bytes()),
                    trun,
                ]),
            );
            let _ = body_len;
            bx(
                b"moof",
                &cat(&[full(b"mfhd", 0, 0, &seq.to_be_bytes()), traf]),
            )
        };
    // trun 1: data offset, first-sample flags, per-sample size and cts.
    let trun1_len_probe = |data_offset: i32| {
        let mut b = 3u32.to_be_bytes().to_vec();
        b.extend_from_slice(&data_offset.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes()); // first sample: sync
        for k in 0..3 {
            b.extend_from_slice(&sizes1[k].to_be_bytes());
            b.extend_from_slice(&cts1[k].to_be_bytes());
        }
        full(b"trun", 0, 0x1 | 0x4 | 0x200 | 0x800, &b)
    };
    let moof_len = build(1, 1_000_000, trun1_len_probe(0), (0, vec![]), 0).len();
    let moof1 = build(
        1,
        1_000_000,
        trun1_len_probe(moof_len as i32 + 8),
        (0, vec![]),
        0,
    );
    let mut mdat1 = Vec::new();
    for (k, &s) in sizes1.iter().enumerate() {
        let p: Vec<u8> = (0..s).map(|j| (k as u32 * 17 + j) as u8).collect();
        want.push(Want {
            track: 0,
            pts: 1_000_000 + k as i64 * 3000 + i64::from(cts1[k]),
            dts: 1_000_000 + k as i64 * 3000,
            duration: 3000,
            key: k == 0,
            ordinal: k as u64,
            bytes: p.clone(),
        });
        mdat1.extend_from_slice(&p);
    }
    file.extend_from_slice(&moof1);
    file.extend_from_slice(&bx(b"mdat", &mdat1));
    // Fragment 2: tfhd default size 5, sample flags per sample.
    let trun2 = |data_offset: i32| {
        let mut b = 2u32.to_be_bytes().to_vec();
        b.extend_from_slice(&data_offset.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes()); // sync
        b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // non-sync
        full(b"trun", 0, 0x1 | 0x400, &b)
    };
    let moof2_len = build(
        2,
        1_009_000,
        trun2(0),
        (0x10, 5u32.to_be_bytes().to_vec()),
        0,
    )
    .len();
    let moof2 = build(
        2,
        1_009_000,
        trun2(moof2_len as i32 + 8),
        (0x10, 5u32.to_be_bytes().to_vec()),
        0,
    );
    let mut mdat2 = Vec::new();
    for k in 0..2 {
        let p: Vec<u8> = (0..5).map(|j| (200 + k * 5 + j) as u8).collect();
        want.push(Want {
            track: 0,
            pts: 1_009_000 + k as i64 * 3000,
            dts: 1_009_000 + k as i64 * 3000,
            duration: 3000,
            key: k == 0,
            ordinal: 3 + k as u64,
            bytes: p.clone(),
        });
        mdat2.extend_from_slice(&p);
    }
    file.extend_from_slice(&moof2);
    file.extend_from_slice(&bx(b"mdat", &mdat2));
    (file, want)
}

fn demux_with(
    bytes: &[u8],
    limits: MediaLimits,
    window: usize,
) -> Result<(Vec<TrackInfo>, Vec<Packet>), String> {
    let mut dem = Mp4Demuxer::new(limits);
    let mut cursor = SliceCursor::new(window);
    let mut out = Vec::new();
    loop {
        let y = cursor
            .next(bytes, &mut DemuxStage(&mut dem), Some(&NoPulse))
            .map_err(|e| format!("{e:?}"))?;
        let done = y.is_finished();
        if let DemuxEvent::Packet(p) = y.into_inner() {
            out.push(p);
        }
        if done {
            use zencodec_media::container::Demuxer;
            return Ok((dem.tracks().to_vec(), out));
        }
    }
}

fn demux(bytes: &[u8]) -> Result<(Vec<TrackInfo>, Vec<Packet>), String> {
    demux_with(bytes, MediaLimits::default(), 64)
}

/// Drive the sans-I/O demuxer like a forward-only reader. Unconsumed input is
/// retained, but a request before its oldest retained byte is a hard failure:
/// satisfying it would require rewinding the source. Reads are capped at
/// `chunk` bytes and never prefetch beyond the currently requested span.
fn demux_forward(
    bytes: &[u8],
    chunk: usize,
    len_known: bool,
) -> Result<(Vec<TrackInfo>, Vec<Packet>), String> {
    let mut requests = Vec::new();
    demux_forward_logged(bytes, chunk, len_known, &mut requests)
}

/// `demux_forward`, recording every byte request as `(offset, oldest_retained,
/// length)` before the driver moves its window. The log remains useful when
/// the drive then rejects a backwards request.
fn demux_forward_logged(
    bytes: &[u8],
    chunk: usize,
    len_known: bool,
    request_log: &mut Vec<(u64, u64, u64)>,
) -> Result<(Vec<TrackInfo>, Vec<Packet>), String> {
    let total = bytes.len() as u64;
    let chunk = chunk.max(1) as u64;
    let mut dem = Mp4Demuxer::new(MediaLimits::default());
    let mut packets = Vec::new();
    let mut base = 0u64;
    let mut buf: Vec<u8> = Vec::new();
    let mut source_pos = 0u64;
    let mut steps = 0usize;
    loop {
        steps += 1;
        if steps > 100_000 {
            return Err("forward drive did not finish".into());
        }
        let mut input = Input::new(base, &buf);
        if len_known || source_pos == total {
            input.total_len = Some(total);
        }
        let progress = dem.step(input, None).map_err(|e| format!("{e:?}"))?;
        if progress.consumed > buf.len() {
            return Err(format!(
                "consumed {} from only {} retained bytes",
                progress.consumed,
                buf.len()
            ));
        }
        buf.drain(..progress.consumed);
        base += progress.consumed as u64;
        let done = matches!(progress.event, DemuxEvent::Done);
        let need = matches!(progress.event, DemuxEvent::Need);
        if let DemuxEvent::Packet(p) = progress.event {
            packets.push(p);
        }
        if done {
            return Ok((dem.tracks().to_vec(), packets));
        }
        if !need {
            continue;
        }
        let Some(&request) = dem.requested().first() else {
            return Err("Need without a request".into());
        };
        let (offset, needed) = match request {
            InputRequest::AtLeast { offset, min_len } => (offset, min_len.max(1) as u64),
            InputRequest::Range(range) => (range.offset, range.length),
            InputRequest::Len => {
                // The fixtures use explicit box sizes. A forward live stream cannot
                // know its total length before EOF, so there is no byte range to serve.
                continue;
            }
            other => return Err(format!("unsupported request {other:?}")),
        };
        request_log.push((offset, base, needed));
        if offset < base {
            return Err(format!(
                "backward request {offset}, oldest retained byte {base}"
            ));
        }
        let retained_end = base + buf.len() as u64;
        if offset > retained_end {
            // Skipping forward is legal: discard retained bytes and jump the read
            // position. Backwards movement remains impossible.
            buf.clear();
            base = offset;
            source_pos = source_pos.max(offset);
        } else if offset > base {
            let skip = (offset - base) as usize;
            buf.drain(..skip);
            base = offset;
        }
        let want_end = offset.saturating_add(needed);
        let retained_end = base + buf.len() as u64;
        if retained_end < want_end {
            if retained_end != source_pos {
                return Err(format!(
                    "retained bytes are not contiguous with the source: retained end {retained_end}, source {source_pos}"
                ));
            }
            let read = chunk
                .min(want_end - retained_end)
                .min(total.saturating_sub(source_pos));
            let start = source_pos as usize;
            let end = (source_pos + read) as usize;
            buf.extend_from_slice(&bytes[start..end]);
            source_pos += read;
        }
    }
}

#[test]
fn supported_fragmented_layouts_read_forward_without_backtracking() {
    let (file, want) = fragmented();
    for len_known in [true, false] {
        for chunk in [1, 7, 16, 64, 4096] {
            let (tracks, packets) = demux_forward(&file, chunk, len_known)
                .unwrap_or_else(|e| panic!("chunk {chunk}, len_known {len_known}: {e}"));
            assert_eq!(tracks.len(), 1);
            assert_eq!(packets.iter().map(got).collect::<Vec<_>>(), want);
        }
    }
}

fn top_level_box_positions(bytes: &[u8], kind: &[u8; 4]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= bytes.len() {
        let size = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        assert!(size >= 8, "fixture box at {pos} has invalid size");
        if &bytes[pos + 4..pos + 8] == kind {
            out.push((pos, pos + size));
        }
        pos += size;
    }
    assert_eq!(
        pos,
        bytes.len(),
        "fixture must contain whole top-level boxes"
    );
    out
}

/// The first fragment with its payload before rather than after `moof`, and
/// no trailing box header after that final `moof`. This is legal input for a
/// random-access fragmented reader, but not for the supported forward layout.
fn fragmented_samples_before_final_moof() -> (Vec<u8>, Vec<Want>) {
    let (file, want) = fragmented();
    let moof = top_level_box_positions(&file, b"moof")[0];
    let mdat = top_level_box_positions(&file, b"mdat")[0];
    assert!(
        moof.0 < mdat.0,
        "test fixture must start with moof then mdat"
    );

    let mut rearranged = file[..moof.0].to_vec();
    rearranged.extend_from_slice(&file[mdat.0..mdat.1]);
    let new_moof_start = rearranged.len();
    let mut first_moof = file[moof.0..moof.1].to_vec();
    // The payload is the first mdat box immediately after ftyp+moov in the
    // rearranged file.
    let payload_start = moof.0 + 8;
    let data_offset = payload_start as i64 - new_moof_start as i64;
    let trun = first_moof
        .windows(4)
        .position(|w| w == b"trun")
        .expect("first moof contains trun");
    first_moof[trun + 12..trun + 16].copy_from_slice(&(data_offset as i32).to_be_bytes());
    rearranged.extend_from_slice(&first_moof);
    assert_eq!(top_level_box_positions(&rearranged, b"mdat").len(), 1);
    (rearranged, want[..3].to_vec())
}

#[test]
fn fragmented_samples_before_final_moof_survive_clean_eof_probe() {
    let (file, want) = fragmented_samples_before_final_moof();
    let (tracks, packets) = demux(&file).unwrap_or_else(|e| panic!("clean EOF fallback: {e}"));
    assert_eq!(tracks.len(), 1);
    assert_eq!(packets.iter().map(got).collect::<Vec<_>>(), want);
}

#[test]
fn progressive_files_read_the_same_with_moov_first_or_last() {
    for moov_first in [true, false] {
        let (file, want) = progressive(moov_first);
        let (tracks, packets) = demux(&file).unwrap();
        let got: Vec<Want> = packets.iter().map(got).collect();
        assert_eq!(got, want, "moov first: {moov_first}");
        assert_eq!(tracks.len(), 2);
        let v = &tracks[0];
        assert_eq!((v.kind(), v.codec()), (TrackKind::Video, &CodecId::Av1));
        assert_eq!(v.time_base(), TimeBase::new(1, 1000).unwrap());
        assert_eq!(v.codec_private().map(|p| p.to_vec()), Some(AV1C.to_vec()));
        let vi = v.video_info().unwrap();
        assert_eq!((vi.coded_width, vi.coded_height), (64, 48));
        assert_eq!(vi.display, Some((85, 48)), "pasp 4:3");
        assert_eq!(vi.color, Some(Cicp::new(9, 16, 9, true)));
        // Media time 80, less 500 movie ticks of empty edit (= 500 media ticks).
        assert_eq!(v.edit_delay_ticks(), Some(80 - 500));
        assert_eq!(v.declared_packets(), Some(6));
        let a = &tracks[1];
        assert_eq!((a.kind(), a.codec()), (TrackKind::Audio, &CodecId::Opus));
        let head: Vec<u8> = [
            &b"OpusHead"[..],
            &[1, 2],
            &312u16.to_le_bytes(),
            &48_000u32.to_le_bytes(),
            &[0, 0, 0],
        ]
        .concat();
        assert_eq!(
            a.codec_private().map(|p| p.to_vec()),
            Some(head),
            "dOps as OpusHead"
        );
        assert_eq!(a.audio_info().unwrap().channels.count, 2);
        assert_eq!(
            a.codec_delay().map(|d| (d.numerator(), d.denominator())),
            Some((13, 2000))
        );
    }
}

#[test]
fn edit_offsets_rescale_signed_shifts_with_nearest_ties_up() {
    for (movie_scale, empty_ticks, expected) in [(3000u32, 2u32, 79), (2000, 1, 80), (2000, 3, 79)]
    {
        let (mut file, _) = progressive(true);
        let mvhd = file.windows(4).position(|w| w == b"mvhd").unwrap();
        file[mvhd + 16..mvhd + 20].copy_from_slice(&movie_scale.to_be_bytes());
        let elst = file.windows(4).position(|w| w == b"elst").unwrap();
        file[elst + 12..elst + 16].copy_from_slice(&empty_ticks.to_be_bytes());
        assert_eq!(
            demux(&file).unwrap().0[0].edit_delay_ticks(),
            Some(expected)
        );
    }
}

#[test]
fn fragmented_files_follow_fragment_defaults_and_times() {
    let (file, want) = fragmented();
    let (tracks, packets) = demux(&file).unwrap();
    assert_eq!(tracks.len(), 1);
    let got: Vec<Want> = packets.iter().map(got).collect();
    assert_eq!(got, want);
}

#[test]
fn the_window_size_does_not_change_the_result() {
    for (file, _) in [progressive(true), progressive(false), fragmented()] {
        let reference = demux_with(&file, MediaLimits::default(), 1 << 20).unwrap();
        for window in [1, 7, 16, 33] {
            let (t, p) = demux_with(&file, MediaLimits::default(), window).unwrap();
            assert_eq!(
                format!("{t:?}"),
                format!("{:?}", reference.0),
                "window {window}"
            );
            assert_eq!(
                p.iter().map(got).collect::<Vec<_>>(),
                reference.1.iter().map(got).collect::<Vec<_>>(),
                "window {window}"
            );
        }
    }
}

#[test]
fn the_demuxer_meets_the_contract() {
    for (name, (file, _)) in [
        ("moov first", progressive(true)),
        ("moov last", progressive(false)),
        ("fragmented", fragmented()),
    ] {
        check_demuxer_contract(|| Mp4Demuxer::new(MediaLimits::default()), &file)
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
    }
}

#[test]
fn seeking_lands_on_real_samples() {
    let (file, _) = progressive(true);
    let ms = TimeBase::new(1, 1000).unwrap();
    let targets = [
        SeekTarget::new(
            0,
            Timestamp::new(130, ms),
            SeekMode::AtOrBefore,
            SeekScope::RandomAccessPoints,
        ),
        SeekTarget::new(
            0,
            Timestamp::new(130, ms),
            SeekMode::Nearest,
            SeekScope::Any,
        ),
        SeekTarget::new(
            0,
            Timestamp::new(0, ms),
            SeekMode::AtOrAfter,
            SeekScope::Any,
        ),
        SeekTarget::new(
            1,
            Timestamp::new(1, TimeBase::new(1, 30).unwrap()),
            SeekMode::Nearest,
            SeekScope::Any,
        ),
    ];
    check_demuxer_seek(|| Mp4Demuxer::new(MediaLimits::default()), &file, &targets).unwrap();
}

#[test]
fn seeking_a_fragmented_file_indexes_its_fragments() {
    let (file, want) = fragmented();
    let tb = TimeBase::new(1, 90_000).unwrap();
    let at = |t: i64, mode, scope| SeekTarget::new(0, Timestamp::new(t, tb), mode, scope);
    let targets = [
        // Into the second fragment, then back into the first, then forward.
        at(
            1_011_000,
            SeekMode::AtOrBefore,
            SeekScope::RandomAccessPoints,
        ),
        at(0, SeekMode::AtOrAfter, SeekScope::Any),
        at(
            1_007_000,
            SeekMode::AtOrBefore,
            SeekScope::RandomAccessPoints,
        ),
        at(1_012_500, SeekMode::Nearest, SeekScope::Any),
    ];
    check_demuxer_seek(|| Mp4Demuxer::new(MediaLimits::default()), &file, &targets).unwrap();

    // After a seek the rest of the file comes out exactly as a straight
    // read gives it, with the fragment index's decode times and ordinals,
    // and the demuxer finishes instead of scanning past the end again.
    for (target, from) in [(targets[0], 3), (targets[1], 1), (targets[2], 0)] {
        let mut dem = Mp4Demuxer::new(MediaLimits::default());
        let mut cursor = SliceCursor::new(16);
        let mut next = || {
            let y = cursor
                .next(&file, &mut DemuxStage(&mut dem), Some(&NoPulse))
                .unwrap();
            (y.is_finished(), y.into_inner())
        };
        // Read one packet so the seek interrupts a fragment in progress.
        while !matches!(next().1, DemuxEvent::Packet(_)) {}
        drop(next);
        use zencodec_media::container::{Demuxer, SeekStatus};
        let status = dem.seek(&target).unwrap();
        assert!(matches!(status, SeekStatus::Scanning), "{status:?}");
        let mut out = Vec::new();
        let mut seeked = None;
        loop {
            let y = cursor
                .next(&file, &mut DemuxStage(&mut dem), Some(&NoPulse))
                .unwrap();
            let done = y.is_finished();
            match y.into_inner() {
                DemuxEvent::Seeked(r) => seeked = Some(r),
                DemuxEvent::Packet(p) => out.push(got(&p)),
                _ => {}
            }
            if done {
                break;
            }
        }
        let r = seeked.expect("the scan reports its position");
        assert_eq!(r.ordinal, want[from].ordinal);
        assert_eq!(out, want[from..], "seek to {target:?}");
        // A second seek reuses the index: no scan.
        let again = dem.seek(&target).unwrap();
        assert!(matches!(again, SeekStatus::Positioned(_)), "{again:?}");
    }
}

fn refused(file: &[u8]) -> String {
    demux(file).err().unwrap_or_else(|| panic!("accepted"))
}

#[test]
fn malformed_files_are_refused() {
    // Minimized from the first fuzz_mp4 CI crash: an open moov with a
    // UUID child lacking its mandatory 16-byte user type.
    assert!(refused(b"\0\0\0\0moov\0\0\0\0uuid").contains("Truncated"));
    let (good, _) = progressive(true);
    let moov_at = good.windows(4).position(|w| w == b"moov").unwrap() - 4;
    // Truncated inside moov.
    assert!(refused(&good[..moov_at + 40]).contains("Truncated"));
    // No moov at all.
    let ftyp = bx(b"ftyp", b"isom\0\0\0\0isom");
    assert!(refused(&cat(&[ftyp.clone(), bx(b"mdat", b"abc")])).contains("NoMovie"));
    // A box size below its header.
    let mut bad = ftyp.clone();
    bad.extend_from_slice(&[0, 0, 0, 4, b'f', b'r', b'e', b'e']);
    assert!(refused(&bad).contains("BadBoxSize"));
    // An mdat running to the end before any moov.
    let mut open = ftyp.clone();
    open.extend_from_slice(&[0, 0, 0, 0, b'm', b'd', b'a', b't', 1, 2, 3]);
    assert!(refused(&open).contains("MovieAfterOpenMdat"));
    // A fragment before the movie.
    assert!(refused(&cat(&[ftyp.clone(), bx(b"moof", &[])])).contains("NoMovie"));
    // Two sample descriptions.
    let two = {
        let mut b = 2u32.to_be_bytes().to_vec();
        b.extend_from_slice(&video_entry());
        b.extend_from_slice(&video_entry());
        full(b"stsd", 0, 0, &b)
    };
    let mut f = good.clone();
    let one = stsd(video_entry());
    let at = f
        .windows(one.len())
        .position(|w| w == one.as_slice())
        .unwrap();
    f.splice(at..at + one.len(), two.iter().copied());
    // The enclosing sizes are now wrong; the reader must still refuse cleanly.
    assert!(demux(&f).is_err());
}

#[test]
fn limits_are_enforced_before_allocation() {
    let (file, _) = progressive(true);
    let limit = |l: MediaLimits| demux_with(&file, l, 64).err().unwrap_or_default();
    assert!(limit(MediaLimits::default().with_max_tracks(1)).contains("Limit"));
    assert!(limit(MediaLimits::default().with_max_table_entries(3)).contains("Limit"));
    assert!(limit(MediaLimits::default().with_max_header_bytes(64)).contains("Limit"));
    assert!(limit(MediaLimits::default().with_max_packet_bytes(8)).contains("Limit"));
}

#[test]
fn combined_seek_index_and_crafted_counts_obey_limits() {
    use zencodec_media::container::{Demuxer, Input};
    use zencodec_media::session::SessionError;

    let (file, _) = progressive(true);
    // The individual video/audio tables have six/four samples, but the
    // combined seek index must fit the same six-entry limit.
    let result = demux_with(&file, MediaLimits::default().with_max_table_entries(6), 64);
    assert!(
        matches!(result, Err(ref e) if e.contains("Limit")),
        "{result:?}"
    );

    for (tag, delta) in [
        (b"stsz", 12),
        (b"stco", 8),
        (b"stss", 8),
        (b"stts", 8),
        (b"stsc", 8),
    ] {
        let (mut file, _) = progressive(true);
        let at = file.windows(4).position(|w| w == tag).unwrap() + delta;
        file[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        let moov = file.windows(4).position(|w| w == b"moov").unwrap() - 4;
        let mut demuxer = Mp4Demuxer::new(MediaLimits::default());
        demuxer
            .step(
                Input::new(0, &file).with_total_len(file.len() as u64),
                Some(&NoPulse),
            )
            .unwrap();
        let error = demuxer
            .step(
                Input::new(moov as u64, &file[moov..]).with_total_len(file.len() as u64),
                Some(&NoPulse),
            )
            .unwrap_err();
        assert!(
            matches!(error, SessionError::Limit(_)),
            "{tag:?}: {error:?}"
        );
    }
}

fn single_edit_list(version: u8, flags: u32, entries: &[u32]) -> Vec<u8> {
    bx(b"edts", &full(b"elst", version, flags, &u32s(entries)))
}

#[test]
fn edit_programs_preserve_negative_rates_and_zero_duration_facts() {
    // Fragmented W3C form: one rate-one media edit with zero duration is
    // open-ended future media, not a zero-length trim. The current timing
    // contract carries that evidence through the scalar compatibility slot.
    let (file, _) = fragmented_with_edts(Some(single_edit_list(0, 0, &[1, 0, 80, 0x0001_0000])));
    let (tracks, _) = demux(&file).unwrap();
    assert!(tracks[0].timing().edits.is_empty());
    assert_eq!(tracks[0].edit_delay_ticks(), Some(80));

    // Any other rate makes zero duration a finite fact that must not vanish.
    // 0xffff_8000 is signed 16.16 fixed point for -1/2.
    let (file, _) = fragmented_with_edts(Some(single_edit_list(0, 0, &[1, 0, 80, 0xffff_8000])));
    let (tracks, _) = demux(&file).unwrap();
    assert_eq!(tracks[0].edit_delay_ticks(), None);
    assert_eq!(tracks[0].timing().edits.len(), 1);
    match tracks[0].timing().edits[0] {
        EditSegment::Media {
            start,
            duration,
            rate,
        } => {
            assert_eq!(start.ticks(), 80);
            assert_eq!(duration, FrameDuration::new(0, 1).unwrap());
            assert_eq!(
                rate,
                EditRate::new(-1, NonZeroU32::new(2).unwrap()),
                "negative fixed-point rates must round-trip semantically"
            );
        }
        other => panic!("expected media edit, got {other:?}"),
    }
}

fn first_demux_error(file: &[u8]) -> zencodec_media::session::SessionError<zenmp4::Mp4Error> {
    let mut demuxer = Mp4Demuxer::new(MediaLimits::default());
    let mut cursor = SliceCursor::new(64);
    loop {
        match cursor.next(file, &mut DemuxStage(&mut demuxer), Some(&NoPulse)) {
            Err(zencodec_io::DriveFailure::Step(error)) => return error,
            Err(other) => panic!("driver failed before the codec error: {other:?}"),
            Ok(y) if y.is_finished() => panic!("file demuxed without the expected error"),
            Ok(_) => {}
        }
    }
}

#[test]
fn leading_empty_edit_does_not_make_final_zero_duration_media_finite_in_fragmented_input() {
    use zencodec::storage::StorageBudget;
    use zencodec::{Pulse as _, ResourceLimits};
    use zencodec_media::container::{MuxHint, Muxer};
    use zencodec_media::resources::JobResources;
    use zencodec_media::session::{SessionError, UnsupportedMedia};
    use zencodec_media::timeline::{PresentationMap, TimelineError, TimingEvidence};
    use zenmp4::Mp4Muxer;

    // Movie timescale 1000, media timescale 90000: a 250-tick leading empty
    // edit is 22500 media ticks. The final rate-one media edit has duration
    // zero and is open-ended in a fragmented initialization segment, even
    // though it is not the sole entry.
    let edts = bx(
        b"edts",
        &full(
            b"elst",
            0,
            0,
            &u32s(&[2, 250, u32::MAX, 0x0001_0000, 0, 0, 0x0001_0000]),
        ),
    );
    let (file, _) = fragmented_with_edts(Some(edts));
    let (tracks, packets) = demux(&file).unwrap_or_else(|e| panic!("fragmented edit input: {e}"));
    assert_eq!(packets.len(), 5);
    assert_eq!(tracks.len(), 1);
    assert!(
        tracks[0].timing().edits.is_empty(),
        "leading Empty entries must be cleared when the trailing open-ended Media edit is omitted, got {:?}",
        tracks[0].timing().edits
    );
    assert_eq!(tracks[0].timing().legacy_edit_delay_ticks, Some(-22_500));

    let resources = JobResources::new(
        ResourceLimits::none(),
        StorageBudget::new(64 << 20, 1024),
        NoPulse.share().unwrap(),
    );
    assert!(matches!(
        PresentationMap::prepare(&tracks[0], TimingEvidence::already_applied(), &resources),
        Err(TimelineError::IncompleteLegacyEdit)
    ));
    let mut exact = Mp4Muxer::fragmented();
    assert!(matches!(
        exact.begin_exact_presentation(&tracks, MuxHint::forward_only()),
        Err(SessionError::Unsupported(
            UnsupportedMedia::PresentationTimeline
        ))
    ));
}

#[test]
fn fragmented_open_ended_elst_after_media_or_overflow_is_refused() {
    use zencodec_media::session::{SessionError, UnsupportedMedia};

    // Multiple media edits followed by a trailing open-ended zero-duration
    // unit-rate media edit cannot be projected to a single scalar delay.
    let multi_media = bx(
        b"edts",
        &full(
            b"elst",
            0,
            0,
            &u32s(&[
                2,
                100,
                0,
                0x0001_0000, // finite Media
                0,
                200,
                0x0001_0000, // trailing open-ended Media
            ]),
        ),
    );
    let (file, _) = fragmented_with_edts(Some(multi_media));
    assert!(matches!(
        first_demux_error(&file),
        SessionError::Unsupported(UnsupportedMedia::PresentationTimeline)
    ));

    // Media + Empty + trailing open-ended Media must also be refused.
    let media_empty_open = bx(
        b"edts",
        &full(
            b"elst",
            0,
            0,
            &u32s(&[
                3,
                100,
                0,
                0x0001_0000,
                50,
                u32::MAX,
                0x0001_0000,
                0,
                200,
                0x0001_0000,
            ]),
        ),
    );
    let (file, _) = fragmented_with_edts(Some(media_empty_open));
    assert!(matches!(
        first_demux_error(&file),
        SessionError::Unsupported(UnsupportedMedia::PresentationTimeline)
    ));

    // Version-1 elst where the leading Empty delay overflows i64 when negated
    // or rescaled (movie_ts=1000 -> media_ts=90000) before a trailing
    // open-ended zero-duration unit-rate Media edit must be refused cleanly.
    for huge_empty in [i64::MAX as u64 + 2, (i64::MAX as u64) / 45] {
        let mut elst_v1 = 2u32.to_be_bytes().to_vec();
        elst_v1.extend_from_slice(&huge_empty.to_be_bytes());
        elst_v1.extend_from_slice(&(-1i64).to_be_bytes());
        elst_v1.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        elst_v1.extend_from_slice(&0u64.to_be_bytes());
        elst_v1.extend_from_slice(&0i64.to_be_bytes());
        elst_v1.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        let edts = bx(b"edts", &full(b"elst", 1, 0, &elst_v1));
        let (file, _) = fragmented_with_edts(Some(edts));
        assert!(
            matches!(
                first_demux_error(&file),
                SessionError::Unsupported(UnsupportedMedia::PresentationTimeline)
            ),
            "overflowing delay {huge_empty} must be refused"
        );
    }
}

#[test]
fn final_zero_duration_media_after_empty_roundtrips_as_finite_only_in_progressive_mp4() {
    use zencodec_media::container::{MuxHint, Muxer};
    use zencodec_media::track::VideoTrackInfo;
    use zenmp4::Mp4Muxer;

    let tb = TimeBase::new(1, 1000).unwrap();
    let edits = vec![
        EditSegment::Empty {
            duration: FrameDuration::new(250, 1000).unwrap(),
        },
        EditSegment::Media {
            start: Timestamp::new(0, tb),
            duration: FrameDuration::new(0, 1000).unwrap(),
            rate: EditRate::UNIT,
        },
    ];
    let track = TrackInfo::video(0, CodecId::Av1, tb, VideoTrackInfo::new(64, 48))
        .with_codec_private(AV1C.as_slice().into())
        .with_timing(TrackTiming::empty().with_edits(edits.clone()))
        .build()
        .unwrap();
    let packet = Packet::from_vec(vec![0x12, 0x34, 0x56])
        .unwrap()
        .with_track(0)
        .with_pts(Timestamp::new(0, tb))
        .with_dts(Timestamp::new(0, tb))
        .with_duration_ticks(40)
        .with_random_access(RandomAccess::Yes);

    let mut progressive = Mp4Muxer::new();
    progressive
        .begin(core::slice::from_ref(&track), MuxHint::default())
        .unwrap();
    progressive
        .write_packet(packet.clone(), Some(&NoPulse))
        .unwrap();
    let mut bytes = Vec::new();
    progressive.take_output(&mut bytes);
    progressive
        .finish(Some(&NoPulse))
        .unwrap()
        .apply_to(&mut bytes)
        .unwrap();
    let (tracks, packets) =
        demux(&bytes).unwrap_or_else(|e| panic!("progressive edit roundtrip: {e}"));
    assert_eq!(packets.len(), 1);
    assert_eq!(
        &*tracks[0].timing().edits,
        edits.as_slice(),
        "non-fragmented MP4 has no open-ended media-edit representation, so the wire fact roundtrips as finite"
    );

    let mut fragmented = Mp4Muxer::fragmented();
    assert!(
        fragmented
            .begin(core::slice::from_ref(&track), MuxHint::forward_only())
            .is_err(),
        "the same full program is an ambiguous open-ended edit in fragmented output and must stay refused"
    );
}

#[test]
fn malformed_edit_lists_are_refused_before_entry_reading() {
    // A dwell/empty edit must use unit rate.
    let (file, _) = fragmented_with_edts(Some(single_edit_list(0, 0, &[1, 10, u32::MAX, 0])));
    assert!(
        demux(&file).unwrap_err().contains("InconsistentTable"),
        "zero empty-edit rate must be inconsistent"
    );

    // Unsupported full-box versions/flags are presentation-timeline
    // unsupported media, not silent passthrough.
    let (mut file, _) = progressive(true);
    let at = file.windows(4).position(|w| w == b"elst").unwrap();
    file[at + 4] = 2;
    let error = first_demux_error(&file);
    assert!(
        matches!(
            error,
            zencodec_media::session::SessionError::Unsupported(
                zencodec_media::session::UnsupportedMedia::PresentationTimeline
            )
        ),
        "version 2: {error:?}"
    );

    let (mut file, _) = progressive(true);
    let at = file.windows(4).position(|w| w == b"elst").unwrap();
    file[at + 7] = 1;
    let error = first_demux_error(&file);
    assert!(
        matches!(
            error,
            zencodec_media::session::SessionError::Unsupported(
                zencodec_media::session::UnsupportedMedia::PresentationTimeline
            )
        ),
        "nonzero flags: {error:?}"
    );

    // The declared count is checked against the remaining bytes before entry
    // iteration, so a one-entry overrun is Truncated rather than a partial read.
    let (mut file, _) = progressive(true);
    let at = file.windows(4).position(|w| w == b"elst").unwrap();
    file[at + 8..at + 12].copy_from_slice(&3u32.to_be_bytes());
    let error = first_demux_error(&file);
    assert!(
        matches!(
            error,
            zencodec_media::session::SessionError::Codec(zenmp4::Mp4Error::Truncated)
        ),
        "truncated count: {error:?}"
    );
}

mod muxer {
    use super::*;
    use std::sync::Arc;
    use zencodec_media::container::{MuxHint, Muxer};
    use zencodec_media::session::{SessionError, UnsupportedMedia};
    use zencodec_media::track::{AudioTrackInfo, ChannelOrder, VideoTrackInfo};
    use zencodec_media_testkit::check_muxer_output_honesty;
    use zenmp4::{Mp4Error, Mp4Muxer};

    fn opus_head() -> Vec<u8> {
        [
            &b"OpusHead"[..],
            &[1, 2],
            &312u16.to_le_bytes(),
            &48_000u32.to_le_bytes(),
            &[0, 0, 0],
        ]
        .concat()
    }

    fn tracks(av1c: Option<&[u8]>) -> Vec<TrackInfo> {
        let mut v = TrackInfo::video(
            0,
            CodecId::Av1,
            TimeBase::new(1, 1000).unwrap(),
            VideoTrackInfo::new(64, 48).with_color(Cicp::new(1, 1, 1, false)),
        )
        .with_edit_delay_ticks(80);
        if let Some(c) = av1c {
            v = v.with_codec_private(Arc::from(c));
        }
        vec![
            v.build().unwrap(),
            TrackInfo::audio(
                1,
                CodecId::Opus,
                TimeBase::new(1, 48_000).unwrap(),
                AudioTrackInfo::new(48_000, ChannelOrder::new(2)),
            )
            .with_codec_private(Arc::from(opus_head()))
            .build()
            .unwrap(),
        ]
    }

    /// A sequence header OBU from FFmpeg/libaom (8-bit 4:2:0), as a key
    /// frame's prefix.
    const SEQ: [u8; 12] = [
        0x0a, 0x0a, 0x00, 0x00, 0x00, 0x03, 0x2d, 0xff, 0xcd, 0xaf, 0x90, 0x04,
    ];

    /// Video every 40 ms with B-frame composition offsets and a key frame
    /// every 4; Opus every 20 ms. Interleaved by decode time.
    fn packets(n_video: usize) -> Vec<Packet> {
        let ms = TimeBase::new(1, 1000).unwrap();
        let khz48 = TimeBase::new(1, 48_000).unwrap();
        let cts = [80i64, 0, 0, 40];
        let mut out = Vec::new();
        for i in 0..n_video {
            let dts = 40 * i as i64;
            let mut body = vec![0x12, 0x00];
            if i % 4 == 0 {
                body.extend_from_slice(&SEQ);
            }
            body.extend((0..10 + i % 7).map(|j| (i * 3 + j) as u8));
            out.push(
                Packet::from_vec(body)
                    .unwrap()
                    .with_track(0)
                    .with_dts(Timestamp::new(dts, ms))
                    .with_pts(Timestamp::new(dts + cts[i % 4], ms))
                    .with_random_access(if i % 4 == 0 {
                        RandomAccess::Yes
                    } else {
                        RandomAccess::No
                    }),
            );
            for k in 0..2 {
                let n = 2 * i + k;
                out.push(
                    Packet::from_vec((0..3 + n % 5).map(|j| (100 + n + j) as u8).collect())
                        .unwrap()
                        .with_track(1)
                        .with_pts(Timestamp::new(960 * n as i64, khz48))
                        .with_random_access(RandomAccess::Yes),
                );
            }
        }
        out
    }

    fn exact_tracks() -> Vec<TrackInfo> {
        vec![
            TrackInfo::video(
                0,
                CodecId::Av1,
                TimeBase::new(1, 1000).unwrap(),
                VideoTrackInfo::new(64, 48),
            )
            .with_codec_private(Arc::from(AV1C.as_slice()))
            .build()
            .unwrap(),
            TrackInfo::audio(
                1,
                CodecId::Opus,
                TimeBase::new(1, 48_000).unwrap(),
                AudioTrackInfo::new(48_000, ChannelOrder::new(2)),
            )
            .with_codec_private(Arc::from(opus_head()))
            .build()
            .unwrap(),
        ]
    }

    fn timed_packet(track: u32, ticks: i64, duration: u64, byte: u8, key: bool) -> Packet {
        let base = if track == 0 {
            TimeBase::new(1, 1000).unwrap()
        } else {
            TimeBase::new(1, 48_000).unwrap()
        };
        Packet::from_vec(vec![byte, byte.wrapping_add(1), byte.wrapping_add(2)])
            .unwrap()
            .with_track(track)
            .with_pts(Timestamp::new(ticks, base))
            .with_dts(Timestamp::new(ticks, base))
            .with_duration_ticks(duration)
            .with_random_access(if key {
                RandomAccess::Yes
            } else {
                RandomAccess::No
            })
    }

    fn mux(
        m: Mp4Muxer,
        tracks: &[TrackInfo],
        packets: &[Packet],
        hint: MuxHint,
    ) -> Result<Vec<u8>, String> {
        let mut m = m;
        m.begin(tracks, hint).map_err(|e| format!("{e:?}"))?;
        let mut out = Vec::new();
        for p in packets {
            m.write_packet(p.clone(), Some(&NoPulse))
                .map_err(|e| format!("{e:?}"))?;
            m.take_output(&mut out);
        }
        m.finish(Some(&NoPulse))
            .map_err(|e| format!("{e:?}"))?
            .apply_to(&mut out)
            .map_err(|e| format!("{e:?}"))?;
        Ok(out)
    }

    fn key(p: &Packet) -> (u32, i64, i64, Vec<u8>, bool) {
        (
            p.track(),
            p.pts().unwrap().ticks(),
            p.dts().map_or(p.pts().unwrap().ticks(), |d| d.ticks()),
            p.bytes().to_vec(),
            p.random_access() == RandomAccess::Yes,
        )
    }

    #[test]
    fn explicit_ready_fragment_is_self_contained_before_finish() {
        let tracks = exact_tracks();
        let packets = [
            timed_packet(0, 0, 40, 0x30, true),
            timed_packet(1, 0, 960, 0x70, true),
        ];
        let mut mux = Mp4Muxer::fragmented();
        Muxer::begin_exact_timing(&mut mux, &tracks, MuxHint::forward_only()).unwrap();
        let mut bytes = Vec::new();
        mux.take_output(&mut bytes);
        for packet in packets.iter().cloned() {
            mux.write_packet(packet, Some(&NoPulse)).unwrap();
        }
        mux.take_output(&mut bytes);
        let before = bytes.len();
        Muxer::release_ready_fragment(&mut mux, Some(&NoPulse)).unwrap();
        mux.take_output(&mut bytes);
        assert!(bytes.len() > before, "explicit release emitted no bytes");
        assert!(bytes.windows(4).any(|w| w == b"moof"));
        assert!(bytes.windows(4).any(|w| w == b"mdat"));

        // The prefix is independently readable before finish: headers and both
        // published packets are complete, with native timing preserved.
        let mut dem = Mp4Demuxer::new(MediaLimits::default());
        let mut cursor = SliceCursor::new(1);
        let mut got = Vec::new();
        while got.len() < 2 {
            let y = cursor
                .next(&bytes, &mut DemuxStage(&mut dem), Some(&NoPulse))
                .unwrap();
            if let DemuxEvent::Packet(p) = y.into_inner() {
                got.push(p);
            }
        }
        assert_eq!(got.len(), 2);
        for (actual, expected) in got.iter().zip(packets.iter()) {
            assert_eq!(actual.bytes(), expected.bytes());
            assert_eq!(actual.pts(), expected.pts());
            assert_eq!(actual.dts(), expected.dts());
            assert_eq!(actual.duration_ticks(), expected.duration_ticks());
        }

        // Release is not finish: the same muxer remains usable and finalizes cleanly.
        mux.write_packet(timed_packet(0, 40, 40, 0x40, false), Some(&NoPulse))
            .unwrap();
        mux.write_packet(timed_packet(1, 960, 960, 0x80, true), Some(&NoPulse))
            .unwrap();
        let mut final_bytes = bytes.clone();
        mux.take_output(&mut final_bytes);
        mux.finish(Some(&NoPulse))
            .unwrap()
            .apply_to(&mut final_bytes)
            .unwrap();
        let (_, all) = demux(&final_bytes).unwrap();
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn ready_fragment_waits_for_known_durations_and_is_noop_when_empty() {
        let track = exact_tracks().remove(0);
        let mut mux = Mp4Muxer::fragmented();
        mux.begin(core::slice::from_ref(&track), MuxHint::forward_only())
            .unwrap();
        let ms = TimeBase::new(1, 1000).unwrap();
        let untimed = |ticks, byte| {
            Packet::from_vec(vec![byte, 1, 2])
                .unwrap()
                .with_track(0)
                .with_pts(Timestamp::new(ticks, ms))
                .with_dts(Timestamp::new(ticks, ms))
                .with_random_access(if ticks == 0 {
                    RandomAccess::Yes
                } else {
                    RandomAccess::No
                })
        };
        mux.write_packet(untimed(0, 0x20), Some(&NoPulse)).unwrap();
        let mut bytes = Vec::new();
        mux.take_output(&mut bytes);
        Muxer::release_ready_fragment(&mut mux, Some(&NoPulse)).unwrap();
        mux.take_output(&mut bytes);
        assert!(
            !bytes.windows(4).any(|w| w == b"moof"),
            "an unknown-duration tail must stay queued"
        );
        mux.write_packet(untimed(40, 0x30), Some(&NoPulse)).unwrap();
        Muxer::release_ready_fragment(&mut mux, Some(&NoPulse)).unwrap();
        mux.take_output(&mut bytes);
        assert!(
            bytes.windows(4).any(|w| w == b"moof"),
            "the first sample is publishable once the next DTS proves its duration"
        );
        let moof_count = bytes.windows(4).filter(|w| *w == b"moof").count();
        Muxer::release_ready_fragment(&mut mux, Some(&NoPulse)).unwrap();
        let mut more = Vec::new();
        mux.take_output(&mut more);
        assert!(more.is_empty(), "an empty explicit release must be a no-op");
        assert_eq!(
            bytes.windows(4).filter(|w| *w == b"moof").count(),
            moof_count
        );
    }

    #[test]
    fn negative_edit_rates_round_trip_through_mux_and_demux() {
        let ms = TimeBase::new(1, 1000).unwrap();
        let rate = EditRate::new(-1, NonZeroU32::new(2).unwrap());
        let timing = TrackTiming::empty().with_edits(vec![EditSegment::Media {
            start: Timestamp::new(0, ms),
            duration: FrameDuration::new(40, 1000).unwrap(),
            rate,
        }]);
        let track = TrackInfo::video(0, CodecId::Av1, ms, VideoTrackInfo::new(64, 48))
            .with_codec_private(Arc::from(AV1C.as_slice()))
            .with_timing(timing)
            .build()
            .unwrap();
        let bytes = mux(
            Mp4Muxer::new(),
            core::slice::from_ref(&track),
            &[timed_packet(0, 0, 40, 0x55, true)],
            MuxHint::forward_only(),
        )
        .unwrap();
        let (tracks, packets) = demux(&bytes).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(tracks[0].timing().edits.len(), 1);
        match tracks[0].timing().edits[0] {
            EditSegment::Media {
                start,
                duration,
                rate: got,
            } => {
                assert_eq!(start.ticks(), 0);
                assert_eq!(duration, FrameDuration::new(40, 1000).unwrap());
                assert_eq!(got, rate);
            }
            other => panic!("expected media edit, got {other:?}"),
        }
    }

    #[test]
    fn zero_duration_edits_distinguish_finite_facts_from_open_end() {
        let ms = TimeBase::new(1, 1000).unwrap();
        let make_track = |edits: Vec<EditSegment>| {
            TrackInfo::video(0, CodecId::Av1, ms, VideoTrackInfo::new(64, 48))
                .with_codec_private(Arc::from(AV1C.as_slice()))
                .with_timing(TrackTiming::empty().with_edits(edits))
                .build()
                .unwrap()
        };
        let media = |duration, rate| EditSegment::Media {
            start: Timestamp::new(0, ms),
            duration,
            rate,
        };

        // A zero-duration custom-rate edit is finite evidence and round-trips.
        let finite = media(
            FrameDuration::new(0, 1).unwrap(),
            EditRate::new(-1, NonZeroU32::new(2).unwrap()),
        );
        let track = make_track(vec![finite]);
        let bytes = mux(
            Mp4Muxer::new(),
            core::slice::from_ref(&track),
            &[timed_packet(0, 0, 40, 0x55, true)],
            MuxHint::default(),
        )
        .unwrap();
        let (tracks, _) = demux(&bytes).unwrap();
        assert_eq!(tracks[0].timing().edits, vec![finite].into());

        // In a fragmented file, a final rate-one zero-duration media edit is the
        // open-ended W3C form. The complete contract cannot represent that open
        // end, so exact writing refuses instead of inventing a finite trim.
        let open_ended = media(FrameDuration::new(0, 1).unwrap(), EditRate::UNIT);
        let track = make_track(vec![open_ended]);
        let mut muxer = Mp4Muxer::fragmented();
        let error = muxer
            .begin(core::slice::from_ref(&track), MuxHint::forward_only())
            .unwrap_err();
        assert!(
            matches!(
                error,
                SessionError::Unsupported(UnsupportedMedia::Container)
            ),
            "{error:?}"
        );

        // The same zero duration followed by another segment is unambiguously
        // finite, so fragmented output accepts it.
        let track = make_track(vec![
            open_ended,
            media(FrameDuration::new(40, 1000).unwrap(), EditRate::UNIT),
        ]);
        let mut muxer = Mp4Muxer::fragmented();
        muxer
            .begin(core::slice::from_ref(&track), MuxHint::forward_only())
            .unwrap();
    }

    #[test]
    fn exact_presentation_refuses_scalar_only_legacy_edit_evidence() {
        let mut mux = Mp4Muxer::fragmented();
        let error = Muxer::begin_exact_presentation(
            &mut mux,
            &tracks(Some(&AV1C)),
            MuxHint::forward_only(),
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                SessionError::Unsupported(
                    zencodec_media::session::UnsupportedMedia::PresentationTimeline
                )
            ),
            "{error:?}"
        );
    }

    #[test]
    fn exact_presentation_fragmented_roundtrips_multi_segment_edits_through_presentation_map() {
        use zencodec::frame::{
            Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, Picture,
            Presentation,
        };
        use zencodec::storage::StorageBudget;
        use zencodec::{Pulse as _, ResourceLimits};
        use zencodec_media::resources::JobResources;
        use zencodec_media::timeline::{
            PresentationMap, PresentationSink, TimelineError, TimingEvidence,
        };
        use zenpixels::{ChromaSiting, PlanarLayout, PlaneFormat, PlaneRole, SampleType};

        struct CollectSink {
            events: Vec<(bool, i64, u64)>,
        }
        impl PresentationSink for CollectSink {
            fn presentation(&mut self, frame: Frame) -> Result<(), TimelineError> {
                let pts = frame.timing().pts.unwrap().ticks();
                let dur = frame.timing().duration_ticks.unwrap();
                self.events.push((true, pts, dur));
                Ok(())
            }
            fn gap(
                &mut self,
                start: Timestamp,
                duration: FrameDuration,
            ) -> Result<(), TimelineError> {
                let ticks = zencodec::time::duration_to_ticks(duration, TimeBase::MILLIS).unwrap();
                self.events.push((false, start.ticks(), ticks));
                Ok(())
            }
        }

        let ms = TimeBase::MILLIS;
        let edits = vec![
            EditSegment::Empty {
                duration: FrameDuration::new(250, 1000).unwrap(),
            },
            EditSegment::Media {
                start: Timestamp::new(40, ms),
                duration: FrameDuration::new(80, 1000).unwrap(),
                rate: EditRate::UNIT,
            },
        ];
        let track = TrackInfo::video(0, CodecId::Av1, ms, VideoTrackInfo::new(64, 48))
            .with_codec_private(Arc::from(AV1C.as_slice()))
            .with_timing(TrackTiming::empty().with_edits(edits.clone()))
            .build()
            .unwrap();
        let input = [
            timed_packet(0, 0, 40, 0x10, true),
            timed_packet(0, 40, 40, 0x20, false),
            timed_packet(0, 80, 40, 0x30, false),
        ];

        for hint in [MuxHint::default(), MuxHint::forward_only()] {
            let mut mux = Mp4Muxer::new();
            let timing =
                Muxer::begin_exact_presentation(&mut mux, core::slice::from_ref(&track), hint)
                    .unwrap();
            assert!(!timing.patches_at_finish());
            let mut bytes = Vec::new();
            mux.take_output(&mut bytes);
            for pkt in &input {
                mux.write_packet(pkt.clone(), Some(&NoPulse)).unwrap();
                mux.take_output(&mut bytes);
            }
            mux.finish(Some(&NoPulse))
                .unwrap()
                .apply_to(&mut bytes)
                .unwrap();

            let (demuxed_tracks, demuxed_packets) = demux(&bytes).unwrap();
            assert_eq!(&*demuxed_tracks[0].timing().edits, edits.as_slice());
            assert_eq!(demuxed_packets.len(), 3);
            for (got, want) in demuxed_packets.iter().zip(&input) {
                assert_eq!(got.pts(), want.pts());
                assert_eq!(got.dts(), want.dts());
                assert_eq!(got.duration_ticks(), want.duration_ticks());
            }

            let resources = JobResources::new(
                ResourceLimits::none(),
                StorageBudget::new(64 << 20, 1024),
                NoPulse.share().unwrap(),
            );
            let mut map = PresentationMap::prepare(
                &demuxed_tracks[0],
                TimingEvidence::already_applied(),
                &resources,
            )
            .unwrap();
            let pic: Arc<dyn Picture> = Arc::new(OwnedPlanes::new(Vec::new()));
            let layout = PlanarLayout::from_planes(
                &[PlaneFormat::new(PlaneRole::Y, SampleType::U8)],
                ChromaSiting::Unknown,
            )
            .unwrap();
            let interp = Arc::new(FrameInterpretation::new(
                FrameGeometry::full(64, 48),
                layout,
            ));
            let mut sink = CollectSink { events: Vec::new() };
            for pkt in &demuxed_packets {
                let ft = FrameTiming::at(pkt.pts().unwrap())
                    .with_duration_ticks(pkt.duration_ticks().unwrap());
                let frame = Frame::new(
                    Arc::clone(&pic),
                    Arc::clone(&interp),
                    ft,
                    Presentation::default(),
                );
                map.map_frame(frame, &mut sink).unwrap();
            }
            map.finish(&mut sink).unwrap();
            assert_eq!(
                sink.events,
                vec![
                    (false, 0, 250), // leading Empty gap
                    (true, 250, 40), // media [40..80) -> presentation [250..290)
                    (true, 290, 40), // media [80..120) -> presentation [290..330)
                ]
            );
        }
    }

    #[test]
    fn bounded_muxer_begin_exact_timing_honors_cap_and_checks_begin_twice() {
        use zencodec_media::container::{BoundedMuxer, DynMuxer, MuxOffer, PacketWrite};
        use zencodec_media::session::ProtocolViolation;
        use zenmp4::BoundedMp4Muxer;

        let track = TrackInfo::audio(
            0,
            CodecId::Opus,
            TimeBase::hz(48_000).unwrap(),
            AudioTrackInfo::new(48_000, ChannelOrder::new(2)),
        )
        .with_codec_private(Arc::from(opus_head()))
        .build()
        .unwrap();
        let bad_track = TrackInfo::audio(
            0,
            CodecId::Pcm,
            TimeBase::hz(48_000).unwrap(),
            AudioTrackInfo::new(48_000, ChannelOrder::new(2)),
        )
        .build()
        .unwrap();

        let cap = 1600usize;
        let offer = MuxOffer::new(
            zencodec_media::container::MuxTiming::streaming(),
            zencodec::source::NativeBound::UpperBound(cap as u64),
            zencodec::source::NativeBound::UpperBound(cap as u64 * 2),
            zencodec::source::NativeBound::UpperBound(cap as u64),
        );
        let mut bounded = BoundedMp4Muxer::new(Mp4Muxer::new(), offer, cap);
        DynMuxer::begin_exact_timing(
            &mut bounded,
            core::slice::from_ref(&track),
            MuxHint::default(),
        )
        .unwrap();

        // Calling any begin variant twice must return BeginTwice before checking
        // track validity or cap limits.
        for res in [
            DynMuxer::begin(
                &mut bounded,
                core::slice::from_ref(&bad_track),
                MuxHint::default(),
            ),
            DynMuxer::begin_exact_timing(
                &mut bounded,
                core::slice::from_ref(&bad_track),
                MuxHint::default(),
            ),
            DynMuxer::begin_exact_presentation(
                &mut bounded,
                core::slice::from_ref(&bad_track),
                MuxHint::default(),
            ),
        ] {
            assert!(matches!(
                res,
                Err(SessionError::Protocol(ProtocolViolation::BeginTwice))
            ));
        }

        // Write packets whose combined size exceeds `cap`: with `max_fragment_bytes`
        // preserved across `begin_exact_timing`, the inner muxer splits fragments
        // rather than buffering everything in one fragment.
        let mut out = Vec::new();
        DynMuxer::take_output(&mut bounded, &mut out);
        for i in 0..8i64 {
            let mut pkt = Some(
                Packet::from_vec(vec![0x42 + i as u8; 250])
                    .unwrap()
                    .with_track(0)
                    .with_pts(Timestamp::new(i * 960, TimeBase::hz(48_000).unwrap()))
                    .with_dts(Timestamp::new(i * 960, TimeBase::hz(48_000).unwrap()))
                    .with_duration_ticks(960)
                    .with_random_access(RandomAccess::Yes),
            );
            loop {
                match BoundedMuxer::try_write_packet(&mut bounded, &mut pkt, None).unwrap() {
                    PacketWrite::Accepted => break,
                    PacketWrite::DrainOutput => {
                        assert!(DynMuxer::pending_output(&bounded).len() <= cap);
                        DynMuxer::take_output(&mut bounded, &mut out);
                    }
                    other => panic!("unexpected bounded write result: {other:?}"),
                }
            }
            assert!(DynMuxer::pending_output(&bounded).len() <= cap);
        }
        let finish = DynMuxer::finish(Box::new(bounded), None).unwrap();
        assert!(finish.tail.len() <= cap);
        finish.apply_to(&mut out).unwrap();

        let moof_count = out.windows(4).filter(|w| *w == b"moof").count();
        assert!(
            moof_count >= 2,
            "expected multiple fragments under cap={cap}, got {moof_count}"
        );
        let (_, got) = demux(&out).unwrap();
        assert_eq!(got.len(), 8);
    }

    #[test]
    fn muxed_multitrack_fragments_read_forward_without_backtracking() {
        let input = packets(5);
        let bytes = mux(
            Mp4Muxer::fragmented(),
            &tracks(Some(&AV1C)),
            &input,
            MuxHint::forward_only(),
        )
        .unwrap();
        let reference = demux(&bytes).unwrap().1;
        for chunk in [1, 7, 64, 4096] {
            let (_, got) = demux_forward(&bytes, chunk, false)
                .unwrap_or_else(|e| panic!("chunk {chunk}: {e}"));
            assert_eq!(got.len(), reference.len());
            assert_eq!(
                got.iter().map(super::got).collect::<Vec<_>>(),
                reference.iter().map(super::got).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn overlapping_fragment_extents_do_not_claim_forward_mdat_layout() {
        // Publish a first fragment with one three-byte video sample followed by
        // one three-byte audio sample, then enlarge the video extent to eight
        // bytes. Sorted by start, the first extent begins at the mdat payload
        // and the final (audio) extent still ends exactly at the mdat end, so
        // the old first-start/last-end check would call this a forward layout.
        // In fact the video extent both overlaps the audio extent and overruns
        // the mdat; emitting it first consumes the audio bytes forward.
        let track_info = exact_tracks();
        let mut mux = Mp4Muxer::fragmented();
        mux.begin(&track_info, MuxHint::forward_only()).unwrap();
        let mut bytes = Vec::new();
        mux.take_output(&mut bytes);
        mux.write_packet(timed_packet(0, 0, 40, 0x30, true), Some(&NoPulse))
            .unwrap();
        mux.write_packet(timed_packet(1, 0, 960, 0x70, true), Some(&NoPulse))
            .unwrap();
        Muxer::release_ready_fragment(&mut mux, Some(&NoPulse)).unwrap();
        mux.take_output(&mut bytes);
        mux.write_packet(timed_packet(0, 40, 40, 0x40, false), Some(&NoPulse))
            .unwrap();
        mux.write_packet(timed_packet(1, 960, 960, 0x80, true), Some(&NoPulse))
            .unwrap();
        mux.finish(Some(&NoPulse))
            .unwrap()
            .apply_to(&mut bytes)
            .unwrap();

        let moof = top_level_box_positions(&bytes, b"moof")[0];
        let mdat = top_level_box_positions(&bytes, b"mdat")[0];
        assert!(moof.1 == mdat.0, "fixture must use immediate moof/mdat");
        let trun = bytes[moof.0..moof.1]
            .windows(4)
            .position(|w| w == b"trun")
            .map(|at| moof.0 + at)
            .expect("first moof contains trun");
        assert_eq!(
            u32::from_be_bytes(bytes[trun + 20..trun + 24].try_into().unwrap()),
            3,
            "first trun must start with the three-byte video sample"
        );
        bytes[trun + 20..trun + 24].copy_from_slice(&8u32.to_be_bytes());
        let payload_start = mdat.0 as u64 + 8;
        assert!(
            payload_start + 8 > mdat.1 as u64,
            "fixture must overrun mdat while its final sorted extent remains inside"
        );

        let mut requests = Vec::new();
        let error = demux_forward_logged(&bytes, 64, true, &mut requests)
            .expect_err("overlapping sample ranges cannot be a forward-only layout");
        assert!(
            error.contains("backward request"),
            "expected a backward request once overlap is encountered, got {error:?}"
        );

        let first_sample = requests
            .iter()
            .copied()
            .find(|(offset, _, length)| *offset == payload_start && *length == 8)
            .expect("overlapped first sample request");
        assert_eq!(
            first_sample.1, mdat.0 as u64,
            "the fallback must retain the mdat header instead of consuming it as a supported forward layout: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .any(|(offset, _, length)| { *offset == payload_start + 3 && *length == 3 }),
            "the overlapped audio sample must be requested after video consumed its bytes: {requests:?}"
        );
    }

    #[test]
    fn absent_call_controls_keep_exact_mux_bytes_and_demux_packets() {
        let input = packets(5);
        let tracks = tracks(Some(&AV1C));
        for fragmented in [false, true] {
            let make = || {
                if fragmented {
                    Mp4Muxer::fragmented()
                } else {
                    Mp4Muxer::new()
                }
            };
            let expected = mux(make(), &tracks, &input, MuxHint::default()).unwrap();
            let mut writer = make();
            writer.begin(&tracks, MuxHint::default()).unwrap();
            let mut bytes = Vec::new();
            for packet in &input {
                writer.write_packet(packet.clone(), None).unwrap();
                writer.take_output(&mut bytes);
            }
            writer.finish(None).unwrap().apply_to(&mut bytes).unwrap();
            assert_eq!(bytes, expected);
            let (_, expected_packets) = demux(&expected).unwrap();
            let mut reader = Mp4Demuxer::new(MediaLimits::default());
            let mut cursor = SliceCursor::new(7);
            let mut actual_packets = Vec::new();
            loop {
                let event = cursor
                    .next(&bytes, &mut DemuxStage(&mut reader), None)
                    .unwrap();
                let done = event.is_finished();
                if let DemuxEvent::Packet(packet) = event.into_inner() {
                    actual_packets.push(key(&packet));
                }
                if done {
                    break;
                }
            }
            assert_eq!(
                actual_packets,
                expected_packets.iter().map(key).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn stopped_optional_controls_refuse_before_mp4_state_changes() {
        use zencodec::decode::Input;
        use zencodec::enough::{Stop, StopReason};
        use zencodec_media::container::Demuxer;
        struct Tripped(StopReason);
        impl Stop for Tripped {
            fn check(&self) -> Result<(), StopReason> {
                Err(self.0)
            }
        }
        for reason in [StopReason::Cancelled, StopReason::TimedOut] {
            let pulse = zencodec::how_far::StopOnly::new(Tripped(reason));
            let mut demuxer = Mp4Demuxer::new(MediaLimits::default());
            let requests = demuxer.requested().to_vec();
            assert!(matches!(demuxer.step(Input::empty(), Some(&pulse)),
                Err(SessionError::Cancelled(actual)) if actual == reason));
            assert_eq!(demuxer.requested(), requests);
            let mut muxer = Mp4Muxer::new();
            muxer
                .begin(&tracks(Some(&AV1C)), MuxHint::default())
                .unwrap();
            let pending = muxer.pending_output().to_vec();
            assert!(
                matches!(muxer.write_packet(packets(1).remove(0), Some(&pulse)),
                Err(SessionError::Cancelled(actual)) if actual == reason)
            );
            assert_eq!(muxer.pending_output(), pending);
            assert!(matches!(muxer.finish(Some(&pulse)),
                Err(SessionError::Cancelled(actual)) if actual == reason));
        }
    }

    #[test]
    fn written_files_read_back_packet_for_packet() {
        let av1c = [&[0x81u8, 0x00, 0x0c, 0x00][..], &SEQ].concat();
        let input = packets(9);
        let mut want: Vec<_> = input.iter().map(key).collect();
        want.sort_by_key(|k| (k.0, k.2));
        for (name, m, hint) in [
            ("progressive", Mp4Muxer::new(), MuxHint::default()),
            ("forward-only", Mp4Muxer::new(), MuxHint::forward_only()),
            ("fragmented", Mp4Muxer::fragmented(), MuxHint::default()),
        ] {
            let file = mux(m, &tracks(Some(&av1c)), &input, hint).unwrap();
            let (t, p) = demux(&file).unwrap_or_else(|e| panic!("{name}: {e}"));
            let mut got: Vec<_> = p.iter().map(key).collect();
            got.sort_by_key(|k| (k.0, k.2));
            assert_eq!(got, want, "{name}");
            assert_eq!(
                t[0].codec_private().map(|c| c.to_vec()),
                Some(av1c.clone()),
                "{name}"
            );
            assert_eq!(
                t[1].codec_private().map(|c| c.to_vec()),
                Some(opus_head()),
                "{name}"
            );
            assert_eq!(t[0].edit_delay_ticks(), Some(80), "{name}");
            assert_eq!(
                t[0].video_info().unwrap().color,
                Some(Cicp::new(1, 1, 1, false)),
                "{name}"
            );
            // Durations are the steps between decode times; the last repeats.
            let video: Vec<_> = p.iter().filter(|p| p.track() == 0).collect();
            let durations: Vec<_> = video.iter().map(|p| p.duration_ticks()).collect();
            assert!(
                durations.iter().all(|d| *d == Some(40)),
                "{name}: {durations:?}"
            );
        }
    }

    #[test]
    fn an_av1_track_without_a_record_gets_one_from_its_sequence_header() {
        let av1c = [&[0x81u8, 0x00, 0x0c, 0x00][..], &SEQ].concat();
        for m in [Mp4Muxer::new(), Mp4Muxer::fragmented()] {
            let file = mux(m, &tracks(None), &packets(5), MuxHint::default()).unwrap();
            let (t, _) = demux(&file).unwrap();
            assert_eq!(t[0].codec_private().map(|c| c.to_vec()), Some(av1c.clone()));
        }
        // No sequence header anywhere: refused, not guessed.
        let mut bare = packets(1);
        bare[0] = Packet::from_vec(vec![0x12, 0x00, 0x32, 0x01, 0x00])
            .unwrap()
            .with_track(0)
            .with_pts(Timestamp::new(0, TimeBase::new(1, 1000).unwrap()));
        let e = mux(Mp4Muxer::new(), &tracks(None), &bare, MuxHint::default()).unwrap_err();
        assert!(e.contains("Missing(\"av1C\")"), "{e}");
    }

    #[test]
    fn audio_first_release_before_av1_header_leaves_audio_queued() {
        use zencodec_media::container::{DynMuxer, MuxOffer, MuxTiming, Muxer};
        use zenmp4::BoundedMp4Muxer;

        let track_info = tracks(None);
        let khz48 = TimeBase::new(1, 48_000).unwrap();
        let ms = TimeBase::new(1, 1000).unwrap();

        let make_audio = |idx: usize| {
            Packet::from_vec(vec![0xfc, idx as u8, 0x10, 0x20])
                .unwrap()
                .with_track(1)
                .with_pts(Timestamp::new((idx as i64) * 960, khz48))
                .with_duration_ticks(960)
                .with_random_access(RandomAccess::Yes)
        };
        let mut video_body = vec![0x12, 0x00];
        video_body.extend_from_slice(&SEQ);
        video_body.extend_from_slice(&[0x32, 0x01, 0x00]);
        let video_pkt = Packet::from_vec(video_body)
            .unwrap()
            .with_track(0)
            .with_pts(Timestamp::new(80, ms))
            .with_dts(Timestamp::new(0, ms))
            .with_duration_ticks(40)
            .with_random_access(RandomAccess::Yes);

        // 1. Direct Mp4Muxer::fragmented()
        let mut mux = Mp4Muxer::fragmented();
        mux.begin(&track_info, MuxHint::forward_only()).unwrap();
        let mut bytes = Vec::new();
        mux.take_output(&mut bytes);
        assert_eq!(&bytes[4..8], b"ftyp");
        let ftyp_len = bytes.len();

        mux.write_packet(make_audio(0), Some(&NoPulse)).unwrap();
        mux.write_packet(make_audio(1), Some(&NoPulse)).unwrap();
        // Explicit release before any AV1 packet arrives must succeed without
        // emitting moof/mdat or losing the queued audio packets.
        Muxer::release_ready_fragment(&mut mux, Some(&NoPulse)).unwrap();
        mux.take_output(&mut bytes);
        assert_eq!(bytes.len(), ftyp_len);

        // First AV1 keyframe provides av1C; release now writes moov + queued audio + video.
        mux.write_packet(video_pkt.clone(), Some(&NoPulse)).unwrap();
        Muxer::release_ready_fragment(&mut mux, Some(&NoPulse)).unwrap();
        mux.take_output(&mut bytes);
        assert!(bytes.len() > ftyp_len);
        assert!(!top_level_box_positions(&bytes, b"moov").is_empty());
        assert!(!top_level_box_positions(&bytes, b"moof").is_empty());

        mux.finish(Some(&NoPulse))
            .unwrap()
            .apply_to(&mut bytes)
            .unwrap();

        let (demuxed_tracks, demuxed_packets) = demux(&bytes).unwrap();
        assert_eq!(
            demuxed_tracks[0].codec_private().map(|c| c.to_vec()),
            Some([&[0x81u8, 0x00, 0x0c, 0x00][..], &SEQ].concat())
        );
        let audio_count = demuxed_packets.iter().filter(|p| p.track() == 1).count();
        let video_count = demuxed_packets.iter().filter(|p| p.track() == 0).count();
        assert_eq!(audio_count, 2);
        assert_eq!(video_count, 1);

        // 2. BoundedMp4Muxer behaves consistently via DynMuxer::release_ready_fragment.
        let cap = 64 * 1024;
        let offer = MuxOffer::new(
            MuxTiming::streaming(),
            zencodec::source::NativeBound::UpperBound(cap as u64),
            zencodec::source::NativeBound::UpperBound(cap as u64 * 2),
            zencodec::source::NativeBound::UpperBound(cap as u64),
        );
        let mut bm = BoundedMp4Muxer::new(Mp4Muxer::fragmented(), offer, cap);
        DynMuxer::begin(&mut bm, &track_info, MuxHint::forward_only()).unwrap();
        let mut bbytes = Vec::new();
        DynMuxer::take_output(&mut bm, &mut bbytes);
        let bftyp_len = bbytes.len();
        DynMuxer::write_packet(&mut bm, make_audio(0), Some(&NoPulse)).unwrap();
        DynMuxer::release_ready_fragment(&mut bm, Some(&NoPulse)).unwrap();
        DynMuxer::take_output(&mut bm, &mut bbytes);
        assert_eq!(bbytes.len(), bftyp_len);
        DynMuxer::write_packet(&mut bm, video_pkt, Some(&NoPulse)).unwrap();
        DynMuxer::release_ready_fragment(&mut bm, Some(&NoPulse)).unwrap();
        DynMuxer::take_output(&mut bm, &mut bbytes);
        assert!(bbytes.len() > bftyp_len);
        Box::new(bm)
            .finish(Some(&NoPulse))
            .unwrap()
            .apply_to(&mut bbytes)
            .unwrap();
        let (_, bpackets) = demux(&bbytes).unwrap();
        assert_eq!(bpackets.len(), 2);
    }

    #[test]
    fn the_muxer_output_is_honest() {
        let av1c = [&[0x81u8, 0x00, 0x0c, 0x00][..], &SEQ].concat();
        for make in [Mp4Muxer::new as fn() -> Mp4Muxer, Mp4Muxer::fragmented] {
            check_muxer_output_honesty(make, &tracks(Some(&av1c)), &packets(9)).unwrap();
        }
    }

    #[test]
    fn what_mp4_cannot_carry_is_refused() {
        let av1c = [&[0x81u8, 0x00, 0x0c, 0x00][..], &SEQ].concat();
        let ok = tracks(Some(&av1c));
        // A clock that is not 1/timescale.
        let ntsc = vec![
            TrackInfo::video(
                0,
                CodecId::Av1,
                TimeBase::new(1001, 30_000).unwrap(),
                VideoTrackInfo::new(64, 48),
            )
            .with_codec_private(Arc::from(av1c.as_slice()))
            .build()
            .unwrap(),
        ];
        let mut m = Mp4Muxer::new();
        assert!(matches!(
            m.begin(&ntsc, MuxHint::default()),
            Err(SessionError::Codec(Mp4Error::UnsupportedTimeBase))
        ));
        // Decode times must increase.
        let mut p = packets(2);
        p.swap(0, 3);
        let e = mux(Mp4Muxer::new(), &ok, &p, MuxHint::default()).unwrap_err();
        assert!(e.contains("DecodeOrder"), "{e}");
        // Opus needs its OpusHead; a codec with no sample entry is refused.
        let mut bad = ok.clone();
        bad[1] = TrackInfo::audio(
            1,
            CodecId::Opus,
            TimeBase::new(1, 48_000).unwrap(),
            AudioTrackInfo::new(48_000, ChannelOrder::new(2)),
        )
        .with_codec_private(Arc::from(&b"not opus"[..]))
        .build()
        .unwrap();
        assert!(matches!(
            Mp4Muxer::new().begin(&bad, MuxHint::default()),
            Err(SessionError::Codec(Mp4Error::BadCodecPrivate))
        ));
        bad[1] = TrackInfo::audio(
            1,
            CodecId::Pcm,
            TimeBase::new(1, 48_000).unwrap(),
            AudioTrackInfo::new(48_000, ChannelOrder::new(2)),
        )
        .build()
        .unwrap();
        assert!(matches!(
            Mp4Muxer::new().begin(&bad, MuxHint::default()),
            Err(SessionError::Codec(Mp4Error::UnsupportedCodec))
        ));
    }

    fn timing_packet(pts: i64, dts: i64, duration: Option<u64>) -> Packet {
        let mut packet = Packet::from_vec(vec![0x32, 1, 0])
            .unwrap()
            .with_pts(Timestamp::new(pts, TimeBase::MILLIS))
            .with_dts(Timestamp::new(dts, TimeBase::MILLIS));
        if let Some(duration) = duration {
            packet = packet.with_duration_ticks(duration);
        }
        packet
    }

    #[test]
    fn exact_timing_prepares_nonzero_origins_and_never_guesses_duration() {
        for hint in [MuxHint::default(), MuxHint::forward_only()] {
            let info = tracks(Some(&AV1C));
            let mut mux = Mp4Muxer::new();
            let timing = mux.begin_exact_timing(&info, hint).unwrap();
            assert!(!timing.patches_at_finish());
            let packets = [
                timing_packet(42, 40, Some(17)),
                timing_packet(60, 57, Some(23)),
            ];
            let mut bytes = Vec::new();
            mux.take_output(&mut bytes);
            for packet in &packets {
                mux.write_packet(packet.clone(), Some(&NoPulse)).unwrap();
                mux.take_output(&mut bytes);
            }
            let finish = mux.finish(Some(&NoPulse)).unwrap();
            assert!(finish.patches.is_empty());
            bytes.extend_from_slice(&finish.tail);
            let (_, got) = demux(&bytes).unwrap();
            for (got, expected) in got.iter().zip(&packets) {
                assert_eq!(got.pts(), expected.pts());
                assert_eq!(got.dts(), expected.dts());
                assert_eq!(got.duration_ticks(), expected.duration_ticks());
            }
            assert_eq!(got.len(), packets.len());

            for invalid in [
                timing_packet(0, 0, None),
                timing_packet(0, -1, Some(1)),
                timing_packet(0, 0, Some(u64::MAX)),
            ] {
                let mut mux = Mp4Muxer::new();
                mux.begin_exact_timing(&info, hint).unwrap();
                let header = mux.pending_output().to_vec();
                assert!(mux.write_packet(invalid, Some(&NoPulse)).is_err());
                assert_eq!(mux.pending_output(), header);
            }
        }
    }

    #[test]
    fn exact_timing_preparation_failure_leaves_no_partial_header_or_tracks() {
        let mut info = tracks(Some(&AV1C));
        info[1] = TrackInfo::video(
            1,
            CodecId::Pcm,
            TimeBase::MILLIS,
            VideoTrackInfo::new(64, 48),
        )
        .build()
        .unwrap();
        let mut mux = Mp4Muxer::new();
        assert!(mux.begin_exact_timing(&info, MuxHint::default()).is_err());
        assert!(mux.pending_output().is_empty());
        // A failed preparation has not begun; no earlier track leaks into retry.
        mux.begin_exact_timing(&tracks(Some(&AV1C)), MuxHint::default())
            .unwrap();
        assert!(matches!(
            mux.begin_exact_timing(&info, MuxHint::default()),
            Err(SessionError::Protocol(
                zencodec_media::session::ProtocolViolation::BeginTwice
            ))
        ));
    }

    #[test]
    fn mux_timing_ranges_are_checked_before_writing() {
        for make in [Mp4Muxer::new as fn() -> Mp4Muxer, Mp4Muxer::fragmented] {
            for packet in [
                timing_packet(0, 0, Some(u64::MAX)),
                timing_packet(0, 0, Some(u64::from(u32::MAX) + 1)),
                timing_packet(i64::MIN, 1, Some(1)),
                timing_packet(i64::from(i32::MAX) + 1, 0, Some(1)),
                timing_packet(i64::from(i32::MIN) - 1, 0, Some(1)),
                timing_packet(i64::MAX, i64::MAX, Some(1)),
            ] {
                let mut muxer = make();
                muxer
                    .begin(&tracks(Some(&AV1C)), MuxHint::default())
                    .unwrap();
                assert!(matches!(
                    muxer.write_packet(packet, Some(&NoPulse)),
                    Err(SessionError::Codec(Mp4Error::Overflow))
                ));
            }
        }
    }

    #[test]
    fn mux_inferred_duration_must_fit_the_sample_table() {
        for make in [Mp4Muxer::new as fn() -> Mp4Muxer, Mp4Muxer::fragmented] {
            let mut muxer = make();
            muxer
                .begin(&tracks(Some(&AV1C)), MuxHint::default())
                .unwrap();
            muxer
                .write_packet(timing_packet(0, 0, None), Some(&NoPulse))
                .unwrap();
            let next = i64::from(u32::MAX) + 1;
            assert!(matches!(
                muxer.write_packet(timing_packet(next, next, None), Some(&NoPulse)),
                Err(SessionError::Codec(Mp4Error::Overflow))
            ));
        }
    }

    #[test]
    fn mux_negative_decode_times_are_refused_instead_of_clamped() {
        for make in [Mp4Muxer::new as fn() -> Mp4Muxer, Mp4Muxer::fragmented] {
            let mut muxer = make();
            muxer
                .begin(&tracks(Some(&AV1C)), MuxHint::default())
                .unwrap();
            assert!(matches!(
                muxer.write_packet(timing_packet(0, -1, Some(1)), Some(&NoPulse)),
                Err(SessionError::Unsupported(UnsupportedMedia::Container))
            ));
        }
    }

    #[test]
    fn mux_track_delays_and_packet_additions_are_not_silently_lost() {
        use zencodec::time::FrameDuration;
        use zencodec_media::packet::{PacketAddition, PacketPayload};
        let delay = FrameDuration::new(1, 1000).unwrap();
        for make in [Mp4Muxer::new as fn() -> Mp4Muxer, Mp4Muxer::fragmented] {
            for track in [
                TrackInfo::video(
                    0,
                    CodecId::Av1,
                    TimeBase::MILLIS,
                    VideoTrackInfo::new(64, 48),
                )
                .with_codec_private(Arc::from(AV1C.as_slice()))
                .with_codec_delay(delay)
                .build()
                .unwrap(),
                TrackInfo::video(
                    0,
                    CodecId::Av1,
                    TimeBase::MILLIS,
                    VideoTrackInfo::new(64, 48),
                )
                .with_codec_private(Arc::from(AV1C.as_slice()))
                .with_seek_preroll(delay)
                .build()
                .unwrap(),
            ] {
                assert!(matches!(
                    make().begin(&[track], MuxHint::default()),
                    Err(SessionError::Unsupported(UnsupportedMedia::Container))
                ));
            }
            let mut muxer = make();
            muxer
                .begin(&tracks(Some(&AV1C)), MuxHint::default())
                .unwrap();
            let packet = timing_packet(0, 0, Some(40))
                .with_addition(PacketAddition::new(1, PacketPayload::Owned(vec![9])));
            assert!(matches!(
                muxer.write_packet(packet, Some(&NoPulse)),
                Err(SessionError::Unsupported(UnsupportedMedia::Container))
            ));
        }
    }

    #[test]
    fn opus_delay_must_match_the_record_it_will_write() {
        use zencodec::time::FrameDuration;
        let track = |samples| {
            TrackInfo::audio(
                0,
                CodecId::Opus,
                TimeBase::hz(48_000).unwrap(),
                AudioTrackInfo::new(48_000, ChannelOrder::new(2)),
            )
            .with_codec_private(Arc::from(opus_head()))
            .with_codec_delay(FrameDuration::new(samples, 48_000).unwrap())
            .build()
            .unwrap()
        };
        for make in [Mp4Muxer::new as fn() -> Mp4Muxer, Mp4Muxer::fragmented] {
            assert!(matches!(
                make().begin(&[track(100)], MuxHint::default()),
                Err(SessionError::Unsupported(UnsupportedMedia::Container))
            ));
            let packet = Packet::from_vec(vec![1, 2, 3])
                .unwrap()
                .with_pts(Timestamp::new(0, TimeBase::hz(48_000).unwrap()))
                .with_duration_ticks(960);
            let bytes = mux(make(), &[track(312)], &[packet], MuxHint::default()).unwrap();
            let (got, _) = demux(&bytes).unwrap();
            assert_eq!(got[0].codec_delay(), track(312).codec_delay());
        }
    }

    #[test]
    fn mux_nonzero_decode_origin_is_preserved_or_refused() {
        let input = [timing_packet(40, 40, Some(40))];
        let mut progressive = Mp4Muxer::new();
        progressive
            .begin(&tracks(Some(&AV1C)), MuxHint::default())
            .unwrap();
        progressive
            .write_packet(input[0].clone(), Some(&NoPulse))
            .unwrap();
        assert!(matches!(
            progressive.finish(Some(&NoPulse)),
            Err(SessionError::Unsupported(UnsupportedMedia::Container))
        ));
        let bytes = mux(
            Mp4Muxer::fragmented(),
            &tracks(Some(&AV1C)),
            &input,
            MuxHint::default(),
        )
        .unwrap();
        let (_, output) = demux(&bytes).unwrap();
        assert_eq!(output[0].pts(), input[0].pts());
        assert_eq!(output[0].dts(), input[0].dts());
    }

    #[test]
    fn mux_inconsistent_explicit_durations_are_refused() {
        for make in [Mp4Muxer::new as fn() -> Mp4Muxer, Mp4Muxer::fragmented] {
            for dts in [20, 60] {
                let mut muxer = make();
                muxer
                    .begin(&tracks(Some(&AV1C)), MuxHint::default())
                    .unwrap();
                muxer
                    .write_packet(timing_packet(0, 0, Some(40)), Some(&NoPulse))
                    .unwrap();
                assert!(matches!(
                    muxer.write_packet(timing_packet(dts, dts, Some(40)), Some(&NoPulse)),
                    Err(SessionError::Unsupported(UnsupportedMedia::Container))
                ));
            }
        }
    }

    #[test]
    fn unsupported_trims_and_mismatched_dts_clocks_are_refused() {
        use zencodec::time::FrameDuration;
        use zencodec_media::packet::Discard;
        use zencodec_media::session::{ProtocolViolation, UnsupportedMedia};

        let ms = TimeBase::MILLIS;
        let negative = TrackInfo::video(0, CodecId::Av1, ms, VideoTrackInfo::new(64, 48))
            .with_codec_private(Arc::from(AV1C.as_slice()))
            .with_edit_delay_ticks(-420)
            .build()
            .unwrap();
        let valid = TrackInfo::video(0, CodecId::Av1, ms, VideoTrackInfo::new(64, 48))
            .with_codec_private(Arc::from(AV1C.as_slice()))
            .build()
            .unwrap();
        let padding = FrameDuration::new(1, 1000).unwrap();
        for make in [Mp4Muxer::new as fn() -> Mp4Muxer, Mp4Muxer::fragmented] {
            assert!(matches!(
                make().begin(core::slice::from_ref(&negative), MuxHint::default()),
                Err(SessionError::Unsupported(UnsupportedMedia::Container))
            ));
            for discard in [
                Discard::start(padding),
                Discard::end(padding),
                Discard::start(padding).with_end(padding),
            ] {
                let mut muxer = make();
                muxer
                    .begin(core::slice::from_ref(&valid), MuxHint::default())
                    .unwrap();
                let packet = Packet::from_vec(vec![0x32, 1, 0])
                    .unwrap()
                    .with_pts(Timestamp::new(1000, ms))
                    .with_duration_ticks(40)
                    .with_discard(discard);
                assert!(matches!(
                    muxer.write_packet(packet, Some(&NoPulse)),
                    Err(SessionError::Unsupported(UnsupportedMedia::Container))
                ));
            }
            let mut muxer = make();
            muxer
                .begin(core::slice::from_ref(&valid), MuxHint::default())
                .unwrap();
            let packet = Packet::from_vec(vec![0x32, 1, 0])
                .unwrap()
                .with_pts(Timestamp::new(1000, ms))
                .with_dts(Timestamp::new(1, TimeBase::new(1, 1).unwrap()))
                .with_duration_ticks(40);
            assert!(matches!(
                muxer.write_packet(packet, Some(&NoPulse)),
                Err(SessionError::Protocol(ProtocolViolation::ClockMismatch))
            ));
        }
    }

    #[test]
    fn mux_display_dimensions_must_fit_the_track_header() {
        for fragmented in [false, true] {
            for (width, height) in [(65_536, 48), (64, 65_536), (u32::MAX, 48), (64, u32::MAX)] {
                let track = TrackInfo::video(
                    0,
                    CodecId::Av1,
                    TimeBase::MILLIS,
                    VideoTrackInfo::new(64, 48).with_display(width, height),
                )
                .with_codec_private(Arc::from(AV1C))
                .build()
                .unwrap();
                let mut m = if fragmented {
                    Mp4Muxer::fragmented()
                } else {
                    Mp4Muxer::new()
                };
                assert!(
                    matches!(
                        m.begin(&[track], MuxHint::default()),
                        Err(SessionError::Codec(Mp4Error::DimensionsTooLarge))
                    ),
                    "unrepresentable display {width}x{height} was accepted"
                );
                assert!(m.pending_output().is_empty());
            }
            let track = TrackInfo::video(
                0,
                CodecId::Av1,
                TimeBase::MILLIS,
                VideoTrackInfo::new(64, 48).with_display(u16::MAX.into(), u16::MAX.into()),
            )
            .with_codec_private(Arc::from(AV1C))
            .build()
            .unwrap();
            let mut m = if fragmented {
                Mp4Muxer::fragmented()
            } else {
                Mp4Muxer::new()
            };
            m.begin(&[track], MuxHint::default()).unwrap();
        }
    }

    fn movie_clock_box_duration(bytes: &[u8], tag: &[u8; 4]) -> u64 {
        let at = bytes.windows(4).position(|w| w == tag).unwrap();
        let body = &bytes[at + 8..];
        let track_header = tag == b"tkhd";
        match bytes[at + 4] {
            0 => {
                let offset = if track_header { 16 } else { 12 };
                u64::from(u32::from_be_bytes(
                    body[offset..offset + 4].try_into().unwrap(),
                ))
            }
            1 => {
                let offset = if track_header { 24 } else { 20 };
                u64::from_be_bytes(body[offset..offset + 8].try_into().unwrap())
            }
            version => panic!("unsupported duration box version {version}"),
        }
    }

    #[test]
    fn movie_clock_lengths_cover_fractional_media() {
        for (timescale, ticks) in [(48_000, 1), (24_000, 1001), (1000, 40)] {
            let clock = TimeBase::new(1, timescale).unwrap();
            let track = TrackInfo::video(0, CodecId::Av1, clock, VideoTrackInfo::new(64, 48))
                .with_codec_private(Arc::from(AV1C))
                .build()
                .unwrap();
            let packet = Packet::from_vec(vec![0x12, 0])
                .unwrap()
                .with_track(0)
                .with_pts(Timestamp::new(0, clock))
                .with_duration_ticks(ticks);
            let bytes = mux(Mp4Muxer::new(), &[track], &[packet], MuxHint::default()).unwrap();
            assert_eq!(movie_clock_box_duration(&bytes, b"mdhd"), ticks);
            for tag in [b"mvhd", b"tkhd"] {
                let duration = movie_clock_box_duration(&bytes, tag);
                let media_end = u128::from(ticks) * 1000;
                assert!(
                    u128::from(duration) * u128::from(timescale) >= media_end,
                    "movie header ended before the media: {duration} ms for {ticks}/{timescale} s"
                );
                assert!(
                    duration == 0 || u128::from(duration - 1) * u128::from(timescale) < media_end
                );
            }
        }
    }
}
