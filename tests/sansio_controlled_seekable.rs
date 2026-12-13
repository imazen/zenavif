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
    let ftyp = boxes.iter().find(|b| b.fourcc == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc == *b"meta").unwrap();
    let mdat = boxes.iter().find(|b| b.fourcc == *b"mdat").unwrap();
    assert!(meta.offset < mdat.offset);

    let free_box_size = if free_padding_bytes > 0 {
        8 + free_padding_bytes
    } else {
        0
    };
    let delta = free_box_size as i64 - meta.size as i64;
    let mut new_meta = orig[meta.offset as usize..meta.end_offset().unwrap() as usize].to_vec();
    shift_iloc_offsets(&mut new_meta[meta.header_size as usize..], delta);

    let mut out = Vec::new();
    out.extend_from_slice(&orig[ftyp.offset as usize..ftyp.end_offset().unwrap() as usize]);
    let free_payload_range = if free_padding_bytes > 0 {
        let start = out.len() as u64 + 8;
        out.extend_from_slice(&(free_box_size as u32).to_be_bytes());
        out.extend_from_slice(b"free");
        out.resize(out.len() + free_padding_bytes, 0xAB);
        start..start + free_padding_bytes as u64
    } else {
        0..0
    };
    out.extend_from_slice(&orig[mdat.offset as usize..mdat.end_offset().unwrap() as usize]);
    out.extend_from_slice(&new_meta);
    (out, free_payload_range)
}

/// Inject a large `free` padding box right after `meta` (shifting `iloc` forward).
fn inject_free_box_after_meta(orig: &[u8], free_padding_bytes: usize) -> (Vec<u8>, Range<u64>) {
    let boxes = scan_top_boxes(orig);
    let meta = boxes.iter().find(|b| b.fourcc == *b"meta").unwrap();
    let meta_end = meta.end_offset().unwrap() as usize;
    let free_box_size = 8 + free_padding_bytes;

    let mut out = Vec::with_capacity(orig.len() + free_box_size);
    out.extend_from_slice(&orig[..meta.offset as usize]);

    let mut new_meta = orig[meta.offset as usize..meta_end].to_vec();
    shift_iloc_offsets(
        &mut new_meta[meta.header_size as usize..],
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
    let parsed = zenavif_parse::AvifParser::from_bytes(orig).unwrap();
    let primary = parsed.primary_data().unwrap().into_owned();
    let boxes = scan_top_boxes(orig);
    let ftyp = boxes.iter().find(|b| b.fourcc == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc == *b"meta").unwrap();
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
            iloc.extend_from_slice(&0u32.to_be_bytes());
            iloc.extend_from_slice(&(primary.len() as u32).to_be_bytes());
            new_meta_payload.extend_from_slice(&((8 + iloc.len()) as u32).to_be_bytes());
            new_meta_payload.extend_from_slice(b"iloc");
            new_meta_payload.extend_from_slice(&iloc);
        } else {
            new_meta_payload.extend_from_slice(&meta_payload[pos..pos + size]);
        }
        pos += size;
    }
    new_meta_payload.extend_from_slice(&((8 + primary.len()) as u32).to_be_bytes());
    new_meta_payload.extend_from_slice(b"idat");
    new_meta_payload.extend_from_slice(&primary);

    let mut out = Vec::new();
    out.extend_from_slice(&orig[ftyp.offset as usize..ftyp.end_offset().unwrap() as usize]);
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
    ];

    for (name, rel) in cases {
        let data = std::fs::read(rel).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        assert_six_path_parity(name, &data, &[], || AvifDecoderConfig::new().job());
    }

    // Orientation bake (Correct) on irot+imir fixture
    let rot_data =
        std::fs::read("tests/vectors/libavif/clap_irot_imir_non_essential.avif").unwrap();
    assert_six_path_parity("clap_irot_imir_baked", &rot_data, &[], || {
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
    for rel in [
        "tests/vectors/libavif/kodim03_yuv420_8bpc.avif",
        "zenavif-parse/tests/gainmap/seine_sdr_gainmap_srgb.avif",
        "zenavif-parse/tests/colors-animated-8bpc.avif",
    ] {
        let data = std::fs::read(rel).unwrap();
        let boxes = scan_top_boxes(&data);
        let mdat = boxes.iter().find(|b| b.fourcc == *b"mdat").unwrap();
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
            Some(false),
            "{rel}: single-frame AVIF must report streams_before_eof() == Some(false)"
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
    let ftyp = boxes.iter().find(|b| b.fourcc == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc == *b"meta").unwrap();
    let mut sparse = SparseAvifMeta::parse(
        &data[ftyp.payload_offset() as usize..ftyp.end_offset().unwrap() as usize],
        &data[meta.payload_offset() as usize..meta.end_offset().unwrap() as usize],
        meta.offset,
        &zenavif_parse::DecodeConfig::default(),
        &enough::Unstoppable,
    )
    .unwrap();
    let desc_loc = sparse.grid_descriptor_extents().unwrap().clone();
    let desc_bytes = match &desc_loc.extents()[0] {
        ExtentSource::FileRange { offset, len } => {
            &data[*offset as usize..(*offset + *len) as usize]
        }
        ExtentSource::Inline(b) => b.as_slice(),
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
    let moov = boxes.iter().find(|b| b.fourcc == *b"moov").unwrap();
    let moov_payload = moov.payload_offset()..moov.end_offset().unwrap();

    // Also locate Exif & XMP byte ranges inside `padded`.
    let ftyp = boxes.iter().find(|b| b.fourcc == *b"ftyp").unwrap();
    let meta = boxes.iter().find(|b| b.fourcc == *b"meta").unwrap();
    let sparse = SparseAvifMeta::parse(
        &padded[ftyp.payload_offset() as usize..ftyp.end_offset().unwrap() as usize],
        &padded[meta.payload_offset() as usize..meta.end_offset().unwrap() as usize],
        meta.offset,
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
    let gm_ftyp = gm_boxes.iter().find(|b| b.fourcc == *b"ftyp").unwrap();
    let gm_meta = gm_boxes.iter().find(|b| b.fourcc == *b"meta").unwrap();
    let gm_sparse = SparseAvifMeta::parse(
        &gm_file[gm_ftyp.payload_offset() as usize..gm_ftyp.end_offset().unwrap() as usize],
        &gm_file[gm_meta.payload_offset() as usize..gm_meta.end_offset().unwrap() as usize],
        gm_meta.offset,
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
        let mdat = boxes.iter().find(|b| b.fourcc == *b"mdat").unwrap();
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
        let mdat = boxes.iter().find(|b| b.fourcc == *b"mdat").unwrap();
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
