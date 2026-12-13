//! The muxer: progressive (`moov` at the end, one patch for the `mdat`
//! size) or fragmented (`moov` up front, then `moof` + `mdat` pairs; no
//! patches).

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use zencodec::encode::OutputBuffer;
use zencodec::source::NativeBound;
use zencodec::time::{Rounding, TimeBase, Timestamp, duration_to_ticks};
use zencodec_media::container::{
    BoundedMuxer, DynMuxer, MuxFinish, MuxHint, MuxOffer, MuxTiming, Muxer, PacketWrite, Patch,
    erase_bounded_muxer,
};
use zencodec_media::packet::{Packet, RandomAccess};
use zencodec_media::registry::{
    ContainerId, MediaError, MuxFactory, MuxNeeds, MuxPlan, TimingPolicy,
};
use zencodec_media::resources::JobResources;
use zencodec_media::session::{ErasedError, ProtocolViolation, SessionError, UnsupportedMedia};
use zencodec_media::timeline::{EditRate, EditSegment};
use zencodec_media::track::{CodecId, TrackInfo, TrackKind};

use crate::Mp4Error;

type Res<T> = Result<T, SessionError<Mp4Error>>;

fn err<T>(e: Mp4Error) -> Res<T> {
    Err(SessionError::Codec(e))
}

/// The movie timescale (`mvhd`, `tkhd`, `elst` durations).
const MOVIE_TIMESCALE: u32 = 1000;
/// A fragment closes at this many bytes even without a random-access point.
const FRAGMENT_BYTES: usize = 8 << 20;

pub(crate) fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let len = body.len() + 8;
    let mut v = Vec::with_capacity(len + 8);
    match u32::try_from(len) {
        Ok(n) => {
            v.extend_from_slice(&n.to_be_bytes());
            v.extend_from_slice(kind);
        }
        Err(_) => {
            v.extend_from_slice(&1u32.to_be_bytes());
            v.extend_from_slice(kind);
            v.extend_from_slice(&(len as u64 + 8).to_be_bytes());
        }
    }
    v.extend_from_slice(body);
    v
}

pub(crate) fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(body.len() + 4);
    b.push(version);
    b.extend_from_slice(&flags.to_be_bytes()[1..]);
    b.extend_from_slice(body);
    bx(kind, &b)
}

#[derive(Clone, Copy, Debug)]
struct MuxSample {
    /// File offset (progressive) or offset in the fragment's data.
    offset: u64,
    size: u32,
    dts: i64,
    cts: i64,
    /// Known once the next sample's dts arrives (or from the packet).
    duration: Option<u64>,
    sync: bool,
}

#[derive(Debug)]
struct MuxTrack {
    info: TrackInfo,
    timescale: u32,
    handler: [u8; 4],
    /// `None` for an AV1 track still waiting for a sequence header.
    entry: Option<Vec<u8>>,
    /// Progressive: every sample. Fragmented: samples not yet in a fragment.
    samples: Vec<MuxSample>,
    /// Fragmented: the payloads of `samples`.
    data: Vec<Vec<u8>>,
    last_dts: Option<i64>,
    /// Decode time after the last sample written to a fragment.
    written_dts: Option<i64>,
    /// Total duration in media ticks (for headers).
    end_dts: i64,
    /// The last step between decode times, for the final sample.
    last_step: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Progressive,
    Fragmented,
}

/// Pull-output MP4 writer. [`Mp4Muxer::new`] writes a progressive file
/// (`moov` at the end; `finish` patches the `mdat` size), or a fragmented
/// one when `begin` gets [`MuxHint::forward_only`];
/// [`Mp4Muxer::fragmented`] always fragments. Fragments start at video
/// random-access points (or every 8 MiB without video).
///
/// Track clocks must be `1/timescale` (MP4 counts integer ticks of a
/// per-track timescale). Configuration records come from `codec_private`
/// in the forms [`Mp4Demuxer`](crate::Mp4Demuxer) returns them.
///
/// Movie/track-header lengths use a 1000-Hz clock and round upward to cover
/// fractional media lengths. Sample timestamps and durations retain their
/// native track clock. Unrepresentable finite header lengths are refused.
#[derive(Debug)]
pub struct Mp4Muxer {
    out: OutputBuffer,
    want: Option<Layout>,
    layout: Layout,
    begun: bool,
    tracks: Vec<MuxTrack>,
    /// Offset of the `mdat` header (progressive).
    mdat_at: u64,
    /// Fragment sequence number.
    sequence: u32,
    /// Fragmented: whether `moov` is out (it waits for derived `av1C`s).
    header_written: bool,
    /// Payload bytes waiting in the open fragment.
    fragment_bytes: usize,
    /// Maximum fragment byte budget before rolling a new fragment.
    max_fragment_bytes: usize,
    /// Checked admission never infers an explicit sample duration.
    exact_timing: bool,
    /// Movie header and `elst` timescale (default 1000 Hz; promoted via LCM to
    /// represent multi-segment edit durations without rounding).
    movie_timescale: u32,
}

impl Default for Mp4Muxer {
    fn default() -> Self {
        Self::new()
    }
}

impl Mp4Muxer {
    /// Progressive, or fragmented for a forward-only destination.
    pub fn new() -> Self {
        Self {
            out: OutputBuffer::new(),
            want: None,
            layout: Layout::Progressive,
            begun: false,
            tracks: Vec::new(),
            mdat_at: 0,
            sequence: 0,
            header_written: false,
            fragment_bytes: 0,
            max_fragment_bytes: FRAGMENT_BYTES,
            exact_timing: false,
            movie_timescale: MOVIE_TIMESCALE,
        }
    }

    /// Always fragmented: no patches, playable while it is written.
    pub fn fragmented() -> Self {
        Self {
            want: Some(Layout::Fragmented),
            ..Self::new()
        }
    }

    pub(crate) fn with_max_fragment_bytes(mut self, bytes: usize) -> Self {
        self.max_fragment_bytes = bytes.max(1);
        self
    }

    /// Begin with exact packet timing, refusing any packet without an explicit
    /// duration before it changes output. Supplied PTS/DTS are never rebased;
    /// absent DTS uses PTS as decode time. Native timestamp/range and contiguous
    /// decode-duration checks still apply to each subsequent packet.
    ///
    /// Uses fragmented output on both seekable and forward-only destinations,
    /// because progressive sample tables cannot represent an unknown nonzero
    /// decode origin. No header promises that every future packet is admissible.
    /// This does not certify metadata retention or bound native workspace.
    pub fn begin_exact_timing(&mut self, tracks: &[TrackInfo], hint: MuxHint) -> Res<MuxTiming> {
        if self.begun {
            return Err(SessionError::Protocol(ProtocolViolation::BeginTwice));
        }
        // Construct off to the side: a preparation error exposes no partial
        // tracks or header. Keep the successfully prepared object itself.
        let mut prepared = Self::fragmented();
        prepared.max_fragment_bytes = self.max_fragment_bytes;
        prepared.exact_timing = true;
        let timing = prepared.begin(tracks, hint)?;
        *self = prepared;
        Ok(timing)
    }

    /// Movie header extents use `Rounding::Ceil`, covering the full media.
    fn movie_ticks_for(movie_timescale: u32, t: &MuxTrack, ticks: i64) -> Res<u64> {
        let unsigned =
            u128::try_from(ticks).map_err(|_| SessionError::Codec(Mp4Error::Overflow))?;
        let movie_clock = TimeBase::hz(movie_timescale)
            .map_err(|_| SessionError::Codec(Mp4Error::ZeroTimescale))?;
        match Timestamp::new(ticks, t.info.time_base()).rescale(movie_clock, Rounding::Ceil) {
            Ok(value) => {
                return u64::try_from(value.ticks())
                    .map_err(|_| SessionError::Codec(Mp4Error::Overflow));
            }
            Err(zencodec::animation::TimingError::Overflow) => {}
            Err(_) => return err(Mp4Error::Overflow),
        }
        // Version-1 duration fields have a wider unsigned range than Timestamp.
        // Preserve that range with the same ceiling rule, never saturation.
        let value = u64::try_from(
            (unsigned * u128::from(movie_timescale)).div_ceil(u128::from(t.timescale)),
        )
        .map_err(|_| SessionError::Codec(Mp4Error::Overflow))?;
        // ISO BMFF reserves the all-ones duration for an unknown extent.
        if value == u64::MAX {
            return err(Mp4Error::Overflow);
        }
        Ok(value)
    }

    /// Give the last held sample of `track` its duration from `dts`.
    fn close_previous(track: &mut MuxTrack, dts: i64) -> Res<()> {
        if let Some(prev) = track.samples.last_mut()
            && prev.duration.is_none()
        {
            let d = dts
                .checked_sub(prev.dts)
                .and_then(|d| u32::try_from(d).ok())
                .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
            prev.duration = Some(u64::from(d));
            track.last_step = Some(u64::from(d));
        }
        Ok(())
    }

    fn ftyp_for(layout: Layout, tracks: &[MuxTrack]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"isom");
        b.extend_from_slice(&0x200u32.to_be_bytes());
        b.extend_from_slice(b"isom");
        b.extend_from_slice(b"iso2");
        if layout == Layout::Fragmented {
            b.extend_from_slice(b"iso5");
            b.extend_from_slice(b"iso6");
        }
        if tracks.iter().any(|t| *t.info.codec() == CodecId::Av1) {
            b.extend_from_slice(b"av01");
        }
        if tracks.iter().any(|t| *t.info.codec() == CodecId::Vp9) {
            b.extend_from_slice(b"vp09");
        }
        b.extend_from_slice(b"mp41");
        bx(b"ftyp", &b)
    }

    /// Track presentation duration in `movie_timescale` per ISO/IEC 14496-12 §8.3.2:
    /// sum of finite edit segment durations when an edit list is present, otherwise
    /// the rescaled media decode extent.
    fn track_movie_duration_for(movie_timescale: u32, t: &MuxTrack) -> Res<u64> {
        let edits = &t.info.timing().edits;
        if !edits.is_empty() {
            let movie_clock = TimeBase::hz(movie_timescale)
                .map_err(|_| SessionError::Codec(Mp4Error::ZeroTimescale))?;
            let mut sum = 0u64;
            for &seg in edits.iter() {
                let dur = match seg {
                    EditSegment::Empty { duration } | EditSegment::Media { duration, .. } => {
                        duration
                    }
                    _ => return Err(SessionError::Unsupported(UnsupportedMedia::Container)),
                };
                let ticks = duration_to_ticks(dur, movie_clock)
                    .map_err(|_| SessionError::Codec(Mp4Error::Overflow))?;
                sum = sum
                    .checked_add(ticks)
                    .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
            }
            // ISO BMFF reserves all-ones for an unknown duration extent.
            if sum == u64::MAX {
                return err(Mp4Error::Overflow);
            }
            Ok(sum)
        } else {
            Self::movie_ticks_for(movie_timescale, t, t.end_dts)
        }
    }

    /// `moov`; with `tables` false (fragmented) the sample tables are empty
    /// and `mvex` declares the fragments.
    fn moov(&self, tables: bool) -> Res<Vec<u8>> {
        Self::moov_for(self.movie_timescale, &self.tracks, tables)
    }

    fn moov_for(movie_timescale: u32, tracks: &[MuxTrack], tables: bool) -> Res<Vec<u8>> {
        let duration = if tables {
            tracks.iter().try_fold(0u64, |duration, t| -> Res<u64> {
                Ok(duration.max(Self::track_movie_duration_for(movie_timescale, t)?))
            })?
        } else {
            // An initialization segment declares no duration for its fragments.
            0
        };
        let mut body = mvhd(movie_timescale, duration, tracks.len() as u32 + 1);
        for (i, t) in tracks.iter().enumerate() {
            body.extend_from_slice(&Self::trak_for(movie_timescale, i, t, tables)?);
        }
        if !tables {
            let mut mvex = Vec::new();
            for i in 0..tracks.len() {
                let mut trex = (i as u32 + 1).to_be_bytes().to_vec();
                trex.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                mvex.extend_from_slice(&full(b"trex", 0, 0, &trex));
            }
            body.extend_from_slice(&bx(b"mvex", &mvex));
        }
        Ok(bx(b"moov", &body))
    }

    fn trak_for(movie_timescale: u32, i: usize, t: &MuxTrack, tables: bool) -> Res<Vec<u8>> {
        let id = i as u32 + 1;
        let media_duration = if tables {
            u64::try_from(t.end_dts).unwrap_or(0)
        } else {
            0
        };
        let movie_duration = if tables {
            Self::track_movie_duration_for(movie_timescale, t)?
        } else {
            0
        };
        let video = t.info.kind() == TrackKind::Video;
        let (w, h) = t
            .info
            .video_info()
            .map(|v| v.display.unwrap_or((v.coded_width, v.coded_height)))
            .unwrap_or((0, 0));
        // tkhd, version 1 for 64-bit times.
        let mut tkhd = vec![0u8; 16];
        tkhd.extend_from_slice(&id.to_be_bytes());
        tkhd.extend_from_slice(&[0; 4]);
        tkhd.extend_from_slice(&movie_duration.to_be_bytes());
        tkhd.extend_from_slice(&[0; 8]);
        tkhd.extend_from_slice(&[0, 0, 0, 0]); // layer, alternate group
        tkhd.extend_from_slice(if t.handler == *b"soun" {
            &[1, 0]
        } else {
            &[0, 0]
        });
        tkhd.extend_from_slice(&[0, 0]);
        tkhd.extend_from_slice(&IDENTITY);
        tkhd.extend_from_slice(&(w << 16).to_be_bytes());
        tkhd.extend_from_slice(&(h << 16).to_be_bytes());
        let mut trak = full(b"tkhd", 1, 3, &tkhd);
        let edits = &t.info.timing().edits;
        if !edits.is_empty() {
            let movie_clock = TimeBase::hz(movie_timescale)
                .map_err(|_| SessionError::Codec(Mp4Error::ZeroTimescale))?;
            let count =
                u32::try_from(edits.len()).map_err(|_| SessionError::Codec(Mp4Error::Overflow))?;
            let mut elst = count.to_be_bytes().to_vec();
            for &seg in edits.iter() {
                match seg {
                    EditSegment::Empty { duration } => {
                        let seg_dur = duration_to_ticks(duration, movie_clock)
                            .map_err(|_| SessionError::Codec(Mp4Error::Overflow))?;
                        elst.extend_from_slice(&seg_dur.to_be_bytes());
                        elst.extend_from_slice(&(-1i64).to_be_bytes());
                        elst.extend_from_slice(&0x0001_0000u32.to_be_bytes());
                    }
                    EditSegment::Media {
                        start,
                        duration,
                        rate,
                    } => {
                        let seg_dur = duration_to_ticks(duration, movie_clock)
                            .map_err(|_| SessionError::Codec(Mp4Error::Overflow))?;
                        let rate_fixed = edit_rate_to_fixed_16_16(rate)
                            .ok_or(SessionError::Unsupported(UnsupportedMedia::Container))?;
                        elst.extend_from_slice(&seg_dur.to_be_bytes());
                        elst.extend_from_slice(&start.ticks().to_be_bytes());
                        elst.extend_from_slice(&rate_fixed.to_be_bytes());
                    }
                    _ => return Err(SessionError::Unsupported(UnsupportedMedia::Container)),
                }
            }
            trak.extend_from_slice(&bx(b"edts", &full(b"elst", 1, 0, &elst)));
        } else if let Some(delay) = t.info.edit_delay_ticks()
            && delay >= 0
        {
            // A fragmented moov is written before the duration is known: its
            // edit has segment_duration 0, which runs to the end of the media.
            let mut elst = 1u32.to_be_bytes().to_vec();
            elst.extend_from_slice(&movie_duration.to_be_bytes());
            elst.extend_from_slice(&delay.to_be_bytes());
            elst.extend_from_slice(&0x0001_0000u32.to_be_bytes());
            trak.extend_from_slice(&bx(b"edts", &full(b"elst", 1, 0, &elst)));
        }
        let mut mdhd = vec![0u8; 16];
        mdhd.extend_from_slice(&t.timescale.to_be_bytes());
        mdhd.extend_from_slice(&media_duration.to_be_bytes());
        mdhd.extend_from_slice(&[0x55, 0xC4, 0, 0]); // "und"
        let mut hdlr = vec![0u8; 4];
        hdlr.extend_from_slice(&t.handler);
        hdlr.extend_from_slice(&[0; 12]);
        hdlr.extend_from_slice(if video {
            b"VideoHandler\0"
        } else {
            b"SoundHandler\0"
        });
        let header = if video {
            full(b"vmhd", 0, 1, &[0; 8])
        } else if t.handler == *b"soun" {
            full(b"smhd", 0, 0, &[0; 4])
        } else {
            full(b"nmhd", 0, 0, &[])
        };
        let dref = full(
            b"dref",
            0,
            0,
            &[&1u32.to_be_bytes()[..], &full(b"url ", 0, 1, &[])].concat(),
        );
        let mut stsd = 1u32.to_be_bytes().to_vec();
        stsd.extend_from_slice(
            t.entry
                .as_ref()
                .ok_or(SessionError::Codec(Mp4Error::Missing("av1C")))?,
        );
        let mut stbl = full(b"stsd", 0, 0, &stsd);
        stbl.extend_from_slice(&if tables {
            sample_tables(t)
        } else {
            empty_tables()
        });
        let minf = bx(
            b"minf",
            &[header, bx(b"dinf", &dref), bx(b"stbl", &stbl)].concat(),
        );
        let mdia = bx(
            b"mdia",
            &[full(b"mdhd", 1, 0, &mdhd), full(b"hdlr", 0, 0, &hdlr), minf].concat(),
        );
        trak.extend_from_slice(&mdia);
        Ok(bx(b"trak", &trak))
    }

    /// Fragmented: write `moov` once every sample entry is known.
    fn write_header(&mut self) -> Res<()> {
        if !self.header_written && self.tracks.iter().all(|t| t.entry.is_some()) {
            let moov = self.moov(false)?;
            self.out.push(&moov);
            self.header_written = true;
        }
        Ok(())
    }
}

/// Exact worst-case serialized byte size of one MP4 fragment (`moof` + `mdat`)
/// emitted by [`Mp4Muxer::flush_fragment`]:
/// - `moof` header (8) + `mfhd` (16) + `mdat` header (8) = 32 bytes
/// - per participating track `traf`: `traf`(8) + `tfhd`(16) + `tfdt` v1(20) + `trun` header(20) = 64 bytes
/// - per sample in `trun`: duration(4) + size(4) + flags(4) + optional cts(4) = 16 bytes
/// - plus `payload_bytes`.
fn fragment_serialized_upper_bound(
    active_tracks: usize,
    sample_count: usize,
    payload_bytes: usize,
) -> u128 {
    32u128 + (active_tracks as u128) * 64 + (sample_count as u128) * 16 + (payload_bytes as u128)
}

fn checked_trun_data_offset(data_pos: usize) -> Res<i32> {
    i32::try_from(data_pos).map_err(|_| SessionError::Codec(Mp4Error::Overflow))
}

#[derive(Clone, Copy)]
struct ValidatedPacket {
    index: usize,
    dts: i64,
    cts: i32,
    duration: Option<u64>,
    end_dts: i64,
    size: u32,
}

impl Mp4Muxer {
    /// Validate `packet` against all muxer state without mutating any track or output.
    fn validate_packet(&self, packet: &Packet) -> Res<ValidatedPacket> {
        if !self.begun {
            return Err(SessionError::Protocol(ProtocolViolation::NoBegin));
        }
        let index = packet.track() as usize;
        let Some(track) = self.tracks.get(index) else {
            return err(Mp4Error::UnknownTrack(packet.track()));
        };
        if packet.config_epoch() != track.info.config_epoch() {
            return Err(SessionError::Unsupported(
                zencodec_media::session::UnsupportedMedia::ConfigChange,
            ));
        }
        let pts = packet
            .pts()
            .ok_or(SessionError::Protocol(ProtocolViolation::MissingTimestamp))?;
        if pts.base() != track.info.time_base()
            || packet
                .dts()
                .is_some_and(|dts| dts.base() != track.info.time_base())
        {
            return Err(SessionError::Protocol(ProtocolViolation::ClockMismatch));
        }
        if packet.discard().is_some() || !packet.additions().is_empty() {
            return Err(SessionError::Unsupported(
                zencodec_media::session::UnsupportedMedia::Container,
            ));
        }
        let dts = packet.dts().map_or(pts.ticks(), |d| d.ticks());
        if track.last_dts.is_some_and(|last| dts <= last) {
            return err(Mp4Error::DecodeOrder);
        }
        if dts < 0 {
            return Err(SessionError::Unsupported(
                zencodec_media::session::UnsupportedMedia::Container,
            ));
        }
        let previous_end = track
            .samples
            .last()
            .and_then(|s| s.duration.and_then(|d| s.dts.checked_add(d as i64)))
            .or_else(|| {
                track
                    .samples
                    .is_empty()
                    .then_some(track.written_dts)
                    .flatten()
            });
        if previous_end.is_some_and(|end| end != dts) {
            return Err(SessionError::Unsupported(
                zencodec_media::session::UnsupportedMedia::Container,
            ));
        }
        let cts = pts
            .ticks()
            .checked_sub(dts)
            .and_then(|offset| i32::try_from(offset).ok())
            .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
        let duration = packet.duration_ticks();
        if self.exact_timing && duration.is_none() {
            return err(Mp4Error::MissingSampleDuration);
        }
        if duration.is_some_and(|d| u32::try_from(d).is_err()) {
            return err(Mp4Error::Overflow);
        }
        let end_dts = dts
            .checked_add(duration.unwrap_or(0) as i64)
            .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
        if let Some(previous) = track.samples.last()
            && previous.duration.is_none()
            && dts
                .checked_sub(previous.dts)
                .and_then(|d| u32::try_from(d).ok())
                .is_none()
        {
            return err(Mp4Error::Overflow);
        }
        if packet.bytes().is_empty() {
            return Err(SessionError::Protocol(ProtocolViolation::EmptyPacket));
        }
        let size = u32::try_from(packet.bytes().len())
            .map_err(|_| SessionError::Codec(Mp4Error::Overflow))?;
        Ok(ValidatedPacket {
            index,
            dts,
            cts,
            duration,
            end_dts,
            size,
        })
    }

    /// Close the open sample's duration on `validated.index` using an already-validated
    /// upcoming packet's DTS, without consuming the packet, then flush ready samples.
    fn close_and_flush_before(&mut self, validated: ValidatedPacket) -> Res<bool> {
        let t = &mut self.tracks[validated.index];
        Self::close_previous(t, validated.dts)?;
        let before = self.out.pending().len();
        self.flush_fragment(false)?;
        Ok(self.out.pending().len() > before)
    }

    /// Write one fragment of every sample whose duration is known (all of
    /// them when `last`).
    fn flush_fragment(&mut self, last: bool) -> Res<()> {
        self.flush_fragment_with_defer(last, false)
    }

    fn flush_fragment_with_defer(&mut self, last: bool, defer_missing_header: bool) -> Res<()> {
        let mut trafs = Vec::new();
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        let mut taken: Vec<(usize, usize)> = Vec::new();
        for (i, t) in self.tracks.iter_mut().enumerate() {
            let ready = if last {
                if let Some(s) = t.samples.last_mut()
                    && s.duration.is_none()
                {
                    // The last sample of the stream: no successor; keep the
                    // previous step if there was one.
                    s.duration = Some(0);
                }
                t.samples.len()
            } else {
                t.samples
                    .iter()
                    .take_while(|s| s.duration.is_some())
                    .count()
            };
            if ready > 0 {
                taken.push((i, ready));
            }
        }
        if taken.is_empty() {
            return Ok(());
        }
        self.write_header()?;
        if !self.header_written {
            if !last && defer_missing_header {
                return Ok(());
            }
            return err(Mp4Error::Missing("av1C"));
        }
        let next_sequence = self
            .sequence
            .checked_add(1)
            .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
        // Build twice: the data offsets depend on the moof's own size.
        let mut moof_len = 0usize;
        for pass in 0..2 {
            trafs.clear();
            payloads.clear();
            let mut data_pos = moof_len
                .checked_add(8)
                .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
            for &(i, n) in &taken {
                let t = &self.tracks[i];
                let samples = &t.samples[..n];
                let any_cts = samples.iter().any(|s| s.cts != 0);
                let negative = samples.iter().any(|s| s.cts < 0);
                let mut flags = 0x1 | 0x100 | 0x200 | 0x400;
                if any_cts {
                    flags |= 0x800;
                }
                let count =
                    u32::try_from(n).map_err(|_| SessionError::Codec(Mp4Error::Overflow))?;
                let data_offset = checked_trun_data_offset(data_pos)?;
                let mut trun = count.to_be_bytes().to_vec();
                trun.extend_from_slice(&data_offset.to_be_bytes());
                for s in samples {
                    let dur = u32::try_from(s.duration.unwrap_or(0))
                        .map_err(|_| SessionError::Codec(Mp4Error::Overflow))?;
                    trun.extend_from_slice(&dur.to_be_bytes());
                    trun.extend_from_slice(&s.size.to_be_bytes());
                    let sflags: u32 = if s.sync { 0x0200_0000 } else { 0x0101_0000 };
                    trun.extend_from_slice(&sflags.to_be_bytes());
                    if any_cts {
                        let cts = i32::try_from(s.cts)
                            .map_err(|_| SessionError::Codec(Mp4Error::Overflow))?;
                        trun.extend_from_slice(&cts.to_be_bytes());
                    }
                }
                let base = t.written_dts.unwrap_or(samples[0].dts);
                let base = u64::try_from(samples[0].dts.max(base)).unwrap_or(0);
                let track_id = u32::try_from(i)
                    .ok()
                    .and_then(|v| v.checked_add(1))
                    .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
                let traf = [
                    full(b"tfhd", 0, 0x02_0000, &track_id.to_be_bytes()),
                    full(b"tfdt", 1, 0, &base.to_be_bytes()),
                    full(b"trun", u8::from(negative), flags, &trun),
                ]
                .concat();
                trafs.push(bx(b"traf", &traf));
                for d in &t.data[..n] {
                    data_pos = data_pos
                        .checked_add(d.len())
                        .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
                    if pass == 1 {
                        payloads.push(d.clone());
                    }
                }
            }
            let moof = bx(
                b"moof",
                &[
                    full(b"mfhd", 0, 0, &next_sequence.to_be_bytes()),
                    trafs.concat(),
                ]
                .concat(),
            );
            if pass == 0 {
                moof_len = moof.len();
            } else {
                let data = payloads
                    .iter()
                    .try_fold(0usize, |acc, p| acc.checked_add(p.len()))
                    .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
                let mdat_size = data
                    .checked_add(8)
                    .and_then(|len| u32::try_from(len).ok())
                    .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
                let mut ends = Vec::with_capacity(taken.len());
                for &(i, n) in &taken {
                    let s = &self.tracks[i].samples[n - 1];
                    let end = s
                        .dts
                        .checked_add(
                            i64::try_from(s.duration.unwrap_or(0))
                                .map_err(|_| SessionError::Codec(Mp4Error::Overflow))?,
                        )
                        .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
                    ends.push(end);
                }
                self.sequence = next_sequence;
                self.out.push(&moof);
                self.out.push(&mdat_size.to_be_bytes());
                self.out.push(b"mdat");
                for p in &payloads {
                    self.out.push(p);
                }
                for (&(i, n), end) in taken.iter().zip(ends) {
                    let t = &mut self.tracks[i];
                    t.written_dts = Some(end);
                    t.samples.drain(..n);
                    t.data.drain(..n);
                }
            }
        }
        self.fragment_bytes = self
            .tracks
            .iter()
            .flat_map(|t| t.data.iter())
            .map(Vec::len)
            .sum();
        Ok(())
    }
}

const IDENTITY: [u8; 36] = [
    0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0, 0, 0,
];

fn mvhd(timescale: u32, duration: u64, next_track: u32) -> Vec<u8> {
    let mut b = vec![0u8; 16];
    b.extend_from_slice(&timescale.to_be_bytes());
    b.extend_from_slice(&duration.to_be_bytes());
    b.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    b.extend_from_slice(&[1, 0]);
    b.extend_from_slice(&[0; 10]);
    b.extend_from_slice(&IDENTITY);
    b.extend_from_slice(&[0; 24]);
    b.extend_from_slice(&next_track.to_be_bytes());
    full(b"mvhd", 1, 0, &b)
}

fn empty_tables() -> Vec<u8> {
    [
        full(b"stts", 0, 0, &[0; 4]),
        full(b"stsc", 0, 0, &[0; 4]),
        full(b"stsz", 0, 0, &[0; 8]),
        full(b"stco", 0, 0, &[0; 4]),
    ]
    .concat()
}

/// `stts`, `ctts`, `stss`, `stsc`, `stsz`, `stco`/`co64` for a progressive
/// track. A chunk is a run of the track's samples adjacent in the file.
fn sample_tables(t: &MuxTrack) -> Vec<u8> {
    let s = &t.samples;
    let mut out = Vec::new();
    // stts
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for x in s {
        let d = x.duration.unwrap_or(0) as u32;
        match runs.last_mut() {
            Some((n, dd)) if *dd == d => *n += 1,
            _ => runs.push((1, d)),
        }
    }
    let mut b = (runs.len() as u32).to_be_bytes().to_vec();
    for (n, d) in &runs {
        b.extend_from_slice(&n.to_be_bytes());
        b.extend_from_slice(&d.to_be_bytes());
    }
    out.extend_from_slice(&full(b"stts", 0, 0, &b));
    // ctts
    if s.iter().any(|x| x.cts != 0) {
        let negative = s.iter().any(|x| x.cts < 0);
        let mut runs: Vec<(u32, i64)> = Vec::new();
        for x in s {
            match runs.last_mut() {
                Some((n, c)) if *c == x.cts => *n += 1,
                _ => runs.push((1, x.cts)),
            }
        }
        let mut b = (runs.len() as u32).to_be_bytes().to_vec();
        for (n, c) in &runs {
            b.extend_from_slice(&n.to_be_bytes());
            b.extend_from_slice(&(*c as i32).to_be_bytes());
        }
        out.extend_from_slice(&full(b"ctts", u8::from(negative), 0, &b));
    }
    // stss
    if s.iter().any(|x| !x.sync) {
        let keys: Vec<u32> = s
            .iter()
            .enumerate()
            .filter(|(_, x)| x.sync)
            .map(|(i, _)| i as u32 + 1)
            .collect();
        let mut b = (keys.len() as u32).to_be_bytes().to_vec();
        for k in keys {
            b.extend_from_slice(&k.to_be_bytes());
        }
        out.extend_from_slice(&full(b"stss", 0, 0, &b));
    }
    // Chunks: runs of samples adjacent in the file.
    let mut chunks: Vec<(u64, u32, u64)> = Vec::new();
    for x in s {
        match chunks.last_mut() {
            Some((_, n, end)) if *end == x.offset => {
                *n += 1;
                *end += u64::from(x.size);
            }
            _ => chunks.push((x.offset, 1, x.offset + u64::from(x.size))),
        }
    }
    let mut stsc: Vec<(u32, u32)> = Vec::new();
    for (i, (_, n, _)) in chunks.iter().enumerate() {
        if stsc.last().is_none_or(|&(_, m)| m != *n) {
            stsc.push((i as u32 + 1, *n));
        }
    }
    let mut b = (stsc.len() as u32).to_be_bytes().to_vec();
    for (first, n) in &stsc {
        b.extend_from_slice(&first.to_be_bytes());
        b.extend_from_slice(&n.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
    }
    out.extend_from_slice(&full(b"stsc", 0, 0, &b));
    // stsz
    let fixed = s
        .first()
        .map(|x| x.size)
        .filter(|&z| s.iter().all(|x| x.size == z));
    let mut b = fixed.unwrap_or(0).to_be_bytes().to_vec();
    b.extend_from_slice(&(s.len() as u32).to_be_bytes());
    if fixed.is_none() {
        for x in s {
            b.extend_from_slice(&x.size.to_be_bytes());
        }
    }
    out.extend_from_slice(&full(b"stsz", 0, 0, &b));
    // stco / co64
    let wide = chunks.iter().any(|(o, _, _)| *o > u64::from(u32::MAX));
    let mut b = (chunks.len() as u32).to_be_bytes().to_vec();
    for (o, _, _) in &chunks {
        if wide {
            b.extend_from_slice(&o.to_be_bytes());
        } else {
            b.extend_from_slice(&(*o as u32).to_be_bytes());
        }
    }
    out.extend_from_slice(&full(if wide { b"co64" } else { b"stco" }, 0, 0, &b));
    out
}

/// A configuration box: its type and body.
type ConfigBox<'a> = ([u8; 4], Cow<'a, [u8]>);

/// The sample entry for a track, and its handler.
fn sample_entry(t: &TrackInfo, derived: Option<&[u8]>) -> Result<([u8; 4], Vec<u8>), Mp4Error> {
    let private = t
        .codec_private()
        .map(|p| p.as_ref())
        .filter(|p| !p.is_empty())
        .or(derived);
    match t.kind() {
        TrackKind::Video => {
            let v = t.video_info().ok_or(Mp4Error::Missing("video info"))?;
            // tkhd stores each display dimension as unsigned 16.16 fixed point.
            if v.display
                .is_some_and(|(w, h)| w > u32::from(u16::MAX) || h > u32::from(u16::MAX))
            {
                return Err(Mp4Error::DimensionsTooLarge);
            }
            let (fourcc, config): ([u8; 4], Option<ConfigBox<'_>>) = match t.codec() {
                CodecId::Av1 => (
                    *b"av01",
                    Some((
                        *b"av1C",
                        Cow::Borrowed(private.ok_or(Mp4Error::Missing("av1C"))?),
                    )),
                ),
                CodecId::Vp8 => {
                    let vpcc = crate::vp::canonical_vpcc(CodecId::Vp8, private, v.color, None)?
                        .ok_or(Mp4Error::Missing("vpcC"))?;
                    (*b"vp08", Some((*b"vpcC", Cow::Owned(vpcc))))
                }
                CodecId::Vp9 => {
                    let vpcc = if let Some(d) = derived {
                        d.to_vec()
                    } else {
                        crate::vp::canonical_vpcc(CodecId::Vp9, private, v.color, None)?
                            .ok_or(Mp4Error::Missing("vpcC"))?
                    };
                    (*b"vp09", Some((*b"vpcC", Cow::Owned(vpcc))))
                }
                CodecId::H264 => (
                    *b"avc1",
                    Some((
                        *b"avcC",
                        Cow::Borrowed(private.ok_or(Mp4Error::Missing("avcC"))?),
                    )),
                ),
                CodecId::Hevc => (
                    *b"hvc1",
                    Some((
                        *b"hvcC",
                        Cow::Borrowed(private.ok_or(Mp4Error::Missing("hvcC"))?),
                    )),
                ),
                CodecId::Other(tag) => (fourcc_of(tag.as_str())?, None),
                _ => return Err(Mp4Error::UnsupportedCodec),
            };
            // MPEG-4 Part 2 keeps its decoder configuration in an esds.
            let mp4v_esds = (fourcc == *b"mp4v")
                .then(|| private.map(|dsi| esds(0x20, 0x11, dsi)))
                .flatten();
            let w = u16::try_from(v.coded_width).map_err(|_| Mp4Error::DimensionsTooLarge)?;
            let h = u16::try_from(v.coded_height).map_err(|_| Mp4Error::DimensionsTooLarge)?;
            let mut b = vec![0u8; 6];
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&[0; 16]);
            b.extend_from_slice(&w.to_be_bytes());
            b.extend_from_slice(&h.to_be_bytes());
            b.extend_from_slice(&0x0048_0000u32.to_be_bytes());
            b.extend_from_slice(&0x0048_0000u32.to_be_bytes());
            b.extend_from_slice(&[0; 4]);
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&[0; 32]);
            b.extend_from_slice(&[0x00, 0x18, 0xFF, 0xFF]);
            if let Some((kind, body)) = config {
                b.extend_from_slice(&bx(&kind, &body));
            }
            if let Some(e) = mp4v_esds {
                b.extend_from_slice(&e);
            }
            if let Some(c) = v.color {
                let mut colr = b"nclx".to_vec();
                colr.extend_from_slice(&u16::from(c.color_primaries).to_be_bytes());
                colr.extend_from_slice(&u16::from(c.transfer_characteristics).to_be_bytes());
                colr.extend_from_slice(&u16::from(c.matrix_coefficients).to_be_bytes());
                colr.push(if c.full_range { 0x80 } else { 0 });
                b.extend_from_slice(&bx(b"colr", &colr));
            }
            if let Some((dw, dh)) = v.display
                && dh == v.coded_height
                && dw != v.coded_width
            {
                let mut pasp = dw.to_be_bytes().to_vec();
                pasp.extend_from_slice(&v.coded_width.to_be_bytes());
                b.extend_from_slice(&bx(b"pasp", &pasp));
            }
            Ok((*b"vide", bx(&fourcc, &b)))
        }
        TrackKind::Audio => {
            let a = t.audio_info().ok_or(Mp4Error::Missing("audio info"))?;
            let (fourcc, config) = match t.codec() {
                CodecId::Opus => (
                    *b"Opus",
                    bx(
                        b"dOps",
                        &dops(private.ok_or(Mp4Error::Missing("OpusHead"))?)?,
                    ),
                ),
                CodecId::Aac => (
                    *b"mp4a",
                    esds(
                        0x40,
                        0x15,
                        private.ok_or(Mp4Error::Missing("AudioSpecificConfig"))?,
                    ),
                ),
                CodecId::Flac => {
                    let p = private.ok_or(Mp4Error::Missing("FLAC header"))?;
                    let blocks = p.strip_prefix(b"fLaC").ok_or(Mp4Error::BadCodecPrivate)?;
                    (*b"fLaC", full(b"dfLa", 0, 0, blocks))
                }
                _ => return Err(Mp4Error::UnsupportedCodec),
            };
            let mut b = vec![0u8; 6];
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&[0; 8]);
            b.extend_from_slice(&a.channels.count.to_be_bytes());
            b.extend_from_slice(&16u16.to_be_bytes());
            b.extend_from_slice(&[0; 4]);
            let rate = if a.sample_rate < 65_536 {
                a.sample_rate << 16
            } else {
                0
            };
            b.extend_from_slice(&rate.to_be_bytes());
            b.extend_from_slice(&config);
            Ok((*b"soun", bx(&fourcc, &b)))
        }
        _ => Err(Mp4Error::UnsupportedCodec),
    }
}

fn fourcc_of(tag: &str) -> Result<[u8; 4], Mp4Error> {
    let b = tag.as_bytes();
    if b.len() != 4 {
        return Err(Mp4Error::UnsupportedCodec);
    }
    Ok([b[0], b[1], b[2], b[3]])
}

/// `OpusHead` (RFC 7845, little-endian) as a `dOps` body (big-endian).
fn dops(head: &[u8]) -> Result<Vec<u8>, Mp4Error> {
    if head.len() < 19 || &head[..8] != b"OpusHead" {
        return Err(Mp4Error::BadCodecPrivate);
    }
    let channels = head[9];
    let mut b = vec![0, channels];
    b.extend_from_slice(&u16::from_le_bytes([head[10], head[11]]).to_be_bytes());
    b.extend_from_slice(
        &u32::from_le_bytes([head[12], head[13], head[14], head[15]]).to_be_bytes(),
    );
    b.extend_from_slice(&u16::from_le_bytes([head[16], head[17]]).to_be_bytes());
    let family = head[18];
    b.push(family);
    if family != 0 {
        let table = head
            .get(19..21 + usize::from(channels))
            .ok_or(Mp4Error::BadCodecPrivate)?;
        b.extend_from_slice(table);
    }
    Ok(b)
}

/// Decoder-specific info wrapped in an `esds`: object type `oti` (0x40
/// AAC, 0x20 MPEG-4 Visual), stream type byte `stream` (0x15 audio, 0x11
/// visual).
fn esds(oti: u8, stream: u8, asc: &[u8]) -> Vec<u8> {
    fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
        let n = body.len() as u32;
        let mut v = vec![tag];
        v.extend_from_slice(&[
            0x80 | ((n >> 21) & 0x7F) as u8,
            0x80 | ((n >> 14) & 0x7F) as u8,
            0x80 | ((n >> 7) & 0x7F) as u8,
            (n & 0x7F) as u8,
        ]);
        v.extend_from_slice(body);
        v
    }
    let mut dcd = vec![oti, stream, 0, 0, 0];
    dcd.extend_from_slice(&[0; 8]);
    dcd.extend_from_slice(&descriptor(0x05, asc));
    let mut es = vec![0, 0, 0];
    es.extend_from_slice(&descriptor(0x04, &dcd));
    es.extend_from_slice(&descriptor(0x06, &[0x02]));
    full(b"esds", 0, 0, &descriptor(0x03, &es))
}

impl Muxer for Mp4Muxer {
    type Error = Mp4Error;

    fn begin(&mut self, tracks: &[TrackInfo], hint: MuxHint) -> Res<MuxTiming> {
        if self.begun {
            return Err(SessionError::Protocol(ProtocolViolation::BeginTwice));
        }
        let layout = self.want.unwrap_or(if hint.forward_only {
            Layout::Fragmented
        } else {
            Layout::Progressive
        });
        let mut prepared_tracks = Vec::with_capacity(tracks.len());
        let mut edit_movie_ts: Option<u32> = None;
        for t in tracks {
            let tb = t.time_base();
            if tb.numerator() != 1 {
                return err(Mp4Error::UnsupportedTimeBase);
            }
            let edits = &t.timing().edits;
            if !edits.is_empty() {
                for (edit_index, &seg) in edits.iter().enumerate() {
                    let dur = match seg {
                        EditSegment::Empty { duration } => duration,
                        EditSegment::Media {
                            start,
                            duration,
                            rate,
                        } => {
                            if start.base() != tb {
                                return Err(SessionError::Protocol(
                                    ProtocolViolation::ClockMismatch,
                                ));
                            }
                            if start.ticks() < 0 || edit_rate_to_fixed_16_16(rate).is_none() {
                                return Err(SessionError::Unsupported(UnsupportedMedia::Container));
                            }
                            duration
                        }
                        _ => return Err(SessionError::Unsupported(UnsupportedMedia::Container)),
                    };
                    if dur.numerator() == 0 {
                        // In a fragmented file, a final rate-one media edit with
                        // duration zero means "to the end of the media" (the W3C
                        // initialization form), not a finite zero-length edit. The
                        // complete timing contract has no open-ended segment, so
                        // refuse that ambiguity. Other zero durations are finite:
                        // empty zero-duration entries are meaningless, while media
                        // zero-duration entries can be written exactly.
                        let unsupported = match seg {
                            EditSegment::Empty { .. } => true,
                            EditSegment::Media { rate, .. } => {
                                layout == Layout::Fragmented
                                    && rate.is_unit()
                                    && edit_index + 1 == edits.len()
                            }
                            _ => true,
                        };
                        if unsupported {
                            return Err(SessionError::Unsupported(UnsupportedMedia::Container));
                        }
                    }
                    let next_ts = match edit_movie_ts {
                        None => dur.denominator(),
                        Some(cur) => lcm_u32(cur, dur.denominator())
                            .ok_or(SessionError::Unsupported(UnsupportedMedia::Container))?,
                    };
                    edit_movie_ts = Some(next_ts);
                }
            } else if t.edit_delay_ticks().is_some_and(|delay| delay < 0) {
                // Legacy scalar negative offset has no finite segment bounds.
                return Err(SessionError::Unsupported(UnsupportedMedia::Container));
            }
            // This writer records Opus delay only through OpusHead's pre-skip.
            // No generic priming or seek-preroll boxes are emitted.
            let delay_supported = t.codec_delay().is_none_or(|delay| {
                if *t.codec() != CodecId::Opus {
                    return false;
                }
                let Some(bytes) = t.codec_private().and_then(|p| p.get(10..12)) else {
                    return false;
                };
                let pre_skip = u16::from_le_bytes([bytes[0], bytes[1]]);
                u128::from(delay.numerator()) * 48_000
                    == u128::from(pre_skip) * u128::from(delay.denominator())
            });
            if !delay_supported || t.seek_preroll().is_some() {
                return Err(SessionError::Unsupported(UnsupportedMedia::Container));
            }
            // AV1 and VP9 tracks without a codec_private record derive av1C/vpcC
            // from their first keyframe packet (IVF carries none).
            let (handler, entry) = match sample_entry(t, None) {
                Ok((h, e)) => (h, Some(e)),
                Err(Mp4Error::Missing("av1C")) | Err(Mp4Error::Missing("vpcC")) => (*b"vide", None),
                Err(e) => return err(e),
            };
            prepared_tracks.push(MuxTrack {
                info: t.clone(),
                timescale: tb.denominator(),
                handler,
                entry,
                samples: Vec::new(),
                data: Vec::new(),
                last_dts: None,
                written_dts: None,
                end_dts: 0,
                last_step: None,
            });
        }
        let mut movie_timescale = self.movie_timescale;
        if let Some(req_ts) = edit_movie_ts {
            // Prefer a multiple of MOVIE_TIMESCALE when it fits in u32 without overflowing
            // edit tick counts, otherwise keep the exact required LCM across edit clocks.
            let preferred = lcm_u32(req_ts, MOVIE_TIMESCALE).unwrap_or(req_ts);
            let check_clock = |ts: u32| -> bool {
                let Ok(movie_clock) = TimeBase::hz(ts) else {
                    return false;
                };
                for t in &prepared_tracks {
                    let mut sum = 0u64;
                    for &seg in t.info.timing().edits.iter() {
                        let dur = match seg {
                            EditSegment::Empty { duration }
                            | EditSegment::Media { duration, .. } => duration,
                            _ => return false,
                        };
                        let Ok(ticks) = duration_to_ticks(dur, movie_clock) else {
                            return false;
                        };
                        let Some(next) = sum.checked_add(ticks) else {
                            return false;
                        };
                        sum = next;
                    }
                    // ISO BMFF reserves u64::MAX for an unknown duration extent.
                    if sum == u64::MAX {
                        return false;
                    }
                }
                true
            };
            movie_timescale = if check_clock(preferred) {
                preferred
            } else if check_clock(req_ts) {
                req_ts
            } else {
                return Err(SessionError::Unsupported(UnsupportedMedia::Container));
            };
        }
        let ftyp = Self::ftyp_for(layout, &prepared_tracks);
        let init_moov =
            if layout == Layout::Fragmented && prepared_tracks.iter().all(|t| t.entry.is_some()) {
                Some(Self::moov_for(movie_timescale, &prepared_tracks, false)?)
            } else {
                None
            };
        self.layout = layout;
        self.tracks = prepared_tracks;
        self.movie_timescale = movie_timescale;
        self.begun = true;
        self.out.push(&ftyp);
        Ok(match layout {
            Layout::Progressive => {
                self.mdat_at = self.out.total();
                // A 64-bit size, patched at finish.
                self.out
                    .push(&[0, 0, 0, 1, b'm', b'd', b'a', b't', 0, 0, 0, 0, 0, 0, 0, 0]);
                MuxTiming::streaming_with_patches()
            }
            Layout::Fragmented => {
                if let Some(moov) = init_moov {
                    self.out.push(&moov);
                    self.header_written = true;
                }
                MuxTiming::streaming()
            }
        })
    }

    fn begin_exact_timing(&mut self, tracks: &[TrackInfo], hint: MuxHint) -> Res<MuxTiming> {
        Mp4Muxer::begin_exact_timing(self, tracks, hint)
    }

    fn begin_exact_presentation(&mut self, tracks: &[TrackInfo], hint: MuxHint) -> Res<MuxTiming> {
        if self.begun {
            return Err(SessionError::Protocol(ProtocolViolation::BeginTwice));
        }
        for track in tracks {
            // A scalar edit offset is only compatibility evidence, not a complete
            // program. The exact-presentation contract must not silently project it
            // into a one-entry edit list; callers must supply the retained segments.
            if track.timing().edits.is_empty() && track.timing().legacy_edit_delay_ticks.is_some() {
                return Err(SessionError::Unsupported(
                    UnsupportedMedia::PresentationTimeline,
                ));
            }
        }
        Mp4Muxer::begin_exact_timing(self, tracks, hint)
    }

    fn write_packet(&mut self, mut packet: Packet, pulse: Option<&dyn zencodec::Pulse>) -> Res<()> {
        let pulse = pulse.unwrap_or(&zencodec::NoPulse);
        pulse.check()?;
        let ValidatedPacket {
            index,
            dts,
            cts,
            duration,
            end_dts,
            size,
        } = self.validate_packet(&packet)?;
        let track = &self.tracks[index];
        if track.entry.is_none() {
            let derived = match track.info.codec() {
                CodecId::Av1 => crate::av1::av1c_from_temporal_unit(packet.bytes()),
                CodecId::Vp9 => crate::vp::canonical_vpcc(
                    CodecId::Vp9,
                    track.info.codec_private().map(|v| &**v),
                    track.info.video_info().and_then(|v| v.color),
                    Some(packet.bytes()),
                )
                .ok()
                .flatten(),
                _ => None,
            };
            if let Some(record) = derived {
                let (_, e) =
                    sample_entry(&track.info, Some(&record)).map_err(SessionError::Codec)?;
                self.tracks[index].entry = Some(e);
            }
        }
        let track = &self.tracks[index];
        let video = track.info.kind() == TrackKind::Video;
        let sync = packet.random_access() == RandomAccess::Yes;
        let payload = packet
            .take()
            .ok_or(SessionError::Protocol(ProtocolViolation::EmptyPacket))?;
        if self.layout == Layout::Fragmented {
            let open_samples: usize = self.tracks.iter().map(|t| t.samples.len()).sum();
            let cur_active_tracks = self.tracks.iter().filter(|t| !t.samples.is_empty()).count();
            let next_active_tracks =
                cur_active_tracks + usize::from(self.tracks[index].samples.is_empty());
            let next_frag_est = fragment_serialized_upper_bound(
                next_active_tracks,
                open_samples.saturating_add(1),
                self.fragment_bytes.saturating_add(payload.len()),
            );
            let over_fragment_cap = self.fragment_bytes >= self.max_fragment_bytes
                || (self.fragment_bytes > 0 && next_frag_est > self.max_fragment_bytes as u128);
            if (video && sync) || over_fragment_cap {
                // Close the previous sample's duration first so flush can
                // immediately emit it before this packet starts a fresh fragment.
                // Defer missing `av1C` only when below the fragment cap (e.g.
                // first video sync packet arriving after short leading audio).
                let t = &mut self.tracks[index];
                Self::close_previous(t, dts)?;
                self.flush_fragment_with_defer(false, !over_fragment_cap)?;
                if over_fragment_cap && !self.header_written {
                    self.write_header()?;
                    if !self.header_written {
                        return err(Mp4Error::Missing("av1C"));
                    }
                }
            }
        }
        let next_fragment_bytes = if self.layout == Layout::Fragmented {
            Some(
                self.fragment_bytes
                    .checked_add(payload.len())
                    .ok_or(SessionError::Codec(Mp4Error::Overflow))?,
            )
        } else {
            None
        };
        let t = &mut self.tracks[index];
        Self::close_previous(t, dts)?;
        let offset = match self.layout {
            Layout::Progressive => self.out.total(),
            Layout::Fragmented => 0,
        };
        t.samples.push(MuxSample {
            offset,
            size,
            dts,
            cts: i64::from(cts),
            duration,
            sync,
        });
        t.last_dts = Some(dts);
        t.end_dts = t.end_dts.max(end_dts);
        match self.layout {
            Layout::Progressive => self.out.push(payload.as_bytes()),
            Layout::Fragmented => {
                self.fragment_bytes = next_fragment_bytes.expect("checked fragmented");
                t.data.push(payload.into_vec());
            }
        }
        Ok(())
    }

    fn release_ready_fragment(&mut self, pulse: Option<&dyn zencodec::Pulse>) -> Res<()> {
        if let Some(p) = pulse {
            p.check()?;
        }
        if !self.begun {
            return Err(SessionError::Protocol(ProtocolViolation::NoBegin));
        }
        if self.layout != Layout::Fragmented {
            return Err(SessionError::Unsupported(
                UnsupportedMedia::ReadyFragmentRelease,
            ));
        }
        self.flush_fragment_with_defer(false, true)
    }

    fn pending_output(&self) -> &[u8] {
        self.out.pending()
    }

    fn consume_output(&mut self, n: usize) {
        self.out.consume(n);
    }

    fn take_output(&mut self, into: &mut Vec<u8>) {
        self.out.take_into(into);
    }

    fn finish(mut self, pulse: Option<&dyn zencodec::Pulse>) -> Res<MuxFinish> {
        let pulse = pulse.unwrap_or(&zencodec::NoPulse);
        pulse.check()?;
        if !self.begun {
            return Err(SessionError::Protocol(ProtocolViolation::NoBegin));
        }
        let mut patches = Vec::new();
        match self.layout {
            Layout::Progressive => {
                for t in &mut self.tracks {
                    // stts starts at decode time zero; this layout has no
                    // tfdt to record another origin. Refuse at finish so
                    // earlier decode-order errors retain their own diagnosis.
                    if t.samples.first().is_some_and(|s| s.dts != 0) {
                        return Err(SessionError::Unsupported(
                            zencodec_media::session::UnsupportedMedia::Container,
                        ));
                    }
                    // The last sample: its own duration, else the step before.
                    let step = t.last_step;
                    if let Some(s) = t.samples.last_mut()
                        && s.duration.is_none()
                    {
                        s.duration = Some(step.unwrap_or(0));
                    }
                    if let Some(s) = t.samples.last() {
                        let end = s
                            .dts
                            .checked_add(s.duration.unwrap_or(0) as i64)
                            .ok_or(SessionError::Codec(Mp4Error::Overflow))?;
                        t.end_dts = t.end_dts.max(end);
                    }
                }
                let mdat_end = self.out.total();
                let size = mdat_end - self.mdat_at;
                patches.push(Patch {
                    offset: self.mdat_at + 8,
                    bytes: size.to_be_bytes().to_vec(),
                });
                let moov = self.moov(true)?;
                self.out.push(&moov);
            }
            Layout::Fragmented => {
                for t in &mut self.tracks {
                    let step = t.last_step;
                    if let Some(s) = t.samples.last_mut()
                        && s.duration.is_none()
                    {
                        s.duration = Some(step.unwrap_or(0));
                    }
                }
                self.flush_fragment(true)?;
                self.write_header()?;
                if !self.header_written {
                    return err(Mp4Error::Missing("av1C"));
                }
            }
        }
        let mut done = MuxFinish::default();
        done.tail = self.out.into_remaining();
        done.patches = patches;
        Ok(done)
    }
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn lcm_u32(a: u32, b: u32) -> Option<u32> {
    if a == 0 || b == 0 {
        return None;
    }
    let g = gcd_u64(u64::from(a), u64::from(b));
    let lcm = u128::from(a) / u128::from(g) * u128::from(b);
    u32::try_from(lcm).ok()
}

fn edit_rate_to_fixed_16_16(rate: EditRate) -> Option<u32> {
    let scaled = i128::from(rate.numerator) * 65_536;
    let den = i128::from(rate.denominator.get());
    if scaled % den != 0 {
        return None;
    }
    let fixed = scaled / den;
    // ISO BMFF stores the playback rate as signed 16.16 fixed point.
    i32::try_from(fixed).ok().map(|v| v as u32)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BeginPreflight {
    Legacy,
    ExactTiming,
    ExactPresentation,
}

/// [`Mp4Muxer`] wrapped with explicit output-credit backpressure implementing
/// [`DynMuxer`] and [`BoundedMuxer`].
#[derive(Debug)]
pub struct BoundedMp4Muxer {
    inner: Mp4Muxer,
    offer: MuxOffer,
    max_pending: usize,
}

impl BoundedMp4Muxer {
    /// Wrap `inner` with an admitted [`MuxOffer`] and pending-byte cap.
    #[must_use]
    pub fn new(inner: Mp4Muxer, offer: MuxOffer, max_pending: usize) -> Self {
        let cap = max_pending.max(1);
        Self {
            inner: inner.with_max_fragment_bytes(cap),
            offer,
            max_pending: cap,
        }
    }

    fn preflight_begin(
        &self,
        tracks: &[TrackInfo],
        hint: MuxHint,
        mode: BeginPreflight,
    ) -> Result<(), SessionError<ErasedError>> {
        if self.inner.begun {
            return Err(SessionError::Protocol(ProtocolViolation::BeginTwice));
        }
        let mut dry = match self.inner.want {
            Some(Layout::Fragmented) => Mp4Muxer::fragmented(),
            _ => Mp4Muxer::new(),
        }
        .with_max_fragment_bytes(self.inner.max_fragment_bytes);
        match mode {
            BeginPreflight::Legacy => dry.begin(tracks, hint).map_err(erase_mp4_err)?,
            BeginPreflight::ExactTiming => dry
                .begin_exact_timing(tracks, hint)
                .map_err(erase_mp4_err)?,
            BeginPreflight::ExactPresentation => dry
                .begin_exact_presentation(tracks, hint)
                .map_err(erase_mp4_err)?,
        };
        if dry.pending_output().len() > self.max_pending {
            return Err(SessionError::Unsupported(UnsupportedMedia::Container));
        }
        Ok(())
    }

    /// Upper bound for the output `release_ready_fragment` can publish now:
    /// per-track sample prefixes whose durations are already known, plus the
    /// initialization segment when this would be the flush that first writes
    /// it. Returns zero for the method's no-op case rather than charging fixed
    /// fragment or initialization headers.
    fn ready_fragment_upper_bound(&self) -> Result<u128, SessionError<ErasedError>> {
        if !self.inner.header_written
            && !self.inner.tracks.iter().all(|track| track.entry.is_some())
        {
            return Ok(0);
        }
        let mut active_tracks = 0usize;
        let mut sample_count = 0usize;
        let mut payload_bytes = 0u128;
        for track in &self.inner.tracks {
            let ready = track
                .samples
                .iter()
                .take_while(|sample| sample.duration.is_some())
                .count();
            if ready != 0 {
                active_tracks += 1;
                sample_count += ready;
                payload_bytes += track.data[..ready]
                    .iter()
                    .map(|p| p.len() as u128)
                    .sum::<u128>();
            }
        }
        if active_tracks == 0 {
            return Ok(0);
        }
        let init_len = if !self.inner.header_written
            && self.inner.tracks.iter().all(|track| track.entry.is_some())
        {
            self.inner.moov(false).map_err(erase_mp4_err)?.len() as u128
        } else {
            0
        };
        Ok(init_len
            + 32u128
            + (active_tracks as u128) * 64
            + (sample_count as u128) * 16
            + payload_bytes)
    }
}

fn erase_mp4_err(e: SessionError<Mp4Error>) -> SessionError<ErasedError> {
    e.map_codec(|c| ErasedError::new(Box::new(c)))
}

impl DynMuxer for BoundedMp4Muxer {
    fn begin_exact_presentation(
        &mut self,
        tracks: &[TrackInfo],
        hint: MuxHint,
    ) -> Result<MuxTiming, SessionError<ErasedError>> {
        self.preflight_begin(tracks, hint, BeginPreflight::ExactPresentation)?;
        self.inner
            .begin_exact_presentation(tracks, hint)
            .map_err(erase_mp4_err)
    }

    fn begin_exact_timing(
        &mut self,
        tracks: &[TrackInfo],
        hint: MuxHint,
    ) -> Result<MuxTiming, SessionError<ErasedError>> {
        self.preflight_begin(tracks, hint, BeginPreflight::ExactTiming)?;
        self.inner
            .begin_exact_timing(tracks, hint)
            .map_err(erase_mp4_err)
    }

    fn begin(
        &mut self,
        tracks: &[TrackInfo],
        hint: MuxHint,
    ) -> Result<MuxTiming, SessionError<ErasedError>> {
        self.preflight_begin(tracks, hint, BeginPreflight::Legacy)?;
        self.inner.begin(tracks, hint).map_err(erase_mp4_err)
    }

    fn write_packet(
        &mut self,
        packet: Packet,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<ErasedError>> {
        let mut slot = Some(packet);
        match self.try_write_packet(&mut slot, pulse)? {
            PacketWrite::Accepted => Ok(()),
            _ => Err(SessionError::Unsupported(UnsupportedMedia::Container)),
        }
    }

    fn release_ready_fragment(
        &mut self,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<ErasedError>> {
        if let Some(p) = pulse {
            p.check()?;
        }
        if !self.inner.begun {
            return Err(SessionError::Protocol(ProtocolViolation::NoBegin));
        }
        if self.inner.layout != Layout::Fragmented {
            return Err(SessionError::Unsupported(
                UnsupportedMedia::ReadyFragmentRelease,
            ));
        }
        let additional = self.ready_fragment_upper_bound()?;
        if additional != 0
            && (self.inner.pending_output().len() as u128) + additional > self.max_pending as u128
        {
            // Do not mutate or partially publish past the admitted credit. The
            // write-side admission invariant normally prevents this state; this
            // is the honest guard for estimates, direct begin calls and future
            // fragment-format changes.
            return Err(SessionError::Unsupported(UnsupportedMedia::Container));
        }
        self.inner
            .release_ready_fragment(pulse)
            .map_err(erase_mp4_err)
    }

    fn pending_output(&self) -> &[u8] {
        self.inner.pending_output()
    }

    fn consume_output(&mut self, n: usize) {
        self.inner.consume_output(n);
    }

    fn take_output(&mut self, into: &mut Vec<u8>) {
        self.inner.take_output(into);
    }

    fn finish(
        self: Box<Self>,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<MuxFinish, SessionError<ErasedError>> {
        self.inner.finish(pulse).map_err(erase_mp4_err)
    }

    fn as_bounded(&self) -> Option<&dyn BoundedMuxer> {
        Some(self)
    }

    fn as_bounded_mut(&mut self) -> Option<&mut dyn BoundedMuxer> {
        Some(self)
    }
}

impl BoundedMuxer for BoundedMp4Muxer {
    fn admitted_offer(&self) -> &MuxOffer {
        &self.offer
    }

    fn try_write_packet(
        &mut self,
        packet: &mut Option<Packet>,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<PacketWrite, SessionError<ErasedError>> {
        if let Some(p) = pulse {
            p.check()?;
        }
        let Some(pkt_ref) = packet.as_ref() else {
            return Err(SessionError::Protocol(ProtocolViolation::EmptyPacket));
        };
        let validated = self.inner.validate_packet(pkt_ref).map_err(erase_mp4_err)?;
        let pending = self.inner.pending_output().len();
        let pkt_len = pkt_ref.bytes().len();
        match self.inner.layout {
            Layout::Progressive => {
                if (pending as u128) + (pkt_len as u128) > self.max_pending as u128 {
                    if pending > 0 {
                        return Ok(PacketWrite::DrainOutput);
                    }
                    return Err(SessionError::Unsupported(UnsupportedMedia::Container));
                }
            }
            Layout::Fragmented => {
                // Reject packets that cannot fit in a single fragment even before inspecting
                // deferred codec-configuration headers (zero allocation on oversized inputs).
                let single_pkt_frag = fragment_serialized_upper_bound(1, 1, pkt_len);
                if single_pkt_frag > self.max_pending as u128 {
                    return Err(SessionError::Unsupported(UnsupportedMedia::Container));
                }
                let frag_samples: usize = self.inner.tracks.iter().map(|t| t.samples.len()).sum();
                let cur_active_tracks = self
                    .inner
                    .tracks
                    .iter()
                    .filter(|t| !t.samples.is_empty())
                    .count();
                let next_active_tracks = cur_active_tracks
                    + usize::from(self.inner.tracks[validated.index].samples.is_empty());
                let derived_entry_len = if self.inner.tracks[validated.index].entry.is_none() {
                    let track = &self.inner.tracks[validated.index];
                    match track.info.codec() {
                        CodecId::Av1 => {
                            crate::av1::av1c_len_from_temporal_unit(pkt_ref.bytes()).unwrap_or(0)
                        }
                        // Canonical v1 `vpcC` is always 12 bytes (zero-alloc upper bound).
                        CodecId::Vp9 => 12,
                        _ => 0,
                    }
                } else {
                    0
                };
                let init_overhead = if self.inner.header_written {
                    0u128
                } else {
                    self.inner
                        .tracks
                        .iter()
                        .enumerate()
                        .map(|(idx, t)| {
                            let priv_or_entry = t.entry.as_ref().map_or_else(
                                || {
                                    let declared = t.info.codec_private().map_or(0, |p| p.len());
                                    if idx == validated.index {
                                        declared.max(derived_entry_len)
                                    } else {
                                        declared
                                    }
                                },
                                Vec::len,
                            );
                            (priv_or_entry as u128)
                                + (t.info.timing().edits.len() as u128) * 24
                                + 1024
                        })
                        .fold(256u128, |acc, v| acc + v)
                };
                let frag_flush = if frag_samples > 0 {
                    fragment_serialized_upper_bound(
                        cur_active_tracks,
                        frag_samples,
                        self.inner.fragment_bytes,
                    )
                } else {
                    0
                };
                let next_frag_single = fragment_serialized_upper_bound(
                    next_active_tracks,
                    frag_samples + 1,
                    self.inner.fragment_bytes,
                ) + (pkt_len as u128);
                if single_pkt_frag + init_overhead > self.max_pending as u128 {
                    return Err(SessionError::Unsupported(UnsupportedMedia::Container));
                }
                // Check if flushing the current fragment + init would exceed max_pending.
                if (pending as u128) + init_overhead + frag_flush > self.max_pending as u128 {
                    if pending > 0 {
                        return Ok(PacketWrite::DrainOutput);
                    }
                    return Err(SessionError::Unsupported(UnsupportedMedia::Container));
                }
                // If `write_packet` will split into a flushed prefix fragment + a new open
                // fragment (e.g. on a video sync keyframe), account for the extra `moof+mdat`
                // and duplicated `traf` headers across the split as well.
                let track_is_video =
                    self.inner.tracks[validated.index].info.kind() == TrackKind::Video;
                let sync = pkt_ref.random_access() == RandomAccess::Yes;
                let will_split = frag_samples > 0
                    && ((track_is_video && sync)
                        || self.inner.fragment_bytes >= self.inner.max_fragment_bytes
                        || next_frag_single > self.inner.max_fragment_bytes as u128);
                let next_frag_total = if will_split {
                    // Two fragments: 2*(moof+mfhd+mdat = 32), up to cur_active_tracks trafs in
                    // fragment A + next_active_tracks trafs in fragment B, all samples + payloads.
                    64u128
                        + ((cur_active_tracks + next_active_tracks) as u128) * 64
                        + ((frag_samples + 1) as u128) * 16
                        + (self.inner.fragment_bytes as u128)
                        + (pkt_len as u128)
                } else {
                    next_frag_single
                };
                // Maintain the unconditional finish invariant: after returning `Accepted`,
                // `pending + init_overhead + open_fragments <= max_pending` so an immediate
                // `finish()` without an extra drain never exceeds `max_pending`.
                let worst_after_accept = (pending as u128) + init_overhead + next_frag_total;
                if worst_after_accept > self.max_pending as u128 {
                    if pending > 0 {
                        return Ok(PacketWrite::DrainOutput);
                    }
                    if frag_samples > 0 {
                        // First try flushing samples whose duration is already known.
                        self.inner.flush_fragment(false).map_err(erase_mp4_err)?;
                        if !self.inner.pending_output().is_empty() {
                            return Ok(PacketWrite::DrainOutput);
                        }
                        // Next close this track's open sample using the validated packet's DTS
                        // (leaving `packet` untouched!) and flush it so the caller drains
                        // before this packet starts a fresh fragment.
                        if self
                            .inner
                            .close_and_flush_before(validated)
                            .map_err(erase_mp4_err)?
                        {
                            return Ok(PacketWrite::DrainOutput);
                        }
                        return Err(SessionError::Unsupported(UnsupportedMedia::Container));
                    }
                    return Err(SessionError::Unsupported(UnsupportedMedia::Container));
                }
            }
        }
        let pkt = packet.take().expect("checked Some above");
        self.inner.write_packet(pkt, pulse).map_err(erase_mp4_err)?;
        Ok(PacketWrite::Accepted)
    }
}

/// Shareable [`MuxFactory`] for MP4 / ISOBMFF containers backed by [`Mp4Muxer`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Mp4MuxFactory {
    force_fragmented: bool,
}

impl Mp4MuxFactory {
    /// Progressive for seekable destinations, fragmented for forward-only ones.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            force_fragmented: false,
        }
    }

    /// Always produce fragmented CMAF-style MP4 output (no finish patches).
    #[must_use]
    pub const fn fragmented() -> Self {
        Self {
            force_fragmented: true,
        }
    }
}

impl MuxFactory for Mp4MuxFactory {
    fn quote(&self, need: &MuxNeeds, run: &JobResources) -> Result<MuxPlan, MediaError> {
        run.check_stop()?;
        if need.tracks.is_empty() {
            return Err(MediaError::Invalid("MP4 muxer requires at least one track"));
        }
        let mut dry = if self.force_fragmented {
            Mp4Muxer::fragmented()
        } else {
            Mp4Muxer::new()
        };
        let timing = match need.timing {
            TimingPolicy::Exact => dry.begin_exact_timing(&need.tracks, need.destination),
            _ => dry.begin(&need.tracks, need.destination),
        }
        .map_err(|e| match e {
            SessionError::Unsupported(u) => MediaError::Unsupported(u),
            SessionError::Codec(Mp4Error::UnsupportedCodec) => {
                MediaError::Unsupported(UnsupportedMedia::Codec)
            }
            SessionError::Codec(Mp4Error::UnsupportedTimeBase) => {
                MediaError::Unsupported(UnsupportedMedia::Container)
            }
            other => MediaError::from(other),
        })?;

        let init_len = dry.pending_output().len() as u64;
        let default_pending: u64 = 16 << 20;
        let max_pending = match run.limits().max_memory_bytes {
            Some(m) if m < init_len.max(1) => {
                return Err(MediaError::Invalid(
                    "JobResources max_memory_bytes is too small for MP4 header",
                ));
            }
            Some(m) => (m / 4).max(init_len).min(m).min(default_pending),
            None => default_pending,
        };
        let static_meta_overhead: u64 = need
            .tracks
            .iter()
            .map(|t| {
                let priv_len = t.codec_private().map_or(0, |p| p.len()) as u64;
                let edit_len = (t.timing().edits.len() as u64).saturating_mul(24);
                priv_len.saturating_add(edit_len).saturating_add(4096)
            })
            .fold(16 << 10, u64::saturating_add);
        let workspace = match (dry.layout, need.maximum_packets) {
            (Layout::Fragmented, _) => {
                NativeBound::UpperBound(max_pending.saturating_add(static_meta_overhead))
            }
            (Layout::Progressive, Some(n)) => {
                NativeBound::UpperBound(n.saturating_mul(64).saturating_add(static_meta_overhead))
            }
            (Layout::Progressive, None) => NativeBound::Unknown,
        };
        let finish_bytes = match (dry.layout, need.maximum_packets) {
            // BoundedMp4Muxer keeps every open fragment within `max_pending`.
            (Layout::Fragmented, _) => NativeBound::UpperBound(max_pending),
            (Layout::Progressive, Some(n)) => {
                NativeBound::UpperBound(n.saturating_mul(48).saturating_add(static_meta_overhead))
            }
            (Layout::Progressive, None) => NativeBound::Unknown,
        };
        let offer = MuxOffer::new(
            timing,
            NativeBound::UpperBound(max_pending),
            workspace,
            finish_bytes,
        );
        let mut plan = MuxPlan::new(
            ContainerId::Mp4,
            need.tracks.clone(),
            need.destination,
            need.timing,
            offer,
        );
        plan.supports_bounded_writes = true;
        Ok(plan)
    }

    fn open(
        &self,
        plan: &MuxPlan,
        run: &JobResources,
    ) -> Result<Box<dyn DynMuxer + Send>, MediaError> {
        run.check_stop()?;
        if plan.container != ContainerId::Mp4 {
            return Err(MediaError::Unsupported(UnsupportedMedia::Container));
        }
        let max_pending = match plan.offer.maximum_pending {
            NativeBound::Exact(n) | NativeBound::UpperBound(n) => {
                usize::try_from(n).unwrap_or(16 << 20)
            }
            _ => 16 << 20,
        };
        let inner = if self.force_fragmented || !plan.offer.timing.patches_at_finish() {
            Mp4Muxer::fragmented()
        } else {
            Mp4Muxer::new()
        };
        Ok(erase_bounded_muxer(BoundedMp4Muxer::new(
            inner,
            plan.offer,
            max_pending,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use zencodec::time::TimeBase;
    use zencodec_media::track::VideoTrackInfo;

    fn moov_at_end(timescale: u32, end: i64, tables: bool) -> Res<Vec<u8>> {
        let track = TrackInfo::video(
            0,
            CodecId::Av1,
            TimeBase::new(1, timescale).unwrap(),
            VideoTrackInfo::new(64, 48),
        )
        .with_codec_private(Arc::from([0x81, 0, 0x0c, 0]))
        .build()
        .unwrap();
        let mut muxer = Mp4Muxer::new();
        muxer.begin(&[track], MuxHint::default()).unwrap();
        muxer.tracks[0].end_dts = end;
        muxer.moov(tables)
    }

    #[test]
    fn movie_clock_refuses_overflow_instead_of_clamping() {
        let bytes = moov_at_end(500, i64::MAX, true).unwrap();
        let at = bytes.windows(4).position(|w| w == b"mvhd").unwrap();
        assert_eq!(bytes[at + 4], 1);
        assert_eq!(
            u64::from_be_bytes(bytes[at + 28..at + 36].try_into().unwrap()),
            u64::MAX - 1
        );
        assert!(matches!(
            moov_at_end(499, i64::MAX, true),
            Err(SessionError::Codec(Mp4Error::Overflow))
        ));
        assert!(moov_at_end(499, i64::MAX, false).is_ok());
    }

    #[test]
    fn movie_clock_does_not_write_the_unknown_duration_sentinel_for_a_finite_end() {
        let end = i64::try_from(u64::MAX / 5).unwrap();
        assert!(matches!(
            moov_at_end(200, end, true),
            Err(SessionError::Codec(Mp4Error::Overflow))
        ));
    }

    #[test]
    fn edit_program_duration_refuses_u64_max_sentinel() {
        use zencodec::time::FrameDuration;
        use zencodec_media::timeline::TrackTiming;

        let ms = TimeBase::MILLIS;
        let edits = vec![
            EditSegment::Empty {
                duration: FrameDuration::new(u64::MAX - 1, 1000).unwrap(),
            },
            EditSegment::Media {
                start: Timestamp::new(0, ms),
                duration: FrameDuration::new(1, 1000).unwrap(),
                rate: EditRate::UNIT,
            },
        ];
        let track = TrackInfo::video(0, CodecId::Av1, ms, VideoTrackInfo::new(64, 48))
            .with_codec_private(Arc::from([0x81, 0, 0x0c, 0]))
            .with_timing(TrackTiming::empty().with_edits(edits))
            .build()
            .unwrap();

        let mut muxer = Mp4Muxer::new();
        assert!(matches!(
            muxer.begin(core::slice::from_ref(&track), MuxHint::default()),
            Err(SessionError::Unsupported(UnsupportedMedia::Container))
        ));
        assert!(!muxer.begun);
        assert!(muxer.tracks.is_empty());
        assert!(muxer.pending_output().is_empty());

        let mux_track = MuxTrack {
            info: track,
            timescale: 1000,
            handler: *b"vide",
            entry: Some(vec![0]),
            samples: Vec::new(),
            data: Vec::new(),
            last_dts: None,
            written_dts: None,
            end_dts: 0,
            last_step: None,
        };
        assert!(matches!(
            Mp4Muxer::track_movie_duration_for(1000, &mux_track),
            Err(SessionError::Codec(Mp4Error::Overflow))
        ));
    }

    #[test]
    fn flush_fragment_refuses_trun_data_offset_and_cts_overflow() {
        assert_eq!(
            checked_trun_data_offset(i32::MAX as usize).unwrap(),
            i32::MAX
        );
        assert!(matches!(
            checked_trun_data_offset((i32::MAX as usize) + 1),
            Err(SessionError::Codec(Mp4Error::Overflow))
        ));

        for bad_cts in [i64::from(i32::MAX) + 1, i64::from(i32::MIN) - 1] {
            let track = TrackInfo::video(
                0,
                CodecId::Av1,
                TimeBase::MILLIS,
                VideoTrackInfo::new(64, 48),
            )
            .with_codec_private(Arc::from([0x81, 0, 0x0c, 0]))
            .build()
            .unwrap();
            let mut muxer = Mp4Muxer::fragmented();
            muxer.begin(&[track], MuxHint::forward_only()).unwrap();
            let pending_before = muxer.pending_output().len();
            let seq_before = muxer.sequence;
            muxer.tracks[0].samples.push(MuxSample {
                offset: 0,
                size: 3,
                dts: 0,
                cts: bad_cts,
                duration: Some(40),
                sync: true,
            });
            muxer.tracks[0].data.push(vec![1, 2, 3]);
            assert!(matches!(
                muxer.flush_fragment(false),
                Err(SessionError::Codec(Mp4Error::Overflow))
            ));
            assert_eq!(muxer.pending_output().len(), pending_before);
            assert_eq!(muxer.sequence, seq_before);
        }
    }

    #[test]
    fn begin_exact_timing_preserves_max_fragment_bytes() {
        let track = TrackInfo::video(
            0,
            CodecId::Av1,
            TimeBase::MILLIS,
            VideoTrackInfo::new(64, 48),
        )
        .with_codec_private(Arc::from([0x81, 0, 0x0c, 0]))
        .build()
        .unwrap();
        let mut muxer = Mp4Muxer::new().with_max_fragment_bytes(128);
        muxer
            .begin_exact_timing(&[track], MuxHint::default())
            .unwrap();
        assert_eq!(muxer.max_fragment_bytes, 128);
        assert_eq!(muxer.layout, Layout::Fragmented);
        assert!(muxer.exact_timing);
    }

    #[test]
    fn failed_begin_leaves_muxer_unmodified_and_allows_retry() {
        let valid = TrackInfo::video(
            0,
            CodecId::Av1,
            TimeBase::MILLIS,
            VideoTrackInfo::new(64, 48),
        )
        .with_codec_private(Arc::from([0x81, 0, 0x0c, 0]))
        .build()
        .unwrap();
        let invalid = TrackInfo::video(
            1,
            CodecId::Pcm,
            TimeBase::MILLIS,
            VideoTrackInfo::new(64, 48),
        )
        .build()
        .unwrap();
        let mut muxer = Mp4Muxer::new();
        assert!(
            muxer
                .begin(&[valid.clone(), invalid], MuxHint::forward_only())
                .is_err()
        );
        assert!(!muxer.begun);
        assert_eq!(muxer.layout, Layout::Progressive);
        assert!(muxer.tracks.is_empty());
        assert!(muxer.pending_output().is_empty());

        muxer.begin(&[valid], MuxHint::default()).unwrap();
        assert!(muxer.begun);
        assert_eq!(muxer.tracks.len(), 1);
    }

    #[test]
    fn audio_first_write_past_max_fragment_bytes_before_av1c_is_refused() {
        use zencodec_media::track::{AudioTrackInfo, ChannelOrder};

        let audio_clock = TimeBase::new(1, 48_000).unwrap();
        let video = TrackInfo::video(
            0,
            CodecId::Av1,
            TimeBase::MILLIS,
            VideoTrackInfo::new(64, 48),
        )
        .build()
        .unwrap();
        let audio = TrackInfo::audio(
            1,
            CodecId::Opus,
            audio_clock,
            AudioTrackInfo::new(48_000, ChannelOrder::new(2)),
        )
        .with_codec_private(Arc::from(
            b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".as_slice(),
        ))
        .build()
        .unwrap();

        let mut muxer = Mp4Muxer::fragmented().with_max_fragment_bytes(1024);
        muxer.begin(&[video, audio], MuxHint::default()).unwrap();

        let small = Packet::from_vec(vec![0xDE; 600])
            .unwrap()
            .with_track(1)
            .with_pts(Timestamp::new(0, audio_clock))
            .with_duration_ticks(1024);
        muxer.write_packet(small, None).unwrap();
        // Explicit release below cap defers cleanly until AV1 arrives.
        muxer.release_ready_fragment(None).unwrap();

        // Next audio packet pushes past max_fragment_bytes while av1C is still missing.
        let over = Packet::from_vec(vec![0xAD; 600])
            .unwrap()
            .with_track(1)
            .with_pts(Timestamp::new(1024, audio_clock))
            .with_duration_ticks(1024);
        let err = muxer.write_packet(over, None).unwrap_err();
        assert!(matches!(
            err,
            SessionError::Codec(Mp4Error::Missing("av1C"))
        ));
    }

    #[test]
    fn two_audio_tracks_without_durations_past_cap_before_av1c_is_refused() {
        use zencodec_media::track::{AudioTrackInfo, ChannelOrder};

        let audio_clock = TimeBase::new(1, 48_000).unwrap();
        let video = TrackInfo::video(
            0,
            CodecId::Av1,
            TimeBase::MILLIS,
            VideoTrackInfo::new(64, 48),
        )
        .build()
        .unwrap();
        let opus_head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".as_slice();
        let audio1 = TrackInfo::audio(
            1,
            CodecId::Opus,
            audio_clock,
            AudioTrackInfo::new(48_000, ChannelOrder::new(2)),
        )
        .with_codec_private(Arc::from(opus_head))
        .build()
        .unwrap();
        let audio2 = TrackInfo::audio(
            2,
            CodecId::Opus,
            audio_clock,
            AudioTrackInfo::new(48_000, ChannelOrder::new(2)),
        )
        .with_codec_private(Arc::from(opus_head))
        .build()
        .unwrap();

        let mut muxer = Mp4Muxer::fragmented().with_max_fragment_bytes(1024);
        muxer
            .begin(&[video, audio1, audio2], MuxHint::default())
            .unwrap();

        // First audio packet on track 1 without explicit duration stays open.
        let p1 = Packet::from_vec(vec![0xDE; 600])
            .unwrap()
            .with_track(1)
            .with_pts(Timestamp::new(0, audio_clock));
        muxer.write_packet(p1, None).unwrap();

        // Second audio packet on track 2 without explicit duration pushes past
        // max_fragment_bytes while `taken` is still empty and `av1C` is missing.
        let p2 = Packet::from_vec(vec![0xAD; 600])
            .unwrap()
            .with_track(2)
            .with_pts(Timestamp::new(0, audio_clock));
        let err = muxer.write_packet(p2, None).unwrap_err();
        assert!(matches!(
            err,
            SessionError::Codec(Mp4Error::Missing("av1C"))
        ));
    }
}
