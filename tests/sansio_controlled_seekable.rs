//! Comprehensive verification of true sans-I/O (`IncrementalDecode`),
//! controlled decoding (`ControlledIncrementalDecode`), and random-access pull
//! (`DecodeJob::push_decoder_from_source`) across all AVIF layouts, options,
//! byte-read spies, resource limits, and storage budget release invariants.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use zenavif::AvifDecoderConfig;
use zenavif_parse::{BoxHeader, ExtentSource, SparseAvifMeta, parse_box_header};
use zencodec::decode::{
    BoundaryAction, ControlError, Decode, DecodeJob, DecodePolicy, DecodeRowSink, DecoderConfig,
    Event, GainMapRender, IncrementalDecode, Input, InterpretationState, InterpretationUnavailable,
    OutputInfo, RowStrip, SinkError, StepError, StreamingDecode,
};
use zencodec::operation::PolicySet;
use zencodec::source::{ReadAt, ReadAtShim, SliceReadAt, SourceError};
use zencodec::storage::StorageBudget;
use zencodec::{OrientationHint, ResourceLimits, SharedPulse};
use zencodec_io::{
    CollectSink, ControlledEvent, ControlledStepper, DriveOptions, PolicyDecoder, ReadAtCursor,
    Yield, drive_from_read_at, drive_from_slice,
};
use zenpixels::{PixelFormat, PixelViewMut};

// ============================================================================
// Helpers: Byte-read spy, counting sink, synthetic mdat-first / idat-inline
// ============================================================================

#[derive(Clone, Default)]
struct ReadLog(Arc<Mutex<Vec<Range<u64>>>>);

impl ReadLog {
    fn record(&self, offset: u64, len: usize) {
        if len > 0 {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(offset..offset + len as u64);
        }
    }

    fn ranges(&self) -> Vec<Range<u64>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn total_bytes(&self) -> u64 {
        self.ranges().iter().map(|r| r.end - r.start).sum()
    }

    fn any_overlaps(&self, forbidden: Range<u64>) -> bool {
        self.ranges()
            .iter()
            .any(|r| r.start < forbidden.end && forbidden.start < r.end)
    }

    fn bytes_overlapping(&self, target: Range<u64>) -> u64 {
        self.ranges()
            .iter()
            .map(|r| {
                let lo = r.start.max(target.start);
                let hi = r.end.min(target.end);
                hi.saturating_sub(lo)
            })
            .sum()
    }
}

struct SpyReadAt {
    data: Vec<u8>,
    log: ReadLog,
}

impl SpyReadAt {
    fn new(data: Vec<u8>) -> (Self, ReadLog) {
        let log = ReadLog::default();
        (
            Self {
                data,
                log: log.clone(),
            },
            log,
        )
    }
}

impl ReadAt for SpyReadAt {
    type Error = SourceError;

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(SourceError::UnexpectedEof {
                offset,
                len: buf.len() as u64,
                total: Some(self.data.len() as u64),
            })?;
        if end > self.data.len() as u64 {
            return Err(SourceError::UnexpectedEof {
                offset,
                len: buf.len() as u64,
                total: Some(self.data.len() as u64),
            });
        }
        self.log.record(offset, buf.len());
        buf.copy_from_slice(&self.data[offset as usize..end as usize]);
        Ok(())
    }

    fn len(&mut self) -> Result<u64, Self::Error> {
        Ok(self.data.len() as u64)
    }

    fn len_hint(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }
}

struct CountingSink {
    inner: CollectSink,
    begin_calls: usize,
    provide_calls: usize,
    finish_calls: usize,
}

impl CountingSink {
    fn new() -> Self {
        Self {
            inner: CollectSink::new(),
            begin_calls: 0,
            provide_calls: 0,
            finish_calls: 0,
        }
    }

    fn total_calls(&self) -> usize {
        self.begin_calls + self.provide_calls + self.finish_calls
    }
}

impl DecodeRowSink for CountingSink {
    fn begin(&mut self, width: u32, height: u32, format: PixelFormat) -> Result<(), SinkError> {
        self.begin_calls += 1;
        self.inner.begin(width, height, format)
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        self.provide_calls += 1;
        self.inner.provide_next_buffer(strip, format)
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        self.finish_calls += 1;
        self.inner.finish()
    }
}

fn scan_top_boxes(data: &[u8]) -> Vec<BoxHeader> {
    let mut boxes = Vec::new();
    let mut off = 0u64;
    let total = data.len() as u64;
    while off < total {
        let slice = &data[off as usize..data.len().min(off as usize + 16)];
        let hdr = parse_box_header(slice, off, Some(total)).expect("valid top-level box");
        let end = hdr.end_offset().expect("known end");
        boxes.push(hdr);
        off = end;
    }
    boxes
}

fn read_be_uint(slice: &[u8]) -> u64 {
    slice
        .iter()
        .fold(0u64, |acc, &byte| (acc << 8) | u64::from(byte))
}

fn write_be_uint(slice: &mut [u8], mut val: u64) {
    for byte in slice.iter_mut().rev() {
        *byte = (val & 0xff) as u8;
        val >>= 8;
    }
}

fn shift_iloc_offsets(meta_payload: &mut [u8], delta: i64) {
    let mut pos = 4usize; // meta FullBox header
    while pos + 8 <= meta_payload.len() {
        let size = u32::from_be_bytes(meta_payload[pos..pos + 4].try_into().unwrap()) as usize;
        if &meta_payload[pos + 4..pos + 8] == b"iloc" {
            let b = &mut meta_payload[pos + 8..pos + size];
            let version = b[0];
            let offset_size = (b[4] >> 4) as usize;
            let length_size = (b[4] & 0x0f) as usize;
            let base_offset_size = (b[5] >> 4) as usize;
            let index_size = if version == 1 || version == 2 {
                (b[5] & 0x0f) as usize
            } else {
                0
            };
            let (item_count, mut p) = if version < 2 {
                (u16::from_be_bytes([b[6], b[7]]) as usize, 8usize)
            } else {
                (
                    u32::from_be_bytes([b[6], b[7], b[8], b[9]]) as usize,
                    10usize,
                )
            };
            for _ in 0..item_count {
                p += if version < 2 { 2 } else { 4 };
                let cm = if version == 1 || version == 2 {
                    let v = u16::from_be_bytes([b[p], b[p + 1]]) & 0x0f;
                    p += 2;
                    v
                } else {
                    0
                };
                p += 2; // data_reference_index
                let base_pos = p;
                p += base_offset_size;
                let extent_count = u16::from_be_bytes([b[p], b[p + 1]]) as usize;
                p += 2;
                if cm == 0 && base_offset_size > 0 {
                    let old = read_be_uint(&b[base_pos..base_pos + base_offset_size]);
                    write_be_uint(
                        &mut b[base_pos..base_pos + base_offset_size],
                        (old as i64 + delta) as u64,
                    );
                    for _ in 0..extent_count {
                        p += index_size + offset_size + length_size;
                    }
                } else {
                    for _ in 0..extent_count {
                        p += index_size;
                        if cm == 0 && offset_size > 0 {
                            let old = read_be_uint(&b[p..p + offset_size]);
                            write_be_uint(&mut b[p..p + offset_size], (old as i64 + delta) as u64);
                        }
                        p += offset_size + length_size;
                    }
                }
            }
            return;
        }
        pos += size;
    }
    panic!("iloc not found in meta");
}

/// Rearrange a `[ftyp][meta][mdat]` AVIF into `[ftyp][mdat][meta]` (with optional
/// leading `free` padding box before `mdat`), patching `iloc` offsets cleanly.
fn build_mdat_first_avif(orig: &[u8], free_padding_bytes: usize) -> (Vec<u8>, Range<u64>) {
    let boxes = scan_top_boxes(orig);
    let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let mdat = boxes.iter().find(|b| b.fourcc() == *b"mdat").unwrap();
    assert!(meta.offset() < mdat.offset());

    let free_box_size = if free_padding_bytes > 0 {
        8 + free_padding_bytes
    } else {
        0
    };
    let delta = free_box_size as i64 - meta.size() as i64;
    let mut new_meta = orig[meta.offset() as usize..meta.end_offset().unwrap() as usize].to_vec();
    shift_iloc_offsets(&mut new_meta[meta.header_size() as usize..], delta);

    let mut out = Vec::new();
    out.extend_from_slice(&orig[ftyp.offset() as usize..ftyp.end_offset().unwrap() as usize]);
    let free_payload_range = if free_padding_bytes > 0 {
        let start = out.len() as u64 + 8;
        out.extend_from_slice(&(free_box_size as u32).to_be_bytes());
        out.extend_from_slice(b"free");
        out.resize(out.len() + free_padding_bytes, 0xAB);
        start..start + free_padding_bytes as u64
    } else {
        0..0
    };
    out.extend_from_slice(&orig[mdat.offset() as usize..mdat.end_offset().unwrap() as usize]);
    out.extend_from_slice(&new_meta);
    (out, free_payload_range)
}

/// Inject a large `free` padding box right after `meta` (shifting `iloc` forward).
fn inject_free_box_after_meta(orig: &[u8], free_padding_bytes: usize) -> (Vec<u8>, Range<u64>) {
    let boxes = scan_top_boxes(orig);
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let meta_end = meta.end_offset().unwrap() as usize;
    let free_box_size = 8 + free_padding_bytes;

    let mut out = Vec::with_capacity(orig.len() + free_box_size);
    out.extend_from_slice(&orig[..meta.offset() as usize]);

    let mut new_meta = orig[meta.offset() as usize..meta_end].to_vec();
    shift_iloc_offsets(
        &mut new_meta[meta.header_size() as usize..],
        free_box_size as i64,
    );
    out.extend_from_slice(&new_meta);

    let free_payload_start = out.len() as u64 + 8;
    out.extend_from_slice(&(free_box_size as u32).to_be_bytes());
    out.extend_from_slice(b"free");
    out.resize(out.len() + free_padding_bytes, 0xCD);
    let free_payload_range = free_payload_start..free_payload_start + free_padding_bytes as u64;

    out.extend_from_slice(&orig[meta_end..]);
    (out, free_payload_range)
}

/// Build an `idat`-inline AVIF (`construction_method == 1`, no `mdat` box) from a
/// single-item AVIF fixture.
fn build_idat_inline_avif(orig: &[u8]) -> Vec<u8> {
    build_idat_inline_avif_with_padding(orig, 0)
}

/// Build an `idat`-inline AVIF (`construction_method == 1`, no `mdat` box) with
/// optional leading padding bytes inside `idat`.
fn build_idat_inline_avif_with_padding(orig: &[u8], leading_idat_padding: usize) -> Vec<u8> {
    let parsed = zenavif_parse::AvifParser::from_bytes(orig).unwrap();
    let primary = parsed.primary_data().unwrap().into_owned();
    let boxes = scan_top_boxes(orig);
    let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let meta_payload = &orig[meta.payload_offset() as usize..meta.end_offset().unwrap() as usize];

    let mut new_meta_payload = Vec::new();
    new_meta_payload.extend_from_slice(&meta_payload[..4]);
    let mut pos = 4usize;
    while pos + 8 <= meta_payload.len() {
        let size = u32::from_be_bytes(meta_payload[pos..pos + 4].try_into().unwrap()) as usize;
        if &meta_payload[pos + 4..pos + 8] == b"iloc" {
            let mut iloc = Vec::new();
            iloc.extend_from_slice(&[1, 0, 0, 0]);
            iloc.extend_from_slice(&[0x44, 0x00]);
            iloc.extend_from_slice(&1u16.to_be_bytes());
            iloc.extend_from_slice(&1u16.to_be_bytes());
            iloc.extend_from_slice(&1u16.to_be_bytes()); // construction_method = 1 (idat)
            iloc.extend_from_slice(&0u16.to_be_bytes());
            iloc.extend_from_slice(&1u16.to_be_bytes());
            iloc.extend_from_slice(&(leading_idat_padding as u32).to_be_bytes());
            iloc.extend_from_slice(&(primary.len() as u32).to_be_bytes());
            new_meta_payload.extend_from_slice(&((8 + iloc.len()) as u32).to_be_bytes());
            new_meta_payload.extend_from_slice(b"iloc");
            new_meta_payload.extend_from_slice(&iloc);
        } else {
            new_meta_payload.extend_from_slice(&meta_payload[pos..pos + size]);
        }
        pos += size;
    }
    let idat_len = leading_idat_padding + primary.len();
    new_meta_payload.extend_from_slice(&((8 + idat_len) as u32).to_be_bytes());
    new_meta_payload.extend_from_slice(b"idat");
    new_meta_payload.resize(new_meta_payload.len() + leading_idat_padding, 0x5A);
    new_meta_payload.extend_from_slice(&primary);

    let mut out = Vec::new();
    out.extend_from_slice(&orig[ftyp.offset() as usize..ftyp.end_offset().unwrap() as usize]);
    out.extend_from_slice(&((8 + new_meta_payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(b"meta");
    out.extend_from_slice(&new_meta_payload);
    out
}

/// Reference pixels + format + dimensions from `Decode::decode`.
fn decode_oneshot(
    make_job: &impl Fn() -> zenavif::AvifDecodeJob,
    data: &[u8],
    preferred: &[PixelFormat],
) -> (u32, u32, PixelFormat, Vec<u8>) {
    let out = make_job()
        .decoder(Cow::Borrowed(data), preferred)
        .expect("decoder")
        .decode()
        .expect("decode");
    let w = out.width();
    let h = out.height();
    let buf = out.into_buffer();
    let fmt = buf.format().clone();
    let view = buf.as_view();
    let row_bytes = w as usize * fmt.layout().bytes_per_pixel();
    let mut flat = Vec::with_capacity(row_bytes * h as usize);
    for y in 0..h {
        flat.extend_from_slice(&view.row(y)[..row_bytes]);
    }
    (w, h, fmt, flat)
}

/// Assert bit-exact pixel + format + dimension parity across ALL 6 decode paths:
/// 1. `Decode::decode` (reference)
/// 2. `StreamingDecode`
/// 3. `push_decoder`
/// 4. `IncrementalDecode` (`drive_from_slice` 64B & 1KiB + `drive_from_read_at`)
/// 5. `ControlledIncrementalDecode` (`PolicyDecoder` + `StorageBudget` zero-leak check)
/// 6. `push_decoder_from_source`
fn assert_six_path_parity(
    label: &str,
    data: &[u8],
    preferred: &[PixelFormat],
    make_job: impl Fn() -> zenavif::AvifDecodeJob,
) {
    let (w, h, ref_fmt, ref_bytes) = decode_oneshot(&make_job, data, preferred);

    // 2. StreamingDecode
    {
        let mut s = make_job()
            .streaming_decoder(Cow::Borrowed(data), preferred)
            .unwrap_or_else(|e| panic!("{label}: streaming init: {e}"));
        let mut flat = Vec::with_capacity(ref_bytes.len());
        let mut saw_fmt = None;
        while let Some((_y, strip)) = s
            .next_batch()
            .unwrap_or_else(|e| panic!("{label}: streaming batch: {e}"))
        {
            saw_fmt.get_or_insert_with(|| strip.format().clone());
            let rb = strip.width() as usize * strip.format().layout().bytes_per_pixel();
            for r in 0..strip.height() {
                flat.extend_from_slice(&strip.row(r)[..rb]);
            }
        }
        assert_eq!(
            saw_fmt.as_ref(),
            Some(&ref_fmt),
            "{label}: streaming format"
        );
        assert_eq!(flat, ref_bytes, "{label}: streaming pixels");
    }

    // 3. push_decoder
    {
        let mut sink = CollectSink::new();
        let info = make_job()
            .push_decoder(Cow::Borrowed(data), &mut sink, preferred)
            .unwrap_or_else(|e| panic!("{label}: push_decoder: {e}"));
        assert_eq!(
            (info.width, info.height),
            (w, h),
            "{label}: push_decoder dims"
        );
        assert_eq!(
            sink.pixel_format(),
            Some(ref_fmt.clone()),
            "{label}: push_decoder fmt"
        );
        assert_eq!(
            sink.bytes(),
            ref_bytes.as_slice(),
            "{label}: push_decoder pixels"
        );
    }

    // 4a. IncrementalDecode via drive_from_slice (64B and 1KiB chunks)
    for chunk in [64usize, 1024] {
        let mut dec = make_job()
            .dyn_incremental_decoder(preferred)
            .unwrap_or_else(|e| panic!("{label}: inc init: {e}"));
        let mut sink = CollectSink::new();
        let (info, _) = drive_from_slice(&mut *dec, data, &mut sink, None, chunk)
            .unwrap_or_else(|e| panic!("{label}: inc slice({chunk}): {e}"));
        assert_eq!(
            (info.width, info.height),
            (w, h),
            "{label}: inc({chunk}) dims"
        );
        assert_eq!(
            sink.pixel_format(),
            Some(ref_fmt.clone()),
            "{label}: inc({chunk}) fmt"
        );
        assert_eq!(
            sink.bytes(),
            ref_bytes.as_slice(),
            "{label}: inc({chunk}) pixels"
        );
    }

    // 4b. IncrementalDecode via drive_from_read_at
    {
        let mut dec = make_job()
            .dyn_incremental_decoder(preferred)
            .unwrap_or_else(|e| panic!("{label}: inc read_at init: {e}"));
        let mut src = SliceReadAt::new(data);
        let mut sink = CollectSink::new();
        let (info, _) = drive_from_read_at(
            &mut *dec,
            &mut src,
            &mut sink,
            None,
            DriveOptions::default(),
        )
        .unwrap_or_else(|e| panic!("{label}: inc read_at: {e}"));
        assert_eq!(
            (info.width, info.height),
            (w, h),
            "{label}: inc read_at dims"
        );
        assert_eq!(
            sink.pixel_format(),
            Some(ref_fmt.clone()),
            "{label}: inc read_at fmt"
        );
        assert_eq!(
            sink.bytes(),
            ref_bytes.as_slice(),
            "{label}: inc read_at pixels"
        );
    }

    // 5. ControlledIncrementalDecode via PolicyDecoder + StorageBudget
    {
        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let dec = make_job()
            .dyn_controlled_decoder(preferred, budget.clone())
            .unwrap_or_else(|e| panic!("{label}: controlled init: {e}"));
        let mut policy_dec = PolicyDecoder::new(dec, PolicySet::new());
        let mut src = SliceReadAt::new(data);
        let mut sink = CollectSink::new();
        let (info, _) = drive_from_read_at(
            &mut policy_dec,
            &mut src,
            &mut sink,
            None,
            DriveOptions::default(),
        )
        .unwrap_or_else(|e| panic!("{label}: controlled decode: {e}"));
        assert_eq!(
            (info.width, info.height),
            (w, h),
            "{label}: controlled dims"
        );
        assert_eq!(
            sink.pixel_format(),
            Some(ref_fmt.clone()),
            "{label}: controlled fmt"
        );
        assert_eq!(
            sink.bytes(),
            ref_bytes.as_slice(),
            "{label}: controlled pixels"
        );
        drop(policy_dec);
        assert_eq!(
            budget.reserved_bytes(),
            0,
            "{label}: controlled leaked bytes"
        );
        assert_eq!(
            budget.reserved_objects(),
            0,
            "{label}: controlled leaked objects"
        );
    }

    // 6. push_decoder_from_source
    {
        let mut src = ReadAtShim(SliceReadAt::new(data));
        let mut sink = CollectSink::new();
        let info = make_job()
            .push_decoder_from_source(&mut src, &mut sink, preferred)
            .unwrap_or_else(|e| panic!("{label}: seekable: {e}"));
        assert_eq!((info.width, info.height), (w, h), "{label}: seekable dims");
        assert_eq!(
            sink.pixel_format(),
            Some(ref_fmt.clone()),
            "{label}: seekable fmt"
        );
        assert_eq!(
            sink.bytes(),
            ref_bytes.as_slice(),
            "{label}: seekable pixels"
        );
    }
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn six_path_parity_matrix_across_formats_layouts_and_options() {
    let cases: &[(&str, &str)] = &[
        (
            "kodim03_8b_420",
            "tests/vectors/libavif/kodim03_yuv420_8bpc.avif",
        ),
        (
            "clap_irot_imir",
            "tests/vectors/libavif/clap_irot_imir_non_essential.avif",
        ),
        (
            "mono_10b_untagged",
            "tests/vectors/zenavif/mono_gradient_10b_full.avif",
        ),
        (
            "mono_8b_p3icc",
            "tests/vectors/zenavif/mono_gradient_8b_p3icc.avif",
        ),
        (
            "mono_8b_rgbicc",
            "tests/vectors/zenavif/mono_gradient_8b_rgbicc.avif",
        ),
        (
            "animated_poster",
            "zenavif-parse/tests/colors-animated-8bpc.avif",
        ),
        (
            "alpha_exif_xmp",
            "zenavif-parse/tests/colors-animated-8bpc-alpha-exif-xmp.avif",
        ),
        (
            "seine_gainmap",
            "zenavif-parse/tests/gainmap/seine_sdr_gainmap_srgb.avif",
        ),
        (
            "grid_5x4_720p",
            "zenavif-parse/av1-avif/testFiles/Microsoft/Summer_in_Tomsk_720p_5x4_grid.avif",
        ),
        (
            "chimera_10b_cropped",
            "zenavif-parse/av1-avif/testFiles/Microsoft/Chimera_10bit_cropped_to_1920x1008.avif",
        ),
        (
            "still_alpha",
            "zenavif-parse/av1-avif/testFiles/Microsoft/bbb_alpha_inverted.avif",
        ),
        (
            "ronda_rotate90",
            "zenavif-parse/av1-avif/testFiles/Microsoft/Ronda_rotate90.avif",
        ),
    ];

    for (name, rel) in cases {
        let data = std::fs::read(rel).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        assert_six_path_parity(name, &data, &[], || AvifDecoderConfig::new().job());
    }

    // Orientation bake (Correct) on irot+imir and rotate90 fixtures
    let rot_data =
        std::fs::read("tests/vectors/libavif/clap_irot_imir_non_essential.avif").unwrap();
    assert_six_path_parity("clap_irot_imir_baked", &rot_data, &[], || {
        AvifDecoderConfig::new()
            .with_orientation(OrientationHint::Correct)
            .job()
    });
    let r90_data =
        std::fs::read("zenavif-parse/av1-avif/testFiles/Microsoft/Ronda_rotate90.avif").unwrap();
    assert_six_path_parity("ronda_rotate90_baked", &r90_data, &[], || {
        AvifDecoderConfig::new()
            .with_orientation(OrientationHint::Correct)
            .job()
    });

    // GainMapRender::ReconstructHdr & Components on gain-map fixture
    let gm_data = std::fs::read("zenavif-parse/tests/gainmap/seine_sdr_gainmap_srgb.avif").unwrap();
    assert_six_path_parity("seine_reconstruct_hdr", &gm_data, &[], || {
        AvifDecoderConfig::new()
            .job()
            .with_gain_map_render(GainMapRender::ReconstructHdr {
                target_headroom: Some(2.0),
            })
    });
    assert_six_path_parity("seine_components", &gm_data, &[], || {
        AvifDecoderConfig::new()
            .job()
            .with_gain_map_render(GainMapRender::Components)
    });

    // Preferred format reductions (RGB8, RGBA8, GRAY8)
    let kodim = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
    assert_six_path_parity(
        "kodim_pref_rgba8",
        &kodim,
        &[PixelFormat::RGBA8_SRGB],
        || AvifDecoderConfig::new().job(),
    );
    assert_six_path_parity("kodim_pref_rgb8", &kodim, &[PixelFormat::RGB8_SRGB], || {
        AvifDecoderConfig::new().job()
    });
    let mono8 = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    assert_six_path_parity(
        "mono8_pref_gray8",
        &mono8,
        &[PixelFormat::GRAY8_SRGB],
        || AvifDecoderConfig::new().job(),
    );
    assert_six_path_parity("mono8_pref_rgb8", &mono8, &[PixelFormat::RGB8_SRGB], || {
        AvifDecoderConfig::new().job()
    });

    // Synthetic mdat-first AVIF
    let (mdat_first, _) = build_mdat_first_avif(&kodim, 0);
    assert_six_path_parity("synthetic_mdat_first", &mdat_first, &[], || {
        AvifDecoderConfig::new().job()
    });

    // Synthetic idat-inline AVIF (no mdat box at all!)
    let tiny = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let idat_inline = build_idat_inline_avif(&tiny);
    assert_six_path_parity("synthetic_idat_inline", &idat_inline, &[], || {
        AvifDecoderConfig::new().job()
    });

    // Grid AVIF with alpha auxiliary items must be refused consistently across all 6 paths!
    let alpha_grid =
        std::fs::read("zenavif-parse/tests/gainmap/color_grid_gainmap_different_grid.avif")
            .unwrap();
    assert!(
        AvifDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(&alpha_grid), &[])
            .and_then(|d| d.decode())
            .is_err()
    );
    let mut sink = CollectSink::new();
    let mut dec = AvifDecoderConfig::new()
        .job()
        .dyn_incremental_decoder(&[])
        .unwrap();
    assert!(drive_from_slice(&mut *dec, &alpha_grid, &mut sink, None, 256).is_err());
    let budget = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&[], budget.clone())
        .unwrap();
    let mut policy_dec = PolicyDecoder::new(ctrl, PolicySet::new());
    let mut src = SliceReadAt::new(&alpha_grid);
    let mut sink2 = CollectSink::new();
    assert!(
        drive_from_read_at(
            &mut policy_dec,
            &mut src,
            &mut sink2,
            None,
            DriveOptions::default()
        )
        .is_err()
    );
    drop(policy_dec);
    assert_eq!(budget.reserved_bytes(), 0);
    assert_eq!(budget.reserved_objects(), 0);
    let mut shim = ReadAtShim(SliceReadAt::new(&alpha_grid));
    let mut sink3 = CollectSink::new();
    assert!(
        AvifDecoderConfig::new()
            .job()
            .push_decoder_from_source(&mut shim, &mut sink3, &[])
            .is_err()
    );
    assert!(
        AvifDecoderConfig::new()
            .job()
            .streaming_decoder(Cow::Borrowed(&alpha_grid), &[])
            .is_err(),
        "pull StreamingDecode must also reject grid+alpha"
    );
    let mut sink4 = CollectSink::new();
    assert!(
        AvifDecoderConfig::new()
            .job()
            .push_decoder(Cow::Borrowed(&alpha_grid), &mut sink4, &[])
            .is_err(),
        "PushDecode must also reject grid+alpha"
    );
}

#[test]
fn testkit_capability_honesty_for_incremental_and_seekable() {
    assert!(AvifDecoderConfig::capabilities().incremental());
    assert!(AvifDecoderConfig::capabilities().seekable());

    let fixtures = [
        "tests/vectors/libavif/kodim03_yuv420_8bpc.avif",
        "tests/vectors/libavif/clap_irot_imir_non_essential.avif",
        "tests/vectors/zenavif/mono_gradient_10b_full.avif",
        "tests/vectors/zenavif/mono_gradient_8b_p3icc.avif",
        "zenavif-parse/tests/colors-animated-8bpc.avif",
        "zenavif-parse/tests/colors-animated-8bpc-alpha-exif-xmp.avif",
        "zenavif-parse/tests/gainmap/seine_sdr_gainmap_srgb.avif",
        "zenavif-parse/av1-avif/testFiles/Microsoft/Summer_in_Tomsk_720p_5x4_grid.avif",
    ];

    for rel in fixtures {
        let data = std::fs::read(rel).unwrap();
        zencodec_testkit::check_seekable_capability_honesty(AvifDecoderConfig::new(), &data)
            .unwrap_or_else(|e| panic!("seekable honesty failed on {rel}: {e:?}"));
        zencodec_testkit::check_incremental_capability_honesty(AvifDecoderConfig::new(), &data)
            .unwrap_or_else(|e| panic!("incremental honesty failed on {rel}: {e:?}"));
    }

    // Also run both capability honesty suites on synthetic mdat-first & idat-inline AVIFs
    let kodim = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
    let (mdat_first, _) = build_mdat_first_avif(&kodim, 4096);
    zencodec_testkit::check_seekable_capability_honesty(AvifDecoderConfig::new(), &mdat_first)
        .expect("seekable honesty mdat-first");
    zencodec_testkit::check_incremental_capability_honesty(AvifDecoderConfig::new(), &mdat_first)
        .expect("incremental honesty mdat-first");

    let tiny = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let idat_inline = build_idat_inline_avif(&tiny);
    zencodec_testkit::check_seekable_capability_honesty(AvifDecoderConfig::new(), &idat_inline)
        .expect("seekable honesty idat-inline");
    zencodec_testkit::check_incremental_capability_honesty(AvifDecoderConfig::new(), &idat_inline)
        .expect("incremental honesty idat-inline");
}

#[test]
fn incremental_header_ready_reads_zero_mdat_pixel_bytes() {
    for (rel, expected_streams_without_len) in [
        ("tests/vectors/libavif/kodim03_yuv420_8bpc.avif", None),
        (
            "zenavif-parse/tests/gainmap/seine_sdr_gainmap_srgb.avif",
            Some(true),
        ),
        ("zenavif-parse/tests/colors-animated-8bpc.avif", None),
    ] {
        let data = std::fs::read(rel).unwrap();
        let boxes = scan_top_boxes(&data);
        let mdat = boxes.iter().find(|b| b.fourcc() == *b"mdat").unwrap();
        let mdat_payload = mdat.payload_offset()..mdat.end_offset().unwrap();

        let mut dec = AvifDecoderConfig::new()
            .job()
            .dyn_incremental_decoder(&[])
            .unwrap();
        assert_eq!(
            dec.streams_before_eof(),
            None,
            "{rel}: unknown before header"
        );

        let (mut spy, log) = SpyReadAt::new(data.clone());
        let mut sink = CollectSink::new();
        let mut scratch = Vec::new();
        let header_ready;

        let mut input = Input::empty();
        loop {
            let p = dec.step(input, &mut sink, None).unwrap();
            match p.event {
                Event::Metadata(u) if u.is_header_ready() => {
                    header_ready = true;
                    break;
                }
                Event::Need => {
                    let req = dec.requested()[0];
                    match req {
                        zencodec::decode::InputRequest::Range(r) => {
                            scratch.resize(r.length as usize, 0);
                            spy.read_exact_at(r.offset, &mut scratch).unwrap();
                            input = Input::new(r.offset, &scratch);
                        }
                        zencodec::decode::InputRequest::Len => {
                            input = Input::empty().with_total_len(data.len() as u64);
                        }
                        other => panic!("{rel}: unexpected request {other:?}"),
                    }
                }
                other => panic!("{rel}: unexpected event before HeaderReady: {other:?}"),
            }
        }

        assert!(header_ready);
        assert!(
            dec.info().is_some(),
            "{rel}: info must be populated at HeaderReady"
        );
        assert!(
            dec.output_pixel_format().is_some(),
            "{rel}: output format must be populated at HeaderReady"
        );
        assert_eq!(
            dec.streams_before_eof(),
            expected_streams_without_len,
            "{rel}: streams_before_eof() mismatch"
        );
        assert_eq!(
            log.bytes_overlapping(mdat_payload.clone()),
            0,
            "{rel}: HeaderReady read {} bytes inside mdat payload ({:?})",
            log.bytes_overlapping(mdat_payload),
            log.ranges()
        );
    }
}

#[test]
fn grid_incremental_streams_row0_before_requesting_row1_and_reports_streams_before_eof() {
    let rel = "zenavif-parse/av1-avif/testFiles/Microsoft/Summer_in_Tomsk_720p_5x4_grid.avif";
    let data = std::fs::read(rel).unwrap();
    let boxes = scan_top_boxes(&data);
    let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let mut sparse = SparseAvifMeta::parse(
        &data[ftyp.payload_offset() as usize..ftyp.end_offset().unwrap() as usize],
        &data[meta.payload_offset() as usize..meta.end_offset().unwrap() as usize],
        meta.offset(),
        &zenavif_parse::DecodeConfig::default(),
        &enough::Unstoppable,
    )
    .unwrap();
    let desc_loc = sparse.grid_descriptor_extents().unwrap().clone();
    let desc_bytes = match &desc_loc.extents()[0] {
        ExtentSource::FileRange { offset, len } => {
            &data[*offset as usize..(*offset + *len) as usize]
        }
        ExtentSource::IdatRange { offset, len } => {
            let (idat_start, _) = sparse.idat_range_in_meta().unwrap();
            let base = meta.payload_offset() as usize + idat_start;
            &data[base + *offset as usize..base + (*offset + *len) as usize]
        }
        _ => panic!("unexpected grid desc extent"),
    };
    let grid = sparse.resolve_grid(desc_bytes).unwrap();
    assert!(grid.rows > 1, "expected multi-row grid");

    // Collect byte ranges of tile row 1..N (everything after tile row 0).
    let cols = grid.columns as usize;
    let later_tile_ranges: Vec<Range<u64>> = (cols..sparse.grid_tile_count())
        .flat_map(|i| sparse.tile_extents(i).unwrap().extents().iter())
        .filter_map(|e| match *e {
            ExtentSource::FileRange { offset, len } => Some(offset..offset + len),
            _ => None,
        })
        .collect();
    assert!(!later_tile_ranges.is_empty());

    let mut dec = AvifDecoderConfig::new()
        .job()
        .dyn_incremental_decoder(&[])
        .unwrap();
    assert_eq!(dec.streams_before_eof(), None);

    let (mut spy, log) = SpyReadAt::new(data.clone());
    let mut sink = CollectSink::new();
    let mut scratch = Vec::new();
    let mut saw_header = false;
    let mut saw_row0 = false;
    let mut input = Input::empty();

    loop {
        let p = dec.step(input, &mut sink, None).unwrap();
        match p.event {
            Event::Metadata(u) if u.is_header_ready() => {
                saw_header = true;
                assert_eq!(
                    dec.streams_before_eof(),
                    Some(true),
                    "meta-first multi-row Preserve grid must report streams_before_eof() == Some(true)"
                );
                input = Input::empty();
            }
            Event::Rows { meta, rows } => {
                assert!(saw_header);
                if meta.y == 0 {
                    saw_row0 = true;
                    assert!(rows > 0);
                    // CRITICAL PROOF: Tile row 0 was emitted BEFORE any byte of
                    // tile rows 1..N was ever read!
                    for later in &later_tile_ranges {
                        assert!(
                            !log.any_overlaps(later.clone()),
                            "tile row 0 emitted after reading later tile range {later:?}"
                        );
                    }
                    break;
                }
                input = Input::empty();
            }
            Event::Need => {
                let req = dec.requested()[0];
                match req {
                    zencodec::decode::InputRequest::Range(r) => {
                        scratch.resize(r.length as usize, 0);
                        spy.read_exact_at(r.offset, &mut scratch).unwrap();
                        input = Input::new(r.offset, &scratch);
                    }
                    zencodec::decode::InputRequest::Len => {
                        input = Input::empty().with_total_len(data.len() as u64);
                    }
                    other => panic!("unexpected request {other:?}"),
                }
            }
            Event::Done(_) => break,
            _ => {
                input = Input::empty();
            }
        }
    }
    assert!(
        saw_row0,
        "must emit tile row 0 before reading later tile rows"
    );
}

#[test]
fn seekable_pull_skips_unneeded_boxes_and_items_by_byte_spy() {
    // Case 1: Animated container with `moov`, `Exif`, `XMP`, PLUS a 64 KiB `free` padding box.
    let orig =
        std::fs::read("zenavif-parse/tests/colors-animated-8bpc-alpha-exif-xmp.avif").unwrap();
    let (padded, free_payload) = inject_free_box_after_meta(&orig, 65_536);
    let boxes = scan_top_boxes(&padded);
    let moov = boxes.iter().find(|b| b.fourcc() == *b"moov").unwrap();
    let moov_payload = moov.payload_offset()..moov.end_offset().unwrap();

    // Also locate Exif & XMP byte ranges inside `padded`.
    let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let sparse = SparseAvifMeta::parse(
        &padded[ftyp.payload_offset() as usize..ftyp.end_offset().unwrap() as usize],
        &padded[meta.payload_offset() as usize..meta.end_offset().unwrap() as usize],
        meta.offset(),
        &zenavif_parse::DecodeConfig::default(),
        &enough::Unstoppable,
    )
    .unwrap();
    let exif_range = match sparse.exif_extents().unwrap().extents()[0] {
        ExtentSource::FileRange { offset, len } => offset..offset + len,
        _ => panic!("expected file range for exif"),
    };
    let xmp_range = match sparse.xmp_extents().unwrap().extents()[0] {
        ExtentSource::FileRange { offset, len } => offset..offset + len,
        _ => panic!("expected file range for xmp"),
    };

    let (spy, log) = SpyReadAt::new(padded.clone());
    let mut shim = ReadAtShim(spy);
    let mut sink = CollectSink::new();
    let info = AvifDecoderConfig::new()
        .job()
        .push_decoder_from_source(&mut shim, &mut sink, &[])
        .expect("seekable decode");
    assert!(info.width > 0 && info.height > 0);
    assert_eq!(
        log.bytes_overlapping(free_payload),
        0,
        "64 KiB free box must be skipped"
    );
    assert_eq!(
        log.bytes_overlapping(moov_payload),
        0,
        "moov payload must be skipped"
    );
    assert_eq!(
        log.bytes_overlapping(exif_range),
        0,
        "Exif item must be skipped"
    );
    assert_eq!(
        log.bytes_overlapping(xmp_range),
        0,
        "XMP item must be skipped"
    );
    assert!(
        log.total_bytes() < padded.len() as u64 / 2,
        "read {} of {} bytes; expected large savings",
        log.total_bytes(),
        padded.len()
    );

    // Case 2: Gain-map AVIF in default BaseOnly mode must NEVER read gain-map AV1 bytes or tmap.
    let gm_file = std::fs::read("zenavif-parse/tests/gainmap/seine_sdr_gainmap_srgb.avif").unwrap();
    let gm_boxes = scan_top_boxes(&gm_file);
    let gm_ftyp = gm_boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
    let gm_meta = gm_boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let gm_sparse = SparseAvifMeta::parse(
        &gm_file[gm_ftyp.payload_offset() as usize..gm_ftyp.end_offset().unwrap() as usize],
        &gm_file[gm_meta.payload_offset() as usize..gm_meta.end_offset().unwrap() as usize],
        gm_meta.offset(),
        &zenavif_parse::DecodeConfig::default(),
        &enough::Unstoppable,
    )
    .unwrap();
    let gm_range = match gm_sparse.gain_map_extents().unwrap().extents()[0] {
        ExtentSource::FileRange { offset, len } => offset..offset + len,
        _ => panic!("expected file range for gain map"),
    };
    let tmap_range = match gm_sparse.gain_map_tmap_extents().unwrap().extents()[0] {
        ExtentSource::FileRange { offset, len } => offset..offset + len,
        _ => panic!("expected file range for tmap"),
    };

    let (spy2, log2) = SpyReadAt::new(gm_file.clone());
    let mut shim2 = ReadAtShim(spy2);
    let mut sink2 = CollectSink::new();
    AvifDecoderConfig::new()
        .job()
        .push_decoder_from_source(&mut shim2, &mut sink2, &[])
        .expect("seekable base-only gainmap decode");
    assert_eq!(
        log2.bytes_overlapping(gm_range),
        0,
        "gain map AV1 payload must NOT be read in BaseOnly"
    );
    assert_eq!(
        log2.bytes_overlapping(tmap_range),
        0,
        "tmap payload must NOT be read in BaseOnly"
    );

    // Case 3: Synthetic mdat-first AVIF with 32 KiB `free` padding box.
    let kodim = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
    let (mdat_first, mf_free) = build_mdat_first_avif(&kodim, 32_768);
    let (spy3, log3) = SpyReadAt::new(mdat_first.clone());
    let mut shim3 = ReadAtShim(spy3);
    let mut sink3 = CollectSink::new();
    AvifDecoderConfig::new()
        .job()
        .push_decoder_from_source(&mut shim3, &mut sink3, &[])
        .expect("seekable mdat-first decode");
    assert_eq!(
        log3.bytes_overlapping(mf_free),
        0,
        "mdat-first free padding must NOT be read"
    );
}

#[test]
fn controlled_suspends_before_mdat_and_sink_and_releases_budget_on_decline_cancel_error() {
    // 1. Standard AVIF: ControlledStepper suspends at Final with ZERO mdat pixel
    //    reads and ZERO sink calls, and dropping on decline releases 100% of StorageBudget.
    for rel in [
        "tests/vectors/libavif/kodim03_yuv420_8bpc.avif",
        "zenavif-parse/tests/gainmap/seine_sdr_gainmap_srgb.avif",
    ] {
        let data = std::fs::read(rel).unwrap();
        let boxes = scan_top_boxes(&data);
        let mdat = boxes.iter().find(|b| b.fourcc() == *b"mdat").unwrap();
        let mdat_payload = mdat.payload_offset()..mdat.end_offset().unwrap();

        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .expect("controlled decoder");
        let (mut spy, log) = SpyReadAt::new(data.clone());
        let mut sink = CountingSink::new();
        let mut stepper = ControlledStepper::new(dec, &mut sink);
        let mut cursor = ReadAtCursor::new(DriveOptions::default());

        let boundary = loop {
            match cursor.next(&mut spy, &mut stepper, None).unwrap() {
                Yield::Output(ControlledEvent::Suspended(b)) => break b,
                Yield::Output(ControlledEvent::Decode(Event::Metadata(_))) => continue,
                other => panic!("{rel}: unexpected event before Final boundary: {other:?}"),
            }
        };

        assert_eq!(
            boundary.facts().state,
            InterpretationState::Final,
            "{rel}: expected Final interpretation state"
        );
        assert!(
            boundary.facts().pixel_format.is_some(),
            "{rel}: Final boundary must specify pixel_format"
        );
        assert_eq!(
            stepper.sink().total_calls(),
            0,
            "{rel}: sink MUST NOT be touched before AdoptInterpretation"
        );
        assert_eq!(
            log.bytes_overlapping(mdat_payload.clone()),
            0,
            "{rel}: ZERO mdat pixel bytes may be read before AdoptInterpretation (read {})",
            log.bytes_overlapping(mdat_payload)
        );

        // Decline (drop stepper without adopting) -> 100% budget release!
        drop(stepper);
        assert_eq!(budget.reserved_bytes(), 0, "{rel}: decline leaked bytes");
        assert_eq!(
            budget.reserved_objects(),
            0,
            "{rel}: decline leaked objects"
        );
    }

    // 2. Untagged AVIF (no `colr`): Provisional -> ContinueReading -> peek <= 64B -> Final -> Adopt!
    {
        let data = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
        let boxes = scan_top_boxes(&data);
        let mdat = boxes.iter().find(|b| b.fourcc() == *b"mdat").unwrap();
        let mdat_payload = mdat.payload_offset()..mdat.end_offset().unwrap();

        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .expect("controlled decoder");
        let (mut spy, log) = SpyReadAt::new(data.clone());
        let mut sink = CountingSink::new();
        let mut stepper = ControlledStepper::new(dec, &mut sink);
        let mut cursor = ReadAtCursor::new(DriveOptions::default());

        let mut saw_provisional = false;
        let mut saw_final = false;
        let done_info: Option<OutputInfo>;

        loop {
            match cursor.next(&mut spy, &mut stepper, None).unwrap() {
                Yield::Output(ControlledEvent::Suspended(b)) => {
                    assert_eq!(stepper.sink().total_calls(), 0);
                    match b.facts().state {
                        InterpretationState::Provisional => {
                            saw_provisional = true;
                            assert_eq!(log.bytes_overlapping(mdat_payload.clone()), 0);
                            stepper
                                .resume(b.id(), BoundaryAction::ContinueReading, None)
                                .unwrap();
                        }
                        InterpretationState::Final => {
                            saw_final = true;
                            // At most 64 bytes of sequence header peeked; never the full mdat!
                            let mdat_read = log.bytes_overlapping(mdat_payload.clone());
                            assert!(
                                mdat_read <= 64,
                                "untagged Final boundary peeked {mdat_read} bytes (> 64)"
                            );
                            stepper
                                .resume(b.id(), BoundaryAction::AdoptInterpretation, None)
                                .unwrap();
                        }
                        other => panic!("unexpected state {other:?}"),
                    }
                }
                Yield::Output(ControlledEvent::Decode(_)) => continue,
                Yield::Finished(ControlledEvent::Decode(Event::Done(info))) => {
                    done_info = Some(info);
                    break;
                }
                other => panic!("unexpected step {other:?}"),
            }
        }
        assert!(
            saw_provisional,
            "expected Provisional boundary on untagged AVIF"
        );
        assert!(saw_final, "expected Final boundary after SPS peek");
        assert!(done_info.is_some());
        drop(stepper);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }

    // 3. start_frame_index != 0 refused with ControlError::NotControlled.
    {
        let budget = StorageBudget::new(1024 * 1024, 256);
        let err = match AvifDecoderConfig::new()
            .job()
            .with_start_frame_index(1)
            .dyn_controlled_decoder(&[], budget.clone())
        {
            Ok(_) => panic!("start_frame_index != 0 must fail"),
            Err(e) => e,
        };
        assert_eq!(
            err.downcast_ref::<ControlError>().copied(),
            Some(ControlError::NotControlled)
        );
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }

    // 4. DecodePolicy::allow_icc(false) on ICC image -> ForbiddenColorMetadata, zero sink calls.
    {
        let data = std::fs::read("tests/vectors/zenavif/mono_gradient_8b_p3icc.avif").unwrap();
        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let mut job = AvifDecoderConfig::new().job();
        job.try_set_policy(DecodePolicy::none().with_allow_icc(false))
            .unwrap();
        let dec = job.dyn_controlled_decoder(&[], budget.clone()).unwrap();
        let mut src = SliceReadAt::new(&data);
        let mut sink = CountingSink::new();
        let mut stepper = ControlledStepper::new(dec, &mut sink);
        let mut cursor = ReadAtCursor::new(DriveOptions::default());

        let boundary = loop {
            match cursor.next(&mut src, &mut stepper, None).unwrap() {
                Yield::Output(ControlledEvent::Suspended(b)) => break b,
                Yield::Output(ControlledEvent::Decode(Event::Metadata(_))) => continue,
                other => panic!("unexpected event: {other:?}"),
            }
        };
        assert_eq!(
            boundary.facts().unavailable,
            Some(InterpretationUnavailable::ForbiddenColorMetadata)
        );
        assert_eq!(stepper.sink().total_calls(), 0);
        drop(stepper);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }

    // 5. Cancellation & truncated error release 100% of StorageBudget.
    {
        let data = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        struct AlwaysStopped;
        impl enough::Stop for AlwaysStopped {
            fn check(&self) -> Result<(), enough::StopReason> {
                Err(enough::StopReason::Cancelled)
            }
        }
        let pulse = SharedPulse::new(zencodec::how_far::StopOnly::new(AlwaysStopped));
        let dec = AvifDecoderConfig::new()
            .job()
            .with_pulse(pulse)
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut policy_dec = PolicyDecoder::new(dec, PolicySet::new());
        let mut src = SliceReadAt::new(&data);
        let mut sink = CollectSink::new();
        let res = drive_from_read_at(
            &mut policy_dec,
            &mut src,
            &mut sink,
            None,
            DriveOptions::default(),
        );
        assert!(res.is_err());
        drop(policy_dec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);

        // Truncated input error
        let truncated = &data[..48];
        let dec2 = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut policy_dec2 = PolicyDecoder::new(dec2, PolicySet::new());
        let mut src2 = SliceReadAt::new(truncated);
        let mut sink2 = CollectSink::new();
        let res2 = drive_from_read_at(
            &mut policy_dec2,
            &mut src2,
            &mut sink2,
            None,
            DriveOptions::default(),
        );
        assert!(res2.is_err());
        drop(policy_dec2);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }
}

#[test]
fn take_details_lifecycle_and_supplements() {
    let data =
        std::fs::read("zenavif-parse/tests/colors-animated-8bpc-alpha-exif-xmp.avif").unwrap();
    let mut dec = AvifDecoderConfig::new()
        .job()
        .dyn_incremental_decoder(&[])
        .unwrap();
    // Before Done -> None
    assert!(dec.take_details().is_none());

    let mut sink = CollectSink::new();
    let (_info, _) = drive_from_slice(&mut *dec, &data, &mut sink, None, 256).unwrap();

    // First take after Done -> Some with EXIF & XMP populated
    let details = dec.take_details().expect("details after Done");
    assert!(
        details.info.embedded_metadata.exif.is_some(),
        "expected EXIF in details"
    );
    assert!(
        details.info.embedded_metadata.xmp.is_some(),
        "expected XMP in details"
    );

    // Second take -> None
    assert!(dec.take_details().is_none());

    // After error -> None
    let mut err_dec = AvifDecoderConfig::new()
        .job()
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut err_sink = CollectSink::new();
    let _ = drive_from_slice(&mut *err_dec, &data[..20], &mut err_sink, None, 20);
    assert!(err_dec.take_details().is_none());
}

#[test]
fn limits_and_truncation_rejected_across_all_three_new_paths() {
    let kodim = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();

    // ResourceLimits: max_pixels, max_memory, max_input_bytes
    for limits in [
        ResourceLimits::none().with_max_pixels(16),
        ResourceLimits::none().with_max_memory(128),
        ResourceLimits::none().with_max_input_bytes(64),
    ] {
        // Incremental
        let mut inc = AvifDecoderConfig::new()
            .job()
            .with_limits(limits)
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut sink = CollectSink::new();
        assert!(drive_from_slice(&mut *inc, &kodim, &mut sink, None, 128).is_err());

        // Controlled
        let budget = StorageBudget::new(16 * 1024 * 1024, 1024);
        let ctrl = AvifDecoderConfig::new()
            .job()
            .with_limits(limits)
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut policy_dec = PolicyDecoder::new(ctrl, PolicySet::new());
        let mut src = SliceReadAt::new(&kodim);
        let mut sink2 = CollectSink::new();
        assert!(
            drive_from_read_at(
                &mut policy_dec,
                &mut src,
                &mut sink2,
                None,
                DriveOptions::default()
            )
            .is_err()
        );
        drop(policy_dec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);

        // Seekable
        let mut src3 = ReadAtShim(SliceReadAt::new(&kodim));
        let mut sink3 = CollectSink::new();
        assert!(
            AvifDecoderConfig::new()
                .job()
                .with_limits(limits)
                .push_decoder_from_source(&mut src3, &mut sink3, &[])
                .is_err()
        );
    }

    // Truncated / corrupt inputs at multiple cut points
    for cut in [0usize, 4, 8, 16, 40, 200, 300] {
        let slice = &kodim[..cut.min(kodim.len())];
        let mut inc = AvifDecoderConfig::new()
            .job()
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut sink = CollectSink::new();
        assert!(drive_from_slice(&mut *inc, slice, &mut sink, None, 32).is_err());

        let mut src = ReadAtShim(SliceReadAt::new(slice));
        let mut sink2 = CollectSink::new();
        assert!(
            AvifDecoderConfig::new()
                .job()
                .push_decoder_from_source(&mut src, &mut sink2, &[])
                .is_err()
        );
    }

    // Legacy `step` refused on controlled decoder
    let budget = StorageBudget::new(1024 * 1024, 256);
    let mut ctrl = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&[], budget.clone())
        .unwrap();
    let mut sink = CollectSink::new();
    match ctrl.step(Input::new(0, &kodim), &mut sink, None) {
        Err(StepError::Control(ControlError::UnhandledBoundary)) => {}
        other => panic!("expected UnhandledBoundary on legacy step, got {other:?}"),
    }
    drop(ctrl);
    assert_eq!(budget.reserved_bytes(), 0);
    assert_eq!(budget.reserved_objects(), 0);

    // Ensure AtomicBool import is exercised for cooperative cancellation check
    let tripped = AtomicBool::new(true);
    assert!(tripped.load(Ordering::Relaxed));
}

// ============================================================================
// Peer-Review Regression & Byte-Spy Tests (P0 #2, P0 #3, P1a-e, P2)
// ============================================================================

/// Encode an unsigned integer in AV1 LEB128 format.
fn encode_leb128(mut value: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
    out
}

/// Rewrite a single-item AVIF's `iloc` to split its primary item across
/// multiple extents separated by gaps inside `mdat`, with optional trailing
/// padding inside `mdat`.
fn build_multi_extent_avif(orig: &[u8], split_lens: &[usize], trailing_mdat_pad: usize) -> Vec<u8> {
    let parsed = zenavif_parse::AvifParser::from_bytes(orig).unwrap();
    let primary = parsed.primary_data().unwrap().into_owned();
    let boxes = scan_top_boxes(orig);
    let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let meta_payload = &orig[meta.payload_offset() as usize..meta.end_offset().unwrap() as usize];

    let mut chunks: Vec<&[u8]> = Vec::new();
    let mut pos_in_primary = 0usize;
    for &len in split_lens {
        let end = (pos_in_primary + len).min(primary.len());
        if end > pos_in_primary {
            chunks.push(&primary[pos_in_primary..end]);
            pos_in_primary = end;
        }
    }
    if pos_in_primary < primary.len() {
        chunks.push(&primary[pos_in_primary..]);
    }
    assert!(chunks.len() >= 2, "expected multiple extents");

    // Build mdat payload with 16-byte dummy gaps between extents.
    let gap = [0xEEu8; 16];
    let mut mdat_payload = Vec::new();
    let mut rel_extents: Vec<(u32, u32)> = Vec::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        if idx > 0 {
            mdat_payload.extend_from_slice(&gap);
        }
        let rel_off = mdat_payload.len() as u32;
        mdat_payload.extend_from_slice(chunk);
        rel_extents.push((rel_off, chunk.len() as u32));
    }
    mdat_payload.resize(mdat_payload.len() + trailing_mdat_pad, 0xFF);

    let ftyp_bytes = &orig[ftyp.offset() as usize..ftyp.end_offset().unwrap() as usize];

    // Two-pass build: compute `meta` size first so absolute `iloc` offsets match.
    let build_meta_with_mdat_base = |mdat_payload_offset: u32| -> Vec<u8> {
        let mut new_meta_payload = Vec::new();
        new_meta_payload.extend_from_slice(&meta_payload[..4]);
        let mut pos = 4usize;
        while pos + 8 <= meta_payload.len() {
            let size = u32::from_be_bytes(meta_payload[pos..pos + 4].try_into().unwrap()) as usize;
            if &meta_payload[pos + 4..pos + 8] == b"iloc" {
                let mut iloc = Vec::new();
                iloc.extend_from_slice(&[0, 0, 0, 0]); // version 0
                iloc.extend_from_slice(&[0x44, 0x00]); // offset_size=4, length_size=4, base=0
                iloc.extend_from_slice(&1u16.to_be_bytes()); // item_count = 1
                iloc.extend_from_slice(&1u16.to_be_bytes()); // item_id = 1
                iloc.extend_from_slice(&0u16.to_be_bytes()); // data_ref = 0
                iloc.extend_from_slice(&(rel_extents.len() as u16).to_be_bytes());
                for &(rel_off, len) in &rel_extents {
                    iloc.extend_from_slice(&(mdat_payload_offset + rel_off).to_be_bytes());
                    iloc.extend_from_slice(&len.to_be_bytes());
                }
                new_meta_payload.extend_from_slice(&((8 + iloc.len()) as u32).to_be_bytes());
                new_meta_payload.extend_from_slice(b"iloc");
                new_meta_payload.extend_from_slice(&iloc);
            } else {
                new_meta_payload.extend_from_slice(&meta_payload[pos..pos + size]);
            }
            pos += size;
        }
        let mut box_bytes = Vec::with_capacity(8 + new_meta_payload.len());
        box_bytes.extend_from_slice(&((8 + new_meta_payload.len()) as u32).to_be_bytes());
        box_bytes.extend_from_slice(b"meta");
        box_bytes.extend_from_slice(&new_meta_payload);
        box_bytes
    };

    let dummy_meta = build_meta_with_mdat_base(0);
    let mdat_payload_offset = (ftyp_bytes.len() + dummy_meta.len() + 8) as u32;
    let final_meta = build_meta_with_mdat_base(mdat_payload_offset);
    assert_eq!(dummy_meta.len(), final_meta.len());

    let mut out = Vec::new();
    out.extend_from_slice(ftyp_bytes);
    out.extend_from_slice(&final_meta);
    out.extend_from_slice(&((8 + mdat_payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(b"mdat");
    out.extend_from_slice(&mdat_payload);
    out
}

/// Prepend an `OBU_PADDING` OBU of `padding_bytes` before a single-item AVIF's
/// primary AV1 bitstream, updating `iloc` and `mdat`.
fn build_padded_obu_avif(orig: &[u8], padding_bytes: usize) -> Vec<u8> {
    let parsed = zenavif_parse::AvifParser::from_bytes(orig).unwrap();
    let primary = parsed.primary_data().unwrap().into_owned();
    let mut padded_primary = Vec::with_capacity(1 + 4 + padding_bytes + primary.len());
    // OBU_PADDING (type = 15 -> 0x78) | obu_has_size_field (0x02) = 0x7A.
    padded_primary.push(0x7A);
    padded_primary.extend_from_slice(&encode_leb128(padding_bytes));
    padded_primary.resize(padded_primary.len() + padding_bytes, 0x00);
    padded_primary.extend_from_slice(&primary);

    let boxes = scan_top_boxes(orig);
    let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let meta_payload = &orig[meta.payload_offset() as usize..meta.end_offset().unwrap() as usize];
    let ftyp_bytes = &orig[ftyp.offset() as usize..ftyp.end_offset().unwrap() as usize];

    let build_meta = |mdat_payload_offset: u32| -> Vec<u8> {
        let mut new_meta_payload = Vec::new();
        new_meta_payload.extend_from_slice(&meta_payload[..4]);
        let mut pos = 4usize;
        while pos + 8 <= meta_payload.len() {
            let size = u32::from_be_bytes(meta_payload[pos..pos + 4].try_into().unwrap()) as usize;
            if &meta_payload[pos + 4..pos + 8] == b"iloc" {
                let mut iloc = Vec::new();
                iloc.extend_from_slice(&[0, 0, 0, 0]);
                iloc.extend_from_slice(&[0x44, 0x00]);
                iloc.extend_from_slice(&1u16.to_be_bytes());
                iloc.extend_from_slice(&1u16.to_be_bytes());
                iloc.extend_from_slice(&0u16.to_be_bytes());
                iloc.extend_from_slice(&1u16.to_be_bytes());
                iloc.extend_from_slice(&mdat_payload_offset.to_be_bytes());
                iloc.extend_from_slice(&(padded_primary.len() as u32).to_be_bytes());
                new_meta_payload.extend_from_slice(&((8 + iloc.len()) as u32).to_be_bytes());
                new_meta_payload.extend_from_slice(b"iloc");
                new_meta_payload.extend_from_slice(&iloc);
            } else {
                new_meta_payload.extend_from_slice(&meta_payload[pos..pos + size]);
            }
            pos += size;
        }
        let mut box_bytes = Vec::with_capacity(8 + new_meta_payload.len());
        box_bytes.extend_from_slice(&((8 + new_meta_payload.len()) as u32).to_be_bytes());
        box_bytes.extend_from_slice(b"meta");
        box_bytes.extend_from_slice(&new_meta_payload);
        box_bytes
    };

    let dummy = build_meta(0);
    let mdat_payload_offset = (ftyp_bytes.len() + dummy.len() + 8) as u32;
    let final_meta = build_meta(mdat_payload_offset);
    assert_eq!(dummy.len(), final_meta.len());

    let mut out = Vec::new();
    out.extend_from_slice(ftyp_bytes);
    out.extend_from_slice(&final_meta);
    out.extend_from_slice(&((8 + padded_primary.len()) as u32).to_be_bytes());
    out.extend_from_slice(b"mdat");
    out.extend_from_slice(&padded_primary);
    out
}

/// Patch a single-item AVIF's `iloc` so its single extent claims `claimed_len`
/// bytes starting at `mdat` payload (even if `claimed_len` is far larger than EOF).
fn build_oversized_iloc_avif(orig: &[u8], claimed_len: u32) -> Vec<u8> {
    let boxes = scan_top_boxes(orig);
    let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let mdat = boxes.iter().find(|b| b.fourcc() == *b"mdat").unwrap();
    let meta_payload = &orig[meta.payload_offset() as usize..meta.end_offset().unwrap() as usize];
    let ftyp_bytes = &orig[ftyp.offset() as usize..ftyp.end_offset().unwrap() as usize];
    let mdat_bytes = &orig[mdat.offset() as usize..mdat.end_offset().unwrap() as usize];

    let build_meta = |mdat_payload_offset: u32| -> Vec<u8> {
        let mut new_meta_payload = Vec::new();
        new_meta_payload.extend_from_slice(&meta_payload[..4]);
        let mut pos = 4usize;
        while pos + 8 <= meta_payload.len() {
            let size = u32::from_be_bytes(meta_payload[pos..pos + 4].try_into().unwrap()) as usize;
            if &meta_payload[pos + 4..pos + 8] == b"iloc" {
                let mut iloc = Vec::new();
                iloc.extend_from_slice(&[0, 0, 0, 0]);
                iloc.extend_from_slice(&[0x44, 0x00]);
                iloc.extend_from_slice(&1u16.to_be_bytes());
                iloc.extend_from_slice(&1u16.to_be_bytes());
                iloc.extend_from_slice(&0u16.to_be_bytes());
                iloc.extend_from_slice(&1u16.to_be_bytes());
                iloc.extend_from_slice(&mdat_payload_offset.to_be_bytes());
                iloc.extend_from_slice(&claimed_len.to_be_bytes());
                new_meta_payload.extend_from_slice(&((8 + iloc.len()) as u32).to_be_bytes());
                new_meta_payload.extend_from_slice(b"iloc");
                new_meta_payload.extend_from_slice(&iloc);
            } else {
                new_meta_payload.extend_from_slice(&meta_payload[pos..pos + size]);
            }
            pos += size;
        }
        let mut box_bytes = Vec::with_capacity(8 + new_meta_payload.len());
        box_bytes.extend_from_slice(&((8 + new_meta_payload.len()) as u32).to_be_bytes());
        box_bytes.extend_from_slice(b"meta");
        box_bytes.extend_from_slice(&new_meta_payload);
        box_bytes
    };

    let dummy = build_meta(0);
    let mdat_payload_offset = (ftyp_bytes.len() + dummy.len() + 8) as u32;
    let final_meta = build_meta(mdat_payload_offset);
    let mut out = Vec::new();
    out.extend_from_slice(ftyp_bytes);
    out.extend_from_slice(&final_meta);
    out.extend_from_slice(mdat_bytes);
    out
}

/// Build a multi-`mdat` AVIF `[ftyp][meta][mdat1(primary)][mdat2(exif)][mdat3(alpha)][mdat4(xmp)][free]`
/// from `colors-animated-8bpc-alpha-exif-xmp.avif` where BOTH primary and Exif
/// use `extent_len == 0` (`FileRangeToEnd` bounded by their enclosing `mdat` box).
fn build_multi_mdat_file_range_to_end_avif(orig: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let boxes = scan_top_boxes(orig);
    let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let meta_payload = &orig[meta.payload_offset() as usize..meta.end_offset().unwrap() as usize];
    let ftyp_bytes = &orig[ftyp.offset() as usize..ftyp.end_offset().unwrap() as usize];

    let sparse = SparseAvifMeta::parse(
        &orig[ftyp.payload_offset() as usize..ftyp.end_offset().unwrap() as usize],
        meta_payload,
        meta.offset(),
        &zenavif_parse::DecodeConfig::default(),
        &enough::Unstoppable,
    )
    .unwrap();
    let read_loc = |loc: &zenavif_parse::ItemLocation| -> Vec<u8> {
        let mut out = Vec::new();
        for ext in loc.extents() {
            match *ext {
                ExtentSource::FileRange { offset, len } => {
                    out.extend_from_slice(&orig[offset as usize..(offset + len) as usize]);
                }
                _ => panic!("unexpected extent in fixture: {ext:?}"),
            }
        }
        out
    };
    let primary_bytes = read_loc(sparse.primary_extents());
    let alpha_bytes = read_loc(sparse.alpha_extents().unwrap());
    let exif_raw = read_loc(sparse.exif_extents().unwrap());
    let xmp_raw = read_loc(sparse.xmp_extents().unwrap());

    // Inspect original `iloc` item IDs by matching each item's first extent offset.
    let mut item_ids: Vec<(u32, Vec<u8>, bool)> = Vec::new();
    let orig_primary_off = match sparse.primary_extents().extents()[0] {
        ExtentSource::FileRange { offset, .. } => offset,
        _ => unreachable!(),
    };
    let orig_alpha_off = match sparse.alpha_extents().unwrap().extents()[0] {
        ExtentSource::FileRange { offset, .. } => offset,
        _ => unreachable!(),
    };
    let orig_exif_off = match sparse.exif_extents().unwrap().extents()[0] {
        ExtentSource::FileRange { offset, .. } => offset,
        _ => unreachable!(),
    };
    let orig_xmp_off = match sparse.xmp_extents().unwrap().extents()[0] {
        ExtentSource::FileRange { offset, .. } => offset,
        _ => unreachable!(),
    };

    // Parse item IDs from the original `iloc` box.
    let mut pos = 4usize;
    while pos + 8 <= meta_payload.len() {
        let size = u32::from_be_bytes(meta_payload[pos..pos + 4].try_into().unwrap()) as usize;
        if &meta_payload[pos + 4..pos + 8] == b"iloc" {
            let b = &meta_payload[pos + 8..pos + size];
            let version = b[0];
            let offset_size = (b[4] >> 4) as usize;
            let length_size = (b[4] & 0x0f) as usize;
            let base_offset_size = (b[5] >> 4) as usize;
            let index_size = if version == 1 || version == 2 {
                (b[5] & 0x0f) as usize
            } else {
                0
            };
            let (item_count, mut p) = if version < 2 {
                (u16::from_be_bytes([b[6], b[7]]) as usize, 8usize)
            } else {
                (
                    u32::from_be_bytes([b[6], b[7], b[8], b[9]]) as usize,
                    10usize,
                )
            };
            for _ in 0..item_count {
                let item_id = if version < 2 {
                    let v = u16::from_be_bytes([b[p], b[p + 1]]) as u32;
                    p += 2;
                    v
                } else {
                    let v = u32::from_be_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]);
                    p += 4;
                    v
                };
                if version == 1 || version == 2 {
                    p += 2;
                }
                p += 2; // data_ref
                let base = if base_offset_size > 0 {
                    let v = read_be_uint(&b[p..p + base_offset_size]);
                    p += base_offset_size;
                    v
                } else {
                    0
                };
                let ext_count = u16::from_be_bytes([b[p], b[p + 1]]) as usize;
                p += 2;
                let mut first_off = base;
                for i in 0..ext_count {
                    p += index_size;
                    let off = if offset_size > 0 {
                        let v = read_be_uint(&b[p..p + offset_size]);
                        p += offset_size;
                        v
                    } else {
                        0
                    };
                    if i == 0 {
                        first_off = base + off;
                    }
                    p += length_size;
                }
                if first_off == orig_primary_off {
                    item_ids.push((item_id, primary_bytes.clone(), true)); // FileRangeToEnd!
                } else if first_off == orig_exif_off {
                    item_ids.push((item_id, exif_raw.clone(), true)); // FileRangeToEnd!
                } else if first_off == orig_alpha_off {
                    item_ids.push((item_id, alpha_bytes.clone(), false));
                } else if first_off == orig_xmp_off {
                    item_ids.push((item_id, xmp_raw.clone(), false));
                }
            }
            break;
        }
        pos += size;
    }
    assert_eq!(item_ids.len(), 4, "expected primary, alpha, exif, xmp");

    let build_meta = |mdat_offsets: &[u32]| -> Vec<u8> {
        let mut new_meta_payload = Vec::new();
        new_meta_payload.extend_from_slice(&meta_payload[..4]);
        let mut pos = 4usize;
        while pos + 8 <= meta_payload.len() {
            let size = u32::from_be_bytes(meta_payload[pos..pos + 4].try_into().unwrap()) as usize;
            if &meta_payload[pos + 4..pos + 8] == b"iloc" {
                let mut iloc = Vec::new();
                iloc.extend_from_slice(&[0, 0, 0, 0]);
                iloc.extend_from_slice(&[0x44, 0x00]); // offset_size=4, length_size=4
                iloc.extend_from_slice(&(item_ids.len() as u16).to_be_bytes());
                for ((item_id, payload, use_zero_len), &mdat_off) in
                    item_ids.iter().zip(mdat_offsets.iter())
                {
                    iloc.extend_from_slice(&(*item_id as u16).to_be_bytes());
                    iloc.extend_from_slice(&0u16.to_be_bytes());
                    iloc.extend_from_slice(&1u16.to_be_bytes());
                    iloc.extend_from_slice(&mdat_off.to_be_bytes());
                    let stored_len = if *use_zero_len {
                        0u32
                    } else {
                        payload.len() as u32
                    };
                    iloc.extend_from_slice(&stored_len.to_be_bytes());
                }
                new_meta_payload.extend_from_slice(&((8 + iloc.len()) as u32).to_be_bytes());
                new_meta_payload.extend_from_slice(b"iloc");
                new_meta_payload.extend_from_slice(&iloc);
            } else {
                new_meta_payload.extend_from_slice(&meta_payload[pos..pos + size]);
            }
            pos += size;
        }
        let mut box_bytes = Vec::with_capacity(8 + new_meta_payload.len());
        box_bytes.extend_from_slice(&((8 + new_meta_payload.len()) as u32).to_be_bytes());
        box_bytes.extend_from_slice(b"meta");
        box_bytes.extend_from_slice(&new_meta_payload);
        box_bytes
    };

    let dummy = build_meta(&[0; 4]);
    let mut cur = (ftyp_bytes.len() + dummy.len()) as u32;
    let mut mdat_payload_offsets = Vec::new();
    for (_, payload, _) in &item_ids {
        mdat_payload_offsets.push(cur + 8);
        cur += 8 + payload.len() as u32;
    }
    let final_meta = build_meta(&mdat_payload_offsets);
    assert_eq!(dummy.len(), final_meta.len());

    let mut out = Vec::new();
    out.extend_from_slice(ftyp_bytes);
    out.extend_from_slice(&final_meta);
    for (_, payload, _) in &item_ids {
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(payload);
    }
    // Trailing `free` box to prove `FileRangeToEnd` stops at enclosing `mdat` end!
    out.extend_from_slice(&(8u32 + 128).to_be_bytes());
    out.extend_from_slice(b"free");
    out.resize(out.len() + 128, 0xFE);

    // Strip the 4-byte Exif TIFF header offset to get expected decoded EXIF bytes.
    let expected_exif = zenavif_parse::AvifParser::from_bytes(orig)
        .unwrap()
        .exif()
        .unwrap()
        .unwrap()
        .into_owned();
    (out, expected_exif)
}

#[test]
fn bounded_sps_peek_multi_extent_and_long_padding_never_reads_full_mdat() {
    let orig = std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap();
    let (ref_w, ref_h, ref_fmt, ref_bytes) =
        decode_oneshot(&|| AvifDecoderConfig::new().job(), &orig, &[]);

    // Case A: Multi-extent untagged AVIF (3 extents: 4B + 12B + remainder, + 16 KiB trailing mdat pad).
    // ControlledStepper must parse SPS across multiple extents within <= 64B,
    // NEVER touch the trailing 16 KiB pad before adoption, and decode bit-identically.
    {
        let multi = build_multi_extent_avif(&orig, &[4, 12], 16_384);
        let boxes = scan_top_boxes(&multi);
        let mdat = boxes.iter().find(|b| b.fourcc() == *b"mdat").unwrap();
        let mdat_end = mdat.end_offset().unwrap();
        let trailing_pad = (mdat_end - 16_384)..mdat_end;

        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let (mut spy, log) = SpyReadAt::new(multi.clone());
        let mut sink = CountingSink::new();
        let mut stepper = ControlledStepper::new(dec, &mut sink);
        let mut cursor = ReadAtCursor::new(DriveOptions::default());

        let mut saw_provisional = false;
        let mut saw_final = false;
        loop {
            match cursor.next(&mut spy, &mut stepper, None).unwrap() {
                Yield::Output(ControlledEvent::Suspended(b)) => {
                    assert_eq!(stepper.sink().total_calls(), 0);
                    match b.facts().state {
                        InterpretationState::Provisional => {
                            saw_provisional = true;
                            stepper
                                .resume(b.id(), BoundaryAction::ContinueReading, None)
                                .unwrap();
                        }
                        InterpretationState::Final => {
                            saw_final = true;
                            assert_eq!(
                                b.facts().unavailable,
                                None,
                                "multi-extent SPS within 64B must resolve cleanly"
                            );
                            assert_eq!(
                                log.bytes_overlapping(trailing_pad.clone()),
                                0,
                                "must not read trailing mdat bytes before adoption"
                            );
                            let mdat_read = log.bytes_overlapping(mdat.payload_offset()..mdat_end);
                            assert!(
                                mdat_read <= 64,
                                "multi-extent SPS peek read {mdat_read} bytes (> 64)"
                            );
                            stepper
                                .resume(b.id(), BoundaryAction::AdoptInterpretation, None)
                                .unwrap();
                        }
                        other => panic!("unexpected state {other:?}"),
                    }
                }
                Yield::Output(ControlledEvent::Decode(_)) => continue,
                Yield::Finished(ControlledEvent::Decode(Event::Done(info))) => {
                    assert_eq!((info.width, info.height), (ref_w, ref_h));
                    break;
                }
                other => panic!("unexpected yield {other:?}"),
            }
        }
        assert!(saw_provisional && saw_final);
        assert_eq!(stepper.sink().inner.pixel_format(), Some(ref_fmt.clone()));
        assert_eq!(stepper.sink().inner.bytes(), ref_bytes.as_slice());
        drop(stepper);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }

    // Case B: Untagged AVIF with 12 KiB leading OBU_PADDING before the AV1
    // sequence header (> 4 KiB bounded peek cap).
    // ControlledStepper MUST cap pre-adoption reads at <= 4096 bytes of mdat,
    // NEVER read bytes [4096..end] of mdat, perform 0 sink calls, emit
    // `InterpretationUnavailable::IncompleteColorMetadata`, and release 100%
    // of StorageBudget on decline.
    {
        let padded = build_padded_obu_avif(&orig, 12_288);
        let boxes = scan_top_boxes(&padded);
        let mdat = boxes.iter().find(|b| b.fourcc() == *b"mdat").unwrap();
        let mdat_payload = mdat.payload_offset()..mdat.end_offset().unwrap();
        let forbidden_tail = (mdat_payload.start + 4096)..mdat_payload.end;
        assert!(forbidden_tail.start < forbidden_tail.end);

        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let (mut spy, log) = SpyReadAt::new(padded.clone());
        let mut sink = CountingSink::new();
        let mut stepper = ControlledStepper::new(dec, &mut sink);
        let mut cursor = ReadAtCursor::new(DriveOptions::default());

        let mut saw_provisional = false;
        let final_boundary = loop {
            match cursor.next(&mut spy, &mut stepper, None).unwrap() {
                Yield::Output(ControlledEvent::Suspended(b)) => {
                    assert_eq!(stepper.sink().total_calls(), 0);
                    match b.facts().state {
                        InterpretationState::Provisional => {
                            saw_provisional = true;
                            assert_eq!(log.bytes_overlapping(mdat_payload.clone()), 0);
                            stepper
                                .resume(b.id(), BoundaryAction::ContinueReading, None)
                                .unwrap();
                        }
                        InterpretationState::Unavailable => break b,
                        other => panic!("unexpected state {other:?}"),
                    }
                }
                Yield::Output(ControlledEvent::Decode(_)) => continue,
                other => panic!("unexpected yield {other:?}"),
            }
        };

        assert!(saw_provisional);
        assert_eq!(
            final_boundary.facts().unavailable,
            Some(InterpretationUnavailable::IncompleteColorMetadata),
            "unparseable >4 KiB prefix must report IncompleteColorMetadata"
        );
        assert_eq!(
            stepper.sink().total_calls(),
            0,
            "sink must remain untouched through IncompleteColorMetadata refusal"
        );
        assert_eq!(
            log.bytes_overlapping(forbidden_tail.clone()),
            0,
            "pre-adoption peek read {} bytes past 4096-byte cap!",
            log.bytes_overlapping(forbidden_tail)
        );
        let total_mdat_read = log.bytes_overlapping(mdat_payload.clone());
        assert!(
            total_mdat_read <= 4096,
            "pre-adoption peek read {total_mdat_read} bytes of mdat (> 4096)"
        );

        // Decline -> 100% budget release.
        drop(stepper);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);

        // IncrementalDecode must ALSO cap HeaderReady peek at <= 4096 bytes of mdat!
        let mut inc = AvifDecoderConfig::new()
            .job()
            .dyn_incremental_decoder(&[])
            .unwrap();
        let (mut spy2, log2) = SpyReadAt::new(padded.clone());
        let mut sink2 = CollectSink::new();
        let mut scratch = Vec::new();
        let mut input = Input::empty();
        loop {
            let p = inc.step(input, &mut sink2, None).unwrap();
            match p.event {
                Event::Metadata(u) if u.is_header_ready() => break,
                Event::Need => match inc.requested()[0] {
                    zencodec::decode::InputRequest::Range(r) => {
                        scratch.resize(r.length as usize, 0);
                        spy2.read_exact_at(r.offset, &mut scratch).unwrap();
                        input = Input::new(r.offset, &scratch);
                    }
                    zencodec::decode::InputRequest::Len => {
                        input = Input::empty().with_total_len(padded.len() as u64);
                    }
                    other => panic!("unexpected request {other:?}"),
                },
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert_eq!(
            log2.bytes_overlapping((mdat_payload.start + 4096)..mdat_payload.end),
            0,
            "IncrementalDecode HeaderReady read past 4096-byte cap"
        );
    }
}

#[test]
fn idat_inline_items_admitted_through_storage_budget() {
    let kodim = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
    let (_, _, ref_fmt, ref_bytes) =
        decode_oneshot(&|| AvifDecoderConfig::new().job(), &kodim, &[]);
    // Build an `idat`-inline AVIF with 8 KiB leading padding inside `idat`.
    let idat_avif = build_idat_inline_avif_with_padding(&kodim, 8192);

    // 1. Tight byte budget (above coroutine fixed scratch overhead, smaller than
    //    `meta` containing 8 KiB padded `idat`) fails BEFORE allocating `meta`, 0/0 leaked.
    {
        let tight_budget = StorageBudget::new(16 * 1024, 64);
        let dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], tight_budget.clone())
            .unwrap();
        let mut policy_dec = PolicyDecoder::new(dec, PolicySet::new());
        let mut src = SliceReadAt::new(&idat_avif);
        let mut sink = CountingSink::new();
        let err = drive_from_read_at(
            &mut policy_dec,
            &mut src,
            &mut sink,
            None,
            DriveOptions::default(),
        )
        .unwrap_err();
        assert!(
            format!("{err:?}").contains("Storage(Bytes"),
            "expected Storage(Bytes) budget error on oversized idat meta, got: {err:?}"
        );
        assert_eq!(sink.total_calls(), 0);
        drop(policy_dec);
        assert_eq!(tight_budget.reserved_bytes(), 0);
        assert_eq!(tight_budget.reserved_objects(), 0);
    }

    // 2. Reach `Final` suspension: ZERO container/idat bytes remain retained in
    //    `StorageBudget` above the coroutine's fixed baseline. Then consume budget
    //    bytes before `AdoptInterpretation` so admitting the `idat` primary item
    //    fails BEFORE allocation!
    {
        let budget = StorageBudget::new(128 * 1024, 64);
        let dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let baseline_bytes = budget.reserved_bytes();
        let baseline_objects = budget.reserved_objects();
        let mut src = SliceReadAt::new(&idat_avif);
        let mut sink = CountingSink::new();
        let mut stepper = ControlledStepper::new(dec, &mut sink);
        let mut cursor = ReadAtCursor::new(DriveOptions::default());

        let boundary = loop {
            match cursor.next(&mut src, &mut stepper, None).unwrap() {
                Yield::Output(ControlledEvent::Suspended(b)) => break b,
                Yield::Output(ControlledEvent::Decode(Event::Metadata(_))) => continue,
                other => panic!("unexpected event {other:?}"),
            }
        };
        assert_eq!(boundary.facts().state, InterpretationState::Final);
        assert_eq!(
            budget.reserved_bytes(),
            baseline_bytes,
            "idat/meta bytes must be released before Final suspension"
        );
        assert_eq!(budget.reserved_objects(), baseline_objects);

        // Leave only 512 bytes in `budget` (far smaller than kodim03's primary idat item).
        let remaining = 128 * 1024 - budget.reserved_bytes();
        let _pin = budget.bytes(remaining - 512).unwrap();
        stepper
            .resume(boundary.id(), BoundaryAction::AdoptInterpretation, None)
            .unwrap();
        let err = loop {
            match cursor.next(&mut src, &mut stepper, None) {
                Ok(Yield::Output(_)) => continue,
                Ok(Yield::Finished(_)) => panic!("expected BudgetError on idat item admission"),
                Err(e) => break e,
            }
        };
        assert!(
            format!("{err:?}").contains("Storage(Bytes"),
            "expected Storage(Bytes) budget error admitting idat item, got: {err:?}"
        );
        assert_eq!(stepper.sink().total_calls(), 0);
        drop(stepper);
        drop(_pin);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }

    // 3. Exhaust object slots before `AdoptInterpretation` -> idat admission fails.
    {
        let budget = StorageBudget::new(128 * 1024, 16);
        let dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut src = SliceReadAt::new(&idat_avif);
        let mut sink = CountingSink::new();
        let mut stepper = ControlledStepper::new(dec, &mut sink);
        let mut cursor = ReadAtCursor::new(DriveOptions::default());

        let boundary = loop {
            match cursor.next(&mut src, &mut stepper, None).unwrap() {
                Yield::Output(ControlledEvent::Suspended(b)) => break b,
                Yield::Output(ControlledEvent::Decode(Event::Metadata(_))) => continue,
                other => panic!("unexpected event {other:?}"),
            }
        };
        let mut pins = Vec::new();
        while let Ok(b) = budget.bytes(1) {
            pins.push(b);
        }
        assert!(!pins.is_empty());
        stepper
            .resume(boundary.id(), BoundaryAction::AdoptInterpretation, None)
            .unwrap();
        let res = loop {
            match cursor.next(&mut src, &mut stepper, None) {
                Ok(Yield::Output(_)) => continue,
                Ok(Yield::Finished(_)) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        let err = res.expect_err("expected Storage(Objects) on exhausted object slots");
        assert!(
            format!("{err:?}").contains("Storage(Objects"),
            "expected Storage(Objects) admitting idat item, got: {err:?}"
        );
        assert_eq!(stepper.sink().total_calls(), 0);
        drop(stepper);
        drop(pins);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }

    // 4. Sufficient budget -> bit-exact parity and 0/0 budget release.
    {
        let budget = StorageBudget::new(256 * 1024, 64);
        let dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut policy_dec = PolicyDecoder::new(dec, PolicySet::new());
        let mut src = SliceReadAt::new(&idat_avif);
        let mut sink = CollectSink::new();
        let _ = drive_from_read_at(
            &mut policy_dec,
            &mut src,
            &mut sink,
            None,
            DriveOptions::default(),
        )
        .unwrap();
        assert_eq!(sink.pixel_format(), Some(ref_fmt));
        assert_eq!(sink.bytes(), ref_bytes.as_slice());
        drop(policy_dec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }
}

fn build_synthetic_colr_grid_with_transforms(
    rows: u8,
    cols: u8,
    out_w: u16,
    out_h: u16,
    irot_quarter: Option<u8>,
    imir_axis: Option<u8>,
    clap: Option<(u32, u32, i32, i32)>,
) -> Vec<u8> {
    let base = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
    let sparse = parse_sparse_bytes(&base);
    let tile_payload = match sparse.primary_extents().extents()[0] {
        ExtentSource::FileRange { offset, len } => {
            base[offset as usize..(offset + len) as usize].to_vec()
        }
        _ => panic!("expected FileRange primary"),
    };
    let tile_ispe = sparse.spatial_extents().unwrap();
    let dimg_tile_count = usize::from(rows) * usize::from(cols);

    fn mk_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }
    fn mk_full(fourcc: &[u8; 4], v: u8, f: [u8; 3], payload: &[u8]) -> Vec<u8> {
        let mut p = Vec::with_capacity(4 + payload.len());
        p.push(v);
        p.extend_from_slice(&f);
        p.extend_from_slice(payload);
        mk_box(fourcc, &p)
    }

    let ftyp = mk_box(b"ftyp", b"avif\0\0\0\0avifmif1");
    let hdlr = mk_full(
        b"hdlr",
        0,
        [0; 3],
        &[
            0, 0, 0, 0, b'p', b'i', b'c', b't', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    );
    let pitm = mk_full(b"pitm", 0, [0; 3], &1u16.to_be_bytes());

    let mut iinf_p = Vec::new();
    iinf_p.extend_from_slice(&((1 + dimg_tile_count) as u16).to_be_bytes());
    iinf_p.extend_from_slice(&mk_full(
        b"infe",
        2,
        [0; 3],
        &[0, 1, 0, 0, b'g', b'r', b'i', b'd', 0],
    ));
    for idx in 0..dimg_tile_count {
        let id = (2 + idx) as u16;
        let mut p = Vec::new();
        p.extend_from_slice(&id.to_be_bytes());
        p.extend_from_slice(&[0, 0, b'a', b'v', b'0', b'1', 0]);
        iinf_p.extend_from_slice(&mk_full(b"infe", 2, [0; 3], &p));
    }
    let iinf = mk_full(b"iinf", 0, [0; 3], &iinf_p);

    let mut dimg_p = Vec::new();
    dimg_p.extend_from_slice(&1u16.to_be_bytes());
    dimg_p.extend_from_slice(&(dimg_tile_count as u16).to_be_bytes());
    for idx in 0..dimg_tile_count {
        dimg_p.extend_from_slice(&((2 + idx) as u16).to_be_bytes());
    }
    let iref = mk_full(b"iref", 0, [0; 3], &mk_box(b"dimg", &dimg_p));

    let ispe_grid = mk_full(
        b"ispe",
        0,
        [0; 3],
        &[
            u32::from(out_w).to_be_bytes(),
            u32::from(out_h).to_be_bytes(),
        ]
        .concat(),
    );
    let ispe_tile = mk_full(
        b"ispe",
        0,
        [0; 3],
        &[
            tile_ispe.width.to_be_bytes(),
            tile_ispe.height.to_be_bytes(),
        ]
        .concat(),
    );
    let av1c = mk_box(b"av1C", &[0x81, 0x00, 0x0c, 0x00]);
    let colr = mk_box(b"colr", &[b'n', b'c', b'l', b'x', 0, 1, 0, 13, 0, 1, 0]);

    let mut props = vec![ispe_grid, ispe_tile, av1c, colr];
    let mut item1_assocs: Vec<u8> = vec![0x81, 0x04];
    if let Some((cw, ch, xoff, yoff)) = clap {
        let mut clap_p = Vec::with_capacity(32);
        for v in [cw, 1, ch, 1] {
            clap_p.extend_from_slice(&v.to_be_bytes());
        }
        clap_p.extend_from_slice(&xoff.to_be_bytes());
        clap_p.extend_from_slice(&1u32.to_be_bytes());
        clap_p.extend_from_slice(&yoff.to_be_bytes());
        clap_p.extend_from_slice(&1u32.to_be_bytes());
        props.push(mk_box(b"clap", &clap_p));
        item1_assocs.push(0x80 | (props.len() as u8));
    }
    if let Some(q) = irot_quarter {
        props.push(mk_box(b"irot", &[q & 3]));
        item1_assocs.push(0x80 | (props.len() as u8));
    }
    if let Some(ax) = imir_axis {
        props.push(mk_box(b"imir", &[ax & 1]));
        item1_assocs.push(0x80 | (props.len() as u8));
    }

    let ipco = mk_box(b"ipco", &props.concat());

    let mut ipma_p = Vec::new();
    ipma_p.extend_from_slice(&((1 + dimg_tile_count) as u32).to_be_bytes());
    ipma_p.extend_from_slice(&1u16.to_be_bytes());
    ipma_p.push(item1_assocs.len() as u8);
    ipma_p.extend_from_slice(&item1_assocs);
    for idx in 0..dimg_tile_count {
        let id = (2 + idx) as u16;
        ipma_p.extend_from_slice(&id.to_be_bytes());
        ipma_p.extend_from_slice(&[3, 0x82, 0x83, 0x04]);
    }
    let ipma = mk_full(b"ipma", 0, [0; 3], &ipma_p);
    let iprp = mk_box(b"iprp", &[ipco, ipma].concat());

    let mut idat_p = vec![0, 0, rows - 1, cols - 1];
    idat_p.extend_from_slice(&out_w.to_be_bytes());
    idat_p.extend_from_slice(&out_h.to_be_bytes());
    let idat = mk_box(b"idat", &idat_p);

    let build_meta = |mdat_off: u32| -> Vec<u8> {
        let mut iloc_p = Vec::new();
        iloc_p.extend_from_slice(&[0x44, 0x00]);
        iloc_p.extend_from_slice(&((1 + dimg_tile_count) as u16).to_be_bytes());
        iloc_p.extend_from_slice(&1u16.to_be_bytes());
        iloc_p.extend_from_slice(&1u16.to_be_bytes());
        iloc_p.extend_from_slice(&0u16.to_be_bytes());
        iloc_p.extend_from_slice(&1u16.to_be_bytes());
        iloc_p.extend_from_slice(&0u32.to_be_bytes());
        iloc_p.extend_from_slice(&8u32.to_be_bytes());
        for idx in 0..dimg_tile_count {
            let id = (2 + idx) as u16;
            iloc_p.extend_from_slice(&id.to_be_bytes());
            iloc_p.extend_from_slice(&0u16.to_be_bytes());
            iloc_p.extend_from_slice(&0u16.to_be_bytes());
            iloc_p.extend_from_slice(&1u16.to_be_bytes());
            // Give each tile a slightly distinct payload slice if possible, or same tile at distinct offsets
            iloc_p.extend_from_slice(
                &((mdat_off as usize + idx * tile_payload.len()) as u32).to_be_bytes(),
            );
            iloc_p.extend_from_slice(&(tile_payload.len() as u32).to_be_bytes());
        }
        let iloc = mk_full(b"iloc", 1, [0; 3], &iloc_p);
        let meta_body = [
            hdlr.clone(),
            pitm.clone(),
            iloc,
            iinf.clone(),
            iref.clone(),
            iprp.clone(),
            idat.clone(),
        ]
        .concat();
        mk_full(b"meta", 0, [0; 3], &meta_body)
    };
    let meta0 = build_meta(0);
    let mdat_payload_off = (ftyp.len() + meta0.len() + 8) as u32;
    let meta = build_meta(mdat_payload_off);
    let mdat_body = tile_payload.repeat(dimg_tile_count);
    let mdat = mk_box(b"mdat", &mdat_body);
    [ftyp, meta, mdat].concat()
}

#[cfg(feature = "zenav1-aom")]
fn build_synthetic_colr_grid_avif(rows: u8, cols: u8, out_w: u16, out_h: u16) -> Vec<u8> {
    build_synthetic_colr_grid_with_transforms(rows, cols, out_w, out_h, None, None, None)
}

#[test]
fn crop_hint_grid_culls_tiles_and_preserves_canvas_parity() {
    // 3x3 grid of kodim03 tiles (each 768x512 -> 2304x1536 coded canvas).
    // Include clap + irot=1 (90 CCW) + imir=1 so inverse orientation + clap offset are exercised!
    let data = build_synthetic_colr_grid_with_transforms(
        3,
        3,
        2304,
        1536,
        Some(1),
        Some(1),
        // clap: crop 2000x1200 shifted by (+52, +68) -> x = (2304-2000)/2 + 52 = 204, y = (1536-1200)/2 + 68 = 236
        Some((2000, 1200, 52, 68)),
    );
    // Test both OrientationHint::Preserve (stored 2000x1200) and Correct (baked Transverse -> 1200x2000).
    // `with_crop_hint` is always in source coordinates (2000x1200); under `Correct`,
    // source [1500..1700) x [800..1050) lands at display [150..400) x [300..500).
    for (orientation, rect, out_rect) in [
        (
            OrientationHint::Preserve,
            zenpixels::PixelRect::new(100, 100, 200, 150),
            zenpixels::PixelRect::new(100, 100, 200, 150),
        ),
        (
            OrientationHint::Correct,
            zenpixels::PixelRect::new(1500, 800, 200, 250),
            zenpixels::PixelRect::new(150, 300, 250, 200),
        ),
    ] {
        // Full reference decode (no crop_hint)
        let full = AvifDecoderConfig::new()
            .job()
            .with_orientation(orientation)
            .decoder(Cow::Borrowed(&data), &[])
            .unwrap()
            .decode()
            .unwrap()
            .into_buffer();
        let (full_w, full_h) = (full.width(), full.height());

        // 1. Seekable full (unculled) vs culled (with_crop_hint) read byte count
        let (spy_full, log_full) = SpyReadAt::new(data.clone());
        let mut shim_full = ReadAtShim(spy_full);
        let mut sink_full = CollectSink::new();
        AvifDecoderConfig::new()
            .job()
            .with_orientation(orientation)
            .push_decoder_from_source(&mut shim_full, &mut sink_full, &[])
            .unwrap();

        let (spy_culled, log_culled) = SpyReadAt::new(data.clone());
        let mut shim_culled = ReadAtShim(spy_culled);
        let mut sink_culled = CollectSink::new();
        let culled_info = AvifDecoderConfig::new()
            .job()
            .with_orientation(orientation)
            .with_crop_hint(rect)
            .push_decoder_from_source(&mut shim_culled, &mut sink_culled, &[])
            .unwrap();

        assert_eq!(
            (culled_info.width, culled_info.height),
            (full_w, full_h),
            "{orientation:?}: seekable crop_hint must preserve exact full canvas"
        );
        assert!(
            log_culled.total_bytes() * 2 < log_full.total_bytes(),
            "{orientation:?}: expected culled seekable read ({}) << full read ({})",
            log_culled.total_bytes(),
            log_full.total_bytes()
        );

        let bpp = full.format().layout().bytes_per_pixel();
        let culled_bytes = sink_culled.bytes();
        let full_view = full.as_view();
        for y in out_rect.y..out_rect.y + out_rect.height {
            let full_row = full_view.row(y);
            let off = y as usize * full_w as usize * bpp;
            let row_slice = &culled_bytes[off..off + full_w as usize * bpp];
            let x0 = out_rect.x as usize * bpp;
            let x1 = (out_rect.x + out_rect.width) as usize * bpp;
            assert_eq!(
                &row_slice[x0..x1],
                &full_row[x0..x1],
                "{orientation:?}: 0-bit pixel parity mismatch inside crop_hint at y={y}"
            );
        }

        // 2. Coroutine IncrementalDecode with crop_hint
        let mut inc_dec = AvifDecoderConfig::new()
            .job()
            .with_orientation(orientation)
            .with_crop_hint(rect)
            .dyn_incremental_decoder(&[])
            .unwrap();
        let (spy_inc, log_inc) = SpyReadAt::new(data.clone());
        let mut src_inc = spy_inc;
        let mut sink_inc = CollectSink::new();
        let (inc_info, _) = drive_from_read_at(
            &mut *inc_dec,
            &mut src_inc,
            &mut sink_inc,
            None,
            DriveOptions::default(),
        )
        .unwrap();
        assert_eq!((inc_info.width, inc_info.height), (full_w, full_h));
        assert!(
            log_inc.total_bytes() * 2 < log_full.total_bytes(),
            "{orientation:?}: expected culled incremental read ({}) << full ({})",
            log_inc.total_bytes(),
            log_full.total_bytes()
        );
        assert_eq!(
            sink_inc.bytes(),
            culled_bytes,
            "{orientation:?}: incremental crop_hint output matches seekable"
        );

        // 3. ControlledIncrementalDecode with crop_hint
        let budget = StorageBudget::new(64 * 1024 * 1024, 256);
        let ctrl_dec = AvifDecoderConfig::new()
            .job()
            .with_orientation(orientation)
            .with_crop_hint(rect)
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut policy_dec = PolicyDecoder::new(ctrl_dec, PolicySet::new());
        let (spy_ctrl, log_ctrl) = SpyReadAt::new(data.clone());
        let mut src_ctrl = spy_ctrl;
        let mut sink_ctrl = CollectSink::new();
        let (ctrl_info, _) = drive_from_read_at(
            &mut policy_dec,
            &mut src_ctrl,
            &mut sink_ctrl,
            None,
            DriveOptions::default(),
        )
        .unwrap();
        assert_eq!((ctrl_info.width, ctrl_info.height), (full_w, full_h));
        assert!(
            log_ctrl.total_bytes() * 2 < log_full.total_bytes(),
            "{orientation:?}: expected culled controlled read ({}) << full ({})",
            log_ctrl.total_bytes(),
            log_full.total_bytes()
        );
        assert_eq!(
            sink_ctrl.bytes(),
            culled_bytes,
            "{orientation:?}: controlled crop_hint output matches seekable"
        );
        drop(policy_dec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }
}
#[cfg(feature = "zenav1-aom")]
#[test]
fn zenav1_aom_backend_six_path_parity_matches_rav1d_safe() {
    let synthetic_grid = build_synthetic_colr_grid_avif(2, 2, 700, 600);
    let gray16_pref = [PixelFormat::GRAY16_SRGB];
    let mut owned_cases: Vec<(&str, Vec<u8>, &[PixelFormat], OrientationHint)> = vec![
        (
            "aom_kodim03_preserve",
            std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap(),
            &[],
            OrientationHint::Preserve,
        ),
        (
            "aom_clap_irot_imir_preserve",
            std::fs::read("tests/vectors/libavif/clap_irot_imir_non_essential.avif").unwrap(),
            &[],
            OrientationHint::Preserve,
        ),
        (
            "aom_clap_irot_imir_correct",
            std::fs::read("tests/vectors/libavif/clap_irot_imir_non_essential.avif").unwrap(),
            &[],
            OrientationHint::Correct,
        ),
        (
            "aom_mono_10b_gray",
            std::fs::read("tests/vectors/zenavif/mono_gradient_10b_full.avif").unwrap(),
            &gray16_pref,
            OrientationHint::Preserve,
        ),
        (
            "aom_alpha_exif_xmp",
            std::fs::read("zenavif-parse/tests/colors-animated-8bpc-alpha-exif-xmp.avif").unwrap(),
            &[],
            OrientationHint::Preserve,
        ),
        (
            "aom_synthetic_grid_preserve",
            synthetic_grid.clone(),
            &[],
            OrientationHint::Preserve,
        ),
        (
            "aom_synthetic_grid_correct",
            synthetic_grid,
            &[],
            OrientationHint::Correct,
        ),
    ];

    for (label, data, preferred, orientation) in owned_cases.drain(..) {
        // 1. All 6 paths on Zenav1Aom match each other byte-for-byte.
        assert_six_path_parity(label, &data, preferred, || {
            let mut cfg = AvifDecoderConfig::new();
            *cfg.inner_mut() = cfg
                .inner()
                .clone()
                .decode_backend(zenavif::DecodeBackend::Zenav1Aom);
            cfg.job().with_orientation(orientation)
        });

        // 2. Zenav1Aom buffered decode matches Rav1dSafe buffered decode 0-bit identically.
        let rav = AvifDecoderConfig::new()
            .job()
            .with_orientation(orientation)
            .decoder(Cow::Borrowed(&data), preferred)
            .unwrap()
            .decode()
            .unwrap()
            .into_buffer();
        let mut aom_cfg = AvifDecoderConfig::new();
        *aom_cfg.inner_mut() = aom_cfg
            .inner()
            .clone()
            .decode_backend(zenavif::DecodeBackend::Zenav1Aom);
        let aom = aom_cfg
            .job()
            .with_orientation(orientation)
            .decoder(Cow::Borrowed(&data), preferred)
            .unwrap()
            .decode()
            .unwrap()
            .into_buffer();
        assert_eq!(rav.format(), aom.format(), "{label}: backend fmt parity");
        assert_eq!(
            (rav.width(), rav.height()),
            (aom.width(), aom.height()),
            "{label}: backend dims parity"
        );
        assert_eq!(
            rav.as_view().to_contiguous_bytes().unwrap(),
            aom.as_view().to_contiguous_bytes().unwrap(),
            "{label}: 0-bit pixel parity Rav1dSafe vs Zenav1Aom"
        );
    }
}

#[cfg(feature = "unsafe-asm")]
#[test]
fn unsupported_rav1d_ffi_backend_refused_before_io_and_sink() {
    let kodim = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
    let make_cfg = || {
        let mut cfg = AvifDecoderConfig::new();
        *cfg.inner_mut() = cfg
            .inner()
            .clone()
            .decode_backend(zenavif::DecodeBackend::Rav1dFfi);
        cfg
    };

    assert!(make_cfg().job().dyn_incremental_decoder(&[]).is_err());
    let budget = StorageBudget::new(1024 * 1024, 64);
    assert!(
        make_cfg()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .is_err()
    );
    assert_eq!(budget.reserved_bytes(), 0);
    assert_eq!(budget.reserved_objects(), 0);

    let (spy, log) = SpyReadAt::new(kodim);
    let mut shim = ReadAtShim(spy);
    let mut sink = CountingSink::new();
    assert!(
        make_cfg()
            .job()
            .push_decoder_from_source(&mut shim, &mut sink, &[])
            .is_err()
    );
    assert_eq!(log.total_bytes(), 0);
    assert_eq!(sink.total_calls(), 0);
}

/// Custom `ReadAt` that hides `len_hint()` (`None`) while reporting the true
/// length via `len()`, plus recording all read byte ranges.
struct NoHintSpyReadAt {
    data: Vec<u8>,
    log: ReadLog,
}

impl ReadAt for NoHintSpyReadAt {
    type Error = SourceError;

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(SourceError::UnexpectedEof {
                offset,
                len: buf.len() as u64,
                total: Some(self.data.len() as u64),
            })?;
        if end > self.data.len() as u64 {
            return Err(SourceError::UnexpectedEof {
                offset,
                len: buf.len() as u64,
                total: Some(self.data.len() as u64),
            });
        }
        self.log.record(offset, buf.len());
        buf.copy_from_slice(&self.data[offset as usize..end as usize]);
        Ok(())
    }

    fn len(&mut self) -> Result<u64, Self::Error> {
        Ok(self.data.len() as u64)
    }

    fn len_hint(&self) -> Option<u64> {
        None
    }
}

#[test]
fn known_eof_bounds_checked_before_allocation_and_max_input_bytes_without_len_hint() {
    // 1. Oversized `iloc` claiming 512 MiB past a ~300-byte file with tight
    //    64 KiB `max_memory` / `StorageBudget` must fail with UnexpectedEof
    //    (NOT OOM / ResourceLimit / BudgetError) across all 3 paths!
    let tiny = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let bad = build_oversized_iloc_avif(&tiny, 512 * 1024 * 1024);
    let tight_limits = ResourceLimits::none().with_max_memory(64 * 1024);

    // Seekable
    {
        let mut src = ReadAtShim(SliceReadAt::new(&bad));
        let mut sink = CountingSink::new();
        let err = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_limits)
            .push_decoder_from_source(&mut src, &mut sink, &[])
            .unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("UnexpectedEof") || msg.contains("EOF"),
            "seekable should fail with EOF before allocation, got: {msg}"
        );
        assert_eq!(sink.total_calls(), 0);
    }

    // Incremental (`drive_from_read_at` supplies `total_len` on `Input`)
    {
        let mut dec = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_limits)
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut src = SliceReadAt::new(&bad);
        let mut sink = CountingSink::new();
        let err = drive_from_read_at(
            &mut *dec,
            &mut src,
            &mut sink,
            None,
            DriveOptions::default(),
        )
        .unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("UnexpectedEof") || msg.contains("EOF"),
            "incremental should fail with EOF before allocation, got: {msg}"
        );
        assert_eq!(sink.total_calls(), 0);
    }

    // Controlled (`PolicyDecoder` + tight 64 KiB `StorageBudget`)
    {
        let budget = StorageBudget::new(64 * 1024, 64);
        let dec = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_limits)
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut policy_dec = PolicyDecoder::new(dec, PolicySet::new());
        let mut src = SliceReadAt::new(&bad);
        let mut sink = CountingSink::new();
        let err = drive_from_read_at(
            &mut policy_dec,
            &mut src,
            &mut sink,
            None,
            DriveOptions::default(),
        )
        .unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("UnexpectedEof") || msg.contains("EOF"),
            "controlled should fail with EOF before StorageBudget allocation, got: {msg}"
        );
        assert_eq!(sink.total_calls(), 0);
        drop(policy_dec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }

    // 2. `push_decoder_from_source` with `len_hint() == None` and a trailing `free`
    //    box pushing `total_len > max_input_bytes` (while the decodable prefix
    //    fits inside `max_input_bytes`) must enforce `max_input_bytes` upfront!
    {
        let kodim = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
        let mut padded = kodim.clone();
        padded.extend_from_slice(&(8u32 + 4096).to_be_bytes());
        padded.extend_from_slice(b"free");
        padded.resize(padded.len() + 4096, 0xAA);

        let limit = kodim.len() as u64 + 128;
        assert!((padded.len() as u64) > limit);

        let log = ReadLog::default();
        let src = NoHintSpyReadAt {
            data: padded,
            log: log.clone(),
        };
        let mut shim = ReadAtShim(src);
        let mut sink = CountingSink::new();
        let err = AvifDecoderConfig::new()
            .job()
            .with_limits(ResourceLimits::none().with_max_input_bytes(limit))
            .push_decoder_from_source(&mut shim, &mut sink, &[])
            .unwrap_err();
        assert!(
            format!("{err:?}").contains("ResourceLimit") || format!("{err}").contains("limit"),
            "expected ResourceLimit when len() exceeds max_input_bytes, got: {err:?}"
        );
        assert_eq!(
            log.total_bytes(),
            0,
            "should reject via source.len() before reading any bytes"
        );
        assert_eq!(sink.total_calls(), 0);
    }
}

#[test]
fn streams_before_eof_truthful_across_layouts() {
    let probe_streams_at_header = |data: &[u8], supply_total_len: bool| -> Option<bool> {
        let mut dec = AvifDecoderConfig::new()
            .job()
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut sink = CollectSink::new();
        let mut scratch = Vec::new();
        let mut input = if supply_total_len {
            Input::empty().with_total_len(data.len() as u64)
        } else {
            Input::empty()
        };
        loop {
            let p = dec.step(input, &mut sink, None).unwrap();
            match p.event {
                Event::Metadata(u) if u.is_header_ready() => return dec.streams_before_eof(),
                Event::Need => match dec.requested()[0] {
                    zencodec::decode::InputRequest::Range(r) => {
                        let start = r.offset as usize;
                        let end = start + r.length as usize;
                        scratch.clear();
                        scratch.extend_from_slice(&data[start..end]);
                        let mut inp = Input::new(r.offset, &scratch);
                        if supply_total_len {
                            inp = inp.with_total_len(data.len() as u64);
                        }
                        input = inp;
                    }
                    zencodec::decode::InputRequest::Len => {
                        input = Input::empty().with_total_len(data.len() as u64);
                    }
                    other => panic!("unexpected request {other:?}"),
                },
                other => panic!("unexpected event {other:?}"),
            }
        }
    };

    // 1. Single-frame still (`kodim03`) without trailing boxes:
    //    - unknown total_len -> None
    //    - known total_len (required_end == total_len) -> Some(false)
    let kodim = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
    assert_eq!(probe_streams_at_header(&kodim, false), None);
    assert_eq!(probe_streams_at_header(&kodim, true), Some(false));

    // 2. Single-frame still + trailing `free` box + known total_len -> Some(true)
    let mut kodim_trailing = kodim.clone();
    kodim_trailing.extend_from_slice(&(8u32 + 256).to_be_bytes());
    kodim_trailing.extend_from_slice(b"free");
    kodim_trailing.resize(kodim_trailing.len() + 256, 0xCC);
    assert_eq!(probe_streams_at_header(&kodim_trailing, true), Some(true));

    // 3. Gain-map AVIF in BaseOnly mode: primary ends strictly before trailing
    //    gain-map item -> Some(true) even without total_len!
    let seine = std::fs::read("zenavif-parse/tests/gainmap/seine_sdr_gainmap_srgb.avif").unwrap();
    assert_eq!(probe_streams_at_header(&seine, false), Some(true));
    assert_eq!(probe_streams_at_header(&seine, true), Some(true));

    // 4. Multi-row meta-first grid -> Some(true)
    let grid = std::fs::read(
        "zenavif-parse/av1-avif/testFiles/Microsoft/Summer_in_Tomsk_720p_5x4_grid.avif",
    )
    .unwrap();
    assert_eq!(probe_streams_at_header(&grid, false), Some(true));

    // 5. `mdat`-first AVIF with `size == 0` EOF-sized `meta` -> needed EOF for header -> Some(false)
    let (mut mdat_first, _) = build_mdat_first_avif(&kodim, 0);
    let mf_boxes = scan_top_boxes(&mdat_first);
    let mf_meta = mf_boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let meta_off = mf_meta.offset() as usize;
    mdat_first[meta_off..meta_off + 4].copy_from_slice(&0u32.to_be_bytes());
    assert_eq!(probe_streams_at_header(&mdat_first, false), Some(false));
    assert_eq!(probe_streams_at_header(&mdat_first, true), Some(false));
}

#[test]
fn multi_mdat_half_open_bounds_and_optional_file_range_to_end() {
    let orig =
        std::fs::read("zenavif-parse/tests/colors-animated-8bpc-alpha-exif-xmp.avif").unwrap();
    let (_, _, ref_fmt, ref_bytes) = decode_oneshot(&|| AvifDecoderConfig::new().job(), &orig, &[]);
    let (multi_mdat, expected_exif) = build_multi_mdat_file_range_to_end_avif(&orig);
    assert!(!expected_exif.is_empty());

    // 1. IncrementalDecode: primary + Exif both use FileRangeToEnd across separate mdats!
    {
        let mut dec = AvifDecoderConfig::new()
            .job()
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut src = SliceReadAt::new(&multi_mdat);
        let mut sink = CollectSink::new();
        let _ = drive_from_read_at(
            &mut *dec,
            &mut src,
            &mut sink,
            None,
            DriveOptions::default(),
        )
        .expect("incremental multi-mdat FileRangeToEnd");
        assert_eq!(sink.pixel_format(), Some(ref_fmt.clone()));
        assert_eq!(sink.bytes(), ref_bytes.as_slice());
        let details = dec.take_details().expect("details");
        assert_eq!(
            details.info.embedded_metadata.exif.as_deref(),
            Some(expected_exif.as_slice()),
            "Exif FileRangeToEnd must stop at enclosing mdat2 end"
        );
    }

    // 2. ControlledIncrementalDecode: same bit-exact pixels + exact Exif + 0/0 budget!
    {
        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut policy_dec = PolicyDecoder::new(dec, PolicySet::new());
        let mut src = SliceReadAt::new(&multi_mdat);
        let mut sink = CollectSink::new();
        let _ = drive_from_read_at(
            &mut policy_dec,
            &mut src,
            &mut sink,
            None,
            DriveOptions::default(),
        )
        .expect("controlled multi-mdat FileRangeToEnd");
        assert_eq!(sink.pixel_format(), Some(ref_fmt.clone()));
        assert_eq!(sink.bytes(), ref_bytes.as_slice());
        let details = policy_dec.take_details().expect("controlled details");
        assert_eq!(
            details.info.embedded_metadata.exif.as_deref(),
            Some(expected_exif.as_slice()),
            "controlled Exif FileRangeToEnd must stop at enclosing mdat2 end"
        );
        drop(policy_dec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }

    // 3. Seekable pull: bit-exact primary + alpha pixels across multi-mdat FileRangeToEnd!
    {
        let mut src = ReadAtShim(SliceReadAt::new(&multi_mdat));
        let mut sink = CollectSink::new();
        let _ = AvifDecoderConfig::new()
            .job()
            .push_decoder_from_source(&mut src, &mut sink, &[])
            .expect("seekable multi-mdat FileRangeToEnd");
        assert_eq!(sink.pixel_format(), Some(ref_fmt));
        assert_eq!(sink.bytes(), ref_bytes.as_slice());
    }
}

#[test]
fn decode_details_source_encoding_and_hdr_cll_parity() {
    // 1. Standard AVIF (`kodim03`): `source_encoding` (`AvifProbe`) parity across
    //    one-shot `Decode`, `IncrementalDecode`, and `ControlledIncrementalDecode`.
    {
        let kodim = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
        let oneshot = AvifDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(&kodim), &[])
            .unwrap()
            .decode()
            .unwrap();
        let ref_se = oneshot
            .source_encoding_details()
            .expect("one-shot source_encoding_details");
        let ref_probe = (ref_se as &dyn std::any::Any)
            .downcast_ref::<zenavif::detect::AvifProbe>()
            .expect("one-shot AvifProbe");

        // Incremental
        let mut inc = AvifDecoderConfig::new()
            .job()
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut sink = CollectSink::new();
        let _ = drive_from_slice(&mut *inc, &kodim, &mut sink, None, 1024).unwrap();
        let inc_details = inc.take_details().expect("incremental details");
        let inc_se = inc_details
            .source_encoding
            .as_deref()
            .expect("incremental DecodeDetails.source_encoding");
        let inc_probe = (inc_se as &dyn std::any::Any)
            .downcast_ref::<zenavif::detect::AvifProbe>()
            .expect("incremental DecodeDetails.source_encoding AvifProbe");
        assert_eq!(inc_probe.width, ref_probe.width);
        assert_eq!(inc_probe.height, ref_probe.height);
        assert_eq!(inc_probe.bit_depth, ref_probe.bit_depth);
        assert_eq!(inc_probe.profile, ref_probe.profile);
        assert_eq!(inc_probe.lossless, ref_probe.lossless);
        assert_eq!(
            inc_probe.quality.as_ref().map(|q| q.quantizer),
            ref_probe.quality.as_ref().map(|q| q.quantizer)
        );
        assert_eq!(
            inc_details
                .info
                .source_encoding_details()
                .and_then(|d| d.source_generic_quality()),
            ref_se.source_generic_quality()
        );

        // Controlled
        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let ctrl = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut policy_dec = PolicyDecoder::new(ctrl, PolicySet::new());
        let mut src = SliceReadAt::new(&kodim);
        let mut sink2 = CollectSink::new();
        let _ = drive_from_read_at(
            &mut policy_dec,
            &mut src,
            &mut sink2,
            None,
            DriveOptions::default(),
        )
        .unwrap();
        let ctrl_details = policy_dec.take_details().expect("controlled details");
        let ctrl_se = ctrl_details
            .source_encoding
            .as_deref()
            .expect("controlled DecodeDetails.source_encoding");
        let ctrl_probe = (ctrl_se as &dyn std::any::Any)
            .downcast_ref::<zenavif::detect::AvifProbe>()
            .expect("controlled DecodeDetails.source_encoding AvifProbe");
        assert_eq!(ctrl_probe.width, ref_probe.width);
        assert_eq!(ctrl_probe.height, ref_probe.height);
        assert_eq!(ctrl_probe.bit_depth, ref_probe.bit_depth);
        assert_eq!(ctrl_probe.profile, ref_probe.profile);
        assert_eq!(ctrl_probe.lossless, ref_probe.lossless);
        assert_eq!(
            ctrl_probe.quality.as_ref().map(|q| q.quantizer),
            ref_probe.quality.as_ref().map(|q| q.quantizer)
        );
        assert_eq!(
            ctrl_details
                .info
                .source_encoding_details()
                .and_then(|d| d.source_generic_quality()),
            ref_se.source_generic_quality()
        );
        drop(policy_dec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }

    // 2. Gain-map HDR reconstruction (`seine_sdr_gainmap_srgb.avif`):
    //    measured `MaxCLL` / `MaxFALL` (`ContentLightLevel` + `HdrMetadata`) AND
    //    `source_encoding` (`AvifProbe`) must match one-shot `Decode` across BOTH
    //    `IncrementalDecode` and `ControlledIncrementalDecode`!
    {
        let seine =
            std::fs::read("zenavif-parse/tests/gainmap/seine_sdr_gainmap_srgb.avif").unwrap();
        let render = GainMapRender::ReconstructHdr {
            target_headroom: Some(2.0),
        };
        let oneshot = AvifDecoderConfig::new()
            .job()
            .with_gain_map_render(render)
            .decoder(Cow::Borrowed(&seine), &[])
            .unwrap()
            .decode()
            .unwrap();
        let ref_cll = oneshot
            .info()
            .source_color
            .content_light_level
            .expect("one-shot ReconstructHdr must measure ContentLightLevel");
        assert!(ref_cll.max_content_light_level > 0);

        // Incremental
        let mut inc = AvifDecoderConfig::new()
            .job()
            .with_gain_map_render(render)
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut sink = CollectSink::new();
        let _ = drive_from_slice(&mut *inc, &seine, &mut sink, None, 1024).unwrap();
        let inc_details = inc.take_details().expect("incremental HDR details");
        assert_eq!(
            inc_details.info.source_color.content_light_level,
            Some(ref_cll)
        );
        assert_eq!(
            inc_details
                .extensions
                .get::<zenpixels::hdr::ContentLightLevel>()
                .copied(),
            Some(ref_cll)
        );
        assert_eq!(
            inc_details
                .extensions
                .get::<zenpixels::HdrMetadata>()
                .and_then(|h| h.content_light_level),
            Some(ref_cll)
        );
        assert!(inc_details.source_encoding.is_some());

        // Controlled
        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let ctrl = AvifDecoderConfig::new()
            .job()
            .with_gain_map_render(render)
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut policy_dec = PolicyDecoder::new(ctrl, PolicySet::new());
        let mut src = SliceReadAt::new(&seine);
        let mut sink2 = CollectSink::new();
        let _ = drive_from_read_at(
            &mut policy_dec,
            &mut src,
            &mut sink2,
            None,
            DriveOptions::default(),
        )
        .unwrap();
        let ctrl_details = policy_dec.take_details().expect("controlled HDR details");
        assert_eq!(
            ctrl_details
                .extensions
                .get::<zenpixels::hdr::ContentLightLevel>()
                .copied(),
            Some(ref_cll),
            "controlled HDR completion must preserve measured ContentLightLevel"
        );
        assert_eq!(
            ctrl_details
                .extensions
                .get::<zenpixels::HdrMetadata>()
                .and_then(|h| h.content_light_level),
            Some(ref_cll),
            "controlled HDR completion must preserve HdrMetadata"
        );
        assert!(
            ctrl_details.source_encoding.is_some(),
            "controlled HDR completion must populate source_encoding"
        );
        drop(policy_dec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }
}

#[test]
fn controlled_cancellation_during_partial_meta_read_reclaims_storage_budget_immediately() {
    use zencodec::decode::InputRequest;

    let data = std::fs::read("tests/vectors/libavif/kodim03_yuv420_8bpc.avif").unwrap();
    fn offer_for_req<'a>(data: &'a [u8], reqs: &[InputRequest]) -> Input<'a> {
        let Some(req) = reqs.first() else {
            return Input::empty().with_total_len(data.len() as u64);
        };
        match *req {
            InputRequest::Range(r) => {
                let start = r.offset as usize;
                let end = (start + r.length as usize).min(data.len());
                Input::new(r.offset, &data[start..end]).with_total_len(data.len() as u64)
            }
            InputRequest::AtLeast { offset, min_len } => {
                let start = offset as usize;
                let end = (start + min_len).min(data.len());
                Input::new(offset, &data[start..end]).with_total_len(data.len() as u64)
            }
            InputRequest::Len => Input::empty().with_total_len(data.len() as u64),
            _ => Input::empty().with_total_len(data.len() as u64),
        }
    }

    // 1. Step-level pulse cancellation while an admitted meta buffer is live.
    {
        use std::sync::atomic::AtomicUsize;

        struct PulseOnSecondCheck(AtomicUsize);
        impl enough::Stop for PulseOnSecondCheck {
            fn check(&self) -> Result<(), enough::StopReason> {
                if self.0.fetch_add(1, Ordering::AcqRel) == 0 {
                    Ok(())
                } else {
                    Err(enough::StopReason::Cancelled)
                }
            }
        }

        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let mut dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let baseline_bytes = budget.reserved_bytes();
        let mut sink = CollectSink::new();
        let mut input = Input::empty().with_total_len(data.len() as u64);

        loop {
            let _ = dec.step_controlled(input, &mut sink, None).unwrap();
            if budget.reserved_bytes() > baseline_bytes {
                break;
            }
            let reqs = dec.requested().to_vec();
            assert!(!reqs.is_empty(), "expected coroutine to request meta bytes");
            input = offer_for_req(&data, &reqs);
        }
        assert!(budget.reserved_bytes() > baseline_bytes);
        assert!(budget.reserved_objects() > 1);

        let cancel_pulse =
            zencodec::how_far::StopOnly::new(PulseOnSecondCheck(AtomicUsize::new(0)));
        let err = dec
            .step_controlled(
                Input::empty().with_total_len(data.len() as u64),
                &mut sink,
                Some(&cancel_pulse),
            )
            .expect_err("step_controlled with cancelled pulse must error");
        assert!(matches!(err, StepError::Cancelled(_)), "got {err:?}");
        // Must reclaim immediately BEFORE `dec` is dropped!
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
        assert!(dec.requested().is_empty());
    }

    // 2. Job-level SharedPulse cancellation while an admitted meta buffer is live.
    {
        struct FlagStop(Arc<AtomicBool>);
        impl enough::Stop for FlagStop {
            fn check(&self) -> Result<(), enough::StopReason> {
                if self.0.load(Ordering::Acquire) {
                    Err(enough::StopReason::Cancelled)
                } else {
                    Ok(())
                }
            }
        }

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let pulse = SharedPulse::new(zencodec::how_far::StopOnly::new(FlagStop(Arc::clone(
            &cancel_flag,
        ))));
        let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
        let mut dec = AvifDecoderConfig::new()
            .job()
            .with_pulse(pulse)
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let baseline_bytes = budget.reserved_bytes();
        let mut sink = CollectSink::new();
        let mut input = Input::empty().with_total_len(data.len() as u64);

        loop {
            let _ = dec.step_controlled(input, &mut sink, None).unwrap();
            if budget.reserved_bytes() > baseline_bytes {
                break;
            }
            let reqs = dec.requested().to_vec();
            assert!(!reqs.is_empty(), "expected coroutine to request meta bytes");
            input = offer_for_req(&data, &reqs);
        }
        assert!(budget.reserved_bytes() > baseline_bytes);
        assert!(budget.reserved_objects() > 1);

        cancel_flag.store(true, Ordering::Release);
        let err = dec
            .step_controlled(
                Input::empty().with_total_len(data.len() as u64),
                &mut sink,
                None,
            )
            .expect_err("step_controlled with cancelled job pulse must error");
        assert!(matches!(err, StepError::Codec(_)), "got {err:?}");
        // Must reclaim immediately BEFORE `dec` is dropped!
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
        assert!(dec.requested().is_empty());
    }
}

#[test]
fn controlled_and_incremental_gain_map_enforce_memory_budget() {
    use zencodec::ErrorCategory;
    use zencodec::errors::{CodecErrorExt as _, LimitKind, ResourceError};

    let seine = std::fs::read("tests/vectors/libavif/seine_sdr_gainmap_srgb.avif").unwrap();
    let info = AvifDecoderConfig::new().job().probe(&seine).unwrap();
    let zencodec::gainmap::GainMapPresence::Available(gm) = info.gain_map else {
        panic!("seine fixture must carry gain map metadata");
    };
    let base_mem = u64::from(info.width) * u64::from(info.height) * 3;
    let gm_mem = u64::from(gm.width) * u64::from(gm.height) * u64::from(gm.channels);
    assert!(gm_mem > 0);
    let tight_mem = ResourceLimits::none().with_max_memory(base_mem + gm_mem - 1);
    let mem_limit_cat = Some(ErrorCategory::Resource(ResourceError::Limits(
        LimitKind::Memory,
    )));

    // BaseOnly succeeds on both incremental and controlled under `tight_mem`.
    let mut inc_base = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_mem)
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut sink = CollectSink::new();
    drive_from_slice(&mut *inc_base, &seine, &mut sink, None, 4096).unwrap();

    let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
    let ctrl_base = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_mem)
        .dyn_controlled_decoder(&[], budget.clone())
        .unwrap();
    let mut pdec_base = PolicyDecoder::new(ctrl_base, PolicySet::new());
    let mut src_base = SliceReadAt::new(&seine);
    let mut sink_base = CollectSink::new();
    drive_from_read_at(
        &mut pdec_base,
        &mut src_base,
        &mut sink_base,
        None,
        DriveOptions::default(),
    )
    .unwrap();
    drop(pdec_base);
    assert_eq!(budget.reserved_bytes(), 0);

    // Components / extract_gain_map / ReconstructHdr must fail with LimitKind::Memory.
    for render in [
        GainMapRender::Components,
        GainMapRender::ReconstructHdr {
            target_headroom: None,
        },
    ] {
        let mut inc = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_mem)
            .with_gain_map_render(render)
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut sink_i = CollectSink::new();
        let err = drive_from_slice(&mut *inc, &seine, &mut sink_i, None, 4096)
            .expect_err("incremental gain map must enforce memory budget");
        let zencodec_io::DriveError::Step(StepError::Codec(ce)) = err else {
            panic!("expected StepError::Codec, got {err:?}");
        };
        assert_eq!(ce.error_category(), mem_limit_cat);

        let ctrl = AvifDecoderConfig::new()
            .job()
            .with_limits(tight_mem)
            .with_gain_map_render(render)
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
        let mut src = SliceReadAt::new(&seine);
        let mut sink_c = CollectSink::new();
        let err = drive_from_read_at(
            &mut pdec,
            &mut src,
            &mut sink_c,
            None,
            DriveOptions::default(),
        )
        .expect_err("controlled gain map must enforce memory budget");
        let zencodec_io::DriveError::Step(StepError::Codec(ce)) = err else {
            panic!("expected StepError::Codec, got {err:?}");
        };
        assert_eq!(ce.error_category(), mem_limit_cat);
        drop(pdec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
    }

    // extract_gain_map(true) with BaseOnly also enforces the budget via build_decode_details.
    let mut inc_ext = AvifDecoderConfig::new()
        .job()
        .with_limits(tight_mem)
        .with_extract_gain_map(true)
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut sink_e = CollectSink::new();
    let err = drive_from_slice(&mut *inc_ext, &seine, &mut sink_e, None, 4096)
        .expect_err("incremental extract_gain_map must enforce memory budget");
    let zencodec_io::DriveError::Step(StepError::Codec(ce)) = err else {
        panic!("expected StepError::Codec, got {err:?}");
    };
    assert_eq!(ce.error_category(), mem_limit_cat);
}

#[cfg(feature = "encode")]
#[test]
fn controlled_incremental_seekable_reconstruct_hdr_rotation_bake_budget() {
    use zenavif::AvifEncoderConfig;
    use zencodec::ErrorCategory;
    use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
    use zencodec::errors::{CodecErrorExt as _, LimitKind, ResourceError};
    use zencodec::gainmap::{
        DecodedGainMap, GainMapChannels, GainMapColorSpace, GainMapComponent, GainMapInfo,
        GainMapMetadata, SignedFraction, UnsignedFraction,
    };
    use zenpixels::{AlphaMode, ColorSpace, PixelBuf, SampleLayout};

    // 32x32 RGB8 base (3072 B; RGBAF32 = 16384 B) + 64x64 GRAY8 gain map
    // (4096 B raster) + irot=90 deg CCW (non-identity orientation).
    // Preserve peaks at 3072 + 4096 + 16384 = 23552 B.
    // Correct peaks during bake_orientation at gm_raster + 2 * hdr_f32 = 4096 + 32768 = 36864 B.
    let img_samples: Vec<u8> = (0..32 * 32 * 3).map(|i| ((i * 13) % 256) as u8).collect();
    let img_buf =
        PixelBuf::from_bytes(img_samples, 32, 32, zenpixels::formats::RGB8_SRGB.clone()).unwrap();

    let gm_desc = PixelFormat::new(
        SampleLayout::GRAY8,
        ColorSpace::untagged(1, AlphaMode::None),
    )
    .unwrap();
    let gm_samples: Vec<u8> = (0..64 * 64).map(|i| ((i * 7) % 256) as u8).collect();
    let gm_pixels = PixelBuf::from_bytes(gm_samples, 64, 64, gm_desc).unwrap();
    let channel = GainMapComponent::new(
        SignedFraction::ZERO,
        SignedFraction::try_new(2, 1).unwrap(),
        UnsignedFraction::try_new(1, 1).unwrap(),
        SignedFraction::ZERO,
        SignedFraction::ZERO,
    )
    .unwrap();
    let params = GainMapMetadata::new(
        GainMapChannels::Shared(channel),
        UnsignedFraction::ZERO,
        UnsignedFraction::try_new(2, 1).unwrap(),
        GainMapColorSpace::Base,
    )
    .unwrap();
    let gain_map = DecodedGainMap::try_new(gm_pixels, GainMapInfo::new(params, 64, 64, 1)).unwrap();

    let mut enc_cfg = AvifEncoderConfig::new().with_quality(80.0);
    *enc_cfg.inner_mut() = enc_cfg.inner().clone().rotation(1);
    let avif_bytes = enc_cfg
        .job()
        .with_gain_map_pixels(gain_map)
        .unwrap()
        .encoder()
        .unwrap()
        .encode(img_buf.as_view())
        .unwrap()
        .into_vec();

    let mem_limit_cat = Some(ErrorCategory::Resource(ResourceError::Limits(
        LimitKind::Memory,
    )));
    let just_under = ResourceLimits::none().with_max_memory(36_863);
    let exact_bake = ResourceLimits::none().with_max_memory(36_864);

    // Incremental: 36_863 B fails with LimitKind::Memory, 36_864 B succeeds.
    let mut inc_fail = AvifDecoderConfig::new()
        .job()
        .with_limits(just_under)
        .with_orientation(OrientationHint::Correct)
        .with_gain_map_render(GainMapRender::ReconstructHdr {
            target_headroom: None,
        })
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut sink_i = CollectSink::new();
    let err = drive_from_slice(&mut *inc_fail, &avif_bytes, &mut sink_i, None, 4096)
        .expect_err("incremental ReconstructHdr + Correct must enforce gm_raster + 2 * hdr_f32");
    let zencodec_io::DriveError::Step(StepError::Codec(ce)) = err else {
        panic!("expected StepError::Codec, got {err:?}");
    };
    assert_eq!(ce.error_category(), mem_limit_cat);

    let mut inc_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(exact_bake)
        .with_orientation(OrientationHint::Correct)
        .with_gain_map_render(GainMapRender::ReconstructHdr {
            target_headroom: None,
        })
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut sink_i_ok = CollectSink::new();
    drive_from_slice(&mut *inc_ok, &avif_bytes, &mut sink_i_ok, None, 4096).unwrap();

    // Controlled: 36_863 B fails with LimitKind::Memory and releases StorageBudget, 36_864 B succeeds.
    let budget = StorageBudget::new(64 * 1024 * 1024, 4096);
    let ctrl_fail = AvifDecoderConfig::new()
        .job()
        .with_limits(just_under)
        .with_orientation(OrientationHint::Correct)
        .with_gain_map_render(GainMapRender::ReconstructHdr {
            target_headroom: None,
        })
        .dyn_controlled_decoder(&[], budget.clone())
        .unwrap();
    let mut pdec_fail = PolicyDecoder::new(ctrl_fail, PolicySet::new());
    let mut src_fail = SliceReadAt::new(&avif_bytes);
    let mut sink_c = CollectSink::new();
    let err = drive_from_read_at(
        &mut pdec_fail,
        &mut src_fail,
        &mut sink_c,
        None,
        DriveOptions::default(),
    )
    .expect_err("controlled ReconstructHdr + Correct must enforce gm_raster + 2 * hdr_f32");
    let zencodec_io::DriveError::Step(StepError::Codec(ce)) = err else {
        panic!("expected StepError::Codec, got {err:?}");
    };
    assert_eq!(ce.error_category(), mem_limit_cat);
    drop(pdec_fail);
    assert_eq!(budget.reserved_bytes(), 0);
    assert_eq!(budget.reserved_objects(), 0);

    let ctrl_ok = AvifDecoderConfig::new()
        .job()
        .with_limits(exact_bake)
        .with_orientation(OrientationHint::Correct)
        .with_gain_map_render(GainMapRender::ReconstructHdr {
            target_headroom: None,
        })
        .dyn_controlled_decoder(&[], budget.clone())
        .unwrap();
    let mut pdec_ok = PolicyDecoder::new(ctrl_ok, PolicySet::new());
    let mut src_ok = SliceReadAt::new(&avif_bytes);
    let mut sink_c_ok = CollectSink::new();
    drive_from_read_at(
        &mut pdec_ok,
        &mut src_ok,
        &mut sink_c_ok,
        None,
        DriveOptions::default(),
    )
    .unwrap();
    drop(pdec_ok);
    assert_eq!(budget.reserved_bytes(), 0);
    assert_eq!(budget.reserved_objects(), 0);

    // Seekable push_decoder_from_source: 36_863 B fails with LimitKind::Memory, 36_864 B succeeds.
    let mut shim_fail = ReadAtShim(SliceReadAt::new(&avif_bytes));
    let mut sink_s_fail = CollectSink::new();
    let err = AvifDecoderConfig::new()
        .job()
        .with_limits(just_under)
        .with_orientation(OrientationHint::Correct)
        .with_gain_map_render(GainMapRender::ReconstructHdr {
            target_headroom: None,
        })
        .push_decoder_from_source(&mut shim_fail, &mut sink_s_fail, &[])
        .expect_err("seekable ReconstructHdr + Correct must enforce gm_raster + 2 * hdr_f32");
    assert_eq!(err.error_category(), mem_limit_cat);

    let mut shim_ok = ReadAtShim(SliceReadAt::new(&avif_bytes));
    let mut sink_s_ok = CollectSink::new();
    AvifDecoderConfig::new()
        .job()
        .with_limits(exact_bake)
        .with_orientation(OrientationHint::Correct)
        .with_gain_map_render(GainMapRender::ReconstructHdr {
            target_headroom: None,
        })
        .push_decoder_from_source(&mut shim_ok, &mut sink_s_ok, &[])
        .unwrap();
}

fn parse_sparse_bytes(data: &[u8]) -> SparseAvifMeta {
    let boxes = scan_top_boxes(data);
    let ftyp = boxes.iter().find(|b| b.fourcc() == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    SparseAvifMeta::parse(
        &data[ftyp.payload_offset() as usize..ftyp.end_offset().unwrap() as usize],
        &data[meta.payload_offset() as usize..meta.end_offset().unwrap() as usize],
        meta.offset(),
        &zenavif_parse::DecodeConfig::default(),
        &enough::Unstoppable,
    )
    .unwrap()
}

#[test]
fn underfilling_grid_rejected_across_all_decode_paths() {
    let orig = std::fs::read(
        "zenavif-parse/av1-avif/testFiles/Microsoft/Summer_in_Tomsk_720p_5x4_grid.avif",
    )
    .unwrap();
    let sparse = parse_sparse_bytes(&orig);
    let boxes = scan_top_boxes(&orig);
    let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
    let desc_loc = sparse.grid_descriptor_extents().unwrap();
    let desc_off = match desc_loc.extents()[0] {
        ExtentSource::FileRange { offset, .. } => offset as usize,
        ExtentSource::IdatRange { offset, .. } => {
            let (idat_start, _) = sparse.idat_range_in_meta().unwrap();
            meta.payload_offset() as usize + idat_start + offset as usize
        }
        _ => panic!("unexpected grid descriptor extent"),
    };
    let long_dims = (orig[desc_off + 1] & 1) != 0;
    let (cur_w, cur_h) = if long_dims {
        (
            u32::from_be_bytes(orig[desc_off + 4..desc_off + 8].try_into().unwrap()),
            u32::from_be_bytes(orig[desc_off + 8..desc_off + 12].try_into().unwrap()),
        )
    } else {
        (
            u32::from(u16::from_be_bytes(
                orig[desc_off + 4..desc_off + 6].try_into().unwrap(),
            )),
            u32::from(u16::from_be_bytes(
                orig[desc_off + 6..desc_off + 8].try_into().unwrap(),
            )),
        )
    };
    assert!(cur_w > 0 && cur_h > 0);

    let patch_grid = |new_w: u32, new_h: u32| -> Vec<u8> {
        let mut out = orig.clone();
        if long_dims {
            out[desc_off + 4..desc_off + 8].copy_from_slice(&new_w.to_be_bytes());
            out[desc_off + 8..desc_off + 12].copy_from_slice(&new_h.to_be_bytes());
        } else {
            out[desc_off + 4..desc_off + 6].copy_from_slice(&(new_w as u16).to_be_bytes());
            out[desc_off + 6..desc_off + 8].copy_from_slice(&(new_h as u16).to_be_bytes());
        }
        out
    };

    for (label, bad_avif) in [
        ("horizontal_underfill", patch_grid(cur_w + 100, cur_h)),
        ("vertical_underfill", patch_grid(cur_w, cur_h + 100)),
    ] {
        // 1. Decode
        assert!(
            AvifDecoderConfig::new()
                .job()
                .decoder(Cow::Borrowed(&bad_avif), &[])
                .and_then(|d| d.decode())
                .is_err(),
            "{label}: Decode must reject underfilling grid"
        );

        // 2. StreamingDecode
        let stream_res = AvifDecoderConfig::new()
            .job()
            .streaming_decoder(Cow::Borrowed(&bad_avif), &[])
            .and_then(|mut s| {
                while s.next_batch()?.is_some() {}
                Ok(())
            });
        assert!(
            stream_res.is_err(),
            "{label}: StreamingDecode must reject underfilling grid"
        );

        // 3. PushDecode
        let mut sink_p = CollectSink::new();
        assert!(
            AvifDecoderConfig::new()
                .job()
                .push_decoder(Cow::Borrowed(&bad_avif), &mut sink_p, &[])
                .is_err(),
            "{label}: PushDecode must reject underfilling grid"
        );

        // 4. push_decoder_from_source
        let mut shim = ReadAtShim(SliceReadAt::new(&bad_avif));
        let mut sink_s = CollectSink::new();
        assert!(
            AvifDecoderConfig::new()
                .job()
                .push_decoder_from_source(&mut shim, &mut sink_s, &[])
                .is_err(),
            "{label}: push_decoder_from_source must reject underfilling grid"
        );

        // 5. IncrementalDecode
        let mut inc = AvifDecoderConfig::new()
            .job()
            .dyn_incremental_decoder(&[])
            .unwrap();
        let mut sink_i = CollectSink::new();
        assert!(
            drive_from_slice(&mut *inc, &bad_avif, &mut sink_i, None, 1024).is_err(),
            "{label}: IncrementalDecode must reject underfilling grid"
        );

        // 6. ControlledIncrementalDecode
        let budget = StorageBudget::new(16 * 1024 * 1024, 1024);
        let ctrl = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
        let mut src = SliceReadAt::new(&bad_avif);
        let mut sink_c = CollectSink::new();
        assert!(
            drive_from_read_at(
                &mut pdec,
                &mut src,
                &mut sink_c,
                None,
                DriveOptions::default()
            )
            .is_err(),
            "{label}: ControlledIncrementalDecode must reject underfilling grid"
        );
        drop(pdec);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);

        // 7. ManagedAvifDecoder::decode_to_sink
        let mut mdec =
            zenavif::ManagedAvifDecoder::new(&bad_avif, &zenavif::DecoderConfig::default())
                .unwrap();
        let mut sink_m = CollectSink::new();
        assert!(
            mdec.decode_to_sink(&zenavif::Unstoppable, &mut sink_m)
                .is_err(),
            "{label}: decode_to_sink must reject underfilling grid"
        );
    }
}

#[test]
fn controlled_tight_budget_admits_primary_after_evicting_peek_cache() {
    let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    // Append trailing OBU temporal delimiters so `OBU_SEQUENCE_HEADER` stays in
    // the initial 64B peek (`cache_bytes == 64`) while `primary_len > 2048`.
    let sparse_base = parse_sparse_bytes(&base);
    let (p_off, p_len) = match sparse_base.primary_extents().extents()[0] {
        ExtentSource::FileRange { offset, len } => (offset as usize, len as usize),
        _ => panic!("expected FileRange extent"),
    };
    let tail_pad = 2048usize;
    let boxes = scan_top_boxes(&base);
    let mdat = boxes.iter().find(|b| b.fourcc() == *b"mdat").unwrap();
    let mdat_off = mdat.offset() as usize;
    let mut data = base[..mdat_off].to_vec();
    let new_mdat_payload_len =
        (mdat.end_offset().unwrap() as usize - mdat.payload_offset() as usize) + tail_pad;
    data.extend_from_slice(&((8 + new_mdat_payload_len) as u32).to_be_bytes());
    data.extend_from_slice(b"mdat");
    data.extend_from_slice(
        &base[mdat.payload_offset() as usize..mdat.end_offset().unwrap() as usize],
    );
    for _ in 0..(tail_pad / 2) {
        data.extend_from_slice(&[0x12, 0x00]);
    }
    let meta_pos = data.windows(4).position(|w| w == b"meta").unwrap();
    let iloc_rel = data[meta_pos..]
        .windows(4)
        .position(|w| w == b"iloc")
        .unwrap();
    let iloc_start = meta_pos + iloc_rel;
    let pair = [(p_off as u32).to_be_bytes(), (p_len as u32).to_be_bytes()].concat();
    let rel = data[iloc_start..]
        .windows(pair.len())
        .position(|w| w == pair.as_slice())
        .expect("find primary offset+len in iloc");
    data[iloc_start + rel + 4..iloc_start + rel + 8]
        .copy_from_slice(&((p_len + tail_pad) as u32).to_be_bytes());

    let sparse = parse_sparse_bytes(&data);
    let primary_len: usize = sparse
        .primary_extents()
        .extents()
        .iter()
        .map(|ext| match ext {
            ExtentSource::FileRange { len, .. } => *len as usize,
            _ => panic!("expected FileRange extent"),
        })
        .sum();
    assert!(primary_len > 2048, "primary item must exceed peek prefix");

    let run_with_headroom_delta = |extra_shortfall: usize| -> Result<(OutputInfo, usize), String> {
        let total_budget = 512 * 1024usize;
        let budget = StorageBudget::new(total_budget, 256);
        let dec = AvifDecoderConfig::new()
            .job()
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut src = SliceReadAt::new(&data);
        let mut sink = CollectSink::new();
        let mut stepper = ControlledStepper::new(dec, &mut sink);
        let mut cursor = ReadAtCursor::new(DriveOptions::default());

        let mut reserved_at_provisional = 0usize;
        let final_boundary = loop {
            match cursor.next(&mut src, &mut stepper, None).unwrap() {
                Yield::Output(ControlledEvent::Suspended(b)) => match b.facts().state {
                    InterpretationState::Provisional => {
                        reserved_at_provisional = budget.reserved_bytes();
                        stepper
                            .resume(b.id(), BoundaryAction::ContinueReading, None)
                            .unwrap();
                    }
                    InterpretationState::Final => break b,
                    other => panic!("unexpected boundary state {other:?}"),
                },
                Yield::Output(ControlledEvent::Decode(_)) => continue,
                other => panic!("unexpected event before Final: {other:?}"),
            }
        };

        let reserved_at_final = budget.reserved_bytes();
        let cache_bytes = reserved_at_final.saturating_sub(reserved_at_provisional);
        assert_eq!(cache_bytes, 64, "expected 64B peek_cache at Final");

        // Pin so free bytes BEFORE eviction = `primary_len - extra_shortfall` (< `primary_len`),
        // forcing the first `strategy.alloc(primary_len)` to FAIL and retry after
        // evicting `peek_cache` (which restores `cache_bytes` = 64B of headroom).
        let avail = total_budget - reserved_at_final;
        let pin = budget
            .bytes(avail - (primary_len - extra_shortfall))
            .unwrap();
        stepper
            .resume(
                final_boundary.id(),
                BoundaryAction::AdoptInterpretation,
                None,
            )
            .unwrap();
        let res = loop {
            match cursor.next(&mut src, &mut stepper, None) {
                Ok(Yield::Output(ControlledEvent::Decode(_))) => continue,
                Ok(Yield::Finished(ControlledEvent::Decode(Event::Done(info)))) => {
                    break Ok((info, cache_bytes));
                }
                Ok(other) => panic!("unexpected event after AdoptInterpretation: {other:?}"),
                Err(e) => break Err(format!("{e:?}")),
            }
        };
        drop(stepper);
        drop(pin);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
        res
    };

    let (done_info, cache_bytes) =
        run_with_headroom_delta(32).expect("evicting peek_cache must satisfy primary");
    assert!(done_info.width > 0 && done_info.height > 0);

    let err = run_with_headroom_delta(cache_bytes + 1)
        .expect_err("shortfall larger than evicted cache must still fail");
    assert!(
        err.contains("Storage(Bytes"),
        "expected Storage(Bytes) error, got: {err}"
    );
}

fn build_synthetic_grid_avif(
    rows: u8,
    cols: u8,
    out_w: u16,
    out_h: u16,
    dimg_tile_count: usize,
) -> Vec<u8> {
    let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let sparse = parse_sparse_bytes(&base);
    let tile_payload = match sparse.primary_extents().extents()[0] {
        ExtentSource::FileRange { offset, len } => {
            base[offset as usize..(offset + len) as usize].to_vec()
        }
        _ => panic!("expected FileRange primary"),
    };
    fn mk_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }
    fn mk_full(fourcc: &[u8; 4], v: u8, f: [u8; 3], payload: &[u8]) -> Vec<u8> {
        let mut p = Vec::with_capacity(4 + payload.len());
        p.push(v);
        p.extend_from_slice(&f);
        p.extend_from_slice(payload);
        mk_box(fourcc, &p)
    }
    let ftyp = mk_box(b"ftyp", b"avif\0\0\0\0avifmif1");
    let hdlr = mk_full(
        b"hdlr",
        0,
        [0; 3],
        &[
            0, 0, 0, 0, b'p', b'i', b'c', b't', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    );
    let pitm = mk_full(b"pitm", 0, [0; 3], &1u16.to_be_bytes());

    let mut iinf_p = Vec::new();
    iinf_p.extend_from_slice(&((1 + dimg_tile_count) as u16).to_be_bytes());
    iinf_p.extend_from_slice(&mk_full(
        b"infe",
        2,
        [0; 3],
        &[0, 1, 0, 0, b'g', b'r', b'i', b'd', 0],
    ));
    for idx in 0..dimg_tile_count {
        let id = (2 + idx) as u16;
        let mut p = Vec::new();
        p.extend_from_slice(&id.to_be_bytes());
        p.extend_from_slice(&[0, 0, b'a', b'v', b'0', b'1', 0]);
        iinf_p.extend_from_slice(&mk_full(b"infe", 2, [0; 3], &p));
    }
    let iinf = mk_full(b"iinf", 0, [0; 3], &iinf_p);

    let mut dimg_p = Vec::new();
    dimg_p.extend_from_slice(&1u16.to_be_bytes());
    dimg_p.extend_from_slice(&(dimg_tile_count as u16).to_be_bytes());
    for idx in 0..dimg_tile_count {
        dimg_p.extend_from_slice(&((2 + idx) as u16).to_be_bytes());
    }
    let iref = mk_full(b"iref", 0, [0; 3], &mk_box(b"dimg", &dimg_p));

    let mut ispe_grid_p = Vec::new();
    ispe_grid_p.extend_from_slice(&u32::from(out_w).to_be_bytes());
    ispe_grid_p.extend_from_slice(&u32::from(out_h).to_be_bytes());
    let ispe_grid = mk_full(b"ispe", 0, [0; 3], &ispe_grid_p);
    let ispe_tile = mk_full(b"ispe", 0, [0; 3], &[0, 0, 0, 5, 0, 0, 0, 3]);
    let av1c = mk_box(b"av1C", &[0x81, 0x00, 0x10, 0x00]); // 8-bit monochrome
    let ipco = mk_box(b"ipco", &[ispe_grid, ispe_tile, av1c].concat());

    let mut ipma_p = Vec::new();
    ipma_p.extend_from_slice(&((1 + dimg_tile_count) as u32).to_be_bytes());
    ipma_p.extend_from_slice(&[0, 1, 1, 0x81]); // item 1 -> ispe_grid (essential)
    for idx in 0..dimg_tile_count {
        let id = (2 + idx) as u16;
        ipma_p.extend_from_slice(&id.to_be_bytes());
        ipma_p.extend_from_slice(&[2, 0x82, 0x83]); // ispe_tile + av1C
    }
    let ipma = mk_full(b"ipma", 0, [0; 3], &ipma_p);
    let iprp = mk_box(b"iprp", &[ipco, ipma].concat());

    let mut idat_p = vec![0, 0, rows - 1, cols - 1];
    idat_p.extend_from_slice(&out_w.to_be_bytes());
    idat_p.extend_from_slice(&out_h.to_be_bytes());
    let idat = mk_box(b"idat", &idat_p);

    let build_meta = |mdat_off: u32| -> Vec<u8> {
        let mut iloc_p = Vec::new();
        iloc_p.extend_from_slice(&[0x44, 0x00]);
        iloc_p.extend_from_slice(&((1 + dimg_tile_count) as u16).to_be_bytes());
        // item 1 in idat
        iloc_p.extend_from_slice(&1u16.to_be_bytes());
        iloc_p.extend_from_slice(&1u16.to_be_bytes());
        iloc_p.extend_from_slice(&0u16.to_be_bytes());
        iloc_p.extend_from_slice(&1u16.to_be_bytes());
        iloc_p.extend_from_slice(&0u32.to_be_bytes());
        iloc_p.extend_from_slice(&8u32.to_be_bytes());
        for idx in 0..dimg_tile_count {
            let id = (2 + idx) as u16;
            iloc_p.extend_from_slice(&id.to_be_bytes());
            iloc_p.extend_from_slice(&0u16.to_be_bytes());
            iloc_p.extend_from_slice(&0u16.to_be_bytes());
            iloc_p.extend_from_slice(&1u16.to_be_bytes());
            iloc_p.extend_from_slice(&mdat_off.to_be_bytes());
            iloc_p.extend_from_slice(&(tile_payload.len() as u32).to_be_bytes());
        }
        let iloc = mk_full(b"iloc", 1, [0; 3], &iloc_p);
        mk_full(
            b"meta",
            0,
            [0; 3],
            &[
                hdlr.clone(),
                pitm.clone(),
                iloc,
                iinf.clone(),
                iref.clone(),
                iprp.clone(),
                idat.clone(),
            ]
            .concat(),
        )
    };
    let dummy = build_meta(0);
    let mdat_off = (ftyp.len() + dummy.len() + 8) as u32;
    let meta = build_meta(mdat_off);
    let mdat = mk_box(b"mdat", &tile_payload);
    [ftyp, meta, mdat].concat()
}

fn build_tiny_gainmap_avif_with_untagged_primary(gm_padding_bytes: usize) -> Vec<u8> {
    let base = std::fs::read("tests/vectors/zenavif/mono_5x3_8b_full.avif").unwrap();
    let sparse_base = parse_sparse_bytes(&base);
    let tile_payload = match sparse_base.primary_extents().extents()[0] {
        ExtentSource::FileRange { offset, len } => {
            base[offset as usize..(offset + len) as usize].to_vec()
        }
        _ => panic!("expected FileRange primary"),
    };
    let seine = std::fs::read("zenavif-parse/tests/gainmap/seine_sdr_gainmap_srgb.avif").unwrap();
    let sparse_seine = parse_sparse_bytes(&seine);
    let tmap_payload = match sparse_seine.gain_map_tmap_extents().unwrap().extents()[0] {
        ExtentSource::FileRange { offset, len } => {
            seine[offset as usize..(offset + len) as usize].to_vec()
        }
        ExtentSource::IdatRange { offset, len } => {
            let boxes = scan_top_boxes(&seine);
            let meta = boxes.iter().find(|b| b.fourcc() == *b"meta").unwrap();
            let (idat_start, _) = sparse_seine.idat_range_in_meta().unwrap();
            let start = meta.payload_offset() as usize + idat_start + offset as usize;
            seine[start..start + len as usize].to_vec()
        }
        _ => panic!("unexpected tmap extent"),
    };

    // Pad gain map with valid OBU_TEMPORAL_DELIMITERs so gm_len > primary_len and
    // gm_len > decoded 5x3 RGBAF32 strip (~240 bytes).
    let mut gm_payload = Vec::with_capacity(gm_padding_bytes + tile_payload.len());
    for _ in 0..(gm_padding_bytes / 2) {
        gm_payload.extend_from_slice(&[0x12, 0x00]);
    }
    gm_payload.extend_from_slice(&tile_payload);

    fn mk_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }
    fn mk_full(fourcc: &[u8; 4], v: u8, f: [u8; 3], payload: &[u8]) -> Vec<u8> {
        let mut p = Vec::with_capacity(4 + payload.len());
        p.push(v);
        p.extend_from_slice(&f);
        p.extend_from_slice(payload);
        mk_box(fourcc, &p)
    }

    let ftyp = mk_box(b"ftyp", b"avif\0\0\0\0avifmif1tmap");
    let hdlr = mk_full(
        b"hdlr",
        0,
        [0; 3],
        &[
            0, 0, 0, 0, b'p', b'i', b'c', b't', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    );
    let pitm = mk_full(b"pitm", 0, [0; 3], &1u16.to_be_bytes());
    let infe1 = mk_full(b"infe", 2, [0; 3], &[0, 1, 0, 0, b'a', b'v', b'0', b'1', 0]);
    let infe2 = mk_full(b"infe", 2, [0; 3], &[0, 2, 0, 0, b'a', b'v', b'0', b'1', 0]);
    let infe3 = mk_full(b"infe", 2, [0; 3], &[0, 3, 0, 0, b't', b'm', b'a', b'p', 0]);
    let iinf = mk_full(
        b"iinf",
        0,
        [0; 3],
        &[&3u16.to_be_bytes()[..], &infe1, &infe2, &infe3].concat(),
    );
    let dimg = mk_box(
        b"dimg",
        &[
            &3u16.to_be_bytes()[..],
            &2u16.to_be_bytes(),
            &1u16.to_be_bytes(),
            &2u16.to_be_bytes(),
        ]
        .concat(),
    );
    let iref = mk_full(b"iref", 0, [0; 3], &dimg);

    let ispe = mk_full(b"ispe", 0, [0; 3], &[0, 0, 0, 5, 0, 0, 0, 3]);
    let av1c = mk_box(b"av1C", &[0x81, 0x00, 0x10, 0x00]);
    let nclx_tmap = mk_box(b"colr", &[b'n', b'c', b'l', b'x', 0, 1, 0, 16, 0, 1, 0x80]);
    let ipco = mk_box(b"ipco", &[ispe, av1c, nclx_tmap].concat());
    // Note: item 1 has NO colr -> triggers bounded seq-header peek + PeekPrefixCache!
    let ipma = mk_full(
        b"ipma",
        0,
        [0; 3],
        &[
            0, 0, 0, 3, // 3 items
            0, 1, 2, 0x81, 0x82, // item 1: ispe + av1C (no colr)
            0, 2, 2, 0x81, 0x82, // item 2: ispe + av1C
            0, 3, 2, 0x81, 0x03, // item 3: ispe + nclx_tmap
        ],
    );
    let iprp = mk_box(b"iprp", &[ipco, ipma].concat());

    let build_meta = |primary_off: u32, gm_off: u32, tmap_off: u32| -> Vec<u8> {
        let mut iloc_p = Vec::new();
        iloc_p.extend_from_slice(&[0x44, 0x00]);
        iloc_p.extend_from_slice(&3u16.to_be_bytes());
        for (id, off, len) in [
            (1u16, primary_off, tile_payload.len() as u32),
            (2u16, gm_off, gm_payload.len() as u32),
            (3u16, tmap_off, tmap_payload.len() as u32),
        ] {
            iloc_p.extend_from_slice(&id.to_be_bytes());
            iloc_p.extend_from_slice(&0u16.to_be_bytes());
            iloc_p.extend_from_slice(&0u16.to_be_bytes());
            iloc_p.extend_from_slice(&1u16.to_be_bytes());
            iloc_p.extend_from_slice(&off.to_be_bytes());
            iloc_p.extend_from_slice(&len.to_be_bytes());
        }
        let iloc = mk_full(b"iloc", 1, [0; 3], &iloc_p);
        mk_full(
            b"meta",
            0,
            [0; 3],
            &[
                hdlr.clone(),
                pitm.clone(),
                iloc,
                iinf.clone(),
                iref.clone(),
                iprp.clone(),
            ]
            .concat(),
        )
    };
    let dummy = build_meta(0, 0, 0);
    let mdat_base = (ftyp.len() + dummy.len() + 8) as u32;
    let primary_off = mdat_base;
    let gm_off = primary_off + tile_payload.len() as u32;
    let tmap_off = gm_off + gm_payload.len() as u32;
    let meta = build_meta(primary_off, gm_off, tmap_off);
    let mdat = mk_box(b"mdat", &[tile_payload, gm_payload, tmap_payload].concat());
    [ftyp, meta, mdat].concat()
}

#[test]
fn controlled_reconstruct_hdr_tight_budget_evicts_peek_cache() {
    let data = build_tiny_gainmap_avif_with_untagged_primary(4096);
    let sparse = parse_sparse_bytes(&data);
    let gm_len: usize = sparse
        .gain_map_extents()
        .unwrap()
        .extents()
        .iter()
        .map(|ext| match ext {
            ExtentSource::FileRange { len, .. } => *len as usize,
            _ => panic!("expected FileRange extent"),
        })
        .sum();
    assert!(gm_len > 4096);

    let run_gm_tight = |shortfall: usize| -> Result<(OutputInfo, usize), String> {
        let total_budget = 512 * 1024usize;
        let budget = StorageBudget::new(total_budget, 256);
        let dec = AvifDecoderConfig::new()
            .job()
            .with_gain_map_render(GainMapRender::ReconstructHdr {
                target_headroom: None,
            })
            .dyn_controlled_decoder(&[], budget.clone())
            .unwrap();
        let mut src = SliceReadAt::new(&data);
        let mut sink = CollectSink::new();
        let mut stepper = ControlledStepper::new(dec, &mut sink);
        let mut cursor = ReadAtCursor::new(DriveOptions::default());

        let mut reserved_at_provisional = 0usize;
        let final_boundary = loop {
            match cursor.next(&mut src, &mut stepper, None).unwrap() {
                Yield::Output(ControlledEvent::Suspended(b)) => match b.facts().state {
                    InterpretationState::Provisional => {
                        reserved_at_provisional = budget.reserved_bytes();
                        stepper
                            .resume(b.id(), BoundaryAction::ContinueReading, None)
                            .unwrap();
                    }
                    InterpretationState::Final => break b,
                    other => panic!("unexpected boundary state {other:?}"),
                },
                Yield::Output(ControlledEvent::Decode(_)) => continue,
                other => panic!("unexpected event before Final: {other:?}"),
            }
        };

        let reserved_at_final = budget.reserved_bytes();
        let cache_bytes = reserved_at_final.saturating_sub(reserved_at_provisional);
        assert!(
            cache_bytes > 0,
            "expected cached prefix > 0, got {cache_bytes}"
        );
        let res = {
            let avail = total_budget - reserved_at_final;
            let pin = budget.bytes(avail - (gm_len - shortfall)).unwrap();
            stepper
                .resume(
                    final_boundary.id(),
                    BoundaryAction::AdoptInterpretation,
                    None,
                )
                .unwrap();
            let res = loop {
                match cursor.next(&mut src, &mut stepper, None) {
                    Ok(Yield::Output(ControlledEvent::Decode(_))) => continue,
                    Ok(Yield::Finished(ControlledEvent::Decode(Event::Done(info)))) => {
                        break Ok((info, cache_bytes));
                    }
                    Ok(other) => panic!("unexpected event: {other:?}"),
                    Err(e) => break Err(format!("{e:?}")),
                }
            };
            drop(pin);
            res
        };
        drop(stepper);
        assert_eq!(budget.reserved_bytes(), 0);
        assert_eq!(budget.reserved_objects(), 0);
        res
    };

    let (info, cache_bytes) =
        run_gm_tight(20).expect("evicting peek_cache must satisfy gain_map admission");
    assert_eq!((info.width, info.height), (5, 3));

    let err =
        run_gm_tight(cache_bytes + 1).expect_err("shortfall larger than evicted cache must fail");
    assert!(err.contains("Storage(Bytes"), "got {err}");
}

#[test]
fn grid_with_extra_dimg_tiles_rejected_across_all_paths() {
    // 1x1 declared grid with 2 `dimg` tile references must fail uniformly on all paths.
    let bad_grid = build_synthetic_grid_avif(1, 1, 5, 3, 2);

    assert!(
        AvifDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(&bad_grid), &[])
            .and_then(|d| d.decode())
            .is_err(),
        "Decode must reject 1x1 grid with 2 dimg tiles"
    );

    let stream_res = AvifDecoderConfig::new()
        .job()
        .streaming_decoder(Cow::Borrowed(&bad_grid), &[])
        .and_then(|mut s| {
            while s.next_batch()?.is_some() {}
            Ok(())
        });
    assert!(
        stream_res.is_err(),
        "StreamingDecode must reject 1x1 grid with 2 dimg tiles"
    );

    let mut sink_p = CollectSink::new();
    assert!(
        AvifDecoderConfig::new()
            .job()
            .push_decoder(Cow::Borrowed(&bad_grid), &mut sink_p, &[])
            .is_err(),
        "PushDecode must reject 1x1 grid with 2 dimg tiles"
    );

    let mut shim = ReadAtShim(SliceReadAt::new(&bad_grid));
    let mut sink_s = CollectSink::new();
    assert!(
        AvifDecoderConfig::new()
            .job()
            .push_decoder_from_source(&mut shim, &mut sink_s, &[])
            .is_err(),
        "push_decoder_from_source must reject 1x1 grid with 2 dimg tiles"
    );

    let mut inc = AvifDecoderConfig::new()
        .job()
        .dyn_incremental_decoder(&[])
        .unwrap();
    let mut sink_i = CollectSink::new();
    assert!(
        drive_from_slice(&mut *inc, &bad_grid, &mut sink_i, None, 256).is_err(),
        "IncrementalDecode must reject 1x1 grid with 2 dimg tiles"
    );

    let budget = StorageBudget::new(16 * 1024 * 1024, 1024);
    let ctrl = AvifDecoderConfig::new()
        .job()
        .dyn_controlled_decoder(&[], budget.clone())
        .unwrap();
    let mut pdec = PolicyDecoder::new(ctrl, PolicySet::new());
    let mut src = SliceReadAt::new(&bad_grid);
    let mut sink_c = CollectSink::new();
    assert!(
        drive_from_read_at(
            &mut pdec,
            &mut src,
            &mut sink_c,
            None,
            DriveOptions::default()
        )
        .is_err(),
        "ControlledIncrementalDecode must reject 1x1 grid with 2 dimg tiles"
    );
    drop(pdec);
    assert_eq!(budget.reserved_bytes(), 0);
    assert_eq!(budget.reserved_objects(), 0);

    let mut mdec =
        zenavif::ManagedAvifDecoder::new(&bad_grid, &zenavif::DecoderConfig::default()).unwrap();
    let mut sink_m = CollectSink::new();
    assert!(
        mdec.decode_to_sink(&zenavif::Unstoppable, &mut sink_m)
            .is_err(),
        "ManagedAvifDecoder::decode_to_sink must reject 1x1 grid with 2 dimg tiles"
    );
}
